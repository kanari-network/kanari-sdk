// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Build handlers for native, coin-consolidation, token, and NFT transfers.

use super::*;
use kanari_types::pay::PayModule;

fn serialize_move_arg<T: serde::Serialize>(
    id: u64,
    value: &T,
    field: &str,
) -> Result<Vec<u8>, Box<RpcResponse>> {
    bcs::to_bytes(value).map_err(|error| {
        Box::new(internal_error_response(id, format!("Failed to serialize {field}: {error}")))
    })
}

fn token_transfer_needs_deny_list(
    state: &RpcServerState,
    package: &str,
    module_name: &str,
    function: &str,
) -> bool {
    let Some(bytes) = state.engine.get_module_bytecode(package, module_name) else {
        return false;
    };
    let Ok(compiled) = move_binary_format::CompiledModule::deserialize_with_defaults(&bytes) else {
        return false;
    };
    let Some(func_def) = compiled.function_defs.iter().find(|def| {
        let handle = compiled.function_handle_at(def.function);
        compiled.identifier_at(handle.name).as_str() == function
    }) else {
        return false;
    };
    let handle = compiled.function_handle_at(func_def.function);
    let sig = compiled.signature_at(handle.parameters);
    sig.0.iter().any(|tok| signature_token_mentions_deny_list(&compiled, tok))
}

fn signature_token_mentions_deny_list(
    module: &move_binary_format::CompiledModule,
    token: &move_binary_format::file_format::SignatureToken,
) -> bool {
    use move_binary_format::file_format::SignatureToken as T;
    match token {
        T::Reference(inner) | T::MutableReference(inner) | T::Vector(inner) => {
            signature_token_mentions_deny_list(module, inner)
        }
        T::Struct(idx) => {
            let handle = module.struct_handle_at(*idx);
            let name = module.identifier_at(handle.name).as_str();
            let module_handle = module.module_handle_at(handle.module);
            let module_name = module.identifier_at(module_handle.name).as_str();
            name == "DenyList" && module_name == "deny_list"
        }
        T::StructInstantiation(idx) => {
            let (struct_idx, _type_args) = idx.as_ref();
            let handle = module.struct_handle_at(*struct_idx);
            let name = module.identifier_at(handle.name).as_str();
            let module_handle = module.module_handle_at(handle.module);
            let module_name = module.identifier_at(module_handle.name).as_str();
            name == "DenyList" && module_name == "deny_list"
        }
        _ => false,
    }
}

/// Maximum number of native coins one consolidation call may join.
/// This is an RPC-side transport cap only; the Move contract stays generic.
pub(crate) const MAX_JOIN_VECTOR_COINS: usize = 256;

const COIN_BLOB_BYTES: usize = kanari_types::layout::MOVE_UID_BYTES + 8;

/// Select the smallest set of fungible coins that covers `required_amount`.
/// The smallest adequate coin is reserved for gas first and is never joined.
/// All coins not selected stay as separate objects for DeFi callers.
fn select_coin_join_objects(
    owned_objects: &[kanari_rpc_api::ObjectInfo],
    sender: &str,
    token_type: &str,
    required_amount: u64,
    gas_limit: u64,
    gas_price: u64,
    excluded_object_ids: &HashSet<String>,
    pending_access_keys: &HashSet<String>,
) -> anyhow::Result<(Vec<kanari_rpc_api::ObjectInfo>, GasPayment, u64)> {
    let excluded = excluded_object_ids.iter().map(|id| normalize_addr(id)).collect::<HashSet<_>>();
    let wanted_token = CoinModule::normalize_token_type(token_type);
    let gas_excluded_ids = owned_objects
        .iter()
        .filter(|object| {
            let id = normalize_addr(&object.id);
            excluded.contains(&id)
                || pending_access_keys.contains(&format!("mut:object:{}", object.id))
                || pending_access_keys.contains(&format!("mut:gas:{}", object.id))
        })
        .map(|object| object.id.clone())
        .collect::<Vec<_>>();
    let (preferred_gas_payment, preferred_gas_price) = select_gas_payment_auto(
        owned_objects,
        sender,
        gas_limit,
        gas_price,
        &gas_excluded_ids,
        pending_access_keys,
        &std::collections::BTreeMap::new(),
    )?;
    let mut gas_options = vec![(preferred_gas_payment.clone(), preferred_gas_price)];
    if preferred_gas_payment.coin_type.is_some()
        && let Ok(native_gas_payment) = select_native_gas_payment(
            owned_objects,
            sender,
            kanari_types::gas::gas_fee_for_units(gas_limit, effective_gas_price(gas_price)),
            gas_limit,
            gas_price,
            &gas_excluded_ids,
            pending_access_keys,
        )
    {
        gas_options.push((native_gas_payment, gas_price));
    }

    let mut token_coins: Vec<(kanari_rpc_api::ObjectInfo, u64)> = owned_objects
        .iter()
        .filter(|object| {
            coin_token_type_from_object_type(&object.type_name)
                .map(|object_token| CoinModule::normalize_token_type(&object_token) == wanted_token)
                .unwrap_or(false)
        })
        .filter(|object| !excluded.contains(&normalize_addr(&object.id)))
        .filter(|object| !pending_access_keys.contains(&format!("mut:object:{}", object.id)))
        .filter(|object| !pending_access_keys.contains(&format!("mut:gas:{}", object.id)))
        .filter_map(|object| {
            CoinModule::read_balance(&object.data)
                .filter(|balance| *balance > 0)
                .map(|balance| (object.clone(), balance))
        })
        .collect();

    if token_coins.is_empty() {
        anyhow::bail!(
            "Coin<{}> consolidation requires at least one spendable object",
            wanted_token
        );
    }
    token_coins.sort_by(|left, right| {
        right
            .1
            .cmp(&left.1)
            .then_with(|| normalize_addr(&left.0.id).cmp(&normalize_addr(&right.0.id)))
    });

    let mut last_error = None;
    for (gas_payment, effective_gas_price_value) in gas_options {
        let gas_object_id = gas_payment
            .payment_objects
            .first()
            .map(|object_ref| normalize_addr(&object_ref.object_id))
            .ok_or_else(|| anyhow::anyhow!("Gas selector returned no payment object"))?;
        let mut selected = Vec::new();
        let mut total = 0u64;
        for (object, balance) in &token_coins {
            if normalize_addr(&object.id) == gas_object_id {
                continue;
            }
            if total >= required_amount {
                break;
            }
            selected.push(object.clone());
            total = total.saturating_add(*balance);
        }

        if total < required_amount {
            last_error = Some(anyhow::anyhow!(
                "Insufficient Coin<{}> balance for consolidation after reserving a separate gas coin: selected {}, required {}",
                wanted_token,
                total,
                required_amount
            ));
            continue;
        }
        if selected.len() > MAX_JOIN_VECTOR_COINS {
            last_error = Some(anyhow::anyhow!(
                "Consolidation of Coin<{}> amount {} needs {} coin objects, but at most {MAX_JOIN_VECTOR_COINS} can be joined in one transaction",
                wanted_token,
                required_amount,
                selected.len()
            ));
            continue;
        }
        return Ok((selected, gas_payment, effective_gas_price_value));
    }

    Err(last_error.unwrap_or_else(|| {
        anyhow::anyhow!("No supported separate gas coin can pay for consolidation")
    }))
}

/// BCS vector of `Coin<T>` blobs: ULEB128 count followed by exactly 40 bytes
/// per coin (32-byte UID + little-endian u64 balance), with no per-element
/// length prefix.
fn serialize_join_coin_vector_arg(
    id: u64,
    objects: &[kanari_rpc_api::ObjectInfo],
) -> Result<Vec<u8>, Box<RpcResponse>> {
    // BCS `vector<Coin<T>>` framing: shared ULEB128 count prefix (via
    // bcs_codec) + fixed-size coin blobs (UID from the object id + balance
    // re-encoded from the stored object bytes; the stored prefix may be
    // zeroed for host-created coins and must not be trusted).
    // serde has no Serialize impl for [u8; 40], so the fixed-size blob
    // append stays local while the BCS length primitive is the shared one.
    let mut bytes = Vec::with_capacity(1 + objects.len() * COIN_BLOB_BYTES);
    kanari_types::bcs_codec::write_uleb128(&mut bytes, objects.len() as u64);
    for object in objects {
        if object.data.len() < COIN_BLOB_BYTES {
            return Err(Box::new(internal_error_response(
                id,
                format!("Coin object {} has invalid coin bytes", object.id),
            )));
        }
        let Some(balance) = CoinModule::read_balance(&object.data) else {
            return Err(Box::new(internal_error_response(
                id,
                format!("Coin object {} has invalid coin bytes", object.id),
            )));
        };
        // Encode the UID from the object id, not from the stored data
        // prefix: host-created coins may carry a zeroed prefix in storage,
        // and the runtime binds elements by their embedded UID.
        let uid = match AccountAddress::from_hex_literal(&object.id) {
            Ok(address) => address,
            Err(_) => {
                return Err(Box::new(internal_error_response(
                    id,
                    format!("Coin object {} has invalid object id", object.id),
                )));
            }
        };
        bytes.extend_from_slice(uid.as_ref());
        bytes.extend_from_slice(&balance.to_le_bytes());
    }
    Ok(bytes)
}

pub async fn handle_build_native_transfer(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let build_data: BuildNativeTransferRequest =
        match parse_labeled_params(request.id, &request.params, "build native transfer data") {
            Ok(data) => data,
            Err(response) => return *response,
        };

    if let Err(response) = parse_hex_address(request.id, &build_data.sender, "sender address") {
        return *response;
    }
    if let Err(response) = parse_hex_address(request.id, &build_data.recipient, "recipient") {
        return *response;
    }
    if build_data.amount == 0 {
        return invalid_params_response(request.id, "amount must be non-zero");
    }
    if let Some(response) =
        invalid_build_gas_response(request.id, build_data.gas_limit, build_data.gas_price)
    {
        return response;
    }

    let owned_objects = match get_owned_objects(state, request.id, &build_data.sender) {
        Ok(objects) => objects,
        Err(response) => return *response,
    };

    let pending_access_keys = state.engine.pending_access_keys_snapshot();
    let (coin_object_ref, gas_payment) = match select_native_transfer_and_gas_payment(
        &owned_objects,
        &build_data.sender,
        build_data.amount,
        build_data.gas_limit,
        build_data.gas_price,
        &pending_access_keys,
        &build_data.excluded_object_ids.iter().cloned().collect::<HashSet<_>>(),
    ) {
        Ok(payment) => payment,
        Err(e) => {
            return transaction_error_response(
                request.id,
                format!(
                    "{}. Native KANARI transfer needs one coin to cover transfer plus gas, or separate coins for each.",
                    e
                ),
            );
        }
    };
    // Normalize id spellings so the hash the client signs is computed from
    // the same strings the client submits back (see `canonical_object_id`).
    // Owned-object ids come from the storage index and are valid hex by
    // construction; a corrupt index entry surfaces as an error response
    // instead of panicking the handler.
    let mut coin_object_ref = coin_object_ref;
    coin_object_ref.object_id = match canonical_object_id(&coin_object_ref.object_id) {
        Some(id) => id,
        None => {
            return internal_error_response(request.id, "Owned coin object has invalid object id");
        }
    };
    let mut gas_payment = gas_payment;
    for payment in &mut gas_payment.payment_objects {
        payment.object_id = match canonical_object_id(&payment.object_id) {
            Some(id) => id,
            None => {
                return internal_error_response(
                    request.id,
                    "Gas payment object has invalid object id",
                );
            }
        };
    }
    let mut canonical_tx = Transaction::new_transfer_with_object_ref_and_gas(
        build_data.sender.clone(),
        coin_object_ref.clone(),
        build_data.recipient.clone(),
        build_data.amount,
        build_data.gas_limit,
        build_data.gas_price,
    );
    if let Transaction::ExecuteFunction { gas_payment: canonical_gas_payment, .. } =
        &mut canonical_tx
    {
        *canonical_gas_payment = Some(gas_payment.clone());
    }

    respond_with_serialize(
        request.id,
        ObjectTransferData {
            sender: build_data.sender,
            coin_object_id: coin_object_ref.object_id.clone(),
            coin_object_ref: Some(coin_object_ref),
            recipient: build_data.recipient,
            amount: build_data.amount,
            gas_limit: build_data.gas_limit,
            gas_price: build_data.gas_price,
            gas_payment: Some(gas_payment),
            signature: None,
            transaction_hash: Some(canonical_tx.hash()),
            execute_immediate: build_data.execute_immediate,
        },
    )
}

pub async fn handle_build_native_coin_consolidation(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let build_data: BuildNativeCoinConsolidationRequest = match parse_labeled_params(
        request.id,
        &request.params,
        "build native coin consolidation data",
    ) {
        Ok(data) => data,
        Err(response) => return *response,
    };

    if let Err(response) = parse_hex_address(request.id, &build_data.sender, "sender address") {
        return *response;
    }
    let recipient = match build_data.recipient.as_deref() {
        Some(recipient) => match parse_hex_address(request.id, recipient, "recipient") {
            Ok(address) => Some(address),
            Err(response) => return *response,
        },
        None => None,
    };
    if let Some(response) =
        invalid_build_gas_response(request.id, build_data.gas_limit, build_data.gas_price)
    {
        return response;
    }

    let owned_objects = match get_owned_objects(state, request.id, &build_data.sender) {
        Ok(objects) => objects,
        Err(response) => return *response,
    };

    let token_type = build_data.token_type.as_deref().unwrap_or(GAS_COIN);
    if token_type.split("::").count() != 3 {
        return invalid_params_response(
            request.id,
            "Invalid token type format. Expected address::module::struct",
        );
    }

    let (selected_coins, gas_payment, effective_gas_price_value) = match select_coin_join_objects(
        &owned_objects,
        &build_data.sender,
        token_type,
        build_data.required_amount,
        build_data.gas_limit,
        build_data.gas_price,
        &build_data.excluded_object_ids.iter().cloned().collect::<HashSet<_>>(),
        &state.engine.pending_access_keys_snapshot(),
    ) {
        Ok(selection) => selection,
        Err(e) => {
            return transaction_error_response(
                request.id,
                format!("{e}. One separate gas coin is reserved and never joined."),
            );
        }
    };

    // Every selected coin is mutable: the first is the join target in
    // `join_vec`, and all selected coins are consumed by `join_vec_and_pay`.
    let mut object_inputs = Vec::with_capacity(selected_coins.len());
    for object in &selected_coins {
        let mut input = match build_object_input(object, &build_data.sender) {
            Ok(input) => input,
            Err(e) => {
                return transaction_error_response(request.id, e.to_string());
            }
        };
        input.mutable = true;
        let Some(canonical_id) = canonical_object_id(&input.object_ref.object_id) else {
            return internal_error_response(
                request.id,
                format!("Invalid selected coin object id {}", input.object_ref.object_id),
            );
        };
        input.object_ref.object_id = canonical_id;
        object_inputs.push(input);
    }

    let pay_functions = PayModule::function_names();
    let (function, args) = match recipient {
        Some(recipient_addr) => {
            let amount = build_data.amount.unwrap_or(build_data.required_amount);
            let selected_total = selected_coins
                .iter()
                .filter_map(|object| CoinModule::read_balance(&object.data))
                .fold(0u64, |sum, balance| sum.saturating_add(balance));
            if amount == 0 || amount > selected_total {
                return transaction_error_response(
                    request.id,
                    format!(
                        "{} amount {amount} Mist must be positive and within the selected coin balance {selected_total} Mist",
                        pay_functions.join_vec_and_pay
                    ),
                );
            }
            let coins_arg = match serialize_join_coin_vector_arg(request.id, &selected_coins) {
                Ok(arg) => arg,
                Err(response) => return *response,
            };
            let recipient_arg = match serialize_move_arg(
                request.id,
                &recipient_addr.to_account_address(),
                "recipient address",
            ) {
                Ok(arg) => arg,
                Err(response) => return *response,
            };
            (
                pay_functions.join_vec_and_pay,
                vec![coins_arg, amount.to_le_bytes().to_vec(), recipient_arg],
            )
        }
        None => {
            let Some((primary, remaining)) = selected_coins.split_first() else {
                return transaction_error_response(
                    request.id,
                    "No coins selected: the sender has no spendable Coin<KANARI> balance",
                );
            };
            let primary_id = match parse_hex_address(request.id, &primary.id, "primary object id") {
                Ok(address) => address.to_vec(),
                Err(response) => return *response,
            };
            let coins_arg = match serialize_join_coin_vector_arg(request.id, remaining) {
                Ok(arg) => arg,
                Err(response) => return *response,
            };
            (pay_functions.join_vec, vec![primary_id, coins_arg])
        }
    };

    respond_with_serialize(
        request.id,
        CallFunctionRequest {
            sender: build_data.sender,
            package: Address::KANARI_SYSTEM_ADDRESS.to_string(),
            module: PayModule::PAY_MODULE.to_string(),
            function: function.to_string(),
            type_args: vec![CoinModule::normalize_token_type(token_type)],
            args,
            object_inputs: Some(object_inputs),
            gas_limit: build_data.gas_limit,
            gas_price: effective_gas_price_value,
            gas_payment: Some(gas_payment),
            signature: None,
            execute_immediate: build_data.execute_immediate,
        },
    )
}

pub async fn handle_build_token_transfer(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let build_data: BuildTokenTransferRequest =
        match parse_labeled_params(request.id, &request.params, "build token transfer data") {
            Ok(data) => data,
            Err(response) => return *response,
        };

    if let Err(response) = parse_hex_address(request.id, &build_data.sender, "sender address") {
        return *response;
    }
    let recipient = match parse_hex_address(request.id, &build_data.recipient, "recipient") {
        Ok(address) => address,
        Err(response) => return *response,
    };
    if build_data.amount == 0 {
        return invalid_params_response(request.id, "amount must be non-zero");
    }
    if let Some(response) =
        invalid_build_gas_response(request.id, build_data.gas_limit, build_data.gas_price)
    {
        return response;
    }

    let owned_objects = match get_owned_objects(state, request.id, &build_data.sender) {
        Ok(objects) => objects,
        Err(response) => return *response,
    };

    let coin_object_ref = match select_coin_object_for_token(
        &owned_objects,
        &build_data.token_type,
        build_data.amount,
    ) {
        Ok(selected) => selected,
        Err(e) => {
            return transaction_error_response(request.id, e.to_string());
        }
    };
    let object = match state.engine.get_object_by_ref(&coin_object_ref) {
        Ok(Some(object)) => object,
        Ok(None) => return internal_error_response(request.id, "Selected token object not found"),
        Err(e) => return internal_error_response(request.id, e.to_string()),
    };
    let object_input = match build_object_input(&object, &build_data.sender) {
        Ok(input) => input,
        Err(e) => {
            return transaction_error_response(request.id, e.to_string());
        }
    };
    // The transferred tokens come from the selected coin object; any gas coin
    // the wallet can afford may pay for execution.
    let (gas_payment, effective_gas_price_value) = match select_token_transfer_gas_payment(
        &owned_objects,
        &build_data.sender,
        build_data.gas_limit,
        build_data.gas_price,
        &coin_object_ref.object_id,
        &state.engine.pending_access_keys_snapshot(),
    ) {
        Ok(selected) => selected,
        Err(e) => {
            return transaction_error_response(request.id, e.to_string());
        }
    };

    let module_parts: Vec<&str> = build_data.token_type.split("::").collect();
    if module_parts.len() < 3 {
        return invalid_params_response(
            request.id,
            "Invalid token type format. Expected address::module::struct",
        );
    }
    let coin_object_id =
        match parse_hex_address(request.id, &coin_object_ref.object_id, "coin object id") {
            Ok(address) => address.to_vec(),
            Err(response) => return *response,
        };
    let amount = match serialize_move_arg(request.id, &build_data.amount, "transfer amount") {
        Ok(amount) => amount,
        Err(response) => return *response,
    };
    let recipient = match serialize_move_arg(
        request.id,
        &recipient.to_account_address(),
        "recipient address",
    ) {
        Ok(recipient) => recipient,
        Err(response) => return *response,
    };

    let mut args = vec![coin_object_id, amount, recipient];
    let mut object_inputs = vec![object_input];

    // Some token modules (e.g. James-style deny-list tokens) expose
    // `transfer_amount(&mut Coin<T>, u64, address, &DenyList, &mut TxContext)`.
    // The RPC builder must pass the shared DenyList object in that case.
    let needs_deny_list = token_transfer_needs_deny_list(
        state,
        module_parts[0],
        module_parts[1],
        UsdModule::function_names().transfer_amount,
    );
    if needs_deny_list {
        let deny_list_id = match kanari_types::deny_list::DenyListModule::deny_list_object_id() {
            Ok(id) => id,
            Err(e) => return internal_error_response(request.id, e.to_string()),
        };
        let deny_list_id_str = kanari_types::object::canonical_object_id(&format!(
            "0x{}",
            hex::encode(deny_list_id.as_ref())
        ))
        .unwrap_or_else(|| format!("0x{}", hex::encode(deny_list_id.as_ref())));
        let deny_obj = match state.engine.get_objects_by_type("0x2::deny_list::DenyList") {
            Ok(objects) => objects.into_iter().find(|obj| {
                kanari_types::object::canonical_object_id(&obj.id).as_deref()
                    == Some(deny_list_id_str.as_str())
            }),
            Err(e) => return internal_error_response(request.id, e.to_string()),
        };
        let Some(deny_obj) = deny_obj else {
            return transaction_error_response(
                request.id,
                format!("DenyList singleton {} not found", deny_list_id_str),
            );
        };
        let deny_input = match build_object_input(&deny_obj, &build_data.sender) {
            Ok(input) => input,
            Err(e) => return transaction_error_response(request.id, e.to_string()),
        };
        let deny_arg = match parse_hex_address(request.id, &deny_list_id_str, "deny list object id")
        {
            Ok(address) => address.to_vec(),
            Err(response) => return *response,
        };
        args.push(deny_arg);
        object_inputs.push(deny_input);
    }

    respond_with_serialize(
        request.id,
        CallFunctionRequest {
            sender: build_data.sender,
            package: module_parts[0].to_string(),
            module: module_parts[1].to_string(),
            // Token modules expose the amount-based transfer entry point.
            // Keep the coin selection and gas policy in the RPC layer while
            // passing only the canonical Move call to the client.
            function: UsdModule::function_names().transfer_amount.to_string(),
            type_args: vec![],
            args,
            object_inputs: Some(object_inputs),
            gas_limit: build_data.gas_limit,
            gas_price: effective_gas_price_value,
            gas_payment: Some(gas_payment),
            signature: None,
            execute_immediate: build_data.execute_immediate,
        },
    )
}

/// Handle build NFT transfer request using the framework transfer entry for all
/// key+store NFT object types.
pub async fn handle_build_nft_transfer(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let build_data: BuildNftTransferRequest =
        match parse_labeled_params(request.id, &request.params, "build NFT transfer data") {
            Ok(data) => data,
            Err(response) => return *response,
        };

    if let Err(response) = parse_hex_address(request.id, &build_data.sender, "sender address") {
        return *response;
    }
    let recipient = match parse_hex_address(request.id, &build_data.recipient, "recipient") {
        Ok(address) => address,
        Err(response) => return *response,
    };
    if build_data.object_id.trim().is_empty() {
        return invalid_params_response(request.id, "object_id is required");
    }
    if normalize_addr(&build_data.object_id) == normalize_addr(&build_data.recipient) {
        return invalid_params_response(request.id, "recipient must differ from the NFT object id");
    }
    if let Some(response) =
        invalid_build_gas_response(request.id, build_data.gas_limit, build_data.gas_price)
    {
        return response;
    }

    let owned_objects = match get_owned_objects(state, request.id, &build_data.sender) {
        Ok(objects) => objects,
        Err(response) => return *response,
    };

    // The NFT must already be owned by the sender; look it up in the owner's
    // object list so version/digest come from the same snapshot as gas.
    let owned_nft = owned_objects
        .iter()
        .find(|object| normalize_addr(&object.id) == normalize_addr(&build_data.object_id))
        .cloned();
    let Some(owned_nft) = owned_nft else {
        return invalid_params_response(
            request.id,
            format!("NFT object {} not found in sender's owned object list", build_data.object_id),
        );
    };
    let nft_input = match build_object_input(&owned_nft, &build_data.sender) {
        Ok(input) => input,
        Err(e) => return transaction_error_response(request.id, e.to_string()),
    };

    let package = Address::KANARI_SYSTEM_ADDRESS.to_string();
    let module = TransferModule::TRANSFER_MODULE.to_string();
    let function = TransferModule::ENTRY_TRANSFER.to_string();
    let type_args = vec![owned_nft.type_name.clone()];
    let mut args = vec![vec![]];
    let object_inputs = vec![nft_input];

    // Any affordable wallet coin can pay gas; the NFT stays excluded.
    let (gas_payment, effective_gas_price_value) = match select_gas_payment_auto(
        &owned_objects,
        &build_data.sender,
        build_data.gas_limit,
        build_data.gas_price,
        std::slice::from_ref(&owned_nft.id),
        &state.engine.pending_access_keys_snapshot(),
        &std::collections::BTreeMap::new(),
    ) {
        Ok(selected) => selected,
        Err(e) => return transaction_error_response(request.id, e.to_string()),
    };

    let recipient = match serialize_move_arg(
        request.id,
        &recipient.to_account_address(),
        "recipient address",
    ) {
        Ok(recipient) => recipient,
        Err(response) => return *response,
    };
    // Object args use empty BCS slots; object refs are supplied separately.
    args.push(recipient);

    respond_with_serialize(
        request.id,
        CallFunctionRequest {
            sender: build_data.sender,
            // The canonical transfer lives in the framework package; the
            // entry wrapper `transfer<T: key + store>(obj, recipient)` is the
            // callable form — transactions only execute entry functions, and
            // the plain `public_transfer` fun aborts with
            // EXECUTE_ENTRY_FUNCTION_CALLED_ON_NON_ENTRY_FUNCTION. It takes no
            // context and binds `T` as the single type argument.
            package,
            module,
            function,
            type_args,
            args,
            object_inputs: Some(object_inputs),
            gas_limit: build_data.gas_limit,
            gas_price: effective_gas_price_value,
            gas_payment: Some(gas_payment),
            signature: None,
            execute_immediate: build_data.execute_immediate,
        },
    )
}

pub async fn handle_build_krc1155_transfer(
    state: &RpcServerState,
    request: &RpcRequest,
) -> RpcResponse {
    let build_data: BuildKrc1155TransferRequest =
        match parse_labeled_params(request.id, &request.params, "build KRC-1155 transfer data") {
            Ok(data) => data,
            Err(response) => return *response,
        };

    if let Err(response) = parse_hex_address(request.id, &build_data.sender, "sender address") {
        return *response;
    }
    let recipient = match parse_hex_address(request.id, &build_data.recipient, "recipient") {
        Ok(address) => address,
        Err(response) => return *response,
    };
    if build_data.amount == 0 {
        return invalid_params_response(request.id, "amount must be non-zero");
    }
    if let Some(response) =
        invalid_build_gas_response(request.id, build_data.gas_limit, build_data.gas_price)
    {
        return response;
    }

    // Two selection modes: a caller-supplied `object_id` (legacy) or a
    // `token_type` from which the server picks the Balance objects.
    let requested_token_type =
        build_data.token_type.as_deref().map(str::trim).filter(|token_type| !token_type.is_empty());
    if let Some(token_type) = requested_token_type
        && let Err(response) = parse_hex_address(request.id, token_type, "token type")
    {
        return *response;
    }
    let requested_object_id = build_data.object_id.trim();
    if requested_token_type.is_none() && requested_object_id.is_empty() {
        return invalid_params_response(
            request.id,
            "either object_id or token_type must be provided",
        );
    }

    let owned_objects = match get_owned_objects(state, request.id, &build_data.sender) {
        Ok(objects) => objects,
        Err(response) => return *response,
    };

    let selected = match requested_token_type {
        Some(token_type) => {
            match select_krc1155_balances(&owned_objects, token_type, build_data.amount) {
                Ok(selected) => selected.into_iter().cloned().collect(),
                Err(error) => {
                    return transaction_error_response(request.id, error.to_string());
                }
            }
        }
        None => {
            let owned_balance = owned_objects
                .iter()
                .find(|object| normalize_addr(&object.id) == normalize_addr(requested_object_id))
                .cloned();
            match owned_balance {
                Some(owned_balance) => vec![owned_balance],
                None => {
                    return invalid_params_response(
                        request.id,
                        format!(
                            "KRC-1155 balance object {requested_object_id} not found in sender's owned object list"
                        ),
                    );
                }
            }
        }
    };

    let mut object_inputs = Vec::with_capacity(selected.len());
    let mut excluded_ids = Vec::with_capacity(selected.len());
    for object in &selected {
        if normalize_addr(&object.id) == normalize_addr(&build_data.recipient) {
            return invalid_params_response(
                request.id,
                "recipient must differ from the balance object id",
            );
        }
        match build_object_input(object, &build_data.sender) {
            Ok(input) => object_inputs.push(input),
            Err(e) => {
                return transaction_error_response(request.id, e.to_string());
            }
        }
        excluded_ids.push(object.id.clone());
    }

    let (gas_payment, effective_gas_price_value) = match select_gas_payment_auto(
        &owned_objects,
        &build_data.sender,
        build_data.gas_limit,
        build_data.gas_price,
        &excluded_ids,
        &state.engine.pending_access_keys_snapshot(),
        &std::collections::BTreeMap::new(),
    ) {
        Ok(payment) => payment,
        Err(e) => {
            return transaction_error_response(request.id, e.to_string());
        }
    };

    let mut args = Vec::with_capacity(selected.len() + 2);
    for object in &selected {
        let balance_object_id = match parse_hex_address(request.id, &object.id, "balance object id")
        {
            Ok(address) => address.to_vec(),
            Err(response) => return *response,
        };
        args.push(balance_object_id);
    }
    let amount = match serialize_move_arg(request.id, &build_data.amount, "transfer amount") {
        Ok(amount) => amount,
        Err(response) => return *response,
    };
    let recipient_arg = match serialize_move_arg(
        request.id,
        &recipient.to_account_address(),
        "recipient address",
    ) {
        Ok(recipient) => recipient,
        Err(response) => return *response,
    };
    args.push(amount);
    args.push(recipient_arg);

    let package = Address::KANARI_SYSTEM_ADDRESS.to_string();
    let module = kanari_types::krc_1155::Krc1155Module::MODULE.to_string();
    let functions = kanari_types::krc_1155::Krc1155Module::function_names();
    let function = match selected.len() {
        1 => functions.transfer,
        2 => functions.transfer_two,
        3 => functions.transfer_three,
        // Selection above caps at MAX_KRC1155_TRANSFER_OBJECTS and errors
        // otherwise; keep this a graceful RPC error instead of a panic
        // if that invariant ever breaks.
        _ => {
            return transaction_error_response(
                request.id,
                format!(
                    "KRC-1155 transfer selected {} balance objects, but at most {MAX_KRC1155_TRANSFER_OBJECTS} can be spent in one transaction",
                    selected.len()
                ),
            );
        }
    }
    .to_string();

    respond_with_serialize(
        request.id,
        CallFunctionRequest {
            sender: build_data.sender,
            package,
            module,
            function,
            type_args: vec![],
            args,
            object_inputs: Some(object_inputs),
            gas_limit: build_data.gas_limit,
            gas_price: effective_gas_price_value,
            gas_payment: Some(gas_payment),
            signature: None,
            execute_immediate: build_data.execute_immediate,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanari_rpc_api::ObjectInfo;
    use kanari_types::gas_market::GasPriceTable;
    use kanari_types::transaction::ObjectOwnerKind;

    fn join_coin(index: u64, balance: u64) -> ObjectInfo {
        join_coin_of_type(index, balance, GAS_COIN)
    }

    fn join_coin_of_type(index: u64, balance: u64, token_type: &str) -> ObjectInfo {
        let mut data = vec![0u8; COIN_BLOB_BYTES];
        data[kanari_types::layout::MOVE_UID_BYTES..].copy_from_slice(&balance.to_le_bytes());
        ObjectInfo {
            id: format!("0x{index:x}"),
            owner: "0xa".to_string(),
            owner_kind: ObjectOwnerKind::AddressOwner("0xa".to_string()),
            type_name: CoinModule::coin_type(token_type),
            data,
            version: 1,
            digest: Some(format!("d{index}")),
        }
    }

    #[test]
    fn join_vector_selection_reserves_distinct_gas_and_honors_exclusions() {
        let coins = (0..20u64).map(|index| join_coin(index, 10)).collect::<Vec<_>>();
        let excluded = HashSet::from(["0x1".to_string()]);
        let pending = HashSet::from(["mut:object:0x2".to_string()]);
        let (selected, gas, _) =
            select_coin_join_objects(&coins, "0xa", GAS_COIN, 50, 1, 1, &excluded, &pending)
                .unwrap();

        // Only five coins are needed for 50 Mist; the rest stay separate.
        assert_eq!(selected.len(), 5);
        assert!(!selected.iter().any(|object| object.id == "0x1" || object.id == "0x2"));
        let gas_id = &gas.payment_objects[0].object_id;
        assert_ne!(gas_id, "0x1");
        assert_ne!(gas_id, "0x2");
        assert!(!selected.iter().any(|object| &object.id == gas_id));
    }

    #[test]
    fn join_vector_selection_uses_one_coin_when_it_already_suffices() {
        let coins = vec![join_coin(1, 100), join_coin(2, 10), join_coin(3, 10)];
        let (selected, gas, _) = select_coin_join_objects(
            &coins,
            "0xa",
            GAS_COIN,
            100,
            1,
            1,
            &HashSet::new(),
            &HashSet::new(),
        )
        .unwrap();

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "0x1");
        assert_ne!(gas.payment_objects[0].object_id, "0x1");
    }

    #[test]
    fn join_vector_selection_enforces_the_256_coin_cap() {
        // 260 one-unit coins: reserving one gas coin leaves 259, so covering
        // 257 units would need more than one vector can carry.
        let coins = (0..260u64).map(|index| join_coin(index, 1)).collect::<Vec<_>>();
        let error = select_coin_join_objects(
            &coins,
            "0xa",
            GAS_COIN,
            257,
            1,
            1,
            &HashSet::new(),
            &HashSet::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("at most 256"), "{error}");
    }

    #[test]
    fn token_join_selection_uses_usd_coins_and_reserves_native_gas() {
        const USD: &str = "0x2::usd::USD";
        let coins =
            vec![join_coin(1, 10), join_coin_of_type(2, 30, USD), join_coin_of_type(3, 40, USD)];
        let (selected, gas, _) = select_coin_join_objects(
            &coins,
            "0xa",
            USD,
            60,
            1,
            1,
            &HashSet::new(),
            &HashSet::new(),
        )
        .unwrap();

        assert_eq!(
            selected.iter().map(|coin| coin.id.as_str()).collect::<Vec<_>>(),
            vec!["0x3", "0x2"]
        );
        assert_eq!(gas.payment_objects[0].object_id, "0x1");
    }

    #[test]
    fn token_join_selection_uses_a_separate_usd_coin_for_gas() {
        let usd = kanari_types::usd_coin::USD_COIN;
        let gas_limit = crate::constants::DEFAULT_GAS_LIMIT;
        let gas_quote =
            GasPriceTable::from_env_or_default().quote_in_token(gas_limit, usd).unwrap();
        let required_amount = 500_000;
        let coins =
            vec![join_coin_of_type(1, gas_quote, usd), join_coin_of_type(2, required_amount, usd)];

        let (selected, gas, effective_gas_price_value) = select_coin_join_objects(
            &coins,
            "0xa",
            usd,
            required_amount,
            gas_limit,
            1,
            &HashSet::new(),
            &HashSet::new(),
        )
        .unwrap();

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "0x2");
        assert_eq!(gas.payment_objects[0].object_id, "0x1");
        assert_eq!(gas.coin_type.as_deref(), Some(usd));
        assert_eq!(gas.price, effective_gas_price_value);
    }

    #[test]
    fn join_vector_arg_has_uleb_count_and_fixed_size_coin_blobs() {
        let coins = vec![join_coin(1, 42), join_coin(2, 7)];
        let bytes = serialize_join_coin_vector_arg(1, &coins).unwrap();

        assert_eq!(bytes.len(), 1 + 2 * COIN_BLOB_BYTES);
        assert_eq!(bytes[0], 2);
        // Blob UIDs are rebuilt from the object ids (stored prefixes may
        // be zeroed for host-created coins and must not be trusted).
        let uid0 = AccountAddress::from_hex_literal(&coins[0].id).unwrap().to_vec();
        let uid1 = AccountAddress::from_hex_literal(&coins[1].id).unwrap().to_vec();
        assert_eq!(&bytes[1..33], &uid0[..]);
        assert_eq!(&bytes[33..41], &42u64.to_le_bytes());
        assert_eq!(&bytes[41..73], &uid1[..]);
        assert_eq!(&bytes[73..81], &7u64.to_le_bytes());

        let mut uleb = Vec::new();
        kanari_types::bcs_codec::write_uleb128(&mut uleb, 300);
        assert_eq!(uleb, vec![0xac, 0x02]);
    }
}
