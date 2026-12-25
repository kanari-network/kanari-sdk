// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Groth16 (BN254) verification native:
//! `groth16::native_verify_groth16_proof(vk, inputs, proof) -> bool`.

use kanari_crypto::signatures::groth16::{MAX_PROOF_BYTES, MAX_VK_BYTES, verify_groth16_proof};

use move_core_types::gas_algebra::InternalGas;
use move_vm_runtime::native_charge_gas_early_exit;
use move_vm_runtime::native_functions::NativeFunction;
use move_vm_types::natives::function::{NativeResult, PartialVMResult};
use move_vm_types::{
    pop_arg,
    values::{Value, VectorRef},
};
use smallvec::SmallVec;

use crate::crypto::make_native;
use crate::helpers::expect_native_signature;

// Must match groth16.move.
pub const E_INVALID_PROOF: u64 = 1;
/// 64 public inputs x 32-byte field elements (matches the Move wrapper).
pub const MAX_INPUTS_BYTES: usize = 2048;

fn err(code: u64, context: &move_vm_runtime::native_functions::NativeContext) -> NativeResult {
    NativeResult::err(context.gas_used(), code)
}

/// `groth16::native_verify_groth16_proof(vk_bytes, public_inputs_bytes, proof_bytes) -> bool`
/// Non-aborting: `false` for a well-formed but unsatisfying proof;
/// aborts `E_INVALID_PROOF` on malformed input.
fn make_verify_groth16_native(gas_cost: InternalGas) -> NativeFunction {
    make_native(move |context, ty_args, mut arguments| -> PartialVMResult<NativeResult> {
        use move_vm_types::natives::function::NativeResult as NR;
        native_charge_gas_early_exit!(context, gas_cost);
        expect_native_signature(arguments.len(), 3, ty_args.len(), 0)?;

        let proof_ref: VectorRef = pop_arg!(arguments, VectorRef);
        let inputs_ref: VectorRef = pop_arg!(arguments, VectorRef);
        let vk_ref: VectorRef = pop_arg!(arguments, VectorRef);
        crate::crypto::charge_input_bytes(
            context,
            proof_ref
                .as_bytes_ref()
                .len()
                .saturating_add(inputs_ref.as_bytes_ref().len())
                .saturating_add(vk_ref.as_bytes_ref().len()),
        )?;
        let vk_bytes = vk_ref.as_bytes_ref().to_vec();
        let inputs_bytes = inputs_ref.as_bytes_ref().to_vec();
        let proof_bytes = proof_ref.as_bytes_ref().to_vec();
        if vk_bytes.len() > MAX_VK_BYTES
            || proof_bytes.len() > MAX_PROOF_BYTES
            || inputs_bytes.len() > MAX_INPUTS_BYTES
        {
            return Ok(err(E_INVALID_PROOF, context));
        }
        // Panic catcher: arkworks deserialization is fallible, but a
        // native must never unwind into the VM.
        let verified = std::panic::catch_unwind(|| {
            verify_groth16_proof(&vk_bytes, &inputs_bytes, &proof_bytes)
        });
        match verified {
            Ok(Ok(valid)) => Ok(NR::ok(context.gas_used(), SmallVec::from([Value::bool(valid)]))),
            Ok(Err(e)) => {
                use kanari_crypto::signatures::SignatureError;
                match e {
                    SignatureError::InvalidFormat(_) => Ok(err(E_INVALID_PROOF, context)),
                    // Well-formed inputs that fail inside the SNARK: not
                    // attributable to the caller, report `false`.
                    _ => Ok(NR::ok(context.gas_used(), SmallVec::from([Value::bool(false)]))),
                }
            }
            Err(_) => Ok(err(E_INVALID_PROOF, context)),
        }
    })
}

/// Creates the groth16 native functions iterator.
pub fn make_groth16_natives(
    gas_cost: InternalGas,
) -> impl Iterator<Item = (String, NativeFunction)> {
    let natives =
        vec![("native_verify_groth16_proof".to_string(), make_verify_groth16_native(gas_cost))];

    crate::helpers::make_module_natives(natives)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_code_matches_move() {
        assert_eq!(E_INVALID_PROOF, 1);
    }
}
