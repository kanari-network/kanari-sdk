// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Build handler for programmable transaction blocks (multi-call).

use super::*;
use std::str::FromStr;

pub async fn handle_build_programmable_transaction(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let build_data: BuildProgrammableTransactionRequest = match parse_labeled_params(
        request.id,
        &request.params,
        "build programmable transaction data",
    ) {
        Ok(data) => data,
        Err(response) => return *response,
    };

    if let Err(response) = parse_hex_address(request.id, &build_data.sender, "sender address") {
        return *response;
    }
    if let Some(response) =
        invalid_build_gas_response(request.id, build_data.gas_limit, build_data.gas_price)
    {
        return response;
    }
    if build_data.commands.is_empty()
        || build_data.commands.len() > kanari_types::transaction::MAX_PTB_COMMANDS
    {
        return invalid_params_response(
            request.id,
            format!(
                "Programmable transaction must contain between 1 and {} commands",
                kanari_types::transaction::MAX_PTB_COMMANDS
            ),
        );
    }
    let total_declared_inputs: usize =
        build_data.commands.iter().map(|command| command.object_inputs().len()).sum();
    for (command_index, command) in build_data.commands.iter().enumerate() {
        match command {
            kanari_types::transaction::PtbCommand::MoveCall(call) => {
                if let Err(response) =
                    parse_hex_address(request.id, &call.package, "PTB command package address")
                {
                    return *response;
                }
                if move_core_types::identifier::Identifier::new(call.module.as_str()).is_err() {
                    return invalid_params_response(
                        request.id,
                        format!("Invalid PTB command {command_index} module name"),
                    );
                }
                if move_core_types::identifier::Identifier::new(call.function.as_str()).is_err() {
                    return invalid_params_response(
                        request.id,
                        format!("Invalid PTB command {command_index} function name"),
                    );
                }
                for type_arg in &call.type_args {
                    if move_core_types::language_storage::TypeTag::from_str(type_arg).is_err() {
                        return invalid_params_response(
                            request.id,
                            format!("Invalid PTB command {command_index} type argument"),
                        );
                    }
                }
            }
            kanari_types::transaction::PtbCommand::TransferObjects { objects, .. }
                if objects.is_empty() =>
            {
                return invalid_params_response(
                    request.id,
                    "PTB TransferObjects requires at least one object",
                );
            }
            kanari_types::transaction::PtbCommand::SplitCoins { amounts, .. }
                if amounts.is_empty() =>
            {
                return invalid_params_response(
                    request.id,
                    "PTB SplitCoins requires at least one amount",
                );
            }
            kanari_types::transaction::PtbCommand::MergeCoins { sources, .. }
                if sources.is_empty() =>
            {
                return invalid_params_response(
                    request.id,
                    "PTB MergeCoins requires at least one source coin",
                );
            }
            kanari_types::transaction::PtbCommand::Publish { modules, dependencies, .. }
            | kanari_types::transaction::PtbCommand::Upgrade { modules, dependencies, .. } => {
                if modules.is_empty() {
                    return invalid_params_response(
                        request.id,
                        "PTB Publish/Upgrade requires at least one module",
                    );
                }
                for dependency in dependencies {
                    if let Err(response) =
                        parse_hex_address(request.id, dependency, "PTB Publish dependency address")
                    {
                        return *response;
                    }
                }
                for module in modules {
                    if move_core_types::identifier::Identifier::new(module.module_name.as_str())
                        .is_err()
                    {
                        return invalid_params_response(
                            request.id,
                            format!("Invalid PTB publish module name {}", module.module_name),
                        );
                    }
                    if module.module_bytes.is_empty() {
                        return invalid_params_response(
                            request.id,
                            format!("PTB publish module {} has empty bytecode", module.module_name),
                        );
                    }
                }
            }
            _ => {}
        }
        for arg in command.all_args() {
            if let kanari_types::transaction::PtbArg::Input(index) = arg {
                if (*index as usize) >= total_declared_inputs {
                    return invalid_params_response(
                        request.id,
                        format!("PTB Input ref {index} out of range"),
                    );
                }
                continue;
            }
            let (src, kind) = match arg {
                &kanari_types::transaction::PtbArg::CreatedObject { command: src, .. } => {
                    (src, "CreatedObject")
                }
                &kanari_types::transaction::PtbArg::Result { command: src, .. } => (src, "Result"),
                &kanari_types::transaction::PtbArg::NestedResult { command: src, .. } => {
                    (src, "NestedResult")
                }
                kanari_types::transaction::PtbArg::Pure(_) => continue,
                kanari_types::transaction::PtbArg::GasCoin => continue,
                kanari_types::transaction::PtbArg::Input(_) => continue,
            };
            if (src as usize) >= command_index {
                return invalid_params_response(
                    request.id,
                    format!("PTB {kind} ref must point to an earlier command"),
                );
            }
        }
    }

    let owned_objects = match get_owned_objects(state, request.id, &build_data.sender) {
        Ok(objects) => objects,
        Err(response) => return *response,
    };

    let all_inputs: Vec<kanari_types::transaction::ObjectInput> = build_data
        .commands
        .iter()
        .flat_map(|command| command.object_inputs().iter().cloned())
        .collect();
    if let Err(response) = validate_object_inputs_and_gas(request.id, &all_inputs, None) {
        return *response;
    }
    if let Err(response) = validate_object_inputs_match_state(state, request.id, &all_inputs) {
        return *response;
    }

    // Mirror build_call_function: mutable inputs that are not supported
    // settlement coins are excluded from gas selection; a mutable supported
    // coin may double as the gas coin.
    let exclude_ids = all_inputs
        .iter()
        .filter(|input| input.mutable)
        .filter(|input| {
            let canonical = kanari_types::object::canonical_object_id(&input.object_ref.object_id);
            let is_supported_coin = owned_objects.iter().any(|object| {
                kanari_types::object::canonical_object_id(&object.id) == canonical
                    && kanari_types::coin::CoinModule::token_type_of_coin_object(&object.type_name)
                        .is_some_and(|token| {
                            kanari_types::gas_market::GasPriceTable::protocol().is_supported(
                                &kanari_types::coin::CoinModule::normalize_token_type(&token),
                            )
                        })
            });
            !is_supported_coin
        })
        .map(|input| input.object_ref.object_id.clone())
        .collect::<Vec<_>>();
    let pending_access_keys = state.engine.pending_access_keys_snapshot();
    let (gas_payment, effective_gas_price_value) = match select_gas_payment_auto(
        &owned_objects,
        &build_data.sender,
        build_data.gas_limit,
        build_data.gas_price,
        &exclude_ids,
        &pending_access_keys,
        &std::collections::BTreeMap::new(),
    ) {
        Ok(selected) => selected,
        Err(e) => {
            return transaction_error_response(request.id, e.to_string());
        }
    };

    let canonical_tx = Transaction::Programmable {
        sender: build_data.sender.clone(),
        commands: build_data.commands.clone(),
        gas_payment: Some(gas_payment.clone()),
        gas_limit: build_data.gas_limit,
        gas_price: effective_gas_price_value,
    };
    let transaction_hash = format!("0x{}", hex::encode(canonical_tx.hash()));
    let transaction_bcs_hex = match bcs::to_bytes(&canonical_tx) {
        Ok(bytes) => format!("0x{}", hex::encode(bytes)),
        Err(e) => {
            return internal_error_response(
                request.id,
                format!("Failed to serialize programmable transaction: {e}"),
            );
        }
    };

    respond_with_serialize(
        request.id,
        ProgrammableTransactionData {
            sender: build_data.sender,
            commands: build_data.commands,
            gas_payment: Some(gas_payment),
            gas_limit: build_data.gas_limit,
            gas_price: effective_gas_price_value,
            transaction_bcs_hex,
            transaction_hash: Some(transaction_hash),
            execute_immediate: build_data.execute_immediate,
        },
    )
}
