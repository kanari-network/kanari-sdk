// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Access-set conflict detection and dependency-aware apply batching.
//! This module provides functions for detecting conflicts between state access sets and scheduling changeset applications in a dependency-aware manner.
//! The functions in this module are used by the blockchain engine to ensure that changesets are applied in a way that respects dependencies and avoids conflicts, while also allowing for efficient batching of changeset applications.
use super::{
    ChangeSet, CoinModule, CollectionModule, DEFAULT_DEPENDENCY_APPLY_BATCH_CAP, GAS_COIN, Result,
    SignedTransaction, StateAccessSet, StateManager, env_usize_positive,
};

impl super::BlockchainEngine {
    pub(super) fn owned_conflict_keys_are_disjoint(
        transactions: &[SignedTransaction],
        selection_already_validated: bool,
    ) -> bool {
        if selection_already_validated {
            return true;
        }
        if transactions.iter().any(|tx| !Self::is_owned_fast_path_eligible(tx)) {
            return false;
        }

        let mut reserved_keys =
            ahash::AHashSet::with_capacity(transactions.len().saturating_mul(4));
        // `get_conflict_keys` returns sorted, de-duplicated keys, so no
        // per-transaction sort/dedup (or scratch set) is needed here.
        transactions.iter().all(|signed_tx| {
            let conflict_keys = signed_tx.transaction.get_conflict_keys();
            !conflict_keys.is_empty()
                && conflict_keys.into_iter().all(|key| reserved_keys.insert(key))
        })
    }

    /// Narrow shape handled by the native burn/transfer fast apply. Anything
    /// outside this shape still uses the generic owned-object apply below; it
    /// does not by itself require serial execution.
    pub(super) fn is_native_owned_fast_apply_shape(changesets: &[ChangeSet]) -> bool {
        changesets.iter().all(|changeset| {
            changeset.success
                && changeset.events.is_empty()
                // Cap objects carry authority. Their creation must go through
                // the generic object apply so index, version and access-fence
                // updates cannot be skipped by the native fast path.
                && !changeset.created_objects.iter().any(|(_, object)| {
                    CoinModule::treasury_cap_token_type(&object.type_name).is_some()
                        || CollectionModule::is_nft_cap_type(&object.type_name)
                })
                && changeset.shared_inputs.is_empty()
                && changeset.immutable_inputs.is_empty()
                && changeset.deleted_objects.is_empty()
                && changeset.added_dynamic_fields.is_empty()
                && changeset.removed_dynamic_fields.is_empty()
                && changeset.move_writes.is_empty()
                && changeset.resolver_reads.is_empty()
        })
    }

    /// Narrow shape handled by the owned `0x2::pay::split_and_transfer` fast
    /// apply. The runtime path still revalidates every object before writing,
    /// so anything outside this shape falls back to the generic apply.
    pub(super) fn is_owned_pay_split_fast_apply_shape(changesets: &[ChangeSet]) -> bool {
        changesets.iter().all(|changeset| {
            changeset.success
                && changeset.events.is_empty()
                && changeset.shared_inputs.is_empty()
                && changeset.immutable_inputs.is_empty()
                && changeset.deleted_objects.is_empty()
                && changeset.explicit_object_changes.len() == changeset.created_objects.len()
                && changeset.added_dynamic_fields.is_empty()
                && changeset.removed_dynamic_fields.is_empty()
                && changeset.move_writes.is_empty()
                && changeset.created_objects.len() == 3
                && changeset.gas_fee_coins.len() == 1
                && changeset.gas_object_refs.len() == 1
                && changeset.input_objects.len() == 1
                && changeset.input_objects[0].mutable
                && changeset.gas_payment.is_some()
                && (changeset.gas_coin_type() == GAS_COIN
                    || CoinModule::normalize_token_type(changeset.gas_coin_type()) == GAS_COIN)
        })
    }

    /// Narrow shape handled by the owned `transfer::transfer` fast apply.
    pub(super) fn is_owned_transfer_fast_apply_shape(changesets: &[ChangeSet]) -> bool {
        changesets.iter().all(|changeset| {
            changeset.success
                && changeset.events.is_empty()
                && changeset.shared_inputs.is_empty()
                && changeset.immutable_inputs.is_empty()
                && changeset.deleted_objects.is_empty()
                && changeset.created_objects.len() == 2
                && changeset.explicit_object_changes.len() == 2
                && changeset.gas_fee_coins.len() == 1
                && changeset.gas_object_refs.len() == 1
                && changeset.input_objects.len() == 1
                && changeset.input_objects[0].mutable
                && changeset.gas_payment.is_some()
                && changeset.added_dynamic_fields.is_empty()
                && changeset.removed_dynamic_fields.is_empty()
                && changeset.move_writes.is_empty()
        })
    }

    /// Exact conservative conflict check over precomputed change manifests.
    pub(super) fn access_sets_conflict(access_sets: &[StateAccessSet]) -> bool {
        let mut reserved_reads =
            ahash::AHashSet::with_capacity(access_sets.len().saturating_mul(8));
        let mut reserved_writes =
            ahash::AHashSet::with_capacity(access_sets.len().saturating_mul(8));
        for access in access_sets {
            let conflict = access
                .writes
                .iter()
                .any(|key| reserved_reads.contains(key) || reserved_writes.contains(key))
                || access.reads.iter().any(|key| reserved_writes.contains(key));
            if conflict {
                return true;
            }
            reserved_reads.extend(access.reads.iter().cloned());
            reserved_writes.extend(access.writes.iter().cloned());
        }
        false
    }

    pub(super) fn dependency_apply_batch_cap() -> usize {
        // Keep the default above the current owned-fastpath checkpoint cap.
        // Splitting a purely disjoint owned-object workload too eagerly can
        // force repeated state-index and balance derivation passes. The
        // scheduler still cuts a new batch on real dependencies, and ops can
        // lower this cap explicitly for memory-bound workloads. The cap only
        // controls local batch boundaries: batches are applied sequentially in
        // canonical index order, so it cannot change roots or tx ordering.
        env_usize_positive("KANARI_DEPENDENCY_APPLY_BATCH_CAP", DEFAULT_DEPENDENCY_APPLY_BATCH_CAP)
    }

    pub(super) fn extend_access_set(target: &mut StateAccessSet, source: &StateAccessSet) {
        target.reads.extend(source.reads.iter().cloned());
        target.writes.extend(source.writes.iter().cloned());
    }

    pub(super) fn schedule_dependency_aware_apply_batches(
        changesets: &[ChangeSet],
        precomputed_access_sets: Option<&[StateAccessSet]>,
    ) -> Vec<Vec<usize>> {
        if changesets.is_empty() {
            return Vec::new();
        }

        let batch_cap = Self::dependency_apply_batch_cap();
        let mut batches = Vec::new();
        let mut current = Vec::with_capacity(batch_cap.min(changesets.len()));
        let mut current_access = StateAccessSet::default();

        // Reuse manifests already derived for conflict validation on the owned
        // fast path; other callers derive the whole batch once, with the shared
        // dynamic-field fence already propagated.
        let computed_sets;
        let access_sets = if let Some(sets) = precomputed_access_sets {
            sets
        } else {
            computed_sets = kanari_adapter::changeset::deterministic_access_sets(changesets.iter());
            &computed_sets
        };

        for (index, _) in changesets.iter().enumerate() {
            let access = &access_sets[index];
            let batch_full = current.len() >= batch_cap;
            let has_dependency = !current.is_empty() && access.conflicts_with(&current_access);
            if !current.is_empty() && (batch_full || has_dependency) {
                batches.push(std::mem::take(&mut current));
                current_access = StateAccessSet::default();
            }

            Self::extend_access_set(&mut current_access, access);
            current.push(index);
        }

        if !current.is_empty() {
            batches.push(current);
        }
        batches
    }

    pub(super) fn apply_changeset_batch_without_supply_validation(
        state: &mut StateManager,
        changesets: &mut [ChangeSet],
        indices: &[usize],
    ) -> Result<()> {
        let profile = crate::engine::EngineConfig::get().dependency_apply_profile;
        let started_at = std::time::Instant::now();
        match indices {
            [] => Ok(()),
            [index] => {
                state.apply_changeset_without_supply_validation_with_audit(&mut changesets[*index])
            }
            _ => {
                // Keep access-version deltas per changeset. Coalescing them into
                // one huge BTreeMap/overlay blob looked cheaper on paper but
                // measured ~0.7s slower per 10k owned-object changesets.
                state.begin_index_batch();
                let result: Result<()> = (|| {
                    for index in indices {
                        state.apply_changeset_without_supply_validation_with_audit(
                            &mut changesets[*index],
                        )?;
                    }
                    Ok(())
                })();
                state.finish_index_batch()?;
                result?;
                let applied_at = std::time::Instant::now();
                if profile {
                    eprintln!(
                        "dependency apply batch profile: txs={} apply={:.6}s total={:.6}s",
                        indices.len(),
                        applied_at.duration_since(started_at).as_secs_f64(),
                        applied_at.duration_since(started_at).as_secs_f64(),
                    );
                }
                Ok(())
            }
        }
    }

    pub(super) fn apply_dependency_aware_changesets_without_supply_validation(
        state: &mut StateManager,
        changesets: &mut [ChangeSet],
        precomputed_access_sets: Option<&[StateAccessSet]>,
    ) -> Result<(usize, usize)> {
        let profile = crate::engine::EngineConfig::get().dependency_apply_profile;
        let started_at = std::time::Instant::now();
        let batches =
            Self::schedule_dependency_aware_apply_batches(changesets, precomputed_access_sets);
        let scheduled_at = std::time::Instant::now();
        let batch_count = batches.len();
        for batch in &batches {
            Self::apply_changeset_batch_without_supply_validation(state, changesets, batch)?;
        }
        let applied_at = std::time::Instant::now();
        if profile {
            eprintln!(
                "dependency apply profile: changesets={} batches={} schedule={:.6}s apply_batches={:.6}s total={:.6}s",
                changesets.len(),
                batch_count,
                scheduled_at.duration_since(started_at).as_secs_f64(),
                applied_at.duration_since(scheduled_at).as_secs_f64(),
                applied_at.duration_since(started_at).as_secs_f64(),
            );
        }
        Ok((batch_count, changesets.len()))
    }

    pub(super) fn apply_single_changeset_batch_without_supply_validation(
        state: &mut StateManager,
        changesets: &mut [ChangeSet],
    ) -> Result<(usize, usize)> {
        let indices = (0..changesets.len()).collect::<Vec<_>>();
        Self::apply_changeset_batch_without_supply_validation(state, changesets, &indices)?;
        Ok((usize::from(!changesets.is_empty()), changesets.len()))
    }
}

#[cfg(test)]
mod tests {
    use kanari_adapter::changeset::StateAccessSet;
    use std::collections::BTreeSet;

    #[test]
    fn disjoint_shared_object_access_sets_do_not_conflict() {
        let a = StateAccessSet {
            reads: BTreeSet::from([b"object:shared_a".to_vec()]),
            writes: BTreeSet::from([b"object:shared_a".to_vec(), b"gas:a".to_vec()]),
        };
        let b = StateAccessSet {
            reads: BTreeSet::from([b"object:shared_b".to_vec()]),
            writes: BTreeSet::from([b"object:shared_b".to_vec(), b"gas:b".to_vec()]),
        };
        assert!(!super::super::BlockchainEngine::access_sets_conflict(&[a, b]));
    }

    #[test]
    fn overlapping_shared_object_access_sets_conflict() {
        let a = StateAccessSet {
            reads: BTreeSet::from([b"object:shared_a".to_vec()]),
            writes: BTreeSet::from([b"object:shared_a".to_vec()]),
        };
        let b = StateAccessSet {
            reads: BTreeSet::from([b"object:shared_a".to_vec()]),
            writes: BTreeSet::from([b"object:other".to_vec()]),
        };
        assert!(super::super::BlockchainEngine::access_sets_conflict(&[a, b]));
    }
}
