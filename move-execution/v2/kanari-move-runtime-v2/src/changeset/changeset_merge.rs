// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Merging changesets (by value and by reference).

use crate::changeset::ChangeSet;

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

        self.created_objects.extend(other.created_objects);
        self.deleted_objects.extend(other.deleted_objects);
        self.previous_object_refs.extend(other.previous_object_refs);
        self.explicit_object_changes.append(&mut other.explicit_object_changes);
        self.added_dynamic_fields.append(&mut other.added_dynamic_fields);
        self.removed_dynamic_fields.append(&mut other.removed_dynamic_fields);
        for (key, value) in other.move_writes {
            self.move_writes.insert(key, value);
        }
        self.resolver_reads.append(&mut other.resolver_reads);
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
    pub fn merge_from(&mut self, other: &Self) {
        self.events.reserve(other.events.len());
        self.input_objects.reserve(other.input_objects.len());
        self.shared_inputs.reserve(other.shared_inputs.len());
        self.immutable_inputs.reserve(other.immutable_inputs.len());
        self.gas_object_refs.reserve(other.gas_object_refs.len());
        self.created_objects.reserve(other.created_objects.len());
        self.deleted_objects.reserve(other.deleted_objects.len());
        self.previous_object_refs.extend(other.previous_object_refs.clone());
        self.explicit_object_changes.reserve(other.explicit_object_changes.len());
        self.added_dynamic_fields.reserve(other.added_dynamic_fields.len());
        self.removed_dynamic_fields.reserve(other.removed_dynamic_fields.len());

        self.gas_fee_coins.reserve(other.gas_fee_coins.len());
        self.gas_fee_coins.extend(other.gas_fee_coins.iter().cloned());
        self.native_burn_amount = self.native_burn_amount.saturating_add(other.native_burn_amount);
        self.events.extend(other.events.iter().cloned());
        self.input_objects.extend(other.input_objects.iter().cloned());
        self.shared_inputs.extend(other.shared_inputs.iter().cloned());
        self.immutable_inputs.extend(other.immutable_inputs.iter().cloned());
        if self.gas_payment.is_none() {
            self.gas_payment = other.gas_payment.clone();
        }
        self.gas_object_refs.extend(other.gas_object_refs.iter().cloned());

        self.created_objects.extend(other.created_objects.iter().cloned());
        self.deleted_objects.extend(other.deleted_objects.iter().cloned());
        self.explicit_object_changes.extend(other.explicit_object_changes.iter().cloned());
        self.added_dynamic_fields.extend(other.added_dynamic_fields.iter().cloned());
        self.removed_dynamic_fields.extend(other.removed_dynamic_fields.iter().cloned());
        for (key, value) in &other.move_writes {
            self.move_writes.insert(key.clone(), value.clone());
        }
        self.resolver_reads.extend(other.resolver_reads.iter().cloned());
        self.dynamic_field_reads_traced &= other.dynamic_field_reads_traced;

        self.gas_used = self.gas_used.saturating_add(other.gas_used);
        self.return_values.extend(other.return_values.iter().cloned());
        self.return_value_elements.extend(other.return_value_elements.iter().cloned());
        if !other.success {
            self.success = false;
            self.error_message = other.error_message.clone();
        }
    }
}
