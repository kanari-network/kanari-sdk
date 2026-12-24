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
use kanari_types::error::KanariUnwrapExt;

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
        stripped.cert = checkpoint.cert.clone();
        stripped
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
            bcs::to_bytes(&Self::checkpoint_without_transactions(checkpoint))
                .context("Failed to encode checkpoint metadata")?,
        ));
        if let Some(epoch_state) = epoch_state {
            updates.push((
                Self::epoch_state_key().to_vec(),
                bcs::to_bytes(&epoch_state).context("Failed to encode epoch state")?,
            ));
        }
        let deletes = vec![Self::checkpoint_metadata_json_key(checkpoint.sequence)];

        if checkpoint.transactions.is_empty() || checkpoint.sequence == 0 {
            if mark_history_persisted {
                updates.push((
                    Self::history_persisted_through_key().to_vec(),
                    bcs::to_bytes(&checkpoint.sequence)
                        .context("Failed to encode history persisted marker")?,
                ));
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
            updates.push((
                Self::history_persisted_through_key().to_vec(),
                bcs::to_bytes(&checkpoint.sequence)
                    .context("Failed to encode history persisted marker")?,
            ));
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

    fn pending_quorum_checkpoint_key() -> &'static [u8] {
        b"kanari/pending_quorum_checkpoint"
    }

    pub(super) fn save_pending_quorum_checkpoint(&self, checkpoint: &Checkpoint) -> Result<()> {
        let Some(store) = self.persistent_store.as_ref() else {
            *self
                .pending_quorum_checkpoint
                .write()
                .invariant("pending_quorum_checkpoint lock poisoned") = Some(checkpoint.clone());
            return Ok(());
        };
        let bytes =
            bcs::to_bytes(checkpoint).context("Failed to encode pending quorum checkpoint")?;
        store
            .apply_raw_changes(&[(Self::pending_quorum_checkpoint_key().to_vec(), bytes)], &[])
            .context("Failed to persist pending quorum checkpoint")?;
        *self
            .pending_quorum_checkpoint
            .write()
            .invariant("pending_quorum_checkpoint lock poisoned") = Some(checkpoint.clone());
        Ok(())
    }

    pub fn load_pending_quorum_checkpoint(&self) -> Result<Option<Checkpoint>> {
        if let Some(cp) = self
            .pending_quorum_checkpoint
            .read()
            .invariant("pending_quorum_checkpoint lock poisoned")
            .clone()
        {
            return Ok(Some(cp));
        }
        let Some(store) = self.persistent_store.as_ref() else {
            return Ok(None);
        };
        let cp = store
            .load::<Checkpoint>(Self::pending_quorum_checkpoint_key())
            .context("Failed to load pending quorum checkpoint")?;
        if let Some(cp) = cp.clone() {
            *self
                .pending_quorum_checkpoint
                .write()
                .invariant("pending_quorum_checkpoint lock poisoned") = Some(cp);
        }
        Ok(cp)
    }

    pub(super) fn clear_pending_quorum_checkpoint(&self) -> Result<()> {
        if let Some(store) = self.persistent_store.as_ref() {
            store
                .apply_raw_changes(&[], &[Self::pending_quorum_checkpoint_key().to_vec()])
                .context("Failed to clear pending quorum checkpoint")?;
        }
        *self
            .pending_quorum_checkpoint
            .write()
            .invariant("pending_quorum_checkpoint lock poisoned") = None;
        Ok(())
    }

    pub fn merge_checkpoint_cert(
        &self,
        sequence: u64,
        expected_hash: &[u8],
        cert: &crate::consensus::CheckpointCert,
    ) -> Result<bool> {
        let mut merged_any = false;
        // Merge into persisted/in-memory committed checkpoint.
        if let Some(store) = self.persistent_store.as_ref() {
            if let Some(mut checkpoint) = Self::load_checkpoint_metadata(store, sequence)? {
                let local = checkpoint.hash()?;
                anyhow::ensure!(local == expected_hash, "checkpoint hash mismatch");
                let before = checkpoint.cert.signatures.len();
                checkpoint.cert.merge_from(cert);
                if checkpoint.cert.signatures.len() != before {
                    let meta = Self::checkpoint_without_transactions(&checkpoint);
                    let bytes = bcs::to_bytes(&meta)
                        .context("Failed to encode merged checkpoint metadata")?;
                    store
                        .apply_raw_changes(&[(Self::checkpoint_metadata_key(sequence), bytes)], &[])
                        .context("Failed to persist merged checkpoint cert")?;
                    let mut chain = self.blockchain_write();
                    let _ = chain.merge_checkpoint_cert(sequence, cert);
                    merged_any = true;
                }
            } else {
                let mut chain = self.blockchain_write();
                if let Some(cp) = chain.get_checkpoint(sequence) {
                    let local = cp.hash()?;
                    anyhow::ensure!(local == expected_hash, "checkpoint hash mismatch");
                }
                if chain.merge_checkpoint_cert(sequence, cert) {
                    merged_any = true;
                }
            }
        } else {
            let mut chain = self.blockchain_write();
            if let Some(cp) = chain.get_checkpoint(sequence) {
                let local = cp.hash()?;
                anyhow::ensure!(local == expected_hash, "checkpoint hash mismatch");
                if chain.merge_checkpoint_cert(sequence, cert) {
                    merged_any = true;
                }
            }
        }

        // Merge into pending quorum checkpoint (local-produced, not finalized).
        if let Some(mut pending) = self.load_pending_quorum_checkpoint()?
            && pending.sequence == sequence
        {
            let local = pending.hash()?;
            anyhow::ensure!(local == expected_hash, "checkpoint hash mismatch");
            let before = pending.cert.signatures.len();
            pending.cert.merge_from(cert);
            if pending.cert.signatures.len() != before {
                self.save_pending_quorum_checkpoint(&pending)?;
                merged_any = true;
            }
        }
        Ok(merged_any)
    }

    pub fn sign_checkpoint_cert(&self, checkpoint: &mut Checkpoint) -> Result<bool> {
        let Some(key) = &self.consensus_signing_key else {
            return Ok(false);
        };
        let before = checkpoint.cert.signatures.len();
        checkpoint.sign_cert(&self.authority_id, key)?;
        Ok(checkpoint.cert.signatures.len() != before)
    }

    pub fn pending_quorum_checkpoint_quorum_met(&self) -> Result<Option<Checkpoint>> {
        let Some(pending) = self.load_pending_quorum_checkpoint()? else {
            return Ok(None);
        };
        let (committee, cert_public_keys) = {
            let chain = self.blockchain_read();
            let epoch = chain.epoch();
            self.effective_committee(epoch)
        };
        let valid = pending.verify_cert_signatures(&committee, &cert_public_keys)?;
        let quorum = crate::consensus::Checkpoint::quorum_threshold(committee.len());
        if valid >= quorum { Ok(Some(pending)) } else { Ok(None) }
    }

    pub(super) fn load_checkpoint_metadata(
        store: &PersistentStore,
        sequence: u64,
    ) -> Result<Option<Checkpoint>> {
        // Legacy JSON metadata, when present, must decode; a corrupt entry
        // is an error, never a silent skip to another source.
        if let Some(json) = store
            .load::<Vec<u8>>(&Self::checkpoint_metadata_json_key(sequence))
            .with_context(|| format!("Failed to load JSON checkpoint metadata {sequence}"))?
        {
            let checkpoint = serde_json::from_slice::<Checkpoint>(&json)
                .with_context(|| format!("Failed to decode JSON checkpoint metadata {sequence}"))?;
            return Ok(Some(checkpoint));
        }

        let key = Self::checkpoint_metadata_key(sequence);
        store
            .load::<Checkpoint>(&key)
            .with_context(|| format!("Failed to load checkpoint metadata {sequence}"))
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

        if Self::persist_blockchain_json_snapshot_enabled(store) {
            let mut slim = chain.clone();
            for checkpoint in &mut slim.dag_checkpoints {
                if !checkpoint.transactions.is_empty() {
                    *checkpoint = Self::checkpoint_without_transactions(checkpoint);
                }
            }
            let blockchain_json = serde_json::to_vec(&slim)
                .context("Failed to encode blockchain metadata as JSON")?;
            store
                .save(Self::blockchain_json_key(), &blockchain_json)
                .context("Failed to persist blockchain metadata")?;
        } else {
            store
                .delete(Self::blockchain_json_key())
                .context("Failed to clear stale blockchain JSON snapshot")?;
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

#[cfg(test)]
mod adversarial_pending_cert_tests {
    use crate::consensus::Checkpoint;
    use crate::engine::BlockchainEngine;
    use std::collections::BTreeMap;

    fn key(seed: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
    }

    fn three_authority_keys() -> (Vec<String>, BTreeMap<String, ed25519_dalek::SigningKey>) {
        let authorities = vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()];
        let mut keys = BTreeMap::new();
        keys.insert("0x1".to_string(), key(11));
        keys.insert("0x2".to_string(), key(12));
        keys.insert("0x3".to_string(), key(13));
        (authorities, keys)
    }

    fn configure(engine: &mut BlockchainEngine, local: &str) {
        let (authorities, keys) = three_authority_keys();
        engine.set_authorities(local.to_string(), authorities.clone());
        let mut pks = BTreeMap::new();
        for (id, k) in &keys {
            pks.insert(id.clone(), k.verifying_key().to_bytes().to_vec());
        }
        engine.set_consensus_signing_key(keys.get(local).unwrap().clone(), pks).unwrap();
    }

    fn make_checkpoint(engine: &BlockchainEngine, sequence: u64) -> Checkpoint {
        let prev_hash = hex::decode(engine.latest_checkpoint_hash_hex()).unwrap();
        let state_root = hex::decode(engine.latest_checkpoint_state_root_hex()).unwrap();
        Checkpoint::new(
            sequence,
            vec![],
            Vec::<kanari_types::transaction::SignedTransaction>::new(),
            state_root,
            sequence,
            prev_hash,
        )
    }

    #[test]
    fn partial_gossip_merge_then_promote_persists_across_restart() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_str().unwrap();
        let (authorities, keys) = three_authority_keys();

        // Node A (local 0x1) produces/applies a checkpoint but only has its own sig -> pending.
        {
            let mut engine = BlockchainEngine::new_dir(dir).unwrap();
            configure(&mut engine, "0x1");
            let cp = make_checkpoint(&engine, 1);
            let err = engine.apply_checkpoint(cp).unwrap_err().to_string();
            assert!(err.contains("quorum not met"), "expected pending quorum: {err}");
            assert_eq!(engine.get_stats().height, 0, "must not commit without quorum");
            let pending = engine.load_pending_quorum_checkpoint().unwrap().expect("pending saved");
            assert_eq!(pending.sequence, 1);
            let mut pks = BTreeMap::new();
            for (id, k) in &keys {
                pks.insert(id.clone(), k.verifying_key().to_bytes().to_vec());
            }
            let valid = pending.verify_cert_signatures(&authorities, &pks).unwrap();
            assert_eq!(valid, 1);
        }

        // Restart: pending cert must survive.
        {
            let mut engine = BlockchainEngine::new_dir(dir).unwrap();
            configure(&mut engine, "0x1");
            let pending =
                engine.load_pending_quorum_checkpoint().unwrap().expect("pending survives restart");
            let hash = pending.hash().unwrap();

            // Stale/wrong-hash cert merge must be rejected.
            let mut wrong = pending.clone();
            wrong.state_root = vec![9u8; 32];
            let wrong_hash = wrong.hash().unwrap();
            // sign wrong checkpoint with authority 0x2
            let mut wrong_signed = wrong.clone();
            wrong_signed.sign_cert("0x2", keys.get("0x2").unwrap()).unwrap();
            let wrong_cert = wrong_signed.cert.clone();
            let err =
                engine.merge_checkpoint_cert(1, &wrong_hash, &wrong_cert).unwrap_err().to_string();
            assert!(
                err.contains("hash mismatch") || err.contains("mismatch"),
                "wrong hash must be rejected: {err}"
            );

            // Partial gossip: merge valid cert from authority 0x2 (same checkpoint hash).
            let mut from2 = pending.clone();
            from2.cert = crate::consensus::CheckpointCert::default();
            from2.sign_cert("0x2", keys.get("0x2").unwrap()).unwrap();
            let merged = engine.merge_checkpoint_cert(1, &hash, &from2.cert).unwrap();
            assert!(merged, "should merge new signature");

            // Promote now that quorum is met.
            let promoted = engine.try_finalize_pending_quorum_checkpoint().unwrap();
            assert!(promoted, "quorum met should promote pending checkpoint");
            assert_eq!(engine.get_stats().height, 1);
            assert!(engine.load_pending_quorum_checkpoint().unwrap().is_none());

            // Replaying/merging stale cert for an already-finalized sequence is harmless (no-op).
            let merged_again = engine.merge_checkpoint_cert(1, &hash, &from2.cert).unwrap();
            // may be false (no new info) or true depending on path; must not error or regress state
            let _ = merged_again;
            assert_eq!(engine.get_stats().height, 1);
        }
    }

    #[test]
    fn pending_cert_rejects_stale_sequence_merge() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_str().unwrap();
        let (_authorities, keys) = three_authority_keys();
        let mut engine = BlockchainEngine::new_dir(dir).unwrap();
        configure(&mut engine, "0x1");

        let cp = make_checkpoint(&engine, 1);
        let err = engine.apply_checkpoint(cp).unwrap_err().to_string();
        assert!(err.contains("quorum not met"));
        let pending = engine.load_pending_quorum_checkpoint().unwrap().unwrap();
        let hash = pending.hash().unwrap();

        // Merge cert for a different (stale/future) sequence should not promote or corrupt pending.
        let mut other = pending.clone();
        other.sequence = 99;
        other.cert = crate::consensus::CheckpointCert::default();
        other.sign_cert("0x2", keys.get("0x2").unwrap()).unwrap();
        let merged = engine.merge_checkpoint_cert(99, &other.hash().unwrap(), &other.cert).unwrap();
        assert!(!merged, "stale sequence must not merge into current pending");
        assert_eq!(engine.get_stats().height, 0);
        assert!(engine.load_pending_quorum_checkpoint().unwrap().is_some());
        // Correct sequence but wrong hash must error.
        let err =
            engine.merge_checkpoint_cert(1, &[0u8; 32], &pending.cert).unwrap_err().to_string();
        assert!(err.contains("mismatch") || err.contains("hash"));
        // Sanity: real hash still pending, not promoted.
        let _ = hash;
        assert_eq!(engine.get_stats().height, 0);
    }

    #[test]
    fn four_node_quorum_cert_gossip_merge_promote_end_to_end() {
        let authorities =
            vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string(), "0x4".to_string()];
        let keys = BTreeMap::from([
            ("0x1".to_string(), key(11)),
            ("0x2".to_string(), key(12)),
            ("0x3".to_string(), key(13)),
            ("0x4".to_string(), key(14)),
        ]);
        let mut pks = BTreeMap::new();
        for (id, k) in &keys {
            pks.insert(id.clone(), k.verifying_key().to_bytes().to_vec());
        }

        let engines: Vec<BlockchainEngine> = authorities
            .iter()
            .map(|local| {
                let mut e = BlockchainEngine::new_in_memory().unwrap();
                e.set_authorities(local.clone(), authorities.clone());
                e.set_consensus_signing_key(keys.get(local).unwrap().clone(), pks.clone()).unwrap();
                e
            })
            .collect();

        // Node 1 creates checkpoint; only local sig (0x1) => quorum not met (1 < 3).
        let cp = make_checkpoint(&engines[0], 1);
        let err = engines[0].apply_checkpoint(cp.clone()).unwrap_err().to_string();
        assert!(err.contains("quorum not met"), "{err}");
        assert_eq!(engines[0].get_stats().height, 0);
        let pending = engines[0].load_pending_quorum_checkpoint().unwrap().expect("pending saved");
        let hash = pending.hash().unwrap();
        assert_eq!(pending.verify_cert_signatures(&authorities, &pks).unwrap(), 1);

        // Gossip partial cert from node 2 (still below quorum).
        let mut sig2 = pending.clone();
        sig2.cert = crate::consensus::CheckpointCert::default();
        sig2.sign_cert("0x2", keys.get("0x2").unwrap()).unwrap();
        engines[0].merge_checkpoint_cert(1, &hash, &sig2.cert).unwrap();
        let pending2 = engines[0].load_pending_quorum_checkpoint().unwrap().unwrap();
        assert_eq!(pending2.verify_cert_signatures(&authorities, &pks).unwrap(), 2);
        assert!(!engines[0].try_finalize_pending_quorum_checkpoint().unwrap());
        assert_eq!(engines[0].get_stats().height, 0);

        // Gossip cert from node 3 => quorum reached (3 of 4), promote.
        let mut sig3 = pending.clone();
        sig3.cert = crate::consensus::CheckpointCert::default();
        sig3.sign_cert("0x3", keys.get("0x3").unwrap()).unwrap();
        engines[0].merge_checkpoint_cert(1, &hash, &sig3.cert).unwrap();
        assert!(engines[0].try_finalize_pending_quorum_checkpoint().unwrap());
        assert_eq!(engines[0].get_stats().height, 1);
        assert!(engines[0].load_pending_quorum_checkpoint().unwrap().is_none());

        // Build a quorum-certified checkpoint for other nodes.
        let mut certified = cp.clone();
        certified.sign_cert("0x1", keys.get("0x1").unwrap()).unwrap();
        certified.sign_cert("0x2", keys.get("0x2").unwrap()).unwrap();
        certified.sign_cert("0x3", keys.get("0x3").unwrap()).unwrap();
        assert!(certified.verify_cert_signatures(&authorities, &pks).unwrap() >= 3);

        // Node 4 must reject without quorum cert.
        let mut no_quorum = cp.clone();
        no_quorum.sign_cert("0x1", keys.get("0x1").unwrap()).unwrap();
        let err = engines[3].apply_checkpoint(no_quorum).unwrap_err().to_string();
        assert!(err.contains("quorum not met"), "{err}");
        assert_eq!(engines[3].get_stats().height, 0);

        // Nodes 2,3,4 apply certified checkpoint and converge.
        for engine in engines.iter().skip(1).take(3) {
            engine.apply_checkpoint(certified.clone()).unwrap();
            assert_eq!(engine.get_stats().height, 1);
        }

        let roots: Vec<String> =
            (0..4).map(|i| engines[i].latest_checkpoint_state_root_hex()).collect();
        assert!(roots.windows(2).all(|w| w[0] == w[1]), "state roots diverged: {:?}", roots);
        let hashes: Vec<String> = (0..4).map(|i| engines[i].latest_checkpoint_hash_hex()).collect();
        assert!(
            hashes.windows(2).all(|w| w[0] == w[1]),
            "checkpoint hashes diverged: {:?}",
            hashes
        );
    }

    #[test]
    fn pending_cert_cache_matches_durable_state_across_restart() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_str().unwrap();
        let mut engine = BlockchainEngine::new_dir(dir).unwrap();
        configure(&mut engine, "0x1");

        let checkpoint = make_checkpoint(&engine, 1);
        let error = engine.apply_checkpoint(checkpoint).unwrap_err().to_string();
        assert!(error.contains("quorum not met"));

        let cached = engine
            .load_pending_quorum_checkpoint()
            .unwrap()
            .expect("pending cache must be populated after durable save");
        assert_eq!(cached.sequence, 1);
        assert!(
            engine
                .persistent_store
                .as_ref()
                .unwrap()
                .load::<Checkpoint>(b"kanari/pending_quorum_checkpoint")
                .unwrap()
                .is_some()
        );
        drop(engine);

        let restarted = BlockchainEngine::new_dir(dir).unwrap();
        assert_eq!(
            restarted
                .load_pending_quorum_checkpoint()
                .unwrap()
                .expect("restart must reload durable pending")
                .sequence,
            1
        );
    }
}
