// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Transaction execution with runtime and state overlay support for the blockchain engine.
//! This module provides functionality for executing transactions using a specified runtime and an optional state overlay.
//! It includes functions for executing transactions with runtime context, handling gas metering, validating transaction object access, and applying the resulting changesets to the blockchain state.
//! The module also supports executing transactions with an overlay of state changes, allowing for temporary modifications to the blockchain state during execution.
//!
//! The execution process ensures that transactions are processed correctly, with proper gas accounting and validation of object access, while maintaining the integrity and consistency of the blockchain state.
use super::{
    Arc, ChangeSet, Context, KanariAddress, Result, RwLock, StateManager, Transaction, ensure,
};
use kanari_types::error::KanariUnwrapExt;

impl super::BlockchainEngine {
    pub(super) fn execute_transaction_with_runtime(
        &self,
        tx: &Transaction,
        runtime: &kanari_adapter::move_runtime::MoveRuntime,
        state_arc: &Arc<RwLock<StateManager>>,
        timestamp: Option<u64>,
    ) -> Result<ChangeSet> {
        let tx_hash = tx.hash();
        self.execute_transaction_with_runtime_internal(
            tx,
            tx_hash.as_slice(),
            runtime,
            state_arc,
            true,
            timestamp,
            false,
        )
    }

    /// Executes a transaction using the provided runtime, returning the resulting changeset.
    pub(crate) fn execute_transaction_with_runtime_internal(
        &self,
        tx: &Transaction,
        tx_hash: &[u8],
        runtime: &kanari_adapter::move_runtime::MoveRuntime,
        state_arc: &Arc<RwLock<StateManager>>,
        _validate_sequence: bool,
        timestamp: Option<u64>,
        persist_runtime_state: bool,
    ) -> Result<ChangeSet> {
        let state_view = {
            let state = state_arc.read().invariant("state lock poisoned during execution");
            kanari_adapter::overlay_view((!state.overlay.is_empty()).then(|| state.overlay.clone()))
        };
        self.execute_transaction_with_runtime_overlay(
            tx,
            tx_hash,
            runtime,
            state_arc,
            _validate_sequence,
            timestamp,
            persist_runtime_state,
            state_view,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_transaction_with_runtime_overlay(
        &self,
        tx: &Transaction,
        tx_hash: &[u8],
        runtime: &kanari_adapter::move_runtime::MoveRuntime,
        state_arc: &Arc<RwLock<StateManager>>,
        _validate_sequence: bool,
        timestamp: Option<u64>,
        persist_runtime_state: bool,
        state_view: Option<kanari_adapter::StateViewRef>,
        ids_created: u64,
    ) -> Result<ChangeSet> {
        // Read the stored epoch once per dispatch and thread it as a
        // pure value into every runtime call below (single calls, PTB
        // synthetics, publish and upgrade alike). The stored value only
        // advances at checkpoint commit, so executions in a checkpoint
        // all observe the previous checkpoint's epoch.
        let epoch = self.blockchain_read().epoch();
        // Consensus-committed txs never pass through mempool admission.
        // Re-check gas shape here so a Byzantine authority cannot submit
        // gas_price=0 (free, unbounded VM work) or an absurd gas limit.
        // The limit bound mirrors mempool admission exactly (audit #1).
        if tx.gas_price() > kanari_types::gas::MAX_GAS_PRICE
            || !kanari_types::gas::gas_price_is_valid(tx.gas_price())
            || tx.gas_limit() > kanari_types::protocol::MAX_TRANSACTION_GAS_LIMIT
        {
            return kanari_adapter::failed_changeset_for_error(
                self.genesis_addresses.dao(),
                tx,
                state_arc,
                &anyhow::anyhow!(
                    "invalid gas parameters: limit={} price={}",
                    tx.gas_limit(),
                    tx.gas_price()
                ),
            );
        }
        if let Transaction::Programmable { commands, .. } = tx {
            let mut changeset = kanari_adapter::execute_programmable_commands(
                runtime,
                tx,
                tx_hash,
                state_arc,
                epoch,
                self.genesis_addresses.dao(),
                timestamp,
                persist_runtime_state,
                state_view,
                commands,
            )?;
            if changeset.success && kanari_adapter::changeset_deletes_gas_coin(tx, &changeset) {
                return kanari_adapter::failed_changeset_for_error(
                    self.genesis_addresses.dao(),
                    tx,
                    state_arc,
                    &anyhow::anyhow!(
                        "gas coin object deleted by execution; refusing to mint an unbacked fee"
                    ),
                );
            }
            // Settle the whole block's gas once, exactly like the single-tx
            // path below: synthetic per-command executions strip their own
            // settlements, so without this the merged changeset would
            // execute free (no fee coin minted, gas coin never debited)
            // despite recording gas_used.
            let _sender_addr = KanariAddress::parse_to_account_address(tx.sender_address())?;
            let gas_coin = kanari_adapter::tx_gas_coin_type(tx);
            let unit_price = kanari_adapter::gas_unit_price_for_coin(tx.gas_price(), &gas_coin);
            let charged_gas_units = changeset.gas_used;
            ensure!(
                charged_gas_units <= tx.gas_limit(),
                "Runtime gas usage {charged_gas_units} exceeds transaction gas limit {}",
                tx.gas_limit()
            );
            let charged_gas_cost = charged_gas_units
                .checked_mul(unit_price)
                .context("Transaction gas cost overflow")?;
            kanari_adapter::apply_gas_settlement(
                self.genesis_addresses.dao(),
                &mut changeset,
                charged_gas_cost,
                charged_gas_units,
                &gas_coin,
                tx_hash,
            )?;
            // Per-command annotations were stripped. Recompute once from the
            // final merged effects so clients never see phantom fee coins or
            // intermediate object versions.
            {
                let state = state_arc.read().unwrap_or_else(|poisoned| poisoned.into_inner());
                kanari_adapter::annotate_changeset_object_effects(&state, &mut changeset)?;
            }
            return Ok(changeset);
        }
        kanari_adapter::execute_transaction_to_changeset(
            runtime,
            tx,
            tx_hash,
            state_arc,
            epoch,
            self.genesis_addresses.dao(),
            timestamp,
            persist_runtime_state,
            state_view,
            ids_created,
        )
    }
}
