// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! RPC boundary validation for object references and gas payments.

use super::*;

pub(crate) fn validate_object_ref_completeness(
    id: u64,
    field: &str,
    object_ref: &ObjectRef,
) -> Result<(), Box<RpcResponse>> {
    let version_present = object_ref.version != 0;
    let digest_present = !object_ref.digest.is_empty();
    if version_present != digest_present {
        return Err(Box::new(invalid_params_response(
            id,
            format!("{field} must include both version and digest"),
        )));
    }
    Ok(())
}

fn canonical_rpc_object_id(
    id: u64,
    field: &str,
    object_id: &str,
) -> Result<String, Box<RpcResponse>> {
    AccountAddress::from_hex_literal(object_id)
        .map(|address| object_id_for_address(&address))
        .map_err(|err| {
            Box::new(invalid_params_response(
                id,
                format!("{field} must be a valid object id: {err}"),
            ))
        })
}

pub(crate) fn validate_object_inputs_and_gas(
    id: u64,
    object_inputs: &[kanari_types::transaction::ObjectInput],
    gas_payment: Option<&kanari_types::transaction::GasPayment>,
) -> Result<(), Box<RpcResponse>> {
    validate_object_inputs_and_gas_mode(id, object_inputs, gas_payment, false)
}

pub(crate) fn validate_view_object_inputs(
    id: u64,
    object_inputs: &[kanari_types::transaction::ObjectInput],
) -> Result<(), Box<RpcResponse>> {
    validate_object_inputs_and_gas_mode(id, object_inputs, None, true)
}

fn validate_object_inputs_and_gas_mode(
    id: u64,
    object_inputs: &[kanari_types::transaction::ObjectInput],
    gas_payment: Option<&kanari_types::transaction::GasPayment>,
    is_view: bool,
) -> Result<(), Box<RpcResponse>> {
    let mut mutable_object_ids = HashSet::new();
    for (index, input) in object_inputs.iter().enumerate() {
        if is_view {
            validate_object_ref_completeness(
                id,
                &format!("object_inputs[{index}].object_ref"),
                &input.object_ref,
            )?;
        } else if let Some(ObjectOwnerKind::Shared { initial_shared_version }) =
            input.owner.as_ref()
        {
            if input.object_ref.version != *initial_shared_version {
                return Err(Box::new(invalid_params_response(
                    id,
                    format!(
                        "object_inputs[{index}] must use shared initial version {initial_shared_version}"
                    ),
                )));
            }
            if input.object_ref.digest.is_empty() {
                return Err(Box::new(invalid_params_response(
                    id,
                    format!("object_inputs[{index}].object_ref must include a digest"),
                )));
            }
        } else {
            validate_object_ref_completeness(
                id,
                &format!("object_inputs[{index}].object_ref"),
                &input.object_ref,
            )?;
        }
        let canonical_object_id = canonical_rpc_object_id(
            id,
            &format!("object_inputs[{index}].object_ref.object_id"),
            &input.object_ref.object_id,
        )?;
        if input.mutable && !mutable_object_ids.insert(canonical_object_id) {
            return Err(Box::new(invalid_params_response(
                id,
                format!(
                    "Duplicate mutable object input {} is not allowed",
                    input.object_ref.object_id
                ),
            )));
        }
    }

    if let Some(gas_payment) = gas_payment {
        let mut gas_object_ids = HashSet::new();
        for (index, payment) in gas_payment.payment_objects.iter().enumerate() {
            validate_object_ref_completeness(
                id,
                &format!("gas_payment.payment_objects[{index}]"),
                payment,
            )?;
            let canonical_payment_id = canonical_rpc_object_id(
                id,
                &format!("gas_payment.payment_objects[{index}].object_id"),
                &payment.object_id,
            )?;
            if !gas_object_ids.insert(canonical_payment_id.clone()) {
                return Err(Box::new(invalid_params_response(
                    id,
                    format!("Duplicate gas payment object {} is not allowed", payment.object_id),
                )));
            }
            // Any supported gas coin may be the same object as a mutable Move
            // input: the engine reserves the max gas charge before execution
            // and refunds the unused portion. Unsupported settlement coins are
            // rejected by admission before this shape is accepted.
            let allows_gas_coin_overlap = kanari_types::gas_market::GasPriceTable::protocol()
                .is_supported(&gas_payment.gas_coin_type());
            if mutable_object_ids.contains(&canonical_payment_id) && !allows_gas_coin_overlap {
                return Err(Box::new(invalid_params_response(
                    id,
                    format!(
                        "Gas payment object {} cannot overlap with a mutable object input",
                        payment.object_id
                    ),
                )));
            }
        }
        if gas_payment.payment_objects.len() > 1 {
            return Err(Box::new(invalid_params_response(
                id,
                "Gas payment must contain exactly one object",
            )));
        }
    }

    Ok(())
}

pub(crate) fn validate_object_inputs_match_state(
    state: &RpcServerState,
    id: u64,
    object_inputs: &[kanari_types::transaction::ObjectInput],
) -> Result<(), Box<RpcResponse>> {
    for input in object_inputs {
        if let Some(ObjectOwnerKind::Shared { initial_shared_version }) = input.owner.as_ref() {
            let object_id = &input.object_ref.object_id;
            // Shared refs name the stable initial version; the digest commits to
            // the current object state, so both are checked on every path (the
            // runtime enforces the same contract in `load_object_by_ref_checked`).
            if input.object_ref.version != *initial_shared_version {
                return Err(Box::new(invalid_params_response(
                    id,
                    format!(
                        "Shared object input {object_id} must use its initial shared version {initial_shared_version}"
                    ),
                )));
            }
            let stored = match state.engine.state_read().get_object(object_id) {
                Ok(Some(object)) => object,
                Ok(None) => {
                    return Err(Box::new(invalid_params_response(
                        id,
                        format!("Shared object input {object_id} does not exist"),
                    )));
                }
                Err(err) => {
                    return Err(Box::new(internal_error_response(
                        id,
                        format!("Failed to validate shared object input {object_id}: {err}"),
                    )));
                }
            };
            if stored.owner_kind.initial_shared_version() != Some(*initial_shared_version) {
                return Err(Box::new(invalid_params_response(
                    id,
                    format!(
                        "Shared object input {object_id} has a different initial shared version"
                    ),
                )));
            }
            if stored.digest(object_id) != input.object_ref.digest {
                return Err(Box::new(invalid_params_response(
                    id,
                    format!("Shared object input {object_id} digest does not match state"),
                )));
            }
            continue;
        }

        match state.engine.get_object_by_ref(&input.object_ref) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(Box::new(invalid_params_response(
                    id,
                    format!(
                        "Object input {} does not match current state ref",
                        input.object_ref.object_id
                    ),
                )));
            }
            Err(err) => {
                return Err(Box::new(internal_error_response(
                    id,
                    format!(
                        "Failed to validate object input {}: {}",
                        input.object_ref.object_id, err
                    ),
                )));
            }
        }
    }

    Ok(())
}

/// Validate that the gas payment objects match the current state.
pub(crate) fn validate_gas_payment_match_state(
    state: &RpcServerState,
    id: u64,
    gas_payment: Option<&kanari_types::transaction::GasPayment>,
) -> Result<(), Box<RpcResponse>> {
    let Some(gas_payment) = gas_payment else {
        return Ok(());
    };
    for payment in &gas_payment.payment_objects {
        match state.engine.get_object_by_ref(payment) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(Box::new(invalid_params_response(
                    id,
                    format!(
                        "Gas payment object {} does not match current state ref",
                        payment.object_id
                    ),
                )));
            }
            Err(err) => {
                return Err(Box::new(internal_error_response(
                    id,
                    format!("Failed to validate gas payment object {}: {}", payment.object_id, err),
                )));
            }
        }
    }
    Ok(())
}
