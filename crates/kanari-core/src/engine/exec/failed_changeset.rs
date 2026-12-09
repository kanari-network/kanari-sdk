// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Deterministic failed changeset generation for transaction errors in the blockchain engine.
//! This module provides functionality for generating a deterministic failed changeset when a transaction encounters an error during execution.
//! The failed changeset ensures that gas and effects accounting remains consistent, even when execution aborts due to errors.
//! It calculates the appropriate gas cost based on the transaction type and the error encountered, and applies the necessary changes to the blockchain state while marking the transaction as failed.
//! This allows for proper handling of failed transactions and maintains the integrity of the blockchain state.   
use super::{
    Arc, ChangeSet, Context, GAS_COIN, GasOperation, KanariAddress, Result, RwLock, StateManager,
    Transaction, error, is_object_race,
};

impl super::BlockchainEngine {
    /// Builds a deterministic failed changeset for a transaction error so gas/effects
    /// accounting remains consistent even when execution aborts.
    pub(super) fn failed_changeset_for_error(
        &self,
        tx: &Transaction,
        state_arc: &Arc<RwLock<StateManager>>,
        error: &anyhow::Error,
    ) -> Result<ChangeSet> {
        let sender_addr = KanariAddress::parse_to_account_address(tx.sender_address())?;
        let gas_op = match tx {
            Transaction::PublishModule { module_bytes, .. }
            | Transaction::UpgradeModule { module_bytes, .. } => {
                GasOperation::PublishModule { module_size: module_bytes.len() }
            }
            Transaction::PublishPackage { modules, .. }
            | Transaction::UpgradePackage { modules, .. } => GasOperation::PublishModule {
                module_size: modules.iter().map(|module| module.module_bytes.len()).sum(),
            },
            Transaction::ExecuteFunction { .. } => {
                if tx.native_call().is_some() {
                    GasOperation::Transfer
                } else {
                    GasOperation::ExecuteFunction { complexity: 1 }
                }
            }
        };
        let base_units = gas_op.gas_units().min(tx.gas_limit());
        let gas_coin = Self::tx_gas_coin_type(tx);
        let requested_cost = base_units
            .checked_mul(Self::gas_unit_price_for_coin(tx.gas_price(), &gas_coin))
            .context("Failed to calculate failure gas cost")?;

        let (balance, object_cap) = {
            let state = state_arc.read().unwrap_or_else(|poisoned| {
                error!("State lock poisoned while computing failed-tx gas; recovering...");
                poisoned.into_inner()
            });
            let wallet = state.resolve_owner_token_balance(sender_addr, &gas_coin).unwrap_or(0);
            // Non-native fees settle at the gas-object level, so a failed
            // transaction must never credit the DAO more than the designated
            // object can actually debit (otherwise fees mint from thin air).
            let cap = if gas_coin == GAS_COIN {
                u64::MAX
            } else {
                Self::gas_payment_object_balance(&state, tx, &gas_coin)
            };
            (wallet, cap)
        };
        // Only typed stale-object-reference errors are concurrency artifacts
        // (zero gas, retryable); all other errors charge the sender.
        let (gas_cost, error_message) = if is_object_race(error) {
            (0, format!("{error} (object changed concurrently; retry with fresh object refs)"))
        } else {
            (requested_cost.min(balance).min(object_cap), error.to_string())
        };
        let mut changeset = ChangeSet::new();
        changeset.set_transaction_context(tx.object_inputs(), tx.gas_payment());
        changeset.mark_failed(error_message);
        Self::apply_gas_and_sequence(
            &mut changeset,
            sender_addr,
            gas_cost,
            base_units,
            &gas_coin,
            tx.hash().as_slice(),
        )?;
        let state = state_arc.read().unwrap_or_else(|poisoned| {
            error!("State lock poisoned while annotating failed-tx effects; recovering...");
            poisoned.into_inner()
        });
        Self::annotate_changeset_object_effects(&state, &mut changeset)?;
        Ok(changeset)
    }
}
