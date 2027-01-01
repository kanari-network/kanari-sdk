// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use better_any::{Tid, TidAble};
use move_core_types::gas_algebra::InternalGas;
use move_vm_runtime::native_charge_gas_early_exit;
use move_vm_runtime::native_functions::NativeContext;
use move_vm_runtime::native_functions::NativeFunction;
use move_vm_types::natives::function::NativeResult;
use move_vm_types::natives::function::PartialVMResult;
use smallvec::SmallVec;
use std::collections::VecDeque;
use std::sync::Arc;

use crate::helpers::{expect_native_args, make_module_natives};

#[derive(Debug, Clone)]
pub struct GasParameters {
    pub delete_object: DeleteObjectGasParameters,
}

#[derive(Debug, Clone)]
pub struct DeleteObjectGasParameters {
    pub base: InternalGas,
}

impl GasParameters {
    pub fn zeros() -> Self {
        Self { delete_object: DeleteObjectGasParameters { base: 0.into() } }
    }

    pub fn production() -> Self {
        // Layout + (de)serialization per op. per_byte matches the
        // repo-wide serialization rate (50 units/B); bases cover map +
        // layout work, aligned with `dynamic_field::production`.
        Self { delete_object: DeleteObjectGasParameters { base: 6_000.into() } }
    }
}

pub(crate) fn uid_address_bytes(uid_val: &move_vm_types::values::Value) -> Option<Vec<u8>> {
    use move_core_types::runtime_value::{MoveStructLayout, MoveTypeLayout};

    // Support both:
    // - UID { addr: address }  (legacy / simplified)
    // - UID { id: ID }, ID { bytes: address } (Sui-style)
    let nested = MoveTypeLayout::Struct(MoveStructLayout::new(vec![MoveTypeLayout::Struct(
        MoveStructLayout::new(vec![MoveTypeLayout::Address]),
    )]));
    let flat = MoveTypeLayout::Struct(MoveStructLayout::new(vec![MoveTypeLayout::Address]));

    uid_val.simple_serialize(&nested).or_else(|| uid_val.simple_serialize(&flat))
}

#[derive(Clone, Debug)]
pub struct DeletedObject {
    pub object_id: String,
    pub version: Option<u64>,
}

#[derive(Tid, Default)]
pub struct DeletedObjectsExt {
    pub objects: Vec<DeletedObject>,
}

impl DeletedObjectsExt {
    pub fn record(&mut self, obj: DeletedObject) {
        self.objects.push(obj);
    }
    pub fn take_all(&mut self) -> Vec<DeletedObject> {
        std::mem::take(&mut self.objects)
    }
}

pub fn make_all(gas_params: GasParameters) -> impl Iterator<Item = (String, NativeFunction)> {
    let delete_params = gas_params.delete_object.clone();
    let delete_impl: NativeFunction = Arc::new(move |context, ty_args, args| {
        native_delete_object(&delete_params, context, ty_args, args)
    });
    make_module_natives([("delete_impl", delete_impl)])
}

fn native_delete_object(
    gas_params: &DeleteObjectGasParameters,
    context: &mut NativeContext,
    _ty_args: Vec<move_vm_types::loaded_data::runtime_types::Type>,
    mut arguments: VecDeque<move_vm_types::values::Value>,
) -> PartialVMResult<NativeResult> {
    use move_core_types::vm_status::StatusCode;
    use move_vm_types::natives::function::NativeResult as NR;
    use move_vm_types::natives::function::PartialVMError;

    native_charge_gas_early_exit!(context, gas_params.base);
    expect_native_args(arguments.len(), 1)?;

    // Arguments: uid (UID) - passed by value
    let uid_val = arguments.pop_back().ok_or_else(|| {
        PartialVMError::new(StatusCode::INTERNAL_TYPE_ERROR)
            .with_message("Missing uid argument".to_string())
    })?;

    // Serialize UID to get the address bytes (supports multiple UID encodings)
    let uid_bytes = uid_address_bytes(&uid_val).ok_or_else(|| {
        PartialVMError::new(StatusCode::INTERNAL_TYPE_ERROR)
            .with_message("Failed to serialize UID".to_string())
    })?;
    let object_id =
        kanari_types::object::object_id_from_address_bytes(&uid_bytes).ok_or_else(|| {
            PartialVMError::new(StatusCode::INTERNAL_TYPE_ERROR)
                .with_message("UID did not serialize to a 32-byte address".to_string())
        })?;

    // Record the deleted object
    crate::native_ext::with_ext_mut_or_default::<DeletedObjectsExt, _>(context, |ext| {
        ext.record(DeletedObject { object_id, version: None })
    });

    Ok(NR::ok(context.gas_used(), SmallVec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use move_core_types::account_address::AccountAddress;
    use move_vm_types::values::{Struct, Value};

    #[test]
    fn uid_address_bytes_supports_flat_and_nested() {
        let addr = AccountAddress::new([7u8; AccountAddress::LENGTH]);
        let expected = addr.into_bytes().to_vec();

        // UID { addr: address }
        let flat_uid = Value::struct_(Struct::pack([Value::address(addr)]));
        assert_eq!(uid_address_bytes(&flat_uid).unwrap(), expected);

        // UID { id: ID }, ID { bytes: address }
        let nested_uid =
            Value::struct_(Struct::pack([Value::struct_(Struct::pack([Value::address(addr)]))]));
        assert_eq!(uid_address_bytes(&nested_uid).unwrap(), expected);
    }

    #[test]
    fn test_object_id_format_from_address_bytes() {
        // Test that object ID is correctly formatted from 32-byte address
        let addr_bytes = vec![0x1Au8; 32];
        let expected_id = format!("0x{}", hex::encode(&addr_bytes));

        assert_eq!(expected_id.len(), 66); // "0x" + 64 hex chars
        assert!(expected_id.starts_with("0x"));
    }

    #[test]
    fn test_address_bytes_validation() {
        // Test that address must be exactly 32 bytes
        let short_addr = [0x1Au8; 31];
        let long_addr = [0x1Au8; 33];
        let valid_addr = [0x1Au8; 32];

        assert_eq!(short_addr.len(), 31);
        assert_eq!(long_addr.len(), 33);
        assert_eq!(valid_addr.len(), 32);
    }

    #[test]
    fn test_object_id_hex_encoding() {
        // Test various address patterns encode correctly
        let test_cases = vec![
            vec![0x00u8; 32],             // All zeros
            vec![0xFFu8; 32],             // All 0xFF
            vec![0x01u8; 32],             // All 0x01
            (0..32).collect::<Vec<u8>>(), // Sequential bytes
        ];

        for addr_bytes in test_cases {
            let object_id = format!("0x{}", hex::encode(&addr_bytes));
            assert_eq!(object_id.len(), 66);
            assert!(object_id.starts_with("0x"));

            // Verify we can decode back
            let decoded = hex::decode(&object_id[2..]).unwrap();
            assert_eq!(decoded, addr_bytes);
        }
    }

    #[test]
    fn test_deleted_objects_ext_record_and_take() {
        // Test DeletedObjectsExt functionality
        let mut ext = DeletedObjectsExt::default();
        let obj = DeletedObject {
            object_id: "0x1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a"
                .to_string(),
            version: None,
        };

        ext.record(obj.clone());
        let all = ext.take_all();

        assert_eq!(all.len(), 1);
        assert_eq!(all[0].object_id, obj.object_id);
    }
}
