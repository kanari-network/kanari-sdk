// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use blake2::{Blake2b, Digest, digest::consts::U32};
use move_core_types::account_address::AccountAddress;
use move_core_types::gas_algebra::{InternalGas, InternalGasPerByte, NumBytes};
use move_vm_runtime::native_charge_gas_early_exit;
use move_vm_runtime::native_functions::NativeContext;
use move_vm_runtime::native_functions::NativeFunction;
use move_vm_types::loaded_data::runtime_types::Type;
use move_vm_types::natives::function::{NativeResult, PartialVMError, PartialVMResult};
use move_vm_types::pop_arg;
use move_vm_types::values::Value;
use smallvec::smallvec;
use std::collections::VecDeque;
use std::sync::Arc;

use crate::helpers::{expect_native_signature, make_module_natives};

#[derive(Debug, Clone)]
pub struct GasParameters {
    pub derive_id: DeriveIdGasParameters,
}

#[derive(Debug, Clone)]
pub struct DeriveIdGasParameters {
    pub base: InternalGas,
    pub per_byte: InternalGasPerByte,
}

impl GasParameters {
    pub fn zeros() -> Self {
        Self { derive_id: DeriveIdGasParameters { base: 0.into(), per_byte: 0.into() } }
    }

    pub fn production() -> Self {
        // One Blake2b-256 over (intent || tx_hash || ids_created). per_byte charges the
        // hashed tx_hash bytes; base covers digest setup + address build.
        Self { derive_id: DeriveIdGasParameters { base: 2_000.into(), per_byte: 50.into() } }
    }
}

pub fn make_all(gas_params: GasParameters) -> impl Iterator<Item = (String, NativeFunction)> {
    let derive_params = gas_params.derive_id;
    let derive_id: NativeFunction = Arc::new(move |context, ty_args, args| {
        native_derive_id(&derive_params, context, ty_args, args)
    });
    make_module_natives([("derive_id", derive_id)])
}

fn native_derive_id(
    gas_params: &DeriveIdGasParameters,
    context: &mut NativeContext,
    _ty_args: Vec<Type>,
    mut arguments: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    use move_vm_types::natives::function::NativeResult as NR;

    expect_native_signature(arguments.len(), 2, _ty_args.len(), 0)?;

    let ids_created = pop_arg!(arguments, u64);
    let tx_hash = pop_arg!(arguments, Vec<u8>);

    native_charge_gas_early_exit!(context, gas_params.base);
    native_charge_gas_early_exit!(
        context,
        gas_params.per_byte * NumBytes::new(tx_hash.len() as u64)
    );

    let addr = derive_object_address(&tx_hash, ids_created)?;

    Ok(NR::ok(context.gas_used(), smallvec![Value::address(addr)]))
}

fn derive_object_address(tx_hash: &[u8], ids_created: u64) -> PartialVMResult<AccountAddress> {
    if tx_hash.len() != 32 {
        return Err(PartialVMError::new(
            move_core_types::vm_status::StatusCode::INTERNAL_TYPE_ERROR,
        )
        .with_message(format!("Transaction digest must be 32 bytes, got {}", tx_hash.len())));
    }

    let mut hasher = Blake2b::<U32>::new();
    hasher.update([0xf1]);
    hasher.update(tx_hash);
    hasher.update(ids_created.to_le_bytes());
    let digest = hasher.finalize();

    AccountAddress::from_bytes(digest.as_slice()).map_err(|error| {
        PartialVMError::new(move_core_types::vm_status::StatusCode::INTERNAL_TYPE_ERROR)
            .with_message(format!("Failed to create object address from digest: {error}"))
    })
}

#[cfg(test)]
mod tests {
    use super::derive_object_address;
    use move_core_types::account_address::AccountAddress;

    #[test]
    fn derive_object_address_matches_sui_regular_object_id_vector() {
        let tx_digest: Vec<u8> = (0..32).collect();
        let object_id = derive_object_address(&tx_digest, 7).expect("valid Sui transaction digest");

        assert_eq!(
            object_id,
            AccountAddress::from_hex_literal(
                "0x8ed0605189df8c9a7532bdf2ca8d5287d20c5b569e30219263b04bccab9b23bd"
            )
            .expect("valid object id")
        );
    }

    #[test]
    fn derive_object_address_rejects_non_digest_length() {
        assert!(derive_object_address(&[0; 31], 0).is_err());
    }
}
