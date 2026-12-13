// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Transaction execution with runtime and state overlay support for the blockchain engine.
//! This module provides functionality for executing transactions using a specified runtime and an optional state overlay.
//! It includes functions for executing transactions with runtime context, handling gas metering, validating transaction object access, and applying the resulting changesets to the blockchain state.
//! The module also supports executing transactions with an overlay of state changes, allowing for temporary modifications to the blockchain state during execution.
//!
//! The execution process ensures that transactions are processed correctly, with proper gas accounting and validation of object access, while maintaining the integrity and consistency of the blockchain state.
use super::{
    Arc, ChangeSet, Context, EntryFunctionObjectContext, GAS_COIN, GasMeter, GasOperation,
    KanariAddress, KanariUnwrapExt, ModuleId, Result, RwLock, StateManager, Transaction, ensure,
    parse_type_tag,
};

impl super::BlockchainEngine {
    pub(super) fn execute_transaction_with_runtime(
        &self,
        tx: &Transaction,
        runtime: &kanari_move_runtime_v2::move_runtime::MoveRuntime,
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
        runtime: &kanari_move_runtime_v2::move_runtime::MoveRuntime,
        state_arc: &Arc<RwLock<StateManager>>,
        _validate_sequence: bool,
        timestamp: Option<u64>,
        persist_runtime_state: bool,
    ) -> Result<ChangeSet> {
        let state_view = {
            let state = match state_arc.read() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            kanari_move_runtime_v2::overlay_view(
                (!state.overlay.is_empty()).then(|| state.overlay.clone()),
            )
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
        runtime: &kanari_move_runtime_v2::move_runtime::MoveRuntime,
        state_arc: &Arc<RwLock<StateManager>>,
        _validate_sequence: bool,
        timestamp: Option<u64>,
        persist_runtime_state: bool,
        state_view: Option<kanari_move_runtime_v2::StateViewRef>,
        ids_created: u64,
    ) -> Result<ChangeSet> {
        // Read the stored epoch once per dispatch and thread it as a
        // pure value into every runtime call below (single calls, PTB
        // synthetics, publish and upgrade alike). The stored value only
        // advances at checkpoint commit, so executions in a checkpoint
        // all observe the previous checkpoint's epoch.
        let epoch = self.blockchain_read().epoch();
        if let Transaction::Programmable { commands, .. } = tx {
            let mut changeset = self.execute_programmable_commands(
                tx,
                tx_hash,
                runtime,
                state_arc,
                timestamp,
                persist_runtime_state,
                state_view,
                commands,
            )?;
            if changeset.success && Self::changeset_deletes_gas_coin(tx, &changeset) {
                return self.failed_changeset_for_error(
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
            let sender_addr = KanariAddress::parse_to_account_address(tx.sender_address())?;
            let gas_coin = Self::tx_gas_coin_type(tx);
            let unit_price = Self::gas_unit_price_for_coin(tx.gas_price(), &gas_coin);
            let charged_gas_units = changeset.gas_used;
            ensure!(
                charged_gas_units <= tx.gas_limit(),
                "Runtime gas usage {charged_gas_units} exceeds transaction gas limit {}",
                tx.gas_limit()
            );
            let charged_gas_cost = charged_gas_units
                .checked_mul(unit_price)
                .context("Transaction gas cost overflow")?;
            self.apply_gas_and_sequence(
                &mut changeset,
                sender_addr,
                charged_gas_cost,
                charged_gas_units,
                &gas_coin,
                tx_hash,
            )?;
            return Ok(changeset);
        }
        let sender_addr = KanariAddress::parse_to_account_address(tx.sender_address())?;
        let gas_coin = Self::tx_gas_coin_type(tx);
        let unit_price = Self::gas_unit_price_for_coin(tx.gas_price(), &gas_coin);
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
        let max_gas_cost = tx
            .gas_limit()
            .checked_mul(unit_price)
            .context("Transaction maximum gas cost overflow")?;

        let state = match state_arc.read() {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::error!("State arc lock poisoned in pre-execution checks, recovering...");
                poisoned.into_inner()
            }
        };
        Self::validate_transaction_object_access(&state, tx, sender_addr)?;
        changeset.set_transaction_context(
            Self::resolve_shared_inputs_at_execution(&state, tx)?,
            tx.gas_payment(),
        );

        // Generic Move calls may use one supported `Coin<T>` as both gas and a
        // mutable input (Sui's gas coin). Reserve the maximum charge in an
        // execution-only overlay so Move cannot spend the gas budget.
        if native_call.is_none()
            && max_gas_cost > 0
            && let Some(canonical_gas_id) = Self::gas_coin_move_input_id(tx, &gas_coin, &state)?
        {
            execution_view = Some(Self::overlay_with_reserved_gas(
                execution_view,
                &state,
                &gas_coin,
                &canonical_gas_id,
                max_gas_cost,
            )?);
            reserved_gas = Some((canonical_gas_id, max_gas_cost));
        }

        if max_gas_cost > 0 {
            // Explicit gas payment objects are the canonical source for this
            // transaction. When they already cover the maximum charge, skip the
            // owner-wide balance walk (which re-reads every Coin owned by the
            // sender for every transaction). If they cannot cover it, fall back
            // to the previous owner-wide check so acceptance semantics stay the
            // same for wallets that spread funds across owned objects.
            let payment_object_balance = Self::gas_payment_object_balance(&state, tx, &gas_coin);
            let balance = if payment_object_balance >= max_gas_cost {
                payment_object_balance
            } else {
                state.resolve_owner_token_balance(sender_addr, &gas_coin).unwrap_or(0)
            };
            if balance < max_gas_cost {
                let msg = format!(
                    "Insufficient balance for maximum gas: need {max_gas_cost}, have {balance}"
                );
                changeset.mark_failed(msg);
                self.apply_gas_and_sequence(
                    &mut changeset,
                    sender_addr,
                    base_gas_cost.min(balance),
                    gas_meter.gas_used,
                    &gas_coin,
                    tx_hash,
                )?;
                Self::annotate_changeset_object_effects(&state, &mut changeset)?;
                return Ok(changeset);
            }
            // Non-native fees settle at the gas-object level: the designated
            // payment objects must cover the maximum, otherwise apply would
            // fail the whole checkpoint instead of failing just this tx.
            if gas_coin != GAS_COIN && payment_object_balance < max_gas_cost {
                let msg = format!(
                    "Insufficient gas object balance for maximum gas: need {max_gas_cost}, have {payment_object_balance}"
                );
                changeset.mark_failed(msg);
                self.apply_gas_and_sequence(
                    &mut changeset,
                    sender_addr,
                    base_gas_cost.min(payment_object_balance),
                    gas_meter.gas_used,
                    &gas_coin,
                    tx_hash,
                )?;
                Self::annotate_changeset_object_effects(&state, &mut changeset)?;
                return Ok(changeset);
            }
        }

        match tx {
            Transaction::PublishModule { sender, module_bytes, .. } => {
                match runtime.publish_module_with_context_and_persistence(
                    module_bytes.clone(),
                    KanariAddress::parse_to_account_address(sender)?,
                    Some((tx.gas_limit(), unit_price)),
                    timestamp,
                    Some(tx.hash()),
                    persist_runtime_state,
                    epoch,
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
                match runtime.publish_package_with_context_and_persistence(
                    package_modules,
                    KanariAddress::parse_to_account_address(sender)?,
                    Some((tx.gas_limit(), unit_price)),
                    timestamp,
                    Some(tx.hash()),
                    persist_runtime_state,
                    epoch,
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
                match runtime.upgrade_package_with_context_and_persistence(
                    package_modules,
                    KanariAddress::parse_to_account_address(sender)?,
                    Some((tx.gas_limit(), unit_price)),
                    timestamp,
                    Some(tx.hash()),
                    persist_runtime_state,
                    epoch,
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
                    match Self::execute_backend_native_transfer(
                        &state,
                        tx,
                        sender_addr,
                        &coin_object_id,
                        &recipient,
                        amount,
                        base_gas_cost,
                        &mut changeset,
                    ) {
                        Ok(()) => {}
                        Err(e) => {
                            changeset.mark_failed(format!("Execution failed: {e}"));
                        }
                    }
                    self.apply_gas_and_sequence(
                        &mut changeset,
                        sender_addr,
                        base_gas_cost,
                        gas_meter.gas_used,
                        &gas_coin,
                        tx_hash,
                    )?;
                    Self::annotate_changeset_object_effects(&state, &mut changeset)?;
                    return Ok(changeset);
                }

                if let Some(kanari_types::transaction::NativeCall::Burn { amount }) = native_call {
                    let burn_succeeded = match Self::execute_backend_native_burn(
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
                    self.apply_gas_and_sequence(
                        &mut changeset,
                        sender_addr,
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
                        Self::annotate_changeset_object_effects(&state, &mut changeset)?;
                    }
                    return Ok(changeset);
                }

                let parts: Vec<&str> = module.split("::").collect();
                if parts.len() == 2 {
                    let addr = KanariAddress::parse_to_account_address(parts[0])?;
                    let module_id = ModuleId::new(
                        addr,
                        move_core_types::identifier::Identifier::new(parts[1])?,
                    );
                    changeset.record_resolver_reads([format!(
                        "module:{}:{}",
                        module_id.address().to_hex_literal(),
                        module_id.name()
                    )
                    .into_bytes()]);
                    let type_tags = type_args
                        .iter()
                        .map(|s| parse_type_tag(s.as_str()).require("Invalid type argument"))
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

        if changeset.success && Self::changeset_deletes_gas_coin(tx, &changeset) {
            // The fee coin minted below would have no debit (the gas coin
            // no longer exists), breaking strict supply equality at the
            // checkpoint boundary forever. Convert to a deterministic
            // failure changeset that debits the still-existing coin.
            drop(state);
            return self.failed_changeset_for_error(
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
                Self::refund_reserved_gas(&mut changeset, &gas_coin, canonical_gas_id, *reserve)?,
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
        self.apply_gas_and_sequence(
            &mut changeset,
            sender_addr,
            charged_gas_cost,
            charged_gas_units,
            &gas_coin,
            tx_hash,
        )?;
        Self::annotate_changeset_object_effects(&state, &mut changeset)?;
        Ok(changeset)
    }
}
