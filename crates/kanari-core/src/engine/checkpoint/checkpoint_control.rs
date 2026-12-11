// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Checkpoint control and DAG consensus logic for the blockchain engine.
//! This module contains the logic for producing checkpoints, verifying state roots, and managing DAG consensus.
//! It is used by the blockchain engine to coordinate checkpoint production and validation across authorities in the network.
use super::{
    AccountAddress, Arc, BTreeMap, ChangeSet, Checkpoint, CheckpointInfo, CheckpointProductionInfo,
    Context, DagProductionPolicy, DagVertex, Ordering, Result, RwLock, SignedTransaction, ensure,
    normalize_consensus_authority_id,
};

impl super::BlockchainEngine {
    /// Verifies whether a computed state root matches the checkpoint's root.
    pub(crate) fn checkpoint_root_matches(
        &self,
        checkpoint_sequence: u64,
        computed_root: &[u8],
        checkpoint_root: &[u8],
    ) -> Result<bool> {
        if computed_root == checkpoint_root {
            return Ok(true);
        }

        if Self::strict_checkpoint_roots_required() {
            anyhow::bail!(
                "Checkpoint #{checkpoint_sequence} state root mismatch: strict verification failed"
            );
        }

        Ok(false)
    }

    pub(super) fn apply_gas_and_sequence(
        &self,
        changeset: &mut ChangeSet,
        _sender: AccountAddress,
        gas_cost: u64,
        gas_used: u64,
        gas_coin: &str,
        tx_hash: &[u8],
    ) -> Result<()> {
        // Every fee is a real DAO-owned `Coin<T>` object. The state layer only
        // reads that object to debit the declared gas coin; there is no fee
        // amount, recipient or settlement-coin metadata on the changeset.
        if gas_cost > 0 {
            let dao_addr = self.genesis_addresses.dao();
            changeset.add_gas_fee_coin_object(dao_addr, gas_coin, gas_cost, tx_hash);
        }
        changeset.set_gas_used(gas_used);
        Ok(())
    }

    /// Multi-authority requirement gate (pure predicate for testability):
    /// with `required` set, checkpoint production refuses to run under a
    /// single-authority configuration.
    pub(crate) fn multi_authority_requirement(
        authority_count: usize,
        required: bool,
    ) -> Result<()> {
        if required && authority_count < 2 {
            anyhow::bail!(
                "KANARI_REQUIRE_MULTI_AUTHORITY=1 requires multiple configured authorities (found {authority_count}); configure authorities and consensus signing keys, or unset the flag for single-node devnet operation"
            );
        }
        Ok(())
    }

    /// Produces a checkpoint, using the fast path when only owned objects are involved.
    pub fn produce_checkpoint(&self) -> Result<CheckpointProductionInfo> {
        Self::multi_authority_requirement(
            self.authorities.len(),
            Self::env_flag_enabled("KANARI_REQUIRE_MULTI_AUTHORITY"),
        )?;
        if self.authorities.len() <= 1 {
            let started_at = std::time::Instant::now();
            let transactions = self.pending_owned_fast_path_transactions_snapshot();
            let selected_at = std::time::Instant::now();
            if !transactions.is_empty() {
                return self.produce_owned_fast_checkpoint_from_selection(
                    transactions,
                    started_at,
                    selected_at,
                );
            }
        }
        let dag_engine = self.dag_engine_instance()?;
        dag_engine.produce_vertex()
    }

    /// Produces a checkpoint using the owned-only fast path without DAG consensus.
    pub fn produce_owned_fast_checkpoint(&self) -> Result<CheckpointProductionInfo> {
        let started_at = std::time::Instant::now();
        let transactions = self.pending_owned_fast_path_transactions_snapshot();
        let selected_at = std::time::Instant::now();
        self.produce_owned_fast_checkpoint_from_selection(transactions, started_at, selected_at)
    }

    pub(super) fn produce_owned_fast_checkpoint_from_selection(
        &self,
        transactions: Vec<SignedTransaction>,
        started_at: std::time::Instant,
        selected_at: std::time::Instant,
    ) -> Result<CheckpointProductionInfo> {
        let profile = Self::env_flag_enabled("KANARI_OWNED_FASTPATH_PROFILE");
        if transactions.is_empty() {
            return Ok(CheckpointProductionInfo {
                vertex_id: "owned-fastpath-empty".to_string(),
                round: 0,
                tx_count: 0,
                executed: 0,
                failed: 0,
                events: Vec::new(),
                checkpoint: None,
                vertex: None,
            });
        }

        let (sequence, prev_hash, timestamp) = {
            let chain = self.blockchain_read();
            (
                chain.latest_checkpoint().sequence.saturating_add(1),
                chain.latest_checkpoint().hash()?,
                chain
                    .latest_checkpoint()
                    .timestamp
                    .saturating_add(1)
                    .max(chain.height().saturating_add(1)),
            )
        };
        // Start with an empty transaction list and hand the selected owned txs
        // directly to prepare. This avoids cloning every SignedTransaction just
        // to read them back out of the checkpoint after execution.
        let mut checkpoint =
            Checkpoint::new(sequence, Vec::new(), Vec::new(), Vec::new(), timestamp, prev_hash);
        let prepared = self
            .prepare_conflict_free_checkpoint_state_with_transactions(&checkpoint, transactions)?;
        let prepared_at = std::time::Instant::now();
        checkpoint.state_root = prepared.state_root;
        checkpoint.transaction_effects = prepared.effects.into();
        // Align checkpoint.transactions with executed subset so index-based
        // lookups in queries.rs always return the matching effect. Already-
        // committed transactions are skipped during execution and have no
        // effect entry, so keeping the full list would shift indices.
        let requires_runtime_side_effect_persistence =
            Self::requires_runtime_side_effect_persistence(&prepared.transactions);
        checkpoint.transactions = prepared.transactions.into();
        let aggregated_at = std::time::Instant::now();

        let executed = checkpoint
            .transaction_effects
            .iter()
            .filter(|effects| effects.status == "success")
            .count();
        let failed = checkpoint.transaction_effects.len().saturating_sub(executed);
        let tx_count = checkpoint.transactions.len();
        let checkpoint_info = CheckpointInfo {
            sequence: checkpoint.sequence,
            vertex_count: checkpoint.vertices.len(),
            tx_count,
        };

        // Owned-fastpath prepare already executed conflict-free txs with
        // cached supply validation inside the executor. Skip the redundant full
        // canonical supply scan at finalize by default; periodic strict audits
        // still run via maybe_audit_owned_fastpath_checkpoint.
        let strict_finalize = Self::env_flag_enabled("KANARI_OWNED_FASTPATH_STRICT_FINALIZE");
        self.apply_prepared_checkpoint(
            checkpoint,
            prepared.state,
            prepared.smt_changes,
            requires_runtime_side_effect_persistence,
            strict_finalize,
        )?;
        self.maybe_audit_owned_fastpath_checkpoint(checkpoint_info.sequence)?;
        let applied_at = std::time::Instant::now();
        if profile {
            eprintln!(
                "owned-fastpath profile: txs={} select={:.6}s prepare={:.6}s aggregate={:.6}s apply={:.6}s total={:.6}s",
                tx_count,
                selected_at.duration_since(started_at).as_secs_f64(),
                prepared_at.duration_since(selected_at).as_secs_f64(),
                aggregated_at.duration_since(prepared_at).as_secs_f64(),
                applied_at.duration_since(aggregated_at).as_secs_f64(),
                applied_at.duration_since(started_at).as_secs_f64(),
            );
        }

        Ok(CheckpointProductionInfo {
            vertex_id: format!("owned-fastpath:{}", checkpoint_info.sequence),
            round: checkpoint_info.sequence,
            tx_count,
            executed,
            failed,
            events: Vec::new(),
            checkpoint: Some(checkpoint_info),
            vertex: None,
        })
    }

    pub(super) fn maybe_audit_owned_fastpath_checkpoint(&self, sequence: u64) -> Result<()> {
        let Some(interval) = Self::owned_fastpath_audit_interval() else {
            return Ok(());
        };
        if !sequence.is_multiple_of(interval) {
            return Ok(());
        }

        // Read chain metadata first so the two locks are never nested.
        let expected_root = {
            let chain = self.blockchain_read();
            chain.latest_checkpoint().state_root.clone()
        };
        let state = self.state_read();
        state
            .validate_no_lost_tokens()
            .context("Owned-fastpath periodic strict supply audit failed")?;
        if Self::owned_fastpath_smt_audit_enabled() {
            // DB-backed SMT nodes are no longer part of the hot path. Audit the
            // same safety property directly: the committed state must still
            // reproduce the canonical root recorded by the latest checkpoint.
            let computed_root = state
                .try_compute_state_root()
                .context("Owned-fastpath periodic canonical state-root audit failed")?;
            ensure!(
                computed_root == expected_root,
                "Owned-fastpath periodic state-root mismatch: computed={} checkpoint={}",
                hex::encode(&computed_root),
                hex::encode(&expected_root)
            );
        }
        Ok(())
    }

    /// Returns the current DAG production policy for this authority.
    pub fn dag_production_policy(&self) -> Result<DagProductionPolicy> {
        let dag_engine = self.dag_engine_instance()?;
        Ok(dag_engine.production_policy())
    }

    /// Returns the latest DAG vertices produced by this authority.
    pub fn latest_own_dag_vertices(&self, limit: usize) -> Result<Vec<DagVertex>> {
        self.dag_engine_instance()?.latest_own_vertices(limit)
    }

    /// Returns DAG vertices up to a target round for synchronization.
    pub fn dag_vertices_through_round_for_sync(
        &self,
        target_round: u64,
        limit: usize,
    ) -> Result<Vec<DagVertex>> {
        self.dag_engine_instance()?.vertices_through_round_for_sync(target_round, limit)
    }

    /// Returns missing parent round numbers for the given vertices during sync.
    pub fn dag_missing_parent_rounds_for_sync(&self, vertices: &[DagVertex]) -> Result<Vec<u64>> {
        Ok(self.dag_engine_instance()?.missing_parent_rounds_for_sync(vertices))
    }

    /// Returns DAG vertices matching the given checkpoint vertex IDs for sync.
    pub fn dag_vertices_for_checkpoint_sync(
        &self,
        checkpoint_vertices: &[[u8; 32]],
        limit: usize,
    ) -> Result<Vec<DagVertex>> {
        self.dag_engine_instance()?.checkpoint_vertices_for_sync(checkpoint_vertices, limit)
    }

    /// Adds a vertex received from the network to the DAG engine.
    pub fn add_network_dag_vertex(&self, vertex: DagVertex) -> Result<()> {
        self.dag_engine_instance()?.add_network_vertex(vertex)
    }

    pub(super) fn clone_for_dag(&self) -> Self {
        Self {
            blockchain: self.blockchain.clone(),
            state: self.state.clone(),
            mempool: self.mempool.clone(),
            invalid_pending_drop_count: self.invalid_pending_drop_count.clone(),
            persistent_store: self.persistent_store.clone(),
            genesis_addresses: self.genesis_addresses,
            runtime_pool: self.runtime_pool.clone(),
            proof_cache: self.proof_cache.clone(),
            dag_engine: Arc::new(RwLock::new(None)),
            authority_id: self.authority_id.clone(),
            authorities: self.authorities.clone(),
            consensus_signing_key: self.consensus_signing_key.clone(),
            consensus_public_keys: self.consensus_public_keys.clone(),
            observed_network_height: self.observed_network_height.clone(),
        }
    }

    /// Configures the authority ID and full validator set for DAG consensus.
    pub fn set_authorities(&mut self, authority_id: String, authorities: Vec<String>) {
        self.authority_id = normalize_consensus_authority_id(authority_id);
        self.authorities = authorities.into_iter().map(normalize_consensus_authority_id).collect();
        self.consensus_signing_key = None;
        self.consensus_public_keys.clear();
        match self.dag_engine.write() {
            Ok(mut guard) => *guard = None,
            Err(poisoned) => {
                log::error!("DAG engine lock poisoned in set_authorities, recovering...");
                *poisoned.into_inner() = None;
            }
        }
    }

    /// Returns this node's consensus authority ID.
    #[must_use]
    pub fn authority_id(&self) -> &str {
        &self.authority_id
    }

    /// Returns the list of all authority IDs in the network.
    #[must_use]
    pub fn authorities(&self) -> &[String] {
        &self.authorities
    }

    /// Returns true when the given consensus authority ID is part of the known validator set.
    #[must_use]
    pub fn is_validator_authority(&self, authority_id: &str) -> bool {
        let normalized = normalize_consensus_authority_id(authority_id);
        self.authorities.iter().any(|a| a == &normalized) || self.authority_id == normalized
    }

    /// Configures the consensus signing key and authority public keys.
    pub fn set_consensus_signing_key(
        &mut self,
        local_signing_key: ed25519_dalek::SigningKey,
        authority_public_keys: BTreeMap<String, Vec<u8>>,
    ) -> Result<()> {
        let authority_public_keys: BTreeMap<String, Vec<u8>> = authority_public_keys
            .into_iter()
            .map(|(authority, key)| (normalize_consensus_authority_id(authority), key))
            .collect();
        let local_public_key = local_signing_key.verifying_key().to_bytes().to_vec();
        let expected_public_key =
            authority_public_keys.get(&self.authority_id).ok_or_else(|| {
                anyhow::anyhow!(
                    "Missing consensus public key for local authority {}",
                    self.authority_id
                )
            })?;
        if *expected_public_key != local_public_key {
            anyhow::bail!("Consensus signing key does not match local authority public key");
        }
        for authority in &self.authorities {
            let key = authority_public_keys.get(authority).ok_or_else(|| {
                anyhow::anyhow!("Missing consensus public key for authority {authority}")
            })?;
            let key_bytes: [u8; 32] = key.as_slice().try_into().map_err(|_| {
                anyhow::anyhow!("Invalid consensus public key length for {authority}")
            })?;
            ed25519_dalek::VerifyingKey::from_bytes(&key_bytes).map_err(|e| {
                anyhow::anyhow!("Invalid consensus public key for {authority}: {e}")
            })?;
        }

        self.consensus_signing_key = Some(local_signing_key);
        self.consensus_public_keys = authority_public_keys;
        match self.dag_engine.write() {
            Ok(mut guard) => *guard = None,
            Err(poisoned) => {
                log::error!("DAG engine lock poisoned while replacing consensus key");
                *poisoned.into_inner() = None;
            }
        }

        Ok(())
    }

    /// Exports consensus metrics in Prometheus text format.
    pub fn export_consensus_metrics_prometheus(&self) -> Result<String> {
        let invalid_pending_drop_count = self.invalid_pending_drop_count.load(Ordering::Relaxed);
        let dag_engine_guard = match self.dag_engine.read() {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::error!("DAG engine lock poisoned in export_consensus_metrics_prometheus");
                poisoned.into_inner()
            }
        };

        if let Some(dag_engine) = dag_engine_guard.as_ref() {
            return Ok(format!(
                "{}# HELP dropped_invalid_pending_tx_total Total invalid pending transactions dropped after deterministic execution failure\n\
                 # TYPE dropped_invalid_pending_tx_total counter\n\
                 dropped_invalid_pending_tx_total {}\n",
                dag_engine.metrics_prometheus(),
                invalid_pending_drop_count,
            ));
        }

        Ok(format!(
            "# HELP dropped_invalid_pending_tx_total Total invalid pending transactions dropped after deterministic execution failure\n\
             # TYPE dropped_invalid_pending_tx_total counter\n\
             dropped_invalid_pending_tx_total {invalid_pending_drop_count}\n",
        ))
    }

    /// Records the count of invalid pending transactions that were dropped.
    pub(crate) fn record_invalid_pending_drop(&self, removed: usize) {
        self.invalid_pending_drop_count.fetch_add(removed as u64, Ordering::Relaxed);
    }
}
