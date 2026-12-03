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
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

struct RuntimeDynamicFieldResolver {
    store: Arc<crate::storage::persistent_store::PersistentStore>,
    overlay: Option<crate::StateOverlay>,
    read_trace: Option<Arc<Mutex<BTreeSet<Vec<u8>>>>>,
}

impl RuntimeDynamicFieldResolver {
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
        name_type: &str,
        name_bytes: &[u8],
    ) -> Result<Option<ResolvedDynamicField>, String> {
        let parent_id = crate::common::ids::canonical_object_id(object_id)
            .ok_or_else(|| format!("invalid dynamic-field parent id {object_id}"))?;
        let field_id = dynamic_field_object_id(&parent_id, name_type, name_bytes);
        let key = crate::common::keys::object_key(&field_id);
        self.record_read(key.clone());
        let object =
            if let Some(value) = self.overlay.as_ref().and_then(|overlay| overlay.get(&key)) {
                match value {
                    Some(bytes) => Some(
                        bcs::from_bytes::<crate::storage::object_storage::StoredObject>(bytes)
                            .map_err(|error| {
                                format!("overlay dynamic-field object decode failed: {error}")
                            })?,
                    ),
                    None => None,
                }
            } else {
                self.store.load::<crate::storage::object_storage::StoredObject>(&key).map_err(
                    |error| format!("persistent dynamic-field object read failed: {error}"),
                )?
            };
        let Some(object) = object else {
            return Ok(None);
        };
        if object.id != field_id
            || object.owner_kind
                != kanari_types::transaction::ObjectOwnerKind::object_owner(parent_id.clone())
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

/// Host view of live object-owned children.
struct RuntimeChildIndexResolver {
    store: Arc<crate::storage::persistent_store::PersistentStore>,
    overlay: Option<crate::StateOverlay>,
}

impl ChildIndexResolver for RuntimeChildIndexResolver {
    fn child_ids(&self, parent_id: &str) -> Result<Vec<String>, String> {
        let parent_id = crate::common::ids::canonical_object_id(parent_id)
            .ok_or_else(|| format!("invalid child parent id {parent_id}"))?;
        let object_ids = match self
            .overlay
            .as_deref()
            .and_then(|overlay| overlay.get(b"object_index".as_slice()))
        {
            Some(Some(bytes)) => bcs::from_bytes::<Vec<String>>(bytes)
                .map_err(|error| format!("overlay object index decode failed: {error}"))?,
            Some(None) => Vec::new(),
            None => self
                .store
                .load::<Vec<String>>(b"object_index")
                .map_err(|error| format!("persistent object index read failed: {error}"))?
                .unwrap_or_default(),
        };
        let mut children = BTreeSet::new();
        for id in object_ids {
            let Some(id) = crate::common::ids::canonical_object_id(&id) else {
                continue;
            };
            let key = crate::common::keys::object_key(&id);
            let object = match self.overlay.as_deref().and_then(|overlay| overlay.get(&key)) {
                Some(Some(bytes)) => Some(
                    bcs::from_bytes::<crate::storage::object_storage::StoredObject>(bytes)
                        .map_err(|error| format!("overlay child object decode failed: {error}"))?,
                ),
                Some(None) => None,
                None => self
                    .store
                    .load::<crate::storage::object_storage::StoredObject>(&key)
                    .map_err(|error| format!("persistent child object read failed: {error}"))?,
            };
            if object.is_some_and(|object| {
                object.owner_kind.owner_object_id() == Some(parent_id.as_str())
            }) {
                children.insert(id);
            }
        }
        Ok(children.into_iter().collect())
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
    /// access to the live object-owned child set.
    pub(crate) fn child_index_ext(&self, overlay: Option<crate::StateOverlay>) -> ChildIndexExt {
        ChildIndexExt::new(Arc::new(RuntimeChildIndexResolver {
            store: self.state.store(),
            overlay,
        }))
    }

    /// Translate drained witness claims into canonical storage writes.
    pub(crate) fn record_session_metadata_writes(
        &self,
        cs: &mut crate::changeset::ChangeSet,
        claimed_witnesses: BTreeSet<String>,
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

    /// Load declared object snapshots for protocol-level input policy checks.
    pub(crate) fn preload_objects_for_execution(
        &self,
        object_inputs: &[ObjectInput],
        overlay: Option<&BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
    ) -> anyhow::Result<Vec<PolicyObjectSnapshot>> {
        let mut snapshots = Vec::with_capacity(object_inputs.len());
        for input in object_inputs {
            let raw_id = &input.object_ref.object_id;
            if let Some(stored_obj) = self.get_object_for_execution(raw_id, overlay)? {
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
        overlay: Option<&BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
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
            if let Some(stored_obj) = self.get_object_for_execution(&object_id, overlay)? {
                snapshots.push(PolicyObjectSnapshot {
                    type_name: stored_obj.type_name,
                    data: stored_obj.data,
                });
            }
        }

        Ok(snapshots)
    }

    /// Canonical full-hex object id of the deny-list singleton.
    pub(crate) fn deny_list_singleton_full_id() -> String {
        let addr = kanari_types::deny_list::DenyListModule::deny_list_object_id()
            .expect("deny-list singleton object id from kanari-types is valid");
        kanari_types::object::object_id_for_address(&addr)
    }

    /// Load the deny-list snapshot used by host-enforced protocol policy.
    pub(crate) fn preload_well_known_singletons(
        &self,
        overlay: Option<&BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
    ) -> anyhow::Result<Option<PolicyObjectSnapshot>> {
        let object_id = Self::deny_list_singleton_full_id();
        Ok(self
            .get_object_for_execution(&object_id, overlay)?
            .map(|stored| PolicyObjectSnapshot { type_name: stored.type_name, data: stored.data }))
    }

    /// Check if a struct tag represents a TreasuryCap object.
    pub(crate) fn is_treasury_cap_object(&self, struct_tag: &StructTag) -> bool {
        struct_tag.name.as_str() == CoinModule::TREASURY_CAP_STRUCT
    }

    /// Extract total supply from TreasuryCap bytes
    pub(crate) fn extract_treasury_total_from_bytes(&self, bytes: &[u8]) -> Option<u64> {
        CoinModule::read_treasury_cap_supply(bytes)
    }
}
