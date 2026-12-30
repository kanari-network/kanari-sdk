// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Checkpoint store helpers for the blockchain engine.
//! This module provides helper functions for persisting and retrieving checkpoint data from the underlying storage.
//! It includes functions for saving checkpoint metadata, transaction payloads, and managing recent transaction hashes.
//! These helpers are used to ensure that checkpoints are stored and accessed consistently and efficiently across the blockchain engine.
use super::{
    Arc, Blockchain, Checkpoint, Context, HashSet, MAX_PERSISTED_RECENT_TX_HASHES,
    PersistedTransactionLocation, PersistentStore, RawCheckpointDeletes, RawCheckpointUpdates,
    Result, SignedTransaction,
};

impl super::BlockchainEngine {
    pub(super) fn checkpoint_without_transactions(checkpoint: &Checkpoint) -> Checkpoint {
        let mut stripped = Checkpoint::new(
            checkpoint.sequence,
            checkpoint.vertices.clone(),
            Vec::new(),
            checkpoint.state_root.clone(),
            checkpoint.timestamp,
            checkpoint.prev_checkpoint_hash.clone(),
        )
        .with_transaction_effects(checkpoint.transaction_effects.clone())
        .with_object_changes(checkpoint.object_changes.clone())
        .with_object_graph_edges(checkpoint.object_graph_edges.clone());
        stripped.hash_version = checkpoint.hash_version;
        stripped.signatures = checkpoint.signatures.clone();
        stripped
    }

    /// BCS-encode checkpoint metadata (transactions stripped) for storage.
    pub(super) fn encode_checkpoint_metadata(
        checkpoint: &Checkpoint,
        context: &'static str,
    ) -> Result<Vec<u8>> {
        bcs::to_bytes(&Self::checkpoint_without_transactions(checkpoint))
            .with_context(|| context.to_string())
    }

    /// Append the history-persisted-through marker for `sequence`.
    pub(super) fn push_history_persisted_marker(
        updates: &mut RawCheckpointUpdates,
        sequence: u64,
    ) -> Result<()> {
        updates.push((
            Self::history_persisted_through_key().to_vec(),
            bcs::to_bytes(&sequence).context("Failed to encode history persisted marker")?,
        ));
        Ok(())
    }

    /// Merge signatures into an existing checkpoint metadata entry if hashes match.
    pub fn merge_checkpoint_signatures(
        &self,
        sequence: u64,
        checkpoint_hash: &str,
        signatures: &std::collections::BTreeMap<String, Vec<u8>>,
    ) -> Result<bool> {
        Ok(self.merge_or_buffer_checkpoint_signatures(sequence, checkpoint_hash, signatures)?
            == "merged")
    }

    /// Merge signatures now, or buffer them when local checkpoint metadata is missing.
    /// Returns: "merged", "buffered", "duplicate", "hash_mismatch", "missing_checkpoint", "store_unavailable".
    pub fn merge_or_buffer_checkpoint_signatures(
        &self,
        sequence: u64,
        checkpoint_hash: &str,
        signatures: &std::collections::BTreeMap<String, Vec<u8>>,
    ) -> Result<&'static str> {
        let Some(store) = self.persistent_store.as_ref() else {
            return Ok("store_unavailable");
        };
        let verified =
            self.filter_verified_checkpoint_signatures(sequence, checkpoint_hash, signatures)?;
        if verified.is_empty() {
            anyhow::bail!("no valid checkpoint signatures for height {sequence}");
        }
        let Some(mut existing) = Self::load_checkpoint_metadata_with_context(
            store,
            sequence,
            "Failed to load checkpoint metadata for signature merge".to_string(),
        )?
        else {
            self.buffer_pending_checkpoint_signatures(sequence, checkpoint_hash, &verified);
            return Ok("buffered");
        };
        let local_hash =
            self.get_full_block(sequence).map(|block| block.hash).ok_or_else(|| {
                anyhow::anyhow!(
                    "checkpoint {sequence} missing local block hash for signature merge"
                )
            })?;
        if local_hash != checkpoint_hash {
            anyhow::bail!(
                "checkpoint hash mismatch for height {sequence}: local={local_hash} remote={checkpoint_hash}"
            );
        }
        if !existing.merge_signatures(&verified) {
            return Ok("duplicate");
        }
        let updates = vec![(
            Self::checkpoint_metadata_key(sequence),
            Self::encode_checkpoint_metadata(
                &existing,
                "Failed to encode merged checkpoint metadata",
            )?,
        )];
        store
            .apply_raw_changes(&updates, &[])
            .context("Failed to persist merged checkpoint signatures")?;
        // Keep the in-memory serving view consistent with durable metadata.
        // Otherwise get_full_block/object snapshots can serve the old 1/N
        // certificate until the node is restarted.
        self.blockchain_write().merge_checkpoint_signatures(sequence, signatures);
        Ok("merged")
    }

    fn filter_verified_checkpoint_signatures(
        &self,
        sequence: u64,
        checkpoint_hash: &str,
        signatures: &std::collections::BTreeMap<String, Vec<u8>>,
    ) -> Result<std::collections::BTreeMap<String, Vec<u8>>> {
        use ed25519_dalek::{Signature, Verifier as _};
        let hash = hex::decode(checkpoint_hash)
            .context("invalid checkpoint hash hex for signature merge")?;
        anyhow::ensure!(hash.len() == 32, "invalid checkpoint hash length for signature merge");
        let epoch = self
            .get_full_block(sequence)
            .map(|_| self.blockchain_read().epoch())
            .unwrap_or_else(|| self.blockchain_read().epoch());
        let (authorities, public_keys) = self.effective_committee(epoch);
        let mut out = std::collections::BTreeMap::new();
        for (authority, signature_bytes) in signatures {
            if !authorities.iter().any(|a| a == authority) {
                continue;
            }
            let Some(public_key) = public_keys.get(authority) else {
                continue;
            };
            let Ok(key_bytes) = <[u8; 32]>::try_from(public_key.as_slice()) else {
                continue;
            };
            let Ok(verifying_key) = ed25519_dalek::VerifyingKey::from_bytes(&key_bytes) else {
                continue;
            };
            let Ok(signature) = Signature::from_slice(signature_bytes) else {
                continue;
            };
            if verifying_key.verify(&hash, &signature).is_ok() {
                out.insert(authority.clone(), signature_bytes.clone());
            }
        }
        Ok(out)
    }

    fn buffer_pending_checkpoint_signatures(
        &self,
        sequence: u64,
        checkpoint_hash: &str,
        signatures: &std::collections::BTreeMap<String, Vec<u8>>,
    ) {
        const MAX_PENDING_HEIGHTS: usize = 256;
        const MAX_SIGS_PER_CHECKPOINT: usize = 256;
        let local_height = self.blockchain_read().height();
        // Bound far-future/far-old buffers to reduce DoS surface.
        if sequence > local_height.saturating_add(256) || sequence + 256 < local_height {
            return;
        }
        let mut guard = self
            .pending_checkpoint_signatures
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (sequence, checkpoint_hash.to_string());
        let entry = guard.entry(key).or_default();
        for (authority, sig) in signatures {
            if entry.len() >= MAX_SIGS_PER_CHECKPOINT && !entry.contains_key(authority) {
                continue;
            }
            entry.entry(authority.clone()).or_insert_with(|| sig.clone());
        }
        while guard.len() > MAX_PENDING_HEIGHTS {
            // Drop farthest-from-local entries first.
            let Some(evict) = guard.keys().max_by_key(|(h, _)| h.abs_diff(local_height)).cloned()
            else {
                break;
            };
            guard.remove(&evict);
        }
    }

    /// Drain buffered signatures for a checkpoint height/hash and merge them if present.
    pub fn drain_buffered_checkpoint_signatures(
        &self,
        sequence: u64,
        checkpoint_hash: &str,
    ) -> Result<usize> {
        let signatures = {
            let mut guard = self
                .pending_checkpoint_signatures
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(&(sequence, checkpoint_hash.to_string()))
        };
        let Some(signatures) = signatures else {
            return Ok(0);
        };
        let status =
            self.merge_or_buffer_checkpoint_signatures(sequence, checkpoint_hash, &signatures)?;
        Ok(usize::from(status == "merged"))
    }

    pub(super) fn persist_checkpoint_transactions(
        store: &PersistentStore,
        checkpoint: &Checkpoint,
    ) -> Result<()> {
        let (updates, deletes) =
            Self::checkpoint_persistence_raw_changes(store, checkpoint, false, None)?;
        store
            .apply_raw_changes(&updates, &deletes)
            .context("Failed to persist checkpoint transaction metadata")?;
        Ok(())
    }

    /// Load the stored epoch state
    /// `(epoch, epoch_start_timestamp_ms, epoch_duration_ms)` persisted
    /// atomically with checkpoint commits. `None` on stores without
    /// stored epoch state (bootstrap migrates).
    pub(super) fn load_epoch_state(store: &PersistentStore) -> Result<Option<(u64, u64, u64)>> {
        store
            .load::<(u64, u64, u64)>(Self::epoch_state_key())
            .context("Failed to load persisted epoch state")
    }

    /// Computes the raw key-value changes needed to persist a checkpoint.
    pub(crate) fn checkpoint_persistence_raw_changes(
        store: &PersistentStore,
        checkpoint: &Checkpoint,
        mark_history_persisted: bool,
        epoch_state: Option<(u64, u64, u64)>,
    ) -> Result<(RawCheckpointUpdates, RawCheckpointDeletes)> {
        let mut updates = RawCheckpointUpdates::new();
        updates.push((
            Self::checkpoint_metadata_key(checkpoint.sequence),
            Self::encode_checkpoint_metadata(checkpoint, "Failed to encode checkpoint metadata")?,
        ));
        if let Some(epoch_state) = epoch_state {
            updates.push((
                Self::epoch_state_key().to_vec(),
                bcs::to_bytes(&epoch_state).context("Failed to encode epoch state")?,
            ));
        }
        let deletes: RawCheckpointDeletes = Vec::new();

        if checkpoint.transactions.is_empty() || checkpoint.sequence == 0 {
            if mark_history_persisted {
                Self::push_history_persisted_marker(&mut updates, checkpoint.sequence)?;
            }
            return Ok((updates, deletes));
        }

        let mut recent_hashes = Self::load_recent_transaction_hashes_for_update(store)?;
        let mut recent_set: HashSet<Vec<u8>> = recent_hashes.iter().cloned().collect();
        let persist_hash_index = Self::persist_transaction_hash_index_enabled(store);

        for tx in checkpoint.transactions.iter() {
            let tx_hash = tx.transaction_hash().to_vec();
            if persist_hash_index {
                updates.push((
                    Self::transaction_index_key(&tx_hash),
                    bcs::to_bytes(&PersistedTransactionLocation {
                        checkpoint_sequence: checkpoint.sequence,
                        state_root: checkpoint.state_root.clone(),
                    })
                    .context("Failed to encode transaction hash index")?,
                ));
            }

            if recent_set.insert(tx_hash.clone()) {
                recent_hashes.push(tx_hash);
            }
        }

        if recent_hashes.len() > MAX_PERSISTED_RECENT_TX_HASHES {
            let trim = recent_hashes.len() - MAX_PERSISTED_RECENT_TX_HASHES;
            recent_hashes.drain(0..trim);
        }
        updates.push((
            Self::recent_transaction_hashes_key().to_vec(),
            bcs::to_bytes(&recent_hashes).context("Failed to encode recent transaction index")?,
        ));

        updates.push((
            Self::checkpoint_transactions_key(checkpoint.sequence),
            bcs::to_bytes(&checkpoint.transactions)
                .context("Failed to encode checkpoint transaction payload")?,
        ));
        if mark_history_persisted {
            Self::push_history_persisted_marker(&mut updates, checkpoint.sequence)?;
        }

        Ok((updates, deletes))
    }

    pub(super) fn load_recent_transaction_hashes_for_update(
        store: &PersistentStore,
    ) -> Result<Vec<Vec<u8>>> {
        store
            .load::<Vec<Vec<u8>>>(Self::recent_transaction_hashes_key())
            .context("Failed to load recent transaction index")?
            .map(|hashes| {
                hashes
                    .into_iter()
                    .map(|hash| {
                        anyhow::ensure!(
                            hash.len() == 32,
                            "Recent transaction index contains invalid hash length {}",
                            hash.len()
                        );
                        Ok(hash)
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()
            .map(std::option::Option::unwrap_or_default)
    }

    pub(super) fn load_checkpoint_metadata(
        store: &PersistentStore,
        sequence: u64,
    ) -> Result<Option<Checkpoint>> {
        Self::load_checkpoint_metadata_with_context(
            store,
            sequence,
            format!("Failed to load checkpoint metadata {sequence}"),
        )
    }

    pub(super) fn load_checkpoint_metadata_with_context(
        store: &PersistentStore,
        sequence: u64,
        context: String,
    ) -> Result<Option<Checkpoint>> {
        let key = Self::checkpoint_metadata_key(sequence);
        store.load::<Checkpoint>(&key).with_context(|| context)
    }

    pub(super) fn load_checkpoint_transactions(
        store: &PersistentStore,
        sequence: u64,
    ) -> Result<Option<Arc<[SignedTransaction]>>> {
        store
            .load(&Self::checkpoint_transactions_key(sequence))
            .with_context(|| format!("Failed to load checkpoint transactions {sequence}"))
    }

    pub(super) fn load_transaction_by_hash_from_index(
        store: &PersistentStore,
        tx_hash: &[u8],
    ) -> Result<Option<(SignedTransaction, PersistedTransactionLocation)>> {
        let Some(location) = store
            .load::<PersistedTransactionLocation>(&Self::transaction_index_key(tx_hash))
            .with_context(|| {
                format!("Failed to load transaction index for {}", hex::encode(tx_hash))
            })?
        else {
            return Ok(None);
        };
        let payload =
            store.load::<SignedTransaction>(&Self::transaction_payload_key(tx_hash)).with_context(
                || format!("Failed to load transaction payload for {}", hex::encode(tx_hash)),
            )?;
        // Payload pruned by retention: the checkpoint batch is the other
        // authoritative copy. Absent in both means genuinely not found.
        let tx = match payload {
            Some(tx) => Some(tx),
            None => Self::load_checkpoint_transactions(store, location.checkpoint_sequence)?
                .and_then(|transactions| {
                    transactions.iter().find(|tx| tx.transaction_hash() == tx_hash).cloned()
                }),
        };
        Ok(tx.map(|tx| (tx, location)))
    }

    pub(super) fn persist_blockchain_snapshot_to_store(
        store: &PersistentStore,
        chain: &Blockchain,
    ) -> Result<()> {
        let persisted_through = store
            .load::<u64>(Self::history_persisted_through_key())?
            .map(|sequence| sequence.min(chain.height()));
        for checkpoint in chain.dag_checkpoints.iter().filter(|checkpoint| {
            persisted_through.is_none_or(|sequence| checkpoint.sequence > sequence)
        }) {
            Self::persist_checkpoint_transactions(store, checkpoint)?;
        }

        store.save(Self::history_persisted_through_key(), &chain.height())?;
        store.save(
            Self::epoch_state_key(),
            &(chain.epoch(), chain.epoch_start_timestamp_ms(), chain.epoch_duration_ms()),
        )?;
        // Persisted separately from the (RocksDB-optional) Blockchain blob so
        // the lifetime count survives pruning and restart.
        store.save(Self::transaction_count_key(), &(chain.get_transaction_count() as u64))?;

        if Self::persist_blockchain_bcs_snapshot_enabled(store) {
            let mut slim = chain.clone();
            for checkpoint in &mut slim.dag_checkpoints {
                if !checkpoint.transactions.is_empty() {
                    *checkpoint = Self::checkpoint_without_transactions(checkpoint);
                }
            }
            store
                .save(Self::blockchain_bcs_key(), &slim)
                .context("Failed to persist blockchain metadata")?;
        } else {
            store
                .delete(Self::blockchain_bcs_key())
                .context("Failed to clear stale blockchain BCS snapshot")?;
        }
        if let Some(retention) = Self::history_retention_checkpoints() {
            Self::prune_transaction_payloads(store, chain.height().saturating_sub(retention))?;
        }
        Ok(())
    }

    /// Delete old transaction payloads while retaining checkpoint metadata and
    /// transaction hash indexes. The retained hash index remains the permanent
    /// replay guard even when an archival node no longer serves the payload.
    pub(crate) fn prune_transaction_payloads(store: &PersistentStore, through: u64) -> Result<()> {
        if through == 0 {
            return Ok(());
        }
        let previous = store.load::<u64>(Self::history_pruned_through_key())?.unwrap_or(0);
        if through <= previous {
            return Ok(());
        }

        let mut pruned_hashes = HashSet::new();
        for sequence in previous.saturating_add(1)..=through {
            if let Some(transactions) = Self::load_checkpoint_transactions(store, sequence)? {
                // Record the checkpoint hash before deleting the payload:
                // recovery recomputes hashes from transactions, so without
                // this record the next checkpoint's prev-hash check could
                // never pass after a restart.
                if let Some(mut checkpoint) = Self::load_checkpoint_metadata(store, sequence)? {
                    checkpoint.transactions = transactions.clone();
                    match checkpoint.hash() {
                        Ok(hash) => {
                            store.save(&Self::pruned_checkpoint_hash_key(sequence), &hash)?;
                        }
                        Err(error) => {
                            // Never delete payloads whose checkpoint hash was
                            // not recorded: recovery could no longer validate
                            // the next checkpoint's prev-hash and would refuse
                            // to boot. Abort the prune instead of continuing.
                            return Err(error).with_context(|| {
                                format!("Could not hash checkpoint {sequence} before pruning it")
                            });
                        }
                    }
                }
                for tx in transactions.iter() {
                    let hash = tx.transaction_hash().to_vec();
                    store.delete(&Self::transaction_payload_key(&hash))?;
                    pruned_hashes.insert(hash);
                }
            }
            store.delete(&Self::checkpoint_transactions_key(sequence))?;
        }

        if !pruned_hashes.is_empty() {
            let recent = Self::load_recent_transaction_hashes_for_update(store)?
                .into_iter()
                .filter(|hash| !pruned_hashes.contains(hash))
                .collect::<Vec<_>>();
            store.save(Self::recent_transaction_hashes_key(), &recent)?;
        }
        store.save(Self::history_pruned_through_key(), &through)?;
        Ok(())
    }

    /// Persists the blockchain snapshot to the underlying store.
    pub(crate) fn persist_blockchain_snapshot(&self, chain: &Blockchain) -> Result<()> {
        let Some(store) = &self.persistent_store else {
            return Ok(());
        };
        Self::persist_blockchain_snapshot_to_store(store, chain)
    }

    pub(super) fn hydrate_blockchain_transactions(
        store: &PersistentStore,
        chain: &mut Blockchain,
    ) -> Result<()> {
        for checkpoint in &mut chain.dag_checkpoints {
            if !checkpoint.transactions.is_empty() || checkpoint.sequence == 0 {
                continue;
            }
            if let Some(transactions) =
                Self::load_checkpoint_transactions(store, checkpoint.sequence)?
            {
                checkpoint.transactions = transactions;
            }
        }
        Ok(())
    }
}
