// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Blockchain engine history access helpers.
//! This module provides helper functions for accessing and querying the history of committed transactions in the blockchain engine.
//! It includes functions for retrieving committed transactions, their effects, and for listing transactions with filtering and pagination.
//! These helpers are used to facilitate efficient access to historical transaction data while ensuring consistency and correctness in the presence of committed transactions across the blockchain and persistent storage.        
use kanari_types::error::KanariUnwrapExt;

use super::{
    Context, DEFAULT_MAX_SNAPSHOT_ENTRIES, HashSet, IntoParallelRefIterator, ParallelIterator,
    PersistedTransactionLocation, Result, SignedTransaction, Transaction, ensure,
};

impl super::BlockchainEngine {
    #[must_use]
    pub fn get_committed_transaction_from_history(
        &self,
        tx_hash: &[u8],
    ) -> Option<(SignedTransaction, u64, Vec<u8>)> {
        let store = self.persistent_store.as_ref()?;
        if let Some((tx, location)) = Self::load_transaction_by_hash_from_index(store, tx_hash)
            .invariant("failed to load committed transaction from index")
        {
            return Some((tx, location.checkpoint_sequence, location.state_root));
        }

        // The permanent index is authoritative on a miss: scanning every
        // retained checkpoint turned a random-hash query into an unauthenticated
        // full-history read. Only the bounded in-memory chain is consulted
        // next (for a just-committed row whose index write is in flight).
        let chain = self.blockchain_read();
        for checkpoint in chain.dag_checkpoints.iter().rev() {
            if checkpoint.sequence == 0 {
                break;
            }
            for tx in checkpoint.transactions.iter().rev() {
                if tx.transaction_hash() == tx_hash {
                    return Some((tx.clone(), checkpoint.sequence, checkpoint.state_root.clone()));
                }
            }
        }

        None
    }

    /// Returns the transaction effects for a committed transaction by hash.
    #[must_use]
    pub fn get_committed_transaction_effect_from_history(
        &self,
        tx_hash: &[u8],
    ) -> Option<kanari_types::transaction::TransactionEffects> {
        if let Some(store) = self.persistent_store.as_ref()
            && let Some((_, location)) = Self::load_transaction_by_hash_from_index(store, tx_hash)
                .invariant("failed to load committed transaction from index")
            && let Some(transactions) =
                Self::load_checkpoint_transactions(store, location.checkpoint_sequence)
                    .invariant("failed to load checkpoint transactions")
            && let Some(index) = transactions.iter().position(|tx| tx.transaction_hash() == tx_hash)
            && let Some(checkpoint) =
                Self::load_checkpoint_metadata(store, location.checkpoint_sequence)
                    .invariant("failed to load checkpoint metadata")
            && let Some(effect) = checkpoint.transaction_effects.get(index)
        {
            return Some(effect.clone());
        }

        let chain = self.blockchain_read();
        chain
            .get_transaction_location_with_effect(tx_hash)
            .and_then(|(_, _, _, effect)| effect.cloned())
    }

    /// Batch committed-check. The blockchain read
    /// lock is acquired once for the whole batch instead of once per hash; the
    /// persistent index lookups use one `multi_get` with the same fail-closed
    /// error handling. Result order matches the input slice.
    /// Durable-index-only form of [`Self::try_are_transactions_committed`].
    ///
    /// Never takes the blockchain lock, so it is safe to call while holding the
    /// mempool lock. The checkpoint commit writes this index before it drains
    /// the mempool, which is what makes it authoritative for that race.
    pub(crate) fn transaction_index_has_committed(
        &self,
        tx_hashes: &[Vec<u8>],
    ) -> Result<Vec<bool>> {
        let Some(store) = self.persistent_store.as_ref() else {
            return Ok(vec![false; tx_hashes.len()]);
        };
        let keys =
            tx_hashes.iter().map(|hash| Self::transaction_index_key(hash)).collect::<Vec<_>>();
        let loaded = store.load_many::<PersistedTransactionLocation>(&keys);
        ensure!(
            loaded.len() == keys.len(),
            "Committed transaction index batch returned {} results for {} keys",
            loaded.len(),
            keys.len()
        );
        loaded
            .into_iter()
            .map(|result| {
                result.map(|location| location.is_some()).map_err(|error| {
                    anyhow::anyhow!("Failed to load committed transaction index: {error}")
                })
            })
            .collect()
    }

    pub(crate) fn try_are_transactions_committed(
        &self,
        tx_hashes: &[Vec<u8>],
    ) -> Result<Vec<bool>> {
        let in_memory = {
            let chain = self.blockchain_read();
            tx_hashes
                .par_iter()
                .map(|hash| chain.is_transaction_hash_executed(hash))
                .collect::<Vec<_>>()
        };
        let Some(store) = self.persistent_store.as_ref() else {
            return Ok(in_memory);
        };
        // Hashes already in the in-memory index need no disk lookup. Build one
        // ordered key list for the rest and issue a single RocksDB multi_get;
        // duplicate keys are kept so every input hash still has one result.
        let pending = in_memory
            .iter()
            .enumerate()
            .filter(|(_, found)| !**found)
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let keys = pending
            .iter()
            .map(|index| Self::transaction_index_key(&tx_hashes[*index]))
            .collect::<Vec<_>>();
        let loaded = store.load_many::<PersistedTransactionLocation>(&keys);
        ensure!(
            loaded.len() == keys.len(),
            "Committed transaction index batch returned {} results for {} keys",
            loaded.len(),
            keys.len()
        );
        let mut committed = in_memory;
        for (index, result) in pending.into_iter().zip(loaded) {
            committed[index] = result
                .with_context(|| {
                    format!(
                        "Failed to load committed transaction index for {}",
                        hex::encode(&tx_hashes[index])
                    )
                })?
                .is_some();
        }
        Ok(committed)
    }

    /// Lists committed transactions from history, applying a predicate filter.
    ///
    /// `cursor_hash` resumes the newest-to-oldest walk after a known
    /// transaction: everything from the top down to and including the cursor
    /// is skipped, so a later page never repeats rows an earlier page already
    /// returned. When the cursor is absent from history the walk yields
    /// nothing instead of replaying from the top.
    pub fn list_committed_transactions_from_history<F>(
        &self,
        limit: usize,
        cursor_hash: Option<&[u8]>,
        mut matches: F,
    ) -> Vec<(SignedTransaction, u64, Vec<u8>)>
    where
        F: FnMut(&Transaction) -> bool,
    {
        let Some(store) = self.persistent_store.as_ref() else {
            return Vec::new();
        };
        // Callers pass large limits (e.g. usize::MAX when counting), so the
        // preallocation must stay bounded by real row counts.
        let mut results = Vec::with_capacity(limit.min(DEFAULT_MAX_SNAPSHOT_ENTRIES));
        let mut seen_hashes = HashSet::new();
        let mut cursor_passed = cursor_hash.is_none();

        let recent_hashes = store
            .load::<Vec<Vec<u8>>>(Self::recent_transaction_hashes_key())
            .invariant("failed to load recent transaction hashes");
        if let Some(recent_hashes) = recent_hashes {
            for tx_hash in recent_hashes.iter().rev() {
                if results.len() >= limit {
                    break;
                }
                if !cursor_passed {
                    if cursor_hash == Some(tx_hash.as_slice()) {
                        cursor_passed = true;
                    }
                    // Record everything already walked (including the cursor
                    // itself) so the checkpoint phases below never replay a
                    // row once the flag flips.
                    seen_hashes.insert(tx_hash.clone());
                    continue;
                }
                let Some((tx, location)) =
                    Self::load_transaction_by_hash_from_index(store, tx_hash)
                        .invariant("failed to load committed transaction from index")
                else {
                    continue;
                };
                if !seen_hashes.insert(tx_hash.clone()) {
                    continue;
                }
                if matches(&tx.transaction) {
                    results.push((tx, location.checkpoint_sequence, location.state_root));
                }
            }
        }

        if results.len() >= limit {
            return results;
        }

        let height = self.get_stats().height;

        for sequence in (1..=height).rev() {
            if results.len() >= limit {
                break;
            }

            let Some(transactions) = Self::load_checkpoint_transactions(store, sequence)
                .invariant("failed to load checkpoint transactions")
            else {
                continue;
            };
            let state_root = Self::load_checkpoint_metadata(store, sequence)
                .invariant("failed to load checkpoint metadata")
                .map_or_default(|checkpoint| checkpoint.state_root);

            for tx in transactions.iter().rev() {
                if results.len() >= limit {
                    break;
                }
                if !cursor_passed {
                    if cursor_hash == Some(tx.transaction_hash()) {
                        cursor_passed = true;
                    }
                    seen_hashes.insert(tx.transaction_hash().to_vec());
                    continue;
                }
                if !seen_hashes.insert(tx.transaction_hash().to_vec()) {
                    continue;
                }
                if matches(&tx.transaction) {
                    results.push((tx.clone(), sequence, state_root.clone()));
                }
            }
        }

        if results.len() < limit {
            let chain = self.blockchain_read();
            for checkpoint in chain.dag_checkpoints.iter().rev() {
                if checkpoint.sequence == 0 || results.len() >= limit {
                    break;
                }

                for tx in checkpoint.transactions.iter().rev() {
                    if results.len() >= limit {
                        break;
                    }

                    let tx_hash = tx.transaction_hash().to_vec();
                    if !cursor_passed {
                        if cursor_hash == Some(tx_hash.as_slice()) {
                            cursor_passed = true;
                        }
                        seen_hashes.insert(tx_hash);
                        continue;
                    }
                    if !seen_hashes.insert(tx_hash) {
                        continue;
                    }

                    if matches(&tx.transaction) {
                        results.push((
                            tx.clone(),
                            checkpoint.sequence,
                            checkpoint.state_root.clone(),
                        ));
                    }
                }
            }
        }

        results
    }
}
