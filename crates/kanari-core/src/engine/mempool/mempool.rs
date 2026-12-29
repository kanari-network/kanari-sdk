// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Mempool admission and pending transaction management for the blockchain engine.
//! This module provides functionality for managing the mempool, which is the pool of pending transactions that have been submitted to the blockchain engine but not yet committed.
//! It includes functions for submitting transactions, verifying their signatures, checking for duplicates, and enforcing limits on the number of pending transactions per sender and per access key.
//! The module also handles memory accounting for pending transactions and ensures that the mempool does not exceed configured size limits.       
use super::mempool_metadata::VerifiedMempoolTx;
use super::{
    Arc, BlockchainEngine, ChangeSet, Context, IndexedParallelIterator, IntoParallelIterator,
    IntoParallelRefIterator, MAX_MEMPOOL_BYTES, MAX_MEMPOOL_SIZE,
    MAX_PENDING_PER_PRIMARY_ACCESS_LANE, MAX_PENDING_PER_SENDER, ParallelIterator, ParallelSlice,
    ParallelSliceMut, PendingTransactionMetadata, PendingTransactionRecord, Result, RwLock,
    SignedTransaction, ensure,
};
use ahash::AHashSet;
use kanari_crypto::keys::{CurveType, KeyPair};
use kanari_crypto::signatures::zk_authenticator::{
    record_zklogin_admission, set_zklogin_chain_epoch,
};
use kanari_crypto::{BatchVerificationItem, verify_batch_with_curve};

/// Durable pending-transaction keys in the chain store. Accepted mempool
/// entries are persisted under this prefix and removed on commit/eviction,
/// so a restart before checkpoint commit no longer loses them; boot
/// re-admits them through the normal admission path. These keys are
/// node-local bookkeeping and never enter the canonical state root.
const PENDING_TX_KEY_PREFIX: &[u8] = b"pending_tx:";

fn pending_tx_key(tx_hash: &[u8]) -> Vec<u8> {
    let mut key = PENDING_TX_KEY_PREFIX.to_vec();
    key.extend_from_slice(hex::encode(tx_hash).as_bytes());
    key
}

/// Trait for normalizing address strings used across the engine.
pub trait NormalizeAddr {
    fn normalize_addr(addr: &str) -> String;
}

impl NormalizeAddr for BlockchainEngine {
    fn normalize_addr(addr: &str) -> String {
        kanari_types::address::normalize_address(addr)
    }
}

/// Sender metadata derived once per unique sender in a whole admission batch.
/// Tagged senders are long public keys, so re-normalizing and re-parsing them
/// for every transaction made a 100k batch repeat the same work 100k times.
struct CachedSender {
    sender_address: String,
    normalized_sender: String,
    sender_address_valid: bool,
}

impl BlockchainEngine {
    /// Decrements the pending count for a given key, removing it if it reaches zero.
    pub(crate) fn decrement_pending_count(counts: &mut ahash::AHashMap<String, u64>, key: &str) {
        let should_remove = if let Some(count) = counts.get_mut(key) {
            *count = count.saturating_sub(1);
            *count == 0
        } else {
            false
        };
        if should_remove {
            counts.remove(key);
        }
    }

    fn pending_record_size_from_parts(
        serialized_signed_tx_bytes: usize,
        metadata: &PendingTransactionMetadata,
    ) -> Result<usize> {
        let effects_bytes =
            metadata.preview_effects.as_ref().map(bcs::serialized_size).transpose()?.unwrap_or(0);
        serialized_signed_tx_bytes
            .checked_add(effects_bytes)
            .and_then(|size| size.checked_add(128))
            .context("Pending transaction memory accounting overflow")
    }

    /// Verify every transaction signature in an admission batch.
    ///
    /// Ed25519 signatures use native batch verification split across parallel
    /// chunks; other curves use the established single-signature verifier. A
    /// batch-level failure cannot identify the offending transaction, so the
    /// canonical per-transaction verifier is re-run to preserve the exact
    /// failure surface (and the same accepted set on success).
    fn verify_admission_signatures(
        signed_txs: &[SignedTransaction],
        prepared: &[(Vec<u8>, Vec<u8>)],
    ) -> Result<()> {
        let mut ed25519_indices = Vec::new();
        let mut other_indices = Vec::new();
        for (index, signed_tx) in signed_txs.iter().enumerate() {
            match KeyPair::parse_tagged_address(signed_tx.transaction.sender()) {
                Some((CurveType::Ed25519, _)) => ed25519_indices.push(index),
                _ => other_indices.push(index),
            }
        }

        let batch_ok = if ed25519_indices.is_empty() {
            true
        } else {
            let workers = rayon::current_num_threads().max(1);
            let chunk_size = ed25519_indices.len().div_ceil(workers).max(64);
            ed25519_indices.par_chunks(chunk_size).all(|chunk| {
                let items = chunk
                    .iter()
                    .map(|&index| {
                        let signed_tx = &signed_txs[index];
                        BatchVerificationItem::new(
                            signed_tx.transaction.sender(),
                            &prepared[index].1,
                            &signed_tx.signature,
                        )
                    })
                    .collect::<Vec<_>>();
                match verify_batch_with_curve(&items, CurveType::Ed25519) {
                    Ok(ok) => ok,
                    Err(e) => {
                        log::warn!("Ed25519 batch verify unavailable, falling back to per-tx: {e}");
                        false
                    }
                }
            })
        };
        if batch_ok {
            other_indices.par_iter().try_for_each(|&index| {
                ensure!(
                    signed_txs[index].verify_signature_against_hash(&prepared[index].1)?,
                    "Invalid transaction signature"
                );
                Ok(())
            })?;
            return Ok(());
        }

        signed_txs.par_iter().zip(prepared.par_iter()).try_for_each(|(signed_tx, (_, tx_hash))| {
            ensure!(
                signed_tx.verify_signature_against_hash(tx_hash)?,
                "Invalid transaction signature"
            );
            Ok(())
        })
    }

    /// Submits a batch of signed transactions with metadata to the mempool.
    pub fn submit_transactions_batch_with_metadata(
        &self,
        signed_txs: Vec<SignedTransaction>,
        metadata: PendingTransactionMetadata,
    ) -> Result<Vec<Vec<u8>>> {
        self.submit_transactions_batch_internal(signed_txs, metadata)
    }

    /// Submits a batch of signed transactions to the mempool with default metadata.
    pub fn submit_transactions_batch(
        &self,
        signed_txs: Vec<SignedTransaction>,
    ) -> Result<Vec<Vec<u8>>> {
        self.submit_transactions_batch_internal(signed_txs, PendingTransactionMetadata::default())
    }

    fn submit_transactions_batch_internal(
        &self,
        signed_txs: Vec<SignedTransaction>,
        metadata: PendingTransactionMetadata,
    ) -> Result<Vec<Vec<u8>>> {
        if signed_txs.is_empty() {
            return Ok(Vec::new());
        }
        let profile = crate::engine::EngineConfig::get().mempool_admission_profile;
        let started_at = std::time::Instant::now();

        if self.is_far_behind_observed_network() {
            // Fallible read: a store error must reject admission with an error,
            // not panic the request thread.
            let local =
                self.try_get_stats().context("Failed to read chain stats during admission")?.height;
            let observed = self.observed_network_height();
            anyhow::bail!(
                "Node is catching up with network (local_height={local}, observed_height={observed}); retry after sync"
            );
        }

        // Early size check to avoid unnecessary work
        let batch_size = signed_txs.len();
        let pending_len = self.mempool_read().pending_txs.len();

        if pending_len.saturating_add(batch_size) > MAX_MEMPOOL_SIZE {
            log::warn!("[MEMPOOL] Rejecting batch: Queue would exceed max size");
            anyhow::bail!("Mempool is currently full. Please try again later.");
        }

        // Dedupe senders by borrowed string first (cheap), then parse/normalize
        // each unique sender in parallel. Keep the exact failure path: an
        // invalid sender is still rejected by shape validation below, not by
        // cache construction.
        let mut unique_senders: Vec<&str> = Vec::new();
        {
            let mut seen = AHashSet::with_capacity(batch_size);
            for signed_tx in &signed_txs {
                let sender = signed_tx.transaction.sender_address();
                if seen.insert(sender) {
                    unique_senders.push(sender);
                }
            }
        }
        let parsed_senders: Vec<(String, CachedSender)> = unique_senders
            .par_iter()
            .map(|sender| {
                let cached = CachedSender {
                    sender_address: (*sender).to_string(),
                    normalized_sender: Self::normalize_addr(sender),
                    sender_address_valid: kanari_types::address::Address::parse_to_account_address(
                        sender,
                    )
                    .is_ok(),
                };
                (cached.sender_address.clone(), cached)
            })
            .collect();
        let mut sender_cache = ahash::AHashMap::with_capacity(parsed_senders.len());
        for (sender, cached) in parsed_senders {
            sender_cache.insert(sender, cached);
        }

        // Serialize once per transaction and reuse the bytes for signature
        // verification, shape validation, hashing and memory accounting.
        let prepared = signed_txs
            .par_iter()
            .map(|signed_tx| -> Result<(Vec<u8>, Vec<u8>)> {
                let serialized_transaction = bcs::to_bytes(&signed_tx.transaction)?;
                let tx_hash = kanari_types::transaction::Transaction::hash_from_serialized(
                    &serialized_transaction,
                );
                Ok((serialized_transaction, tx_hash))
            })
            .collect::<Result<Vec<_>>>()?;
        // Advance the zkLogin validator epoch clock before signature
        // verification, so `max_epoch` expiry is enforced against the
        // current chain epoch at every admission. The epoch is derived
        // from the latest committed checkpoint's timestamp
        // (`Blockchain::epoch`) — the exact value execution stamps into
        // `tx_context::epoch` — so admission and
        // Move-side checks can never disagree. Without this sync the
        // policy epoch would sit at its startup value and proof-mode
        // sessions would never expire at admission.
        if signed_txs.iter().any(|tx| {
            matches!(
                KeyPair::parse_tagged_address(tx.transaction.sender()),
                Some((CurveType::ZkLogin, _))
            )
        }) {
            let epoch = self.blockchain_read().epoch();
            set_zklogin_chain_epoch(epoch);
        }
        Self::verify_admission_signatures(&signed_txs, &prepared)?;

        let mut verified_txs: Vec<VerifiedMempoolTx> = signed_txs
            .into_par_iter()
            .zip(prepared.into_par_iter())
            .map(|(mut signed_tx, (serialized_transaction, tx_hash))| -> Result<VerifiedMempoolTx> {
                let serialized_signed_len = serialized_transaction
                    .len()
                    .checked_add(bcs::serialized_size(&signed_tx.signature)?)
                    .context("Signed transaction size overflow")?;
                let tx = &signed_tx.transaction;
                let sender = tx.sender_address();
                let uncached;
                let cached = if let Some(cached) = sender_cache.get(sender) { cached } else {
                    log::warn!(
                        "[MEMPOOL] Sender normalization cache miss for verified transaction; normalizing inline"
                    );
                    uncached = CachedSender {
                        sender_address: sender.to_string(),
                        normalized_sender: Self::normalize_addr(sender),
                        sender_address_valid:
                            kanari_types::address::Address::parse_to_account_address(sender)
                                .is_ok(),
                    };
                    &uncached
                };
                // Shape-validate first so an invalid tx never lands in the
                // zkLogin replay guard. record_zklogin_admission is deferred
                // to the acceptance loop below so a tx that passes shape
                // validation but later fails lane checks is not locked
                // out of resubmission.
                self.validate_transaction_admission_shape_with_parsed_sender(
                    tx,
                    serialized_transaction.len(),
                    cached.sender_address_valid,
                )?;
                let normalized_sender = cached.normalized_sender.clone();
                let sender_address = cached.sender_address.clone();
                let primary_access_key = tx.primary_access_key();
                let congestion_access_key = Self::congestion_access_key(tx);
                let access_keys = tx.object_access_keys();
                let conflict_keys = tx.get_conflict_keys_with_object_keys(&access_keys);
                signed_tx.cache_transaction_hash(tx_hash.clone());
                let size_bytes = Self::pending_record_size_from_parts(
                    serialized_signed_len,
                    &metadata,
                )?;
                Ok(VerifiedMempoolTx {
                    signed_tx,
                    tx_hash,
                    normalized_sender,
                    sender_address,
                    primary_access_key,
                    congestion_access_key,
                    access_keys,
                    conflict_keys,
                    size_bytes,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let verified_at = std::time::Instant::now();
        let batch_bytes = verified_txs.iter().try_fold(0usize, |total, item| {
            total.checked_add(item.size_bytes).context("Mempool batch byte size overflow")
        })?;

        // Comparator is total (tx_hash breaks every tie) and `par_sort_by` is
        // stable, so the resulting order is identical to the sequential sort.
        verified_txs.par_sort_by(|a, b| {
            a.primary_access_key
                .cmp(&b.primary_access_key)
                .then_with(|| a.normalized_sender.cmp(&b.normalized_sender))
                .then_with(|| a.tx_hash.cmp(&b.tx_hash))
        });
        let sorted_at = std::time::Instant::now();

        // Check executed transactions in parallel. Persistent index corruption
        // must fail admission closed instead of making an old transaction look
        // uncommitted. An empty replay index and no persistent store is a safe
        // fast path: no hash can possibly be committed yet.
        let skip_committed_check =
            self.persistent_store.is_none() && !self.blockchain_read().has_executed_transactions();
        let executed_hashes = if skip_committed_check {
            AHashSet::new()
        } else {
            // One blockchain read guard for the whole batch instead of one per
            // transaction. Persistent lookups still fail admission closed.
            let hashes = verified_txs.iter().map(|item| item.tx_hash.clone()).collect::<Vec<_>>();
            let committed = self.try_are_transactions_committed(&hashes)?;
            committed
                .into_iter()
                .zip(verified_txs.iter())
                .filter(|(is_committed, _)| *is_committed)
                .map(|(_, item)| item.tx_hash.clone())
                .collect::<AHashSet<_>>()
        };

        let checked_at = std::time::Instant::now();

        // Account sequence is intentionally not a consensus admission rule. Object refs,
        // gas refs, and duplicate transaction hashes are the canonical replay/double-spend guards.
        let mut mempool = self.mempool_write();
        // Close the TOCTOU with the pre-lock committed check above: a checkpoint
        // may have committed and drained one of these transactions between that
        // check and this lock. The durable index is written before the mempool
        // drain, so re-checking it here (store only, no blockchain lock) is
        // authoritative without risking lock-order inversion.
        let committed_under_lock = {
            let hashes = verified_txs.iter().map(|item| item.tx_hash.clone()).collect::<Vec<_>>();
            let committed = self
                .transaction_index_has_committed(&hashes)
                .context("Failed to recheck committed transactions under the mempool lock")?;
            verified_txs
                .iter()
                .zip(committed)
                .filter(|(_, is_committed)| *is_committed)
                .map(|(item, _)| item.tx_hash.clone())
                .collect::<AHashSet<_>>()
        };
        if mempool.pending_txs.len().saturating_add(batch_size) > MAX_MEMPOOL_SIZE {
            anyhow::bail!("Mempool is currently full. Please try again later.");
        }
        if mempool.pending_bytes.saturating_add(batch_bytes) > MAX_MEMPOOL_BYTES {
            anyhow::bail!("Mempool byte budget is exhausted. Please try again later.");
        }
        let mut batch_hashes = AHashSet::with_capacity(batch_size);
        let mut accepted_hashes = Vec::with_capacity(batch_size);
        // zkLogin admissions are recorded only after every transaction in the
        // batch passed all checks (see below): recording inside this loop
        // would lock valid transactions out of resubmission for the replay
        // TTL when a later transaction rejects the batch.
        let mut zklogin_hashes: Vec<Vec<u8>> = Vec::new();
        let mut accepted_counts_by_sender = ahash::AHashMap::new();
        let mut accepted_counts_by_access = ahash::AHashMap::new();
        let mut accepted_counts_by_primary_access = ahash::AHashMap::new();
        let mut accepted_counts_by_congestion_access = ahash::AHashMap::new();

        for item in &verified_txs {
            let tx_hash = &item.tx_hash;
            let sender = &item.normalized_sender;
            // zkLogin replay guard needs the tagged sender: `normalize_address`
            // strips the `ZkLogin:` prefix (and lowercases the rest), so
            // `parse_tagged_address` on `sender` would silently skip the guard.
            let tagged_sender = &item.sender_address;
            let primary_access = &item.primary_access_key;
            let congestion_access = &item.congestion_access_key;

            if mempool.pending_tx_hashes.contains(tx_hash) || !batch_hashes.insert(tx_hash.clone())
            {
                let tx_hash_hex = hex::encode(tx_hash);
                anyhow::bail!("Transaction {tx_hash_hex} already in pending pool");
            }
            if executed_hashes.contains(tx_hash) || committed_under_lock.contains(tx_hash) {
                let tx_hash_hex = hex::encode(tx_hash);
                anyhow::bail!("Transaction {tx_hash_hex} already executed");
            }
            let current_sender_depth = mempool
                .pending_sender_counts
                .get(sender)
                .copied()
                .unwrap_or(0)
                .saturating_add(accepted_counts_by_sender.get(sender).copied().unwrap_or(0));
            if current_sender_depth >= MAX_PENDING_PER_SENDER {
                anyhow::bail!(
                    "Sender {sender} has too many pending transactions: {current_sender_depth} pending, max {MAX_PENDING_PER_SENDER} (reputation-adjusted)"
                );
            }

            let current_lane_depth = mempool
                .pending_primary_access_counts
                .get(primary_access)
                .copied()
                .unwrap_or(0)
                .saturating_add(
                    accepted_counts_by_primary_access.get(primary_access).copied().unwrap_or(0),
                );
            if current_lane_depth >= MAX_PENDING_PER_PRIMARY_ACCESS_LANE {
                anyhow::bail!(
                    "Transaction lane {primary_access} is saturated: {current_lane_depth} pending transaction(s) already target this primary access key, max {MAX_PENDING_PER_PRIMARY_ACCESS_LANE}"
                );
            }
            let current_congestion_depth = mempool
                .pending_congestion_access_counts
                .get(congestion_access)
                .copied()
                .unwrap_or(0)
                .saturating_add(
                    accepted_counts_by_congestion_access
                        .get(congestion_access)
                        .copied()
                        .unwrap_or(0),
                );
            if current_congestion_depth >= MAX_PENDING_PER_PRIMARY_ACCESS_LANE {
                anyhow::bail!(
                    "Transaction congestion lane {congestion_access} is saturated: {current_congestion_depth} pending transaction(s) already touch this canonical access key, max {MAX_PENDING_PER_PRIMARY_ACCESS_LANE}"
                );
            }

            // zkLogin: remember the admission here; it is recorded only after
            // the whole batch passed every check, so a valid tx rejected for
            // capacity reasons is not locked out of resubmission.
            if let Some((CurveType::ZkLogin, _)) = KeyPair::parse_tagged_address(tagged_sender) {
                zklogin_hashes.push(tx_hash.clone());
            }
            accepted_hashes.push(tx_hash.clone());
            // get_mut-or-insert avoids cloning the key on the (common) hit path.
            match accepted_counts_by_sender.get_mut(sender) {
                Some(count) => *count += 1,
                None => {
                    accepted_counts_by_sender.insert(sender.clone(), 1);
                }
            }
            match accepted_counts_by_primary_access.get_mut(primary_access) {
                Some(count) => *count += 1,
                None => {
                    accepted_counts_by_primary_access.insert(primary_access.clone(), 1);
                }
            }
            match accepted_counts_by_congestion_access.get_mut(congestion_access) {
                Some(count) => *count += 1,
                None => {
                    accepted_counts_by_congestion_access.insert(congestion_access.clone(), 1);
                }
            }
            match accepted_counts_by_access.get_mut(primary_access) {
                Some(count) => *count += 1,
                None => {
                    accepted_counts_by_access.insert(primary_access.clone(), 1);
                }
            }
            for access_key in &item.access_keys {
                match accepted_counts_by_access.get_mut(access_key) {
                    Some(count) => *count += 1,
                    None => {
                        accepted_counts_by_access.insert(access_key.clone(), 1);
                    }
                }
            }
        }

        let accepted_at = std::time::Instant::now();

        // Record zkLogin admissions before anything becomes durable. The
        // replay guard has no rollback, so this ordering has one bounded cost:
        // if the persistence write below fails, these hashes stay admitted for
        // the replay TTL (fail-closed, resubmission is refused). The reverse
        // order is worse: a replayed batch was already written to disk and
        // reappears in the pool after a restart even though admission rejected
        // it.
        for tx_hash in &zklogin_hashes {
            if !record_zklogin_admission(tx_hash) {
                anyhow::bail!(
                    "Signature verification failed: zkLogin replay (transaction already admitted within the replay TTL)"
                );
            }
        }

        // Persist accepted transactions before they become visible in the
        // in-memory pool, so admission is atomic with durability: a crash
        // after this point reloads exactly what was accepted here. One write
        // batch keeps the persisted set atomic with the in-memory commit (a
        // partial per-tx save could leave entries on disk for a batch the
        // caller was told had failed).
        if let Some(store) = &self.persistent_store {
            let mut updates = Vec::with_capacity(verified_txs.len());
            for item in &verified_txs {
                updates.push((
                    pending_tx_key(&item.tx_hash),
                    bcs::to_bytes(&(&item.signed_tx, &metadata))
                        .context("Failed to encode pending transaction")?,
                ));
            }
            store
                .apply_raw_changes(&updates, &[])
                .context("Failed to persist pending transactions")?;
        }

        // Commit admission and all derived indexes under the same lock used for checks.
        mempool.pending_txs.extend(
            verified_txs.into_iter().map(|item| item.into_pending_record(metadata.clone())),
        );
        mempool.pending_tx_hashes.extend(accepted_hashes.iter().cloned());
        mempool.pending_bytes = mempool.pending_bytes.saturating_add(batch_bytes);
        // Consume the accepted-count maps: move each key into the mempool map
        // on a miss instead of cloning it, increment in place on a hit.
        for (sender, count) in accepted_counts_by_sender {
            match mempool.pending_sender_counts.get_mut(&sender) {
                Some(existing) => *existing += count,
                None => {
                    mempool.pending_sender_counts.insert(sender, count);
                }
            }
        }
        for (primary_access, count) in accepted_counts_by_primary_access {
            match mempool.pending_primary_access_counts.get_mut(&primary_access) {
                Some(existing) => *existing += count,
                None => {
                    mempool.pending_primary_access_counts.insert(primary_access, count);
                }
            }
        }
        for (congestion_access, count) in accepted_counts_by_congestion_access {
            match mempool.pending_congestion_access_counts.get_mut(&congestion_access) {
                Some(existing) => *existing += count,
                None => {
                    mempool.pending_congestion_access_counts.insert(congestion_access, count);
                }
            }
        }
        for (access_key, count) in accepted_counts_by_access {
            match mempool.pending_access_counts.get_mut(&access_key) {
                Some(existing) => *existing += count,
                None => {
                    mempool.pending_access_counts.insert(access_key, count);
                }
            }
        }
        if profile {
            let committed_at = std::time::Instant::now();
            eprintln!(
                "mempool admission profile: txs={} verify={:.6}s sort={:.6}s committed_check={:.6}s accept={:.6}s commit={:.6}s total={:.6}s",
                batch_size,
                verified_at.duration_since(started_at).as_secs_f64(),
                sorted_at.duration_since(verified_at).as_secs_f64(),
                checked_at.duration_since(sorted_at).as_secs_f64(),
                accepted_at.duration_since(checked_at).as_secs_f64(),
                committed_at.duration_since(accepted_at).as_secs_f64(),
                committed_at.duration_since(started_at).as_secs_f64(),
            );
        }
        Ok(accepted_hashes)
    }

    /// Executes a single transaction immediately, returning the transaction hash and changeset.
    pub fn execute_transaction_immediate(
        &self,
        signed_tx: SignedTransaction,
    ) -> Result<(Vec<u8>, ChangeSet)> {
        let verified = signed_tx.into_verified()?;
        let tx_hash = verified.hash().to_vec();
        let tx = verified.into_signed_transaction().transaction;
        self.validate_transaction_admission_shape(&tx)?;

        let changeset = {
            let state_snapshot = self.state_read().clone();
            let state_arc = Arc::new(RwLock::new(state_snapshot));
            let runtime = self.runtime_pool[0]
                .spawn_isolated_worker()
                .context("Failed to create isolated runtime for immediate execution")?;
            let changeset =
                self.execute_transaction_with_runtime(&tx, &runtime, &state_arc, None)?;
            runtime.clear_object_cache()?;
            changeset
        };

        Ok((tx_hash, changeset))
    }

    /// Returns the number of pending transactions for a given sender address.
    #[cfg(test)]
    pub(crate) fn pending_tx_count_for_sender(&self, sender: &str) -> u64 {
        let normalized_sender = Self::normalize_addr(sender);
        self.mempool_read().pending_sender_counts.get(&normalized_sender).copied().unwrap_or(0)
    }

    /// Returns the number of pending transactions targeting a given primary access key.
    #[cfg(test)]
    pub(crate) fn pending_tx_count_for_primary_access(&self, key: &str) -> u64 {
        self.mempool_read().pending_primary_access_counts.get(key).copied().unwrap_or(0)
    }

    /// Returns the number of pending transactions touching a given congestion access key.
    #[cfg(test)]
    pub(crate) fn pending_tx_count_for_congestion_access(&self, key: &str) -> u64 {
        self.mempool_read().pending_congestion_access_counts.get(key).copied().unwrap_or(0)
    }

    /// Returns a snapshot of all access keys currently referenced by pending transactions.
    #[must_use]
    pub fn pending_access_keys_snapshot(&self) -> std::collections::HashSet<String> {
        self.mempool_read().pending_access_counts.keys().cloned().collect()
    }

    /// Decrements pending sender counts for the given transactions.
    pub(crate) fn remove_pending_sender_counts(
        counts: &mut ahash::AHashMap<String, u64>,
        transactions: &[PendingTransactionRecord],
    ) {
        if transactions.is_empty() {
            return;
        }

        for tx in transactions {
            Self::decrement_pending_count(counts, &tx.normalized_sender);
        }
    }

    /// Decrements pending access counts for the given transactions.
    pub(crate) fn remove_pending_access_counts(
        counts: &mut ahash::AHashMap<String, u64>,
        transactions: &[PendingTransactionRecord],
    ) {
        if transactions.is_empty() {
            return;
        }

        for tx in transactions {
            Self::decrement_pending_count(counts, &tx.primary_access_key);
            for access_key in &tx.access_keys {
                Self::decrement_pending_count(counts, access_key);
            }
        }
    }

    /// Decrements pending primary access lane counts for the given transactions.
    pub(crate) fn remove_pending_primary_access_counts(
        counts: &mut ahash::AHashMap<String, u64>,
        transactions: &[PendingTransactionRecord],
    ) {
        if transactions.is_empty() {
            return;
        }

        for tx in transactions {
            Self::decrement_pending_count(counts, &tx.primary_access_key);
        }
    }

    /// Decrements pending congestion access lane counts for the given transactions.
    pub(crate) fn remove_pending_congestion_access_counts(
        counts: &mut ahash::AHashMap<String, u64>,
        transactions: &[PendingTransactionRecord],
    ) {
        if transactions.is_empty() {
            return;
        }

        for tx in transactions {
            Self::decrement_pending_count(counts, &tx.congestion_access_key);
        }
    }

    /// Removes pending transactions matching the given hashes and returns them.
    #[must_use]
    pub fn remove_pending_transactions_by_hashes(
        &self,
        hashes: &[Vec<u8>],
    ) -> Vec<PendingTransactionRecord> {
        if hashes.is_empty() {
            return Vec::new();
        }

        let target_hashes = hashes.iter().cloned().collect::<AHashSet<_>>();
        let mut mempool = self.mempool_write();
        let removed_transactions = mempool
            .pending_txs
            .iter()
            .filter(|tx| target_hashes.contains(&tx.tx_hash))
            .cloned()
            .collect::<Vec<_>>();

        if removed_transactions.is_empty() {
            return Vec::new();
        }

        mempool.pending_txs.retain(|tx| !target_hashes.contains(&tx.tx_hash));
        let removed_bytes = removed_transactions
            .iter()
            .fold(0usize, |total, record| total.saturating_add(record.size_bytes));
        mempool.pending_bytes = mempool.pending_bytes.saturating_sub(removed_bytes);
        mempool.pending_tx_hashes.retain(|hash| !target_hashes.contains(hash));
        if let Some(store) = &self.persistent_store {
            for record in &removed_transactions {
                if let Err(error) = store.delete(&pending_tx_key(&record.tx_hash)) {
                    log::warn!(
                        "[MEMPOOL] Failed to delete persisted pending tx {}: {error}",
                        hex::encode(&record.tx_hash)
                    );
                }
            }
        }
        Self::remove_pending_sender_counts(
            &mut mempool.pending_sender_counts,
            &removed_transactions,
        );
        Self::remove_pending_primary_access_counts(
            &mut mempool.pending_primary_access_counts,
            &removed_transactions,
        );
        Self::remove_pending_congestion_access_counts(
            &mut mempool.pending_congestion_access_counts,
            &removed_transactions,
        );
        Self::remove_pending_access_counts(
            &mut mempool.pending_access_counts,
            &removed_transactions,
        );
        self.record_invalid_pending_drop(removed_transactions.len());
        removed_transactions
    }

    /// Reload persisted pending transactions into the mempool at boot.
    ///
    /// Corrupt entries are dropped (and their keys deleted); entries whose
    /// transactions already committed while this node was down are consumed
    /// by the chain and dropped. Any other admission failure (e.g. node
    /// catching up) keeps the persisted copy for the next boot instead of
    /// losing the transaction. Returns how many were re-admitted.
    pub(crate) fn reload_persisted_pending_transactions(&self) -> Result<usize> {
        let Some(store) = &self.persistent_store else {
            return Ok(0);
        };
        let entries = store.logical_entries_filtered(|k| k.starts_with(PENDING_TX_KEY_PREFIX))?;
        let mut loaded = 0usize;
        for (key, value) in entries {
            let (signed_tx, metadata): (SignedTransaction, PendingTransactionMetadata) =
                match bcs::from_bytes(&value) {
                    Ok(decoded) => decoded,
                    Err(error) => {
                        log::error!(
                            "[MEMPOOL] Dropping corrupt persisted pending tx {}: {error:#}",
                            String::from_utf8_lossy(&key)
                        );
                        let _ = store.delete(&key);
                        continue;
                    }
                };
            let tx_hash: Vec<u8> = signed_tx.transaction_hash().to_vec();
            match self.submit_transactions_batch_with_metadata(vec![signed_tx], metadata) {
                Ok(_) => loaded += 1,
                Err(error) => {
                    let committed = self
                        .try_are_transactions_committed(std::slice::from_ref(&tx_hash))
                        .map(|mut v| v.pop().unwrap_or(false))
                        .unwrap_or(false);
                    if committed {
                        let _ = store.delete(&key);
                    } else {
                        log::warn!(
                            "[MEMPOOL] Persisted pending tx kept for next boot after reload failure: {error:#}"
                        );
                    }
                }
            }
        }
        Ok(loaded)
    }

    /// Delete persisted copies of transactions a committed checkpoint has
    /// just drained from the in-memory pool. Best-effort per key: the
    /// checkpoint is already durable when this runs, so a failed delete (or
    /// a crash mid-loop) only leaves entries that boot-time reload drops
    /// via the already-executed admission check.
    pub(crate) fn delete_persisted_pending_transactions(&self, tx_hashes: &[impl AsRef<[u8]>]) {
        let Some(store) = &self.persistent_store else {
            return;
        };
        for tx_hash in tx_hashes {
            if let Err(error) = store.delete(&pending_tx_key(tx_hash.as_ref())) {
                log::warn!(
                    "[MEMPOOL] Failed to delete persisted pending tx {} after commit: {error}",
                    hex::encode(tx_hash)
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn zklogin_replay_guard_must_use_tagged_sender() {
        // The admission loop keeps both forms: `normalized_sender` for indexing
        // and `sender_address` for curve detection. Only the latter retains
        // `ZkLogin:`; parsing the normalized form silently skips the guard.
        let tagged = "ZkLogin:0x1234567890abcdef";
        let normalized = kanari_types::address::normalize_address(tagged);
        assert!(kanari_crypto::keys::KeyPair::parse_tagged_address(tagged).is_some());
        assert!(kanari_crypto::keys::KeyPair::parse_tagged_address(&normalized).is_none());
    }
}
