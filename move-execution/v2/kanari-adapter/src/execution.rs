// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Single-call transaction execution: gas pre-checks, dispatch to the
//! runtime/native backends, gas settlement and changeset annotation.
//! Programmable (PTB) transactions are intercepted by the caller and
//! composed from per-command executions; see `kanari-core`.

use crate::failed_changeset::{changeset_deletes_gas_coin, failed_changeset_for_error};
use crate::gas::{
    apply_gas_settlement, execute_backend_native_burn,
    execute_backend_native_transfer_with_objects, gas_coin_move_input_id,
    gas_payment_object_balance, gas_unit_price_for_coin, overlay_with_reserved_gas,
    refund_reserved_gas, tx_gas_coin_type,
};
use crate::move_runtime::{EntryFunctionObjectContext, MoveRuntime};
use crate::object_access::{
    annotate_changeset_object_effects, resolve_shared_inputs_at_execution,
    validate_transaction_object_access,
};
use crate::state::StateManager;
use crate::{ChangeSet, StateViewRef};
use anyhow::{Context, Result, ensure};
use kanari_types::address::Address as KanariAddress;
use kanari_types::error::KanariUnwrapExt;
use kanari_types::gas::{GasMeter, GasOperation};
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::transaction::Transaction;
use move_core_types::account_address::AccountAddress;
use move_core_types::language_storage::ModuleId;
use std::sync::{Arc, RwLock};

/// Execute a single-call transaction to a changeset, mirroring
/// `sui-adapter`'s transaction processing: validate object access, meter
/// gas, dispatch to the runtime or a backend native path, settle gas and
/// annotate object effects. Programmable transactions must be intercepted
/// by the caller (the engine composes them from per-command executions).
#[allow(clippy::too_many_arguments)]
pub fn execute_transaction_to_changeset(
    runtime: &MoveRuntime,
    tx: &Transaction,
    tx_hash: &[u8],
    state_arc: &Arc<RwLock<StateManager>>,
    epoch: u64,
    dao: AccountAddress,
    timestamp: Option<u64>,
    persist_runtime_state: bool,
    state_view: Option<StateViewRef>,
    ids_created: u64,
) -> Result<ChangeSet> {
    let sender_addr = KanariAddress::parse_to_account_address(tx.sender_address())?;
    let gas_coin = tx_gas_coin_type(tx);
    let unit_price = gas_unit_price_for_coin(tx.gas_price(), &gas_coin);
    let mut gas_meter = GasMeter::new(tx.gas_limit(), unit_price);
    let mut changeset = ChangeSet::new();
    let mut execution_view = state_view;
    let mut reserved_gas: Option<(String, u64)> = None;

    let native_call = tx.native_call();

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
            if native_call.is_some() {
                GasOperation::Transfer
            } else {
                GasOperation::ExecuteFunction { complexity: 1 }
            }
        }
        Transaction::Programmable { commands, .. } => GasOperation::ExecuteFunction {
            complexity: u32::try_from(commands.len()).unwrap_or(u32::MAX),
        },
    };

    gas_meter.consume(gas_op.gas_units())?;
    let base_gas_cost = gas_meter.total_cost();
    // Saturate instead of returning an error: a committed transaction with an
    // absurd price must become a deterministic failed tx, never halt the
    // checkpoint. It cannot execute because the solvency check below compares
    // this value against the designated gas objects.
    let max_gas_cost = tx.gas_limit().saturating_mul(unit_price);

    let state = match state_arc.read() {
        Ok(guard) => guard,
        Err(poisoned) => {
            log::error!("State arc lock poisoned in pre-execution checks, recovering...");
            poisoned.into_inner()
        }
    };
    validate_transaction_object_access(&state, tx, sender_addr)?;
    changeset
        .set_transaction_context(resolve_shared_inputs_at_execution(&state, tx)?, tx.gas_payment());

    // Generic Move calls may use one supported `Coin<T>` as both gas and a
    // mutable input (Sui's gas coin). Reserve the maximum charge in an
    // execution-only overlay so Move cannot spend the gas budget.
    if native_call.is_none()
        && max_gas_cost > 0
        && let Some(canonical_gas_id) = gas_coin_move_input_id(tx, &gas_coin, &state)?
    {
        execution_view = Some(overlay_with_reserved_gas(
            execution_view,
            &state,
            &gas_coin,
            &canonical_gas_id,
            max_gas_cost,
        )?);
        reserved_gas = Some((canonical_gas_id, max_gas_cost));
    }

    if max_gas_cost > 0 {
        // The designated gas payment objects are the only debit source the
        // apply layer uses. Funds in other sender-owned coins are deliberately
        // not accepted as a fallback: the fee would then be capped to the
        // designated objects' balance at settlement, letting the transaction
        // execute (and pay) for free. A transaction whose payment cannot
        // cover the maximum charge fails before execution instead.
        let payment_object_balance = gas_payment_object_balance(&state, tx, &gas_coin);
        if payment_object_balance < max_gas_cost {
            let msg = format!(
                "Insufficient gas payment balance: need {max_gas_cost}, designated objects have {payment_object_balance}"
            );
            changeset.mark_failed(msg);
            apply_gas_settlement(
                dao,
                &mut changeset,
                base_gas_cost.min(payment_object_balance),
                gas_meter.gas_used,
                &gas_coin,
                tx_hash,
            )?;
            annotate_changeset_object_effects(&state, &mut changeset)?;
            return Ok(changeset);
        }
    }

    match tx {
        Transaction::PublishModule { sender, module_bytes, .. } => {
            match runtime.publish_module_with_context_and_persistence_and_view(
                module_bytes.clone(),
                KanariAddress::parse_to_account_address(sender)?,
                Some((tx.gas_limit(), unit_price)),
                timestamp,
                Some(tx.hash()),
                persist_runtime_state,
                epoch,
                execution_view.clone(),
            ) {
                Ok(move_cs) => changeset.merge(move_cs),
                Err(e) => {
                    changeset.mark_failed(format!("Publish failed: {e}"));
                }
            }
        }
        Transaction::UpgradeModule { sender, module_bytes, .. } => {
            match runtime.upgrade_module_with_context_and_persistence(
                module_bytes.clone(),
                KanariAddress::parse_to_account_address(sender)?,
                Some((tx.gas_limit(), unit_price)),
                timestamp,
                Some(tx.hash()),
                persist_runtime_state,
                epoch,
                execution_view.clone(),
            ) {
                Ok(move_cs) => changeset.merge(move_cs),
                Err(e) => {
                    changeset.mark_failed(format!("Upgrade failed: {e}"));
                }
            }
        }
        Transaction::PublishPackage { sender, modules, .. } => {
            let package_modules = modules
                .iter()
                .map(|module| (module.module_name.clone(), module.module_bytes.clone()))
                .collect();
            match runtime.publish_package_with_context_and_persistence_and_view(
                package_modules,
                KanariAddress::parse_to_account_address(sender)?,
                Some((tx.gas_limit(), unit_price)),
                timestamp,
                Some(tx.hash()),
                persist_runtime_state,
                epoch,
                execution_view.clone(),
            ) {
                Ok(move_cs) => changeset.merge(move_cs),
                Err(e) => {
                    changeset.mark_failed(format!("Publish package failed: {e}"));
                }
            }
        }
        Transaction::UpgradePackage { sender, modules, .. } => {
            let package_modules = modules
                .iter()
                .map(|module| (module.module_name.clone(), module.module_bytes.clone()))
                .collect();
            match runtime.upgrade_package_with_context_and_persistence_and_view(
                package_modules,
                KanariAddress::parse_to_account_address(sender)?,
                Some((tx.gas_limit(), unit_price)),
                timestamp,
                Some(tx.hash()),
                persist_runtime_state,
                epoch,
                execution_view.clone(),
            ) {
                Ok(move_cs) => changeset.merge(move_cs),
                Err(e) => {
                    changeset.mark_failed(format!("Upgrade package failed: {e}"));
                }
            }
        }

        Transaction::ExecuteFunction { module, function, type_args, args, .. } => {
            if let Some(kanari_types::transaction::NativeCall::Transfer {
                coin_object_id,
                recipient,
                amount,
            }) = native_call.clone()
            {
                if let Some(payment) = tx.gas_payment() {
                    let transfer_object =
                        state.get_object(&coin_object_id)?.with_context(|| {
                            format!("Native transfer coin object {coin_object_id} was not found")
                        })?;
                    let gas_object_ref = payment
                        .payment_objects
                        .first()
                        .context("Native transfer requires one prepared gas payment object")?;
                    let gas_object =
                        state.get_object(&gas_object_ref.object_id)?.with_context(|| {
                            format!(
                                "Native transfer gas object {} was not found",
                                gas_object_ref.object_id
                            )
                        })?;
                    let policy_objects = vec![
                        (transfer_object.type_name.clone(), transfer_object.data.clone()),
                        (gas_object.type_name.clone(), gas_object.data.clone()),
                    ];
                    runtime.enforce_input_policy_for_objects(
                        sender_addr,
                        &policy_objects,
                        execution_view.clone(),
                    )?;
                    match execute_backend_native_transfer_with_objects(
                        tx,
                        sender_addr,
                        &coin_object_id,
                        &recipient,
                        amount,
                        base_gas_cost,
                        &mut changeset,
                        &transfer_object,
                        &gas_object,
                    ) {
                        Ok(()) => {}
                        Err(e) => {
                            changeset.mark_failed(format!("Execution failed: {e}"));
                        }
                    }
                } else {
                    changeset
                        .mark_failed("Native transfer requires prepared gas payment".to_string());
                }
                apply_gas_settlement(
                    dao,
                    &mut changeset,
                    base_gas_cost,
                    gas_meter.gas_used,
                    &gas_coin,
                    tx_hash,
                )?;
                annotate_changeset_object_effects(&state, &mut changeset)?;
                runtime.enforce_output_policy_for_changeset(&changeset, execution_view)?;
                return Ok(changeset);
            }

            if let Some(kanari_types::transaction::NativeCall::Burn { amount }) = native_call {
                let mut policy_objects = Vec::new();
                if let Some(payment) = tx.gas_payment() {
                    for object_ref in &payment.payment_objects {
                        if let Some(object) = state.get_object(&object_ref.object_id)? {
                            policy_objects.push((object.type_name, object.data));
                        }
                    }
                }
                runtime.enforce_input_policy_for_objects(
                    sender_addr,
                    &policy_objects,
                    execution_view.clone(),
                )?;
                let burn_succeeded = match execute_backend_native_burn(
                    &state,
                    tx,
                    sender_addr,
                    amount,
                    base_gas_cost,
                    &mut changeset,
                ) {
                    Ok(object_changes) => Some(object_changes),
                    Err(e) => {
                        changeset.mark_failed(format!("Execution failed: {e}"));
                        None
                    }
                };
                apply_gas_settlement(
                    dao,
                    &mut changeset,
                    base_gas_cost,
                    gas_meter.gas_used,
                    &gas_coin,
                    tx_hash,
                )?;
                if let (true, Some(object_changes)) = (gas_coin == GAS_COIN, burn_succeeded) {
                    // The native fast path already knows the previous and
                    // next object refs; avoid another state lookup per tx.
                    changeset.set_explicit_object_changes(object_changes);
                } else {
                    annotate_changeset_object_effects(&state, &mut changeset)?;
                }
                return Ok(changeset);
            }

            let parts: Vec<&str> = module.split("::").collect();
            if parts.len() == 2 {
                let addr = KanariAddress::parse_to_account_address(parts[0])?;
                let module_id =
                    ModuleId::new(addr, move_core_types::identifier::Identifier::new(parts[1])?);
                changeset.record_resolver_reads([format!(
                    "module:{}:{}",
                    module_id.address().to_hex_literal(),
                    module_id.name()
                )
                .into_bytes()]);
                let type_tags = type_args
                    .iter()
                    .map(|s| {
                        move_core_types::parser::parse_type_tag(s.as_str())
                            .ok()
                            .require("Invalid type argument")
                    })
                    .collect::<Result<Vec<_>>>();
                let type_tags = type_tags?;
                match runtime.execute_function_with_object_context_returns(
                    &module_id,
                    function,
                    type_tags,
                    args.clone(),
                    EntryFunctionObjectContext {
                        object_inputs: tx.object_inputs(),
                        sender: Some(sender_addr),
                        gas_info: Some((tx.gas_limit(), unit_price)),
                        timestamp,
                        tx_hash: Some(tx_hash.to_vec()),
                        persist_runtime_state,
                        state_view: execution_view,
                        ids_created,
                        epoch,
                    },
                ) {
                    Ok((mut move_cs, returns)) => {
                        // Thread entry-function returns through the
                        // changeset so PTB Result/NestedResult args and
                        // other composers can consume them.
                        move_cs.return_values = returns;
                        changeset.merge(move_cs);
                    }
                    Err(e) => {
                        changeset.mark_failed(format!("Execution failed: {e}"));
                        changeset.set_gas_used(tx.gas_limit());
                    }
                }
            } else {
                anyhow::bail!("Invalid module format. Expected: address::module");
            }
        }
        // Unreachable: Programmable transactions are intercepted at the top
        // of this function and executed command-by-command.
        Transaction::Programmable { .. } => {
            anyhow::bail!("Programmable transaction reached single-call dispatch");
        }
    }

    if changeset.success && changeset_deletes_gas_coin(tx, &changeset) {
        // The fee coin minted below would have no debit (the gas coin
        // no longer exists), breaking strict supply equality at the
        // checkpoint boundary forever. Convert to a deterministic
        // failure changeset that debits the still-existing coin.
        drop(state);
        return failed_changeset_for_error(
            dao,
            tx,
            state_arc,
            &anyhow::anyhow!(
                "gas coin object deleted by execution; refusing to mint an unbacked fee"
            ),
        );
    }

    if changeset.success
        && let Some((canonical_gas_id, reserve)) = reserved_gas.as_ref()
    {
        ensure!(
            refund_reserved_gas(&mut changeset, &gas_coin, canonical_gas_id, *reserve)?,
            "Reserved gas coin {canonical_gas_id} was not written back by Move"
        );
    }

    let charged_gas_units = changeset.gas_used.max(gas_meter.gas_used);
    ensure!(
        charged_gas_units <= tx.gas_limit(),
        "Runtime gas usage {} exceeds transaction gas limit {}",
        charged_gas_units,
        tx.gas_limit()
    );
    let charged_gas_cost =
        charged_gas_units.checked_mul(unit_price).context("Transaction gas cost overflow")?;

    // Never settle more than the gas objects can actually be debited: the
    // apply layer hard-fails on an insufficient gas coin and that aborts the
    // whole checkpoint. Capping keeps the chain live; it is logged loudly.
    let gas_debit_capacity = {
        let mut capacity = 0u64;
        if let Some(payment) = tx.gas_payment() {
            for payment_ref in &payment.payment_objects {
                let Some(canonical) =
                    kanari_types::object::canonical_object_id(&payment_ref.object_id)
                else {
                    continue;
                };
                let final_balance = changeset
                    .created_objects
                    .iter()
                    .rev()
                    .find(|(id, _)| {
                        kanari_types::object::canonical_object_id(id).as_deref()
                            == Some(canonical.as_str())
                    })
                    .map(|(_, created)| {
                        kanari_types::coin::CoinModule::read_balance(&created.data).unwrap_or(0)
                    })
                    .or_else(|| {
                        state.get_object(&canonical).ok().flatten().map(|stored| {
                            kanari_types::coin::CoinModule::read_balance(&stored.data).unwrap_or(0)
                        })
                    })
                    .unwrap_or(0);
                capacity = capacity.saturating_add(final_balance);
            }
        }
        capacity
    };
    // No silent cap: undercharging would let the transaction pay less than
    // the gas it actually consumed. The payment objects must cover the
    // charge; otherwise this is a deterministic failure (converted to a
    // failed transaction with a bounded fee by the executor).
    ensure!(
        charged_gas_cost <= gas_debit_capacity,
        "Gas payment objects cannot cover the charged fee: requested={charged_gas_cost} capacity={gas_debit_capacity}"
    );
    apply_gas_settlement(
        dao,
        &mut changeset,
        charged_gas_cost,
        charged_gas_units,
        &gas_coin,
        tx_hash,
    )?;
    annotate_changeset_object_effects(&state, &mut changeset)?;
    Ok(changeset)
}
