// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Transaction execution wave scheduling and parallel execution helpers for the blockchain engine.
//! This module provides functionality for executing transactions in parallel using a wave-based scheduling approach.
//! It includes functions for scheduling transactions into waves based on their access patterns, executing each wave in parallel, and applying the resulting changesets to the blockchain state.
//! The module also handles error recovery, including retrying failed transactions serially and ensuring that the final state is consistent and valid.
//! The wave-based execution model allows for efficient parallel processing of transactions while maintaining the correctness and integrity of the blockchain state.  
use super::*;

impl super::BlockchainEngine {
    pub(super) fn execute_tx_waves_parallel_inner(
        &self,
        transactions: Vec<SignedTransaction>,
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp: Option<u64>,
        persist_objects: bool,
        serial_execution: bool,
        fail_hard: bool,
    ) -> Result<(usize, usize, Vec<TransactionEffects>)> {
        let profile = Self::env_flag_enabled("KANARI_EXECUTION_WAVES_PROFILE");
        let execution_started_at = std::time::Instant::now();
        let mut executed_count = 0;
        let mut failed_count = 0;
        let mut transaction_effects = Vec::with_capacity(transactions.len());
        let has_module_publish = transactions.iter().any(|tx| {
            matches!(
                tx.transaction,
                Transaction::PublishModule { .. }
                    | Transaction::PublishPackage { .. }
                    | Transaction::UpgradeModule { .. }
                    | Transaction::UpgradePackage { .. }
            )
        });
        if serial_execution
            || has_module_publish
            || kanari_move_runtime_v2::TransactionScheduler::requires_serial_execution()
        {
            if has_module_publish {
                self.runtime_pool[0].reload_vm_cache()?;
            }

            let mut executed_count = 0;
            let mut failed_count = 0;
            for signed_tx in transactions {
                let persist_runtime_state = persist_objects;
                let changeset = self.execute_transaction_with_runtime_internal(
                    &signed_tx.transaction,
                    signed_tx.transaction_hash(),
                    &self.runtime_pool[0],
                    state_arc,
                    false,
                    timestamp,
                    persist_runtime_state,
                );

                let changeset = match changeset {
                    Ok(changeset) => changeset,
                    Err(error) if fail_hard => {
                        return Err(error).with_context(|| {
                            format!(
                                "Execution failed for tx {} (sender={})",
                                hex::encode(signed_tx.transaction_hash()),
                                signed_tx.transaction.sender_address()
                            )
                        });
                    }
                    Err(error) => {
                        log::warn!("Serial execution failed: {error}");
                        let failed = self.failed_changeset_for_error(
                            &signed_tx.transaction,
                            state_arc,
                            &error,
                        )?;
                        let mut state_write = state_arc.write().unwrap_or_else(|poisoned| {
                            error!("State lock poisoned while applying deterministic failure changeset; recovering...");
                            poisoned.into_inner()
                        });
                        if let Err(apply_error) = state_write.apply_changeset(&failed) {
                            return Err(apply_error)
                                .context("Failed to apply deterministic failure gas changeset");
                        } else {
                            transaction_effects
                                .push(failed.effects(signed_tx.transaction.gas_payment()));
                        }
                        failed_count += 1;
                        continue;
                    }
                };

                let mut state_write = match state_arc.write() {
                    Ok(guard) => guard,
                    Err(poisoned) => {
                        log::error!("State lock poisoned during strict execution, recovering...");
                        poisoned.into_inner()
                    }
                };

                match state_write.apply_changeset(&changeset) {
                    Ok(()) => {
                        transaction_effects
                            .push(changeset.effects(signed_tx.transaction.gas_payment()));
                        executed_count += 1;
                    }
                    Err(error) if fail_hard => {
                        return Err(error).with_context(|| {
                            format!(
                                "Execution failed for tx {} (sender={}): Failed to apply changeset",
                                hex::encode(signed_tx.transaction_hash()),
                                signed_tx.transaction.sender_address()
                            )
                        });
                    }
                    Err(error) => {
                        return Err(error).context("Failed to apply serial transaction changeset");
                    }
                }
            }

            return Ok((executed_count, failed_count, transaction_effects));
        }

        let waves = kanari_move_runtime_v2::TransactionScheduler::schedule(transactions);
        let wave_count = waves.len();
        let mut speculative_committed_waves = 0usize;
        let mut speculative_committed_txs = 0usize;
        let mut serial_retry_txs = 0usize;
        let mut retry_execution_error_txs = 0usize;
        let mut retry_conflict_txs = 0usize;
        let mut retry_epoch_txs = 0usize;
        let mut retry_apply_txs = 0usize;
        let mut retry_supply_txs = 0usize;
        let mut result_secs = 0.0f64;
        let mut conflict_secs = 0.0f64;
        let mut apply_secs = 0.0f64;
        let mut effects_secs = 0.0f64;

        if has_module_publish {
            // Keep speculative publish execution deterministic across authorities.
            // PublishModule depends on VM/module cache state more heavily than regular
            // user transactions, so we reset the shared cache and execute on one
            // runtime in a fixed serial order for DAG production / validation.
            self.runtime_pool[0].reload_vm_cache()?;
        }

        for wave in waves {
            let wave_started_at = std::time::Instant::now();
            let (access_epoch, wave_overlay) = match state_arc.read() {
                Ok(state) => (
                    state.access_epoch(),
                    (!state.overlay.is_empty()).then(|| state.overlay.clone()),
                ),
                Err(poisoned) => {
                    let state = poisoned.into_inner();
                    (
                        state.access_epoch(),
                        (!state.overlay.is_empty()).then(|| state.overlay.clone()),
                    )
                }
            };
            let results: Vec<Result<ChangeSet>> = if has_module_publish {
                wave.iter()
                    .map(|signed_tx| {
                        self.execute_transaction_with_runtime_overlay(
                            &signed_tx.transaction,
                            signed_tx.transaction_hash(),
                            &self.runtime_pool[0],
                            state_arc,
                            false,
                            timestamp,
                            false,
                            wave_overlay.clone(),
                        )
                    })
                    .collect()
            } else {
                wave.par_iter()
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
                            false,
                            wave_overlay.clone(),
                        )
                    })
                    .collect()
            };
            let results_at = std::time::Instant::now();
            result_secs += results_at.duration_since(wave_started_at).as_secs_f64();

            let ok_changesets =
                results.iter().filter_map(|result| result.as_ref().ok()).collect::<Vec<_>>();
            let access_sets =
                kanari_move_runtime_v2::changeset::deterministic_access_sets(ok_changesets);
            let mut retry_reason = results.iter().any(Result::is_err).then_some("execution_error");
            let mut retry_serial = retry_reason.is_some();
            for i in 0..access_sets.len() {
                let left = &access_sets[i];
                let conflicts = access_sets[..i].iter().any(|right| left.conflicts_with(right));
                if conflicts {
                    retry_reason.get_or_insert("intra_wave_conflict");
                    retry_serial = true;
                    break;
                }
            }
            let conflicts_at = std::time::Instant::now();
            conflict_secs += conflicts_at.duration_since(results_at).as_secs_f64();
            let mut committed_wave_changesets: Option<Vec<ChangeSet>> = None;

            if !retry_serial {
                let mut state_write = match state_arc.write() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if state_write.access_epoch() != access_epoch {
                    retry_reason = Some("epoch_changed");
                    retry_serial = true;
                }

                if !retry_serial {
                    // Apply the conflict-free wave to a candidate through deterministic
                    // dependency-aware batches. The live state changes exactly once, so
                    // a partial wave is never observable, while large owned-object waves
                    // avoid constructing one giant ChangeSet clone.
                    let mut candidate = state_write.clone();
                    let mut wave_changesets = Vec::with_capacity(results.len());
                    for result in results.iter() {
                        let Ok(cs) = result else {
                            log::warn!(
                                "Speculative wave had an unexpected failed result; retrying serially"
                            );
                            retry_reason = Some("execution_error");
                            retry_serial = true;
                            break;
                        };
                        wave_changesets.push(cs.clone());
                    }
                    if !retry_serial
                        && let Err(error) =
                            Self::apply_dependency_aware_changesets_without_supply_validation(
                                &mut candidate,
                                &mut wave_changesets,
                                None,
                            )
                            .map(|_| ())
                    {
                        log::warn!("Speculative wave apply rejected; retrying serially: {error}");
                        retry_reason = Some("apply_rejected");
                        retry_serial = true;
                    }
                    if !retry_serial {
                        if let Err(error) = candidate.validate_supply_invariants() {
                            log::warn!(
                                "Speculative wave supply validation rejected; retrying serially: {error}"
                            );
                            retry_reason = Some("supply_rejected");
                            retry_serial = true;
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

            if !retry_serial {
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
                    transaction_effects.push(enriched.effects(signed_tx.transaction.gas_payment()));
                    executed_count += 1;
                }
                effects_secs += std::time::Instant::now().duration_since(applied_at).as_secs_f64();
                continue;
            }

            // Block-STM-lite ordered commit: keep speculative results that are still
            // conflict-free against already committed txs in this wave, and only
            // re-execute conflicting/failed txs serially against updated state.
            let reason = retry_reason.unwrap_or("unknown");
            match reason {
                "execution_error" => retry_execution_error_txs += 1,
                "intra_wave_conflict" => retry_conflict_txs += 1,
                "epoch_changed" => retry_epoch_txs += 1,
                "apply_rejected" => retry_apply_txs += 1,
                "supply_rejected" => retry_supply_txs += 1,
                _ => {}
            }

            let mut committed_accesses: Vec<kanari_move_runtime_v2::changeset::StateAccessSet> =
                Vec::new();
            // MVCC-lite re-execution cache: changesets produced by parallel
            // re-execution of a disjoint group against the snapshot overlay at
            // group start. Entries are consumed (and revalidated) in wave
            // order at the top of the loop; conflicts fall back to serial.
            let mut preexecuted: ahash::AHashMap<usize, ChangeSet> = ahash::AHashMap::new();
            for (index, signed_tx) in wave.iter().enumerate() {
                let mut can_use_speculative = false;
                if reason != "epoch_changed" {
                    let speculative_cs = preexecuted
                        .remove(&index)
                        .or_else(|| results[index].as_ref().ok().cloned());
                    if let Some(cs) = speculative_cs.as_ref() {
                        let access = kanari_move_runtime_v2::changeset::deterministic_access_sets(
                            std::slice::from_ref(cs),
                        )
                        .into_iter()
                        .next();
                        if let Some(access) = access {
                            let conflict =
                                committed_accesses.iter().any(|prev| access.conflicts_with(prev));
                            if !conflict {
                                // Try to apply speculative result in order on current state.
                                let mut state_write = state_arc.write().unwrap_or_else(|poisoned| {
                                    error!("State lock poisoned during ordered speculative commit; recovering...");
                                    poisoned.into_inner()
                                });
                                if state_write.access_epoch() == access_epoch {
                                    let mut candidate = state_write.clone();
                                    let mut one = vec![cs.clone()];
                                    let apply_ok = Self::apply_dependency_aware_changesets_without_supply_validation(
                                        &mut candidate,
                                        &mut one,
                                        None,
                                    )
                                    .is_ok();
                                    if apply_ok && candidate.validate_supply_invariants().is_ok() {
                                        *state_write = candidate;
                                        let enriched =
                                            one.into_iter().next().unwrap_or_else(|| cs.clone());
                                        transaction_effects.push(
                                            enriched.effects(signed_tx.transaction.gas_payment()),
                                        );
                                        executed_count += 1;
                                        committed_accesses.push(access);
                                        speculative_committed_txs += 1;
                                        can_use_speculative = true;
                                    }
                                }
                            }
                        }
                    }
                }

                if can_use_speculative {
                    continue;
                }

                // MVCC-lite: form a contiguous group starting at this tx whose
                // declared conflict keys are pairwise disjoint, then execute the
                // group in parallel against a snapshot of the current overlay.
                // Acceptance still happens in wave order at the top of the loop
                // (access-set validation against everything committed before),
                // so an intra-group dependency simply falls back to serial.
                if reason != "epoch_changed" && !preexecuted.contains_key(&index) {
                    let mut group: Vec<usize> = vec![index];
                    let mut reserved_keys: ahash::AHashSet<String> = ahash::AHashSet::new();
                    reserved_keys.extend(signed_tx.transaction.get_conflict_keys());
                    for (next, next_tx) in wave.iter().enumerate().skip(index + 1).take(15) {
                        let keys = next_tx.transaction.get_conflict_keys();
                        if keys.iter().any(|key| reserved_keys.contains(key)) {
                            break;
                        }
                        reserved_keys.extend(keys);
                        group.push(next);
                    }
                    if group.len() > 1 {
                        let (epoch_ok, snapshot_overlay) = {
                            let state = state_arc.read().unwrap_or_else(|poisoned| {
                                error!("State lock poisoned while snapshotting re-execution overlay; recovering...");
                                poisoned.into_inner()
                            });
                            (
                                state.access_epoch() == access_epoch,
                                (!state.overlay.is_empty()).then(|| state.overlay.clone()),
                            )
                        };
                        if epoch_ok {
                            let group_results = group
                                .par_iter()
                                .map(|&group_index| {
                                    let group_tx = &wave[group_index];
                                    let runtime =
                                        &self.runtime_pool[group_index % self.runtime_pool.len()];
                                    self.execute_transaction_with_runtime_overlay(
                                        &group_tx.transaction,
                                        group_tx.transaction_hash(),
                                        runtime,
                                        state_arc,
                                        false,
                                        timestamp,
                                        persist_objects,
                                        snapshot_overlay.clone(),
                                    )
                                })
                                .collect::<Vec<_>>();
                            for (group_index, group_result) in group.into_iter().zip(group_results)
                            {
                                if let Ok(cs) = group_result {
                                    preexecuted.insert(group_index, cs);
                                }
                            }
                        }
                    }
                }

                let result = if let Some(cs) = preexecuted.remove(&index) {
                    Ok(cs)
                } else {
                    serial_retry_txs += 1;
                    self.execute_transaction_with_runtime_internal(
                        &signed_tx.transaction,
                        signed_tx.transaction_hash(),
                        &self.runtime_pool[0],
                        state_arc,
                        false,
                        timestamp,
                        persist_objects,
                    )
                };
                let cs = match result {
                    Ok(cs) => cs,
                    Err(error) if fail_hard => {
                        return Err(error).with_context(|| {
                            format!(
                                "Serial retry failed for tx {}",
                                hex::encode(signed_tx.transaction_hash())
                            )
                        });
                    }
                    Err(error) => {
                        let failed = self.failed_changeset_for_error(
                            &signed_tx.transaction,
                            state_arc,
                            &error,
                        )?;
                        let mut state_write = state_arc.write().unwrap_or_else(|poisoned| {
                            error!("State lock poisoned while applying deterministic failure changeset; recovering...");
                            poisoned.into_inner()
                        });
                        if let Err(apply_error) = state_write.apply_changeset(&failed) {
                            return Err(apply_error)
                                .context("Failed to apply deterministic failure gas changeset");
                        } else {
                            transaction_effects
                                .push(failed.effects(signed_tx.transaction.gas_payment()));
                        }
                        failed_count += 1;
                        // failed changeset affects state; conservatively clear committed access tracking
                        committed_accesses.clear();
                        continue;
                    }
                };
                let mut state_write = match state_arc.write() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                match state_write.apply_changeset(&cs) {
                    Ok(()) => {
                        let access = kanari_move_runtime_v2::changeset::deterministic_access_sets(
                            std::slice::from_ref(&cs),
                        )
                        .into_iter()
                        .next();
                        if let Some(access) = access {
                            committed_accesses.push(access);
                        } else {
                            committed_accesses.clear();
                        }
                        transaction_effects.push(cs.effects(signed_tx.transaction.gas_payment()));
                        executed_count += 1;
                    }
                    Err(error) if fail_hard => {
                        return Err(error).with_context(|| {
                            format!(
                                "Serial retry apply failed for tx {}",
                                hex::encode(signed_tx.transaction_hash())
                            )
                        });
                    }
                    Err(error) => {
                        return Err(error).context("Failed to apply serial retry changeset");
                    }
                }
            }
        }

        if wave_count > 0 {
            log::info!(
                "[parallel execution] waves={} speculative_committed_waves={} speculative_txs={} serial_retry_txs={} retry_execution_error_txs={} retry_conflict_txs={} retry_epoch_txs={} retry_apply_txs={} retry_supply_txs={} executed={} failed={}",
                wave_count,
                speculative_committed_waves,
                speculative_committed_txs,
                serial_retry_txs,
                retry_execution_error_txs,
                retry_conflict_txs,
                retry_epoch_txs,
                retry_apply_txs,
                retry_supply_txs,
                executed_count,
                failed_count
            );
        }
        if profile {
            let total_secs = execution_started_at.elapsed().as_secs_f64();
            eprintln!(
                "execution waves profile: waves={} txs={} results={:.6}s conflicts={:.6}s apply_validate={:.6}s effects={:.6}s total={:.6}s speculative_txs={} serial_retry_txs={}",
                wave_count,
                executed_count + failed_count,
                result_secs,
                conflict_secs,
                apply_secs,
                effects_secs,
                total_secs,
                speculative_committed_txs,
                serial_retry_txs,
            );
        }

        Ok((executed_count, failed_count, transaction_effects))
    }
}
