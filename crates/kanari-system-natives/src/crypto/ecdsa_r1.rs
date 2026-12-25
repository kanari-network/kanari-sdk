// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! ECDSA P-256 (R1) native functions

use kanari_crypto::signatures::{
    SignatureError, p256::verify_signature_p256, secp256k1_helpers::has_valid_sec1_pubkey_shape,
};
use move_core_types::gas_algebra::InternalGas;
use move_vm_runtime::{native_charge_gas_early_exit, native_functions::NativeFunction};
use move_vm_types::{
    natives::function::{NativeResult, PartialVMResult},
    pop_arg,
    values::{Value, VectorRef},
};
use smallvec::SmallVec;

use crate::{crypto::make_native, helpers::expect_native_signature};

// Error codes for ECDSA R1 native functions
pub const E_INVALID_SIGNATURE: u64 = 2;
pub const E_INVALID_PUBKEY: u64 = 3;
pub const E_UNSUPPORTED_HASH_FOR_P256: u64 = 4;
pub const E_INVALID_MESSAGE: u64 = 6;

// Maximum message length accepted by natives (prevent large-memory DoS)
const MAX_MSG_BYTES: usize = 1_000_000; // 1 MB

type Verifier = fn(&str, &[u8], &[u8]) -> Result<bool, SignatureError>;

fn make_p256_verify(gas_cost: InternalGas, verifier: Verifier) -> NativeFunction {
    make_native(move |context, ty_args, mut arguments| -> PartialVMResult<NativeResult> {
        native_charge_gas_early_exit!(context, gas_cost);
        expect_native_signature(arguments.len(), 4, ty_args.len(), 0)?;

        // Pop in reverse order: hash_type, msg, public_key, signature.
        let hash_type: u8 = pop_arg!(arguments, u8);
        let msg: VectorRef = pop_arg!(arguments, VectorRef);
        let public_key: VectorRef = pop_arg!(arguments, VectorRef);
        let signature: VectorRef = pop_arg!(arguments, VectorRef);
        crate::crypto::charge_input_bytes(
            context,
            msg.as_bytes_ref()
                .len()
                .saturating_add(public_key.as_bytes_ref().len())
                .saturating_add(signature.as_bytes_ref().len()),
        )?;
        let msg = msg.as_bytes_ref().to_vec();
        let public_key = public_key.as_bytes_ref().to_vec();
        let signature = signature.as_bytes_ref().to_vec();

        if signature.is_empty() {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_SIGNATURE));
        }
        if msg.len() > MAX_MSG_BYTES {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_MESSAGE));
        }
        // P-256 has no Keccak variant (non-standard).
        if hash_type == 0u8 {
            return Ok(NativeResult::err(context.gas_used(), E_UNSUPPORTED_HASH_FOR_P256));
        }

        // Validate the key before parsing the signature so malformed signatures
        // cannot mask an invalid public key.
        if !has_valid_sec1_pubkey_shape(&public_key) {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_PUBKEY));
        }

        let key = hex::encode(&public_key);
        match crate::crypto::verify_isolated(|| verifier(&key, &msg, &signature)) {
            Some(Ok(verified)) => {
                Ok(NativeResult::ok(context.gas_used(), SmallVec::from([Value::bool(verified)])))
            }
            Some(Err(SignatureError::InvalidPublicKey(_))) => {
                Ok(NativeResult::err(context.gas_used(), E_INVALID_PUBKEY))
            }
            // Invalid signatures (including malformed DER) are verification
            // failures, not aborts.
            Some(Err(_)) => {
                Ok(NativeResult::ok(context.gas_used(), SmallVec::from([Value::bool(false)])))
            }
            None => Ok(NativeResult::ok(context.gas_used(), SmallVec::from([Value::bool(false)]))),
        }
    })
}

/// Creates the ecdsa_r1 native functions iterator
pub fn make_ecdsa_r1_natives(
    gas_cost: InternalGas,
) -> impl Iterator<Item = (String, NativeFunction)> {
    crate::helpers::make_module_natives(vec![(
        "native_verify".to_string(),
        make_p256_verify(gas_cost, verify_signature_p256),
    )])
}
