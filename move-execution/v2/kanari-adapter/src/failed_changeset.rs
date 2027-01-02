// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Deterministic failed changesets for transaction execution errors.

use crate::ChangeSet;
use crate::gas::{apply_gas_settlement, gas_unit_price_for_coin, tx_gas_coin_type};
use crate::object_access::{ObjectRaceError, annotate_changeset_object_effects};
use crate::state::StateManager;
use anyhow::Result;
use kanari_types::address::Address as KanariAddress;
use kanari_types::gas::{GasOperation, gas_fee_for_units};
use kanari_types::transaction::Transaction;
use log::error;
use move_core_types::account_address::AccountAddress;
use std::sync::{Arc, RwLock};

/// Builds a deterministic failed changeset for a transaction error so gas/effects
/// accounting remains consistent even when execution aborts.
pub fn failed_changeset_for_error(
    dao: AccountAddress,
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
        Transaction::Programmable { commands, .. } => GasOperation::ExecuteFunction {
            complexity: u32::try_from(commands.len()).unwrap_or(u32::MAX),
        },
    };
    let base_units = gas_op.gas_units().min(tx.gas_limit());
    let gas_coin = tx_gas_coin_type(tx);
    // Saturating: an overflowing price is capped below by the sender balance
    // and the designated gas objects, so it cannot poison the checkpoint.
    let requested_cost =
        gas_fee_for_units(base_units, gas_unit_price_for_coin(tx.gas_price(), &gas_coin));

    let (balance, object_cap) = {
        let state = state_arc.read().unwrap_or_else(|poisoned| {
            error!("State lock poisoned while computing failed-tx gas; recovering...");
            poisoned.into_inner()
        });
        let wallet = state.resolve_owner_token_balance(sender_addr, &gas_coin).unwrap_or(0);
        // The apply layer debits the designated gas payment objects, so a
        // failed transaction must never credit the DAO more than those
        // objects can actually debit (otherwise fees mint from thin air or
        // the checkpoint aborts). Applies to native gas too: the payment
        // object is the only debit source. Only sender-owned objects count:
        // a failing transaction must not drain a third party's coin.
        let cap = tx.gas_payment().map_or(0, |payment| {
            payment
                .payment_objects
                .iter()
                .filter_map(|payment_ref| {
                    state
                        .read_stored_object(&payment_ref.object_id)
                        .ok()
                        .flatten()
                        .filter(|object| object.owner == sender_addr)
                        .filter(|object| crate::gas::is_gas_coin_type(&object.type_name, &gas_coin))
                        .and_then(|object| {
                            kanari_types::coin::CoinModule::read_balance(&object.data)
                        })
                })
                .fold(0u64, u64::saturating_add)
        });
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
    apply_gas_settlement(
        dao,
        &mut changeset,
        gas_cost,
        base_units,
        &gas_coin,
        tx.hash().as_slice(),
    )?;
    let state = state_arc.read().unwrap_or_else(|poisoned| {
        error!("State lock poisoned while annotating failed-tx effects; recovering...");
        poisoned.into_inner()
    });
    annotate_changeset_object_effects(&state, &mut changeset)?;
    Ok(changeset)
}

/// True when execution deleted one of the transaction's declared gas
/// payment objects (e.g. a gas coin consumed by `coin::join`). The fee
/// coin the engine mints for such a changeset would have no
/// corresponding debit — the apply-side gas debit skips missing
/// objects — so the resulting state breaks strict supply equality at
/// the checkpoint boundary and would halt checkpoint production
/// forever on the same committed transactions. Callers convert such
/// successful changesets to deterministic failures (fee debited from
/// the still-existing coin in live state) before they can be applied.
pub fn changeset_deletes_gas_coin(tx: &Transaction, changeset: &ChangeSet) -> bool {
    let Some(payment) = tx.gas_payment() else {
        return false;
    };
    if changeset.deleted_objects.is_empty() {
        return false;
    }
    let deleted: std::collections::HashSet<String> = changeset
        .deleted_objects
        .iter()
        .filter_map(|id| kanari_types::object::canonical_object_id(id))
        .collect();
    payment.payment_objects.iter().any(|object_ref| {
        kanari_types::object::canonical_object_id(&object_ref.object_id)
            .is_some_and(|id| deleted.contains(&id))
    })
}

/// Returns true only for typed stale-object-reference errors.
fn is_object_race(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<ObjectRaceError>().is_some())
}
