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
//! 5. There is no serial fallback. An invalidated incarnation is
//!    re-executed against the MV view pinned at its index until it
//!    validates — termination follows the classic Block-STM argument:
//!    the validator commits a prefix in order, and once every predecessor
//!    is committed exact, the frontier transaction's re-execution
//!    observes exactly those versions and validates. A deterministic
//!    execution failure at the frontier commits the same gas-only
//!    failure changeset through the same ordered-commit path. If the
//!    state access epoch changed underneath the wave (an external write
//!    to a private candidate), the wave aborts with an error instead of
//!    guessing — the caller retries the checkpoint with a fresh
//!    snapshot. Parallel and strict reference final states — and
//!    therefore state roots — are identical.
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
        let Some(version) = mv_state.latest_version(index, key) else {
            // No predecessor wrote this key: nothing to be stale against.
            return true;
        };
        // Object/gas refs are loaded and version-checked by the adapter and
        // re-verified at the ordered frontier by `frontier_ref_version_race`;
        // the VM read log does not cover them under this key namespace. A
        // stale *traced* object read is already rejected by
        // `read_versions_valid` above, so the classic blind-write rule is
        // enforced only for the storage/resource-key domain here.
        if key.starts_with(kanari_adapter::storage::keys::OBJECT_KEY_PREFIX) {
            return true;
        }
        // Blind write over a committed storage/resource version (the key was
        // never read at the current version): invalid.
        observed.get(key) == Some(&Some(version))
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

/// Object-ref race check at the Block-STM ordered frontier.
///
/// The VM read log does not cover object/gas refs the adapter loads before
/// execution, and the full [`kanari_adapter::validate_transaction_object_access`]
/// also enforces strict metadata that the programmable path owns separately.
/// For conflict ordering we enforce the Sui-style invariants against the
/// now-committed prefix before applying a speculative success:
///
/// - an owned/immutable input referenced at version `v` (with its digest)
///   must still be exactly that version/digest;
/// - a shared input's ref version is its *initial* shared version, while its
///   digest commits to the current object state, so both the initial shared
///   version and the current digest must still match;
///
/// Gas payment refs are checked by version only: PTB gas refs may carry a
/// loose digest by design, and gas settlement semantics are owned by the
/// execution/settlement layer. A predecessor that advanced, mutated, or
/// removed a referenced object makes the speculative success a typed object
/// race (the caller converts it to the deterministic race failure).
fn frontier_ref_version_race(
    state: &StateManager,
    tx: &kanari_types::transaction::Transaction,
) -> Result<()> {
    use kanari_adapter::object_access::ObjectRaceError;

    fn race(object_id: &str, detail: String) -> anyhow::Error {
        ObjectRaceError { object_id: object_id.to_string(), detail }.into()
    }

    for input in tx.object_inputs() {
        let id = &input.object_ref.object_id;
        let Some(stored) = state.read_stored_object(id)? else {
            return Err(race(
                id,
                "referenced object removed by a preceding transaction".to_string(),
            ));
        };
        let shared_initial = input
            .owner
            .as_ref()
            .and_then(kanari_types::transaction::ObjectOwnerKind::initial_shared_version);
        if let Some(initial_shared_version) = shared_initial {
            if input.object_ref.version != initial_shared_version
                || stored.owner_kind.initial_shared_version() != Some(initial_shared_version)
            {
                return Err(race(
                    id,
                    format!(
                        "frontier shared version mismatch: declared {}, current {:?}",
                        input.object_ref.version,
                        stored.owner_kind.initial_shared_version()
                    ),
                ));
            }
        } else if stored.version != input.object_ref.version {
            return Err(race(
                id,
                format!(
                    "frontier version mismatch: declared {}, current {}",
                    input.object_ref.version, stored.version
                ),
            ));
        }
        if !input.object_ref.digest.is_empty() && stored.digest() != input.object_ref.digest {
            return Err(race(id, "frontier digest mismatch".to_string()));
        }
    }

    if let Some(gas) = tx.gas_payment_ref() {
        for payment in &gas.payment_objects {
            let id = &payment.object_id;
            match state.read_stored_object(id)? {
                Some(stored) if stored.version == payment.version => {}
                Some(stored) => {
                    return Err(ObjectRaceError {
                        object_id: id.clone(),
                        detail: format!(
                            "frontier gas version mismatch: declared {}, current {}",
                            payment.version, stored.version
                        ),
                    }
                    .into());
                }
                None => {
                    return Err(ObjectRaceError {
                        object_id: id.clone(),
                        detail: "gas payment object removed by a preceding transaction".to_string(),
                    }
                    .into());
                }
            }
        }
    }

    Ok(())
}

/// Frontier verification for object refs the execution itself resolved but
/// that are not declared transaction inputs: currently the full refs captured
/// for deleted objects (dynamic-field children/fields, received objects).
///
/// This closes the residual Block-STM gap where an undeclared object write is
/// not covered by the adapter input/gas frontier check and the VM read log
/// does not trace its load under the object-ref namespace. Every resolved
/// deletion ref must still name the exact committed version (and digest when
/// known) at the ordered commit. An object created and deleted within the
/// same transaction has no committed predecessor and is skipped. Any mismatch
/// is a typed object race (fail-closed), never a silent blind commit.
fn frontier_changeset_refs_race(state: &StateManager, changeset: &ChangeSet) -> Result<()> {
    use kanari_adapter::object_access::ObjectRaceError;

    let same_tx_created: std::collections::BTreeSet<String> = changeset
        .created_objects
        .iter()
        .filter_map(|(id, _)| kanari_types::object::canonical_object_id(id))
        .collect();

    for object_ref in &changeset.deleted_object_refs {
        let id = &object_ref.object_id;
        let canonical = kanari_types::object::canonical_object_id(id).unwrap_or_else(|| id.clone());
        // Create-then-delete inside one transaction: absent from committed
        // state by construction, not a cross-transaction race.
        if same_tx_created.contains(&canonical) {
            continue;
        }
        match state.read_stored_object(id)? {
            Some(stored) if stored.version == object_ref.version => {
                if !object_ref.digest.is_empty() && stored.digest() != object_ref.digest {
                    return Err(ObjectRaceError {
                        object_id: id.clone(),
                        detail: "frontier deleted-ref digest mismatch".to_string(),
                    }
                    .into());
                }
            }
            Some(stored) => {
                return Err(ObjectRaceError {
                    object_id: id.clone(),
                    detail: format!(
                        "frontier deleted-ref version mismatch: declared {}, current {}",
                        object_ref.version, stored.version
                    ),
                }
                .into());
            }
            None => {
                return Err(ObjectRaceError {
                    object_id: id.clone(),
                    detail: "deleted object already removed by a preceding transaction".to_string(),
                }
                .into());
            }
        }
    }
    Ok(())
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
        fail_hard: bool,
        transaction_effects: &mut Vec<TransactionEffects>,
    ) -> Result<BlockStmWaveOutcome> {
        let wave_started = std::time::Instant::now();
        let mut outcome = BlockStmWaveOutcome {
            executed: 0,
            failed: 0,
            speculative_committed: 0,
            reexecutions: 0,
        };
        let mut validator = IncarnationValidator::new();
        let mut incarnations: Vec<Option<ChangeSet>> =
            incarnation_results.into_iter().map(|result| result.ok()).collect();
        let mut read_logs: Vec<Option<ReadVersionLog>> = incarnation_read_logs;
        let mut failed_incarnations: std::collections::BTreeSet<u64> =
            std::collections::BTreeSet::new();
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
        // them (otherwise every tx after the first commit would be re-executed unnecessarily).
        let mut access_epoch = access_epoch;

        for (index, signed_tx) in wave.iter().enumerate() {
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
                    let Some(mut committed) = incarnations[index].take() else {
                        continue;
                    };
                    // Sui-style versioned-ref enforcement at the ordered
                    // frontier. The speculative incarnation can predate a
                    // predecessor's commit, and the VM read log does not cover
                    // adapter-loaded input/gas refs, so re-verify the declared
                    // object versions against the now-committed prefix before
                    // applying a *successful* changeset. A stale success is a
                    // typed object race: convert it to the same deterministic
                    // failure changeset the serial path produced (zero gas for
                    // a race) and commit that through the normal ordered path.
                    // Failure changesets carry no contested object write and
                    // are not re-gated.
                    if committed.success {
                        let race_error = {
                            let state_read = state_arc
                                .read()
                                .invariant("state lock poisoned during frontier ref check");
                            let race =
                                frontier_ref_version_race(&state_read, &signed_tx.transaction)
                                    .and_then(|()| {
                                        frontier_changeset_refs_race(&state_read, &committed)
                                    });
                            match race {
                                Ok(()) => None,
                                Err(error)
                                    if error
                                        .downcast_ref::<kanari_adapter::object_access::ObjectRaceError>(
                                        )
                                        .is_some() =>
                                {
                                    Some(error)
                                }
                                Err(error) => return Err(error),
                            }
                        };
                        if let Some(error) = race_error {
                            metrics::counter(
                                "kanari_core_blockstm_frontier_race_total",
                                "Block-STM speculative successes converted to frontier races",
                            )
                            .inc();
                            let failed = kanari_adapter::failed_changeset_for_error(
                                self.genesis_addresses.dao(),
                                &signed_tx.transaction,
                                state_arc,
                                &error,
                            )?;
                            let speculative = failed.speculative_version_delta();
                            let changed_keys = speculative.keys().cloned().collect();
                            let (_, changed) =
                                mv_state.install_with_change(index as u64, speculative);
                            incarnations[index] = Some(failed);
                            read_logs[index] = Some(MultiVersionState::new_read_log());
                            failed_incarnations.insert(index as u64);
                            if changed {
                                invalidate_dependents(
                                    mv_state,
                                    index as u64,
                                    Some(&changed_keys),
                                    &mut incarnations,
                                    &read_logs,
                                );
                            }
                            continue;
                        }
                    }
                    let mut state_write = state_arc.write().invariant("lock poisoned");
                    if state_write.access_epoch() == access_epoch {
                        let has_dependents = index + 1 < wave.len();
                        let pre_overlay =
                            if has_dependents { Some(state_write.overlay.clone()) } else { None };
                        // The strict supply boundary validates the complete
                        // checkpoint candidate after wave execution. Cloning
                        // the entire StateManager and scanning its inventory
                        // for every committed transaction made BlockSTM
                        // quadratic for otherwise independent transfers.
                        // Apply the already-validated changeset directly;
                        // this is the same no-supply-validation primitive used
                        // by the conflict-free batch executor.
                        if let Err(error) = state_write
                            .apply_changeset_without_supply_validation_with_audit(&mut committed)
                        {
                            // This state is a private checkpoint candidate.
                            // Restore the wave start snapshot (no partially
                            // applied state is reused) and abort the wave:
                            // the caller retries the checkpoint. A validated
                            // changeset failing apply is an internal error,
                            // not something a hidden retry may paper over.
                            drop(state_write);
                            *state_arc.write().invariant("lock poisoned") = wave_start_state;
                            mv_state.truncate_from(0);
                            transaction_effects.truncate(wave_start_effects);
                            return Err(error)
                                .context("BlockSTM commit apply failed; aborting wave");
                        }
                        {
                            access_epoch = state_write.access_epoch();
                            let changed = pre_overlay.as_ref().map(|pre_overlay| {
                                install_committed_version(
                                    mv_state,
                                    index as u64,
                                    pre_overlay,
                                    &state_write.overlay,
                                )
                            });
                            transaction_effects
                                .push(committed.effects(signed_tx.transaction.gas_payment()));
                            if failed_incarnations.remove(&(index as u64)) {
                                outcome.failed += 1;
                            } else {
                                outcome.executed += 1;
                            }
                            validator.commit(index as u64, access);
                            outcome.speculative_committed += 1;
                            if let Some(changed) = changed
                                && let Some(changed_keys) = changed
                            {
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

                if epoch_broken {
                    // The access epoch changed underneath this wave (an
                    // external write to the private candidate). There is
                    // no serial fallback: abort the wave and let the
                    // caller retry the checkpoint from a fresh snapshot.
                    return Err(anyhow::anyhow!(
                        "state access epoch changed during Block-STM wave execution; aborting wave"
                    ));
                }

                // Re-execute only the invalid incarnation. Downstream txs keep
                // their speculative versions and are lazily revalidated in
                // order; any that observed a stale version from this tx will
                // fail read-version validation when the frontier reaches them.
                // This avoids re-running independent suffix txs whose reads are
                // still valid (a tighter Block-STM invalidation strategy).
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
                match &result {
                    Ok(cs) => {
                        let speculative = cs.speculative_version_delta();
                        let keys = speculative.keys().cloned().collect();
                        let (_, changed) = mv_state.install_with_change(index as u64, speculative);
                        incarnations[index] = Some(cs.clone());
                        read_logs[index] = Some(read_log);
                        if changed {
                            invalidate_dependents(
                                mv_state,
                                index as u64,
                                Some(&keys),
                                &mut incarnations,
                                &read_logs,
                            );
                        }
                    }
                    Err(error) => {
                        if fail_hard {
                            return Err(anyhow::anyhow!(error.to_string())).with_context(|| {
                                format!(
                                    "Block-STM execution failed for tx {}",
                                    hex::encode(signed_tx.transaction_hash())
                                )
                            });
                        }
                        // Deterministic execution failure: convert to a gas-only
                        // failure changeset and install it as this incarnation so
                        // the normal ordered-commit path commits it. No serial.
                        let failed = kanari_adapter::failed_changeset_for_error(
                            self.genesis_addresses.dao(),
                            &signed_tx.transaction,
                            state_arc,
                            error,
                        )?;
                        let speculative = failed.speculative_version_delta();
                        let keys = speculative.keys().cloned().collect();
                        let (_, changed) = mv_state.install_with_change(index as u64, speculative);
                        incarnations[index] = Some(failed);
                        read_logs[index] = Some(read_log);
                        failed_incarnations.insert(index as u64);
                        if changed {
                            invalidate_dependents(
                                mv_state,
                                index as u64,
                                Some(&keys),
                                &mut incarnations,
                                &read_logs,
                            );
                        }
                        // The failure changeset is now the incarnation; the
                        // outer loop will validate/commit it at the frontier.
                        continue;
                    }
                }
            }
        }

        if outcome.executed > 0 {
            metrics::counter(
                "kanari_core_blockstm_executed_total",
                "Transactions committed successfully by Block-STM waves",
            )
            .inc_by(outcome.executed as u64);
        }
        if outcome.failed > 0 {
            metrics::counter(
                "kanari_core_blockstm_failed_total",
                "Transactions committed as failures by Block-STM waves",
            )
            .inc_by(outcome.failed as u64);
        }
        if outcome.reexecutions > 0 {
            metrics::counter(
                "kanari_core_blockstm_reexecutions_total",
                "Block-STM speculative re-executions",
            )
            .inc_by(outcome.reexecutions as u64);
        }
        metrics::observe_duration(
            &metrics::histogram(
                "kanari_core_blockstm_wave_seconds",
                "Block-STM ordered-commit wave latency in seconds",
                metrics::latency_buckets(),
            ),
            wave_started,
        );

        Ok(outcome)
    }
}

#[cfg(test)]
#[path = "blockstm_tests.rs"]
mod tests;
