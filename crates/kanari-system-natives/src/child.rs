// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Dynamic-object-field child enumeration over canonical object ownership.
//!
//! The extension only tracks pending field-object IDs within one VM session.
//! Persisted children are derived from live `ObjectOwner` objects.

use better_any::{Tid, TidAble};
use move_core_types::account_address::AccountAddress;
use move_core_types::gas_algebra::{InternalGas, InternalGasPerByte, NumBytes};
use move_core_types::vm_status::StatusCode;
use move_vm_runtime::native_charge_gas_early_exit;
use move_vm_runtime::native_functions::{NativeContext, NativeFunction};
use move_vm_types::loaded_data::runtime_types::Type;
use move_vm_types::natives::function::{NativeResult, PartialVMError, PartialVMResult};
use move_vm_types::pop_arg;
use move_vm_types::values::Value;
use move_vm_types::values::values_impl::Reference;
use smallvec::SmallVec;
use std::collections::VecDeque;
use std::sync::Arc;

use crate::dynamic_field::dynamic_field_object_id;
use crate::helpers::{expect_native_signature, make_module_natives};

/// A live-child resolver failed while enumerating object-owned children.
pub const E_CHILD_INDEX_FAILED: u64 = 1;

#[derive(Debug, Clone)]
pub struct GasParameters {
    pub record: InternalGas,
    pub unrecord: InternalGas,
    pub list: InternalGas,
    /// Per-byte rate over serialized names/addresses.
    pub per_byte: InternalGasPerByte,
}

impl GasParameters {
    pub fn zeros() -> Self {
        Self { record: 0.into(), unrecord: 0.into(), list: 0.into(), per_byte: 0.into() }
    }

    pub fn production() -> Self {
        Self {
            record: 4_000.into(),
            unrecord: 4_000.into(),
            list: 2_000.into(),
            per_byte: 50.into(),
        }
    }
}

/// Read-only view of the live object-owned child set, provided by the host.
pub trait ChildIndexResolver: Send + Sync {
    fn child_ids(&self, parent_id: &str) -> Result<Vec<String>, String>;
}

/// Transaction-local field-object mutations plus read access to live children.
#[derive(Tid, Clone, Default)]
pub struct ChildIndexExt {
    resolver: Option<Arc<dyn ChildIndexResolver>>,
    pending: Vec<(String, String, bool)>,
}

impl ChildIndexExt {
    pub fn new(resolver: Arc<dyn ChildIndexResolver>) -> Self {
        Self { resolver: Some(resolver), pending: Vec::new() }
    }

    pub fn record(&mut self, parent_id: String, child_id: String) {
        self.pending.push((parent_id, child_id, true));
    }

    pub fn unrecord(&mut self, parent_id: String, child_id: String) {
        self.pending.push((parent_id, child_id, false));
    }

    /// Children sorted by canonical ID, with this session's pending field
    /// objects applied over the live object-owner set.
    pub fn read_children(&self, parent_id: &str) -> Result<Vec<AccountAddress>, String> {
        let mut children = std::collections::BTreeSet::new();
        if let Some(resolver) = &self.resolver {
            children.extend(resolver.child_ids(parent_id)?);
        }
        for (parent, child_id, add) in &self.pending {
            if parent != parent_id {
                continue;
            }
            if *add {
                children.insert(child_id.clone());
            } else {
                children.remove(child_id);
            }
        }
        let mut out = Vec::with_capacity(children.len());
        for child in children {
            let raw = child.strip_prefix("0x").unwrap_or(&child);
            let bytes =
                hex::decode(raw).map_err(|_| "child object id is not hexadecimal".to_string())?;
            let addr = AccountAddress::from_bytes(&bytes)
                .map_err(|_| "child object id is not a 32-byte address".to_string())?;
            out.push(addr);
        }
        Ok(out)
    }
}

fn object_id_from_uid_ref(uid_ref: Reference) -> PartialVMResult<String> {
    let uid_val = uid_ref.read_ref()?;
    let uid_bytes = crate::object::uid_address_bytes(&uid_val).ok_or_else(|| {
        PartialVMError::new(StatusCode::INTERNAL_TYPE_ERROR)
            .with_message("Failed to serialize UID".to_string())
    })?;
    kanari_types::object::object_id_from_address_bytes(&uid_bytes).ok_or_else(|| {
        PartialVMError::new(StatusCode::INTERNAL_TYPE_ERROR)
            .with_message("UID did not serialize to a 32-byte address".to_string())
    })
}

fn serialize_with_layout(
    context: &mut NativeContext,
    ty: &Type,
    value: &Value,
) -> PartialVMResult<Vec<u8>> {
    let layout = context.type_to_type_layout(ty)?.ok_or_else(|| {
        PartialVMError::new(StatusCode::INTERNAL_TYPE_ERROR)
            .with_message("Type layout unavailable for child index key".to_string())
    })?;
    value.simple_serialize(&layout).ok_or_else(|| {
        PartialVMError::new(StatusCode::INTERNAL_TYPE_ERROR)
            .with_message("Child index key serialization failed".to_string())
    })
}

fn type_string(context: &mut NativeContext, ty: &Type) -> PartialVMResult<String> {
    Ok(format!("{}", context.type_to_type_tag(ty)?))
}

/// `dynamic_object_field::record_child(parent, name, child_obj)`.
/// Makes this session's dynamic-field object visible in pending enumeration.
fn native_record_child(
    gas_params: &GasParameters,
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut arguments: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    use move_vm_types::natives::function::NativeResult as NR;

    expect_native_signature(arguments.len(), 3, ty_args.len(), 2)?;

    let _child_ref = pop_arg!(arguments, Reference);
    let name_val = arguments.pop_back().ok_or_else(|| {
        PartialVMError::new(StatusCode::INTERNAL_TYPE_ERROR)
            .with_message("Missing name argument".to_string())
    })?;
    let uid_ref = pop_arg!(arguments, Reference);

    let parent_hex = object_id_from_uid_ref(uid_ref)?;
    let name_bytes = serialize_with_layout(context, &ty_args[0], &name_val)?;
    let name_type = type_string(context, &ty_args[0])?;
    let field_id = dynamic_field_object_id(&parent_hex, &name_type, &name_bytes);

    native_charge_gas_early_exit!(context, gas_params.record);
    native_charge_gas_early_exit!(
        context,
        gas_params.per_byte * NumBytes::new((name_bytes.len() + AccountAddress::LENGTH) as u64)
    );

    crate::native_ext::with_ext_mut_or_default::<ChildIndexExt, _>(context, |ext| {
        ext.record(parent_hex, field_id);
    });
    // Absent extension (bare unit runner): record is a no-op there.
    Ok(NR::ok(context.gas_used(), SmallVec::new()))
}

/// `dynamic_object_field::unrecord_child(parent, name)`.
fn native_unrecord_child(
    gas_params: &GasParameters,
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut arguments: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    use move_vm_types::natives::function::NativeResult as NR;

    expect_native_signature(arguments.len(), 2, ty_args.len(), 1)?;

    let name_val = arguments.pop_back().ok_or_else(|| {
        PartialVMError::new(StatusCode::INTERNAL_TYPE_ERROR)
            .with_message("Missing name argument".to_string())
    })?;
    let uid_ref = pop_arg!(arguments, Reference);

    let parent_hex = object_id_from_uid_ref(uid_ref)?;
    let name_bytes = serialize_with_layout(context, &ty_args[0], &name_val)?;
    let name_type = type_string(context, &ty_args[0])?;
    let field_id = dynamic_field_object_id(&parent_hex, &name_type, &name_bytes);

    native_charge_gas_early_exit!(context, gas_params.unrecord);
    native_charge_gas_early_exit!(
        context,
        gas_params.per_byte * NumBytes::new(name_bytes.len() as u64)
    );

    crate::native_ext::with_ext_mut_or_default::<ChildIndexExt, _>(context, |ext| {
        ext.unrecord(parent_hex, field_id);
    });
    Ok(NR::ok(context.gas_used(), SmallVec::new()))
}

/// `dynamic_object_field::list_children(parent): vector<address>`.
fn native_list_children(
    gas_params: &GasParameters,
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut arguments: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    use move_vm_types::natives::function::NativeResult as NR;

    expect_native_signature(arguments.len(), 1, ty_args.len(), 0)?;

    let uid_ref = pop_arg!(arguments, Reference);
    let parent_hex = object_id_from_uid_ref(uid_ref)?;

    native_charge_gas_early_exit!(context, gas_params.list);

    // Reads merge pending field objects over live canonical children. With no
    // resolver (bare unit runner) only pending operations are visible.
    let mut outcome: Option<Result<Vec<AccountAddress>, String>> = None;
    crate::native_ext::with_ext_mut_or_default::<ChildIndexExt, _>(context, |ext| {
        outcome = Some(ext.read_children(&parent_hex));
    });
    let children = match outcome {
        Some(Ok(children)) => children,
        Some(Err(error)) => {
            return Err(PartialVMError::new(StatusCode::ABORTED)
                .with_sub_status(E_CHILD_INDEX_FAILED)
                .with_message(error));
        }
        None => Vec::new(),
    };

    native_charge_gas_early_exit!(
        context,
        gas_params.per_byte * NumBytes::new((children.len() * AccountAddress::LENGTH) as u64)
    );

    Ok(NR::ok(context.gas_used(), SmallVec::from([Value::vector_address(children)])))
}

pub fn make_all(gas_params: GasParameters) -> impl Iterator<Item = (String, NativeFunction)> {
    let record_gas = gas_params.clone();
    let unrecord_gas = gas_params.clone();
    let list_gas = gas_params;

    let record_child: NativeFunction = Arc::new(move |context, ty_args, args| {
        native_record_child(&record_gas, context, ty_args, args)
    });
    let unrecord_child: NativeFunction = Arc::new(move |context, ty_args, args| {
        native_unrecord_child(&unrecord_gas, context, ty_args, args)
    });
    let list_children: NativeFunction = Arc::new(move |context, ty_args, args| {
        native_list_children(&list_gas, context, ty_args, args)
    });

    make_module_natives([
        ("record_child", record_child),
        ("unrecord_child", unrecord_child),
        ("list_children", list_children),
    ])
}
