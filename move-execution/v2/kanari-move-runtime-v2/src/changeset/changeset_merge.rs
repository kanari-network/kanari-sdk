// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Merging changesets (by value and by reference).

use crate::changeset::ChangeSet;

/// Identity of one dynamic-field effect: (canonical parent, name type, name payload).
fn dynamic_field_identity(
    parent_id: &str,
    name_type: &str,
    name_bytes: &[u8],
) -> (String, String, Vec<u8>) {
    (ChangeSet::canonicalize_object_id(parent_id), name_type.to_string(), name_bytes.to_vec())
}

impl ChangeSet {
    /// Merge another owned `ChangeSet` into this one. Later Move writes replace earlier
    /// writes for the same canonical key, matching serial transaction execution semantics.
    ///
    /// `other` is taken by value so the merge can reuse its vector allocations instead
    /// of copying them; callers that still need `other` should use [`ChangeSet::merge_from`].
    /// The two are semantically identical — a change to one must be mirrored in the other,
    /// which `merge_and_merge_from_produce_identical_changesets` guards.
    pub fn merge(&mut self, mut other: Self) {
        self.gas_fee_coins.append(&mut other.gas_fee_coins);
        self.native_burn_amount = self.native_burn_amount.saturating_add(other.native_burn_amount);
        self.events.extend(other.events);
        self.input_objects.append(&mut other.input_objects);
        self.shared_inputs.append(&mut other.shared_inputs);
        self.immutable_inputs.append(&mut other.immutable_inputs);
        if self.gas_payment.is_none() {
            self.gas_payment = other.gas_payment.take();
        }
        self.gas_object_refs.append(&mut other.gas_object_refs);

        // Later effects replace earlier ones for the same identity. Without
        // this, a merged add-then-remove (or remove-then-add) keeps both ops
        // and apply, which always processes adds before removes, resolves
        // them in the wrong order.
        let other_object_ids: std::collections::BTreeSet<String> = other
            .created_objects
            .iter()
            .map(|(id, _)| Self::canonicalize_object_id(id))
            .chain(other.deleted_objects.iter().map(|id| Self::canonicalize_object_id(id)))
            .chain(
                other
                    .deleted_object_refs
                    .iter()
                    .map(|object_ref| Self::canonicalize_object_id(&object_ref.object_id)),
            )
            .collect();
        if !other_object_ids.is_empty() {
            self.created_objects
                .retain(|(id, _)| !other_object_ids.contains(&Self::canonicalize_object_id(id)));
            self.deleted_objects
                .retain(|id| !other_object_ids.contains(&Self::canonicalize_object_id(id)));
            self.deleted_object_refs.retain(|object_ref| {
                !other_object_ids.contains(&Self::canonicalize_object_id(&object_ref.object_id))
            });
        }
        let other_field_keys: std::collections::BTreeSet<(String, String, Vec<u8>)> = other
            .added_dynamic_fields
            .iter()
            .map(|f| dynamic_field_identity(&f.parent_id, &f.name_type, &f.name_bytes))
            .chain(
                other
                    .removed_dynamic_fields
                    .iter()
                    .map(|f| dynamic_field_identity(&f.parent_id, &f.name_type, &f.name_bytes)),
            )
            .collect();
        if !other_field_keys.is_empty() {
            self.added_dynamic_fields.retain(|f| {
                !other_field_keys.contains(&dynamic_field_identity(
                    &f.parent_id,
                    &f.name_type,
                    &f.name_bytes,
                ))
            });
            self.removed_dynamic_fields.retain(|f| {
                !other_field_keys.contains(&dynamic_field_identity(
                    &f.parent_id,
                    &f.name_type,
                    &f.name_bytes,
                ))
            });
        }

        self.created_objects.extend(other.created_objects);
        self.deleted_objects.extend(other.deleted_objects);
        self.deleted_object_refs.extend(other.deleted_object_refs);
        self.deleted_object_index_keys.extend(other.deleted_object_index_keys);
        self.previous_object_refs.extend(other.previous_object_refs);
        self.explicit_object_changes.append(&mut other.explicit_object_changes);
        self.added_dynamic_fields.append(&mut other.added_dynamic_fields);
        self.removed_dynamic_fields.append(&mut other.removed_dynamic_fields);
        for (key, value) in other.move_writes {
            self.move_writes.insert(key, value);
        }
        self.resolver_reads.append(&mut other.resolver_reads);
        self.consumed_objects.append(&mut other.consumed_objects);
        self.settled_gas_objects.append(&mut other.settled_gas_objects);
        // A merged batch is fully traced only when every source changeset was.
        self.dynamic_field_reads_traced &= other.dynamic_field_reads_traced;

        self.gas_used = self.gas_used.saturating_add(other.gas_used);
        self.return_values.extend(other.return_values);
        self.return_value_elements.extend(other.return_value_elements);
        if !other.success {
            self.success = false;
            self.error_message = other.error_message;
        }
    }

    /// Merge another `ChangeSet` by reference.
    ///
    /// This is [`ChangeSet::merge`] with the ownership flipped: high-throughput
    /// checkpoint preparation keeps the source set alive instead of cloning an entire
    /// vector of transaction effects before the merged batch is built.
    /// Later Move writes still replace earlier writes for the same canonical key.
    ///
    /// Thin wrapper over [`Self::merge`]: the ownership forms differ only in
    /// where the clone happens, and `merge_and_merge_from_produce_identical_changesets`
    /// (plus the changeset fuzz target) pins their equivalence.
    pub fn merge_from(&mut self, other: &Self) {
        self.merge(other.clone());
    }
}
