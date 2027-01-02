// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Build handlers for module and package publish/upgrade transactions.

use super::*;

fn select_build_gas(
    state: &RpcServerState,
    request_id: u64,
    sender: &str,
    gas_limit: u64,
    gas_price: u64,
) -> Result<GasPayment, Box<RpcResponse>> {
    parse_hex_address(request_id, sender, "sender address")?;

    if let Some(response) = invalid_build_gas_response(request_id, gas_limit, gas_price) {
        return Err(Box::new(response));
    }

    let owned_objects = get_owned_objects(state, request_id, sender)?;
    let pending_access_keys = state.engine.pending_access_keys_snapshot();
    let gas_payment = select_native_gas_payment(
        &owned_objects,
        sender,
        kanari_types::gas::gas_fee_for_units(gas_limit, effective_gas_price(gas_price)),
        gas_limit,
        gas_price,
        &[],
        &pending_access_keys,
    )
    .map_err(|error| Box::new(transaction_error_response(request_id, error.to_string())))?;
    Ok(gas_payment)
}

pub async fn handle_build_publish_module(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let build_data: BuildPublishModuleRequest =
        match parse_labeled_params(request.id, &request.params, "build publish data") {
            Ok(data) => data,
            Err(response) => return *response,
        };

    let gas_payment = match select_build_gas(
        state,
        request.id,
        &build_data.sender,
        build_data.gas_limit,
        build_data.gas_price,
    ) {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };

    respond_with_serialize(
        request.id,
        PublishModuleRequest {
            sender: build_data.sender,
            module_bytes: build_data.module_bytes,
            module_name: build_data.module_name,
            gas_limit: build_data.gas_limit,
            gas_price: build_data.gas_price,
            gas_payment: Some(gas_payment),
            signature: None,
            execute_immediate: build_data.execute_immediate,
        },
    )
}

pub async fn handle_build_publish_package(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let build_data: BuildPublishPackageRequest =
        match parse_labeled_params(request.id, &request.params, "build publish package data") {
            Ok(data) => data,
            Err(response) => return *response,
        };

    if build_data.modules.is_empty() {
        return invalid_params_response(request.id, "Package publish requires at least one module");
    }

    let gas_payment = match select_build_gas(
        state,
        request.id,
        &build_data.sender,
        build_data.gas_limit,
        build_data.gas_price,
    ) {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };

    respond_with_serialize(
        request.id,
        PublishPackageRequest {
            sender: build_data.sender,
            modules: build_data.modules,
            gas_limit: build_data.gas_limit,
            gas_price: build_data.gas_price,
            gas_payment: Some(gas_payment),
            signature: None,
            execute_immediate: build_data.execute_immediate,
        },
    )
}
