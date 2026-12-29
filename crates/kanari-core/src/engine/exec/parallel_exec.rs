// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Transaction execution wave scheduling and parallel execution helpers for the blockchain engine.
//! This module provides functionality for executing transactions in parallel using a wave-based scheduling approach.
//! It includes functions for scheduling transactions into waves based on their access patterns, executing each wave in parallel, and applying the resulting changesets to the blockchain state.
//! The module also handles error recovery, including retrying failed transactions serially and ensuring that the final state is consistent and valid.
//! The wave-based execution model allows for efficient parallel processing of transactions while maintaining the correctness and integrity of the blockchain state.
use super::{
    Arc, Context, IndexedParallelIterator, IntoParallelIterator, IntoParallelRefIterator,
    ParallelIterator, Result, RwLock, SignedTransaction, StateManager, TransactionEffects,
};
use kanari_types::error::KanariUnwrapExt;

/// Turns the runtime deny-policy memo back off when the conflict-free batch
/// scope exits (including fallbacks, which run the wave executor where
/// snapshots evolve mid-batch and cached reads would be unsafe).
struct DenyPolicyCacheGuard<'a>(&'a super::BlockchainEngine);

impl Drop for DenyPolicyCacheGuard<'_> {
    fn drop(&mut self) {
        self.0.runtime_pool[0].set_deny_policy_cache_enabled(false);
    }
}

impl super::BlockchainEngine {
    fn fallback_to_deterministic_waves(
        &self,
        transactions: &[SignedTransaction],
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp: Option<u64>,
        persist_objects: bool,
    ) -> Result<(usize, usize, Vec<TransactionEffects>)> {
        self.runtime_pool[0].set_deny_policy_cache_enabled(false);
        self.execute_tx_waves_deterministic_parallel_with_effects(
            transactions.to_vec(),
            state_arc,
            timestamp,
            persist_objects,
        )
    }

    /// Executes transactions in deterministic parallel waves and returns their effects.
    pub(crate) fn execute_tx_waves_deterministic_parallel_with_effects(
        &self,
        transactions: Vec<SignedTransaction>,
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp: Option<u64>,
        persist_objects: bool,
    ) -> Result<(usize, usize, Vec<TransactionEffects>)> {
        self.execute_tx_waves_parallel_inner(
            transactions,
            state_arc,
            timestamp,
            persist_objects,
            false,
            false,
        )
    }

    /// Transaction-level owned-conflict validation. Owned-fastpath snapshots
    /// were already filtered and key-disjoint when selected, so re-deriving the
    /// same keys here would only repeat work. Other callers get the full check.
    pub(crate) fn execute_conflict_free_transactions_parallel_with_effects(
        &self,
        transactions: &[SignedTransaction],
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp: Option<u64>,
        persist_objects: bool,
        selection_already_validated: bool,
    ) -> Result<(usize, usize, Vec<TransactionEffects>)> {
        let profile = crate::engine::EngineConfig::get().conflict_free_executor_profile;
        let started_at = std::time::Instant::now();
        if transactions.is_empty() {
            return Ok((0, 0, Vec::new()));
        }
        // This batch executes against one fixed snapshot (`state_overlay`
        // below), so framework deny-list reads are memoizable for its
        // duration. Clear any prior batch's entries, enable, and let the
        // guard disable on every exit path (fallbacks included).
        self.runtime_pool[0].clear_deny_policy_cache();
        self.runtime_pool[0].set_deny_policy_cache_enabled(true);
        let _deny_cache_guard = DenyPolicyCacheGuard(self);
        let (access_epoch, state_overlay) = {
            let state = state_arc.read().invariant("lock poisoned");
            (state.access_epoch(), (!state.overlay.is_empty()).then(|| state.overlay.clone()))
        };
        let results = transactions
            .par_iter()
            .enumerate()
            .map(|(i, signed_tx)| {
                let runtime = &self.runtime_pool[i % self.runtime_pool.len()];
                self.execute_transaction_with_runtime_overlay(
                    &signed_tx.transaction,
                    signed_tx.transaction_hash(),
                    runtime,
                    state_arc,
                    false,
                    timestamp,
                    persist_objects,
                    kanari_adapter::overlay_view(state_overlay.clone()),
                    0,
                )
            })
            .collect::<Vec<_>>();
        let executed_at = std::time::Instant::now();

        if results.iter().any(Result::is_err) {
            return self.fallback_to_deterministic_waves(
                transactions,
                state_arc,
                timestamp,
                persist_objects,
            );
        }

        let mut changesets = results
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .context("Failed to collect conflict-free execution results")?;
        let conflict_keys_ok = transactions.len() == changesets.len()
            && Self::owned_conflict_keys_are_disjoint(transactions, selection_already_validated);
        let native_fast_apply =
            conflict_keys_ok && Self::is_native_owned_fast_apply_shape(&changesets);
        let transfer_fast_apply = !native_fast_apply
            && conflict_keys_ok
            && Self::is_owned_transfer_fast_apply_shape(&changesets);
        let pay_split_fast_apply = !native_fast_apply
            && !transfer_fast_apply
            && conflict_keys_ok
            && Self::is_owned_pay_split_fast_apply_shape(&changesets);
        let structured_fast_apply =
            native_fast_apply || transfer_fast_apply || pay_split_fast_apply;

        // Structured owned batches have dedicated apply paths and do not need
        // change manifests. Every other owned-object shape still stays on the
        // parallel path: derive its manifest once, require it to be
        // conflict-free, and hand the same manifest to the apply scheduler.
        let access_sets = if structured_fast_apply {
            None
        } else {
            if !conflict_keys_ok {
                return self.fallback_to_deterministic_waves(
                    transactions,
                    state_arc,
                    timestamp,
                    persist_objects,
                );
            }
            let sets = kanari_adapter::changeset::deterministic_access_sets(changesets.iter());
            if Self::access_sets_conflict(&sets) {
                return self.fallback_to_deterministic_waves(
                    transactions,
                    state_arc,
                    timestamp,
                    persist_objects,
                );
            }
            Some(sets)
        };
        let access_checked_at = std::time::Instant::now();

        let apply_started_at = std::time::Instant::now();
        let mut candidate = {
            let state_read = state_arc.read().invariant("lock poisoned");
            if state_read.access_epoch() != access_epoch {
                return self.fallback_to_deterministic_waves(
                    transactions,
                    state_arc,
                    timestamp,
                    persist_objects,
                );
            }
            state_read.clone()
        };
        let candidate_cloned_at = std::time::Instant::now();
        let apply_result = if native_fast_apply {
            match candidate.try_apply_owned_native_burn_batch_without_supply_validation(&changesets)
            {
                Ok(true) => Ok((usize::from(!changesets.is_empty()), changesets.len())),
                Ok(false) => Self::apply_single_changeset_batch_without_supply_validation(
                    &mut candidate,
                    &mut changesets,
                ),
                Err(error) => Err(error),
            }
        } else if transfer_fast_apply {
            match candidate.try_apply_owned_transfer_batch_without_supply_validation(&changesets) {
                Ok(true) => Ok((usize::from(!changesets.is_empty()), changesets.len())),
                Ok(false) => Self::apply_single_changeset_batch_without_supply_validation(
                    &mut candidate,
                    &mut changesets,
                ),
                Err(error) => Err(error),
            }
        } else if pay_split_fast_apply {
            match candidate.try_apply_owned_pay_split_batch_without_supply_validation(&changesets) {
                Ok(true) => Ok((usize::from(!changesets.is_empty()), changesets.len())),
                Ok(false) => Self::apply_single_changeset_batch_without_supply_validation(
                    &mut candidate,
                    &mut changesets,
                ),
                Err(error) => Err(error),
            }
        } else {
            Self::apply_dependency_aware_changesets_without_supply_validation(
                &mut candidate,
                &mut changesets,
                access_sets.as_deref(),
            )
        };
        let merged_applied_at = std::time::Instant::now();
        let apply_batches = apply_result.as_ref().map_or(0, |(batches, _)| *batches);
        // `prepare_checkpoint_state_inner` owns the strict supply boundary: it
        // validates the exact candidate after this executor returns and before
        // the state is committed. Applying the same full object inventory scan
        // here would make every checkpoint validate twice, so neither scan is
        // removed from the boundary — the duplicate one is.
        // The strict supply boundary (`prepare_checkpoint_state_inner`) validates
        // the exact candidate after this executor returns, so no duplicate
        // in-executor scan is kept here.
        let validate_result = apply_result.map(|_| ());
        let validated_at = std::time::Instant::now();
        if validate_result.is_err() {
            return self.fallback_to_deterministic_waves(
                transactions,
                state_arc,
                timestamp,
                persist_objects,
            );
        }
        let mut state_write = state_arc.write().invariant("lock poisoned");
        if state_write.access_epoch() != access_epoch {
            drop(state_write);
            return self.fallback_to_deterministic_waves(
                transactions,
                state_arc,
                timestamp,
                persist_objects,
            );
        }
        *state_write = candidate;
        drop(state_write);
        let applied_at = std::time::Instant::now();

        let changeset_count = changesets.len();
        // Effects are independent per transaction. Build them in parallel but
        // collect by input index so checkpoint ordering stays deterministic.
        let executed_and_effects = changesets
            .into_par_iter()
            .enumerate()
            .map(|(index, changeset)| {
                let signed_tx = &transactions[index];
                let executed = changeset.success;
                (executed, changeset.effects(signed_tx.transaction.gas_payment()))
            })
            .collect::<Vec<_>>();
        let mut executed = 0usize;
        let mut effects = Vec::with_capacity(executed_and_effects.len());
        for (success, effect) in executed_and_effects {
            if success {
                executed += 1;
            }
            effects.push(effect);
        }
        let failed = changeset_count.saturating_sub(executed);
        let effects_at = std::time::Instant::now();
        if profile {
            eprintln!(
                "conflict-free executor profile: txs={} apply_batches={} execute_parallel={:.6}s access={:.6}s clone_state={:.6}s apply={:.6}s validate={:.6}s effects={:.6}s total={:.6}s",
                transactions.len(),
                apply_batches,
                executed_at.duration_since(started_at).as_secs_f64(),
                access_checked_at.duration_since(executed_at).as_secs_f64(),
                candidate_cloned_at.duration_since(apply_started_at).as_secs_f64(),
                merged_applied_at.duration_since(candidate_cloned_at).as_secs_f64(),
                validated_at.duration_since(merged_applied_at).as_secs_f64(),
                effects_at.duration_since(applied_at).as_secs_f64(),
                effects_at.duration_since(started_at).as_secs_f64(),
            );
        }
        Ok((executed, failed, effects))
    }
}
