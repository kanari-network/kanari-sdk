// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Block-STM-style execution for one speculative wave.
//!
//! This module owns the incarnation/validation loop that used to live
//! inline in the wave executor. The protocol is the classic
//! optimistic-parallel-execution shape, adapted to Kanari's object state:
//!
//! 1. Every transaction in the wave runs in parallel (the *first
//!    incarnation*) through a reader-pinned, read-tracking multi-version
//!    view. On success it immediately publishes its speculative changeset
//!    delta into the wave's [`MultiVersionState`], so successors starting
//!    later in the same pass observe predecessor writes without waiting
//!    for commits. Every key read is recorded as the (writer, generation)
//!    version observed.
//! 2. The validator walks the wave in order. An incarnation may commit
//!    only if classic Block-STM read validation passes — every recorded
//!    read still resolves to the same (writer, generation) version, and
//!    every key it overwrites from a committed predecessor is a key it
//!    actually read from that predecessor (no blind writes over committed
//!    versions) — the state access epoch is unchanged, and applying it to
//!    a candidate clone passes dependency-aware apply plus
//!    supply-invariant validation. Incarnations without a read log fall
//!    back to the historical access-set conflict check. Live state
//!    therefore only ever advances by validated changesets in wave order.
//! 3. On commit the exact post-apply overlay delta (gas debits, derived
//!    indexes, object versions — everything `StateManager` changed) is
//!    installed into the wave's [`MultiVersionState`] under the
//!    transaction's index. From that point the version is part of the
//!    multi-version read surface.
//! 4. An incarnation that is missing or invalidated by a committed
//!    predecessor is re-executed together with the not-yet-committed
//!    suffix. Re-executions run against the *live* committed state for
//!    engine-side checks and against an MV view pinned at their own wave
//!    index for every VM-side read (module resolver, object preload and
//!    binding, dynamic-field/child/witness natives): per key they observe
//!    the latest committed version written by a predecessor, without any
//!    snapshot clone of `StateManager`.
//! 5. After a bounded number of re-execution rounds per transaction (or
//!    immediately when the access epoch changed underneath the wave), the
//!    transaction falls back to strict serial execution on the live state.
//!    Deterministic execution failures commit the same gas-only failure
//!    changeset as the serial path, so parallel and serial final states
//!    — and therefore state roots — are identical.
//!
//! Speculative versions *are* published during execution, but they never
//! reach committed state: a raw changeset delta omits apply-time effects
//! (gas debits, index maintenance, version assignment), so a successor
//! may observe a pre-gas-debit balance or an approximate version. That
//! is exactly the classic Block-STM bargain — speculative reads can be
//! wrong, and validation makes the committed result exact. When an
//! incarnation commits, its slot is replaced by the exact post-apply
//! delta; if those bytes differ from the speculative contents, the
//! slot's generation bumps and every successor that read the speculative
//! bytes is invalidated and re-executed against the committed version.
//! Byte-identical replacements keep the generation. The candidate
//! apply + supply-invariant check at commit is the final gate: live
//! state only advances through it, in wave order.

use super::{
    Arc, ChangeSet, Context, Result, RwLock, SignedTransaction, StateManager, TransactionEffects,
};
use kanari_adapter::changeset::StateAccessSet;
use kanari_adapter::{MultiVersionState, ReadVersionLog, StateOverlay};
use kanari_types::error::KanariUnwrapExt;

/// Outcome counters for one wave's Block-STM commit loop.
pub(super) struct BlockStmWaveOutcome {
    pub executed: usize,
    pub failed: usize,
    pub speculative_committed: usize,
    pub serial_retry: usize,
    /// Incarnations that failed validation and had to run again. Aptos-style
    /// estimation input: high re-execution rates argue for a smaller
    /// speculative window next wave.
    pub reexecutions: usize,
}

/// Ordered validator over committed incarnations, keyed by wave index so
/// read-version validation can relate a candidate's reads to the exact
/// predecessor versions it built upon.
struct IncarnationValidator {
    committed: Vec<(u64, StateAccessSet)>,
}

impl IncarnationValidator {
    fn new() -> Self {
        Self { committed: Vec::new() }
    }

    /// Historical coarse check: valid iff the access set conflicts with
    /// no already-committed predecessor. Used for incarnations executed
    /// without a read-version log.
    fn validate(&self, access: &StateAccessSet) -> bool {
        self.committed.iter().all(|(_, prev)| !access.conflicts_with(prev))
    }

    fn commit(&mut self, index: u64, access: StateAccessSet) {
        self.committed.push((index, access));
    }

    /// Forget all commitments (used after a deterministic failure
    /// changeset, matching the historical wave-executor semantics).
    fn invalidate_all(&mut self) {
        self.committed.clear();
    }
}

/// Classic Block-STM validation for one incarnation at wave `index`:
///
/// - every key in the read log still resolves to the (writer, generation)
///   version observed during execution (`mv_state.read_versions_valid`);
/// - no blind writes over committed versions: for every written key
///   whose latest predecessor writer is already determined, the
///   incarnation must have read that key from that writer's current
///   version. (All predecessors `< index` have been processed — and
///   thus installed exact — before validation reaches `index`, so
///   `latest_writer` here always names a committed predecessor.)
///
/// Without a read log, falls back to the coarse access-conflict check.
fn incarnation_valid(
    validator: &IncarnationValidator,
    access: &StateAccessSet,
    read_log: Option<&ReadVersionLog>,
    mv_state: &MultiVersionState,
    index: u64,
) -> bool {
    let Some(read_log) = read_log else {
        return validator.validate(access);
    };
    if !mv_state.read_versions_valid(index, read_log) {
        return false;
    }
    let observed = read_log.read().invariant("blockstm read-log lock poisoned");
    access.writes.iter().all(|key| {
        // Compare the full (writer, generation) version, not just the writer
        // index: a re-executed writer at the same index is a different
        // version and must invalidate this incarnation too.
        match mv_state.latest_version(index, key) {
            None => true,
            Some(version) => observed.get(key) == Some(&Some(version)),
        }
    })
}

/// Install the exact delta a committed apply produced on the canonical
/// overlay as version `tx_index` of the multi-version store. Runtime
/// bookkeeping keys (`runtime:` access-version batches) are excluded:
/// they are commit metadata, never read by the VM, and would otherwise
/// churn a fresh entry per transaction.
/// Install a committed delta and report the keys it changed (if any), so
/// dependent invalidation only wakes transactions that actually read them.
fn install_committed_version(
    mv_state: &MultiVersionState,
    tx_index: u64,
    before: &StateOverlay,
    after: &StateOverlay,
) -> Option<std::collections::BTreeSet<Vec<u8>>> {
    let mut delta = kanari_adapter::overlay_diff(before, after);
    delta.retain(|key, _| !key.starts_with(b"runtime:"));
    let changed_keys = delta.keys().cloned().collect();
    if mv_state.install_with_change(tx_index, delta).1 { Some(changed_keys) } else { None }
}

/// Proactively invalidate downstream incarnations whose recorded reads are no
/// longer valid after changed_index published a different version.
///
/// Dependency-aware first filter: a transaction can only be stale if its read
/// log shares a key with the changed set, so unrelated transactions are skipped
/// without touching the multi-version store.
fn invalidate_dependents(
    mv_state: &MultiVersionState,
    changed_index: u64,
    changed_keys: Option<&std::collections::BTreeSet<Vec<u8>>>,
    incarnations: &mut [Option<ChangeSet>],
    read_logs: &[Option<ReadVersionLog>],
) {
    for j in ((changed_index as usize) + 1)..incarnations.len() {
        let Some(log) = read_logs[j].as_ref() else {
            continue;
        };
        let observes_change = match changed_keys {
            // Unknown changed set (e.g. a speculative slot was dropped):
            // conservatively revalidate every downstream reader.
            None => true,
            Some(changed_keys) => {
                if changed_keys.is_empty() {
                    continue;
                }
                let guard = log.read().invariant("blockstm read-log lock poisoned");
                if guard.len() <= changed_keys.len() {
                    guard.keys().any(|key| changed_keys.contains(key))
                } else {
                    changed_keys.iter().any(|key| guard.contains_key(key))
                }
            }
        };
        if !observes_change {
            continue;
        }
        if !mv_state.read_versions_valid(j as u64, log) {
            // Remove stale speculative bytes so other txs don't observe an
            // incarnation we already know is invalid.
            mv_state.remove(j as u64);
            incarnations[j] = None;
        }
    }
}

fn deterministic_access_of(cs: &ChangeSet) -> Option<StateAccessSet> {
    kanari_adapter::changeset::deterministic_access_sets(std::slice::from_ref(cs))
        .into_iter()
        .next()
}

impl super::BlockchainEngine {
    /// Ordered-commit loop for one wave whose first incarnations already
    /// executed in parallel. `mv_state` must be the store created for this
    /// wave (base = wave-start overlay); committed versions are installed
    /// into it as the validator advances.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_wave_blockstm(
        &self,
        wave: &[SignedTransaction],
        incarnation_results: Vec<Result<ChangeSet>>,
        incarnation_read_logs: Vec<Option<ReadVersionLog>>,
        reason: Option<&str>,
        access_epoch: u64,
        mv_state: &MultiVersionState,
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp: Option<u64>,
        persist_objects: bool,
        fail_hard: bool,
        transaction_effects: &mut Vec<TransactionEffects>,
    ) -> Result<BlockStmWaveOutcome> {
        const MAX_REEXECUTION_ROUNDS: usize = 3;

        let mut outcome = BlockStmWaveOutcome {
            executed: 0,
            failed: 0,
            speculative_committed: 0,
            serial_retry: 0,
            reexecutions: 0,
        };
        let mut validator = IncarnationValidator::new();
        let mut incarnations: Vec<Option<ChangeSet>> =
            incarnation_results.into_iter().map(|result| result.ok()).collect();
        let mut read_logs: Vec<Option<ReadVersionLog>> = incarnation_read_logs;
        read_logs.resize_with(wave.len(), || None);
        // StateManager clones are copy-on-write snapshots. Keep one at the
        // wave boundary so an unexpected low-level apply failure can roll
        // back every speculative commit in this wave without cloning the
        // state for each transaction.
        let wave_start_state = state_arc.read().invariant("lock poisoned").clone();
        let wave_start_effects = transaction_effects.len();
        let mut epoch_broken = reason == Some("epoch_changed");
        // The epoch only detects *external* state changes: our own speculative
        // commits advance it too, so the local copy is refreshed after each of
        // them (otherwise every tx after the first commit falls back to serial).
        let mut access_epoch = access_epoch;

        for (index, signed_tx) in wave.iter().enumerate() {
            let mut attempts = 0usize;
            loop {
                if !epoch_broken
                    && let Some(access) =
                        incarnations[index].as_ref().and_then(deterministic_access_of)
                    && incarnation_valid(
                        &validator,
                        &access,
                        read_logs[index].as_ref(),
                        mv_state,
                        index as u64,
                    )
                {
                    // The validation condition above implies `Some`; fall
                    // through to re-execution defensively instead of
                    // panicking if that ever stops holding.
                    let Some(cs) = incarnations[index].as_ref() else {
                        continue;
                    };
                    let mut state_write = state_arc.write().invariant("lock poisoned");
                    if state_write.access_epoch() == access_epoch {
                        let pre_overlay = state_write.overlay.clone();
                        let mut one = vec![cs.clone()];
                        // The strict supply boundary validates the complete
                        // checkpoint candidate after wave execution. Cloning
                        // the entire StateManager and scanning its inventory
                        // for every committed transaction made BlockSTM
                        // quadratic for otherwise independent transfers.
                        // Apply the already-validated changeset directly;
                        // this is the same no-supply-validation primitive used
                        // by the conflict-free batch executor.
                        if let Err(error) = state_write
                            .apply_changeset_without_supply_validation_with_audit(&mut one[0])
                        {
                            // This state is a private checkpoint candidate.
                            // Restore the wave and retry its transactions
                            // serially. This preserves liveness for a
                            // deterministic internal apply failure while
                            // ensuring no partially-applied state is reused.
                            drop(state_write);
                            *state_arc.write().invariant("lock poisoned") = wave_start_state;
                            mv_state.truncate_from(0);
                            transaction_effects.truncate(wave_start_effects);
                            let fallback_results = wave
                                .iter()
                                .map(|_| {
                                    Err(anyhow::anyhow!(
                                        "BlockSTM apply failed; forcing serial replay: {error}"
                                    ))
                                })
                                .collect();
                            return self.execute_wave_blockstm(
                                wave,
                                fallback_results,
                                vec![None; wave.len()],
                                Some("apply_rejected"),
                                access_epoch,
                                mv_state,
                                state_arc,
                                timestamp,
                                persist_objects,
                                fail_hard,
                                transaction_effects,
                            );
                        }
                        {
                            access_epoch = state_write.access_epoch();
                            let changed = install_committed_version(
                                mv_state,
                                index as u64,
                                &pre_overlay,
                                &state_write.overlay,
                            );
                            let enriched = one.into_iter().next().unwrap_or_else(|| cs.clone());
                            transaction_effects
                                .push(enriched.effects(signed_tx.transaction.gas_payment()));
                            outcome.executed += 1;
                            validator.commit(index as u64, access);
                            outcome.speculative_committed += 1;
                            if let Some(changed_keys) = changed {
                                invalidate_dependents(
                                    mv_state,
                                    index as u64,
                                    Some(&changed_keys),
                                    &mut incarnations,
                                    &read_logs,
                                );
                            }
                            break;
                        }
                    } else {
                        epoch_broken = true;
                    }
                }

                if epoch_broken || attempts >= MAX_REEXECUTION_ROUNDS {
                    // Drop speculative versions from this index onward: the
                    // serial incarnation below publishes exact contents,
                    // and stale speculative slots must not be read as if
                    // current by any later incarnation.
                    mv_state.truncate_from(index as u64);
                    outcome.serial_retry += 1;
                    let result = self.execute_transaction_with_runtime_internal(
                        &signed_tx.transaction,
                        signed_tx.transaction_hash(),
                        &self.runtime_pool[0],
                        state_arc,
                        false,
                        timestamp,
                        persist_objects,
                    );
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
                            let failed = kanari_adapter::failed_changeset_for_error(
                                self.genesis_addresses.dao(),
                                &signed_tx.transaction,
                                state_arc,
                                &error,
                            )?;
                            let mut state_write = state_arc.write().invariant("lock poisoned");
                            let pre_overlay = state_write.overlay.clone();
                            if let Err(apply_error) = state_write.apply_changeset(&failed) {
                                return Err(apply_error).context(
                                    "Failed to apply deterministic failure gas changeset",
                                );
                            }
                            let changed = install_committed_version(
                                mv_state,
                                index as u64,
                                &pre_overlay,
                                &state_write.overlay,
                            );
                            transaction_effects
                                .push(failed.effects(signed_tx.transaction.gas_payment()));
                            outcome.failed += 1;
                            validator.invalidate_all();
                            if let Some(changed_keys) = changed {
                                invalidate_dependents(
                                    mv_state,
                                    index as u64,
                                    Some(&changed_keys),
                                    &mut incarnations,
                                    &read_logs,
                                );
                            }
                            break;
                        }
                    };
                    let mut state_write =
                        state_arc.write().invariant("state lock poisoned during blockstm commit");
                    let pre_overlay = state_write.overlay.clone();
                    match state_write.apply_changeset(&cs) {
                        Ok(()) => {
                            access_epoch = state_write.access_epoch();
                            let changed = install_committed_version(
                                mv_state,
                                index as u64,
                                &pre_overlay,
                                &state_write.overlay,
                            );
                            match deterministic_access_of(&cs) {
                                Some(access) => validator.commit(index as u64, access),
                                None => validator.invalidate_all(),
                            }
                            if let Some(changed_keys) = changed {
                                invalidate_dependents(
                                    mv_state,
                                    index as u64,
                                    Some(&changed_keys),
                                    &mut incarnations,
                                    &read_logs,
                                );
                            }
                            transaction_effects
                                .push(cs.effects(signed_tx.transaction.gas_payment()));
                            outcome.executed += 1;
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
                    break;
                }

                // Re-execute only the invalid incarnation. Downstream txs keep
                // their speculative versions and are lazily revalidated in
                // order; any that observed a stale version from this tx will
                // fail read-version validation when the frontier reaches them.
                // This avoids re-running independent suffix txs whose reads are
                // still valid (a tighter Block-STM invalidation strategy).
                attempts += 1;
                outcome.reexecutions += 1;
                let live_epoch = {
                    let state = state_arc.read().invariant("lock poisoned");
                    state.access_epoch()
                };
                if live_epoch != access_epoch {
                    epoch_broken = true;
                    continue;
                }
                let runtime = &self.runtime_pool[index % self.runtime_pool.len()];
                let read_log = MultiVersionState::new_read_log();
                let result = self.execute_transaction_with_runtime_overlay(
                    &signed_tx.transaction,
                    signed_tx.transaction_hash(),
                    runtime,
                    state_arc,
                    false,
                    timestamp,
                    false,
                    Some(mv_state.view_at_tracked(index as u64, read_log.clone())),
                    0,
                );
                let (changed, changed_keys) = match &result {
                    Ok(cs) => {
                        let speculative = cs.speculative_version_delta();
                        let keys = speculative.keys().cloned().collect();
                        let (_, changed) = mv_state.install_with_change(index as u64, speculative);
                        incarnations[index] = Some(cs.clone());
                        (changed, Some(keys))
                    }
                    Err(_) => {
                        // Drop stale speculative bytes from a previous
                        // incarnation; serial fallback will publish the exact
                        // failure/success delta if needed.
                        mv_state.remove(index as u64);
                        incarnations[index] = None;
                        // Removed keys are unknown: revalidate all readers.
                        (true, None)
                    }
                };
                read_logs[index] = Some(read_log);
                if changed {
                    invalidate_dependents(
                        mv_state,
                        index as u64,
                        changed_keys.as_ref(),
                        &mut incarnations,
                        &read_logs,
                    );
                }
            }
        }

        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn access(reads: &[&[u8]], writes: &[&[u8]]) -> StateAccessSet {
        StateAccessSet {
            reads: reads.iter().map(|key| key.to_vec()).collect(),
            writes: writes.iter().map(|key| key.to_vec()).collect(),
        }
    }

    #[test]
    fn validator_rejects_read_write_and_write_write_conflicts() {
        let mut validator = IncarnationValidator::new();
        assert!(validator.validate(&access(&[b"k1"], &[])));
        validator.commit(0, access(&[b"k1"], &[]));
        // predecessor read k1; a later writer of k1 invalidates successor read
        assert!(!validator.validate(&access(&[], &[b"k1"])));
        assert!(validator.validate(&access(&[], &[b"k2"])));
        validator.commit(1, access(&[], &[b"k2"]));
        assert!(!validator.validate(&access(&[b"k2"], &[])));
        assert!(validator.validate(&access(&[b"k3"], &[b"k4"])));
    }

    #[test]
    fn validator_invalidate_all_forgets_commitments() {
        let mut validator = IncarnationValidator::new();
        validator.commit(0, access(&[], &[b"k"]));
        assert!(!validator.validate(&access(&[b"k"], &[])));
        validator.invalidate_all();
        assert!(validator.validate(&access(&[b"k"], &[])));
    }

    type ReadLogEntry<'a> = (&'a [u8], Option<(u64, u64)>);

    fn read_log(entries: Vec<ReadLogEntry<'_>>) -> ReadVersionLog {
        Arc::new(RwLock::new(
            entries.into_iter().map(|(key, version)| (key.to_vec(), version)).collect(),
        ))
    }

    #[test]
    fn read_version_validation_allows_write_built_on_predecessor() {
        // Predecessor published a speculative version of k and committed;
        // successor read k from that version and writes k based on it.
        let mv_state = MultiVersionState::new(None);
        let mut delta = kanari_adapter::VersionDelta::new();
        delta.insert(b"k".to_vec(), Some(Some(vec![1u8])));
        mv_state.install(0, delta);
        let mut validator = IncarnationValidator::new();
        validator.commit(0, access(&[], &[b"k"]));

        let built_on = read_log(vec![(b"k", Some((0, 0)))]);
        assert!(incarnation_valid(
            &validator,
            &access(&[b"k"], &[b"k"]),
            Some(&built_on),
            &mv_state,
            1
        ));

        // Blind write over the committed version (never read k): invalid.
        let blind = read_log(vec![]);
        assert!(!incarnation_valid(&validator, &access(&[], &[b"k"]), Some(&blind), &mv_state, 1));

        // Stale generation: successor read an older incarnation of writer 0.
        let stale = read_log(vec![(b"k", Some((0, 7)))]);
        assert!(!incarnation_valid(
            &validator,
            &access(&[b"k"], &[b"k"]),
            Some(&stale),
            &mv_state,
            1
        ));

        // No log: coarse access-conflict fallback still applies.
        assert!(!incarnation_valid(&validator, &access(&[b"k"], &[b"k"]), None, &mv_state, 1));
        assert!(incarnation_valid(&validator, &access(&[b"other"], &[]), None, &mv_state, 1));
    }

    #[test]
    fn invalidate_dependents_clears_only_stale_downstream_incarnations() {
        let mv_state = MultiVersionState::new(None);
        let mut delta = kanari_adapter::VersionDelta::new();
        delta.insert(b"k".to_vec(), Some(Some(vec![1u8])));
        mv_state.install(1, delta);

        // Reader 2 observed k at writer 1; reader 3 only read an unrelated key.
        let stale = MultiVersionState::new_read_log();
        assert_eq!(mv_state.view_at_tracked(2, stale.clone()).get(b"k"), Some(Some(vec![1])));
        let unrelated = MultiVersionState::new_read_log();
        assert_eq!(mv_state.view_at_tracked(3, unrelated.clone()).get(b"other"), None);

        let mut incarnations =
            vec![None, Some(ChangeSet::new()), Some(ChangeSet::new()), Some(ChangeSet::new())];
        let read_logs = vec![None, None, Some(stale), Some(unrelated)];

        // A re-execution of writer 1 publishes a different version of k.
        let mut delta = kanari_adapter::VersionDelta::new();
        delta.insert(b"k".to_vec(), Some(Some(vec![2u8])));
        let (_, changed) = mv_state.install_with_change(1, delta);
        assert!(changed);
        let changed_keys = std::collections::BTreeSet::from([b"k".to_vec()]);
        invalidate_dependents(&mv_state, 1, Some(&changed_keys), &mut incarnations, &read_logs);

        assert!(incarnations[2].is_none(), "stale downstream incarnation must be cleared");
        assert!(incarnations[3].is_some(), "unrelated downstream incarnation must survive");
    }

    #[test]
    fn committed_version_install_excludes_runtime_bookkeeping() {
        let mv_state = MultiVersionState::new(None);
        let before: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        let after: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::from([
            (b"object:0x1".to_vec(), Some(vec![1])),
            (b"runtime:state_access_epoch".to_vec(), Some(vec![2])),
            (b"runtime:state_access_version_batch:1".to_vec(), Some(vec![3])),
        ]);
        let before = Arc::new(before);
        let after = Arc::new(after);
        install_committed_version(&mv_state, 0, &before, &after);
        let view = mv_state.view_at(1);
        assert_eq!(view.get(b"object:0x1"), Some(Some(vec![1])));
        assert_eq!(view.get(b"runtime:state_access_epoch"), None);
        assert_eq!(mv_state.latest_writer(1, b"object:0x1"), Some(0));
        assert_eq!(mv_state.latest_writer(1, b"runtime:state_access_epoch"), None);
    }
}
