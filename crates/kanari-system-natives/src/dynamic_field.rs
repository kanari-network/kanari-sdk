// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use better_any::{Tid, TidAble};
use move_core_types::account_address::AccountAddress;
use move_core_types::gas_algebra::{InternalGas, InternalGasPerByte, NumBytes};
use move_core_types::runtime_value::MoveTypeLayout;
use move_core_types::vm_status::StatusCode;
use move_vm_runtime::native_charge_gas_early_exit;
use move_vm_runtime::native_functions::{NativeContext, NativeFunction};
use move_vm_types::loaded_data::runtime_types::Type;
use move_vm_types::natives::function::{NativeResult, PartialVMError, PartialVMResult};
use move_vm_types::pop_arg;
use move_vm_types::values::values_impl::{GlobalValue, Reference};
use move_vm_types::values::{Struct, Value};
use smallvec::SmallVec;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use crate::helpers::{expect_native_signature, make_module_natives};

// Sui-compatible dynamic_field abort codes.
const E_FIELD_ALREADY_EXISTS: u64 = 0;
const E_FIELD_DOES_NOT_EXIST: u64 = 1;
const E_FIELD_TYPE_MISMATCH: u64 = 2;
/// Stored value is shorter than a UID: corrupt state, or `field_id` was
/// pointed at a non-object field via hand-crafted bytecode. Surfaced through
/// `kanari_system::dynamic_object_field::EInvalidChildId`.
const E_INVALID_CHILD_ID: u64 = 3;

#[derive(Debug, Clone)]
pub struct GasParameters {
    pub add: InternalGas,
    pub borrow: InternalGas,
    pub borrow_mut: InternalGas,
    pub remove: InternalGas,
    pub exists_: InternalGas,
    pub exists_with_type: InternalGas,
    pub field_id: InternalGas,
    /// Per-byte rate over serialized name (+ value, where touched).
    pub per_byte: InternalGasPerByte,
}

impl GasParameters {
    pub fn zeros() -> Self {
        Self {
            add: 0.into(),
            borrow: 0.into(),
            borrow_mut: 0.into(),
            remove: 0.into(),
            exists_: 0.into(),
            exists_with_type: 0.into(),
            field_id: 0.into(),
            per_byte: 0.into(),
        }
    }

    pub fn production() -> Self {
        // Map lookup + (de)serialization per op. per_byte covers serialized
        // name/value traffic; bases are conservative estimates (map + layout
        // work ~ a small hash). Revisit with context-level benchmarks.
        Self {
            add: 8_000.into(),
            borrow: 4_000.into(),
            borrow_mut: 4_000.into(),
            remove: 6_000.into(),
            exists_: 2_000.into(),
            exists_with_type: 2_000.into(),
            field_id: 4_000.into(),
            per_byte: 50.into(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum DynamicFieldOp {
    Add {
        object_id: String,
        name_bytes: Vec<u8>,
        name_type: String,
        value_type: String,
        value_bytes: Vec<u8>,
    },
    Remove {
        object_id: String,
        name_bytes: Vec<u8>,
        name_type: String,
        /// Serialized value bytes at removal time (needed to derive DOF child id).
        value_bytes: Option<Vec<u8>>,
        /// Value type name at removal time.
        value_type: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct ResolvedDynamicField {
    pub value_type: String,
    pub value_bytes: Vec<u8>,
}

pub trait DynamicFieldResolver: Send + Sync {
    fn get_dynamic_field(
        &self,
        object_id: &str,
        name_type: &str,
        name_bytes: &[u8],
    ) -> Result<Option<ResolvedDynamicField>, String>;
}

/// Derive the canonical object id of the Field object that backs a dynamic
/// field.
///
/// The name **type** is part of the commitment. BCS payloads alone are not
/// injective across types (`u64(1)` and `vector<u8>[1]` share the same bytes),
/// so hashing only the payload would let two different Move-visible fields
/// collide on one object id.
pub fn dynamic_field_object_id(parent_id: &str, name_type: &str, name_bytes: &[u8]) -> String {
    let parent_bytes = AccountAddress::from_hex_literal(parent_id)
        .map(|parent| parent.to_vec())
        .unwrap_or_else(|_| parent_id.as_bytes().to_vec());
    let parent_len = (parent_bytes.len() as u64).to_le_bytes();
    let name_type_len = (name_type.len() as u64).to_le_bytes();
    let name_len = (name_bytes.len() as u64).to_le_bytes();
    let digest = kanari_crypto::hash_data_blake3_chunks_array(&[
        b"kanari::dynamic-field::object-id::v2",
        &parent_len,
        &parent_bytes,
        &name_type_len,
        name_type.as_bytes(),
        &name_len,
        name_bytes,
    ]);
    kanari_types::object::object_id_from_address_bytes(&digest)
        .expect("blake3 digest is exactly 32 bytes")
}

pub fn dynamic_field_type_name(name_type: &str, value_type: &str) -> String {
    format!("0x2::dynamic_field::Field<{name_type}, {value_type}>")
}

#[derive(Tid, Clone, Default)]
pub struct DynamicFieldStorageExt {
    resolver: Option<Arc<dyn DynamicFieldResolver>>,
}

impl DynamicFieldStorageExt {
    pub fn new(resolver: Arc<dyn DynamicFieldResolver>) -> Self {
        Self { resolver: Some(resolver) }
    }

    fn get_dynamic_field(
        &self,
        object_id: &str,
        name_type: &str,
        name_bytes: &[u8],
    ) -> Result<Option<ResolvedDynamicField>, String> {
        match &self.resolver {
            Some(resolver) => resolver.get_dynamic_field(object_id, name_type, name_bytes),
            None => Ok(None),
        }
    }
}

#[derive(Clone, Debug)]
struct FieldLocation {
    object_id: String,
    name_bytes: Vec<u8>,
    name_type: String,
}

#[derive(Clone, Debug)]
struct ValueSpec {
    layout: MoveTypeLayout,
    type_name: String,
}

struct BorrowRequest {
    location: FieldLocation,
    value_spec: ValueSpec,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DynamicFieldState {
    Clean,
    Dirty,
    Deleted,
}

struct CachedDynamicField {
    location: FieldLocation,
    value_spec: ValueSpec,
    wrapper: GlobalValue,
    last_value_bytes: Vec<u8>,
    existed_before_tx: bool,
    state: DynamicFieldState,
}

impl CachedDynamicField {
    fn new(
        location: FieldLocation,
        value_spec: ValueSpec,
        value: Value,
        value_bytes: Vec<u8>,
        existed_before_tx: bool,
        state: DynamicFieldState,
    ) -> PartialVMResult<Self> {
        // Propagate the VM error instead of panicking: hand-crafted bytecode
        // or a corrupt stored value must abort the transaction, not unwind
        // into the VM.
        Ok(Self {
            location,
            value_spec,
            wrapper: GlobalValue::cached(Value::struct_(Struct::pack([value])))?,
            last_value_bytes: value_bytes,
            existed_before_tx,
            state,
        })
    }

    fn borrow_ref(&self) -> PartialVMResult<Value> {
        self.wrapper
            .borrow_global()?
            .value_as::<move_vm_types::values::StructRef>()?
            .borrow_field(0)
    }

    fn read_value(&self) -> PartialVMResult<Value> {
        self.borrow_ref()?.value_as::<Reference>()?.read_ref()
    }

    fn serialize_current_value(&self) -> Option<Vec<u8>> {
        self.read_value()
            .ok()?
            .simple_serialize(&self.value_spec.layout)
            .or_else(|| Some(self.last_value_bytes.clone()))
    }
}

#[derive(Tid, Default)]
pub struct DynamicFieldsExt {
    fields: BTreeMap<String, CachedDynamicField>,
}

impl DynamicFieldsExt {
    fn field_key(location: &FieldLocation) -> String {
        // The name type participates in the durable field id, so it must also
        // participate in the in-transaction cache key: different name types can
        // serialize to identical payload bytes (e.g. `u64` vs `vector<u8>`).
        format!(
            "{}:{}:{}",
            location.object_id,
            location.name_type,
            hex::encode(&location.name_bytes)
        )
    }

    fn cached_exists(&self, location: &FieldLocation) -> Option<bool> {
        self.fields
            .get(&Self::field_key(location))
            .map(|entry| entry.state != DynamicFieldState::Deleted)
    }

    fn insert(&mut self, entry: CachedDynamicField) {
        self.fields.insert(Self::field_key(&entry.location), entry);
    }

    fn get_mut(&mut self, location: &FieldLocation) -> Option<&mut CachedDynamicField> {
        self.fields.get_mut(&Self::field_key(location))
    }

    /// Live cached value type name for `location`.
    ///
    /// Returns `None` when nothing is cached, `Some(None)` when the field was
    /// removed in this transaction, and `Some(Some(type_name))` for a live
    /// field. Read-only: never inserts, so a mismatched type probe cannot
    /// poison later typed borrows.
    fn cached_type_name(&self, location: &FieldLocation) -> Option<Option<String>> {
        self.fields.get(&Self::field_key(location)).map(|entry| {
            if entry.state == DynamicFieldState::Deleted {
                None
            } else {
                Some(entry.value_spec.type_name.clone())
            }
        })
    }

    /// Live cached value bytes for `location`, shaped like
    /// [`Self::cached_type_name`].
    fn cached_value_bytes(&self, location: &FieldLocation) -> Option<Option<Vec<u8>>> {
        self.fields.get(&Self::field_key(location)).map(|entry| {
            if entry.state == DynamicFieldState::Deleted {
                None
            } else {
                Some(
                    entry
                        .serialize_current_value()
                        .unwrap_or_else(|| entry.last_value_bytes.clone()),
                )
            }
        })
    }

    pub fn take_all(&mut self) -> Vec<DynamicFieldOp> {
        let mut ops = Vec::new();

        for (_, entry) in std::mem::take(&mut self.fields) {
            match entry.state {
                DynamicFieldState::Deleted => {
                    if entry.existed_before_tx {
                        let value_bytes = entry
                            .serialize_current_value()
                            .or_else(|| Some(entry.last_value_bytes.clone()));
                        ops.push(DynamicFieldOp::Remove {
                            object_id: entry.location.object_id,
                            name_bytes: entry.location.name_bytes,
                            name_type: entry.location.name_type,
                            value_bytes,
                            value_type: Some(entry.value_spec.type_name.clone()),
                        });
                    }
                }
                DynamicFieldState::Dirty => {
                    if let Some(value_bytes) = entry.serialize_current_value() {
                        ops.push(DynamicFieldOp::Add {
                            object_id: entry.location.object_id,
                            name_bytes: entry.location.name_bytes,
                            name_type: entry.location.name_type,
                            value_type: entry.value_spec.type_name,
                            value_bytes,
                        });
                    }
                }
                DynamicFieldState::Clean => {}
            }
        }

        ops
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

fn type_layout(context: &mut NativeContext, ty: &Type) -> PartialVMResult<MoveTypeLayout> {
    match context.type_to_type_layout(ty) {
        Ok(Some(layout)) => Ok(layout),
        _ => Err(PartialVMError::new(StatusCode::TYPE_RESOLUTION_FAILURE)),
    }
}

fn type_string(context: &mut NativeContext, ty: &Type) -> PartialVMResult<String> {
    Ok(format!("{}", context.type_to_type_tag(ty)?))
}

fn serialize_arg_with_layout(value: &Value, layout: &MoveTypeLayout) -> PartialVMResult<Vec<u8>> {
    value
        .simple_serialize(layout)
        .ok_or_else(|| PartialVMError::new(StatusCode::VALUE_SERIALIZATION_ERROR))
}

fn pop_name_arg(arguments: &mut VecDeque<Value>) -> PartialVMResult<Value> {
    arguments.pop_back().ok_or_else(|| {
        PartialVMError::new(StatusCode::NUMBER_OF_ARGUMENTS_MISMATCH)
            .with_message("Missing dynamic field name argument".to_string())
    })
}

fn parse_field_location(
    context: &mut NativeContext,
    name_ty: &Type,
    uid_ref: Reference,
    name: Value,
) -> PartialVMResult<FieldLocation> {
    let object_id = object_id_from_uid_ref(uid_ref)?;
    let name_layout = type_layout(context, name_ty)?;
    let name_bytes = serialize_arg_with_layout(&name, &name_layout)?;
    let name_type = type_string(context, name_ty)?;
    Ok(FieldLocation { object_id, name_bytes, name_type })
}

fn parse_value_spec(context: &mut NativeContext, value_ty: &Type) -> PartialVMResult<ValueSpec> {
    Ok(ValueSpec {
        layout: type_layout(context, value_ty)?,
        type_name: type_string(context, value_ty)?,
    })
}

fn parse_borrow_request(
    context: &mut NativeContext,
    ty_args: &[Type],
    arguments: &mut VecDeque<Value>,
) -> PartialVMResult<BorrowRequest> {
    let name = pop_name_arg(arguments)?;
    let uid_ref = pop_arg!(arguments, Reference);

    Ok(BorrowRequest {
        location: parse_field_location(context, &ty_args[0], uid_ref, name)?,
        value_spec: parse_value_spec(context, &ty_args[1])?,
    })
}

fn parse_exists_location(
    context: &mut NativeContext,
    name_ty: &Type,
    arguments: &mut VecDeque<Value>,
) -> PartialVMResult<FieldLocation> {
    let name = pop_name_arg(arguments)?;
    let uid_ref = pop_arg!(arguments, Reference);
    parse_field_location(context, name_ty, uid_ref, name)
}

fn load_from_resolver(
    context: &mut NativeContext,
    location: &FieldLocation,
) -> PartialVMResult<Option<ResolvedDynamicField>> {
    crate::native_ext::with_ext_mut_or_default::<DynamicFieldStorageExt, _>(context, |ext| {
        ext.get_dynamic_field(&location.object_id, &location.name_type, &location.name_bytes)
    })
    .unwrap_or(Ok(None))
    .map_err(|error| {
        PartialVMError::new(StatusCode::STORAGE_ERROR)
            .with_message(format!("Failed to load dynamic field: {error}"))
    })
}

fn field_exists(context: &mut NativeContext, location: &FieldLocation) -> PartialVMResult<bool> {
    let mut cached = None;
    crate::native_ext::with_ext_mut_or_default::<DynamicFieldsExt, _>(context, |ext| {
        cached = ext.cached_exists(location);
    });

    match cached {
        Some(exists) => Ok(exists),
        None => Ok(load_from_resolver(context, location)?.is_some()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldLookup {
    Found,
    Missing,
    TypeMismatch,
}

fn ensure_field_loaded(
    context: &mut NativeContext,
    location: &FieldLocation,
    value_spec: &ValueSpec,
    gas_per_byte: InternalGasPerByte,
) -> PartialVMResult<FieldLookup> {
    let mut cached_state: Option<(bool, Option<String>)> = None;
    crate::native_ext::with_ext_mut_or_default::<DynamicFieldsExt, _>(context, |ext| {
        if let Some(entry) = ext.fields.get(&DynamicFieldsExt::field_key(location)) {
            cached_state = Some((
                entry.state != DynamicFieldState::Deleted,
                Some(entry.value_spec.type_name.clone()),
            ));
        }
    });
    if let Some((exists, cached_type)) = cached_state {
        if !exists {
            return Ok(FieldLookup::Missing);
        }
        return if cached_type.as_deref() == Some(value_spec.type_name.as_str()) {
            Ok(FieldLookup::Found)
        } else {
            Ok(FieldLookup::TypeMismatch)
        };
    }

    let Some(field) = load_from_resolver(context, location)? else {
        return Ok(FieldLookup::Missing);
    };
    if field.value_type != value_spec.type_name {
        return Ok(FieldLookup::TypeMismatch);
    }
    // Charge for the value bytes before deserializing them: borrow-like
    // natives previously charged only for the (small) name, so repeatedly
    // loading large stored values was nearly free beyond the base fee.
    // (Manual charge_gas here: the early-exit macro returns NativeResult,
    // which does not match this helper's bool result.)
    if !context.charge_gas(gas_per_byte * NumBytes::new(field.value_bytes.len() as u64)) {
        return Err(PartialVMError::new(StatusCode::ABORTED)
            .with_sub_status(move_core_types::vm_status::sub_status::NFE_OUT_OF_GAS));
    }
    let Some(value) = Value::simple_deserialize(&field.value_bytes, &value_spec.layout) else {
        // Stored bytes do not match the requested layout/type. Report as type mismatch
        // (not missing) to avoid silently masking corruption/type confusion.
        return Ok(FieldLookup::TypeMismatch);
    };

    let mut build_error = None;
    crate::native_ext::with_ext_mut_or_default::<DynamicFieldsExt, _>(context, |ext| {
        match CachedDynamicField::new(
            location.clone(),
            value_spec.clone(),
            value,
            field.value_bytes,
            true,
            DynamicFieldState::Clean,
        ) {
            Ok(cached) => ext.insert(cached),
            Err(error) => build_error = Some(error),
        }
    });
    if let Some(error) = build_error {
        return Err(error);
    }
    Ok(FieldLookup::Found)
}

fn with_live_field<R>(
    context: &mut NativeContext,
    location: &FieldLocation,
    value_spec: &ValueSpec,
    gas_per_byte: InternalGasPerByte,
    on_hit: impl FnOnce(&mut CachedDynamicField) -> PartialVMResult<R>,
) -> PartialVMResult<Result<R, u64>> {
    match ensure_field_loaded(context, location, value_spec, gas_per_byte)? {
        FieldLookup::Found => {}
        FieldLookup::Missing => return Ok(Err(E_FIELD_DOES_NOT_EXIST)),
        FieldLookup::TypeMismatch => return Ok(Err(E_FIELD_TYPE_MISMATCH)),
    }

    let mut result = None;
    let mut error = None;
    crate::native_ext::with_ext_mut_or_default::<DynamicFieldsExt, _>(context, |ext| {
        if let Some(entry) = ext.get_mut(location)
            && entry.state != DynamicFieldState::Deleted
        {
            if entry.value_spec.type_name != value_spec.type_name {
                result = Some(Err(E_FIELD_TYPE_MISMATCH));
                return;
            }
            match on_hit(entry) {
                Ok(value) => result = Some(Ok(value)),
                Err(err) => error = Some(err),
            }
        } else {
            result = Some(Err(E_FIELD_DOES_NOT_EXIST));
        }
    });

    if let Some(err) = error {
        return Err(err);
    }

    Ok(result.unwrap_or(Err(E_FIELD_DOES_NOT_EXIST)))
}

pub fn make_all(gas_params: GasParameters) -> impl Iterator<Item = (String, NativeFunction)> {
    let per_byte = gas_params.per_byte;
    let add_gas = (gas_params.add, per_byte);
    let borrow_gas = (gas_params.borrow, per_byte);
    let borrow_mut_gas = (gas_params.borrow_mut, per_byte);
    let remove_gas = (gas_params.remove, per_byte);
    let exists_gas = (gas_params.exists_, per_byte);
    let exists_with_type_gas = (gas_params.exists_with_type, per_byte);
    let field_id_gas = (gas_params.field_id, per_byte);

    let add: NativeFunction =
        Arc::new(move |context, ty_args, args| native_add(add_gas, context, ty_args, args));
    let borrow_mut: NativeFunction = Arc::new(move |context, ty_args, args| {
        native_borrow_mut(borrow_mut_gas, context, ty_args, args)
    });
    let borrow: NativeFunction =
        Arc::new(move |context, ty_args, args| native_borrow(borrow_gas, context, ty_args, args));
    let remove: NativeFunction =
        Arc::new(move |context, ty_args, args| native_remove(remove_gas, context, ty_args, args));
    let exists_: NativeFunction =
        Arc::new(move |context, ty_args, args| native_exists_(exists_gas, context, ty_args, args));
    let exists_with_type: NativeFunction = Arc::new(move |context, ty_args, args| {
        native_exists_with_type(exists_with_type_gas, context, ty_args, args)
    });
    let field_id: NativeFunction = Arc::new(move |context, ty_args, args| {
        native_field_id(field_id_gas, context, ty_args, args)
    });

    make_module_natives([
        ("add", add),
        ("borrow_mut", borrow_mut),
        ("borrow", borrow),
        ("remove", remove),
        ("exists_", exists_),
        ("exists_with_type", exists_with_type),
        ("field_id", field_id),
    ])
}

fn native_add(
    gas_params: (InternalGas, InternalGasPerByte),
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut arguments: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    use move_vm_types::natives::function::NativeResult as NR;

    let (gas_base, gas_per_byte) = gas_params;
    native_charge_gas_early_exit!(context, gas_base);
    expect_native_signature(arguments.len(), 3, ty_args.len(), 2)?;

    let value = arguments.pop_back().ok_or_else(|| {
        PartialVMError::new(StatusCode::NUMBER_OF_ARGUMENTS_MISMATCH)
            .with_message("Missing dynamic field value argument".to_string())
    })?;
    let name = pop_name_arg(&mut arguments)?;
    let uid_ref = pop_arg!(arguments, Reference);

    let location = parse_field_location(context, &ty_args[0], uid_ref, name)?;
    let value_spec = parse_value_spec(context, &ty_args[1])?;
    let value_bytes = serialize_arg_with_layout(&value, &value_spec.layout)?;
    // Size-dependent charge after sizes are known, before any state effect.
    native_charge_gas_early_exit!(
        context,
        gas_per_byte * NumBytes::new((location.name_bytes.len() + value_bytes.len()) as u64)
    );

    if field_exists(context, &location)? {
        return Ok(NR::err(context.gas_used(), E_FIELD_ALREADY_EXISTS));
    }

    let mut build_error = None;
    crate::native_ext::with_ext_mut_or_default::<DynamicFieldsExt, _>(context, |ext| {
        match CachedDynamicField::new(
            location,
            value_spec,
            value,
            value_bytes,
            false,
            DynamicFieldState::Dirty,
        ) {
            Ok(cached) => ext.insert(cached),
            Err(error) => build_error = Some(error),
        }
    });
    if let Some(error) = build_error {
        return Err(error);
    }

    Ok(NR::ok(context.gas_used(), SmallVec::new()))
}

#[derive(Clone, Copy)]
enum BorrowOp {
    Borrow,
    BorrowMut,
    Remove,
}

/// Shared implementation for borrow / borrow_mut / remove: identical
/// parse + charge prologue, differing only in the live-field closure.
fn native_borrow_impl(
    op: BorrowOp,
    gas_params: (InternalGas, InternalGasPerByte),
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut arguments: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    use move_vm_types::natives::function::NativeResult as NR;

    let (gas_base, gas_per_byte) = gas_params;
    native_charge_gas_early_exit!(context, gas_base);
    expect_native_signature(arguments.len(), 2, ty_args.len(), 2)?;

    let request = parse_borrow_request(context, &ty_args, &mut arguments)?;
    native_charge_gas_early_exit!(
        context,
        gas_per_byte * NumBytes::new(request.location.name_bytes.len() as u64)
    );
    let result =
        with_live_field(context, &request.location, &request.value_spec, gas_per_byte, |entry| {
            match op {
                BorrowOp::Borrow => entry.borrow_ref(),
                BorrowOp::BorrowMut => {
                    entry.state = DynamicFieldState::Dirty;
                    entry.borrow_ref()
                }
                BorrowOp::Remove => {
                    let value = entry.read_value()?;
                    entry.state = DynamicFieldState::Deleted;
                    Ok(value)
                }
            }
        })?;

    match result {
        Ok(value) => Ok(NR::ok(context.gas_used(), SmallVec::from([value]))),
        Err(code) => Ok(NR::err(context.gas_used(), code)),
    }
}

fn native_borrow_mut(
    gas_params: (InternalGas, InternalGasPerByte),
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    arguments: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    native_borrow_impl(BorrowOp::BorrowMut, gas_params, context, ty_args, arguments)
}

fn native_borrow(
    gas_params: (InternalGas, InternalGasPerByte),
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    arguments: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    native_borrow_impl(BorrowOp::Borrow, gas_params, context, ty_args, arguments)
}

fn native_remove(
    gas_params: (InternalGas, InternalGasPerByte),
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    arguments: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    native_borrow_impl(BorrowOp::Remove, gas_params, context, ty_args, arguments)
}

fn native_exists_(
    gas_params: (InternalGas, InternalGasPerByte),
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut arguments: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    use move_vm_types::natives::function::NativeResult as NR;

    let (gas_base, gas_per_byte) = gas_params;
    native_charge_gas_early_exit!(context, gas_base);
    expect_native_signature(arguments.len(), 2, ty_args.len(), 1)?;

    let location = parse_exists_location(context, &ty_args[0], &mut arguments)?;
    native_charge_gas_early_exit!(
        context,
        gas_per_byte * NumBytes::new(location.name_bytes.len() as u64)
    );
    Ok(NR::ok(context.gas_used(), SmallVec::from([Value::bool(field_exists(context, &location)?)])))
}

fn native_exists_with_type(
    gas_params: (InternalGas, InternalGasPerByte),
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut arguments: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    use move_vm_types::natives::function::NativeResult as NR;

    let (gas_base, gas_per_byte) = gas_params;
    native_charge_gas_early_exit!(context, gas_base);
    expect_native_signature(arguments.len(), 2, ty_args.len(), 2)?;

    let value_spec = parse_value_spec(context, &ty_args[1])?;
    let location = parse_exists_location(context, &ty_args[0], &mut arguments)?;
    native_charge_gas_early_exit!(
        context,
        gas_per_byte * NumBytes::new(location.name_bytes.len() as u64)
    );

    // Prefer the exact type recorded for live cached fields; otherwise probe
    // the durable bytes against the requested layout. Both paths are
    // read-only (no cache insert), so a mismatched probe cannot poison later
    // typed borrows. Same-layout, different-type values can report true from
    // cold storage; callers needing exactness must `borrow` (which checks the
    // recorded type name).
    let mut cached: Option<Option<String>> = None;
    crate::native_ext::with_ext_mut_or_default::<DynamicFieldsExt, _>(context, |ext| {
        cached = ext.cached_type_name(&location);
    });
    let matched = match cached {
        Some(Some(type_name)) => type_name == value_spec.type_name,
        Some(None) => false,
        None => load_from_resolver(context, &location)?
            .is_some_and(|field| field.value_type == value_spec.type_name),
    };

    Ok(NR::ok(context.gas_used(), SmallVec::from([Value::bool(matched)])))
}

fn native_field_id(
    gas_params: (InternalGas, InternalGasPerByte),
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut arguments: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    use move_vm_types::natives::function::NativeResult as NR;

    let (gas_base, gas_per_byte) = gas_params;
    native_charge_gas_early_exit!(context, gas_base);
    expect_native_signature(arguments.len(), 2, ty_args.len(), 1)?;

    let location = parse_exists_location(context, &ty_args[0], &mut arguments)?;
    native_charge_gas_early_exit!(
        context,
        gas_per_byte * NumBytes::new(location.name_bytes.len() as u64)
    );

    let mut cached: Option<Option<Vec<u8>>> = None;
    crate::native_ext::with_ext_mut_or_default::<DynamicFieldsExt, _>(context, |ext| {
        cached = ext.cached_value_bytes(&location);
    });
    let value_bytes = match cached {
        Some(cached_bytes) => cached_bytes,
        None => load_from_resolver(context, &location)?.map(|field| field.value_bytes),
    };

    match value_bytes {
        Some(bytes) => {
            // Dynamic object field values are objects (`key`), whose BCS must
            // start with the 32-byte UID (enforced for new packages by the
            // publish-time UID-first rule for `key` structs).
            let Some(child_bytes) = bytes.get(..AccountAddress::LENGTH) else {
                return Ok(NR::err(context.gas_used(), E_INVALID_CHILD_ID));
            };
            let addr = AccountAddress::from_bytes(child_bytes).map_err(|_| {
                PartialVMError::new(StatusCode::STORAGE_ERROR).with_message(
                    "Dynamic field value holds a malformed child object id".to_string(),
                )
            })?;
            Ok(NR::ok(context.gas_used(), SmallVec::from([Value::address(addr)])))
        }
        None => Ok(NR::err(context.gas_used(), E_FIELD_DOES_NOT_EXIST)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARENT: &str = "0x0000000000000000000000000000000000000000000000000000000000000403";

    #[test]
    fn field_id_commits_to_name_type_not_just_payload() {
        // `u64(1)` and `vector<u8>[1]` serialize to the same bytes; the field
        // id must still differ or two Move-visible fields would alias.
        let payload = [1u8];
        let by_u64 = dynamic_field_object_id(PARENT, "u64", &payload);
        let by_bytes = dynamic_field_object_id(PARENT, "vector<u8>", &payload);
        assert_ne!(by_u64, by_bytes, "name type must participate in the derived field id");
    }

    #[test]
    fn cache_key_distinguishes_name_types_with_equal_payloads() {
        // `u64` and `vector<u8>` can serialize to identical payload bytes; the
        // in-transaction cache key must still separate them (the durable field
        // id commits to the name type too).
        let payload = vec![7u8, 6, 5, 4, 3, 2, 1];
        let by_u64 = FieldLocation {
            object_id: PARENT.to_string(),
            name_bytes: payload.clone(),
            name_type: "u64".to_string(),
        };
        let by_bytes = FieldLocation {
            object_id: PARENT.to_string(),
            name_bytes: payload,
            name_type: "vector<u8>".to_string(),
        };
        assert_ne!(DynamicFieldsExt::field_key(&by_u64), DynamicFieldsExt::field_key(&by_bytes));
    }

    #[test]
    fn field_id_is_deterministic_and_parent_scoped() {
        let a = dynamic_field_object_id(PARENT, "u64", &[7, 0, 0, 0, 0, 0, 0, 0]);
        let b = dynamic_field_object_id(PARENT, "u64", &[7, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(a, b);

        let other_parent = "0x0000000000000000000000000000000000000000000000000000000000000404";
        let c = dynamic_field_object_id(other_parent, "u64", &[7, 0, 0, 0, 0, 0, 0, 0]);
        assert_ne!(a, c, "the same field on another parent must not alias");
    }

    #[test]
    fn field_type_name_preserves_both_type_arguments() {
        assert_eq!(
            dynamic_field_type_name("u64", "0x2::coin::Coin<0x2::kanari::KANARI>"),
            "0x2::dynamic_field::Field<u64, 0x2::coin::Coin<0x2::kanari::KANARI>>"
        );
    }
}
