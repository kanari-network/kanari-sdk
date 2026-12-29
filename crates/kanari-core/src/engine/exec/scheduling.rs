// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Transaction execution wave scheduling and parallel execution helpers for the blockchain engine.
//! This module provides functionality for executing transactions in parallel using a wave-based scheduling approach.
//! It includes functions for scheduling transactions into waves based on their access patterns, executing each wave in parallel, and applying the resulting changesets to the blockchain state.
//! The module also handles error recovery, including retrying failed transactions serially and ensuring that the final state is consistent and valid.
//! The wave-based execution model allows for efficient parallel processing of transactions while maintaining the correctness and integrity
//! of the blockchain state.

use super::{
    AHashMap, AccountAddress, CoinModule, Context, DEFAULT_MAX_DAG_VERTEX_TXS_PER_HOT_OBJECT,
    DEFAULT_MAX_OWNED_FAST_CHECKPOINT_TRANSACTIONS, DEFAULT_OWNED_FASTPATH_AUDIT_INTERVAL,
    DEFAULT_SYNC_ADMISSION_LAG, HashSet, IntoParallelRefIterator, MAX_DAG_VERTEX_TRANSACTION_BYTES,
    MAX_DAG_VERTEX_TRANSACTIONS, MAX_QUERY_RESULTS, ObjectInfo, ObjectOwnerKind, Ordering,
    ParallelIterator, PendingTransactionRecord, Result, SignedTransaction, StateManager,
    Transaction, env_u64_interval, env_u64_positive, env_usize_positive,
};
use kanari_types::error::KanariUnwrapExt;

impl super::BlockchainEngine {
    #[must_use]
    pub fn find_pending_transaction(
        &self,
        transaction_hash: &[u8],
    ) -> Option<PendingTransactionRecord> {
        self.mempool_read()
            .pending_txs
            .iter()
            .find(|record| record.signed_tx.transaction_hash() == transaction_hash)
            .cloned()
    }

    /// Filters pending transaction records by a predicate, returning up to `limit` matches.
    /// Returns the newest `limit` pending transactions matching `predicate`,
    /// optionally resuming after `cursor_hash`.
    ///
    /// The second element reports whether the cursor was passed, and rows are
    /// then strictly after it. Cursor detection runs before the predicate so
    /// the cursor row is found even if the filter would reject it. When the
    /// cursor is still pending the scan skips down to it; when it has already
    /// committed, the whole pool is newer than it, so nothing is returned and
    /// the flag stays `false`.
    pub fn filter_pending_transaction_records<F>(
        &self,
        limit: usize,
        cursor_hash: Option<&[u8]>,
        mut predicate: F,
    ) -> (Vec<PendingTransactionRecord>, bool)
    where
        F: FnMut(&PendingTransactionRecord) -> bool,
    {
        let mempool = self.mempool_read();
        // Cursor semantics over a moving set: the cursor row itself never
        // reappears. When it is still pending, resume strictly after it. When
        // it already committed, older pending rows cannot be positioned
        // without server-side state, so they are skipped here and will be
        // reachable through the committed stream; clients must dedupe by hash.
        let mut cursor_passed = cursor_hash.is_none();
        let mut results = Vec::with_capacity(limit.min(MAX_QUERY_RESULTS));
        for record in mempool.pending_txs.iter().rev() {
            if results.len() >= limit {
                break;
            }
            if !cursor_passed {
                if cursor_hash == Some(record.signed_tx.transaction_hash()) {
                    cursor_passed = true;
                }
                continue;
            }
            if predicate(record) {
                results.push(record.clone());
            }
        }
        (results, cursor_passed)
    }

    /// Whether `hash` is currently pending in the mempool.
    #[must_use]
    pub fn has_pending_transaction(&self, hash: &[u8]) -> bool {
        self.mempool_read().pending_tx_hashes.contains(hash)
    }

    /// Returns a snapshot of all pending signed transactions in the mempool.
    #[must_use]
    pub fn pending_transactions_snapshot(&self) -> Vec<SignedTransaction> {
        self.pending_signed_transactions()
    }

    pub(super) fn pending_signed_transactions(&self) -> Vec<SignedTransaction> {
        self.mempool_read().pending_txs.iter().map(|record| record.signed_tx.clone()).collect()
    }

    /// Selects a conflict-free subset of transactions for parallel execution.
    pub(crate) fn select_conflict_free_transactions(
        transactions: Vec<SignedTransaction>,
    ) -> Vec<SignedTransaction> {
        let mut selected = Vec::with_capacity(transactions.len());
        let mut reserved_keys = HashSet::new();

        for signed_tx in transactions {
            let mut conflict_keys = signed_tx.transaction.get_conflict_keys();
            conflict_keys.sort();
            conflict_keys.dedup();

            if conflict_keys.iter().any(|conflict_key| reserved_keys.contains(conflict_key)) {
                continue;
            }

            reserved_keys.extend(conflict_keys);
            selected.push(signed_tx);
        }

        debug_assert!(
            {
                let mut check_keys = HashSet::new();
                let mut ok = true;
                for tx in &selected {
                    let mut keys = tx.transaction.get_conflict_keys();
                    keys.sort();
                    keys.dedup();
                    for k in &keys {
                        if !check_keys.insert(k.clone()) {
                            ok = false;
                        }
                    }
                }
                ok
            },
            "select_conflict_free_transactions produced duplicate conflict keys"
        );

        selected
    }

    pub(super) fn transaction_lane_rank(tx: &SignedTransaction) -> u8 {
        let object_inputs = tx.transaction.object_inputs();
        if object_inputs
            .iter()
            .any(|input| matches!(input.owner, Some(ObjectOwnerKind::Shared { .. })))
        {
            return 2;
        }
        if object_inputs.is_empty() {
            return 0;
        }
        1
    }

    /// Derives the congestion access key used to throttle transactions per hot object.
    pub(crate) fn congestion_access_key(tx: &Transaction) -> String {
        tx.congestion_access_key()
    }

    pub(super) fn dag_hot_object_tx_cap() -> usize {
        env_usize_positive(
            "KANARI_DAG_HOT_OBJECT_TX_CAP",
            DEFAULT_MAX_DAG_VERTEX_TXS_PER_HOT_OBJECT,
        )
    }

    pub(super) fn pending_sort_key(tx: &SignedTransaction) -> (u8, String, String, Vec<u8>) {
        (
            Self::transaction_lane_rank(tx),
            tx.transaction.primary_access_key(),
            tx.transaction.sender_address().to_string(),
            tx.transaction_hash().to_vec(),
        )
    }

    pub(super) fn owned_fast_checkpoint_tx_cap() -> usize {
        env_usize_positive(
            "KANARI_OWNED_FAST_CHECKPOINT_MAX_TXS",
            DEFAULT_MAX_OWNED_FAST_CHECKPOINT_TRANSACTIONS,
        )
    }

    pub(super) fn owned_fastpath_audit_interval() -> Option<u64> {
        // Default periodic strict audit for owned-fastpath checkpoints.
        env_u64_interval(
            "KANARI_OWNED_FASTPATH_AUDIT_INTERVAL",
            DEFAULT_OWNED_FASTPATH_AUDIT_INTERVAL,
        )
    }

    /// The owned fast path bypasses parts of the normal apply pipeline, so the
    /// canonical state-root audit is not optional: a drift there must fail the
    /// node, not depend on an environment flag. Only the audit *frequency*
    /// (`KANARI_OWNED_FASTPATH_AUDIT_INTERVAL`) stays tunable.
    pub(super) fn owned_fastpath_smt_audit_enabled() -> bool {
        true
    }

    pub(super) fn is_owned_fast_path_eligible(tx: &SignedTransaction) -> bool {
        !tx.transaction.has_shared_object_input()
    }

    /// Opt-in until the adaptive window is benchmarked on production shapes.
    pub(super) fn blockstm_estimation_enabled() -> bool {
        crate::engine::EngineConfig::get().blockstm_estimation
    }

    /// Initial speculative window; adapted per wave by the executor.
    pub(super) fn blockstm_estimation_initial_window() -> usize {
        env_usize_positive("KANARI_BLOCKSTM_ESTIMATION_WINDOW", 16)
    }

    /// Returns conflict-free owned-fast-path transactions suitable for single-authority checkpoints.
    ///
    /// Sorting and conflict keys were derived once when the transaction was
    /// admitted, so selection only clones the transactions that are actually
    /// selected instead of re-deriving metadata for every pending tx.
    pub fn pending_owned_fast_path_transactions_snapshot(&self) -> Vec<SignedTransaction> {
        struct DecoratedPendingTx<'a> {
            primary_access_key: &'a str,
            sender_address: &'a str,
            tx_hash: &'a [u8],
            conflict_keys: &'a [String],
            record_index: usize,
        }

        let mempool = self.mempool_read();
        let mut decorated = mempool
            .pending_txs
            .iter()
            .enumerate()
            .filter(|(_, record)| Self::is_owned_fast_path_eligible(&record.signed_tx))
            .map(|(record_index, record)| DecoratedPendingTx {
                primary_access_key: &record.primary_access_key,
                sender_address: &record.sender_address,
                tx_hash: &record.tx_hash,
                conflict_keys: &record.conflict_keys,
                record_index,
            })
            .collect::<Vec<_>>();
        if decorated.is_empty() {
            return Vec::new();
        }

        decorated.sort_by(|a, b| {
            a.primary_access_key
                .cmp(b.primary_access_key)
                .then_with(|| a.sender_address.cmp(b.sender_address))
                .then_with(|| a.tx_hash.cmp(b.tx_hash))
        });

        let cap = Self::owned_fast_checkpoint_tx_cap();
        let mut reserved_keys: ahash::AHashSet<&str> =
            ahash::AHashSet::with_capacity(decorated.len().saturating_mul(2));
        let mut selected_indices = Vec::with_capacity(decorated.len().min(cap));
        for candidate in decorated {
            if candidate.conflict_keys.iter().any(|key| reserved_keys.contains(key.as_str())) {
                continue;
            }
            reserved_keys.extend(candidate.conflict_keys.iter().map(String::as_str));
            selected_indices.push(candidate.record_index);
            if selected_indices.len() >= cap {
                break;
            }
        }
        // Cloning the selected transactions is independent per record; do it
        // in parallel instead of serially on the checkpoint critical path.
        selected_indices
            .par_iter()
            .map(|index| mempool.pending_txs[*index].signed_tx.clone())
            .collect()
    }

    /// Returns conflict-free transactions with byte and hot-object caps for DAG production.
    #[must_use]
    pub fn pending_conflict_free_transactions_snapshot(&self) -> Vec<SignedTransaction> {
        let mut transactions = self.pending_signed_transactions();
        if transactions.is_empty() {
            return Vec::new();
        }
        // Lane-aware ordering is the only selection order: it groups by lane
        // rank first so unrelated senders do not serialize behind one lane.
        let mut keyed: Vec<(_, SignedTransaction)> =
            transactions.into_iter().map(|tx| (Self::pending_sort_key(&tx), tx)).collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        transactions = keyed.into_iter().map(|(_, tx)| tx).collect();
        let selected = Self::select_conflict_free_transactions(transactions);
        let hot_object_tx_cap = Self::dag_hot_object_tx_cap();
        let mut hot_object_counts = AHashMap::<String, usize>::new();
        let mut total_bytes = 0usize;
        let mut ready = Vec::with_capacity(selected.len().min(MAX_DAG_VERTEX_TRANSACTIONS));
        for signed_tx in selected {
            if ready.len() >= MAX_DAG_VERTEX_TRANSACTIONS {
                break;
            }
            let primary_access_key = signed_tx.transaction.primary_access_key();
            if hot_object_counts.get(&primary_access_key).copied().unwrap_or(0) >= hot_object_tx_cap
            {
                continue;
            }
            let Ok(size) = bcs::serialized_size(&signed_tx) else {
                break;
            };
            let Some(next_total) = total_bytes.checked_add(size) else {
                break;
            };
            if next_total > MAX_DAG_VERTEX_TRANSACTION_BYTES {
                break;
            }
            total_bytes = next_total;
            *hot_object_counts.entry(primary_access_key).or_insert(0) += 1;
            ready.push(signed_tx);
        }
        ready
    }

    /// Returns the current number of pending transactions in the mempool.
    #[must_use]
    pub fn pending_transaction_len(&self) -> usize {
        self.mempool_read().pending_txs.len()
    }

    /// Record the highest peer height observed by sync.
    pub fn set_observed_network_height(&self, height: u64) {
        let mut current = self.observed_network_height.load(Ordering::Relaxed);
        while height > current {
            match self.observed_network_height.compare_exchange_weak(
                current,
                height,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => current = next,
            }
        }
    }

    /// Replace the observed peer height (peers disconnect or are quarantined):
    /// the value must be able to go DOWN, otherwise one bad claim blocks
    /// transaction admission forever.
    pub fn reset_observed_network_height(&self, height: u64) {
        self.observed_network_height.store(height, Ordering::Relaxed);
    }

    /// Highest peer height observed by sync.
    #[must_use]
    pub fn observed_network_height(&self) -> u64 {
        self.observed_network_height.load(Ordering::Relaxed)
    }

    pub(super) fn sync_admission_lag_threshold() -> u64 {
        env_u64_positive("KANARI_SYNC_ADMISSION_LAG", DEFAULT_SYNC_ADMISSION_LAG)
    }

    /// True when this node is far enough behind observed peers that accepting
    /// new local txs would likely stall on missing DAG/quorum evidence.
    /// This is an admission gate only; checkpoint/DAG sync paths are unaffected.
    #[must_use]
    pub fn is_far_behind_observed_network(&self) -> bool {
        let observed = self.observed_network_height();
        if observed == 0 {
            return false;
        }
        let local = self
            .blockchain
            .read()
            .invariant("blockchain lock poisoned in sync admission check")
            .height();
        let lag = Self::sync_admission_lag_threshold();
        observed > local.saturating_add(lag)
    }

    pub(super) fn resolve_account_objects(
        &self,
        state: &StateManager,
        owner_addr: &AccountAddress,
    ) -> Result<Vec<ObjectInfo>> {
        let mut unique_ids = state
            .get_owned_objects(owner_addr)
            .with_context(|| format!("Failed to load owned-object index for {owner_addr:#x}"))?;
        unique_ids.sort();
        unique_ids.dedup();

        let mut coins = Vec::new();
        let mut others = Vec::new();

        for id in unique_ids {
            let obj = state
                .get_object(&id)
                .with_context(|| format!("Failed to load indexed object {id}"))?
                .ok_or_else(|| {
                    anyhow::anyhow!("Owned-object index references missing object {id}")
                })?;
            let coin_amount = if CoinModule::is_coin_object_type(&obj.type_name) {
                CoinModule::read_balance(&obj.data)
            } else {
                None
            };
            let info = Self::object_info_from_created_object(id, obj);

            if let Some(amount) = coin_amount
                && amount > 0
            {
                coins.push((amount, info));
                continue;
            }
            others.push(info);
        }

        coins.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
        others.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(coins.into_iter().map(|(_, info)| info).chain(others).collect())
    }
}
