// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Deterministic access manifests for conflict validation.

use crate::changeset::{ChangeSet, StateAccessSet};
use crate::common::ids::canonical_object_id;
use crate::storage::object_storage::StoredObject;
use crate::storage::state_view::VersionDelta;
use kanari_system_natives::dynamic_field::dynamic_field_object_id;
use kanari_types::coin::CoinModule;
use kanari_types::object::{INITIAL_OBJECT_VERSION, NEW_OBJECT_VERSION_PLACEHOLDER};
use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;

impl ChangeSet {
    /// Produce a deterministic, conservative access manifest from canonical VM
    /// effects. Resolver read tracing is added separately; this manifest already
    /// covers every object, owner, resource, dynamic field and gas write that
    /// reaches `StateManager`.
    #[must_use]
    pub fn deterministic_access_set(&self) -> StateAccessSet {
        let mut access = StateAccessSet::default();

        access.reads.extend(self.resolver_reads.iter().cloned());
        // Entry execution traces every dynamic-field native read into
        // `resolver_reads`, so only untraced changesets still need the
        // coarse reader fence. `propagate_untraced_dynamic_field_fence` adds the
        // matching writer fence to dynamic-field writers when a batch mixes
        // traced and untraced transactions.
        if !self.dynamic_field_reads_traced {
            access.read(untraced_dynamic_field_fence());
        }

        for input in &self.input_objects {
            access.read(Self::object_access_key(&input.object_ref.object_id));
        }
        for input in &self.shared_inputs {
            access.read(Self::object_access_key(&input.object_id));
        }
        for input in &self.immutable_inputs {
            access.read(Self::object_access_key(&input.object_id));
        }
        for input in &self.gas_object_refs {
            access.write(Self::object_access_key(&input.object_id));
        }
        if let Some(payment) = &self.gas_payment {
            for input in &payment.payment_objects {
                access.write(Self::object_access_key(&input.object_id));
            }
        }
        // Publishing a module mutates the publisher's immutable Package
        // object. Keep the per-publisher write fence so two module
        // publishes by the same sender still conflict, but derive it from the
        // canonical `module:` writes instead of per-address metadata.
        for (key, value) in &self.move_writes {
            if value.is_some()
                && let Some(module_id) = key.strip_prefix(b"module:")
                && let Ok(module_id) = std::str::from_utf8(module_id)
                && let Some((publisher, _)) = module_id.split_once(':')
            {
                access.write(format!("owner:{publisher}"));
            }
        }
        for (_, created) in &self.created_objects {
            if let Some(token_type) = CoinModule::treasury_cap_token_type(&created.type_) {
                // Supply authority is the canonical `TreasuryCap<T>` object.
                // Fence its deterministic object id so concurrent caps for the
                // same token still conflict, without any scalar supply key.
                access.write(Self::object_access_key(&CoinModule::treasury_cap_object_id(
                    &token_type,
                )));
            }
        }
        for (object_id, _) in &self.created_objects {
            access.write(Self::object_access_key(object_id));
        }
        for object_id in &self.deleted_objects {
            access.write(Self::object_access_key(object_id));
        }
        for change in &self.explicit_object_changes {
            access.write(Self::object_access_key(&change.object_ref.object_id));
        }
        // An untraced writer still publishes the coarse write fence,
        // but only when it actually writes a dynamic field. Read-only changesets
        // keep the old read-only fence so read/read remains conflict-free.
        if !self.dynamic_field_reads_traced
            && (!self.added_dynamic_fields.is_empty() || !self.removed_dynamic_fields.is_empty())
        {
            access.write(untraced_dynamic_field_fence());
        }
        for field in &self.added_dynamic_fields {
            access.writes.extend(Self::dynamic_field_access_key(
                &field.parent_id,
                &field.name_type,
                &field.name_bytes,
            ));
        }
        for field in &self.removed_dynamic_fields {
            access.writes.extend(Self::dynamic_field_access_key(
                &field.parent_id,
                &field.name_type,
                &field.name_bytes,
            ));
        }
        for key in self.move_writes.keys() {
            access.write(key.clone());
        }
        access
    }

    /// Derive the speculative multi-version delta for this incarnation:
    /// the changeset's object/dynamic-field/move writes translated into
    /// canonical store keys, for publication into the wave's
    /// `MultiVersionState` before validation.
    ///
    /// This is deliberately an approximation of the post-apply overlay:
    /// derived indexes (owner/object lists), apply-time gas debits and
    /// version bumps computed from live state are *not* included, and
    /// dynamic-field objects carry version 1. That is safe by
    /// construction in the Block-STM protocol: speculative deltas only
    /// feed parallel reads of successors, every read is recorded as a
    /// (writer, generation) version, and at commit the slot is replaced
    /// by the exact post-apply delta — any incarnation that observed
    /// different bytes (generation mismatch, or a write to a key it did
    /// not build on) is invalidated and re-executed. Committed state
    /// only ever advances through apply + supply validation on a
    /// candidate clone, never through this delta.
    #[must_use]
    pub fn speculative_version_delta(&self) -> VersionDelta {
        let mut delta = VersionDelta::new();
        for (object_id, created) in &self.created_objects {
            let Some(canonical) = canonical_object_id(object_id) else {
                continue;
            };
            let version = if created.version == NEW_OBJECT_VERSION_PLACEHOLDER {
                INITIAL_OBJECT_VERSION
            } else {
                created.version
            };
            let stored = created.to_stored_object(&canonical, version);
            if let Ok(bytes) = bcs::to_bytes(&stored) {
                delta.insert(crate::common::keys::object_key(&canonical), Some(Some(bytes)));
            }
        }
        for object_id in &self.deleted_objects {
            if let Some(canonical) = canonical_object_id(object_id) {
                delta.insert(crate::common::keys::object_key(&canonical), Some(None));
            }
        }
        for field in &self.added_dynamic_fields {
            if let Some((key, stored)) = speculative_dynamic_field_object(field)
                && let Ok(bytes) = bcs::to_bytes(&stored)
            {
                delta.insert(key, Some(Some(bytes)));
            }
        }
        for field in &self.removed_dynamic_fields {
            let Some(parent_id) = canonical_object_id(&field.parent_id) else {
                continue;
            };
            let field_id = dynamic_field_object_id(&parent_id, &field.name_type, &field.name_bytes);
            delta.insert(crate::common::keys::object_key(&field_id), Some(None));
        }
        for (key, value) in &self.move_writes {
            delta.insert(key.clone(), Some(value.clone()));
        }
        delta
    }

    /// Records resolver read keys into the access set.
    pub fn record_resolver_reads<I>(&mut self, reads: I)
    where
        I: IntoIterator<Item = Vec<u8>>,
    {
        self.resolver_reads.extend(reads);
    }

    pub(crate) fn canonicalize_object_id(object_id: &str) -> String {
        crate::common::ids::canonical_object_id_invariant(object_id)
    }

    /// Deterministic-access key for one object record.
    pub(crate) fn object_access_key(object_id: &str) -> String {
        format!("object:{}", Self::canonicalize_object_id(object_id))
    }

    /// Deterministic access key for the canonical live dynamic-field object.
    pub(crate) fn dynamic_field_access_key(
        parent_id: &str,
        name_type: &str,
        name: &[u8],
    ) -> Vec<Vec<u8>> {
        let field_id = dynamic_field_object_id(parent_id, name_type, name);
        vec![Self::object_access_key(&field_id).into_bytes()]
    }
}

/// Coarse read/write fence used only for executions that cannot trace dynamic-field
/// reads (publish/init sessions, deserialized metadata).
#[must_use]
pub fn untraced_dynamic_field_fence() -> Vec<u8> {
    b"dynamic_field:*".to_vec()
}

/// Derive access manifests for a whole batch and add the writer side of the
/// dynamic-field fence when any member is untraced. Exact-field writers then
/// conflict with an untraced reader without forcing read-only changesets to
/// conflict with unrelated dynamic-field writes.
pub fn deterministic_access_sets<'a, I>(changesets: I) -> Vec<StateAccessSet>
where
    I: IntoIterator<Item = &'a ChangeSet>,
{
    let changesets = changesets.into_iter().collect::<Vec<_>>();
    let writes_dynamic_field = changesets
        .iter()
        .map(|cs| !cs.added_dynamic_fields.is_empty() || !cs.removed_dynamic_fields.is_empty())
        .collect::<Vec<_>>();
    let mut sets = changesets.iter().map(|cs| cs.deterministic_access_set()).collect::<Vec<_>>();
    propagate_untraced_dynamic_field_fence(&mut sets, &writes_dynamic_field);
    sets
}

/// Add the coarse writer fence only to dynamic-field writers in a batch that
/// contains an untraced reader. Read-only changesets keep their read-only fence
/// so read/read parallelism is preserved.
pub fn propagate_untraced_dynamic_field_fence(
    sets: &mut [StateAccessSet],
    writes_dynamic_field: &[bool],
) {
    let fence = untraced_dynamic_field_fence();
    if sets.iter().any(|set| set.reads.contains(&fence)) {
        for (set, writes_df) in sets.iter_mut().zip(writes_dynamic_field) {
            if *writes_df {
                set.writes.insert(fence.clone());
            }
        }
    }
}

/// Build the stored `Field<Name, Value>` object for a dynamic-field write,
/// mirroring `StateManager::apply_dynamic_fields` except for the version
/// (speculative delta has no access to the existing object's version;
/// version 1 matches apply's new-field case, and any mismatch against the
/// exact committed delta is caught by generation-based invalidation).
fn speculative_dynamic_field_object(
    field: &crate::changeset::DynamicFieldWrite,
) -> Option<(Vec<u8>, StoredObject)> {
    let parent_id = canonical_object_id(&field.parent_id)?;
    let parent = AccountAddress::from_hex_literal(&parent_id).ok()?;
    let field_id = dynamic_field_object_id(&parent_id, &field.name_type, &field.name_bytes);
    let field_address = AccountAddress::from_hex_literal(&field_id).ok()?;
    let type_name = kanari_system_natives::dynamic_field::dynamic_field_type_name(
        &field.name_type,
        &field.value_type,
    );
    let mut data = field_address.as_ref().to_vec();
    data.extend_from_slice(&field.name_bytes);
    data.extend_from_slice(&field.value_bytes);
    let object = StoredObject {
        id: field_id.clone(),
        owner: parent,
        owner_kind: ObjectOwnerKind::object_owner(parent_id),
        type_name,
        data,
        version: 1,
    };
    Some((crate::common::keys::object_key(&field_id), object))
}
