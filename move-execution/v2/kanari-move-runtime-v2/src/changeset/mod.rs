// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Transaction effects expressed as object mutations.
//!
//! A changeset carries created/updated/deleted `StoredObject` data, dynamic
//! fields, Move resources and access keys. Supply, metadata and caps are
//! represented only as objects; no parallel value store is produced.

use kanari_types::event::Event;
use kanari_types::hash::blake3_hex_0x;
use kanari_types::object::IDRecord;
use kanari_types::object::UIDRecord;
use kanari_types::transaction::{
    GasPayment, ObjectChange, ObjectInput, ObjectOwnerKind, ObjectRef,
};
use move_core_types::account_address::AccountAddress;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod changeset_access;
pub use changeset_access::{
    deterministic_access_sets, propagate_untraced_dynamic_field_fence, untraced_dynamic_field_fence,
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
    /// Optional UIDRecord when object follows UID pattern (for ownership tracking)
    pub uid: Option<UIDRecord>,
    /// Optional IDRecord for DEX/DeFi objects that need copyable IDs
    pub id: Option<IDRecord>,
    #[serde(rename = "type")]
    pub type_: String,
    pub data: Vec<u8>,
    pub version: u64,
}

impl CreatedObject {
    /// Returns the owner kind of this object.
    pub fn owner_kind(&self) -> ObjectOwnerKind {
        self.owner_kind.clone()
    }

    /// Returns the hex-encoded Blake3 digest of the object data.
    pub fn digest(&self) -> String {
        blake3_hex_0x(&self.data)
    }

    /// Constructs an ObjectRef for this object with the given id, version, and digest.
    pub fn object_ref(&self, object_id: &str) -> ObjectRef {
        ObjectRef::new(object_id.to_string(), Some(self.version), Some(self.digest()))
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

/// ChangeSet represents all state changes from Move VM execution.
/// This is the canonical output from Move VM that StateManager will apply.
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
    /// Objects created during execution. Each entry is (object_id, CreatedObject)
    pub created_objects: Vec<(String, CreatedObject)>,
    /// Objects deleted during execution. Each entry is object_id
    pub deleted_objects: Vec<String>,
    pub explicit_object_changes: Vec<ObjectChange>,
    /// (object_id, name_bytes, value_bytes)
    pub added_dynamic_fields: Vec<(String, Vec<u8>, Vec<u8>)>,
    /// (object_id, name_bytes)
    pub removed_dynamic_fields: Vec<(String, Vec<u8>)>,
    /// Canonical Move module/resource operations keyed exactly as the shared store.
    /// Some(bytes) is create/modify and None is delete.
    pub move_writes: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// Canonical storage keys read by the Move resolver during this execution.
    /// This is execution metadata and is intentionally not persisted as chain state.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub resolver_reads: BTreeSet<Vec<u8>>,
    /// True when dynamic-field native reads were traced into `resolver_reads`.
    /// Execution metadata only: `serde(skip)` keeps the BCS layout unchanged, and
    /// deserialized changesets default to `false` so they retain the conservative
    /// `df:*` conflict fence.
    #[serde(skip)]
    pub dynamic_field_reads_traced: bool,
    pub gas_used: u64,
    pub success: bool,
    pub error_message: Option<String>,
    /// Explicit amount destroyed by the native burn path. This is protocol
    /// evidence, not an inventory-derived guess: the engine proves the amount
    /// against the canonical `Coin<KANARI>` object before recording it. Kept
    /// last so older BCS payloads still decode with the default zero.
    #[serde(default)]
    pub native_burn_amount: u64,
}

impl ChangeSet {
    fn with_status(gas_used: u64, success: bool, error_message: Option<String>) -> Self {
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
            explicit_object_changes: Vec::new(),
            added_dynamic_fields: Vec::new(),
            removed_dynamic_fields: Vec::new(),
            move_writes: BTreeMap::new(),
            resolver_reads: BTreeSet::new(),
            dynamic_field_reads_traced: false,
            gas_used,
            success,
            error_message,
        }
    }

    /// Creates a new empty ChangeSet with default success status.
    pub fn new() -> Self {
        Self::with_status(0, true, None)
    }

    /// Record an explicit native burn after the engine has proved the amount
    /// against a canonical `Coin<KANARI>` object. Only the native burn path may
    /// call this; Move burns lower the `TreasuryCap` through object writes.
    pub fn record_native_burn(&mut self, amount: u64) {
        self.native_burn_amount = self.native_burn_amount.saturating_add(amount);
    }

    /// Returns true if this ChangeSet contains no side effects.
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
