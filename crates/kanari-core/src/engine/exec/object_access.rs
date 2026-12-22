// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Object access validation and change-set annotation for the blockchain engine.
//! This module provides functionality for validating object access during transaction execution and annotating change-sets with object effects.
//! It ensures that transactions adhere to the expected ownership and versioning rules for objects in the blockchain state, preventing unauthorized modifications and maintaining consistency.
//! The module also handles the generation of object change records, which capture the effects of transactions on the state of objects, including creation, mutation, transfer, and deletion events.
//! All of these features are critical for maintaining the integrity and correctness of the blockchain engine's state during transaction processing.\
//! Provides helpers for validating object access, annotating change-sets with object effects, and collecting transaction effects for testing purposes.
//! It also includes functionality for resolving shared inputs at execution time and ensuring that transactions comply with the expected ownership and versioning rules for objects in the blockchain state.
#[cfg(test)]
use super::Context;
use super::{Arc, DagEngine, KanariUnwrapExt, Result};
#[cfg(test)]
use kanari_types::transaction::{SignedTransaction, TransactionEffects};
#[cfg(test)]
#[cfg(test)]
use std::sync::RwLock;

impl super::BlockchainEngine {
    /// Executes transactions and collects their effects for testing.
    #[cfg(test)]
    pub(crate) fn collect_transaction_effects_strict(
        &self,
        transactions: &[SignedTransaction],
        timestamp: Option<u64>,
        allow_stale_object_versions: bool,
    ) -> Result<Vec<TransactionEffects>> {
        if transactions.is_empty() {
            return Ok(Vec::new());
        }

        let state_snapshot = self.state_read().clone();
        state_snapshot
            .validate_no_lost_tokens()
            .context("Supply invariant check failed before effect collection")?;
        let state_arc = Arc::new(RwLock::new(state_snapshot));

        if let Some(ts) = timestamp {
            self.apply_system_prologue_to_state(&state_arc, ts, false)?;
        }

        let mut effects = Vec::with_capacity(transactions.len());
        for signed_tx in transactions {
            let changeset = match self.execute_transaction_with_runtime_internal(
                &signed_tx.transaction,
                signed_tx.transaction_hash(),
                &self.runtime_pool[0],
                &state_arc,
                false,
                timestamp,
                false,
            ) {
                Ok(changeset) => changeset,
                Err(error)
                    if allow_stale_object_versions
                        && error.to_string().contains("Object version mismatch") =>
                {
                    effects.push(TransactionEffects {
                        status: "failed".to_string(),
                        gas_used: 0,
                        gas_payment: signed_tx.transaction.gas_payment(),
                        input_objects: signed_tx
                            .transaction
                            .object_inputs()
                            .into_iter()
                            .map(|input| input.object_ref)
                            .collect(),
                        shared_inputs: Vec::new(),
                        immutable_inputs: Vec::new(),
                        gas_object_refs: signed_tx
                            .transaction
                            .gas_payment()
                            .map(|payment| payment.payment_objects)
                            .unwrap_or_default(),
                        object_changes: Vec::new(),
                        created: Vec::new(),
                        mutated: Vec::new(),
                        deleted: Vec::new(),
                        transferred: Vec::new(),
                        causal_edges: Vec::new(),
                        error_message: Some(error.to_string()),
                        events: Vec::new(),
                    });
                    continue;
                }
                Err(error) => return Err(error),
            };
            effects.push(changeset.effects(signed_tx.transaction.gas_payment()));

            let mut state_write = state_arc.write().invariant("lock poisoned");
            state_write.apply_changeset(&changeset)?;
        }

        Ok(effects)
    }

    pub(super) fn dag_engine_instance(&self) -> Result<DagEngine> {
        let mut dag_engine_guard =
            self.dag_engine.write().invariant("DAG engine lock poisoned while initializing");
        let current_epoch = self.blockchain_read().epoch();
        // A committee rotation detected by an inner DAG clone publishes the
        // new epoch here: drop the cached instance so it rebuilds with the new
        // roster. Only safe with an epoch-tagged WAL (a fresh directory per
        // epoch), which is exactly when rotation can happen.
        if dag_engine_guard.is_some()
            && self.epoch_committees_active()
            && self.dag_engine_epoch.load(std::sync::atomic::Ordering::Acquire) != current_epoch
        {
            *dag_engine_guard = None;
        }
        if dag_engine_guard.is_none() {
            let signing_key = self.consensus_signing_key.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "DAG consensus requires an explicit signing key. Call set_consensus_signing_key() before producing or syncing DAG vertices."
                )
            })?;
            let epoch = current_epoch;
            self.dag_engine_epoch.store(epoch, std::sync::atomic::Ordering::Release);
            let (authorities, public_keys) = self.effective_committee(epoch);
            let wal_epoch_tagged = self.epoch_committees_active();
            if wal_epoch_tagged && !authorities.iter().any(|a| a == &self.authority_id) {
                anyhow::bail!(
                    "Local authority {} is not in the epoch-{epoch} committee; checkpoint-sync only",
                    self.authority_id
                );
            }
            let engine = DagEngine::new_secure(
                Arc::new(self.clone_for_dag()),
                self.authority_id.clone(),
                authorities,
                signing_key,
                public_keys,
                epoch,
                wal_epoch_tagged,
            )?;
            *dag_engine_guard = Some(engine);
        }

        dag_engine_guard.as_ref().cloned().require("Failed to initialize DAG engine")
    }
}
