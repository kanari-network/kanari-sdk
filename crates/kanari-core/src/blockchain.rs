// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! In-memory blockchain state with bounded checkpoint retention.
//!
//! The [`Blockchain`] struct maintains the ordered chain of DAG checkpoints,
//! a lifetime transaction hash index for replay protection, and a bounded
//! working set of recent checkpoints (capped at 1000). Older checkpoints
//! are evicted from the deque but their transaction count is preserved
//! for monotonicity.

use crate::consensus::Checkpoint;
use anyhow::Result;
use kanari_types::error::KanariUnwrapExt;
use kanari_types::hash::blake3;
use kanari_types::protocol::{MAX_RETAINED_BLOCKS, MAX_RETAINED_TX_HASHES};
use kanari_types::transaction::{SignedTransaction, TransactionEffects};
use kanari_types::tx_context::TxContextModule;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

mod serde_vecdeque {
    use super::{Result, Serialize, VecDeque};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S, T>(data: &VecDeque<T>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Serialize,
    {
        data.iter().collect::<Vec<_>>().serialize(serializer)
    }

    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<VecDeque<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        let vec: Vec<T> = Vec::deserialize(deserializer)?;
        Ok(vec.into_iter().collect())
    }
}

/// In-memory blockchain state with bounded checkpoint retention.
///
/// Maintains the ordered chain of DAG checkpoints, a lifetime transaction
/// hash index for replay protection, and a bounded working set of recent
/// checkpoints (capped at [`MAX_RETAINED_BLOCKS`]). Older checkpoints are
/// evicted from the deque but their transaction count is preserved in
/// `total_transaction_count` for monotonicity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Blockchain {
    #[serde(default = "default_dag_checkpoints", with = "serde_vecdeque")]
    pub dag_checkpoints: VecDeque<Checkpoint>,
    #[serde(skip)]
    executed_tx_hashes: HashSet<Vec<u8>>,
    #[serde(skip)]
    tx_hash_queue: VecDeque<Vec<u8>>,
    #[serde(skip)]
    tx_location_index: HashMap<Vec<u8>, (u64, usize)>,
    #[serde(default)]
    total_transaction_count: usize,
    /// Stored epoch (see [`Blockchain::epoch`]). Persisted alongside the
    /// checkpoints (epoch-state store key / JSON snapshot); defaults to
    /// genesis epoch 0 for pre-epoch snapshots, then bootstraps migrate.
    #[serde(default)]
    epoch: u64,
    /// Stored start timestamp (ms) of the current epoch: genesis anchor
    /// plus `epoch * epoch_duration_ms` at the last advance.
    #[serde(default)]
    epoch_start_timestamp_ms: u64,
    /// Stored epoch length (ms): the protocol duration snapshot this
    /// chain advances with. Changing the protocol constant later only
    /// affects chains initialized after the change; stored boundaries
    /// are never reinterpreted.
    #[serde(default = "default_epoch_duration_ms")]
    epoch_duration_ms: u64,
    /// Hash of committed vertex sets → checkpoint sequence, for O(1)
    /// duplicate detection during commit (avoids O(n) linear scan).
    #[serde(skip)]
    pub(crate) committed_vertex_sets: HashMap<[u8; 32], u64>,
}

fn default_epoch_duration_ms() -> u64 {
    TxContextModule::EPOCH_DURATION_MS
}

fn default_dag_checkpoints() -> VecDeque<Checkpoint> {
    let mut checkpoints = VecDeque::new();
    checkpoints.push_back(Checkpoint::genesis());
    checkpoints
}

impl Blockchain {
    /// Creates a new blockchain pre-loaded with the genesis checkpoint.
    #[must_use]
    pub fn new() -> Self {
        Self::with_genesis(Checkpoint::genesis())
    }

    /// Creates a new blockchain pre-loaded with an explicit genesis
    /// checkpoint (custom genesis addresses).
    #[must_use]
    pub fn with_genesis(genesis: Checkpoint) -> Self {
        let epoch_start_timestamp_ms = genesis.timestamp;
        Self {
            dag_checkpoints: vec![genesis].into(),
            executed_tx_hashes: HashSet::new(),
            tx_hash_queue: VecDeque::new(),
            tx_location_index: HashMap::new(),
            total_transaction_count: 0,
            committed_vertex_sets: HashMap::new(),
            epoch: TxContextModule::DEFAULT_EPOCH,
            epoch_start_timestamp_ms,
            epoch_duration_ms: TxContextModule::EPOCH_DURATION_MS,
        }
    }

    /// Returns a reference to the most recently committed checkpoint.
    #[must_use]
    pub fn latest_checkpoint(&self) -> &Checkpoint {
        self.dag_checkpoints
            .back()
            .invariant("blockchain must contain at least the genesis checkpoint")
    }

    /// Returns the sequence number of the latest checkpoint (chain height).
    #[must_use]
    pub fn height(&self) -> u64 {
        self.latest_checkpoint().sequence
    }

    /// Recorded creation timestamp (ms) of the genesis checkpoint — the
    /// anchor epoch boundaries are scheduled from. Genesis is always
    /// retained, so this is stable for the life of the chain.
    #[must_use]
    pub fn genesis_timestamp(&self) -> Option<u64> {
        // Genesis is retained for the life of the chain (eviction keeps
        // sequence 0). A missing value is corruption, but read paths remain
        // total and callers can fail or recover explicitly instead of
        // confusing corruption with a real timestamp of zero.
        self.get_checkpoint(0).map(|genesis| genesis.timestamp)
    }

    /// Adopt the manifest-pinned genesis timestamp on a fresh chain
    /// (height 0 only, before any checkpoint commits): rewrites the
    /// genesis checkpoint's timestamp and, while epoch 0 has not
    /// advanced, the stored epoch start with it. Genesis hash and
    /// state root exclude the timestamp, so this cannot fork the
    /// chain. Returns whether the pin was applied.
    pub fn pin_genesis_timestamp(&mut self, timestamp_ms: u64) -> bool {
        if timestamp_ms == 0 || self.height() != 0 {
            return false;
        }
        let Some(genesis) = self.dag_checkpoints.front_mut() else {
            return false;
        };
        if genesis.sequence != 0 {
            return false;
        }
        let previous = genesis.timestamp;
        genesis.timestamp = timestamp_ms;
        if self.epoch == 0 && self.epoch_start_timestamp_ms == previous {
            self.epoch_start_timestamp_ms = timestamp_ms;
        }
        true
    }

    /// Stored current epoch. Advances only via
    /// [`Blockchain::advance_epoch_to_timestamp`] at checkpoint commit;
    /// this stored value is what `tx_context::epoch`, mempool admission
    /// expiry, and the RPC-reported epoch all read.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Stored start timestamp (ms) of the current epoch.
    #[must_use]
    pub fn epoch_start_timestamp_ms(&self) -> u64 {
        self.epoch_start_timestamp_ms
    }

    /// Stored epoch length (ms) this chain advances with.
    #[must_use]
    pub fn epoch_duration_ms(&self) -> u64 {
        if self.epoch_duration_ms == 0 {
            TxContextModule::EPOCH_DURATION_MS
        } else {
            self.epoch_duration_ms
        }
    }

    /// Pure end-of-epoch advance: the `(epoch, epoch_start, duration)`
    /// that would be stored after committing a checkpoint at
    /// `timestamp_ms`. Boundaries are scheduled from the stored start
    /// with the stored duration, so advancing is deterministic and
    /// idempotent for a repeated timestamp.
    #[must_use]
    pub fn epoch_state_after(&self, timestamp_ms: u64) -> (u64, u64, u64) {
        let duration = self.epoch_duration_ms();
        // First-checkpoint rebase (see `advance_epoch_to_timestamp`):
        // while the stored start is still the pinned genesis anchor —
        // candidate computed pre-commit at height 0, or installed just
        // after the first checkpoint at height 1 — epoch 0's start
        // anchors to that checkpoint's timestamp instead. Once rebased
        // (start differs from genesis) normal scheduled math applies.
        if self.epoch == 0
            && self.height() <= 1
            && self
                .genesis_timestamp()
                .is_some_and(|timestamp| self.epoch_start_timestamp_ms == timestamp)
        {
            return (0, timestamp_ms, duration);
        }
        let elapsed = timestamp_ms.saturating_sub(self.epoch_start_timestamp_ms) / duration;
        if elapsed == 0 {
            return (self.epoch, self.epoch_start_timestamp_ms, duration);
        }
        (
            self.epoch.saturating_add(elapsed),
            self.epoch_start_timestamp_ms.saturating_add(elapsed.saturating_mul(duration)),
            duration,
        )
    }

    /// Advance the stored epoch over every scheduled boundary at or
    /// before `timestamp_ms` (end-of-epoch at checkpoint commit).
    /// Returns how many epochs were crossed (0 = unchanged).
    pub fn advance_epoch_to_timestamp(&mut self, timestamp_ms: u64) -> u64 {
        // The first committed checkpoint anchors epoch 0 to real chain
        // time (see `epoch_state_after`): rebasing the start to the
        // first checkpoint's consensus-agreed timestamp keeps epoch 0
        // covering the chain's first full epoch duration instead of
        // instantly expiring sessions created at genesis.
        let next = self.epoch_state_after(timestamp_ms);
        let crossed = next.0.saturating_sub(self.epoch);
        if next != (self.epoch, self.epoch_start_timestamp_ms, self.epoch_duration_ms()) {
            self.epoch = next.0;
            self.epoch_start_timestamp_ms = next.1;
            self.epoch_duration_ms = next.2;
        }
        crossed
    }

    /// Install a migrated/loaded epoch state (bootstrap only).
    pub fn set_epoch_state(
        &mut self,
        epoch: u64,
        epoch_start_timestamp_ms: u64,
        epoch_duration_ms: u64,
    ) {
        self.epoch = epoch;
        self.epoch_start_timestamp_ms = epoch_start_timestamp_ms;
        self.epoch_duration_ms = if epoch_duration_ms == 0 {
            TxContextModule::EPOCH_DURATION_MS
        } else {
            epoch_duration_ms
        };
    }

    /// Returns `true` if the given transaction hash has already been executed
    /// and is present in the replay-protection index.
    #[must_use]
    pub fn is_transaction_hash_executed(&self, tx_hash: &[u8]) -> bool {
        self.executed_tx_hashes.contains(tx_hash)
    }

    /// Whether replay-protection currently holds any committed transaction.
    pub(crate) fn has_executed_transactions(&self) -> bool {
        !self.executed_tx_hashes.is_empty()
    }

    /// Restore the deterministic genesis checkpoint in snapshots written by
    /// older retention logic that evicted sequence zero.
    pub(crate) fn ensure_genesis_retained(&mut self) -> bool {
        if self.dag_checkpoints.front().is_some_and(|checkpoint| checkpoint.sequence == 0) {
            return false;
        }

        self.dag_checkpoints.push_front(Checkpoint::genesis());
        while self.dag_checkpoints.len() > MAX_RETAINED_BLOCKS {
            self.dag_checkpoints.remove(1);
        }
        true
    }

    fn retained_transaction_count(&self) -> usize {
        self.dag_checkpoints.iter().map(|checkpoint| checkpoint.transactions.len()).sum()
    }

    /// Records one transaction in the hash index. Callers that insert many
    /// transactions must call [`Self::evict_retained_tx_hashes`] afterwards
    /// (or after each insert, matching the previous inline behavior).
    fn track_one_transaction(&mut self, hash: Vec<u8>, sequence: u64, index: usize) {
        if self.executed_tx_hashes.insert(hash.clone()) {
            self.tx_hash_queue.push_back(hash.clone());
            self.total_transaction_count = self.total_transaction_count.saturating_add(1);
        }
        self.tx_location_index.insert(hash, (sequence, index));
    }

    /// Evicts hashes beyond the retention window.
    fn evict_retained_tx_hashes(&mut self) {
        while self.tx_hash_queue.len() > MAX_RETAINED_TX_HASHES {
            if let Some(old_hash) = self.tx_hash_queue.pop_front() {
                self.executed_tx_hashes.remove(&old_hash);
                self.tx_location_index.remove(&old_hash);
            }
        }
    }

    /// Rebuilds the in-memory transaction hash index from the retained
    /// checkpoints. Must be called after deserializing a persisted blockchain
    /// whose index fields were skipped during serde.
    pub fn rebuild_tx_hash_index(&mut self) {
        // `total_transaction_count` is persisted independently from the
        // bounded checkpoint window. Rebuilding the query indexes after a
        // restart must not make the lifetime transaction count fall when old
        // checkpoints have already been evicted.
        let persisted_total = self.total_transaction_count;
        self.executed_tx_hashes.clear();
        self.tx_hash_queue.clear();
        self.tx_location_index.clear();
        self.total_transaction_count = 0;

        // Index-based loop: `track_one_transaction` borrows all of `self`,
        // so the checkpoint borrow cannot stay live across the call.
        for checkpoint_idx in 0..self.dag_checkpoints.len() {
            let sequence = self.dag_checkpoints[checkpoint_idx].sequence;
            let tx_count = self.dag_checkpoints[checkpoint_idx].transactions.len();
            for index in 0..tx_count {
                let hash = self.dag_checkpoints[checkpoint_idx].transactions[index]
                    .transaction_hash()
                    .to_vec();
                self.track_one_transaction(hash, sequence, index);
                self.evict_retained_tx_hashes();
            }
        }
        self.total_transaction_count = self.total_transaction_count.max(persisted_total);
    }

    /// Seed the replay guard from the persisted recent-hash index.
    ///
    /// After a restart the in-memory set is rebuilt only from the retained
    /// checkpoint window, while the persisted index covers much older
    /// transactions: without this, resubmitting a >1000-checkpoint-old
    /// transaction looks fresh.
    pub fn seed_executed_tx_hashes(&mut self, hashes: impl IntoIterator<Item = Vec<u8>>) {
        for hash in hashes {
            if hash.len() != 32 {
                continue;
            }
            if self.executed_tx_hashes.insert(hash.clone()) {
                self.tx_hash_queue.push_back(hash);
            }
        }
        self.evict_retained_tx_hashes();
    }

    /// Appends a new checkpoint to the chain.
    ///
    /// When `validate` is true, enforces consecutive sequencing, correct
    /// previous-hash linkage, and absence of duplicate or replayed transactions.
    /// Old checkpoints beyond [`MAX_RETAINED_BLOCKS`] are evicted (genesis is
    /// always retained).
    /// Collect canonical transaction hashes in checkpoint order before taking
    /// the chain lock. Keeping the ordered vector lets index updates avoid a
    /// second transaction walk while preserving exact (sequence, index) pairs.
    pub(crate) fn checkpoint_transaction_hashes(checkpoint: &Checkpoint) -> Result<Vec<Vec<u8>>> {
        let mut seen_txs = HashSet::with_capacity(checkpoint.transactions.len());
        let mut hashes = Vec::with_capacity(checkpoint.transactions.len());
        for tx in checkpoint.transactions.iter() {
            let tx_hash = tx.transaction_hash().to_vec();
            if !seen_txs.insert(tx_hash.clone()) {
                anyhow::bail!("Duplicate transaction found within checkpoint");
            }
            hashes.push(tx_hash);
        }
        Ok(hashes)
    }

    /// Precompute the vertex-set index key outside the chain lock.
    pub(crate) fn checkpoint_vertex_set_hash(checkpoint: &Checkpoint) -> [u8; 32] {
        blake3(&checkpoint.vertices.iter().flat_map(|v| v.iter().copied()).collect::<Vec<u8>>())
    }

    pub fn add_checkpoint_with_validation(
        &mut self,
        checkpoint: Checkpoint,
        validate: bool,
    ) -> Result<()> {
        let tx_hashes = Self::checkpoint_transaction_hashes(&checkpoint)?;
        let vertex_set_hash = Self::checkpoint_vertex_set_hash(&checkpoint);
        self.add_checkpoint_with_prevalidated_hashes(
            checkpoint,
            validate,
            tx_hashes,
            vertex_set_hash,
        )
    }

    /// Hot-path variant: ordered transaction hashes and the vertex-set key are
    /// prepared by the caller before acquiring `blockchain_write`, leaving only
    /// the sequence/replay checks and index insertion under the lock.
    /// Validate that `checkpoint` could be appended without mutating the chain.
    ///
    /// Mirrors the checks in [`Self::add_checkpoint_with_prevalidated_hashes`].
    /// Callers that commit irreversible state before adding the checkpoint must
    /// run this first: a rejection after the state commit leaves the node with
    /// advanced state and an uncommitted checkpoint.
    pub(crate) fn prevalidate_checkpoint(
        &self,
        checkpoint: &Checkpoint,
        tx_hashes: &[Vec<u8>],
    ) -> Result<()> {
        // Saturating: a crafted store/snapshot can hold sequence u64::MAX, and
        // the recovery path accepts it with validation disabled.
        let expected_seq = self.latest_checkpoint().sequence.saturating_add(1);
        if checkpoint.sequence != expected_seq {
            anyhow::bail!(
                "Invalid checkpoint sequence: expected {}, got {}",
                expected_seq,
                checkpoint.sequence
            );
        }
        if checkpoint.prev_checkpoint_hash != self.latest_checkpoint().hash()? {
            anyhow::bail!("Invalid previous checkpoint hash");
        }
        for tx_hash in tx_hashes {
            if self.executed_tx_hashes.contains(tx_hash) {
                anyhow::bail!("Replay attack detected: Transaction already executed");
            }
        }
        Ok(())
    }

    pub(crate) fn add_checkpoint_with_prevalidated_hashes(
        &mut self,
        checkpoint: Checkpoint,
        validate: bool,
        tx_hashes: Vec<Vec<u8>>,
        vertex_set_hash: [u8; 32],
    ) -> Result<()> {
        if validate {
            let expected_seq = self.latest_checkpoint().sequence.saturating_add(1);
            if checkpoint.sequence != expected_seq {
                anyhow::bail!(
                    "Invalid checkpoint sequence: expected {}, got {}",
                    expected_seq,
                    checkpoint.sequence
                );
            }
            if checkpoint.prev_checkpoint_hash != self.latest_checkpoint().hash()? {
                anyhow::bail!("Invalid previous checkpoint hash");
            }

            for tx_hash in &tx_hashes {
                if self.executed_tx_hashes.contains(tx_hash) {
                    anyhow::bail!("Replay attack detected: Transaction already executed");
                }
            }
        }

        self.track_checkpoint_transactions(&checkpoint, &tx_hashes);

        // Index the vertex set for O(1) duplicate detection during commit.
        self.committed_vertex_sets.insert(vertex_set_hash, checkpoint.sequence);

        self.dag_checkpoints.push_back(checkpoint);

        if self.dag_checkpoints.len() > MAX_RETAINED_BLOCKS
            // Sequence zero anchors the network genesis manifest and must
            // survive bounded history retention. Evict the oldest non-genesis
            // checkpoint instead.
            && let Some(evicted) = self.dag_checkpoints.remove(1)
        {
            for tx in evicted.transactions.iter() {
                let hash = tx.transaction_hash().to_vec();
                self.tx_location_index.remove(&hash);
            }
            // Remove evicted checkpoint's vertex set from the index.
            let evicted_vertex_set_hash = blake3(
                &evicted.vertices.iter().flat_map(|v| v.iter().copied()).collect::<Vec<u8>>(),
            );
            self.committed_vertex_sets.remove(&evicted_vertex_set_hash);
        }
        Ok(())
    }

    fn track_checkpoint_transactions(&mut self, checkpoint: &Checkpoint, tx_hashes: &[Vec<u8>]) {
        for (index, hash) in tx_hashes.iter().enumerate() {
            self.track_one_transaction(hash.clone(), checkpoint.sequence, index);
        }

        self.evict_retained_tx_hashes();
    }

    /// Looks up a checkpoint by its sequence number.
    ///
    /// Returns `None` if the checkpoint has been evicted from the retained
    /// window or does not exist.
    #[must_use]
    pub fn get_checkpoint(&self, sequence: u64) -> Option<&Checkpoint> {
        self.dag_checkpoints.iter().find(|checkpoint| checkpoint.sequence == sequence)
    }

    /// Merge certificate signatures into the retained serving view.
    pub fn merge_checkpoint_signatures(
        &mut self,
        sequence: u64,
        signatures: &std::collections::BTreeMap<String, Vec<u8>>,
    ) -> bool {
        let Some(checkpoint) =
            self.dag_checkpoints.iter_mut().find(|checkpoint| checkpoint.sequence == sequence)
        else {
            return false;
        };
        checkpoint.merge_signatures(signatures)
    }

    /// Seed the lifetime transaction counter from persisted metadata.
    ///
    /// Monotonic: a lower seed never reduces the count already derived from
    /// the retained checkpoints.
    pub fn seed_lifetime_transaction_count(&mut self, count: u64) {
        self.total_transaction_count =
            self.total_transaction_count.max(usize::try_from(count).unwrap_or(usize::MAX));
    }

    /// Returns the lifetime transaction count (monotonically increasing).
    #[must_use]
    pub fn get_transaction_count(&self) -> usize {
        self.total_transaction_count
            .max(self.tx_location_index.len())
            .max(self.retained_transaction_count())
    }

    /// Resolves a transaction hash to its signed transaction, checkpoint
    /// sequence, state root, and optional effects.
    ///
    /// Only the canonical `tx_location_index` is consulted. An absent index
    /// entry means the transaction is not retained; no alternate scan is used.
    #[must_use]
    pub fn get_transaction_location_with_effect(
        &self,
        tx_hash: &[u8],
    ) -> Option<(&SignedTransaction, u64, &[u8], Option<&TransactionEffects>)> {
        let (sequence, index) = self.tx_location_index.get(tx_hash)?;
        let checkpoint = self.get_checkpoint(*sequence)?;
        let tx = checkpoint.transactions.get(*index)?;
        Some((
            tx,
            checkpoint.sequence,
            checkpoint.state_root.as_slice(),
            checkpoint.transaction_effects.get(*index),
        ))
    }
}

impl Default for Blockchain {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "../tests/unit/blockchain_tests.rs"]
mod tests;
