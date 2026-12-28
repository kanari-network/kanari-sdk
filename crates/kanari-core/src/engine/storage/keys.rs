// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Storage key definitions and helpers for the blockchain engine.
//! This module defines the storage keys used by the blockchain engine for persisting and retrieving data from the underlying storage.
//! It also provides helper functions for constructing and manipulating these keys, ensuring consistency and correctness in key usage across the engine.
//! The keys defined in this module are used for various purposes, including storing blockchain metadata, transaction payloads, and other critical data structures.
//! The helper functions facilitate the creation of prefixed keys for transactions and other entities, allowing for efficient storage and retrieval operations.
use super::{
    HISTORY_PERSISTED_THROUGH_KEY, HISTORY_PRUNED_THROUGH_KEY, PENDING_CHECKPOINT_COMMIT_KEY,
    PersistentStore, RECENT_TRANSACTION_HASHES_KEY, TX_INDEX_KEY_PREFIX, TX_PAYLOAD_KEY_PREFIX,
    env_flag, env_u64_positive_opt,
};

impl super::BlockchainEngine {
    /// BCS-encoded whole-chain snapshot (in-memory stores only; RocksDB
    /// stores use per-checkpoint BCS metadata instead).
    pub(crate) const fn blockchain_bcs_key() -> &'static [u8] {
        b"blockchain_bcs_v1"
    }

    /// Storage key for the pending checkpoint commit marker.
    pub(crate) const fn pending_checkpoint_commit_key() -> &'static [u8] {
        PENDING_CHECKPOINT_COMMIT_KEY
    }

    pub(super) fn prefixed_tx_key(prefix: &[u8], tx_hash: &[u8]) -> Vec<u8> {
        let mut key = prefix.to_vec();
        key.extend_from_slice(hex::encode(tx_hash).as_bytes());
        key
    }

    pub(super) fn transaction_payload_key(tx_hash: &[u8]) -> Vec<u8> {
        Self::prefixed_tx_key(TX_PAYLOAD_KEY_PREFIX, tx_hash)
    }

    pub(super) fn transaction_index_key(tx_hash: &[u8]) -> Vec<u8> {
        Self::prefixed_tx_key(TX_INDEX_KEY_PREFIX, tx_hash)
    }

    pub(super) const fn recent_transaction_hashes_key() -> &'static [u8] {
        RECENT_TRANSACTION_HASHES_KEY
    }

    pub(super) const fn history_pruned_through_key() -> &'static [u8] {
        HISTORY_PRUNED_THROUGH_KEY
    }

    pub(super) const fn history_persisted_through_key() -> &'static [u8] {
        HISTORY_PERSISTED_THROUGH_KEY
    }

    /// Storage key for the stored epoch state
    /// `(epoch, epoch_start_ms, epoch_duration_ms)`, written atomically
    /// with each checkpoint commit.
    pub(super) const fn epoch_state_key() -> &'static [u8] {
        b"epoch_state:v2"
    }

    /// Storage key for the lifetime transaction counter. The full
    /// `Blockchain` blob is not written on RocksDB, so the counter needs its
    /// own entry or pruning the retained window makes it fall after restart.
    pub(super) const fn transaction_count_key() -> &'static [u8] {
        b"transaction_count:v1"
    }

    pub(super) fn history_retention_checkpoints() -> Option<u64> {
        env_u64_positive_opt("KANARI_HISTORY_RETENTION_CHECKPOINTS")
    }

    /// Reads a boolean feature flag from the environment. Only the explicit
    /// truthy spellings count; anything else (including unset) is false.
    pub(crate) fn env_flag_enabled(var: &str) -> bool {
        // Typed, once-read config for the known flags; direct env read for
        // dynamic/test-only names.
        crate::engine::EngineConfig::get().flag(var).unwrap_or_else(|| env_flag(var))
    }

    pub(super) fn persist_transaction_hash_index_enabled(_store: &PersistentStore) -> bool {
        // The permanent hash index is the only replay guard that outlives the
        // bounded in-memory window (MAX_RETAINED_TX_HASHES) and the 100k-entry
        // persisted recent list. Without it, a restart re-admits transactions
        // that were committed long ago. Always on: security must not be
        // disableable by configuration.
        true
    }

    pub(super) fn persist_blockchain_bcs_snapshot_enabled(store: &PersistentStore) -> bool {
        // Fixed by store type (no env toggle): RocksDB production already
        // persists per-checkpoint metadata and tx batches. Rewriting the
        // whole retained chain snapshot every checkpoint duplicates large
        // effect/object metadata on the hot path. In-memory stores keep the
        // full snapshot behavior for unit tests and embedding.
        store.get_db().is_none()
    }
}
