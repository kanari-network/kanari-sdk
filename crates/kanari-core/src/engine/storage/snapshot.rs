// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! State snapshot persistence and import/export helpers for the blockchain engine.
//! This module provides functionality for exporting the current state of the blockchain engine to a snapshot file and importing a snapshot file into the engine's state.\\  
//! It includes functions for validating the snapshot format, checking the integrity of the snapshot data, and ensuring that the imported state matches the expected checkpoint and state roots.
//! These helpers are used to facilitate the creation and restoration of state snapshots, allowing for efficient backup and recovery of the blockchain engine's state.
use super::{
    CHECKPOINT_METADATA_KEY_PREFIX, CHECKPOINT_TRANSACTIONS_KEY_PREFIX, Context,
    GENESIS_MANIFEST_FORMAT_VERSION, GenesisManifest, PersistentStore, Result,
    STATE_SCHEMA_VERSION, STATE_SNAPSHOT_FORMAT_VERSION, SnapshotEntry, StateSnapshot,
    compatible_protocol_version, ensure, env, read_bcs_file, write_bcs_atomically,
    write_file_atomically,
};

impl super::BlockchainEngine {
    pub fn export_state_snapshot(
        &self,
        path: &std::path::Path,
        network: impl Into<String>,
    ) -> Result<StateSnapshot> {
        let network = network.into();
        let genesis = self.genesis_manifest(network.clone())?;
        // Take the state read guard first and keep it for the whole export:
        // a concurrent finalize must not advance checkpoint metadata between
        // reading the checkpoint and dumping the DB.
        let state = self.state_read();
        ensure!(
            state.overlay.is_empty(),
            "Cannot export snapshot while state has uncommitted changes"
        );
        ensure!(
            state
                .store
                .load_raw(Self::pending_checkpoint_commit_key())
                .context("Failed to read pending checkpoint marker")?
                .is_none(),
            "Cannot export snapshot while a checkpoint commit is pending"
        );
        let checkpoint = self.blockchain_read().latest_checkpoint().clone();
        state.store.flush().context("Failed to flush state before snapshot")?;
        let current_state_root = state.try_compute_state_root()?;
        // Checkpoint zero is no exception: it carries the canonical
        // object-derived root. Both snapshot roots are recorded and validated
        // independently, so a mismatch can never be papered over.
        ensure!(
            checkpoint.state_root == current_state_root,
            "Cannot export snapshot: checkpoint state root does not match committed state (height={}, checkpoint={}, computed={})",
            checkpoint.sequence,
            hex::encode(&checkpoint.state_root),
            hex::encode(&current_state_root)
        );
        let entries = state
            .store
            .logical_entries()
            .context("Failed to read state entries for snapshot")?
            .into_iter()
            .map(|(key, value)| SnapshotEntry { key: hex::encode(key), value: hex::encode(value) })
            .collect::<Vec<_>>();
        let snapshot = StateSnapshot {
            format_version: STATE_SNAPSHOT_FORMAT_VERSION,
            network,
            genesis,
            checkpoint_height: checkpoint.sequence,
            checkpoint_hash: hex::encode(checkpoint.hash()?),
            checkpoint_state_root: hex::encode(&checkpoint.state_root),
            state_root: hex::encode(current_state_root),
            entries_hash: Self::snapshot_entries_hash(&entries)?,
            entries,
        };
        write_bcs_atomically(path, &snapshot)
            .with_context(|| format!("Failed to write state snapshot {}", path.display()))?;
        Ok(snapshot)
    }

    pub fn read_state_snapshot(path: &std::path::Path) -> Result<StateSnapshot> {
        read_bcs_file(path).with_context(|| format!("Invalid state snapshot {}", path.display()))
    }

    pub fn import_state_snapshot(
        snapshot_path: &std::path::Path,
        target_dir: &std::path::Path,
        network: &str,
        expected_checkpoint_hash: &str,
    ) -> Result<StateSnapshot> {
        Self::import_state_snapshot_inner(
            snapshot_path,
            target_dir,
            network,
            Some(expected_checkpoint_hash),
        )
    }

    /// Import a snapshot whose transport authenticity was already established
    /// by an authenticated container (for example validator backup AEAD) or a
    /// local trusted workflow. Public snapshot import must use
    /// `import_state_snapshot` and pin the checkpoint hash out of band.
    pub fn import_trusted_state_snapshot(
        snapshot_path: &std::path::Path,
        target_dir: &std::path::Path,
        network: &str,
    ) -> Result<StateSnapshot> {
        Self::import_state_snapshot_inner(snapshot_path, target_dir, network, None)
    }

    pub(super) fn import_state_snapshot_inner(
        snapshot_path: &std::path::Path,
        target_dir: &std::path::Path,
        network: &str,
        expected_checkpoint_hash: Option<&str>,
    ) -> Result<StateSnapshot> {
        let snapshot = Self::read_state_snapshot(snapshot_path)?;
        ensure!(
            snapshot.format_version == STATE_SNAPSHOT_FORMAT_VERSION,
            "Unsupported state snapshot format: {}",
            snapshot.format_version
        );
        ensure!(
            snapshot.network == network,
            "Snapshot network mismatch: snapshot={}, local={}",
            snapshot.network,
            network
        );
        if let Some(expected) = expected_checkpoint_hash {
            let normalize = |hash: &str| hash.trim().trim_start_matches("0x").to_ascii_lowercase();
            ensure!(
                normalize(&snapshot.checkpoint_hash) == normalize(expected),
                "Snapshot checkpoint hash does not match the externally trusted hash"
            );
        }
        let verifier = Self::new_in_memory()?;
        verifier.validate_genesis_manifest(&snapshot.genesis, network)?;
        ensure!(
            snapshot.entries_hash == Self::snapshot_entries_hash(&snapshot.entries)?,
            "State snapshot entries hash mismatch"
        );
        let checkpoint_state_root = hex::decode(&snapshot.checkpoint_state_root)
            .with_context(|| "Invalid checkpoint state root in snapshot")?;
        let state_root =
            hex::decode(&snapshot.state_root).with_context(|| "Invalid state root in snapshot")?;
        // Every committed checkpoint, including genesis, must pin the same
        // canonical root in both fields. Each field is additionally checked
        // below against the imported checkpoint and imported state.
        ensure!(checkpoint_state_root == state_root, "Snapshot root metadata is inconsistent");

        let mut updates = Vec::with_capacity(snapshot.entries.len());
        for entry in &snapshot.entries {
            let key = hex::decode(&entry.key)
                .with_context(|| format!("Invalid snapshot key {}", entry.key))?;
            let value = hex::decode(&entry.value)
                .with_context(|| format!("Invalid snapshot value for key {}", entry.key))?;
            updates.push((key, value));
        }
        let store = PersistentStore::open_with_path(Some(target_dir.to_path_buf()))?;
        ensure!(
            store.logical_entries()?.is_empty(),
            "Refusing to import snapshot into a non-empty data directory"
        );
        store.apply_raw_changes(&updates, &[])?;
        drop(store);

        let verify_import = || -> Result<()> {
            let imported =
                Self::new_dir(target_dir.to_str().context("Invalid target data directory")?)?;
            let chain = imported.blockchain_read();
            let checkpoint = chain.latest_checkpoint();
            ensure!(
                checkpoint.sequence == snapshot.checkpoint_height,
                "Imported snapshot height mismatch"
            );
            // Same normalization as the trusted-hash pin check above: the pin
            // accepts case/`0x` variants, so the post-import check must too.
            let normalize = |hash: &str| hash.trim().trim_start_matches("0x").to_ascii_lowercase();
            ensure!(
                normalize(&hex::encode(checkpoint.hash()?)) == normalize(&snapshot.checkpoint_hash),
                "Imported snapshot checkpoint hash mismatch"
            );
            ensure!(
                checkpoint.state_root == checkpoint_state_root,
                "Imported snapshot checkpoint state root mismatch"
            );
            let imported_state_root = hex::encode(imported.state_read().try_compute_state_root()?);
            ensure!(
                imported_state_root == snapshot.state_root,
                "Imported snapshot state root mismatch: snapshot={}, imported={}",
                snapshot.state_root,
                imported_state_root
            );
            Ok(())
        };
        if let Err(error) = verify_import() {
            // Roll the target back to its verified-empty precondition so a
            // failed import can be retried without manually wiping the
            // directory. The directory was proven empty before any writes
            // above, so everything present was written by this attempt.
            // Surface a failed rollback instead of hiding it: a non-empty
            // leftover directory makes every retry refuse.
            let rollback = (|| -> Result<()> {
                let store = PersistentStore::open_with_path(Some(target_dir.to_path_buf()))?;
                for (key, _) in store.logical_entries()? {
                    store.delete(&key)?;
                }
                store.flush()?;
                Ok(())
            })();
            if let Err(rollback_error) = rollback {
                return Err(error.context(format!(
                    "additionally, rolling back the partially imported snapshot failed: {rollback_error:#}"
                )));
            }
            return Err(error);
        }
        Ok(snapshot)
    }

    /// Returns the genesis manifest describing the network identity and protocol.
    pub fn genesis_manifest(&self, network: impl Into<String>) -> Result<GenesisManifest> {
        let genesis = self.get_block(0).context("Genesis checkpoint is missing")?;
        Ok(GenesisManifest {
            format_version: GENESIS_MANIFEST_FORMAT_VERSION,
            network: network.into(),
            protocol_version: env!("CARGO_PKG_VERSION").to_string(),
            state_schema_version: STATE_SCHEMA_VERSION.to_string(),
            genesis_checkpoint_hash: genesis.hash,
            genesis_state_root: genesis.state_root,
            genesis_timestamp_ms: genesis.timestamp,
        })
    }

    /// Adopt the manifest-pinned genesis timestamp on a fresh chain
    /// (see `Blockchain::pin_genesis_timestamp`). Returns whether applied.
    pub fn pin_genesis_timestamp(&self, timestamp_ms: u64) -> bool {
        self.blockchain_write().pin_genesis_timestamp(timestamp_ms)
    }

    /// Validates a genesis manifest against the local chain's genesis checkpoint.
    pub fn validate_genesis_manifest(
        &self,
        manifest: &GenesisManifest,
        network: &str,
    ) -> Result<()> {
        ensure!(
            manifest.format_version == GENESIS_MANIFEST_FORMAT_VERSION,
            "Unsupported genesis manifest format: {}",
            manifest.format_version
        );
        ensure!(
            manifest.network == network,
            "Genesis network mismatch: manifest={}, local={}",
            manifest.network,
            network
        );
        ensure!(
            compatible_protocol_version(&manifest.protocol_version, env!("CARGO_PKG_VERSION")),
            "Genesis protocol version incompatible: manifest={}, local={}",
            manifest.protocol_version,
            env!("CARGO_PKG_VERSION")
        );
        ensure!(
            manifest.state_schema_version == STATE_SCHEMA_VERSION,
            "Genesis state schema mismatch: manifest={}, local={}",
            manifest.state_schema_version,
            STATE_SCHEMA_VERSION
        );
        let local = self.genesis_manifest(network)?;
        ensure!(
            manifest.genesis_checkpoint_hash == local.genesis_checkpoint_hash,
            "Genesis checkpoint hash mismatch: manifest={}, local={}",
            manifest.genesis_checkpoint_hash,
            local.genesis_checkpoint_hash
        );
        ensure!(
            manifest.genesis_state_root == local.genesis_state_root,
            "Genesis state root mismatch: manifest={}, local={}",
            manifest.genesis_state_root,
            local.genesis_state_root
        );
        // A pinned genesis timestamp describes when this network's
        // genesis was created. On an existing chain (height > 0) it must
        // match the recorded genesis anchor. On a fresh chain (height 0)
        // the local genesis still carries the placeholder timestamp and
        // the pinned value is adopted right after validation
        // (`pin_genesis_timestamp`), so it is not compared here.
        if manifest.genesis_timestamp_ms != 0
            && self.get_stats().height > 0
            && local.genesis_timestamp_ms != 0
        {
            ensure!(
                manifest.genesis_timestamp_ms == local.genesis_timestamp_ms,
                "Genesis timestamp mismatch: manifest={}, local={}",
                manifest.genesis_timestamp_ms,
                local.genesis_timestamp_ms
            );
        }
        Ok(())
    }

    /// Writes the genesis manifest to a JSON file. The manifest is an
    /// external, human-inspectable artifact shared with the `genesis`
    /// crate tooling, so it stays JSON while all internal formats are BCS.
    pub fn write_genesis_manifest(
        &self,
        path: &std::path::Path,
        network: impl Into<String>,
    ) -> Result<()> {
        let manifest = self.genesis_manifest(network)?;
        let bytes =
            serde_json::to_vec_pretty(&manifest).context("Failed to encode genesis manifest")?;
        write_file_atomically(path, &bytes)
            .with_context(|| format!("Failed to write genesis manifest {}", path.display()))?;
        Ok(())
    }

    /// Reads and parses a genesis manifest from a JSON file.
    pub fn read_genesis_manifest(path: &std::path::Path) -> Result<GenesisManifest> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("Failed to read genesis manifest {}", path.display()))?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("Invalid genesis manifest {}", path.display()))
    }

    pub(super) fn prefixed_sequence_key(prefix: &str, sequence: u64) -> Vec<u8> {
        format!("{prefix}/{sequence:020}").into_bytes()
    }

    pub(super) fn checkpoint_transactions_key(sequence: u64) -> Vec<u8> {
        Self::prefixed_sequence_key(CHECKPOINT_TRANSACTIONS_KEY_PREFIX, sequence)
    }

    pub(super) fn pruned_checkpoint_hash_key(sequence: u64) -> Vec<u8> {
        Self::prefixed_sequence_key(
            kanari_types::protocol::PRUNED_CHECKPOINT_HASH_KEY_PREFIX,
            sequence,
        )
    }

    pub(super) fn checkpoint_metadata_key(sequence: u64) -> Vec<u8> {
        Self::prefixed_sequence_key(CHECKPOINT_METADATA_KEY_PREFIX, sequence)
    }
}
