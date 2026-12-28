// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! RSASSA-PKCS1-V1_5 with SHA-256 (RS256) native functions

use move_vm_runtime::native_charge_gas_early_exit;
use move_vm_runtime::native_functions::NativeFunction;
use move_vm_types::natives::function::NativeResult;
use move_vm_types::{
    pop_arg,
    values::{Value, VectorRef},
};
use sha2::Digest;
use smallvec::SmallVec;

use kanari_crypto::signatures::rs256::verify_signature_rs256;
use sha2::Sha256;

use move_core_types::gas_algebra::InternalGas;

use crate::crypto::make_native;
use crate::helpers::expect_native_signature;

// Error codes for RS256 native functions
pub const E_INVALID_SIGNATURE: u64 = 1;
pub const E_INVALID_PUBKEY: u64 = 2;
pub const E_INVALID_HASH_TYPE: u64 = 3;
pub const E_INVALID_MESSAGE_LENGTH: u64 = 4;

// Constants from Move module (must match `kanari_system::rs256` and
// `kanari_crypto::signatures::rs256`, which caps keys at 512 bytes / 4096 bits).
const RSASSA_PKCS1_V1_5_MINIMUM_MODULUS_LENGTH: u64 = 2048; // bits
const RSASSA_PKCS1_V1_5_MAXIMUM_MODULUS_LENGTH: u64 = 4096; // bits
const RSASSA_PKCS1_V1_5_MINIMUM_EXPONENT_LENGTH: u64 = 1; // bytes
const RSASSA_PKCS1_V1_5_MAXIMUM_EXPONENT_LENGTH: u64 = 512; // bytes
const SHA256_MESSAGE_LENGTH: u64 = 32; // bytes
const SHA256_HASH_TYPE: u8 = 0;

// Maximum message length accepted by natives (prevent large-memory DoS)
const MAX_MSG_BYTES: usize = 1_000_000; // 1 MB

/// Native function for RS256 signature verification (with internal hashing)
pub fn make_verify_native(gas_cost: InternalGas) -> NativeFunction {
    make_native(move |context, ty_args, mut args| {
        native_charge_gas_early_exit!(context, gas_cost);
        expect_native_signature(args.len(), 4, ty_args.len(), 0)?;

        let msg: VectorRef = pop_arg!(args, VectorRef);
        let e: VectorRef = pop_arg!(args, VectorRef);
        let n: VectorRef = pop_arg!(args, VectorRef);
        let signature: VectorRef = pop_arg!(args, VectorRef);

        crate::crypto::charge_input_bytes(
            context,
            msg.as_bytes_ref()
                .len()
                .saturating_add(e.as_bytes_ref().len())
                .saturating_add(n.as_bytes_ref().len())
                .saturating_add(signature.as_bytes_ref().len()),
        )?;
        let msg_bytes = msg.as_bytes_ref().to_vec();
        let e_bytes = e.as_bytes_ref().to_vec();
        let n_bytes = n.as_bytes_ref().to_vec();
        let sig_bytes = signature.as_bytes_ref().to_vec();

        // Validate inputs
        if msg_bytes.len() > MAX_MSG_BYTES {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_MESSAGE_LENGTH));
        }

        // Check modulus length (support normal 2048/3072/4096-bit keys while
        // rejecting oversized attacker-controlled inputs before RSA parsing).
        if n_bytes.len() < (RSASSA_PKCS1_V1_5_MINIMUM_MODULUS_LENGTH / 8) as usize
            || n_bytes.len() > (RSASSA_PKCS1_V1_5_MAXIMUM_MODULUS_LENGTH / 8) as usize
        {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_PUBKEY));
        }

        // Check exponent length
        if e_bytes.len() < RSASSA_PKCS1_V1_5_MINIMUM_EXPONENT_LENGTH as usize
            || e_bytes.len() > RSASSA_PKCS1_V1_5_MAXIMUM_EXPONENT_LENGTH as usize
        {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_PUBKEY));
        }

        // Signature length should match modulus length
        if sig_bytes.len() != n_bytes.len() {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_SIGNATURE));
        }

        // Hash the message with SHA256
        let hashed_msg = Sha256::digest(&msg_bytes);

        // Verify RS256 signature, isolated from panics in the RSA library.
        let result = crate::crypto::verify_isolated(|| {
            verify_signature_rs256(&n_bytes, &e_bytes, &hashed_msg, &sig_bytes)
        })
        .unwrap_or(false);

        Ok(NativeResult::ok(context.gas_used(), SmallVec::from([Value::bool(result)])))
    })
}

/// Native function for RS256 signature verification (pre-hashed message)
pub fn make_verify_prehash_native(gas_cost: InternalGas) -> NativeFunction {
    make_native(move |context, ty_args, mut args| {
        native_charge_gas_early_exit!(context, gas_cost);
        expect_native_signature(args.len(), 5, ty_args.len(), 0)?;

        let hash_type: u8 = pop_arg!(args, u8);
        let msg: VectorRef = pop_arg!(args, VectorRef);
        let e: VectorRef = pop_arg!(args, VectorRef);
        let n: VectorRef = pop_arg!(args, VectorRef);
        let signature: VectorRef = pop_arg!(args, VectorRef);

        crate::crypto::charge_input_bytes(
            context,
            msg.as_bytes_ref()
                .len()
                .saturating_add(e.as_bytes_ref().len())
                .saturating_add(n.as_bytes_ref().len())
                .saturating_add(signature.as_bytes_ref().len()),
        )?;
        let msg_bytes = msg.as_bytes_ref().to_vec();
        let e_bytes = e.as_bytes_ref().to_vec();
        let n_bytes = n.as_bytes_ref().to_vec();
        let sig_bytes = signature.as_bytes_ref().to_vec();

        // Validate hash type (only SHA256 supported)
        if hash_type != SHA256_HASH_TYPE {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_HASH_TYPE));
        }

        // Validate message length (must be 32 bytes for SHA256)
        if msg_bytes.len() != SHA256_MESSAGE_LENGTH as usize {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_MESSAGE_LENGTH));
        }

        // Check modulus length (support normal 2048/3072/4096-bit keys while
        // rejecting oversized attacker-controlled inputs before RSA parsing).
        if n_bytes.len() < (RSASSA_PKCS1_V1_5_MINIMUM_MODULUS_LENGTH / 8) as usize
            || n_bytes.len() > (RSASSA_PKCS1_V1_5_MAXIMUM_MODULUS_LENGTH / 8) as usize
        {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_PUBKEY));
        }

        // Check exponent length
        if e_bytes.len() < RSASSA_PKCS1_V1_5_MINIMUM_EXPONENT_LENGTH as usize
            || e_bytes.len() > RSASSA_PKCS1_V1_5_MAXIMUM_EXPONENT_LENGTH as usize
        {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_PUBKEY));
        }

        // Signature length should match modulus length
        if sig_bytes.len() != n_bytes.len() {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_SIGNATURE));
        }

        // Verify signature with pre-hashed message, isolated from panics.
        let result = crate::crypto::verify_isolated(|| {
            verify_signature_rs256(&n_bytes, &e_bytes, &msg_bytes, &sig_bytes)
        })
        .unwrap_or(false);

        Ok(NativeResult::ok(context.gas_used(), SmallVec::from([Value::bool(result)])))
    })
}

/// Creates the rs256 native functions iterator
pub fn make_rs256_natives(gas_cost: InternalGas) -> impl Iterator<Item = (String, NativeFunction)> {
    let natives = vec![
        ("native_verify".to_string(), make_verify_native(gas_cost)),
        ("native_verify_prehash".to_string(), make_verify_prehash_native(gas_cost)),
    ];

    crate::helpers::make_module_natives(natives)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Positive/tampered-signature coverage lives with the verifier in
    // `kanari_crypto::signatures::rs256`; the native tests only pin the
    // fail-closed bounds applied before verification.

    #[test]
    fn test_rs256_rejects_short_modulus() {
        assert!(!verify_signature_rs256(&[0u8; 255], &[1, 0, 1], &[7u8; 32], &[0u8; 256]));
    }

    #[test]
    fn test_rs256_rejects_oversized_inputs() {
        assert!(!verify_signature_rs256(&[0u8; 513], &[1, 0, 1], &[7u8; 32], &[0u8; 256]));
        assert!(!verify_signature_rs256(&[0u8; 256], &[1, 0, 1], &[7u8; 65], &[0u8; 256]));
        assert!(!verify_signature_rs256(&[0u8; 256], &[], &[7u8; 32], &[0u8; 256]));
    }
}
