// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Ed25519 native functions

use kanari_crypto::signatures::{SignatureError, ed25519::verify_signature_ed25519};
use move_core_types::gas_algebra::InternalGas;
use move_vm_runtime::{native_charge_gas_early_exit, native_functions::NativeFunction};
use move_vm_types::{
    natives::function::{NativeResult, PartialVMResult},
    pop_arg,
    values::{Value, VectorRef},
};
use smallvec::SmallVec;

use crate::{crypto::make_native, helpers::expect_native_signature};

// Maximum message length accepted by natives (prevent large-memory DoS)
const MAX_MSG_BYTES: usize = 1_000_000; // 1 MB

type Verifier = fn(&str, &[u8], &[u8]) -> Result<bool, SignatureError>;

fn make_ed25519_verify(gas_cost: InternalGas, verifier: Verifier) -> NativeFunction {
    make_native(move |context, ty_args, mut arguments| -> PartialVMResult<NativeResult> {
        native_charge_gas_early_exit!(context, gas_cost);
        expect_native_signature(arguments.len(), 3, ty_args.len(), 0)?;

        // Pop in reverse order: msg, public_key, signature.
        let msg: VectorRef = pop_arg!(arguments, VectorRef);
        let public_key: VectorRef = pop_arg!(arguments, VectorRef);
        let signature: VectorRef = pop_arg!(arguments, VectorRef);
        // Fail closed on oversized messages: check the length BEFORE copying
        // the vector (flat gas makes an unbounded copy free work).
        let msg_ref = msg.as_bytes_ref();
        crate::crypto::charge_input_bytes(
            context,
            msg_ref
                .len()
                .saturating_add(public_key.as_bytes_ref().len())
                .saturating_add(signature.as_bytes_ref().len()),
        )?;
        if msg_ref.len() > MAX_MSG_BYTES {
            return Ok(NativeResult::ok(context.gas_used(), SmallVec::from([Value::bool(false)])));
        }
        let msg = msg_ref.to_vec();
        let public_key = public_key.as_bytes_ref().to_vec();
        let signature = signature.as_bytes_ref().to_vec();

        // Malformed inputs fail closed.
        let key = hex::encode(&public_key);
        let valid = crate::crypto::verify_isolated(|| verifier(&key, &msg, &signature))
            .and_then(|result| result.ok())
            .unwrap_or(false);
        Ok(NativeResult::ok(context.gas_used(), SmallVec::from([Value::bool(valid)])))
    })
}

/// Creates the ed25519 native functions iterator
pub fn make_ed25519_natives(
    gas_cost: InternalGas,
) -> impl Iterator<Item = (String, NativeFunction)> {
    crate::helpers::make_module_natives(vec![(
        "verify".to_string(),
        make_ed25519_verify(gas_cost, verify_signature_ed25519),
    )])
}
