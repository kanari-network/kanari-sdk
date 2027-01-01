// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Deterministic access manifests for conflict validation.

use crate::changeset::{ChangeSet, StateAccessSet};
use crate::common::ids::canonical_object_id;
use crate::storage::object_storage::StoredObject;
use crate::storage::state_view::VersionDelta;
use kanari_system_natives::dynamic_field::dynamic_field_object_id;
use kanari_types::coin::CoinModule;
use kanari_types::transaction::{ObjectOwnerKind, ObjectRef};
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

        // Declared object refs conflict under their versioned identity
        // (`object:<id>:<version>`, Sui-style). A bare-ID key is never emitted:
        // when no version is resolvable the manifest falls back only to a
        // coarse fail-closed fence (unresolved deletions / dynamic fields).
        for input in &self.input_objects {
            access.read(Self::object_access_key_versioned(
                &input.object_ref.object_id,
                Self::effective_ref_version(&input.object_ref, input.owner.as_ref()),
            ));
        }
        for input in &self.shared_inputs {
            access.read(Self::object_access_key_versioned(&input.object_id, input.version));
        }
        for input in &self.immutable_inputs {
            access.read(Self::object_access_key_versioned(&input.object_id, input.version));
        }
        for input in &self.gas_object_refs {
            access.write(Self::object_access_key_versioned(&input.object_id, input.version));
        }
        if let Some(payment) = &self.gas_payment {
            for input in &payment.payment_objects {
                access.write(Self::object_access_key_versioned(&input.object_id, input.version));
            }
        }
        // Module publishes conflict exactly through their canonical
        // `module:<publisher>:<name>` write keys (emitted with move_writes
        // below) and their Package objects (versioned created-object keys
        // below). No per-publisher fence: publishing different modules by
        // the same sender touches disjoint state and may run in parallel.
        // TreasuryCap supply fences are emitted in the created-objects pass
        // below under the versioned identity of the cap object.
        // Pre-mutation refs by canonical id, for versioned write keys on
        // mutated objects: captured previous refs win, then declared refs.
        let mut known_refs: std::collections::BTreeMap<String, ObjectRef> =
            std::collections::BTreeMap::new();
        for (id, object_ref) in &self.previous_object_refs {
            known_refs
                .entry(Self::canonicalize_object_id(id))
                .or_insert_with(|| object_ref.clone());
        }
        for object_ref in self
            .input_objects
            .iter()
            .map(|input| &input.object_ref)
            .chain(self.shared_inputs.iter())
            .chain(self.immutable_inputs.iter())
            .chain(self.gas_object_refs.iter())
            .chain(
                self.gas_payment
                    .as_ref()
                    .map(|payment| payment.payment_objects.iter())
                    .into_iter()
                    .flatten(),
            )
        {
            known_refs
                .entry(Self::canonicalize_object_id(&object_ref.object_id))
                .or_insert_with(|| object_ref.clone());
        }

        for (object_id, created) in &self.created_objects {
            let canonical_id = Self::canonicalize_object_id(object_id);
            let write_version = known_refs
                .get(&canonical_id)
                .map(|previous| Self::effective_ref_version(previous, Some(&created.owner_kind)))
                .unwrap_or_else(|| {
                    Self::effective_version(created.initial_version(), Some(&created.owner_kind))
                });
            access.write(Self::object_access_key_versioned(object_id, write_version));
            if let Some(token_type) = CoinModule::treasury_cap_token_type(&created.type_name) {
                // Supply authority is the canonical `TreasuryCap<T>` object:
                // fence its deterministic id under the versioned identity so
                // concurrent caps for the same token conflict.
                access.write(Self::object_access_key_versioned(
                    &CoinModule::treasury_cap_object_id(&token_type),
                    write_version,
                ));
            }
            if matches!(
                created.owner_kind,
                kanari_types::transaction::ObjectOwnerKind::AddressOwner(_)
            ) {
                access
                    .write(crate::common::keys::owner_access_key(&created.owner.to_hex_literal()));
            }
            // Object-owned children are maintained in the `owned_by_object`
            // index, which apply updates in the state overlay rather than the
            // Move changeset. Publish it as a write here so a transaction that
            // enumerates a parent's children conflicts with one that gives it
            // a new child.
            if let Some(parent_id) = created.owner_kind.owner_object_id()
                && let Some(parent) = canonical_object_id(parent_id)
                && let Ok(parent_addr) = AccountAddress::from_hex_literal(&parent)
            {
                access.write(crate::common::keys::object_owned_objects_key(&parent_addr));
            }
        }
        // Deletions mutate their owner/parent index. When execution captured
        // the exact index key per deleted object, emit only those keys;
        // otherwise fall back to the coarse fences any child/owner
        // enumeration reads (fail-closed).
        if !self.deleted_objects.is_empty() {
            let mut all_covered = true;
            for object_id in &self.deleted_objects {
                let canonical = Self::canonicalize_object_id(object_id);
                match self
                    .deleted_object_index_keys
                    .iter()
                    .find(|(id, _)| Self::canonicalize_object_id(id) == canonical)
                {
                    Some((_, Some(key))) => access.write(key.clone()),
                    Some((_, None)) => {}
                    None => all_covered = false,
                }
            }
            if !all_covered {
                access.write(object_owned_children_fence());
                access.write(crate::common::keys::OWNER_INDEX_KEY.to_vec());
            }
        }
        for object_id in &self.deleted_objects {
            if let Some(object_ref) = self.deleted_object_ref(object_id) {
                access.write(Self::object_access_key_versioned(
                    &object_ref.object_id,
                    object_ref.version,
                ));
            } else {
                // Fail-closed: a deletion whose version no source resolved keeps
                // a coarse fence so it still conflicts conservatively.
                access.write(crate::common::keys::DELETE_MISSING_VERSION_FENCE.to_vec());
            }
        }
        for change in &self.explicit_object_changes {
            // A mutated object's conflict identity is the version it was read
            // at (its previous ref), not the version it commits as; created
            // objects conflict at their initial version.
            let (ref_id, ref_version) = match &change.previous_object_ref {
                Some(previous) => (
                    previous.object_id.as_str(),
                    Self::effective_ref_version(
                        previous,
                        change.previous_owner.as_ref().or(change.owner.as_ref()),
                    ),
                ),
                None => (
                    change.object_ref.object_id.as_str(),
                    Self::effective_ref_version(&change.object_ref, change.owner.as_ref()),
                ),
            };
            access.write(Self::object_access_key_versioned(ref_id, ref_version));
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
            let version = field.field_object_version.or_else(|| {
                field.field_object_id().and_then(|id| self.resolve_object_version_hint(&id))
            });
            Self::add_dynamic_field_access(
                &mut access,
                field.field_object_id(),
                version,
                &field.parent_id,
            );
        }
        for field in &self.removed_dynamic_fields {
            let version = field.field_object_version.or_else(|| {
                field.field_object_id().and_then(|id| self.resolve_object_version_hint(&id))
            });
            Self::add_dynamic_field_access(
                &mut access,
                field.field_object_id(),
                version,
                &field.parent_id,
            );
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
            let version = created.initial_version();
            let stored = created.to_stored_object(&canonical, version);
            if let Ok(bytes) = bcs::to_bytes(&stored) {
                delta.insert(
                    crate::common::keys::object_versioned_key(&canonical, version),
                    Some(Some(bytes)),
                );
                if let Ok(pointer) = bcs::to_bytes(&version) {
                    delta.insert(
                        crate::common::keys::object_latest_key(&canonical),
                        Some(Some(pointer)),
                    );
                }
            }
        }
        for object_id in &self.deleted_objects {
            if let Some(canonical) = canonical_object_id(object_id) {
                // Pointer tombstone: the historical versioned entry stays,
                // latest-pointer readers observe the object as deleted.
                delta.insert(crate::common::keys::object_latest_key(&canonical), Some(None));
            }
        }
        for field in &self.added_dynamic_fields {
            if let Some((key, stored)) = speculative_dynamic_field_object(field)
                && let Ok(bytes) = bcs::to_bytes(&stored)
            {
                delta.insert(key, Some(Some(bytes)));
                if let Ok(pointer) = bcs::to_bytes(&stored.version) {
                    delta.insert(
                        crate::common::keys::object_latest_key(&stored.id),
                        Some(Some(pointer)),
                    );
                }
            }
        }
        for field in &self.removed_dynamic_fields {
            let Some(parent_id) = canonical_object_id(&field.parent_id) else {
                continue;
            };
            let field_id = dynamic_field_object_id(&parent_id, &field.name_type, &field.name_bytes);
            delta.insert(crate::common::keys::object_latest_key(&field_id), Some(None));

            // Dynamic object field removal must also tombstone the materialized
            // child object. Runtime captures removal value bytes; if unavailable,
            // state apply remains authoritative.
            if crate::dynamic_object::is_dynamic_object_field_name_type(&field.name_type)
                && let Some(value_bytes) = field.value_bytes.as_ref()
                && let Some(child_id) =
                    crate::dynamic_object::child_object_id_from_value_bytes(value_bytes)
            {
                // A child transferred out in the same changeset is written by
                // the created-objects pass above and must not be tombstoned.
                let transferred = self.created_objects.iter().any(|(id, _)| {
                    canonical_object_id(id).map(|canonical| canonical == child_id).unwrap_or(false)
                });
                if !transferred {
                    delta.insert(crate::common::keys::object_latest_key(&child_id), Some(None));
                }
            }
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
        // Never panic here: apply validates ids and returns Err, while access-
        // set and merge builders may see deserialized/attacker-shaped ids.
        crate::common::ids::canonical_object_id_lenient(object_id)
    }

    /// Versioned deterministic-access key (`object:<id>:<version>`), the
    /// Sui-style conflict identity for a declared object reference. Shared
    /// objects key on their stable initial shared version (see
    /// [`Self::effective_version`]); all other objects key on the version
    /// they were read at.
    pub(crate) fn object_access_key_versioned(object_id: &str, version: u64) -> String {
        format!("object:{}:{}", Self::canonicalize_object_id(object_id), version)
    }

    /// Access writes for one dynamic-field add/remove: the field object's
    /// store keys (traced readers record the latest pointer, then the
    /// versioned entry), its versioned access identity when the version is
    /// known, and the parent's owned-children index key. Unknown version
    /// fails closed to the coarse fence (never a bare-id fallback).
    fn add_dynamic_field_access(
        access: &mut StateAccessSet,
        field_id: Option<String>,
        version: Option<u64>,
        parent_id: &str,
    ) {
        match (field_id.as_deref(), version) {
            (Some(field_id), Some(version)) => {
                access.write(crate::common::keys::object_latest_key(field_id));
                access.write(Self::object_access_key_versioned(field_id, version));
                access.write(crate::common::keys::object_versioned_key(field_id, version));
            }
            (Some(field_id), None) => {
                access.write(crate::common::keys::object_latest_key(field_id));
                access.write(crate::common::keys::DYNAMIC_FIELD_MISSING_VERSION_FENCE.to_vec());
            }
            (None, _) => {
                access.write(crate::common::keys::DYNAMIC_FIELD_MISSING_VERSION_FENCE.to_vec());
            }
        }
        if let Some(parent) = canonical_object_id(parent_id)
            && let Ok(parent_addr) = AccountAddress::from_hex_literal(&parent)
        {
            access.write(crate::common::keys::object_owned_objects_key(&parent_addr));
        }
    }

    /// Resolve a best-known version for an object id from this changeset's
    /// own refs (previous/created/input/gas/shared/immutable). Used to
    /// tighten dynamic-field access when a field struct omitted its version.
    fn resolve_object_version_hint(&self, object_id: &str) -> Option<u64> {
        let canonical = canonical_object_id(object_id)?;
        if let Some(prev) = self.previous_object_refs.get(&canonical) {
            let owner_kind = self
                .explicit_object_changes
                .iter()
                .find(|c| {
                    canonical_object_id(&c.object_ref.object_id).as_deref()
                        == Some(canonical.as_str())
                })
                .and_then(|c| c.previous_owner.as_ref().or(c.owner.as_ref()));
            return Some(Self::effective_ref_version(prev, owner_kind));
        }
        if let Some((_, created)) = self
            .created_objects
            .iter()
            .find(|(id, _)| canonical_object_id(id).as_deref() == Some(canonical.as_str()))
        {
            return Some(created.initial_version());
        }
        for input in &self.input_objects {
            if canonical_object_id(&input.object_ref.object_id).as_deref()
                == Some(canonical.as_str())
            {
                return Some(Self::effective_ref_version(&input.object_ref, input.owner.as_ref()));
            }
        }
        for input in &self.shared_inputs {
            if canonical_object_id(&input.object_id).as_deref() == Some(canonical.as_str()) {
                return Some(input.version);
            }
        }
        for input in &self.immutable_inputs {
            if canonical_object_id(&input.object_id).as_deref() == Some(canonical.as_str()) {
                return Some(input.version);
            }
        }
        None
    }

    /// The version under which a ref conflicts: a shared object's stable
    /// initial shared version when its owner kind declares one, otherwise
    /// the ref's own version.
    pub(crate) fn effective_version(version: u64, owner_kind: Option<&ObjectOwnerKind>) -> u64 {
        owner_kind.and_then(ObjectOwnerKind::initial_shared_version).unwrap_or(version)
    }

    /// [`Self::effective_version`] for a full object reference.
    pub(crate) fn effective_ref_version(
        object_ref: &ObjectRef,
        owner_kind: Option<&ObjectOwnerKind>,
    ) -> u64 {
        Self::effective_version(object_ref.version, owner_kind)
    }
}

/// Coarse fence for object-owned child index changes whose parent cannot be
/// derived from the changeset (deletions). Any child enumeration reads it.
#[must_use]
pub fn object_owned_children_fence() -> Vec<u8> {
    crate::common::keys::OBJECT_OWNED_CHILDREN_FENCE.to_vec()
}

/// Coarse read/write fence used only for executions that cannot trace dynamic-field
/// reads (publish/init sessions, deserialized metadata).
#[must_use]
pub fn untraced_dynamic_field_fence() -> Vec<u8> {
    crate::common::keys::UNTRACED_DYNAMIC_FIELD_FENCE.to_vec()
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
    let version = object.version;
    Some((crate::common::keys::object_versioned_key(&field_id, version), object))
}

#[cfg(test)]
#[path = "../../tests/unit/changeset_access_tests.rs"]
mod tests;
