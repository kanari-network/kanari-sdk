// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Object changes, effects, and recorded writes on a changeset.

use crate::changeset::{ChangeSet, CreatedObject};
use kanari_types::coin::CoinModule;
use kanari_types::collection::{CollectionModule, NftCapRecord};
use kanari_types::event::Event;
use kanari_types::hash::blake3;
use kanari_types::layout::{MOVE_U64_BYTES, MOVE_UID_BYTES};
use kanari_types::object::{IDRecord, INITIAL_OBJECT_VERSION, UIDRecord, object_id_for_address};
use kanari_types::transaction::{
    GasPayment, ObjectChange, ObjectChangeKind, ObjectGraphEdge, ObjectGraphEdgeKind, ObjectInput,
    ObjectOwnerKind, TransactionEffects,
};
use move_core_types::account_address::AccountAddress;

impl ChangeSet {
    const fn input_edge_relation(change_type: &ObjectChangeKind) -> ObjectGraphEdgeKind {
        match change_type {
            ObjectChangeKind::Created => ObjectGraphEdgeKind::InputCreate,
            ObjectChangeKind::Mutated => ObjectGraphEdgeKind::InputMutate,
            ObjectChangeKind::Deleted => ObjectGraphEdgeKind::InputDelete,
            ObjectChangeKind::Transferred => ObjectGraphEdgeKind::InputTransfer,
        }
    }

    const fn shared_input_edge_relation(change_type: &ObjectChangeKind) -> ObjectGraphEdgeKind {
        match change_type {
            ObjectChangeKind::Created => ObjectGraphEdgeKind::SharedInputCreate,
            ObjectChangeKind::Mutated => ObjectGraphEdgeKind::SharedInputMutate,
            ObjectChangeKind::Deleted => ObjectGraphEdgeKind::SharedInputDelete,
            ObjectChangeKind::Transferred => ObjectGraphEdgeKind::SharedInputTransfer,
        }
    }

    const fn immutable_input_edge_relation(change_type: &ObjectChangeKind) -> ObjectGraphEdgeKind {
        match change_type {
            ObjectChangeKind::Created => ObjectGraphEdgeKind::ImmutableInputCreate,
            ObjectChangeKind::Mutated => ObjectGraphEdgeKind::ImmutableInputMutate,
            ObjectChangeKind::Deleted => ObjectGraphEdgeKind::ImmutableInputDelete,
            ObjectChangeKind::Transferred => ObjectGraphEdgeKind::ImmutableInputTransfer,
        }
    }

    const fn gas_edge_relation(change_type: &ObjectChangeKind) -> ObjectGraphEdgeKind {
        match change_type {
            ObjectChangeKind::Created => ObjectGraphEdgeKind::GasCreate,
            ObjectChangeKind::Mutated => ObjectGraphEdgeKind::GasMutate,
            ObjectChangeKind::Deleted => ObjectGraphEdgeKind::GasDelete,
            ObjectChangeKind::Transferred => ObjectGraphEdgeKind::GasTransfer,
        }
    }

    /// Appends an event to this `ChangeSet`.
    pub fn add_event(&mut self, event: Event) {
        self.events.push(event);
    }

    /// Records a Move module/resource write or deletion.
    pub fn record_move_write(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        self.move_writes.insert(key, value);
    }

    /// Records an object deletion by canonical ID. A deletion overrides any
    /// earlier writeback of the same object in this changeset.
    pub fn add_deleted_object(&mut self, object_id: String) {
        let canonical_id = Self::canonicalize_object_id(&object_id);
        self.created_objects
            .retain(|(created_id, _)| Self::canonicalize_object_id(created_id) != canonical_id);
        self.deleted_object_refs.retain(|object_ref| {
            Self::canonicalize_object_id(&object_ref.object_id) != canonical_id
        });
        if !self.deleted_objects.iter().any(|deleted_id| deleted_id == &canonical_id) {
            self.deleted_objects.push(canonical_id);
        }
    }

    /// Records an object deletion together with the full ref observed for it
    /// before deletion. The bare ID is recorded as well (apply and supply
    /// accounting key on it); the ref carries the versioned identity used by
    /// access sets and effects. A deletion overrides any earlier writeback.
    pub fn add_deleted_object_ref(&mut self, mut object_ref: kanari_types::transaction::ObjectRef) {
        let canonical_id = Self::canonicalize_object_id(&object_ref.object_id);
        object_ref.object_id = canonical_id.clone();
        self.created_objects
            .retain(|(created_id, _)| Self::canonicalize_object_id(created_id) != canonical_id);
        if !self.deleted_objects.iter().any(|deleted_id| deleted_id == &canonical_id) {
            self.deleted_objects.push(canonical_id.clone());
        }
        if let Some(existing) = self
            .deleted_object_refs
            .iter_mut()
            .find(|existing| Self::canonicalize_object_id(&existing.object_id) == canonical_id)
        {
            *existing = object_ref;
        } else {
            self.deleted_object_refs.push(object_ref);
        }
    }

    /// Record the exact owner/parent index write key for one deletion
    /// (`None` = deletion mutates no owner/child index, e.g. shared objects).
    /// Re-recording replaces the previous entry for the same object.
    pub fn record_deleted_object_index_key(&mut self, object_id: &str, key: Option<Vec<u8>>) {
        let canonical_id = Self::canonicalize_object_id(object_id);
        if let Some(existing) = self
            .deleted_object_index_keys
            .iter_mut()
            .find(|(id, _)| Self::canonicalize_object_id(id) == canonical_id)
        {
            existing.1 = key;
        } else {
            self.deleted_object_index_keys.push((canonical_id, key));
        }
    }

    /// The full ref known for a deleted object, if any: an explicitly
    /// recorded deleted ref first, then the pre-mutation ref captured during
    /// loading/application.
    #[must_use]
    pub fn deleted_object_ref(
        &self,
        object_id: &str,
    ) -> Option<&kanari_types::transaction::ObjectRef> {
        let canonical_id = Self::canonicalize_object_id(object_id);
        self.deleted_object_refs
            .iter()
            .find(|object_ref| Self::canonicalize_object_id(&object_ref.object_id) == canonical_id)
            .or_else(|| self.previous_object_refs.get(&canonical_id))
            .or_else(|| {
                self.explicit_object_changes
                    .iter()
                    .find(|change| {
                        change.change_type == ObjectChangeKind::Deleted
                            && Self::canonicalize_object_id(&change.object_ref.object_id)
                                == canonical_id
                    })
                    .map(|change| &change.object_ref)
            })
    }

    /// Creates or updates the canonical `TreasuryCap<T>` object for a token.
    ///
    /// Supply is only ever changed by that object. There is no scalar hint: the
    /// object bytes are the authority read by `issued_supply_for_token()`.
    pub fn add_treasury(&mut self, owner: AccountAddress, token_type: String, total_supply: u64) {
        let normalized = CoinModule::normalize_token_type(&token_type);
        let cap_address = CoinModule::treasury_cap_address(&normalized);
        let object_id = cap_address.to_hex_literal();

        let mut data = Vec::with_capacity(MOVE_UID_BYTES + MOVE_U64_BYTES);
        data.extend_from_slice(cap_address.as_ref());
        data.extend_from_slice(&total_supply.to_le_bytes());

        self.add_created_object(
            owner,
            CoinModule::treasury_cap_type(&normalized),
            data,
            INITIAL_OBJECT_VERSION,
            None,
            None,
            Some(object_id),
        );
    }

    /// Creates or updates the canonical `NftCap` object for a collection.
    ///
    /// The cap is a regular owned object: its `UID` address is the object id,
    /// its BCS bytes are the object data, and its owner is the address that
    /// holds minting authority.
    pub fn add_nft_cap(&mut self, owner: AccountAddress, cap: NftCapRecord) {
        let object_id = cap.object_id();
        let mut data = Vec::with_capacity(2 * MOVE_UID_BYTES + 2 * MOVE_U64_BYTES);
        data.extend_from_slice(cap.id.address().as_ref());
        data.extend_from_slice(&cap.remaining.to_le_bytes());
        data.extend_from_slice(&cap.issued_counter.to_le_bytes());
        data.extend_from_slice(cap.collection_id.as_ref());

        self.add_created_object(
            owner,
            CollectionModule::nft_cap_type(),
            data,
            INITIAL_OBJECT_VERSION,
            Some(cap.id.clone()),
            None,
            Some(object_id),
        );
    }

    /// Records a newly created object with owner, type, data, and optional UID/ID records.
    pub fn add_created_object(
        &mut self,
        owner: AccountAddress,
        type_name: String,
        data: Vec<u8>,
        version: u64,
        uid: Option<UIDRecord>,
        id: Option<IDRecord>,
        object_id: Option<String>,
    ) {
        let canonical_id = if let Some(id) = &object_id {
            Self::canonicalize_object_id(id)
        } else if let Some(ref u) = uid {
            object_id_for_address(&u.address())
        } else if let Some(ref i) = id {
            object_id_for_address(&i.address())
        } else {
            let mut input = Vec::new();
            input.extend_from_slice(owner.as_ref());
            input.extend_from_slice(type_name.as_bytes());
            let hash = blake3(&input);
            object_id_for_address(&AccountAddress::new(hash))
        };

        if let Some((_, existing_obj)) =
            self.created_objects.iter_mut().find(|(id, _)| id == &canonical_id)
        {
            if object_id_for_address(&owner) != canonical_id && existing_obj.owner != owner {
                existing_obj.owner = owner;
                // Keep the two ownership views in sync; readers differ on
                // which one they consult.
                existing_obj.owner_kind = ObjectOwnerKind::address_owner(&owner);
            }
            existing_obj.data = data;
            existing_obj.version = version;
            existing_obj.type_name = type_name.clone();
            if let Some(u) = uid {
                existing_obj.uid = Some(u);
            }
            if let Some(i) = id {
                existing_obj.id = Some(i);
            }
        } else {
            self.created_objects.push((
                canonical_id,
                CreatedObject {
                    owner,
                    uid,
                    id,
                    owner_kind: ObjectOwnerKind::address_owner(&owner),
                    type_name,
                    data,
                    version,
                },
            ));
        }
    }

    /// Computes the list of object changes from created and deleted objects.
    #[must_use]
    pub fn object_changes(&self) -> Vec<ObjectChange> {
        if !self.explicit_object_changes.is_empty() {
            return self.explicit_object_changes.clone();
        }
        let mut changes = Vec::new();

        for (object_id, created) in &self.created_objects {
            // NOTE: version <= INITIAL_OBJECT_VERSION is a heuristic to
            // distinguish Created vs Mutated. Objects created by
            // parse_move_changeset start at NEW_OBJECT_VERSION_PLACEHOLDER.
            // Objects created by upsert_created_object use existing.version + 1.
            // A re-created object after deletion would start at the initial
            // version again, but this is extremely rare in practice. A proper
            // fix would add an explicit `is_new` flag to CreatedObject.
            let change_type = if created.version <= INITIAL_OBJECT_VERSION {
                ObjectChangeKind::Created
            } else {
                ObjectChangeKind::Mutated
            };

            // New coins carry what the recipient received; mutated
            // remainders carry no transferred amount.
            let amount = match change_type {
                ObjectChangeKind::Created => {
                    CoinModule::coin_balance_from_object(&created.type_name, &created.data)
                }
                _ => None,
            };
            changes.push(ObjectChange {
                change_type: change_type.clone(),
                object_ref: created.object_ref(object_id),
                previous_object_ref: match change_type {
                    ObjectChangeKind::Created => None,
                    _ => self.previous_object_refs.get(object_id).cloned(),
                },
                type_name: Some(created.type_name.clone()),
                owner: Some(created.owner_kind()),
                previous_owner: None,
                previous_version: match change_type {
                    ObjectChangeKind::Created => None,
                    _ => created.version.checked_sub(1),
                },
                amount,
            });
        }

        for object_id in &self.deleted_objects {
            let Some(previous_object_ref) = self.deleted_object_ref(object_id).cloned() else {
                continue;
            };
            let previous_version = Some(previous_object_ref.version);
            changes.push(ObjectChange {
                change_type: ObjectChangeKind::Deleted,
                object_ref: previous_object_ref.clone(),
                previous_object_ref: Some(previous_object_ref),
                type_name: None,
                owner: None,
                previous_owner: None,
                previous_version,
                amount: None,
            });
        }

        // Dynamic-field writes are real object-owned `Field<Name, Value>`
        // objects. Surface them here so transaction effects report the complete
        // object set even when the engine did not pre-annotate explicit
        // changes.
        for field in &self.added_dynamic_fields {
            let Some((field_id, mut object)) = field.field_object(INITIAL_OBJECT_VERSION) else {
                continue;
            };
            if self.created_objects.iter().any(|(id, _)| id == &field_id) {
                continue;
            }
            let previous = self.previous_object_refs.get(&field_id).cloned();
            let change_type = if previous.is_some() {
                ObjectChangeKind::Mutated
            } else {
                ObjectChangeKind::Created
            };
            if let Some(previous) = &previous {
                object.version = previous.version.saturating_add(1);
            }
            changes.push(ObjectChange {
                change_type,
                object_ref: object.object_ref(&field_id),
                previous_object_ref: previous.clone(),
                type_name: Some(object.type_name.clone()),
                owner: Some(object.owner_kind),
                previous_owner: None,
                previous_version: previous.as_ref().map(|reference| reference.version),
                amount: None,
            });
        }

        for field in &self.removed_dynamic_fields {
            let Some(field_id) = field.field_object_id() else {
                continue;
            };
            if let Some(previous_object_ref) = self.previous_object_refs.get(&field_id).cloned() {
                changes.push(ObjectChange {
                    change_type: ObjectChangeKind::Deleted,
                    object_ref: previous_object_ref.clone(),
                    previous_object_ref: Some(previous_object_ref),
                    type_name: None,
                    owner: None,
                    previous_owner: None,
                    previous_version: None,
                    amount: None,
                });
            }
        }

        changes
    }

    /// Builds the full `TransactionEffects` from this `ChangeSet`.
    #[must_use]
    pub fn effects(&self, gas_payment: Option<GasPayment>) -> TransactionEffects {
        let object_changes = self.object_changes();
        let mut created = Vec::new();
        let mut mutated = Vec::new();
        let mut deleted = Vec::new();
        let mut transferred = Vec::new();
        let mut causal_edges = Vec::new();
        let input_refs =
            self.input_objects.iter().map(|input| input.object_ref.clone()).collect::<Vec<_>>();

        for change in &object_changes {
            match change.change_type {
                ObjectChangeKind::Created => created.push(change.clone()),
                ObjectChangeKind::Mutated => mutated.push(change.clone()),
                ObjectChangeKind::Deleted => deleted.push(change.clone()),
                ObjectChangeKind::Transferred => transferred.push(change.clone()),
            }

            if let Some(previous_object_ref) = &change.previous_object_ref {
                causal_edges.push(ObjectGraphEdge {
                    source_object_ref: previous_object_ref.clone(),
                    target_object_ref: change.object_ref.clone(),
                    relation: if matches!(change.change_type, ObjectChangeKind::Deleted) {
                        ObjectGraphEdgeKind::Delete
                    } else {
                        ObjectGraphEdgeKind::VersionSuccessor
                    },
                });

                if matches!(change.change_type, ObjectChangeKind::Transferred)
                    && change.previous_owner != change.owner
                {
                    causal_edges.push(ObjectGraphEdge {
                        source_object_ref: previous_object_ref.clone(),
                        target_object_ref: change.object_ref.clone(),
                        relation: ObjectGraphEdgeKind::OwnershipTransfer,
                    });
                }
            }

            for input in &self.input_objects {
                causal_edges.push(ObjectGraphEdge {
                    source_object_ref: input.object_ref.clone(),
                    target_object_ref: change.object_ref.clone(),
                    relation: Self::input_edge_relation(&change.change_type),
                });
            }
            for input in &self.shared_inputs {
                causal_edges.push(ObjectGraphEdge {
                    source_object_ref: input.clone(),
                    target_object_ref: change.object_ref.clone(),
                    relation: Self::shared_input_edge_relation(&change.change_type),
                });
            }
            for input in &self.immutable_inputs {
                causal_edges.push(ObjectGraphEdge {
                    source_object_ref: input.clone(),
                    target_object_ref: change.object_ref.clone(),
                    relation: Self::immutable_input_edge_relation(&change.change_type),
                });
            }
            for input in &self.gas_object_refs {
                causal_edges.push(ObjectGraphEdge {
                    source_object_ref: input.clone(),
                    target_object_ref: change.object_ref.clone(),
                    relation: Self::gas_edge_relation(&change.change_type),
                });
                if matches!(change.change_type, ObjectChangeKind::Created) {
                    causal_edges.push(ObjectGraphEdge {
                        source_object_ref: input.clone(),
                        target_object_ref: change.object_ref.clone(),
                        relation: ObjectGraphEdgeKind::CallContextCreate,
                    });
                }
            }
        }

        for gas_ref in &self.gas_object_refs {
            // `input_refs` already contains every object input (including shared
            // and immutable). Iterating shared/immutable lists again would emit
            // duplicate GasMutate edges.
            for input_ref in &input_refs {
                causal_edges.push(ObjectGraphEdge {
                    source_object_ref: gas_ref.clone(),
                    target_object_ref: input_ref.clone(),
                    relation: ObjectGraphEdgeKind::GasMutate,
                });
            }
        }
        causal_edges.sort_by(|a, b| {
            (
                a.source_object_ref.object_id.as_str(),
                a.target_object_ref.object_id.as_str(),
                a.relation.sort_key(),
            )
                .cmp(&(
                    b.source_object_ref.object_id.as_str(),
                    b.target_object_ref.object_id.as_str(),
                    b.relation.sort_key(),
                ))
        });
        causal_edges.dedup();

        TransactionEffects {
            status: if self.success { "success".to_string() } else { "failed".to_string() },
            gas_used: self.gas_used,
            gas_payment: gas_payment.or_else(|| self.gas_payment.clone()),
            input_objects: self
                .input_objects
                .iter()
                .map(|input| input.object_ref.clone())
                .collect(),
            shared_inputs: self.shared_inputs.clone(),
            immutable_inputs: self.immutable_inputs.clone(),
            gas_object_refs: self.gas_object_refs.clone(),
            object_changes,
            created,
            mutated,
            deleted,
            transferred,
            causal_edges,
            error_message: self.error_message.clone(),
            // Effects are the only carrier of events into checkpoints and RPC:
            // dropping them here loses every event the Move code emitted.
            events: self.events.clone(),
        }
    }

    /// Sets input object references, gas payment, and partitions shared/immutable inputs.
    pub fn set_transaction_context(
        &mut self,
        object_inputs: Vec<ObjectInput>,
        gas_payment: Option<GasPayment>,
    ) {
        self.input_objects = object_inputs.clone();
        self.shared_inputs = object_inputs
            .iter()
            .filter(|input| matches!(input.owner, Some(ObjectOwnerKind::Shared { .. })))
            .map(|input| input.object_ref.clone())
            .collect();
        self.immutable_inputs = object_inputs
            .iter()
            .filter(|input| matches!(input.owner, Some(ObjectOwnerKind::Immutable)))
            .map(|input| input.object_ref.clone())
            .collect();
        self.gas_object_refs =
            gas_payment.as_ref().map_or_default(|payment| payment.payment_objects.clone());
        self.gas_payment = gas_payment;
    }

    /// Replaces the explicit object changes with the provided list.
    pub fn set_explicit_object_changes(&mut self, object_changes: Vec<ObjectChange>) {
        self.explicit_object_changes = object_changes;
    }
}
