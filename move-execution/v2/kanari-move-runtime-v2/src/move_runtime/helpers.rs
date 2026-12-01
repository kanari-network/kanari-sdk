// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Internal helper functions for Move execution.

use super::PolicyObjectSnapshot;
use kanari_system_natives::child::{ChildIndexExt, ChildIndexResolver, ChildLinks, children_key};
use kanari_system_natives::dynamic_field::{DynamicFieldResolver, DynamicFieldStorageExt};
use kanari_system_natives::object::LoadedObjectsExt;
use kanari_system_natives::types::{
    CLAIMED_WITNESSES_KEY, ClaimedWitnessesExt, WitnessClaimResolver,
};
use kanari_types::coin::CoinModule;
use kanari_types::transaction::{ObjectInput, ObjectOwnerKind};

use move_core_types::account_address::AccountAddress;
use move_core_types::language_storage::StructTag;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

struct RuntimeDynamicFieldResolver {
    store: Arc<crate::storage::persistent_store::PersistentStore>,
    overlay: Option<crate::StateOverlay>,
    read_trace: Option<Arc<Mutex<BTreeSet<Vec<u8>>>>>,
}

impl RuntimeDynamicFieldResolver {
    fn dynamic_field_key(object_id: &str, name_bytes: &[u8]) -> Vec<u8> {
        crate::common::keys::dynamic_field_key(object_id, name_bytes)
    }

    fn record_read(&self, key: Vec<u8>) {
        if let Some(trace) = &self.read_trace {
            match trace.lock() {
                Ok(mut reads) => {
                    reads.insert(key);
                }
                Err(poisoned) => {
                    poisoned.into_inner().insert(key);
                }
            }
        }
    }
}

impl DynamicFieldResolver for RuntimeDynamicFieldResolver {
    fn get_dynamic_field(
        &self,
        object_id: &str,
        name_bytes: &[u8],
    ) -> Result<Option<Vec<u8>>, String> {
        let key = Self::dynamic_field_key(object_id, name_bytes);
        // Record before the overlay lookup: cache/overlay hits are still reads
        // that must conflict with another transaction writing the same field.
        // Emit both the raw storage spelling and the canonical spelling so a
        // read and a write cannot miss each other through ID aliasing.
        self.record_read(key.clone());
        if let Some(canonical) = crate::common::ids::canonical_object_id(object_id) {
            self.record_read(Self::dynamic_field_key(&canonical, name_bytes));
        }
        if let Some(value) = self.overlay.as_ref().and_then(|overlay| overlay.get(&key)) {
            return match value {
                Some(bytes) => bcs::from_bytes(bytes)
                    .map(Some)
                    .map_err(|error| format!("overlay dynamic-field decode failed: {error}")),
                None => Ok(None),
            };
        }
        self.store
            .load::<Vec<u8>>(&key)
            .map_err(|error| format!("persistent dynamic-field read failed: {error}"))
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
    overlay: Option<&BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
    key: &[u8],
) -> anyhow::Result<Option<T>> {
    let raw: Option<Vec<u8>> = match overlay.and_then(|overlay| overlay.get(key)) {
        Some(Some(bytes)) => Some(bcs::from_bytes(bytes)?),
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
    overlay: Option<crate::StateOverlay>,
}

impl WitnessClaimResolver for RuntimeWitnessClaimResolver {
    fn claimed_witnesses(&self) -> Result<Vec<String>, String> {
        load_metadata::<Vec<String>>(&self.store, self.overlay.as_deref(), CLAIMED_WITNESSES_KEY)
            .map(|claimed| claimed.unwrap_or_default())
            .map_err(|error| format!("persistent witness-claim read failed: {error}"))
    }
}

/// Host view of the persisted child-object link index.
struct RuntimeChildIndexResolver {
    store: Arc<crate::storage::persistent_store::PersistentStore>,
    overlay: Option<crate::StateOverlay>,
}

impl ChildIndexResolver for RuntimeChildIndexResolver {
    fn child_links(&self, parent_hex: &str) -> Result<ChildLinks, String> {
        let key = children_key(parent_hex);
        load_metadata::<ChildLinks>(&self.store, self.overlay.as_deref(), &key)
            .map(|links| links.unwrap_or_default())
            .map_err(|error| format!("persistent child-index read failed: {error}"))
    }
}

impl super::MoveRuntime {
    pub(crate) fn dynamic_field_storage_ext(
        &self,
        overlay: Option<crate::StateOverlay>,
        read_trace: Option<Arc<Mutex<BTreeSet<Vec<u8>>>>>,
    ) -> DynamicFieldStorageExt {
        DynamicFieldStorageExt::new(Arc::new(RuntimeDynamicFieldResolver {
            store: self.state.store(),
            overlay,
            read_trace,
        }))
    }

    /// Extension giving `kanari_system::types` natives read access to the
    /// durable witness-claim registry.
    pub(crate) fn claim_witness_ext(
        &self,
        overlay: Option<crate::StateOverlay>,
    ) -> ClaimedWitnessesExt {
        ClaimedWitnessesExt::new(Arc::new(RuntimeWitnessClaimResolver {
            store: self.state.store(),
            overlay,
        }))
    }

    /// Extension giving `kanari_system::dynamic_object_field` natives read
    /// access to the durable child-object link index.
    pub(crate) fn child_index_ext(&self, overlay: Option<crate::StateOverlay>) -> ChildIndexExt {
        ChildIndexExt::new(Arc::new(RuntimeChildIndexResolver {
            store: self.state.store(),
            overlay,
        }))
    }

    /// Translate this transaction's drained witness-claim and child-link
    /// mutations into canonical storage writes (`ChangeSet::move_writes`), so
    /// they commit with the rest of the changeset exactly once. Base state is
    /// read from the overlay (shadowing the store) so a replayed transaction
    /// merges against the state it observed.
    pub(crate) fn record_session_metadata_writes(
        &self,
        cs: &mut crate::changeset::ChangeSet,
        claimed_witnesses: BTreeSet<String>,
        child_links: Vec<(String, Vec<u8>, Option<Vec<u8>>)>,
        overlay: Option<&BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
    ) -> anyhow::Result<()> {
        let store = self.state.store();

        if !claimed_witnesses.is_empty() {
            let mut claimed: BTreeSet<String> =
                load_metadata::<Vec<String>>(&store, overlay, CLAIMED_WITNESSES_KEY)?
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
            claimed.extend(claimed_witnesses);
            let rendered: Vec<String> = claimed.into_iter().collect();
            cs.record_move_write(CLAIMED_WITNESSES_KEY.to_vec(), Some(bcs::to_bytes(&rendered)?));
        }

        // Apply each parent's ops in call order over its durable base, then
        // write the merged list once per parent.
        let mut parents: Vec<String> = Vec::new();
        for (parent, _, _) in &child_links {
            if !parents.iter().any(|existing| existing == parent) {
                parents.push(parent.clone());
            }
        }
        for parent in parents {
            let key = children_key(&parent);
            let mut links: ChildLinks =
                load_metadata::<ChildLinks>(&store, overlay, &key)?.unwrap_or_default();
            for (_, name, child) in
                child_links.iter().filter(|(op_parent, _, _)| op_parent == &parent)
            {
                links.retain(|(existing, _)| existing != name);
                if let Some(child) = child {
                    links.push((name.clone(), child.clone()));
                }
            }
            cs.record_move_write(key, Some(bcs::to_bytes(&links)?));
        }

        Ok(())
    }

    pub(crate) fn get_object_for_execution(
        &self,
        object_id: &str,
        overlay: Option<&BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
    ) -> anyhow::Result<Option<crate::storage::object_storage::StoredObject>> {
        // Single spelling: canonicalize once, probe each layer exactly once.
        let Some(canonical_id) = crate::common::ids::canonical_object_id(object_id) else {
            return Ok(None);
        };
        let key = crate::common::keys::object_key(&canonical_id);

        if let Some(value) = overlay.and_then(|overlay| overlay.get(&key)) {
            return match value {
                Some(bytes) => {
                    let mut object: crate::storage::object_storage::StoredObject =
                        bcs::from_bytes(bytes)?;
                    object.normalize_owner();
                    Ok(Some(object))
                }
                None => Ok(None),
            };
        }

        if let Some(mut object) = self.object_storage.get_object(&canonical_id)? {
            object.normalize_owner();
            return Ok(Some(object));
        }

        let store = self.state.store();
        if let Some(mut object) =
            store.load::<crate::storage::object_storage::StoredObject>(&key)?
        {
            object.normalize_owner();
            let _ = self.object_storage.store_object(object.clone());
            return Ok(Some(object));
        }

        if let Ok(object_addr) =
            move_core_types::account_address::AccountAddress::from_hex_literal(&canonical_id)
            && let Some(mut object) = self.state.try_get_stored_object(&object_addr)?
        {
            object.normalize_owner();
            let _ = self.object_storage.store_object(object.clone());
            return Ok(Some(object));
        }

        Ok(None)
    }

    /// Resolve one object id and preload it into the session's
    /// `LoadedObjectsExt`, so `borrow_global` natives can see the object
    /// without the transaction declaring it as an object input.
    ///
    /// `object_id` is used verbatim as the extension's lookup key, so each
    /// caller keeps the form its later lookups expect (`input.object_ref.object_id`,
    /// zero-padded full hex, ...). Ids the resolver cannot find are skipped —
    /// the borrow then fails in-VM against undeclared state, as before
    /// preloading existed.
    fn preload_object_entry_keys(
        &self,
        loaded: &mut LoadedObjectsExt,
        lookup_id: &str,
        insert_ids: &[String],
        requested_mutable: bool,
        sender: Option<AccountAddress>,
        overlay: Option<&BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
        origin: &str,
    ) -> anyhow::Result<Option<PolicyObjectSnapshot>> {
        let Some(stored_obj) = self.get_object_for_execution(lookup_id, overlay)? else {
            return Ok(None);
        };
        let can_mutably_borrow = Self::can_mutably_borrow_preloaded_object(
            requested_mutable,
            &stored_obj.type_name,
            &stored_obj.owner_kind,
            stored_obj.owner,
            sender,
        );
        let snapshot =
            PolicyObjectSnapshot { type_name: stored_obj.type_name, data: stored_obj.data };
        for insert_id in insert_ids {
            loaded.insert(
                insert_id.clone(),
                snapshot.type_name.clone(),
                snapshot.data.clone(),
                can_mutably_borrow,
            );
        }
        log::debug!("[RUNTIME] Preloaded {origin} {lookup_id} into LoadedObjectsExt");
        Ok(Some(snapshot))
    }

    fn preload_object_entry(
        &self,
        loaded: &mut LoadedObjectsExt,
        object_id: &str,
        requested_mutable: bool,
        sender: Option<AccountAddress>,
        overlay: Option<&BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
        origin: &str,
    ) -> anyhow::Result<Option<PolicyObjectSnapshot>> {
        self.preload_object_entry_keys(
            loaded,
            object_id,
            &[object_id.to_string()],
            requested_mutable,
            sender,
            overlay,
            origin,
        )
    }

    /// Preload potential object arguments into LoadedObjectsExt before execution
    /// This enables native_borrow_global and borrow_global_mut to resolve objects during VM execution
    pub(crate) fn preload_objects_for_execution(
        &self,
        session: &mut move_vm_runtime::session::Session<
            crate::storage::resolver::KanariMoveResolver,
        >,
        object_inputs: &[ObjectInput],
        sender: Option<AccountAddress>,
        overlay: Option<&BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
    ) -> anyhow::Result<Vec<PolicyObjectSnapshot>> {
        let loaded = session.get_native_extensions().get_mut::<LoadedObjectsExt>();
        let mut snapshots = Vec::with_capacity(object_inputs.len());

        // Runs first, on the freshly created session, so declared object
        // inputs always take precedence over the raw-address and well-known
        // singleton preloads that follow.
        for input in object_inputs {
            let raw_id = &input.object_ref.object_id;
            let canonical_id = crate::common::ids::canonical_object_id_invariant(raw_id);
            // Native borrows use the id spelling supplied by the caller; arg
            // preloads and policy checks use the canonical spelling. Inserting
            // both from one storage read avoids a second load of the same object.
            let insert_ids = if canonical_id == *raw_id {
                vec![canonical_id]
            } else {
                vec![raw_id.clone(), canonical_id]
            };
            if let Some(snapshot) = self.preload_object_entry_keys(
                loaded,
                raw_id,
                &insert_ids,
                input.mutable,
                sender,
                overlay,
                "explicit object input",
            )? {
                snapshots.push(snapshot);
            }
        }

        Ok(snapshots)
    }

    /// Preload object IDs passed as raw address arguments. Raw address args are
    /// allowed to mutably borrow only sender-owned or shared objects; cross-owner
    /// mutable app-object access must be declared through explicit object_inputs
    /// so validation and scheduling can observe the dependency.
    ///
    /// Parameters known to be scalar primitives (bool/u8/.../u256) are skipped
    /// because their BCS bytes are never object ids. Object and `address`
    /// parameters still go through the zero-padding path, so stripped display
    /// forms continue to resolve.
    pub(crate) fn preload_object_ids_from_args(
        &self,
        session: &mut move_vm_runtime::session::Session<
            crate::storage::resolver::KanariMoveResolver,
        >,
        args: &[Vec<u8>],
        scalar_primitive_args: &[bool],
        sender: Option<AccountAddress>,
        overlay: Option<&BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
    ) -> anyhow::Result<Vec<PolicyObjectSnapshot>> {
        let loaded = session.get_native_extensions().get_mut::<LoadedObjectsExt>();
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
            if loaded.get(&object_id).is_some() {
                continue;
            }

            if let Some(snapshot) = self.preload_object_entry(
                loaded,
                &object_id,
                true,
                sender,
                overlay,
                "address-based object argument",
            )? {
                snapshots.push(snapshot);
            }
        }

        Ok(snapshots)
    }

    pub(crate) fn can_mutably_borrow_preloaded_object(
        requested_mutable: bool,
        object_type: &str,
        owner_kind: &ObjectOwnerKind,
        owner: AccountAddress,
        sender: Option<AccountAddress>,
    ) -> bool {
        if !requested_mutable || matches!(owner_kind, ObjectOwnerKind::Immutable) {
            return false;
        }
        if matches!(owner_kind, ObjectOwnerKind::Shared) {
            return true;
        }
        if sender == Some(owner) {
            return true;
        }

        let _ = object_type;
        false
    }

    /// Canonical full-hex object id of the deny-list singleton, matching
    /// native borrow key construction (`0x` + 64 hex digits).
    pub(crate) fn deny_list_singleton_full_id() -> String {
        let addr = kanari_types::deny_list::DenyListModule::deny_list_object_id()
            .expect("deny-list singleton object id from kanari-types is valid");
        kanari_types::object::object_id_for_address(&addr)
    }

    /// Preload well-known system singletons so framework code can borrow them
    /// without the transaction declaring them (e.g.
    /// `kanari_system::deny_list::borrow_singleton()`).
    ///
    /// Read-only: entries are inserted with `requested_mutable = false` and
    /// never overwrite an explicitly declared input, so writes still require
    /// a declared object input. Missing singletons (stores predating genesis
    /// support) are skipped silently; the borrow then fails in-VM as before.
    pub(crate) fn preload_well_known_singletons(
        &self,
        session: &mut move_vm_runtime::session::Session<
            crate::storage::resolver::KanariMoveResolver,
        >,
        overlay: Option<&BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
    ) -> anyhow::Result<Option<PolicyObjectSnapshot>> {
        let object_id = Self::deny_list_singleton_full_id();
        let loaded = session.get_native_extensions().get_mut::<LoadedObjectsExt>();
        if loaded.get(&object_id).is_some() {
            // The singleton was already declared as an input. Read its
            // pre-state once so policy still has an authoritative snapshot.
            let stored = self.get_object_for_execution(&object_id, overlay)?;
            return Ok(stored.map(|stored| PolicyObjectSnapshot {
                type_name: stored.type_name,
                data: stored.data,
            }));
        }
        self.preload_object_entry(loaded, &object_id, false, None, overlay, "well-known singleton")
    }

    /// Check if struct tag represents a treasury resource
    pub(crate) fn is_treasury_resource(&self, struct_tag: &StructTag) -> bool {
        struct_tag.name.as_str() == CoinModule::TREASURY_CAP_STRUCT
    }

    /// Extract total supply from TreasuryCap bytes
    pub(crate) fn extract_treasury_total_from_bytes(&self, bytes: &[u8]) -> Option<u64> {
        CoinModule::read_treasury_cap_supply(bytes)
    }
}
