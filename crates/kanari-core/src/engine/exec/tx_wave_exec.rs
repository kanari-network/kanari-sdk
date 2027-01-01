// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Transaction execution wave scheduling and parallel execution helpers for the blockchain engine.
//! This module provides functionality for executing transactions in parallel using a wave-based scheduling approach.
//! It includes functions for scheduling transactions into waves based on their access patterns, executing each wave in parallel, and applying the resulting changesets to the blockchain state.
//! The module also handles error recovery and ensures that the final state is consistent and valid.
//! The wave-based execution model allows for efficient parallel processing of transactions while maintaining the correctness and integrity of the blockchain state.  
use super::{
    Arc, ChangeSet, IndexedParallelIterator, IntoParallelRefIterator, ParallelIterator, Result,
    RwLock, SignedTransaction, StateManager, TransactionEffects,
};
use kanari_types::error::KanariUnwrapExt;

impl super::BlockchainEngine {
    pub(super) fn execute_tx_waves_parallel_inner(
        &self,
        transactions: Vec<SignedTransaction>,
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp: Option<u64>,
        fail_hard: bool,
    ) -> Result<(usize, usize, Vec<TransactionEffects>)> {
        let estimation_window = if Self::blockstm_estimation_enabled() {
            Some(Self::blockstm_estimation_initial_window())
        } else {
            None
        };
        self.execute_tx_waves_parallel_with_estimation(
            transactions,
            state_arc,
            timestamp,
            fail_hard,
            estimation_window,
        )
    }

    /// Same as [`Self::execute_tx_waves_parallel_inner`] with an explicit
    /// Aptos-style estimation window: each wave is processed in sub-windows
    /// whose size halves after a window needed re-execution and doubles after
    /// a clean commit. `None` keeps the historical whole-wave behavior.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_tx_waves_parallel_with_estimation(
        &self,
        transactions: Vec<SignedTransaction>,
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp: Option<u64>,
        fail_hard: bool,
        estimation_window: Option<usize>,
    ) -> Result<(usize, usize, Vec<TransactionEffects>)> {
        let profile = crate::engine::EngineConfig::get().execution_waves_profile;
        let execution_started_at = std::time::Instant::now();
        let mut executed_count = 0;
        let mut failed_count = 0;
        let mut transaction_effects = Vec::with_capacity(transactions.len());
        // Module publishes execute through the same Block-STM waves as
        // every other transaction (Sui-style): their module reads go
        // through the MV-pinned resolver view and validation preserves
        // determinism. Post-commit, checkpoint finalization refreshes
        // every pool runtime's module cache.

        // Full-form parallelism: with estimation enabled the whole batch is
        // one logical wave, subdivided below into adaptive windows (small
        // initial window doubling on clean commits, halving on conflicts)
        // so speculative memory stays bounded by the live window, not the
        // batch. With estimation disabled, fall back to a worker-scaled
        // fixed cap.
        let wave_size = if estimation_window.is_some() {
            usize::MAX
        } else {
            (self.runtime_pool.len() * 16).clamp(128, 512)
        };
        let waves =
            kanari_adapter::TransactionScheduler::schedule_with_wave_size(transactions, wave_size);
        let wave_count = waves.len();
        let mut speculative_committed_waves = 0usize;
        let mut speculative_committed_txs = 0usize;
        let mut blockstm_commit_txs = 0usize;
        let mut reexecuted_txs = 0usize;
        let mut retry_execution_error_txs = 0usize;
        let mut retry_conflict_txs = 0usize;
        let mut retry_epoch_txs = 0usize;
        let mut retry_apply_txs = 0usize;
        let mut retry_supply_txs = 0usize;
        let mut result_secs = 0.0f64;
        let mut conflict_secs = 0.0f64;
        let mut apply_secs = 0.0f64;
        let mut effects_secs = 0.0f64;

        for wave in waves {
            // Aptos-style estimation: process the wave in sub-windows whose
            // size adapts to observed conflicts. A window >= wave.len()
            // reproduces the historical whole-wave behavior.
            let mut start = 0usize;
            let mut window = estimation_window.unwrap_or(wave.len()).clamp(1, wave.len().max(1));
            while start < wave.len() {
                let end = (start + window).min(wave.len());
                let wave = &wave[start..end];
                let wave_started_at = std::time::Instant::now();
                let (access_epoch, wave_overlay) = {
                    let state = state_arc
                        .read()
                        .invariant("state lock poisoned while snapshotting wave state");
                    (
                        state.access_epoch(),
                        (!state.overlay.is_empty()).then(|| state.overlay.clone()),
                    )
                };
                // Multi-version store for this wave (full Block-STM): first
                // incarnations execute in parallel through reader-pinned,
                // read-tracking views and publish their speculative delta into
                // the store as soon as they finish, so a successor that starts
                // after its predecessor observes the predecessor's writes in
                // the same pass. The Block-STM validator later replaces each
                // slot with the exact post-apply delta at commit and
                // invalidates incarnations whose recorded read versions went
                // stale (see blockstm.rs).
                let mv_state = kanari_adapter::MultiVersionState::new(wave_overlay);
                let first_pass: Vec<(Result<ChangeSet>, Option<kanari_adapter::ReadVersionLog>)> =
                    wave.par_iter()
                        .enumerate()
                        .map(|(i, signed_tx)| {
                            let runtime = &self.runtime_pool[i % self.runtime_pool.len()];
                            let read_log = kanari_adapter::MultiVersionState::new_read_log();
                            let result = self.execute_transaction_with_runtime_overlay(
                                &signed_tx.transaction,
                                signed_tx.transaction_hash(),
                                runtime,
                                state_arc,
                                false,
                                timestamp,
                                false,
                                Some(mv_state.view_at_tracked(i as u64, read_log.clone())),
                                0,
                            );
                            if let Ok(cs) = &result {
                                mv_state.install(i as u64, cs.speculative_version_delta());
                            }
                            (result, Some(read_log))
                        })
                        .collect();
                let (results, first_read_logs): (Vec<_>, Vec<_>) = first_pass.into_iter().unzip();
                let results_at = std::time::Instant::now();
                result_secs += results_at.duration_since(wave_started_at).as_secs_f64();

                let ok_changesets =
                    results.iter().filter_map(|result| result.as_ref().ok()).collect::<Vec<_>>();
                let access_sets =
                    kanari_adapter::changeset::deterministic_access_sets(ok_changesets);
                let mut retry_reason =
                    results.iter().any(Result::is_err).then_some("execution_error");
                let mut use_blockstm_commit = retry_reason.is_some();
                for i in 0..access_sets.len() {
                    let left = &access_sets[i];
                    let conflicts = access_sets[..i].iter().any(|right| left.conflicts_with(right));
                    if conflicts {
                        retry_reason.get_or_insert("intra_wave_conflict");
                        use_blockstm_commit = true;
                        break;
                    }
                }
                let conflicts_at = std::time::Instant::now();
                conflict_secs += conflicts_at.duration_since(results_at).as_secs_f64();
                let mut committed_wave_changesets: Option<Vec<ChangeSet>> = None;

                if !use_blockstm_commit {
                    let mut state_write =
                        state_arc.write().invariant("state lock poisoned during wave commit");
                    if state_write.access_epoch() != access_epoch {
                        retry_reason = Some("epoch_changed");
                        use_blockstm_commit = true;
                    }

                    if !use_blockstm_commit {
                        // Apply the conflict-free wave to a candidate through deterministic
                        // dependency-aware batches. The live state changes exactly once, so
                        // a partial wave is never observable, while large owned-object waves
                        // avoid constructing one giant ChangeSet clone.
                        let mut candidate = state_write.clone();
                        let mut wave_changesets = Vec::with_capacity(results.len());
                        for result in &results {
                            let Ok(cs) = result else {
                                log::warn!(
                                    "Speculative wave had an unexpected failed result; routing through Block-STM ordered commit"
                                );
                                retry_reason = Some("execution_error");
                                use_blockstm_commit = true;
                                break;
                            };
                            wave_changesets.push(cs.clone());
                        }
                        if !use_blockstm_commit
                            && let Err(error) =
                                Self::apply_dependency_aware_changesets_without_supply_validation(
                                    &mut candidate,
                                    &mut wave_changesets,
                                    None,
                                )
                                .map(|_| ())
                        {
                            log::warn!(
                                "Speculative wave apply rejected; routing through Block-STM ordered commit: {error}"
                            );
                            retry_reason = Some("apply_rejected");
                            use_blockstm_commit = true;
                        }
                        if !use_blockstm_commit {
                            if let Err(error) = candidate.validate_supply_invariants() {
                                log::warn!(
                                    "Speculative wave supply validation rejected; routing through Block-STM ordered commit: {error}"
                                );
                                retry_reason = Some("supply_rejected");
                                use_blockstm_commit = true;
                            } else {
                                *state_write = candidate;
                                // State application may append runtime audit events
                                // to the changesets. Preserve the enriched copies
                                // for the effects emitted below.
                                committed_wave_changesets = Some(wave_changesets);
                            }
                        }
                    }
                }
                let applied_at = std::time::Instant::now();
                apply_secs += applied_at.duration_since(conflicts_at).as_secs_f64();

                if !use_blockstm_commit {
                    speculative_committed_waves += 1;
                    speculative_committed_txs += wave.len();
                    let committed = committed_wave_changesets.as_ref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "Speculative wave committed without retained changesets; internal invariant violated"
                    )
                })?;
                    for (index, (signed_tx, result)) in wave.iter().zip(&results).enumerate() {
                        result.as_ref().map_err(|error| {
                        anyhow::anyhow!(
                            "Speculative wave committed with an unexpected failed result: {error}"
                        )
                    })?;
                        let enriched = &committed[index];
                        transaction_effects
                            .push(enriched.effects(signed_tx.transaction.gas_payment()));
                        executed_count += 1;
                    }
                    effects_secs +=
                        std::time::Instant::now().duration_since(applied_at).as_secs_f64();
                }

                if use_blockstm_commit {
                    // Ordered commit with iterative multi-version re-execution,
                    // owned by `blockstm.rs`: incarnations are validated against
                    // the committed prefix, committed versions are installed into
                    // the wave's multi-version store, and invalidated suffixes are
                    // re-executed through reader-pinned MV views.
                    match retry_reason {
                        Some("execution_error") => retry_execution_error_txs += 1,
                        Some("intra_wave_conflict") => retry_conflict_txs += 1,
                        Some("epoch_changed") => retry_epoch_txs += 1,
                        Some("apply_rejected") => retry_apply_txs += 1,
                        Some("supply_rejected") => retry_supply_txs += 1,
                        _ => {}
                    }
                    let outcome = self.execute_wave_blockstm(
                        wave,
                        results,
                        first_read_logs,
                        retry_reason,
                        access_epoch,
                        &mv_state,
                        state_arc,
                        timestamp,
                        fail_hard,
                        &mut transaction_effects,
                    )?;
                    executed_count += outcome.executed;
                    failed_count += outcome.failed;
                    speculative_committed_txs += outcome.speculative_committed;
                    blockstm_commit_txs += wave.len();
                    reexecuted_txs += outcome.reexecutions;
                }
                // Estimation update for the next sub-window of this wave.
                if use_blockstm_commit {
                    window = (window / 2).max(1);
                } else {
                    window = (window * 2).max(1);
                }
                start = end;
            }
        }

        // Export Block-STM work counters as Prometheus metrics.
        self.blockstm_reexecuted_txs.inc_by(reexecuted_txs as u64);
        self.blockstm_ordered_commit_txs.inc_by(blockstm_commit_txs as u64);

        if wave_count > 0 {
            log::info!(
                "[parallel execution] waves={wave_count} speculative_committed_waves={speculative_committed_waves} speculative_txs={speculative_committed_txs} blockstm_commit_txs={blockstm_commit_txs} reexecuted_txs={reexecuted_txs} retry_execution_error_txs={retry_execution_error_txs} retry_conflict_txs={retry_conflict_txs} retry_epoch_txs={retry_epoch_txs} retry_apply_txs={retry_apply_txs} retry_supply_txs={retry_supply_txs} executed={executed_count} failed={failed_count}"
            );
        }
        if profile {
            let total_secs = execution_started_at.elapsed().as_secs_f64();
            eprintln!(
                "execution waves profile: waves={} txs={} results={:.6}s conflicts={:.6}s apply_validate={:.6}s effects={:.6}s total={:.6}s speculative_txs={} blockstm_commit_txs={}",
                wave_count,
                executed_count + failed_count,
                result_secs,
                conflict_secs,
                apply_secs,
                effects_secs,
                total_secs,
                speculative_committed_txs,
                blockstm_commit_txs,
            );
        }

        Ok((executed_count, failed_count, transaction_effects))
    }
}
