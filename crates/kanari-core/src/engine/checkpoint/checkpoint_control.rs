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
use kanari_types::epoch_state::{EpochCommittee, committee_for_epoch};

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
        let epoch = self.blockchain_read().epoch();
        let authority_count = self.effective_committee(epoch).0.len();
        Self::multi_authority_requirement(
            authority_count,
            Self::env_flag_enabled("KANARI_REQUIRE_MULTI_AUTHORITY"),
        )?;
        if !self.locally_produces_at_epoch(epoch) {
            // Rotated out of the committee for this epoch: sync-only.
            return Ok(CheckpointProductionInfo {
                vertex_id: "not-in-committee".to_string(),
                round: 0,
                tx_count: 0,
                executed: 0,
                failed: 0,
                events: Vec::new(),
                checkpoint: None,
                vertex: None,
            });
        }
        if authority_count <= 1 {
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
        if !self.locally_produces_at_epoch(self.blockchain_read().epoch()) {
            return Ok(CheckpointProductionInfo {
                vertex_id: "not-in-committee".to_string(),
                round: 0,
                tx_count: 0,
                executed: 0,
                failed: 0,
                events: Vec::new(),
                checkpoint: None,
                vertex: None,
            });
        }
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
            // Wall-clock milliseconds (monotonic via the `latest + 1`
            // floor), matching the DAG path's block timestamps. Epoch
            // derivation reads checkpoint timestamps, so synthetic
            // sequence-like timestamps would freeze the epoch at genesis;
            // committed checkpoints persist this value, keeping
            // re-execution deterministic.
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            (
                chain.latest_checkpoint().sequence.saturating_add(1),
                chain.latest_checkpoint().hash()?,
                now_ms.max(chain.latest_checkpoint().timestamp.saturating_add(1)),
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
            epoch_committees: self.epoch_committees.clone(),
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
        let epoch = self.blockchain_read().epoch();
        self.effective_committee(epoch).0.iter().any(|a| a == &normalized)
            || self.authority_id == normalized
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

    /// Install the epoch committee schedule: roster per epoch (identities
    /// and public keys only, never secrets). Rosters must be strictly
    /// increasing by epoch; the effective roster for an epoch is the
    /// last one at or before it. An empty schedule (default) keeps the
    /// configured authority fields effective for every epoch.
    pub fn set_epoch_committees(&mut self, schedule: Vec<EpochCommittee>) -> Result<()> {
        let mut normalized = Vec::with_capacity(schedule.len());
        let mut previous_epoch: Option<u64> = None;
        for mut roster in schedule {
            roster.authorities =
                roster.authorities.into_iter().map(normalize_consensus_authority_id).collect();
            roster.public_keys = roster
                .public_keys
                .into_iter()
                .map(|(authority, key)| (normalize_consensus_authority_id(authority), key))
                .collect();
            roster.validate()?;
            if let Some(previous) = previous_epoch {
                ensure!(
                    roster.epoch > previous,
                    "epoch committee schedule must be strictly increasing by epoch"
                );
            }
            previous_epoch = Some(roster.epoch);
            normalized.push(roster);
        }
        match self.epoch_committees.write() {
            Ok(mut guard) => *guard = normalized,
            Err(poisoned) => {
                log::error!("Epoch committee lock poisoned in set_epoch_committees, recovering...");
                *poisoned.into_inner() = normalized;
            }
        }
        self.clear_dag_engine_cache();
        Ok(())
    }

    /// Scheduled roster in effect at `epoch`, if a schedule is installed.
    pub(super) fn scheduled_committee(&self, epoch: u64) -> Option<EpochCommittee> {
        let guard = match self.epoch_committees.read() {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::error!("Epoch committee lock poisoned in scheduled_committee, recovering...");
                poisoned.into_inner()
            }
        };
        committee_for_epoch(&guard, epoch).cloned()
    }

    /// Whether an epoch committee schedule is installed.
    #[must_use]
    pub fn epoch_committees_active(&self) -> bool {
        match self.epoch_committees.read() {
            Ok(guard) => !guard.is_empty(),
            Err(poisoned) => !poisoned.into_inner().is_empty(),
        }
    }

    /// Effective `(authorities, public_keys)` for `epoch`: the scheduled
    /// roster when a schedule covers it, else the configured fields.
    pub(crate) fn effective_committee(
        &self,
        epoch: u64,
    ) -> (Vec<String>, BTreeMap<String, Vec<u8>>) {
        match self.scheduled_committee(epoch) {
            Some(roster) => (roster.authorities, roster.public_keys),
            None => (self.authorities.clone(), self.consensus_public_keys.clone()),
        }
    }

    /// Whether this node may produce checkpoints under the committee in
    /// effect at `epoch` (always true without a schedule).
    pub(super) fn locally_produces_at_epoch(&self, epoch: u64) -> bool {
        match self.scheduled_committee(epoch) {
            Some(roster) => roster.authorities.iter().any(|a| a == &self.authority_id),
            None => true,
        }
    }

    fn clear_dag_engine_cache(&self) {
        match self.dag_engine.write() {
            Ok(mut guard) => *guard = None,
            Err(poisoned) => {
                log::error!("DAG engine lock poisoned while clearing cache, recovering...");
                *poisoned.into_inner() = None;
            }
        }
    }

    /// Epoch-boundary committee rotation, called after a checkpoint
    /// commit advanced the stored epoch. When the scheduled roster for
    /// the new epoch differs from the previous epoch's roster, the
    /// cached DAG instance is dropped so the next production rebuilds
    /// consensus for the new committee (fresh epoch-tagged WAL; the
    /// committed boundary checkpoint is the reconfiguration point).
    /// A node whose identity is not in the new roster stops producing
    /// and only syncs applied checkpoints.
    pub(crate) fn rotate_committee_if_scheduled(&self, previous_epoch: u64, new_epoch: u64) {
        let (Some(previous), Some(next)) =
            (self.scheduled_committee(previous_epoch), self.scheduled_committee(new_epoch))
        else {
            return;
        };
        if previous.authorities == next.authorities && previous.public_keys == next.public_keys {
            return;
        }
        tracing::info!(
            previous_epoch,
            new_epoch,
            authorities = ?next.authorities,
            local_authority = %self.authority_id,
            local_in_committee = next.authorities.iter().any(|a| a == &self.authority_id),
            "Epoch committee rotation: rebuilding DAG consensus for the new epoch roster"
        );
        self.clear_dag_engine_cache();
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
