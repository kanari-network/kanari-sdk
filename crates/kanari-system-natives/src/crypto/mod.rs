// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

mod ecdsa_k1;
mod ecdsa_r1;
mod ed25519;
mod groth16;
mod pqc;
mod rs256;
mod zklogin;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod benches;

use std::{collections::VecDeque, sync::Arc};

use move_core_types::gas_algebra::InternalGas;

// Re-export error codes and constants from submodules for backward compatibility
pub use ecdsa_k1::{
    E_INVALID_MESSAGE, E_INVALID_PUBKEY, E_INVALID_RECOVERY, E_INVALID_SCHNORR_SIGNATURE,
    E_INVALID_SIGNATURE, E_INVALID_XONLY_PUBKEY, MAX_MSG_BYTES,
};
pub use ecdsa_r1::E_UNSUPPORTED_HASH_FOR_P256;
use move_core_types::vm_status::StatusCode;
use move_vm_runtime::native_functions::{NativeContext, NativeFunction};
use move_vm_types::{
    loaded_data::runtime_types::Type,
    natives::function::{NativeResult, PartialVMError, PartialVMResult},
    values::Value,
};
pub use rs256::{E_INVALID_HASH_TYPE as RS256_E_INVALID_HASH_TYPE, E_INVALID_MESSAGE_LENGTH};

/// Gas charged for each attacker-controlled input byte on crypto natives.
/// Flat base fees price the cryptographic operation; this slope prices the
/// linear hashing/copying work that grows with message, key, and signature
/// size.
pub(crate) const CRYPTO_PER_INPUT_BYTE_GAS: u64 = 1;

/// Charge the per-byte component for one native invocation.
pub(crate) fn charge_input_bytes(context: &mut NativeContext, bytes: usize) -> PartialVMResult<()> {
    let gas: InternalGas = (bytes as u64).saturating_mul(CRYPTO_PER_INPUT_BYTE_GAS).into();
    // Manual charge: the early-exit macro returns `NativeResult`, which does
    // not match this helper's `PartialVMResult<()>`.
    if !context.charge_gas(gas) {
        return Err(PartialVMError::new(StatusCode::ABORTED)
            .with_sub_status(move_core_types::vm_status::sub_status::NFE_OUT_OF_GAS));
    }
    Ok(())
}

/// Run a crypto verifier isolated from panics in the underlying library.
///
/// A malformed key/signature must make the native fail closed, never unwind
/// into the VM (which would abort the whole node task).
pub(crate) fn verify_isolated<R>(f: impl FnOnce() -> R) -> Option<R> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok()
}

/// Helper function to create native functions
pub fn make_native<F>(f: F) -> NativeFunction
where
    F: Fn(&mut NativeContext, Vec<Type>, VecDeque<Value>) -> PartialVMResult<NativeResult>
        + Send
        + Sync
        + 'static,
{
    Arc::new(f)
}

#[derive(Debug, Clone)]
pub struct GasParameters {
    pub ecrecover: InternalGas,
    pub decompress_pubkey: InternalGas,
    pub verify_k1: InternalGas,
    pub verify_r1: InternalGas,
    pub ed25519_verify: InternalGas,
    pub dilithium2_verify: InternalGas,
    pub dilithium3_verify: InternalGas,
    pub dilithium5_verify: InternalGas,
    pub sphincs_plus_sha256_robust_verify: InternalGas,
    pub fn_dsa512_verify: InternalGas,
    pub fn_dsa1024_verify: InternalGas,
    pub ed25519_dilithium3_verify: InternalGas,
    pub k256_dilithium3_verify: InternalGas,
    pub rs256_verify: InternalGas,
    pub zklogin_verify: InternalGas,
    pub zklogin_proof_verify: InternalGas,
}

impl GasParameters {
    pub fn zeros() -> Self {
        Self {
            ecrecover: 0.into(),
            decompress_pubkey: 0.into(),
            verify_k1: 0.into(),
            verify_r1: 0.into(),
            ed25519_verify: 0.into(),
            dilithium2_verify: 0.into(),
            dilithium3_verify: 0.into(),
            dilithium5_verify: 0.into(),
            sphincs_plus_sha256_robust_verify: 0.into(),
            fn_dsa512_verify: 0.into(),
            fn_dsa1024_verify: 0.into(),
            ed25519_dilithium3_verify: 0.into(),
            k256_dilithium3_verify: 0.into(),
            rs256_verify: 0.into(),
            zklogin_verify: 0.into(),
            zklogin_proof_verify: 0.into(),
        }
    }

    /// Sui-style production schedule: `zeros()` is for tests/dev only;
    /// node software injects `production()` at the `all_natives` call site.
    ///
    /// Calibrated by release-build micro-benchmarks (x86_64,
    /// `crypto_calibrate --release`):
    ///
    /// ```text
    /// k1_decompress ~7.7us  | ed25519_verify ~46us   | k1_ecrecover ~56us
    /// falcon512 ~71us       | k1_verify ~75us        | falcon1024 ~108us
    /// dilithium2 ~145us     | r1_verify ~193us       | dilithium3 ~233us
    /// hybrid_ed+dil3 ~299us | hybrid_k256+dil3 ~312us| dilithium5 ~341us
    /// rs256_rfc ~363us      | sphincs ~949us
    /// sha256_1KB ~0.7us     | sha256_1MB ~647us      | dilithium3_1MB ~3.2ms
    /// ```
    ///
    /// Measured calibration (release, x86_64, `crypto_calibrate --ignored`):
    /// ```text
    /// decompress 7.4us | ed25519 44.7us | k1_ecrecover 56.1us
    /// falcon512 57.7us | k1_verify 81.6us | falcon1024 107.3us
    /// dilithium2 141.1us | r1_verify 197.1us | rs256 214.3us
    /// zklogin_jwt 217.0us | dilithium3 225.4us | hybrid_ed 258.5us
    /// hybrid_k256 293.7us | dilithium5 353.1us | sphincs 900.2us
    /// groth16_verify_binding ~4.3-7.3ms (machine noise; worst case used)
    /// sha256_1KB 0.7us | sha256_1MB 618us | dilithium3_1MB 3.7ms
    /// ```
    ///
    /// Anchor: `ed25519_verify` = 1,500 units at ~44.7us measured
    /// (~33.6 units/us); every other fee is that ratio rounded UP, so
    /// pricing tracks measured cost with a conservative margin. (Absolute
    /// InternalGas levels are policy-cheap by design — see below — what
    /// matters is that ratios follow measurement.)
    ///
    /// Two deliberate deviations from pure ratios:
    /// - `sphincs` (measured ~30k) and `groth16` (measured ~200k+) are
    ///   capped for affordability: a tx budget of 100_000 must still fit
    ///   verification plus surrounding logic. DoS protection for these
    ///   comes from input caps (50KB sigs, 32KiB VK, 1KiB proofs,
    ///   64 inputs) and mempool limits, not worst-case pricing.
    /// - Large-message slope (`dilithium3_1MB` ~3.7ms) is likewise
    ///   backstopped by the 1MB input cap, not a `per_byte` slope.
    ///   Revisit with per-byte pricing if large messages become common.
    ///
    /// NOTE: verify natives accept up to 1MB messages (hashed or signed
    /// directly). The flat fee covers the typical small-message path.
    pub fn production() -> Self {
        // Affordability schedule: flat fees in the low thousands so a
        // single verify fits comfortably in `max_gas_per_tx = 100_000`.
        // Relative order follows measured cost (decompress < ed25519 <
        // k1 < falcon < dilithium < hybrid < rs256 < sphincs), but the
        // absolute scale is deliberately cheap — DoS protection for
        // large messages relies on the 1MB cap, not on pricing the
        // worst case.
        Self {
            ecrecover: 1_900.into(),
            decompress_pubkey: 300.into(),
            verify_k1: 2_800.into(),
            verify_r1: 6_700.into(),
            ed25519_verify: 1_500.into(),
            dilithium2_verify: 4_800.into(),
            dilithium3_verify: 7_600.into(),
            dilithium5_verify: 12_000.into(),
            sphincs_plus_sha256_robust_verify: 30_000.into(),
            fn_dsa512_verify: 2_000.into(),
            fn_dsa1024_verify: 3_700.into(),
            ed25519_dilithium3_verify: 9_000.into(),
            k256_dilithium3_verify: 10_000.into(),
            rs256_verify: 7_500.into(),
            // Same measured class as bare RS256 (RSA dominates; JSON
            // parse + claims checks are noise next to the modexp).
            zklogin_verify: 7_500.into(),
            // BN254 pairing class (~4-7ms measured): Groth16 proof verification.
            zklogin_proof_verify: 28_000.into(),
        }
    }
}

pub fn make_ecdsa_k1(
    gas_params: GasParameters,
) -> impl Iterator<Item = (String, move_vm_runtime::native_functions::NativeFunction)> {
    ecdsa_k1::make_ecdsa_k1_natives(
        gas_params.ecrecover,
        gas_params.decompress_pubkey,
        gas_params.verify_k1,
    )
}

pub fn make_ecdsa_r1(
    gas_params: GasParameters,
) -> impl Iterator<Item = (String, move_vm_runtime::native_functions::NativeFunction)> {
    ecdsa_r1::make_ecdsa_r1_natives(gas_params.verify_r1)
}

pub fn make_ed25519(
    gas_params: GasParameters,
) -> impl Iterator<Item = (String, move_vm_runtime::native_functions::NativeFunction)> {
    ed25519::make_ed25519_natives(gas_params.ed25519_verify)
}

pub fn make_dilithium2(
    gas_params: GasParameters,
) -> impl Iterator<Item = (String, NativeFunction)> {
    pqc::make_dilithium2(gas_params.dilithium2_verify)
}

pub fn make_dilithium3(
    gas_params: GasParameters,
) -> impl Iterator<Item = (String, NativeFunction)> {
    pqc::make_dilithium3(gas_params.dilithium3_verify)
}

pub fn make_dilithium5(
    gas_params: GasParameters,
) -> impl Iterator<Item = (String, NativeFunction)> {
    pqc::make_dilithium5(gas_params.dilithium5_verify)
}

pub fn make_sphincs_plus_sha256_robust(
    gas_params: GasParameters,
) -> impl Iterator<Item = (String, NativeFunction)> {
    pqc::make_sphincs_plus_sha256_robust(gas_params.sphincs_plus_sha256_robust_verify)
}

pub fn make_fn_dsa512(gas_params: GasParameters) -> impl Iterator<Item = (String, NativeFunction)> {
    pqc::make_fn_dsa512(gas_params.fn_dsa512_verify)
}

pub fn make_fn_dsa1024(
    gas_params: GasParameters,
) -> impl Iterator<Item = (String, NativeFunction)> {
    pqc::make_fn_dsa1024(gas_params.fn_dsa1024_verify)
}

pub fn make_ed25519_dilithium3(
    gas_params: GasParameters,
) -> impl Iterator<Item = (String, NativeFunction)> {
    pqc::make_ed25519_dilithium3(gas_params.ed25519_dilithium3_verify)
}

pub fn make_k256_dilithium3(
    gas_params: GasParameters,
) -> impl Iterator<Item = (String, NativeFunction)> {
    pqc::make_k256_dilithium3(gas_params.k256_dilithium3_verify)
}

pub fn make_rs256(
    gas_params: GasParameters,
) -> impl Iterator<Item = (String, move_vm_runtime::native_functions::NativeFunction)> {
    rs256::make_rs256_natives(gas_params.rs256_verify)
}

pub fn make_zklogin(
    gas_params: GasParameters,
) -> impl Iterator<Item = (String, move_vm_runtime::native_functions::NativeFunction)> {
    zklogin::make_zklogin_natives(gas_params.zklogin_verify)
}

pub fn make_groth16(
    gas_params: GasParameters,
) -> impl Iterator<Item = (String, move_vm_runtime::native_functions::NativeFunction)> {
    groth16::make_groth16_natives(gas_params.zklogin_proof_verify)
}
