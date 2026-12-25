// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! ECDSA secp256k1 (K1) native functions

use kanari_crypto::signatures::{
    SignatureError,
    k256::verify_signature_k256,
    secp256k1_helpers::{
        ClassicalVerificationError as NativeCryptoError, decompress_secp256k1_pubkey,
        has_valid_sec1_pubkey_shape, recover_secp256k1_public_key, verify_schnorr_secp256k1,
    },
};
use move_core_types::gas_algebra::InternalGas;
use move_vm_runtime::{native_charge_gas_early_exit, native_functions::NativeFunction};
use move_vm_types::{
    natives::function::{NativeResult, PartialVMResult},
    pop_arg,
    values::{Value, VectorRef},
};
use sha2::{Digest, Sha256};
use sha3::Keccak256;
use smallvec::SmallVec;

use crate::{crypto::make_native, helpers::expect_native_signature};

// Error codes for ECDSA K1 native functions
pub const E_INVALID_RECOVERY: u64 = 1;
pub const E_INVALID_SIGNATURE: u64 = 2;
pub const E_INVALID_PUBKEY: u64 = 3;
pub const E_INVALID_XONLY_PUBKEY: u64 = 5;
pub const E_INVALID_MESSAGE: u64 = 6;
pub const E_INVALID_SCHNORR_SIGNATURE: u64 = 7;

// Maximum message length accepted by natives (prevent large-memory DoS)
pub const MAX_MSG_BYTES: usize = 1_000_000; // 1 MB

/// Hash selected by the Move `hash_type` argument, consumed only by
/// `ecrecover`/`decompress`/legacy native entry points. K256/R1 verification
/// stays on the wallet path in `kanari_crypto::signatures`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeEcdsaHash {
    Keccak256,
    Sha256,
}

impl NativeEcdsaHash {
    #[must_use]
    pub const fn from_move_selector(hash_type: u8) -> Self {
        if hash_type == 0 { Self::Keccak256 } else { Self::Sha256 }
    }
}

#[must_use]
pub fn native_ecdsa_message_hash(msg: &[u8], hash: NativeEcdsaHash) -> [u8; 32] {
    match hash {
        NativeEcdsaHash::Keccak256 => Keccak256::digest(msg).into(),
        NativeEcdsaHash::Sha256 => Sha256::digest(msg).into(),
    }
}

type Recover = fn(&[u8], &[u8]) -> Result<Vec<u8>, NativeCryptoError>;
type Decompress = fn(&[u8]) -> Result<Vec<u8>, NativeCryptoError>;
type Verifier = fn(&str, &[u8], &[u8]) -> Result<bool, SignatureError>;
type SchnorrVerifier = fn(&[u8], &[u8], &[u8]) -> Result<bool, NativeCryptoError>;

fn make_ecrecover(gas_cost: InternalGas, recover: Recover) -> NativeFunction {
    make_native(move |context, ty_args, mut arguments| -> PartialVMResult<NativeResult> {
        native_charge_gas_early_exit!(context, gas_cost);
        expect_native_signature(arguments.len(), 3, ty_args.len(), 0)?;

        // Pop in reverse order: hash_type, msg, signature.
        let hash_type: u8 = pop_arg!(arguments, u8);
        let msg: VectorRef = pop_arg!(arguments, VectorRef);
        let signature: VectorRef = pop_arg!(arguments, VectorRef);
        crate::crypto::charge_input_bytes(
            context,
            msg.as_bytes_ref().len().saturating_add(signature.as_bytes_ref().len()),
        )?;
        let msg = msg.as_bytes_ref().to_vec();
        let signature = signature.as_bytes_ref().to_vec();

        if signature.len() != 65 {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_SIGNATURE));
        }
        if msg.len() > MAX_MSG_BYTES {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_MESSAGE));
        }

        let msg_hash =
            native_ecdsa_message_hash(&msg, NativeEcdsaHash::from_move_selector(hash_type));
        match recover(&signature, &msg_hash) {
            Ok(pubkey_bytes) => Ok(NativeResult::ok(
                context.gas_used(),
                SmallVec::from([Value::vector_u8(pubkey_bytes)]),
            )),
            Err(error) => Ok(NativeResult::err(context.gas_used(), native_error_code(error))),
        }
    })
}

fn make_decompress_pubkey(gas_cost: InternalGas, decompress: Decompress) -> NativeFunction {
    make_native(move |context, ty_args, mut arguments| -> PartialVMResult<NativeResult> {
        native_charge_gas_early_exit!(context, gas_cost);
        expect_native_signature(arguments.len(), 1, ty_args.len(), 0)?;

        let pubkey_ref: VectorRef = pop_arg!(arguments, VectorRef);
        crate::crypto::charge_input_bytes(context, pubkey_ref.as_bytes_ref().len())?;
        let pubkey = pubkey_ref.as_bytes_ref().to_vec();

        match decompress(&pubkey) {
            Ok(out) => {
                Ok(NativeResult::ok(context.gas_used(), SmallVec::from([Value::vector_u8(out)])))
            }
            Err(error) => Ok(NativeResult::err(context.gas_used(), native_error_code(error))),
        }
    })
}

fn make_verify_k1(
    gas_cost: InternalGas,
    verifier: Verifier,
    schnorr_verify: SchnorrVerifier,
) -> NativeFunction {
    make_native(move |context, ty_args, mut arguments| -> PartialVMResult<NativeResult> {
        native_charge_gas_early_exit!(context, gas_cost);
        expect_native_signature(arguments.len(), 4, ty_args.len(), 0)?;

        // Pop in reverse order: hash_type, msg, public_key, signature.
        // `verify_signature_k256` uses Kanari's SHA3-256 prehash; the Move
        // hash selector is still consumed to preserve the ABI.
        let _hash_type: u8 = pop_arg!(arguments, u8);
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

        // Schnorr: 64-byte signature with 32-byte x-only pubkey.
        if signature.len() == 64 && public_key.len() == 32 {
            return match crate::crypto::verify_isolated(|| {
                schnorr_verify(&public_key, &signature, &msg)
            }) {
                Some(Ok(verified)) => Ok(NativeResult::ok(
                    context.gas_used(),
                    SmallVec::from([Value::bool(verified)]),
                )),
                Some(Err(error)) => {
                    Ok(NativeResult::err(context.gas_used(), native_error_code(error)))
                }
                // A panic in the verifier is a verification failure, never a
                // node-wide unwind.
                None => {
                    Ok(NativeResult::ok(context.gas_used(), SmallVec::from([Value::bool(false)])))
                }
            };
        }

        // Invalid x-only pubkey / Schnorr signature shape.
        if signature.len() == 64 && public_key.len() < 33 {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_XONLY_PUBKEY));
        }
        if signature.len() != 64 && public_key.len() == 32 {
            return Ok(NativeResult::err(context.gas_used(), E_INVALID_SCHNORR_SIGNATURE));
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

fn make_ecrecover_native(gas_cost: InternalGas) -> NativeFunction {
    make_ecrecover(gas_cost, recover_secp256k1_public_key)
}

fn make_decompress_pubkey_native(gas_cost: InternalGas) -> NativeFunction {
    make_decompress_pubkey(gas_cost, decompress_secp256k1_pubkey)
}

fn make_verify_k1_native(gas_cost: InternalGas) -> NativeFunction {
    make_verify_k1(gas_cost, verify_signature_k256, verify_schnorr_secp256k1)
}

fn native_error_code(error: NativeCryptoError) -> u64 {
    match error {
        NativeCryptoError::InvalidRecovery => E_INVALID_RECOVERY,
        NativeCryptoError::InvalidSignature => E_INVALID_SIGNATURE,
        NativeCryptoError::InvalidPublicKey => E_INVALID_PUBKEY,
        NativeCryptoError::InvalidXOnlyPublicKey => E_INVALID_XONLY_PUBKEY,
        NativeCryptoError::InvalidMessage => E_INVALID_MESSAGE,
        NativeCryptoError::InvalidSchnorrSignature => E_INVALID_SCHNORR_SIGNATURE,
    }
}

pub fn make_ecdsa_k1_natives(
    ecrecover_cost: InternalGas,
    decompress_cost: InternalGas,
    verify_cost: InternalGas,
) -> impl Iterator<Item = (String, NativeFunction)> {
    let natives = vec![
        ("ecrecover".to_string(), make_ecrecover_native(ecrecover_cost)),
        ("decompress_pubkey".to_string(), make_decompress_pubkey_native(decompress_cost)),
        ("verify".to_string(), make_verify_k1_native(verify_cost)),
    ];

    crate::helpers::make_module_natives(natives)
}
