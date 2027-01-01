// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Object reads: balance codecs, id lookup, and object queries.

use super::{
    AccountAddress, BTreeMap, BalanceModule, CoinModule, Context, CreatedObject, FromStr,
    GENESIS_INITIALIZED_KEY, IDRecord, MODULE_INDEX_KEY, OBJECT_INDEX_KEY, ObjectOwnerKind, Result,
    StateManager, StoredObject, StructTag, UIDRecord, canonical_object_id, ensure,
    extract_balance_from_object_bytes, is_balance_struct, object_latest_key,
    object_owned_objects_key, object_versioned_key, owned_objects_key, token_type_from_struct_tag,
};
use kanari_storage::keys::{MODULE_KEY_PREFIX, OBJECT_KEY_PREFIX, SYSTEM_KEY_PREFIX};

type CanonicalModuleKeys = ahash::AHashSet<Vec<u8>>;

/// Canonicalize an object type string for comparison (see
/// `kanari_types::address::normalize_object_type_name`).
fn normalize_object_type(type_name: &str) -> String {
    kanari_types::address::normalize_object_type_name(type_name)
}

impl StateManager {
    pub(crate) fn write_balance_to_object_bytes(
        data: &mut [u8],
        struct_tag: &StructTag,
        amount: u64,
    ) -> bool {
        if CoinModule::is_coin_struct_tag(struct_tag) {
            return CoinModule::write_balance_to_object(data, struct_tag, amount);
        }
        if BalanceModule::is_balance_struct_tag(struct_tag) {
            return BalanceModule::write_balance(data, amount);
        }
        false
    }

    pub(crate) fn treasury_cap_token_supply(type_name: &str, data: &[u8]) -> Option<(String, u64)> {
        let struct_tag = StructTag::from_str(type_name).ok()?;
        if !CoinModule::is_treasury_cap_struct_tag(&struct_tag) {
            return None;
        }
        let token_type = token_type_from_struct_tag(&struct_tag)?;
        let supply = CoinModule::read_treasury_cap_supply(data)?;
        Some((CoinModule::normalize_token_type(&token_type), supply))
    }

    // Helper to construct DB key for object

    pub(crate) fn load_stored_object_by_any_id(
        &self,
        object_id: &str,
    ) -> Result<Option<(String, StoredObject)>> {
        // One spelling exists: the canonical full form. An id that does not
        // canonicalize never names a stored object.
        let Some(candidate_id) = crate::common::ids::canonical_object_id(object_id) else {
            return Ok(None);
        };
        // A pending pointer in the overlay decides first: a tombstone means
        // deleted in this view; a version means the pending versioned entry is
        // current.
        if let Some(ptr_opt) = self.overlay.get(&object_latest_key(&candidate_id)) {
            return match ptr_opt {
                None => Ok(None),
                Some(bytes) => {
                    let version: u64 = bcs::from_bytes(bytes).with_context(|| {
                        format!("Malformed pending latest pointer for {candidate_id}")
                    })?;
                    let stored = self
                        .load_internal::<StoredObject>(&object_versioned_key(
                            &candidate_id,
                            version,
                        ))?
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Latest-version pointer for {candidate_id} names missing version {version}"
                            )
                        })?;
                    anyhow::ensure!(
                        crate::common::ids::canonical_object_id(&stored.id).as_deref()
                            == Some(candidate_id.as_str())
                            && stored.version == version,
                        "Versioned object entry for {candidate_id}@{version} has mismatched payload"
                    );
                    Ok(Some((candidate_id, stored)))
                }
            };
        }

        // Versioned authority: when a latest pointer exists, the immutable
        // entry it names is the current object. A dangling or mismatched
        // pointer fails closed rather than silently serving a stale legacy
        // record.
        if let Some(version) = self.load_internal::<u64>(&object_latest_key(&candidate_id))? {
            let stored = self
                .load_internal::<StoredObject>(&object_versioned_key(&candidate_id, version))?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Latest-version pointer for {candidate_id} names missing version {version}"
                    )
                })?;
            anyhow::ensure!(
                crate::common::ids::canonical_object_id(&stored.id).as_deref()
                    == Some(candidate_id.as_str())
                    && stored.version == version,
                "Versioned object entry for {candidate_id}@{version} has mismatched payload"
            );
            return Ok(Some((candidate_id, stored)));
        }

        Ok(None)
    }

    /// Read durable tombstone for a deleted object id.
    pub fn deleted_object_record(
        &self,
        object_id: &str,
    ) -> Result<Option<crate::state::DeletedObjectRecord>> {
        let canonical = Self::canonical_owned_object_id(object_id)?;
        self.load_internal(&crate::state::deleted_object_key(&canonical))
    }

    /// Read a canonical object without rebuilding the RPC-facing `CreatedObject`
    /// view (UID/ID parsing, owner normalization). Hot execution paths that only
    /// need the stored type and payload use this to avoid per-object parsing.
    pub fn read_stored_object(&self, object_id: &str) -> Result<Option<StoredObject>> {
        Ok(self.load_stored_object_by_any_id(object_id)?.map(|(_, stored)| stored))
    }

    /// Read one immutable historical version of an object.
    ///
    /// Resolution order: the pending/current canonical record when it is at
    /// the requested version, then the additive `objectv:<id>:<version>`
    /// history entry written in the same commit batch as the canonical
    /// record. Databases written before version history existed only retain
    /// the latest version, so older versions correctly resolve to `None`.
    /// A history entry whose payload names a different id/version is a
    /// corrupt store and fails closed instead of being served.
    pub fn read_object_at_version(
        &self,
        object_id: &str,
        version: u64,
    ) -> Result<Option<StoredObject>> {
        let Some(canonical) = crate::common::ids::canonical_object_id(object_id) else {
            return Ok(None);
        };
        if let Some(stored) =
            self.load_internal::<StoredObject>(&object_versioned_key(&canonical, version))?
        {
            anyhow::ensure!(
                crate::common::ids::canonical_object_id(&stored.id).as_deref()
                    == Some(canonical.as_str())
                    && stored.version == version,
                "Versioned object history entry for {canonical}@{version} has mismatched payload"
            );
            return Ok(Some(stored));
        }
        // History pruned (or never written): serve the request only when
        // current state is exactly that version.
        match self.read_stored_object(&canonical)? {
            Some(stored) if stored.version == version => Ok(Some(stored)),
            _ => Ok(None),
        }
    }

    /// Latest committed version of an object, when one exists.
    ///
    /// Resolution mirrors [`Self::load_stored_object_by_any_id`]: a pending
    /// overlay pointer wins, then the persisted `object_latest:<id>` pointer
    /// (verified against its immutable entry, fail-closed if dangling).
    pub fn read_latest_object_version(&self, object_id: &str) -> Result<Option<u64>> {
        let Some(canonical) = crate::common::ids::canonical_object_id(object_id) else {
            return Ok(None);
        };
        if let Some(ptr_opt) = self.overlay.get(&object_latest_key(&canonical)) {
            return match ptr_opt {
                None => Ok(None),
                Some(bytes) => {
                    let version: u64 = bcs::from_bytes(bytes).with_context(|| {
                        format!("Malformed pending latest pointer for {canonical}")
                    })?;
                    anyhow::ensure!(
                        self.load_internal::<StoredObject>(&object_versioned_key(
                            &canonical, version,
                        ))?
                        .is_some(),
                        "Latest-version pointer for {canonical} names missing version {version}"
                    );
                    Ok(Some(version))
                }
            };
        }
        if let Some(version) = self.load_internal::<u64>(&object_latest_key(&canonical))? {
            anyhow::ensure!(
                self.load_internal::<StoredObject>(&object_versioned_key(&canonical, version))?
                    .is_some(),
                "Latest-version pointer for {canonical} names missing version {version}"
            );
            return Ok(Some(version));
        }
        Ok(None)
    }

    /// Whether this is the first time `key` was seen without Package
    /// coverage (process-lifetime dedupe for the root-exclusion warning).
    fn warn_once_uncovered_module_key(key: &[u8]) -> bool {
        static WARNED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<Vec<u8>>>> =
            std::sync::OnceLock::new();
        let warned = WARNED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
        let mut set = warned.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        set.insert(key.to_vec())
    }

    pub(crate) fn is_canonical_state_root_key(key: &[u8]) -> bool {
        key != GENESIS_INITIALIZED_KEY
            && (key.starts_with(OBJECT_KEY_PREFIX) || key.starts_with(SYSTEM_KEY_PREFIX))
    }

    /// Validates canonical object entries and returns the module keys that
    /// must be retained alongside `object:`/`system:` keys. Object keys need
    /// no keep-set: `is_canonical_state_root_key` already retains every
    /// `object:` key, and this validation rejects malformed/non-canonical
    /// object records before any root is computed (unchanged semantics).
    ///
    /// The module keep-set derives from `Package` objects, never from the
    /// `module_index` list contents: derived indexes are memory-resident, so
    /// whether the index happens to be staged in the overlay must not change
    /// the root. Every publish/upgrade records a canonical `Package`
    /// object naming its publisher and modules, which is exactly the
    /// historical index-narrowed set on every consistent state; stray
    /// `module:` writes that bypassed the apply path have no `Package`
    /// object and stay excluded. A present `module_index` entry is still
    /// BCS-validated so a corrupt canonical index fails closed.
    fn canonical_module_keep_keys(items: &[(&[u8], &[u8])]) -> Result<CanonicalModuleKeys> {
        use kanari_types::package::{Package, PackageModule};
        use rayon::prelude::*;
        let mut object_items = Vec::with_capacity(items.len());
        let mut present_module_keys: Vec<&[u8]> = Vec::new();
        for (key, value) in items.iter().copied() {
            if key == MODULE_INDEX_KEY {
                bcs::from_bytes::<Vec<(String, u64)>>(value)
                    .context("Malformed canonical module index")?;
            } else if key.starts_with(MODULE_KEY_PREFIX) {
                present_module_keys.push(key);
            } else if key.starts_with(OBJECT_KEY_PREFIX) {
                object_items.push((key, value));
            }
        }
        let object_results: Vec<Result<Vec<Vec<u8>>>> = object_items
            .par_iter()
            .map(|(key, value)| {
                let raw_id = key
                    .strip_prefix(OBJECT_KEY_PREFIX)
                    .ok_or_else(|| anyhow::anyhow!("Invalid object key prefix"))?;
                let id = std::str::from_utf8(raw_id)
                    .context("Canonical object key contains a non-UTF-8 id")?;
                let canonical_id = canonical_object_id(id)
                    .ok_or_else(|| anyhow::anyhow!("Invalid canonical object id {id}"))?;
                ensure!(canonical_id == id, "Non-canonical object key {id}");
                let object = bcs::from_bytes::<StoredObject>(value)
                    .with_context(|| format!("Malformed object record {id}"))?;
                // Exact spelling match is sufficient (the key id is already
                // proven canonical above); only non-identical spellings need
                // the canonicalization comparison.
                ensure!(
                    object.id == id || canonical_object_id(&object.id).as_deref() == Some(id),
                    "Object key {id} does not match stored object id {}",
                    object.id
                );
                let mut module_keys = Vec::new();
                if PackageModule::is_package_type(&object.type_name) {
                    let package = bcs::from_bytes::<Package>(&object.data)
                        .with_context(|| format!("Malformed Package object {id}"))?;
                    for name in &package.modules {
                        module_keys.push(
                            crate::common::keys::module_key(&package.publisher, name).into_bytes(),
                        );
                    }
                }
                Ok(module_keys)
            })
            .collect();
        let mut canonical_module_keys = ahash::AHashSet::new();
        for result in object_results {
            canonical_module_keys.extend(result?);
        }
        // Stray `module:` writes (no covering Package object) stay excluded
        // from the root exactly like the historical index narrowing, but
        // surface loudly instead of vanishing silently. Warn once per key:
        // this runs on every root computation and must not spam per checkpoint.
        for key in present_module_keys {
            if !canonical_module_keys.contains(key) && Self::warn_once_uncovered_module_key(key) {
                log::warn!(
                    "[StateManager] module key without Package coverage excluded from state root: {}",
                    String::from_utf8_lossy(key)
                );
            }
        }
        Ok(canonical_module_keys)
    }

    pub(crate) fn retain_canonical_state_root_entries(
        entries: &mut BTreeMap<Vec<u8>, Vec<u8>>,
    ) -> Result<()> {
        let mut refs: Vec<(&[u8], &[u8])> =
            entries.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).collect();
        Self::retain_canonical_state_root_entries_refs(&mut refs)?;
        let kept: ahash::AHashSet<Vec<u8>> = refs.iter().map(|(k, _)| (*k).to_vec()).collect();
        entries.retain(|key, _| kept.contains(key.as_slice()));
        Ok(())
    }

    /// Borrowed-entry retain for callers merging borrowed store/overlay
    /// views without cloning every value.
    pub(crate) fn retain_canonical_state_root_entries_refs(
        entries: &mut Vec<(&[u8], &[u8])>,
    ) -> Result<()> {
        let canonical_module_keys = Self::canonical_module_keep_keys(entries)?;
        entries.retain(|(key, _)| {
            Self::is_canonical_state_root_key(key) || canonical_module_keys.contains(*key)
        });
        Ok(())
    }

    pub(crate) fn balance_token_amount(type_name: &str, data: &[u8]) -> Option<(String, u64)> {
        let struct_tag = StructTag::from_str(type_name).ok()?;
        if !is_balance_struct(&struct_tag) {
            return None;
        }
        let token_type = token_type_from_struct_tag(&struct_tag)?;
        let amount = extract_balance_from_object_bytes(data, &struct_tag)?;
        Some((CoinModule::normalize_token_type(&token_type), amount))
    }

    /// Get all object IDs owned directly by an address account.
    ///
    /// Object-owned children live under a separate index and are intentionally
    /// excluded: a child's parent id is a 32-byte address-shaped value, but it
    /// is not an account owner.
    pub fn get_owned_objects(&self, owner: &AccountAddress) -> Result<Vec<String>> {
        let owner_key = owned_objects_key(owner);
        // Derived indexes are memory-resident: read through the cache /
        // expected-rebuild path, never the persistent store.
        let mut clean: Vec<String> = self.load_index_list(&owner_key)?;
        clean.sort();
        clean.dedup();
        Ok(clean)
    }

    /// Get all object IDs owned by another object.
    pub fn get_owned_objects_by_object(&self, parent: &AccountAddress) -> Result<Vec<String>> {
        let parent_key = object_owned_objects_key(parent);
        let mut clean: Vec<String> = self.load_index_list(&parent_key)?;
        clean.sort();
        clean.dedup();
        Ok(clean)
    }

    /// Versioned object refs for every member of the address-owned index.
    ///
    /// The derived owner index stores bare IDs only: it is root-excluded, its
    /// values are not persisted, and it is rebuilt from canonical objects at
    /// startup. Conflict keys, effects and cache invalidation nevertheless
    /// need `(id, version, digest)`, so this resolves each index member against
    /// the authoritative versioned object store in one place instead of
    /// forcing every caller to re-implement the lookup. Members whose
    /// canonical object is momentarily absent (index/object drift inside an
    /// unflushed batch) are skipped; the next index rebuild reconciles them.
    pub fn get_owned_object_refs(
        &self,
        owner: &AccountAddress,
    ) -> Result<Vec<kanari_types::transaction::ObjectRef>> {
        self.refs_for_index_ids(self.get_owned_objects(owner)?)
    }

    /// Versioned object refs for every member of the object-owned-child index.
    pub fn get_owned_objects_by_object_refs(
        &self,
        parent: &AccountAddress,
    ) -> Result<Vec<kanari_types::transaction::ObjectRef>> {
        self.refs_for_index_ids(self.get_owned_objects_by_object(parent)?)
    }

    /// Resolve index IDs to canonical versioned refs.
    fn refs_for_index_ids(
        &self,
        ids: Vec<String>,
    ) -> Result<Vec<kanari_types::transaction::ObjectRef>> {
        let mut refs = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(stored) = self.read_stored_object(&id)? else {
                continue;
            };
            let canonical = canonical_object_id(&id).unwrap_or(id);
            refs.push(kanari_types::transaction::ObjectRef::new(
                canonical,
                stored.version,
                stored.digest(),
            ));
        }
        refs.sort_by(|a, b| a.object_id.cmp(&b.object_id));
        Ok(refs)
    }

    /// Collect every object transitively owned by `object_id` through
    /// `ObjectOwner` edges.
    ///
    /// The owned-object index is keyed by the parent object id as an address,
    /// so a breadth-first walk over that index finds the whole subtree. Each
    /// candidate is re-checked against its stored `owner_kind` to keep a stale
    /// or malformed index entry from claiming an unrelated object. The result is
    /// canonical, sorted and free of duplicates so cascade deletion is
    /// deterministic across validators.
    pub(crate) fn object_descendants(&self, object_id: &str) -> Result<Vec<String>> {
        let Some(root) = canonical_object_id(object_id) else {
            return Ok(Vec::new());
        };

        let mut descendants = Vec::new();
        let mut visited = std::collections::BTreeSet::new();
        let mut queue = std::collections::VecDeque::from([root]);

        while let Some(parent) = queue.pop_front() {
            let Ok(parent_address) = AccountAddress::from_hex_literal(&parent) else {
                continue;
            };
            // Read through the index cache so a cascade inside a buffered batch
            // sees children whose index row has not been flushed yet.
            for child in self.load_index_list(&object_owned_objects_key(&parent_address))? {
                let Some(child) = canonical_object_id(&child) else {
                    continue;
                };
                if !visited.insert(child.clone()) {
                    continue;
                }
                let Some(stored) = self.read_stored_object(&child)? else {
                    continue;
                };
                let is_child = matches!(
                    &stored.owner_kind,
                    ObjectOwnerKind::ObjectOwner(owner)
                        if canonical_object_id(owner).as_deref() == Some(parent.as_str())
                );
                if is_child {
                    descendants.push(child.clone());
                    queue.push_back(child);
                }
            }
        }

        descendants.sort();
        Ok(descendants)
    }

    /// Get a specific object by ID
    pub fn get_object(&self, object_id: &str) -> Result<Option<CreatedObject>> {
        let Some((stored_id, stored)) = self.load_stored_object_by_any_id(object_id)? else {
            return Ok(None);
        };
        let normalized_id = crate::common::ids::canonical_object_id(&stored_id)
            .unwrap_or_else(|| stored_id.clone());
        let uid = AccountAddress::from_hex_literal(&normalized_id).ok().map(UIDRecord::new);
        let id = AccountAddress::from_hex_literal(&normalized_id).ok().map(IDRecord::new);

        let owner = stored.current_address_owner().unwrap_or(stored.owner);
        Ok(Some(CreatedObject {
            owner,
            owner_kind: stored.owner_kind,
            uid,
            id,
            type_name: stored.type_name,
            data: stored.data,
            version: stored.version,
        }))
    }

    /// Get all objects matching the specified type.
    pub fn get_objects_by_type(&self, object_type: &str) -> Result<Vec<(String, CreatedObject)>> {
        self.query_objects(None, None, Some(object_type), None, None)
    }

    /// Query objects by owner, type, and version range.
    /// Query objects with optional filters
    pub fn query_objects(
        &self,
        owner: Option<AccountAddress>,
        owner_kind: Option<&ObjectOwnerKind>,
        object_type: Option<&str>,
        min_version: Option<u64>,
        max_version: Option<u64>,
    ) -> Result<Vec<(String, CreatedObject)>> {
        self.query_objects_paged(
            owner,
            owner_kind,
            object_type,
            min_version,
            max_version,
            None,
            None,
        )
    }

    /// [`Self::query_objects`] with a page size and an opaque cursor (the last
    /// object id of the previous page). The object index is iterated in a
    /// stable order and scanning stops at `limit`, so a caller can never force
    /// the whole object set into memory with one request.
    #[allow(clippy::too_many_arguments)]
    pub fn query_objects_paged(
        &self,
        owner: Option<AccountAddress>,
        owner_kind: Option<&ObjectOwnerKind>,
        object_type: Option<&str>,
        min_version: Option<u64>,
        max_version: Option<u64>,
        limit: Option<usize>,
        cursor: Option<&str>,
    ) -> Result<Vec<(String, CreatedObject)>> {
        let object_ids = self.load_index_list(OBJECT_INDEX_KEY)?;
        let mut objects = Vec::new();
        // Resume strictly after the cursor by lexicographic comparison:
        // canonical object ids are fixed-width lowercase hex and the index is
        // sorted, so a cursor object deleted between pages still positions
        // correctly (an exact-match cursor would silently return an empty
        // page).
        for object_id in object_ids {
            if let Some(cursor) = cursor
                && object_id.as_str() <= cursor
            {
                continue;
            }
            let object = self.get_object(&object_id)?.ok_or_else(|| {
                anyhow::anyhow!("Object index references missing object {object_id}")
            })?;
            if let Some(owner) = owner
                && object.owner != owner
            {
                continue;
            }
            if let Some(owner_kind) = owner_kind {
                let matches = match owner_kind {
                    ObjectOwnerKind::AddressOwner(_) => {
                        matches!(object.owner_kind, ObjectOwnerKind::AddressOwner(_))
                    }
                    ObjectOwnerKind::ObjectOwner(_) => {
                        matches!(object.owner_kind, ObjectOwnerKind::ObjectOwner(_))
                    }
                    ObjectOwnerKind::Shared { .. } => {
                        matches!(object.owner_kind, ObjectOwnerKind::Shared { .. })
                    }
                    ObjectOwnerKind::Immutable => {
                        matches!(object.owner_kind, ObjectOwnerKind::Immutable)
                    }
                };
                if !matches {
                    continue;
                }
            }
            if let Some(object_type) = object_type
                && normalize_object_type(&object.type_name) != normalize_object_type(object_type)
            {
                continue;
            }
            if let Some(min_version) = min_version
                && object.version < min_version
            {
                continue;
            }
            if let Some(max_version) = max_version
                && object.version > max_version
            {
                continue;
            }

            objects.push((object_id, object));
            if let Some(limit) = limit
                && objects.len() >= limit
            {
                break;
            }
        }

        Ok(objects)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/objects_tests.rs"]
mod tests;
