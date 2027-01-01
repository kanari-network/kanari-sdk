// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Internal helper functions for Move execution.

use super::PolicyObjectSnapshot;
use kanari_system_natives::child::{ChildIndexExt, ChildIndexResolver};
use kanari_system_natives::dynamic_field::{
    DynamicFieldResolver, DynamicFieldStorageExt, ResolvedDynamicField, dynamic_field_object_id,
};
use kanari_system_natives::types::{
    CLAIMED_WITNESSES_KEY, ClaimedWitnessesExt, WitnessClaimResolver,
};
use kanari_types::coin::CoinModule;
use kanari_types::transaction::ObjectInput;

use move_core_types::language_storage::StructTag;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

struct RuntimeDynamicFieldResolver {
    store: Arc<crate::storage::persistent_store::PersistentStore>,
    state_view: Option<crate::StateViewRef>,
    read_trace: Option<Arc<Mutex<BTreeSet<Vec<u8>>>>>,
}

/// Record one storage key in the execution read trace, if tracing is enabled.
/// Every host resolver that reads state on behalf of the VM must funnel its
/// reads through here so the access manifest sees them.
fn record_trace_read(trace: &Option<Arc<Mutex<BTreeSet<Vec<u8>>>>>, key: Vec<u8>) {
    let Some(trace) = trace else {
        return;
    };
    match trace.lock() {
        Ok(mut reads) => {
            reads.insert(key);
        }
        Err(poisoned) => {
            poisoned.into_inner().insert(key);
        }
    }
}

impl RuntimeDynamicFieldResolver {
    fn record_read(&self, key: Vec<u8>) {
        record_trace_read(&self.read_trace, key);
    }

    /// Committed field object via the persistent latest pointer
    /// (fail-closed on a dangling pointer; no pointer means absent).
    fn load_committed_field_object(
        &self,
        field_id: &str,
    ) -> Result<Option<crate::storage::object_storage::StoredObject>, String> {
        let Some(version) = self
            .store
            .load::<u64>(&crate::common::keys::object_latest_key(field_id))
            .map_err(|error| format!("persistent dynamic-field pointer read failed: {error}"))?
        else {
            return Ok(None);
        };
        let versioned_key = crate::common::keys::object_versioned_key(field_id, version);
        self.record_read(versioned_key.clone());
        match self
            .store
            .load::<crate::storage::object_storage::StoredObject>(&versioned_key)
            .map_err(|error| format!("persistent dynamic-field object read failed: {error}"))?
        {
            Some(object) => Ok(Some(object)),
            None => Err(format!(
                "latest-version pointer for dynamic-field object {field_id} names missing version {version}"
            )),
        }
    }
}

impl DynamicFieldResolver for RuntimeDynamicFieldResolver {
    fn get_dynamic_field(
        &self,
        object_id: &str,
        name_type: &str,
        name_bytes: &[u8],
    ) -> Result<Option<ResolvedDynamicField>, String> {
        let parent_id = crate::common::ids::canonical_object_id(object_id)
            .ok_or_else(|| format!("invalid dynamic-field parent id {object_id}"))?;
        let field_id = dynamic_field_object_id(&parent_id, name_type, name_bytes);
        let pointer_key = crate::common::keys::object_latest_key(&field_id);
        self.record_read(pointer_key.clone());
        let object = if let Some(view) = self.state_view.as_ref() {
            match view.get(&pointer_key) {
                // Speculative pointer tombstone: the field is deleted in this
                // view even if a committed entry still exists in the store.
                Some(None) => None,
                Some(Some(ptr_bytes)) => {
                    self.record_read(pointer_key.clone());
                    let version: u64 = bcs::from_bytes(&ptr_bytes).map_err(|error| {
                        format!("overlay dynamic-field pointer decode failed: {error}")
                    })?;
                    let versioned_key =
                        crate::common::keys::object_versioned_key(&field_id, version);
                    self.record_read(versioned_key.clone());
                    match view.get(&versioned_key) {
                        Some(Some(bytes)) => Some(
                            bcs::from_bytes::<crate::storage::object_storage::StoredObject>(&bytes)
                                .map_err(|error| {
                                    format!("overlay dynamic-field object decode failed: {error}")
                                })?,
                        ),
                        Some(None) => None,
                        None => self
                            .store
                            .load::<crate::storage::object_storage::StoredObject>(&versioned_key)
                            .map_err(|error| {
                                format!("persistent dynamic-field object read failed: {error}")
                            })?,
                    }
                }
                // No speculative pointer: the committed pointer (if any)
                // names the current field object.
                None => self.load_committed_field_object(&field_id)?,
            }
        } else {
            self.load_committed_field_object(&field_id)?
        };
        let Some(object) = object else {
            return Ok(None);
        };
        if object.id != field_id
            || object.owner_kind
                != kanari_types::transaction::ObjectOwnerKind::object_owner(parent_id)
        {
            return Err(format!(
                "dynamic-field object {field_id} has inconsistent identity or owner"
            ));
        }
        let name_start = move_core_types::account_address::AccountAddress::LENGTH;
        let value_start = name_start + name_bytes.len();
        if object.data.len() < value_start
            || object.data.get(name_start..value_start) != Some(name_bytes)
        {
            return Err(format!(
                "dynamic-field object {field_id} has malformed name or value data"
            ));
        }
        let field_address =
            move_core_types::account_address::AccountAddress::from_hex_literal(&field_id)
                .map_err(|error| format!("invalid dynamic-field object id {field_id}: {error}"))?;
        if object.data.get(..name_start) != Some(field_address.as_ref()) {
            return Err(format!("dynamic-field object {field_id} has a mismatched UID"));
        }
        let tag = object.type_name.parse::<StructTag>().map_err(|error| {
            format!("dynamic-field object {field_id} has malformed type: {error}")
        })?;
        if tag.module.as_str() != "dynamic_field"
            || tag.name.as_str() != "Field"
            || tag.type_params.len() != 2
        {
            return Err(format!("object {field_id} is not a dynamic-field Field object"));
        }
        Ok(Some(ResolvedDynamicField {
            value_type: tag.type_params[1].to_string(),
            value_bytes: object.data[value_start..].to_vec(),
        }))
    }
}

/// Read a durable metadata entry, letting a transaction's state overlay shadow
/// the persistent store. Returns `None` when the key is absent (or tombstones
/// a store entry with overlay `None`).
///
/// Canonical storage keys written through `ChangeSet::move_writes` hold a
/// length-prefixed `Vec<u8>` blob (see `StateManager::save_internal`), so the
/// raw bytes are unwrapped before decoding the typed metadata value.
fn load_metadata<T: serde::de::DeserializeOwned>(
    store: &crate::storage::persistent_store::PersistentStore,
    state_view: Option<&crate::StateViewRef>,
    key: &[u8],
) -> anyhow::Result<Option<T>> {
    let raw: Option<Vec<u8>> = match state_view.and_then(|view| view.get(key)) {
        Some(Some(bytes)) => Some(bcs::from_bytes(&bytes)?),
        Some(None) => return Ok(None),
        None => store.load::<Vec<u8>>(key)?,
    };
    match raw {
        Some(bytes) => Ok(Some(bcs::from_bytes(&bytes)?)),
        None => Ok(None),
    }
}

/// Host view of the persisted one-time-witness claim registry.
struct RuntimeWitnessClaimResolver {
    store: Arc<crate::storage::persistent_store::PersistentStore>,
    state_view: Option<crate::StateViewRef>,
    read_trace: Option<Arc<Mutex<BTreeSet<Vec<u8>>>>>,
}

impl WitnessClaimResolver for RuntimeWitnessClaimResolver {
    fn claimed_witnesses(&self) -> Result<Vec<String>, String> {
        // The registry is read as a whole, so the dependency is the registry
        // key itself: without tracing it, a claim check can race a claim in
        // the parallel scheduler and commit a stale answer.
        record_trace_read(&self.read_trace, CLAIMED_WITNESSES_KEY.to_vec());
        load_metadata::<Vec<String>>(&self.store, self.state_view.as_ref(), CLAIMED_WITNESSES_KEY)
            .map(std::option::Option::unwrap_or_default)
            .map_err(|error| format!("persistent witness-claim read failed: {error}"))
    }
}

/// Host view of live object-owned children.
struct RuntimeChildIndexResolver {
    store: Arc<crate::storage::persistent_store::PersistentStore>,
    state_view: Option<crate::StateViewRef>,
    read_trace: Option<Arc<Mutex<BTreeSet<Vec<u8>>>>>,
}

impl ChildIndexResolver for RuntimeChildIndexResolver {
    fn child_ids(&self, parent_id: &str) -> Result<Vec<String>, String> {
        let parent_id = crate::common::ids::canonical_object_id(parent_id)
            .ok_or_else(|| format!("invalid child parent id {parent_id}"))?;
        // The child set is a function of the derived `owned_by_object` index,
        // so that index key is the dependency of this read. Recording it keeps
        // a transaction that enumerates children from running in parallel with
        // one that adds or removes a child of the same parent.
        let parent_address =
            move_core_types::account_address::AccountAddress::from_hex_literal(&parent_id)
                .map_err(|error| format!("invalid child parent id {parent_id}: {error}"))?;
        record_trace_read(
            &self.read_trace,
            crate::common::keys::object_owned_objects_key(&parent_address),
        );
        // Deletions cannot name their parent in the changeset, so they publish
        // a coarse fence; read it too.
        record_trace_read(&self.read_trace, crate::changeset::object_owned_children_fence());
        // Objects are the sole authority: enumerate live objects from the
        // shared store+view scan. The derived `object_index` list is
        // memory-resident only and is never persisted, so reading it from
        // the store would miss every object after a restart.
        let objects =
            crate::storage::state_view::live_objects(&self.store, self.state_view.as_ref())
                .map_err(|error| format!("live object enumeration failed: {error:#}"))?;
        let mut children = BTreeSet::new();
        for (id, object) in &objects {
            if object.owner_kind.owner_object_id() == Some(parent_id.as_str()) {
                children.insert(id.clone());
            }
        }
        Ok(children.into_iter().collect())
    }
}

impl super::MoveRuntime {
    pub(crate) fn dynamic_field_storage_ext(
        &self,
        state_view: Option<crate::StateViewRef>,
        read_trace: Option<Arc<Mutex<BTreeSet<Vec<u8>>>>>,
    ) -> DynamicFieldStorageExt {
        DynamicFieldStorageExt::new(Arc::new(RuntimeDynamicFieldResolver {
            store: self.state.store(),
            state_view,
            read_trace,
        }))
    }

    /// Extension giving `kanari_system::types` natives read access to the
    /// durable witness-claim registry.
    pub(crate) fn claim_witness_ext(
        &self,
        state_view: Option<crate::StateViewRef>,
        read_trace: Option<Arc<Mutex<BTreeSet<Vec<u8>>>>>,
    ) -> ClaimedWitnessesExt {
        ClaimedWitnessesExt::new(Arc::new(RuntimeWitnessClaimResolver {
            store: self.state.store(),
            state_view,
            read_trace,
        }))
    }

    /// Extension giving `kanari_system::dynamic_object_field` natives read
    /// access to the live object-owned child set.
    pub(crate) fn child_index_ext(
        &self,
        state_view: Option<crate::StateViewRef>,
        read_trace: Option<Arc<Mutex<BTreeSet<Vec<u8>>>>>,
    ) -> ChildIndexExt {
        ChildIndexExt::new(Arc::new(RuntimeChildIndexResolver {
            store: self.state.store(),
            state_view,
            read_trace,
        }))
    }

    /// Translate drained witness claims into canonical storage writes.
    pub(crate) fn record_session_metadata_writes(
        &self,
        cs: &mut crate::changeset::ChangeSet,
        claimed_witnesses: BTreeSet<String>,
        state_view: Option<&crate::StateViewRef>,
    ) -> anyhow::Result<()> {
        let store = self.state.store();

        if !claimed_witnesses.is_empty() {
            let mut claimed: BTreeSet<String> =
                load_metadata::<Vec<String>>(&store, state_view, CLAIMED_WITNESSES_KEY)?
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
            claimed.extend(claimed_witnesses);
            let rendered: Vec<String> = claimed.into_iter().collect();
            cs.record_move_write(CLAIMED_WITNESSES_KEY.to_vec(), Some(bcs::to_bytes(&rendered)?));
        }

        Ok(())
    }

    pub(crate) fn get_object_for_execution(
        &self,
        object_id: &str,
        state_view: Option<&crate::StateViewRef>,
    ) -> anyhow::Result<Option<crate::storage::object_storage::StoredObject>> {
        // Single spelling: canonicalize once, probe each layer exactly once.
        let Some(canonical_id) = crate::common::ids::canonical_object_id(object_id) else {
            return Ok(None);
        };
        // Pointer-first through the execution view: a speculative pointer
        // tombstone (delete in this wave) wins over any committed entry,
        // and a speculative pointer names the speculative versioned entry.
        if let Some(view) = state_view
            && let Some(ptr_value) =
                view.get(&crate::common::keys::object_latest_key(&canonical_id))
        {
            return match ptr_value {
                None => Ok(None),
                Some(bytes) => {
                    let version: u64 = bcs::from_bytes(&bytes)?;
                    let versioned_key =
                        crate::common::keys::object_versioned_key(&canonical_id, version);
                    match view.get(&versioned_key) {
                        Some(Some(obj_bytes)) => {
                            let mut object: crate::storage::object_storage::StoredObject =
                                bcs::from_bytes(&obj_bytes)?;
                            anyhow::ensure!(
                                crate::common::ids::canonical_object_id(&object.id).as_deref()
                                    == Some(canonical_id.as_str())
                                    && object.version == version,
                                "Speculative object entry for {canonical_id}@{version} has mismatched payload"
                            );
                            object.normalize_owner();
                            Ok(Some(object))
                        }
                        Some(None) => Ok(None),
                        None => {
                            let store = self.state.store();
                            let mut object = store
                                .load::<crate::storage::object_storage::StoredObject>(
                                    &versioned_key,
                                )?
                                .ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "Latest-version pointer for {canonical_id} names missing version {version}"
                                    )
                                })?;
                            object.normalize_owner();
                            Ok(Some(object))
                        }
                    }
                }
            };
        }

        let store = self.state.store();

        // Versioned authority: a persisted latest pointer names the current
        // immutable entry; serve it (fail-closed if dangling).
        if let Some(version) =
            store.load::<u64>(&crate::common::keys::object_latest_key(&canonical_id))?
        {
            let mut object = store
                .load::<crate::storage::object_storage::StoredObject>(
                    &crate::common::keys::object_versioned_key(&canonical_id, version),
                )?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Latest-version pointer for {canonical_id} names missing version {version}"
                    )
                })?;
            anyhow::ensure!(
                crate::common::ids::canonical_object_id(&object.id).as_deref()
                    == Some(canonical_id.as_str())
                    && object.version == version,
                "Versioned object entry for {canonical_id}@{version} has mismatched payload"
            );
            object.normalize_owner();
            return Ok(Some(object));
        }

        if let Some(mut object) = self.object_storage.get_object(&canonical_id)? {
            object.normalize_owner();
            return Ok(Some(object));
        }

        if let Ok(object_addr) =
            move_core_types::account_address::AccountAddress::from_hex_literal(&canonical_id)
            && let Some(mut object) = self.state.try_get_stored_object(&object_addr)?
        {
            object.normalize_owner();
            return Ok(Some(object));
        }

        Ok(None)
    }

    /// Load declared object snapshots for protocol-level input policy checks.
    pub(crate) fn preload_objects_for_execution(
        &self,
        object_inputs: &[ObjectInput],
        state_view: Option<&crate::StateViewRef>,
    ) -> anyhow::Result<Vec<PolicyObjectSnapshot>> {
        let mut snapshots = Vec::with_capacity(object_inputs.len());
        for input in object_inputs {
            let raw_id = &input.object_ref.object_id;
            if let Some(stored_obj) = self.get_object_for_execution(raw_id, state_view)? {
                let snapshot =
                    PolicyObjectSnapshot { type_name: stored_obj.type_name, data: stored_obj.data };
                snapshots.push(snapshot);
            }
        }

        Ok(snapshots)
    }

    /// Load object IDs passed as raw address arguments for protocol policy.
    ///
    /// Parameters known to be scalar primitives (bool/u8/.../u256) are skipped
    /// because their BCS bytes are never object ids. Object and `address`
    /// parameters still go through the zero-padding path, so stripped display
    /// forms continue to resolve.
    pub(crate) fn preload_object_ids_from_args(
        &self,
        args: &[Vec<u8>],
        scalar_primitive_args: &[bool],
        state_view: Option<&crate::StateViewRef>,
    ) -> anyhow::Result<Vec<PolicyObjectSnapshot>> {
        let mut snapshots = Vec::with_capacity(args.len());
        for (index, arg) in args.iter().enumerate() {
            // Scalar BCS bytes are left untouched by `preprocess_entry_args`.
            // Reinterpreting them as zero-padded addresses only creates
            // guaranteed storage misses for every transaction.
            if scalar_primitive_args.get(index).copied().unwrap_or(false)
                || arg.is_empty()
                || arg.len() > 32
            {
                continue;
            }

            let mut id_bytes = arg.clone();
            if id_bytes.len() < 32 {
                let mut padded = vec![0u8; 32 - id_bytes.len()];
                padded.append(&mut id_bytes);
                id_bytes = padded;
            }

            let Some(object_id) = kanari_types::object::object_id_from_address_bytes(&id_bytes)
            else {
                continue;
            };
            if let Some(stored_obj) = self.get_object_for_execution(&object_id, state_view)? {
                snapshots.push(PolicyObjectSnapshot {
                    type_name: stored_obj.type_name,
                    data: stored_obj.data,
                });
            }
        }

        Ok(snapshots)
    }

    /// Canonical full-hex object id of the deny-list singleton.
    /// Clear staged framework module writes after the checkpoint carrying
    /// them has committed.
    pub fn clear_pending_framework_updates(&self) -> anyhow::Result<()> {
        self.state.clear_pending_framework_updates()
    }

    pub(crate) fn deny_list_singleton_full_id() -> anyhow::Result<String> {
        let addr =
            kanari_types::deny_list::DenyListModule::deny_list_object_id().map_err(|error| {
                kanari_types::error::KanariError::operation_failed_msg(
                    "deny-list singleton object id",
                    error,
                )
            })?;
        Ok(kanari_types::object::object_id_for_address(&addr))
    }

    /// Load the deny-list snapshot used by host-enforced protocol policy.
    pub(crate) fn preload_well_known_singletons(
        &self,
        state_view: Option<&crate::StateViewRef>,
    ) -> anyhow::Result<Option<PolicyObjectSnapshot>> {
        let object_id = Self::deny_list_singleton_full_id()?;
        Ok(self
            .get_object_for_execution(&object_id, state_view)?
            .map(|stored| PolicyObjectSnapshot { type_name: stored.type_name, data: stored.data }))
    }

    /// Check if a struct tag represents a `TreasuryCap` object.
    pub(crate) fn is_treasury_cap_object(&self, struct_tag: &StructTag) -> bool {
        struct_tag.name.as_str() == CoinModule::TREASURY_CAP_STRUCT
    }

    /// Extract total supply from `TreasuryCap` bytes
    pub(crate) fn extract_treasury_total_from_bytes(&self, bytes: &[u8]) -> Option<u64> {
        CoinModule::read_treasury_cap_supply(bytes)
    }
}
