// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Transaction effects expressed as object mutations.
//!
//! A changeset carries created/updated/deleted `StoredObject` data, dynamic
//! fields and access keys. Supply, metadata and caps are
//! represented only as objects; no parallel value store is produced.

use crate::storage::object_storage::StoredObject;
use kanari_types::event::Event;
use kanari_types::object::{
    IDRecord, INITIAL_OBJECT_VERSION, NEW_OBJECT_VERSION_PLACEHOLDER, UIDRecord,
};
use kanari_types::transaction::{
    GasPayment, ObjectChange, ObjectInput, ObjectOwnerKind, ObjectRef, object_digest_v1,
};
use move_core_types::account_address::AccountAddress;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod changeset_access;
pub use changeset_access::{
    deterministic_access_sets, object_owned_children_fence, propagate_untraced_dynamic_field_fence,
    untraced_dynamic_field_fence,
};
mod changeset_effects;
mod changeset_gas;
mod changeset_merge;
mod changeset_transfers;

/// Created object information captured from Move VM write-sets
#[derive(Debug, Clone, Serialize, Deserialize)]
#[must_use]
pub struct CreatedObject {
    pub owner: AccountAddress,
    pub owner_kind: ObjectOwnerKind,
    /// Optional `UIDRecord` when object follows UID pattern (for ownership tracking)
    pub uid: Option<UIDRecord>,
    /// Optional `IDRecord` for DEX/DeFi objects that need copyable IDs
    pub id: Option<IDRecord>,
    #[serde(rename = "type")]
    pub type_name: String,
    pub data: Vec<u8>,
    pub version: u64,
}

impl CreatedObject {
    /// Returns the owner kind of this object.
    #[must_use]
    pub fn owner_kind(&self) -> ObjectOwnerKind {
        self.owner_kind.clone()
    }

    /// Canonical version for this newly created object. Producers that did
    /// not assign a version leave `NEW_OBJECT_VERSION_PLACEHOLDER`, which
    /// materializes as `INITIAL_OBJECT_VERSION` everywhere.
    #[must_use]
    pub fn initial_version(&self) -> u64 {
        if self.version == NEW_OBJECT_VERSION_PLACEHOLDER {
            INITIAL_OBJECT_VERSION
        } else {
            self.version
        }
    }

    /// Canonical object digest over the full mutable object state.
    ///
    /// Commits to version + owner + type + data (see
    /// [`kanari_types::transaction::object_digest_v1`]). This intentionally
    /// differs from a payload-only hash: a transfer changes the digest even
    /// when the payload bytes are unchanged. Uses the canonical version so a
    /// placeholder never reports a ref that does not exist in state.
    #[must_use]
    pub fn digest(&self, object_id: &str) -> String {
        object_digest_v1(
            object_id,
            self.initial_version(),
            &self.owner_kind,
            &self.type_name,
            &self.data,
        )
    }

    /// Constructs an `ObjectRef` for this object with the given id and the
    /// canonical (post-materialization) version.
    #[must_use]
    pub fn object_ref(&self, object_id: &str) -> ObjectRef {
        ObjectRef::new(object_id.to_string(), self.initial_version(), self.digest(object_id))
    }

    /// The canonical stored-object form of this created object. This is the
    /// single conversion point from VM write-set objects to stored objects;
    /// callers that need a different version pass it explicitly.
    #[must_use]
    pub fn to_stored_object(&self, object_id: &str, version: u64) -> StoredObject {
        StoredObject {
            id: object_id.to_string(),
            owner: self.owner,
            owner_kind: self.owner_kind.clone(),
            type_name: self.type_name.clone(),
            data: self.data.clone(),
            version,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DynamicFieldWrite {
    pub parent_id: String,
    pub name_bytes: Vec<u8>,
    pub name_type: String,
    pub value_type: String,
    pub value_bytes: Vec<u8>,
    /// In-memory only: resolved field-object version for versioned conflict refs.
    #[serde(default, skip)]
    pub field_object_version: Option<u64>,
}

impl DynamicFieldWrite {
    /// True for dynamic-object-field entries (`Wrapper<Name>` key), where the
    /// stored value is itself a first-class object that must be materialized.
    #[must_use]
    pub fn is_dynamic_object_field(&self) -> bool {
        crate::dynamic_object::is_dynamic_object_field_name_type(&self.name_type)
    }

    /// Child object address embedded in a DOF value (the value's UID).
    #[must_use]
    pub fn child_object_id(&self) -> Option<String> {
        if !self.is_dynamic_object_field() {
            return None;
        }
        crate::dynamic_object::child_object_id_from_value_bytes(&self.value_bytes)
    }

    /// Canonical id of the `Field<Name, Value>` object that backs this write.
    #[must_use]
    pub fn field_object_id(&self) -> Option<String> {
        let parent_id = crate::common::ids::canonical_object_id(&self.parent_id)?;
        Some(kanari_system_natives::dynamic_field::dynamic_field_object_id(
            &parent_id,
            &self.name_type,
            &self.name_bytes,
        ))
    }

    /// Complete `Field<Name, Value>` object this write produces at `version`.
    ///
    /// The payload mirrors `StateManager::apply_dynamic_fields`: the field's own
    /// 32-byte UID, the serialized name, then the serialized value. Keeping the
    /// construction here means effects and state apply cannot drift.
    #[must_use]
    pub fn field_object(&self, version: u64) -> Option<(String, CreatedObject)> {
        let parent_id = crate::common::ids::canonical_object_id(&self.parent_id)?;
        let parent = AccountAddress::from_hex_literal(&parent_id).ok()?;
        let field_id = self.field_object_id()?;
        let field_address = AccountAddress::from_hex_literal(&field_id).ok()?;
        let type_name = kanari_system_natives::dynamic_field::dynamic_field_type_name(
            &self.name_type,
            &self.value_type,
        );
        let mut data = field_address.as_ref().to_vec();
        data.extend_from_slice(&self.name_bytes);
        data.extend_from_slice(&self.value_bytes);
        Some((
            field_id,
            CreatedObject {
                owner: parent,
                owner_kind: ObjectOwnerKind::object_owner(parent_id),
                uid: Some(UIDRecord::new(field_address)),
                id: None,
                type_name,
                data,
                version,
            },
        ))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DynamicFieldRemoval {
    pub parent_id: String,
    pub name_bytes: Vec<u8>,
    pub name_type: String,
    /// In-memory only: removal-time value type (used for DOF child cleanup).
    #[serde(default, skip)]
    pub value_type: Option<String>,
    /// In-memory only: removal-time serialized value bytes (used for DOF child cleanup).
    #[serde(default, skip)]
    pub value_bytes: Option<Vec<u8>>,
    /// In-memory only: resolved field-object version for versioned conflict refs.
    #[serde(default, skip)]
    pub field_object_version: Option<u64>,
}

impl DynamicFieldRemoval {
    /// Canonical id of the `Field<Name, Value>` object removed by this write.
    #[must_use]
    pub fn field_object_id(&self) -> Option<String> {
        let parent_id = crate::common::ids::canonical_object_id(&self.parent_id)?;
        Some(kanari_system_natives::dynamic_field::dynamic_field_object_id(
            &parent_id,
            &self.name_type,
            &self.name_bytes,
        ))
    }
}

/// Canonical state keys observed or modified by one transaction execution.
///
/// Keys are deterministic byte strings rather than storage pointers so every
/// validator derives exactly the same conflict decision. The manifest is
/// intentionally conservative: an unclassified write is represented by a
/// dedicated key, which serializes it rather than risking a false negative.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StateAccessSet {
    pub reads: BTreeSet<Vec<u8>>,
    pub writes: BTreeSet<Vec<u8>>,
}

impl StateAccessSet {
    /// Returns true if this access set conflicts with another (writes overlap with reads or writes).
    ///
    /// The scheduler compares one transaction against an accumulated batch
    /// manifest that grows with every member. Iterating the accumulated writes
    /// every time is quadratic, so both overlap checks iterate the smaller side
    /// and probe the other set. The predicate is unchanged; only the traversal
    /// order differs.
    #[must_use]
    pub fn conflicts_with(&self, other: &Self) -> bool {
        let other_reads_and_writes = other.reads.len().saturating_add(other.writes.len());
        let writes_conflict = if self.writes.len() <= other_reads_and_writes {
            self.writes.iter().any(|key| other.reads.contains(key) || other.writes.contains(key))
        } else {
            other.reads.iter().any(|key| self.writes.contains(key))
                || other.writes.iter().any(|key| self.writes.contains(key))
        };
        if writes_conflict {
            return true;
        }

        if other.writes.len() <= self.reads.len() {
            other.writes.iter().any(|key| self.reads.contains(key))
        } else {
            self.reads.iter().any(|key| other.writes.contains(key))
        }
    }

    pub(crate) fn read(&mut self, key: impl Into<Vec<u8>>) {
        self.reads.insert(key.into());
    }

    pub(crate) fn write(&mut self, key: impl Into<Vec<u8>>) {
        self.writes.insert(key.into());
    }
}

/// `ChangeSet` represents all state changes from Move VM execution.
/// This is the canonical output from Move VM that `StateManager` will apply.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[must_use]
pub struct ChangeSet {
    /// Canonical ids of the DAO-owned fee `Coin<T>` objects created by these
    /// effects. These are object references, not fee metadata: the amounts,
    /// recipients and settlement coins are all read from the referenced objects.
    #[serde(default)]
    pub gas_fee_coins: Vec<String>,
    pub events: Vec<Event>,
    pub input_objects: Vec<ObjectInput>,
    pub shared_inputs: Vec<ObjectRef>,
    pub immutable_inputs: Vec<ObjectRef>,
    pub gas_payment: Option<GasPayment>,
    pub gas_object_refs: Vec<ObjectRef>,
    /// Objects created during execution. Each entry is (`object_id`, `CreatedObject`)
    pub created_objects: Vec<(String, CreatedObject)>,
    /// Objects deleted during execution. Each entry is `object_id`
    pub deleted_objects: Vec<String>,
    /// Full refs observed before these objects were mutated or deleted.
    /// Execution-only metadata; it is not part of the serialized changeset.
    #[serde(skip)]
    pub previous_object_refs: BTreeMap<String, ObjectRef>,
    pub explicit_object_changes: Vec<ObjectChange>,
    /// Dynamic fields represented as object-owned `Field<Name, Value>` objects.
    pub added_dynamic_fields: Vec<DynamicFieldWrite>,
    pub removed_dynamic_fields: Vec<DynamicFieldRemoval>,
    /// Canonical Move module and system-metadata operations keyed as the shared store.
    /// Some(bytes) is create/modify and None is delete.
    pub move_writes: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// Canonical storage keys read by the Move resolver during this execution.
    /// This is execution metadata and is intentionally not persisted as chain state.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub resolver_reads: BTreeSet<Vec<u8>>,
    /// True when dynamic-field native reads were traced into `resolver_reads`.
    /// Execution metadata only: `serde(skip)` keeps the BCS layout unchanged, and
    /// deserialized changesets default to `false` so they retain the conservative
    /// `dynamic_field:*` conflict fence.
    #[serde(skip)]
    pub dynamic_field_reads_traced: bool,
    /// Object ids consumed by value during this execution (entry parameters
    /// taken by value, not by reference). Execution metadata only: the PTB
    /// executor uses it to enforce argument linearity across commands.
    #[serde(skip)]
    pub consumed_objects: Vec<String>,
    pub gas_used: u64,
    pub success: bool,
    pub error_message: Option<String>,
    /// Explicit amount destroyed by the native burn path. This is protocol
    /// evidence, not an inventory-derived guess: the engine proves the amount
    /// against the canonical `Coin<KANARI>` object before recording it. Kept
    /// last so older BCS payloads still decode with the default zero.
    #[serde(default)]
    pub native_burn_amount: u64,
    /// Entry-function return values (BCS bytes per value), captured for PTB
    /// `Result`/`NestedResult` threading. Execution-only metadata like
    /// `previous_object_refs`: not persisted, BCS layout unchanged.
    #[serde(skip)]
    pub return_values: Vec<Vec<u8>>,
    /// Per-return-value element BCS bytes for vector returns (parallel to
    /// `return_values`; empty for non-vector returns), split with layout
    /// knowledge at execution time so variable-size elements can be
    /// threaded exactly. Same execution-only treatment as `return_values`.
    #[serde(skip)]
    pub return_value_elements: Vec<Vec<Vec<u8>>>,
    /// Gas objects whose entire balance was consumed by burn + fee in the
    /// native burn path. The apply-side gas debit must skip them: the object
    /// no longer exists and the fee was already accounted. Execution-only
    /// metadata like `consumed_objects`.
    #[serde(skip)]
    pub settled_gas_objects: BTreeSet<String>,
    /// Full refs observed for objects deleted by this changeset.
    /// Execution-only metadata like `previous_object_refs`: `serde(skip)`
    /// keeps the BCS layout unchanged (a trailing defaulted field still
    /// fails BCS decoding at EOF), and deserialized changesets fall back to
    /// `previous_object_refs` / explicit deleted changes for the same refs.
    /// Empty when no source resolved a deleted object's version.
    #[serde(skip)]
    pub deleted_object_refs: Vec<ObjectRef>,
    /// Per-deletion index write keys captured at execution time:
    /// `(canonical deleted id, Some(access write key))` for the owner/parent
    /// index the deletion mutates, or `(id, None)` when the deletion mutates
    /// no owner/child index (shared objects). When every deletion in a
    /// changeset has an entry here, the access manifest emits these exact
    /// keys instead of the coarse global owner/children fences.
    /// Execution-only metadata like `deleted_object_refs`.
    #[serde(skip)]
    pub deleted_object_index_keys: Vec<(String, Option<Vec<u8>>)>,
}

impl ChangeSet {
    const fn with_status(gas_used: u64, success: bool, error_message: Option<String>) -> Self {
        Self {
            gas_fee_coins: Vec::new(),
            native_burn_amount: 0,
            events: Vec::new(),
            input_objects: Vec::new(),
            shared_inputs: Vec::new(),
            immutable_inputs: Vec::new(),
            gas_payment: None,
            gas_object_refs: Vec::new(),
            created_objects: Vec::new(),
            deleted_objects: Vec::new(),
            previous_object_refs: BTreeMap::new(),
            explicit_object_changes: Vec::new(),
            added_dynamic_fields: Vec::new(),
            removed_dynamic_fields: Vec::new(),
            move_writes: BTreeMap::new(),
            resolver_reads: BTreeSet::new(),
            dynamic_field_reads_traced: false,
            consumed_objects: Vec::new(),
            gas_used,
            success,
            error_message,
            return_values: Vec::new(),
            return_value_elements: Vec::new(),
            settled_gas_objects: BTreeSet::new(),
            deleted_object_refs: Vec::new(),
            deleted_object_index_keys: Vec::new(),
        }
    }

    /// Creates a new empty `ChangeSet` with default success status.
    pub const fn new() -> Self {
        Self::with_status(0, true, None)
    }

    /// Record an explicit native burn after the engine has proved the amount
    /// against a canonical `Coin<KANARI>` object. Only the native burn path may
    /// call this; Move burns lower the `TreasuryCap` through object writes.
    pub const fn record_native_burn(&mut self, amount: u64) {
        self.native_burn_amount = self.native_burn_amount.saturating_add(amount);
    }

    /// Returns true if this `ChangeSet` contains no side effects.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.gas_fee_coins.is_empty()
            && self.native_burn_amount == 0
            && self.events.is_empty()
            && self.input_objects.is_empty()
            && self.shared_inputs.is_empty()
            && self.immutable_inputs.is_empty()
            && self.gas_payment.is_none()
            && self.gas_object_refs.is_empty()
            && self.created_objects.is_empty()
            && self.deleted_objects.is_empty()
            && self.deleted_object_refs.is_empty()
            && self.deleted_object_index_keys.is_empty()
            && self.explicit_object_changes.is_empty()
            && self.added_dynamic_fields.is_empty()
            && self.removed_dynamic_fields.is_empty()
            && self.move_writes.is_empty()
            && self.gas_used == 0
            && self.success
            && self.error_message.is_none()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/changeset_tests.rs"]
mod tests;
