// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Checkpoint application and finalization for the blockchain engine.
//! This module provides functionality for applying and finalizing checkpoints in the blockchain engine.
//! It includes functions for preparing checkpoint state by executing transactions, computing the new state root, and ensuring that the computed root matches the expected root in the checkpoint.
//! The module also handles the finalization of checkpoints by committing the new state to the persistent store, updating blockchain metadata, and clearing committed transactions from the mempool.
//! The checkpoint application and finalization process ensures that the blockchain state remains consistent and valid, while also maintaining the integrity of the blockchain metadata and transaction history.
//!
use super::BlockchainEngine;
use crate::blockchain::Blockchain;
use crate::consensus::Checkpoint;
use anyhow::{Context, Result, bail};
use kanari_adapter::state::StateManager;
use kanari_types::error::KanariUnwrapExt;
use kanari_types::transaction::SignedTransaction;
use log::info;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

type CheckpointRawChanges = (Vec<(Vec<u8>, Vec<u8>)>, Vec<Vec<u8>>);

/// Per-engine checkpoint finalization gate.
///
/// Every path that can commit a checkpoint converges on
/// [`BlockchainEngine::finalize_checkpoint`], but the engine struct has no
/// lock of its own: `DagEngine::finalization_lock` only covers the paths that
/// go through a `DagEngine`, so it misses `produce_owned_fast_checkpoint` and
/// the public `apply_checkpoint`. The gate is keyed by the engine's shared
/// `Arc<RwLock<Blockchain>>` allocation, so every clone of one engine -
/// including the DAG clone, which deliberately gets a fresh DAG cache -
/// resolves to the same gate without creating a reference cycle back into
/// that cache.
#[derive(Default)]
struct FinalizationGate {
    /// Held for the whole finalize. `Some` means a post-commit failure
    /// latched the engine: the state is already advanced, so retrying would
    /// re-execute against state that is ahead of the checkpoint metadata.
    state: Mutex<Option<String>>,
    /// Number of state commits performed through this gate (tests only).
    #[cfg(test)]
    commits: std::sync::atomic::AtomicUsize,
    /// One-shot fault injection for the post-commit metadata step (tests only).
    #[cfg(test)]
    fail_next_metadata: std::sync::atomic::AtomicBool,
}

/// `(weak handle to the engine's blockchain, its gate)`. The registry owns the
/// gate strongly so a latch survives the finalize call that set it, while the
/// weak blockchain handle tells the registry when the engine is gone (a reused
/// allocation address must never inherit a stale, possibly latched, gate).
type FinalizationGateEntry = (Weak<RwLock<Blockchain>>, Arc<FinalizationGate>);

static FINALIZATION_GATES: OnceLock<Mutex<HashMap<usize, FinalizationGateEntry>>> = OnceLock::new();

impl BlockchainEngine {
    /// The finalization gate shared by every clone of this engine.
    fn finalization_gate(&self) -> Arc<FinalizationGate> {
        // `blockchain` is shared by every clone (the DAG clone shares it too),
        // so its allocation address identifies the engine instance for as
        // long as any clone is alive.
        let key = Arc::as_ptr(&self.blockchain) as usize;
        let mut gates = FINALIZATION_GATES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .invariant("checkpoint finalization gate registry poisoned");
        gates.retain(|_, (engine, _)| engine.strong_count() > 0);
        if let Some((_, gate)) = gates.get(&key) {
            return gate.clone();
        }
        let gate = Arc::new(FinalizationGate::default());
        gates.insert(key, (Arc::downgrade(&self.blockchain), gate.clone()));
        gate
    }

    /// Refuses to prepare or finalize on an engine halted by a post-commit
    /// finalize failure. Preparing after such a failure would execute against
    /// state that is already ahead of the checkpoint metadata.
    pub(super) fn ensure_checkpoint_finalization_healthy(&self) -> Result<()> {
        let gate = self.finalization_gate();
        let state = gate.state.lock().invariant("checkpoint finalization gate poisoned");
        if let Some(fatal) = state.as_deref() {
            bail!(
                "Checkpoint finalization is halted on this engine: {fatal}. Restart the node to recover committed metadata from the durable checkpoint commit marker."
            );
        }
        Ok(())
    }
}

/// Checkpoint transaction hashes are canonical 32-byte digests. Converting once
/// here keeps the fixed-size set allocations out of the hot finalize path.
fn committed_hash_key(hash: &[u8], label: &'static str) -> [u8; 32] {
    kanari_types::hash::bytes32_expect(hash, label)
}

pub struct PreparedCheckpointState {
    pub state_root: Vec<u8>,
    pub state: StateManager,
    pub transactions: Vec<SignedTransaction>,
    pub effects: Vec<kanari_types::transaction::TransactionEffects>,
}

impl BlockchainEngine {
    /// Whether any transaction publishes or upgrades modules — standalone
    /// publish/upgrade variants or PTB blocks carrying Publish/Upgrade
    /// commands. PTB-hidden publishes need the same serial execution, VM
    /// cache reload, and post-commit module refresh as standalone ones;
    /// missing them leaves `list_modules` stale after a PTB publish.
    pub(crate) fn transactions_include_module_publish(transactions: &[SignedTransaction]) -> bool {
        transactions.iter().any(|signed_tx| match &signed_tx.transaction {
            kanari_types::transaction::Transaction::PublishModule { .. }
            | kanari_types::transaction::Transaction::PublishPackage { .. }
            | kanari_types::transaction::Transaction::UpgradeModule { .. }
            | kanari_types::transaction::Transaction::UpgradePackage { .. } => true,
            kanari_types::transaction::Transaction::Programmable { commands, .. } => {
                commands.iter().any(|command| {
                    matches!(
                        command,
                        kanari_types::transaction::PtbCommand::Publish { .. }
                            | kanari_types::transaction::PtbCommand::Upgrade { .. }
                    )
                })
            }
            _ => false,
        })
    }

    pub(crate) fn requires_runtime_side_effect_persistence(
        transactions: &[SignedTransaction],
    ) -> bool {
        transactions.iter().any(|signed_tx| {
            if signed_tx.transaction.is_native_balance_call() {
                return false;
            }
            if Self::transactions_include_module_publish(std::slice::from_ref(signed_tx)) {
                return true;
            }

            matches!(
                signed_tx.transaction,
                kanari_types::transaction::Transaction::PublishModule { .. }
                    | kanari_types::transaction::Transaction::PublishPackage { .. }
                    | kanari_types::transaction::Transaction::UpgradeModule { .. }
                    | kanari_types::transaction::Transaction::UpgradePackage { .. }
                    | kanari_types::transaction::Transaction::ExecuteFunction { .. }
            )
        })
    }

    /// Applies the system clock + epoch-state prologue to the given state.
    /// The epoch object is synced to the stored epoch in effect for this
    /// checkpoint's execution (the same value dispatch threads into
    /// `tx_context::epoch`); the stored epoch itself only advances at
    /// commit time in `finalize_checkpoint_metadata`.
    pub(crate) fn apply_system_prologue_to_state(
        &self,
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp_ms: u64,
        persist_objects: bool,
    ) -> Result<()> {
        let runtime = &self.runtime_pool[0];
        let mut state_write = state_arc.write().invariant("state lock poisoned in system prologue");
        let clock_id = runtime.ensure_system_clock(&mut state_write)?;
        let changeset = runtime.build_native_clock_consensus_commit_prologue(
            &state_write,
            clock_id,
            timestamp_ms,
        )?;
        // The clock prologue only mutates the system clock; it never touches a
        // `Coin<T>` object. Strict no-lost validation runs at startup and again
        // after execution before commit, so validating here would be a
        // redundant full object scan.
        state_write
            .apply_system_prologue_without_supply_validation(&changeset)
            .context("Failed to apply clock prologue changeset")?;

        if persist_objects {
            runtime.persist_created_objects(&changeset)?;
            runtime.persist_deleted_objects(&changeset)?;
        }

        // Sync the epoch-state object to the stored epoch for this
        // execution. Creation is lazy (first prologue) and goes through
        // the snapshot apply path, never an immediate store commit, so
        // a checkpoint that fails preparation cannot orphan it.
        let (epoch, epoch_start, epoch_duration) = {
            let chain = self.blockchain_read();
            (chain.epoch(), chain.epoch_start_timestamp_ms(), chain.epoch_duration_ms())
        };
        runtime
            .apply_native_epoch_prologue(&mut state_write, epoch, epoch_start, epoch_duration)
            .context("Failed to apply epoch prologue")?;

        Ok(())
    }

    fn ensure_checkpoint_root_matches(
        &self,
        checkpoint: &Checkpoint,
        computed_root: &[u8],
    ) -> Result<()> {
        if self.checkpoint_root_matches(
            checkpoint.sequence,
            computed_root,
            &checkpoint.state_root,
        )? {
            return Ok(());
        }

        bail!(
            "[ENGINE] State root mismatch for checkpoint {}. expected={}, computed={}",
            checkpoint.sequence,
            hex::encode(&checkpoint.state_root),
            hex::encode(computed_root)
        );
    }

    /// Prepares checkpoint state by executing transactions and computing the new state root.
    pub(crate) fn prepare_checkpoint_state(
        &self,
        checkpoint: &Checkpoint,
    ) -> Result<PreparedCheckpointState> {
        self.prepare_checkpoint_state_inner(checkpoint, false, None, false)
    }

    /// Prepares transactions from a Mysticeti-committed sub-DAG. This is the
    /// only checkpoint path allowed to execute shared-object inputs.
    pub(crate) fn prepare_consensus_checkpoint_state(
        &self,
        checkpoint: &Checkpoint,
    ) -> Result<PreparedCheckpointState> {
        self.prepare_checkpoint_state_inner(checkpoint, false, None, true)
    }

    /// Owned-fastpath variant that consumes the already-selected transactions
    /// instead of cloning every signed transaction out of the checkpoint.
    pub(crate) fn prepare_conflict_free_checkpoint_state_with_transactions(
        &self,
        checkpoint: &Checkpoint,
        transactions: Vec<SignedTransaction>,
    ) -> Result<PreparedCheckpointState> {
        self.prepare_checkpoint_state_inner(checkpoint, true, Some(transactions), false)
    }

    fn prepare_checkpoint_state_inner(
        &self,
        checkpoint: &Checkpoint,
        assume_conflict_free: bool,
        owned_transactions: Option<Vec<SignedTransaction>>,
        consensus_ordered: bool,
    ) -> Result<PreparedCheckpointState> {
        // An engine halted by a post-commit finalize failure must not execute
        // anything else: the live state is already ahead of the checkpoint
        // metadata, so preparing a retry would re-execute against advanced
        // state and could commit a second checkpoint from a stale base.
        self.ensure_checkpoint_finalization_healthy()?;
        checkpoint.require_current_protocol()?;
        // max_epoch is the zkLogin session's only timeliness bound. Refresh
        // the verifier's chain clock here instead of relying on a local
        // mempool admission having done it earlier.
        kanari_crypto::signatures::zk_authenticator::set_zklogin_chain_epoch(
            self.blockchain_read().epoch(),
        );
        let profile = Self::env_flag_enabled("KANARI_CHECKPOINT_PREPARE_PROFILE");
        let started_at = std::time::Instant::now();
        // The inherited state was validated strictly at startup, and the exact
        // post-execution candidate is validated below before it can be committed.
        // A third scan here would only duplicate that canonical object pass.
        let mut state_snapshot = self.state_read().clone();
        // A staged framework upgrade becomes canonical only through this
        // checkpoint: apply it to the candidate state before the root is
        // computed, and let the normal state commit persist it atomically.
        state_snapshot
            .apply_pending_framework_updates()
            .context("Failed to apply staged framework upgrade")?;
        let state_arc = Arc::new(RwLock::new(state_snapshot));
        let cloned_at = std::time::Instant::now();
        let candidate_txs =
            owned_transactions.unwrap_or_else(|| checkpoint.transactions.iter().cloned().collect());
        let has_transactions = !candidate_txs.is_empty();
        // One committed-index lookup per checkpoint instead of one per tx.
        // Results keep candidate order, so execution order is unchanged.
        let hashes =
            candidate_txs.iter().map(|tx| tx.transaction_hash().to_vec()).collect::<Vec<_>>();
        let committed = self.try_are_transactions_committed(&hashes)?;
        let to_execute = candidate_txs
            .into_iter()
            .zip(committed)
            .filter_map(|(tx, is_committed)| (!is_committed).then_some(tx))
            .collect::<Vec<_>>();

        // The public apply path may receive a checkpoint that never passed
        // through the DAG/mempool verifier. Authenticate every transaction
        // before its sender field is trusted for object ownership.
        for signed_tx in &to_execute {
            signed_tx
                .verified_transaction_hash()
                .with_context(|| "Checkpoint contains a transaction with an invalid signature")?;
        }

        if !consensus_ordered
            && to_execute.iter().any(|signed_tx| signed_tx.transaction.has_shared_object_input())
        {
            bail!("Shared-object transactions require a committed Mysticeti ordering");
        }

        if has_transactions {
            self.apply_system_prologue_to_state(&state_arc, checkpoint.timestamp, false)?;
        }
        let prologue_at = std::time::Instant::now();

        let (_, _, transaction_effects) = if assume_conflict_free {
            self.execute_conflict_free_transactions_parallel_with_effects(
                &to_execute,
                &state_arc,
                Some(checkpoint.timestamp),
                false,
                // This entry point is only used for owned-fastpath snapshots
                // whose conflict keys were already validated at selection.
                true,
            )?
        } else {
            self.execute_tx_waves_deterministic_parallel_with_effects(
                to_execute.clone(),
                &state_arc,
                Some(checkpoint.timestamp),
                false, // persist_objects = false
            )?
        };
        let executed_at = std::time::Instant::now();

        {
            let mut state_write =
                state_arc.write().invariant("state lock poisoned after checkpoint execution");
            // Always rescan at checkpoint boundary: cached inventory is only as
            // trustworthy as every invalidation path, so do not rely on it here.
            state_write
                .validate_no_lost_tokens_and_cache()
                .context("Supply invariant check failed after checkpoint state execution")?;
        }
        let supply_validated_at = std::time::Instant::now();

        // No other task holds the execution state at this point. Move it out
        // instead of cloning the full overlay/access-version maps on the
        // checkpoint hot path.
        let verified_state = match Arc::try_unwrap(state_arc) {
            Ok(lock) => {
                lock.into_inner().invariant("state lock poisoned while taking verified state")
            }
            Err(arc) => {
                arc.read().invariant("state lock poisoned while cloning verified state").clone()
            }
        };
        let computed_root = verified_state.try_compute_state_root()?;
        let rooted_at = std::time::Instant::now();
        if profile {
            eprintln!(
                "checkpoint prepare profile: txs={} clone={:.6}s prologue={:.6}s execute={:.6}s supply_validate={:.6}s root={:.6}s total={:.6}s",
                checkpoint.transactions.len(),
                cloned_at.duration_since(started_at).as_secs_f64(),
                prologue_at.duration_since(cloned_at).as_secs_f64(),
                executed_at.duration_since(prologue_at).as_secs_f64(),
                supply_validated_at.duration_since(executed_at).as_secs_f64(),
                rooted_at.duration_since(supply_validated_at).as_secs_f64(),
                rooted_at.duration_since(started_at).as_secs_f64(),
            );
        }
        Ok(PreparedCheckpointState {
            state_root: computed_root,
            state: verified_state,
            transactions: to_execute,
            effects: transaction_effects,
        })
    }

    /// Helper: Common steps for finalizing Checkpoint to database
    fn finalize_checkpoint(
        &self,
        checkpoint: Checkpoint,
        mut new_state: StateManager,
        validate_supply: bool,
    ) -> Result<()> {
        // Serialize every finalize entry point (DAG producer/ingest, owned
        // fast path, public apply) for this engine and refuse to run once a
        // previous post-commit failure latched it. Holding the guard for the
        // whole function is what guarantees two concurrent finalizes cannot
        // both commit. It is always acquired after `DagEngine`'s
        // `finalization_lock`, never before, so the two cannot deadlock.
        let gate = self.finalization_gate();
        let mut gate_state = gate.state.lock().invariant("checkpoint finalization gate poisoned");
        if let Some(fatal) = gate_state.as_deref() {
            bail!(
                "Checkpoint finalization is halted on this engine: {fatal}. Restart the node to recover committed metadata from the durable checkpoint commit marker."
            );
        }
        let mut checkpoint = checkpoint;
        // Contribute the local authority's signature (idempotent) so a
        // single-authority node satisfies quorum immediately; multi-authority
        // nodes collect the remaining signatures via gossip/pending merge.
        if checkpoint.sequence != 0
            && let Some(key) = &self.consensus_signing_key
        {
            checkpoint.sign_cert(&self.authority_id, key)?;
        }
        let checkpoint_sequence = checkpoint.sequence;
        let (committee, cert_public_keys) = {
            let chain = self.blockchain_read();
            let epoch = chain.epoch();
            self.effective_committee(epoch)
        };
        let valid_sigs = checkpoint.verify_cert_signatures(&committee, &cert_public_keys)?;
        let quorum = crate::consensus::Checkpoint::quorum_threshold(committee.len());
        if checkpoint.sequence != 0 && valid_sigs < quorum {
            // Do not overwrite an existing pending cert for the same sequence with a
            // different checkpoint hash (conflicting proposal / equivocation).
            let dominated = match self.load_pending_quorum_checkpoint()? {
                Some(existing) if existing.sequence == checkpoint.sequence => {
                    existing.hash()? == checkpoint.hash()?
                }
                Some(existing) if existing.sequence > checkpoint.sequence => false,
                _ => true,
            };
            if dominated {
                self.save_pending_quorum_checkpoint(&checkpoint)?;
            }
            anyhow::bail!(
                "checkpoint {} cert quorum not met: valid={} quorum={} committee={} (saved as pending cert)",
                checkpoint.sequence,
                valid_sigs,
                quorum,
                committee.len()
            );
        }
        let profile = Self::env_flag_enabled("KANARI_CHECKPOINT_FINALIZE_PROFILE");
        let started_at = std::time::Instant::now();
        let inspected_at = std::time::Instant::now();
        let has_module_publish =
            Self::transactions_include_module_publish(&checkpoint.transactions);
        let inline_checkpoint_metadata = self.persistent_store.as_ref().is_some_and(|store| {
            !Self::persist_blockchain_json_snapshot_enabled(store)
                && Self::history_retention_checkpoints().is_none()
        });
        // End-of-epoch candidate for this checkpoint, computed purely
        // from the stored state and this checkpoint's timestamp. It is
        // persisted atomically with the checkpoint below and installed
        // into the chain only after the commit succeeds (see
        // `finalize_checkpoint_metadata`), so executions in this
        // checkpoint still observe the previous epoch.
        let epoch_state_after = {
            let chain = self.blockchain_read();
            chain.epoch_state_after(checkpoint.timestamp)
        };

        // Supply validation, checkpoint metadata, and the durable marker are
        // independent reads of the immutable checkpoint/state. Encoding them in
        // parallel keeps the exact bytes and the marker ordering while hiding
        // the larger serialization behind validation. The same raw changes are
        // still passed to the single atomic commit below.
        let (validation_result, (metadata_result, marker_result)) = rayon::join(
            || {
                if validate_supply {
                    // Always rescan at checkpoint boundary: cached inventory is
                    // only as trustworthy as every invalidation path.
                    new_state.validate_no_lost_tokens_and_cache().context(
                        "Supply invariants failed before checkpoint commit (lost/overcount/index mismatch)",
                    )
                } else {
                    Ok(())
                }
            },
            || {
                rayon::join(
                    || -> Result<CheckpointRawChanges> {
                        let Some(store) = self.persistent_store.as_ref() else {
                            return Ok((Vec::new(), Vec::new()));
                        };
                        if inline_checkpoint_metadata {
                            let mut raw = Self::checkpoint_persistence_raw_changes(
                                store,
                                &checkpoint,
                                true,
                                Some(epoch_state_after),
                            )
                            .context("Failed to encode checkpoint metadata for state commit")?;
                            // The lifetime counter is not part of the
                            // (RocksDB-optional) Blockchain blob, so it is
                            // committed atomically with the checkpoint
                            // metadata; otherwise pruning the retained window
                            // makes it fall after a restart.
                            let lifetime_count = self
                                .blockchain_read()
                                .get_transaction_count()
                                .saturating_add(checkpoint.transactions.len());
                            raw.0.push((
                                Self::transaction_count_key().to_vec(),
                                bcs::to_bytes(&(lifetime_count as u64))
                                    .context("Failed to encode lifetime transaction count")?,
                            ));
                            Ok(raw)
                        } else {
                            Ok((Vec::new(), Vec::new()))
                        }
                    },
                    || -> Result<Vec<u8>> {
                        // The marker only exists for durable recovery. An
                        // in-memory engine never writes raw changes, so BCS
                        // encoding a checkpoint with 10k effects here was
                        // pure hot-path overhead (Sui keeps the durable
                        // marker and the execution cache on separate paths).
                        if self.persistent_store.is_none() {
                            return Ok(Vec::new());
                        }
                        bcs::to_bytes(&checkpoint)
                            .context("Failed to serialize durable checkpoint commit marker")
                    },
                )
            },
        );
        // Preserve the original error priority: validation, then metadata,
        // then marker. Results are assembled in the original key order.
        validation_result?;
        let (mut raw_updates, raw_deletes) = metadata_result?;
        let marker = marker_result?;
        if !marker.is_empty() {
            // One marker key: overwriting an unrecovered marker would destroy
            // the only metadata copy of an earlier committed checkpoint.
            if let Some(store) = &self.persistent_store
                && let Some(existing) =
                    store.load::<Checkpoint>(Self::pending_checkpoint_commit_key())?
                && existing.sequence != checkpoint.sequence
            {
                anyhow::bail!(
                    "Unrecovered checkpoint commit marker {} is still pending; refusing to overwrite it with checkpoint {}",
                    existing.sequence,
                    checkpoint.sequence
                );
            }
            raw_updates.push((Self::pending_checkpoint_commit_key().to_vec(), marker));
        }
        let validated_at = std::time::Instant::now();

        // Pre-validate the checkpoint against the chain BEFORE the irreversible
        // state commit below. The authoritative re-check still runs after the
        // commit (under the chain write lock), but a deterministic rejection
        // there would otherwise leave advanced state with an uncommitted
        // checkpoint, and a retry would re-execute against that state.
        let ordered_tx_hashes =
            crate::blockchain::Blockchain::checkpoint_transaction_hashes(&checkpoint)?;
        self.blockchain_read()
            .prevalidate_checkpoint(&checkpoint, &ordered_tx_hashes)
            .context("Checkpoint rejected before state commit")?;

        // Commit the staged state outside the global state lock. The previous
        // live state stays installed until commit succeeds, so a RocksDB failure
        // cannot expose a new in-memory state paired with old checkpoint metadata.
        // Only the final pointer swap needs the write lock.
        let mut committed_state = new_state;
        if self.persistent_store.is_some() {
            committed_state
                .commit_with_raw_changes(raw_updates, raw_deletes)
                .context("Failed to commit state and checkpoint marker to RocksDB")?;
        } else {
            committed_state.commit().context("Failed to commit state to RocksDB")?;
        }
        {
            let mut live_state = self.state_write();
            *live_state = committed_state;
        }
        #[cfg(test)]
        gate.commits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        #[cfg(test)]
        let inject_metadata_failure =
            gate.fail_next_metadata.swap(false, std::sync::atomic::Ordering::SeqCst);
        let committed_at = std::time::Instant::now();

        // The state commit above is the point of no return: the new state is
        // durable and installed. Every failure from here on is fatal, not
        // retryable. Treating it as retryable kept the batch pending and made
        // the caller retry against the already-advanced state (re-execution),
        // potentially committing a second checkpoint from a stale base. Latch
        // the engine instead so production stops; the durable checkpoint
        // commit marker written with the state lets a restart recover the
        // metadata.
        let mut cache_cleared_at = committed_at;
        let mut metadata_at = committed_at;
        let mut durable_marker_at = committed_at;
        let post_commit = (|| -> Result<()> {
            for runtime in &self.runtime_pool {
                runtime.clear_object_cache()?;
            }
            cache_cleared_at = std::time::Instant::now();

            #[cfg(test)]
            if inject_metadata_failure {
                anyhow::bail!("injected post-commit metadata finalization failure");
            }
            self.finalize_checkpoint_metadata(
                checkpoint,
                inline_checkpoint_metadata,
                ordered_tx_hashes,
            )?;
            metadata_at = std::time::Instant::now();

            // The checkpoint now commits the staged framework bytes. Clearing
            // is idempotent: if it fails, the next checkpoint re-applies the
            // same bytes and retries the clear.
            if let Err(error) = self.runtime_pool[0].clear_pending_framework_updates() {
                log::error!("Failed to clear staged framework upgrade after commit: {error:#}");
            }

            if has_module_publish {
                for runtime in &self.runtime_pool {
                    runtime
                        .refresh_committed_modules()
                        .context("Failed to refresh Move VM modules after checkpoint commit")?;
                }
            }

            if let Some(store) = &self.persistent_store {
                store
                    .delete(Self::pending_checkpoint_commit_key())
                    .context("Failed to clear durable checkpoint commit marker")?;
            }
            durable_marker_at = std::time::Instant::now();
            Ok(())
        })();
        if let Err(error) = post_commit {
            let fatal = format!(
                "checkpoint {checkpoint_sequence} state was committed and installed, but post-commit finalization failed: {error:#}"
            );
            *gate_state = Some(fatal.clone());
            return Err(error.context(format!(
                "Checkpoint production is halted after a fatal post-commit finalize failure ({fatal}). Retrying would re-execute against the advanced state; restart the node to recover checkpoint metadata from the durable commit marker."
            )));
        }

        if profile {
            eprintln!(
                "checkpoint finalize profile: inspect={:.6}s validate={:.6}s commit={:.6}s clear_cache={:.6}s metadata_mempool={:.6}s durable_marker={:.6}s total={:.6}s",
                inspected_at.duration_since(started_at).as_secs_f64(),
                validated_at.duration_since(inspected_at).as_secs_f64(),
                committed_at.duration_since(validated_at).as_secs_f64(),
                cache_cleared_at.duration_since(committed_at).as_secs_f64(),
                metadata_at.duration_since(cache_cleared_at).as_secs_f64(),
                durable_marker_at.duration_since(metadata_at).as_secs_f64(),
                durable_marker_at.duration_since(started_at).as_secs_f64(),
            );
        }

        Ok(())
    }

    fn finalize_checkpoint_metadata(
        &self,
        checkpoint: Checkpoint,
        checkpoint_metadata_already_persisted: bool,
        ordered_tx_hashes: Vec<Vec<u8>>,
    ) -> Result<()> {
        let profile = Self::env_flag_enabled("KANARI_CHECKPOINT_METADATA_PROFILE");
        let started_at = std::time::Instant::now();
        let tx_count = checkpoint.transactions.len();
        let checkpoint_sequence = checkpoint.sequence;
        let checkpoint_timestamp = checkpoint.timestamp;
        // Capture committed hashes before moving the checkpoint into chain
        // storage; cloning 100k signed transactions just to drain the mempool
        // is pure hot-path overhead.
        // Capture canonical hashes once, in checkpoint order. The same vector
        // feeds the mempool drain set and the blockchain index, so (sequence,
        // index) pairs and duplicate detection stay identical while the chain
        // write lock does not re-walk every signed transaction. The hashes
        // were already computed for the pre-commit validation above.
        // Fixed-size keys avoid one heap allocation per committed transaction;
        // checkpoint hashes are canonical 32-byte digests.
        let committed_hashes: ahash::AHashSet<[u8; 32]> = ordered_tx_hashes
            .iter()
            .map(|hash| committed_hash_key(hash, "transaction hash"))
            .collect();
        // 1. Update blockchain metadata in-memory. Duplicate detection and the
        // vertex index key are prepared before taking the write lock; only
        // sequence/replay checks and insertion stay under the lock.
        let chain_vertex_set_hash =
            crate::blockchain::Blockchain::checkpoint_vertex_set_hash(&checkpoint);
        let (previous_epoch, new_epoch, crossed) = {
            let mut chain = self.blockchain_write();
            chain.add_checkpoint_with_prevalidated_hashes(
                checkpoint,
                true,
                ordered_tx_hashes,
                chain_vertex_set_hash,
            )?;
            // Install the end-of-epoch advance only now that the commit
            // is durable; idempotent with the candidate encoded into
            // the atomic checkpoint write above.
            let previous_epoch = chain.epoch();
            let crossed = chain.advance_epoch_to_timestamp(checkpoint_timestamp);
            let new_epoch = chain.epoch();
            if crossed > 0 {
                tracing::info!(
                    checkpoint = checkpoint_sequence,
                    crossed,
                    epoch = new_epoch,
                    "Epoch boundary crossed at checkpoint commit"
                );
            }
            (previous_epoch, new_epoch, crossed)
        };
        if crossed > 0 {
            self.rotate_committee_if_scheduled(previous_epoch, new_epoch);
        }
        let chain_added_at = std::time::Instant::now();

        // 2. Persist blockchain state before draining the live mempool view.
        if self.persistent_store.is_some() && !checkpoint_metadata_already_persisted {
            let chain = self.blockchain_read();
            if let Err(e) = self.persist_blockchain_snapshot(&chain) {
                drop(chain);
                anyhow::bail!(
                    "Failed to persist blockchain metadata for checkpoint {checkpoint_sequence}: {e}. The committed state is protected by a durable recovery marker; restart the node to finish metadata recovery."
                );
            }
        }
        let persisted_at = std::time::Instant::now();

        // 3. Remove committed transactions from pending pool.
        {
            let mut mempool = self.mempool_write();
            // The mempool and checkpoint use different sort keys, so compare as
            // sets instead of relying on zip order. When every pending tx is
            // committed, all derived indexes can be cleared in O(1).
            // `pending_tx_hashes` mirrors `pending_txs`; test the set directly
            // instead of scanning the underlying records. The length guard
            // keeps this safe even if a future bug lets the two views diverge.
            let can_clear_all_pending = mempool.pending_txs.len()
                == mempool.pending_tx_hashes.len()
                && mempool.pending_txs.len() == committed_hashes.len()
                && committed_hashes
                    .iter()
                    .all(|hash| mempool.pending_tx_hashes.contains(hash.as_slice()));
            if can_clear_all_pending {
                // Dropping 100k pending records (each with several owned key
                // strings) is pure cleanup work. Move the whole state out and
                // release it off the checkpoint critical path; the live mempool
                // is already empty from the caller's perspective.
                let drained = std::mem::take(&mut *mempool);
                std::thread::spawn(move || drop(drained));
            } else {
                // Partition once instead of collecting metadata clones and
                // running a second retain. Survivor order and decrement order
                // stay identical to the previous implementation.
                let pending = std::mem::take(&mut mempool.pending_txs);
                let mut kept = Vec::with_capacity(pending.len());
                let mut removed_bytes = 0usize;
                for tx in pending {
                    if !committed_hashes.contains(&committed_hash_key(&tx.tx_hash, "pending hash"))
                    {
                        kept.push(tx);
                        continue;
                    }
                    removed_bytes = removed_bytes.saturating_add(tx.size_bytes);
                    Self::decrement_pending_count(
                        &mut mempool.pending_sender_counts,
                        &tx.normalized_sender,
                    );
                    Self::decrement_pending_count(
                        &mut mempool.pending_primary_access_counts,
                        &tx.primary_access_key,
                    );
                    Self::decrement_pending_count(
                        &mut mempool.pending_congestion_access_counts,
                        &tx.congestion_access_key,
                    );
                    Self::decrement_pending_count(
                        &mut mempool.pending_access_counts,
                        &tx.primary_access_key,
                    );
                    for access_key in &tx.access_keys {
                        Self::decrement_pending_count(
                            &mut mempool.pending_access_counts,
                            access_key,
                        );
                    }
                }
                mempool.pending_txs = kept;
                mempool.pending_bytes = mempool.pending_bytes.saturating_sub(removed_bytes);
                mempool.pending_tx_hashes.retain(|hash| {
                    !committed_hashes.contains(&committed_hash_key(hash, "pending hash"))
                });
            }
        }
        // Checkpoint metadata is durable at this point, so persisted
        // pending copies of the committed transactions can go. A crash
        // before or during deletion is safe: boot reload drops
        // already-executed entries instead of re-admitting them.
        let committed_hash_list: Vec<[u8; 32]> = committed_hashes.iter().copied().collect();
        self.delete_persisted_pending_transactions(&committed_hash_list);
        let mempool_drained_at = std::time::Instant::now();

        if profile {
            eprintln!(
                "checkpoint metadata profile: txs={} chain_add={:.6}s persist_snapshot={:.6}s mempool_drain={:.6}s total={:.6}s",
                tx_count,
                chain_added_at.duration_since(started_at).as_secs_f64(),
                persisted_at.duration_since(chain_added_at).as_secs_f64(),
                mempool_drained_at.duration_since(persisted_at).as_secs_f64(),
                mempool_drained_at.duration_since(started_at).as_secs_f64(),
            );
        }

        Ok(())
    }
    /// Applies a previously prepared checkpoint to the blockchain state.
    pub(crate) fn apply_prepared_checkpoint(
        &self,
        checkpoint: Checkpoint,
        verified_state: StateManager,
        requires_runtime_side_effect_persistence: bool,
        validate_supply: bool,
    ) -> Result<()> {
        if requires_runtime_side_effect_persistence {
            tracing::debug!(
                checkpoint = checkpoint.sequence,
                "Skipping checkpoint side-effect replay: verified_state commit is the canonical source of truth, and replaying persistence against the same backing store can skew object versions during restart/recovery paths."
            );
        }

        self.finalize_checkpoint(checkpoint, verified_state, validate_supply)
    }

    /// Try to finalize a pending quorum checkpoint if cert now meets quorum.
    pub fn try_finalize_pending_quorum_checkpoint(&self) -> Result<bool> {
        let Some(pending) = self.pending_quorum_checkpoint_quorum_met()? else {
            return Ok(false);
        };
        // Ensure we are still at the expected previous height: the pending
        // checkpoint must be the next one after the current height.
        let current_height = self.blockchain_read().height();
        if pending.sequence != current_height + 1 {
            return Ok(false);
        }
        self.apply_checkpoint(pending)?;
        self.clear_pending_quorum_checkpoint()?;
        Ok(true)
    }

    /// Applies a checkpoint end-to-end, preparing state and finalizing it.
    pub fn apply_checkpoint(&self, checkpoint: Checkpoint) -> Result<()> {
        info!(
            "[ENGINE] Applying checkpoint {} with {} txs",
            checkpoint.sequence,
            checkpoint.transactions.len()
        );

        let prepared = self.prepare_checkpoint_state(&checkpoint)?;
        self.ensure_checkpoint_root_matches(&checkpoint, &prepared.state_root)?;
        anyhow::ensure!(
            !prepared.transactions.is_empty() || checkpoint.transactions.is_empty(),
            "Checkpoint {} contains only already-committed transactions; refusing to re-index them",
            checkpoint.sequence
        );

        // Finalize exactly what was executed. Keeping the original transaction
        // list would re-index filtered (already committed) hashes and inflate
        // the lifetime count.
        let mut committed = checkpoint;
        committed.transactions = prepared.transactions.into();
        committed.transaction_effects = prepared.effects.into();
        let requires_runtime_side_effect_persistence =
            Self::requires_runtime_side_effect_persistence(&committed.transactions);
        self.apply_prepared_checkpoint(
            committed,
            prepared.state,
            requires_runtime_side_effect_persistence,
            true,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::test_support::{fund_sender_with_coin, signed_transfer_with_refs};
    use kanari_crypto::keys::{CurveType, generate_keypair};
    use std::sync::Barrier;
    use std::sync::atomic::Ordering;

    /// Next checkpoint on the current chain with the given transactions and no
    /// DAG vertices (the metadata path only needs sequence/prev-hash linkage).
    fn next_checkpoint(
        engine: &BlockchainEngine,
        transactions: Vec<SignedTransaction>,
    ) -> Checkpoint {
        let chain = engine.blockchain_read();
        Checkpoint::new(
            chain.latest_checkpoint().sequence.saturating_add(1),
            Vec::new(),
            transactions,
            Vec::new(),
            1,
            chain.latest_checkpoint().hash().unwrap(),
        )
    }

    fn funded_transfer(
        engine: &BlockchainEngine,
    ) -> (SignedTransaction, Checkpoint, PreparedCheckpointState) {
        let sender = generate_keypair(CurveType::Ed25519).unwrap();
        let recipient = generate_keypair(CurveType::Ed25519).unwrap();
        fund_sender_with_coin(engine, &sender.address, "0xaaaa", 3_000_000);
        fund_sender_with_coin(engine, &sender.address, "0x1001", 1_000_000);
        engine.state_write().commit().unwrap();

        let tx = signed_transfer_with_refs(
            &sender,
            &recipient.address,
            "0xaaaa",
            3_000_000,
            "0x1001",
            1_000_000,
        );
        let mut checkpoint = next_checkpoint(engine, vec![tx.clone()]);
        let prepared = engine.prepare_checkpoint_state(&checkpoint).unwrap();
        checkpoint.state_root = prepared.state_root.clone();
        (tx, checkpoint, prepared)
    }

    #[test]
    fn staged_framework_upgrade_commits_with_the_next_checkpoint() {
        let temp = tempfile::tempdir().unwrap();
        let engine = BlockchainEngine::new_dir(temp.path().to_str().unwrap()).unwrap();
        let store = engine.persistent_store.as_ref().unwrap().clone();
        let vm_state = kanari_adapter::storage::move_vm_state::MoveVMState::new(store);
        let module_id = vm_state
            .get_all_module_ids()
            .unwrap()
            .into_iter()
            .find(|id| {
                *id.address() == kanari_types::address::Address::kanari_system_account_address()
            })
            .expect("genesis has system framework modules");
        let old = vm_state.try_get_canonical_module(&module_id).unwrap().unwrap();
        let mut new = old.clone();
        new.push(0); // any different payload; apply does not re-verify module bytes
        vm_state.stage_framework_module(&module_id, &new).unwrap();
        assert_eq!(vm_state.try_get_module(&module_id).unwrap(), Some(new.clone()));

        let mut checkpoint = next_checkpoint(&engine, Vec::new());
        let prepared = engine.prepare_checkpoint_state(&checkpoint).unwrap();
        checkpoint.state_root = prepared.state_root.clone();
        engine.apply_prepared_checkpoint(checkpoint, prepared.state, false, true).unwrap();

        assert!(vm_state.pending_framework_updates().unwrap().is_empty());
        assert_eq!(vm_state.try_get_canonical_module(&module_id).unwrap(), Some(new));
    }

    #[test]
    fn staged_framework_upgrade_survives_restart_without_becoming_canonical_early() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().to_str().unwrap();
        let (module_id, staged_bytes) = {
            let engine = BlockchainEngine::new_dir(data_dir).unwrap();
            let store = engine.persistent_store.as_ref().unwrap().clone();
            let vm_state = kanari_adapter::storage::move_vm_state::MoveVMState::new(store);
            let module_id = vm_state
                .get_all_module_ids()
                .unwrap()
                .into_iter()
                .find(|id| {
                    *id.address() == kanari_types::address::Address::kanari_system_account_address()
                })
                .expect("genesis has system framework modules");
            let old = vm_state.try_get_canonical_module(&module_id).unwrap().unwrap();
            let mut staged = old.clone();
            staged.push(0xA5);
            vm_state.stage_framework_module(&module_id, &staged).unwrap();
            assert_eq!(vm_state.try_get_module(&module_id).unwrap(), Some(staged.clone()));
            assert_eq!(vm_state.try_get_canonical_module(&module_id).unwrap(), Some(old));
            (module_id, staged)
        };

        // A restart must preserve the staged overlay, but must not silently
        // promote it into the canonical framework without a checkpoint.
        let engine = BlockchainEngine::new_dir(data_dir).unwrap();
        let store = engine.persistent_store.as_ref().unwrap().clone();
        let vm_state = kanari_adapter::storage::move_vm_state::MoveVMState::new(store);
        assert_eq!(
            vm_state.pending_framework_updates().unwrap().len(),
            1,
            "staged framework update must survive restart"
        );
        assert_eq!(vm_state.try_get_module(&module_id).unwrap(), Some(staged_bytes.clone()));
        assert_ne!(
            vm_state.try_get_canonical_module(&module_id).unwrap(),
            Some(staged_bytes.clone()),
            "staged bytes must not become canonical before checkpoint commit"
        );

        let mut checkpoint = next_checkpoint(&engine, Vec::new());
        let prepared = engine.prepare_checkpoint_state(&checkpoint).unwrap();
        checkpoint.state_root = prepared.state_root.clone();
        engine.apply_prepared_checkpoint(checkpoint, prepared.state, false, true).unwrap();

        assert!(
            vm_state.pending_framework_updates().unwrap().is_empty(),
            "staging must clear only after checkpoint commit"
        );
        assert_eq!(vm_state.try_get_canonical_module(&module_id).unwrap(), Some(staged_bytes));
    }

    #[test]
    fn post_commit_finalize_failure_halts_the_engine() {
        let engine = BlockchainEngine::new_in_memory().unwrap();
        let (_tx, checkpoint, prepared) = funded_transfer(&engine);
        let committed_root = prepared.state_root.clone();
        let gate = engine.finalization_gate();

        // A second, fully prepared checkpoint that must never commit after the
        // first finalize fails post-commit.
        let mut retry = next_checkpoint(&engine, Vec::new());
        let retry_prepared = engine.prepare_checkpoint_state(&retry).unwrap();
        retry.state_root = retry_prepared.state_root.clone();

        gate.fail_next_metadata.store(true, Ordering::SeqCst);
        let error = engine
            .apply_prepared_checkpoint(checkpoint, prepared.state, false, true)
            .expect_err("post-commit metadata failure must surface");
        let error_chain = format!("{error:#}");
        assert!(error_chain.contains("halted"), "unexpected error: {error_chain}");
        assert!(error_chain.contains("injected post-commit"), "{error_chain}");

        // The state commit happened (it is the point of no return) but the
        // checkpoint metadata did not.
        assert_eq!(gate.commits.load(Ordering::SeqCst), 1);
        assert_eq!(engine.blockchain_read().height(), 0);
        assert_eq!(engine.state_read().try_compute_state_root().unwrap(), committed_root);

        // The engine is latched: neither a new prepare nor the already
        // prepared checkpoint may execute or commit again.
        let error = match engine.prepare_checkpoint_state(&next_checkpoint(&engine, Vec::new())) {
            Ok(_) => panic!("halted engine must refuse to prepare"),
            Err(error) => error,
        };
        assert!(format!("{error:#}").contains("halted"), "{error:#}");
        let error = engine
            .apply_prepared_checkpoint(retry, retry_prepared.state, false, true)
            .expect_err("halted engine must refuse to finalize");
        assert!(format!("{error:#}").contains("halted"), "{error:#}");
        assert_eq!(gate.commits.load(Ordering::SeqCst), 1);
        assert_eq!(engine.blockchain_read().height(), 0);
    }

    #[test]
    fn restart_recovers_metadata_after_post_commit_finalize_failure() {
        let temp_dir = tempfile::tempdir().unwrap();
        let data_dir = temp_dir.path().to_str().unwrap();
        let committed_root;
        {
            let engine = BlockchainEngine::new_dir(data_dir).unwrap();
            let (_tx, checkpoint, prepared) = funded_transfer(&engine);
            committed_root = prepared.state_root.clone();
            engine.finalization_gate().fail_next_metadata.store(true, Ordering::SeqCst);
            let error = engine
                .apply_prepared_checkpoint(checkpoint, prepared.state, false, true)
                .expect_err("post-commit metadata failure must surface");
            assert!(format!("{error:#}").contains("halted"), "{error:#}");
            assert!(
                engine
                    .persistent_store
                    .as_ref()
                    .unwrap()
                    .load::<Checkpoint>(BlockchainEngine::pending_checkpoint_commit_key())
                    .unwrap()
                    .is_some(),
                "the durable commit marker must survive the fatal finalize"
            );
        }

        // Operator restart: startup recovery finishes the metadata from the
        // durable marker instead of re-executing against advanced state.
        let restarted = BlockchainEngine::new_dir(data_dir).unwrap();
        assert_eq!(restarted.blockchain_read().height(), 1);
        assert_eq!(restarted.state_read().try_compute_state_root().unwrap(), committed_root);
        assert!(
            restarted
                .persistent_store
                .as_ref()
                .unwrap()
                .load::<Checkpoint>(BlockchainEngine::pending_checkpoint_commit_key())
                .unwrap()
                .is_none(),
            "startup recovery must clear the durable commit marker"
        );
    }

    #[test]
    fn finalization_gate_is_shared_by_engine_clones_but_not_engines() {
        let engine = BlockchainEngine::new_in_memory().unwrap();
        let clone = engine.clone_for_dag();
        let gate = engine.finalization_gate();
        let clone_gate = clone.finalization_gate();
        assert!(
            Arc::ptr_eq(&gate, &clone_gate),
            "the DAG clone must share the engine's gate even though it has its own DAG cache"
        );
        let other = BlockchainEngine::new_in_memory().unwrap();
        assert!(!Arc::ptr_eq(&gate, &other.finalization_gate()));

        let held = gate.state.lock().unwrap();
        assert!(clone_gate.state.try_lock().is_err(), "the gate must serialize clones");
        drop(held);
        assert!(clone_gate.state.try_lock().is_ok());
    }

    #[test]
    fn concurrent_finalizes_commit_exactly_once() {
        let engine = BlockchainEngine::new_in_memory().unwrap();
        let gate = engine.finalization_gate();
        let rounds = 4u64;
        for round in 0..rounds {
            let mut left = next_checkpoint(&engine, Vec::new());
            let mut right = next_checkpoint(&engine, Vec::new());
            let left_prepared = engine.prepare_checkpoint_state(&left).unwrap();
            let right_prepared = engine.prepare_checkpoint_state(&right).unwrap();
            left.state_root = left_prepared.state_root;
            right.state_root = right_prepared.state_root;

            let barrier = Arc::new(Barrier::new(3));
            let left_engine = engine.clone_for_dag();
            let right_engine = engine.clone_for_dag();
            let left_barrier = barrier.clone();
            let right_barrier = barrier.clone();
            let left_handle = std::thread::spawn(move || {
                left_barrier.wait();
                left_engine.apply_prepared_checkpoint(left, left_prepared.state, false, true)
            });
            let right_handle = std::thread::spawn(move || {
                right_barrier.wait();
                right_engine.apply_prepared_checkpoint(right, right_prepared.state, false, true)
            });
            barrier.wait();
            let left_result = left_handle.join().unwrap();
            let right_result = right_handle.join().unwrap();
            assert!(
                left_result.is_ok() ^ right_result.is_ok(),
                "exactly one concurrent finalize must commit: left={left_result:?} right={right_result:?}"
            );
            assert_eq!(
                gate.commits.load(Ordering::SeqCst) as u64,
                round + 1,
                "exactly one state commit per round"
            );
        }
        assert_eq!(engine.blockchain_read().height(), rounds);
    }
}
