// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Layout-driven decoding of locked `Coin<T>`/`Balance<T>` values inside
//! holder objects, for supply inventory computation.

use super::supply_balances::{LockedKind, LockedValue, ModuleCache, ResolvedType};
use super::{
    AccountAddress, BTreeSet, CoinModule, Context, FromStr, KanariUnwrapExt, Result, StateManager,
    StructTag, ensure,
};
use anyhow::bail;
use kanari_types::layout::MOVE_UID_BYTES;
use kanari_types::stdlib::OptionModule;
use move_binary_format::file_format::{CompiledModule, SignatureToken, StructFieldInformation};
use move_core_types::identifier::Identifier;
use move_core_types::language_storage::TypeTag;

/// Move itself refuses types with more than `MAX_TYPE_INSTANTIATION_NODES`
/// (128) nodes, so a lower decode limit would reject valid holders. Keep a
/// fixed bound well above that for layout recursion (struct fields add a
/// level per field, not just per type node).
const MAX_DECODE_DEPTH: usize = 256;
/// Byte budget for one decoded vector. A `vector<u8>` field holding an
/// ordinary blob easily exceeds a million elements, so element count alone
/// is not a size bound. The cursor is monotonic, so this also bounds total
/// work across nested vectors.
const MAX_VECTOR_BYTES: usize = 64 * 1024 * 1024;
/// Element cap for zero-sized element layouts, where the byte budget cannot
/// bound the number of loop iterations.
const MAX_ZERO_SIZED_VECTOR_ELEMENTS: usize = 1_000_000;
/// Total layout-node budget for one holder decode. Per-vector caps alone do
/// not bound nested vectors of zero-sized elements (the product of lengths can
/// be enormous while the serialized bytes stay small).
const MAX_DECODE_STEPS: usize = 10_000_000;

struct DecodeBudget {
    remaining: usize,
}

impl DecodeBudget {
    fn new() -> Self {
        Self { remaining: MAX_DECODE_STEPS }
    }

    fn charge(&mut self) -> Result<()> {
        ensure!(self.remaining > 0, "Move layout decode exceeded {MAX_DECODE_STEPS} steps");
        self.remaining -= 1;
        Ok(())
    }
}

/// Rewrite embedded-`Balance`/mint-authority identities (raw amount bytes at
/// decode time) into holder-scoped unique identities. Equal amounts in
/// different holders — or in different fields of the same holder — are
/// distinct physical values and must each be counted; identity by amount
/// alone undercounts locked supply or collapses two authorities into one and
/// fails strict validation. The occurrence counter follows deterministic
/// layout-walk order.
fn namespace_balance_identities(object_id: &str, values: &mut [LockedValue]) {
    let mut occurrence = 0u64;
    for value in values.iter_mut() {
        match value.kind {
            LockedKind::Balance => {
                value.identity = format!("{object_id}:balance:{occurrence}").into_bytes();
                occurrence += 1;
            }
            // Two Supply/TreasuryCap objects with an equal total are still
            // two authorities: the raw total bytes are not an identity.
            LockedKind::Supply | LockedKind::TreasuryCap => {
                value.identity = format!("{object_id}:authority:{occurrence}").into_bytes();
                occurrence += 1;
            }
            LockedKind::Coin => {}
        }
    }
}

impl StateManager {
    pub(super) fn decode_locked_values(
        &self,
        object_id: &str,
        type_name: &str,
        data: &[u8],
        holder_types: &BTreeSet<String>,
        cache: &mut ModuleCache,
    ) -> Result<Vec<LockedValue>> {
        let struct_tag = StructTag::from_str(type_name).context("Malformed holder object type")?;
        let tag = TypeTag::Struct(Box::new(struct_tag));
        let layout = self.resolve_type_tag(&tag, cache, 0)?;
        let mut values = Vec::new();
        let mut budget = DecodeBudget::new();
        let consumed = self.read_layout(&layout, data, 0, &mut values, &mut budget)?;
        ensure!(
            consumed == data.len(),
            "Holder object {object_id} has {} trailing bytes after layout decode",
            data.len() - consumed
        );
        for value in &values {
            // No allow-list: the layout decode is type-accurate, and a holder
            // may legitimately carry concrete coins unrelated to its type
            // parameters (e.g. a fee vault holding KANARI). Rejecting them
            // halted checkpoint production for valid state.
            let _ = (&holder_types, value);
        }
        namespace_balance_identities(object_id, &mut values);
        Ok(values)
    }

    pub(super) fn decode_dynamic_field_locked_values(
        &self,
        object_id: &str,
        type_name: &str,
        data: &[u8],
        _holder_types: &BTreeSet<String>,
        cache: &mut ModuleCache,
    ) -> Result<Vec<LockedValue>> {
        let struct_tag = StructTag::from_str(type_name).context("Malformed dynamic-field type")?;
        ensure!(
            struct_tag.type_params.len() == 2,
            "Dynamic-field Field expects two type parameters"
        );
        let name_layout = self.resolve_type_tag(&struct_tag.type_params[0], cache, 0)?;
        let value_layout = self.resolve_type_tag(&struct_tag.type_params[1], cache, 0)?;
        let mut values = Vec::new();
        let name_start = read_fixed(data, 0, MOVE_UID_BYTES)?;
        let mut budget = DecodeBudget::new();
        let value_start =
            self.read_layout(&name_layout, data, name_start, &mut values, &mut budget)?;
        // A dynamic OBJECT field's value is materialized as its own child
        // object and counted there: decoding the embedded copy here too would
        // count every embedded Balance/Coin twice (and could mask an equal
        // loss). Still decode it to validate the layout and trailing bytes,
        // but discard the values.
        let is_object_field = crate::dynamic_object::is_dynamic_object_field_name_type(
            &struct_tag.type_params[0].to_string(),
        );
        let mut discarded = Vec::new();
        let sink = if is_object_field { &mut discarded } else { &mut values };
        let consumed = self.read_layout(&value_layout, data, value_start, sink, &mut budget)?;
        ensure!(
            consumed == data.len(),
            "Dynamic-field object {object_id} has {} trailing bytes after layout decode",
            data.len() - consumed
        );
        // Do not enforce the holder allow-list here: a dynamic field's value
        // type is authoritative, and concrete coins nested inside it (e.g.
        // `Field<u64, Escrow>` where `Escrow` holds `Coin<KANARI>`) are not
        // type parameters of the Field itself.
        namespace_balance_identities(object_id, &mut values);
        Ok(values)
    }

    pub(super) fn resolve_type_tag(
        &self,
        tag: &TypeTag,
        cache: &mut ModuleCache,
        depth: usize,
    ) -> Result<ResolvedType> {
        ensure!(depth <= MAX_DECODE_DEPTH, "Move layout nesting too deep");
        match tag {
            TypeTag::Bool => Ok(ResolvedType::Bool),
            TypeTag::U8 => Ok(ResolvedType::U8),
            TypeTag::U16 => Ok(ResolvedType::U16),
            TypeTag::U32 => Ok(ResolvedType::U32),
            TypeTag::U64 => Ok(ResolvedType::U64),
            TypeTag::U128 => Ok(ResolvedType::U128),
            TypeTag::U256 => Ok(ResolvedType::U256),
            TypeTag::Address | TypeTag::Signer => Ok(ResolvedType::Address),
            TypeTag::Vector(inner) => Ok(ResolvedType::Vector(Box::new(self.resolve_type_tag(
                inner,
                cache,
                depth + 1,
            )?))),
            TypeTag::Struct(struct_tag) => {
                let compiled =
                    self.load_module(struct_tag.address, struct_tag.module.as_str(), cache)?;
                let definition = compiled
                    .struct_defs()
                    .iter()
                    .find(|definition| {
                        let handle = compiled.struct_handle_at(definition.struct_handle);
                        compiled.identifier_at(handle.name).as_str() == struct_tag.name.as_str()
                    })
                    .with_context(|| {
                        format!(
                            "Struct {}::{}::{} is not published",
                            struct_tag.address, struct_tag.module, struct_tag.name
                        )
                    })?;
                let handle = compiled.struct_handle_at(definition.struct_handle);
                ensure!(
                    handle.type_parameters.len() == struct_tag.type_params.len(),
                    "Struct {}::{}::{} has an unexpected number of type parameters",
                    struct_tag.address,
                    struct_tag.module,
                    struct_tag.name
                );
                let params = struct_tag
                    .type_params
                    .iter()
                    .zip(&handle.type_parameters)
                    .map(|(tag, parameter)| {
                        if parameter.is_phantom {
                            Ok(ResolvedType::Opaque(tag.clone()))
                        } else {
                            self.resolve_type_tag(tag, cache, depth + 1)
                        }
                    })
                    .collect::<Result<Vec<_>>>()?;
                self.resolve_struct_type(
                    struct_tag.address,
                    struct_tag.module.as_str(),
                    struct_tag.name.as_str(),
                    params,
                    cache,
                    depth + 1,
                )
            }
        }
    }

    pub(super) fn load_module(
        &self,
        address: AccountAddress,
        module_name: &str,
        cache: &mut ModuleCache,
    ) -> Result<CompiledModule> {
        let key = (address, module_name.to_string());
        if let Some(compiled) = cache.get(&key) {
            return Ok(compiled.clone());
        }
        let module_key = crate::common::keys::module_key(&address, module_name);
        let bytes = self
            .load_internal::<Vec<u8>>(module_key.as_bytes())?
            .with_context(|| format!("Published module {module_key} is missing"))?;
        let compiled = CompiledModule::deserialize_with_defaults(&bytes)
            .with_context(|| format!("Malformed published module {module_key}"))?;
        cache.insert(key, compiled.clone());
        Ok(compiled)
    }

    pub(super) fn resolve_struct_type(
        &self,
        address: AccountAddress,
        module_name: &str,
        struct_name: &str,
        params: Vec<ResolvedType>,
        cache: &mut ModuleCache,
        depth: usize,
    ) -> Result<ResolvedType> {
        ensure!(depth <= MAX_DECODE_DEPTH, "Move layout nesting too deep");

        // `std::option::Option<T>` is BCS `vector<T>` with length 0 or 1. It is
        // a well-known layout from kanari-types, so decoding a holder does not
        // require a separately published stdlib module object in state.
        let option_module = OptionModule::get_module_id()?;
        if address == *option_module.address()
            && module_name == OptionModule::MODULE_NAME
            && struct_name == OptionModule::OPTION_STRUCT
        {
            ensure!(params.len() == 1, "Option layout expects exactly one type parameter");
            let inner = params.into_iter().next().require("Option type parameter missing")?;
            let type_params =
                vec![inner.type_tag().context("Unsupported type parameter in Option layout")?];
            let tag = StructTag {
                address,
                module: Identifier::new(module_name).context("Invalid Option module name")?,
                name: Identifier::new(struct_name).context("Invalid Option struct name")?,
                type_params,
            };
            return Ok(ResolvedType::Option { tag, inner: Box::new(inner) });
        }

        let compiled = self.load_module(address, module_name, cache)?;
        let definition = compiled
            .struct_defs()
            .iter()
            .find(|definition| {
                let handle = compiled.struct_handle_at(definition.struct_handle);
                compiled.identifier_at(handle.name).as_str() == struct_name
            })
            .with_context(|| {
                format!("Struct {address}::{module_name}::{struct_name} is not published")
            })?;
        let handle = compiled.struct_handle_at(definition.struct_handle);
        ensure!(
            handle.type_parameters.len() == params.len(),
            "Struct {address}::{module_name}::{struct_name} expected {} type parameters, got {}",
            handle.type_parameters.len(),
            params.len()
        );
        let field_definitions = match &definition.field_information {
            StructFieldInformation::Declared(fields) => fields,
            StructFieldInformation::Native => {
                bail!(
                    "Native struct {address}::{module_name}::{struct_name} has no readable layout"
                )
            }
        };
        let mut fields = Vec::with_capacity(field_definitions.len());
        for field in field_definitions {
            fields.push(self.resolve_signature_token(
                &field.signature.0,
                &compiled,
                &params,
                cache,
                depth + 1,
            )?);
        }
        let type_params = params
            .iter()
            .map(ResolvedType::type_tag)
            .collect::<Option<Vec<_>>>()
            .context("Unsupported type parameter in holder layout")?;
        let tag = StructTag {
            address,
            module: Identifier::new(module_name).context("Invalid module name in holder layout")?,
            name: Identifier::new(struct_name).context("Invalid struct name in holder layout")?,
            type_params,
        };
        Ok(ResolvedType::Struct { tag, fields })
    }

    pub(super) fn resolve_signature_token(
        &self,
        token: &SignatureToken,
        compiled: &CompiledModule,
        params: &[ResolvedType],
        cache: &mut ModuleCache,
        depth: usize,
    ) -> Result<ResolvedType> {
        ensure!(depth <= MAX_DECODE_DEPTH, "Move layout nesting too deep");
        match token {
            SignatureToken::Bool => Ok(ResolvedType::Bool),
            SignatureToken::U8 => Ok(ResolvedType::U8),
            SignatureToken::U16 => Ok(ResolvedType::U16),
            SignatureToken::U32 => Ok(ResolvedType::U32),
            SignatureToken::U64 => Ok(ResolvedType::U64),
            SignatureToken::U128 => Ok(ResolvedType::U128),
            SignatureToken::U256 => Ok(ResolvedType::U256),
            SignatureToken::Address => Ok(ResolvedType::Address),
            SignatureToken::Vector(inner) => Ok(ResolvedType::Vector(Box::new(
                self.resolve_signature_token(inner, compiled, params, cache, depth + 1)?,
            ))),
            SignatureToken::Struct(handle_index) => {
                let handle = compiled.struct_handle_at(*handle_index);
                let module_handle = compiled.module_handle_at(handle.module);
                self.resolve_struct_type(
                    *compiled.address_identifier_at(module_handle.address),
                    compiled.identifier_at(module_handle.name).as_str(),
                    compiled.identifier_at(handle.name).as_str(),
                    Vec::new(),
                    cache,
                    depth + 1,
                )
            }
            SignatureToken::StructInstantiation(instantiation) => {
                let (handle_index, token_params) = &**instantiation;
                let resolved_params = token_params
                    .iter()
                    .map(|token| {
                        self.resolve_signature_token(token, compiled, params, cache, depth + 1)
                    })
                    .collect::<Result<Vec<_>>>()?;
                let handle = compiled.struct_handle_at(*handle_index);
                let module_handle = compiled.module_handle_at(handle.module);
                self.resolve_struct_type(
                    *compiled.address_identifier_at(module_handle.address),
                    compiled.identifier_at(module_handle.name).as_str(),
                    compiled.identifier_at(handle.name).as_str(),
                    resolved_params,
                    cache,
                    depth + 1,
                )
            }
            SignatureToken::TypeParameter(index) => params
                .get(usize::from(*index))
                .cloned()
                .with_context(|| format!("Unbound Move type parameter {index}")),
            SignatureToken::Signer
            | SignatureToken::Reference(_)
            | SignatureToken::MutableReference(_) => {
                bail!("Non-storable Move type in holder layout")
            }
        }
    }

    fn read_layout(
        &self,
        layout: &ResolvedType,
        data: &[u8],
        offset: usize,
        values: &mut Vec<LockedValue>,
        budget: &mut DecodeBudget,
    ) -> Result<usize> {
        budget.charge()?;
        match layout {
            ResolvedType::Bool | ResolvedType::U8 | ResolvedType::U16 | ResolvedType::U32 => {
                read_fixed(data, offset, fixed_size(layout))
            }
            ResolvedType::U64 | ResolvedType::U128 | ResolvedType::U256 | ResolvedType::Address => {
                read_fixed(data, offset, fixed_size(layout))
            }
            // Phantom token markers are never serialized in BCS; they only
            // carry the token tag used to recognize `Coin<T>`/`Balance<T>`.
            ResolvedType::Opaque(_) => Ok(offset),
            ResolvedType::Option { inner, .. } => {
                let (length, mut cursor) = kanari_types::bcs_codec::read_uleb128(data, offset)
                    .context("Malformed ULEB128 length")?;
                ensure!(length <= 1, "Move Option vector length must be 0 or 1");
                if length == 1 {
                    cursor = self.read_layout(inner, data, cursor, values, budget)?;
                }
                Ok(cursor)
            }
            ResolvedType::Vector(inner) => {
                let (length, mut cursor) = kanari_types::bcs_codec::read_uleb128(data, offset)
                    .context("Malformed ULEB128 length")?;
                let mut decoded_bytes = 0usize;
                for index in 0..length {
                    let element_start = cursor;
                    cursor = self.read_layout(inner, data, cursor, values, budget)?;
                    decoded_bytes = decoded_bytes.saturating_add(cursor - element_start);
                    ensure!(
                        decoded_bytes <= MAX_VECTOR_BYTES,
                        "Move vector exceeds {MAX_VECTOR_BYTES} decoded bytes"
                    );
                    if cursor == element_start {
                        ensure!(
                            index < MAX_ZERO_SIZED_VECTOR_ELEMENTS,
                            "Move vector has too many zero-sized elements: {length}"
                        );
                    }
                }
                Ok(cursor)
            }
            ResolvedType::Struct { tag, fields } => {
                if let Some(kind) = layout.locked_kind() {
                    // Only struct-instantiated token types can carry supply
                    // authority (a cap or Supply is always for a struct type).
                    // Primitive/vector instantiations (Coin<u64>, ...) are
                    // decoded for cursor arithmetic but never recorded -
                    // erroring on them let anyone halt the checkpoint.
                    let token_type = match kind {
                        LockedKind::Supply | LockedKind::TreasuryCap => {
                            tag.type_params.first().and_then(|param| {
                                matches!(param, TypeTag::Struct(_)).then(|| param.to_string())
                            })
                        }
                        LockedKind::Coin | LockedKind::Balance => {
                            CoinModule::token_type_from_struct_tag(tag)
                                .map(|token| CoinModule::normalize_token_type(&token))
                        }
                    };
                    let (amount, consumed, identity) = match kind {
                        LockedKind::Coin => {
                            let end = offset
                                .checked_add(
                                    kanari_types::layout::MOVE_UID_BYTES
                                        + kanari_types::layout::MOVE_U64_BYTES,
                                )
                                .require("Coin layout offset overflow")?;
                            let slice =
                                data.get(offset..end).context("Truncated embedded Coin object")?;
                            (
                                CoinModule::read_balance(slice)
                                    .context("Malformed embedded Coin balance")?,
                                end,
                                slice.to_vec(),
                            )
                        }
                        LockedKind::Balance => {
                            let value = kanari_types::layout::read_u64_at(data, offset)
                                .context("Truncated embedded Balance value")?;
                            (
                                value,
                                offset + kanari_types::layout::MOVE_U64_BYTES,
                                value.to_le_bytes().to_vec(),
                            )
                        }
                        LockedKind::Supply => {
                            let total = kanari_types::layout::read_u64_at(data, offset)
                                .context("Truncated embedded Supply total")?;
                            (
                                total,
                                offset + kanari_types::layout::MOVE_U64_BYTES,
                                total.to_le_bytes().to_vec(),
                            )
                        }
                        LockedKind::TreasuryCap => {
                            // `TreasuryCap<T> { id: UID, total_supply: u64 }`:
                            // the supply follows the 32-byte UID.
                            let supply_offset = offset
                                .checked_add(MOVE_UID_BYTES)
                                .require("TreasuryCap layout offset overflow")?;
                            let total = kanari_types::layout::read_u64_at(data, supply_offset)
                                .context("Truncated embedded TreasuryCap total")?;
                            (
                                total,
                                supply_offset + kanari_types::layout::MOVE_U64_BYTES,
                                total.to_le_bytes().to_vec(),
                            )
                        }
                    };
                    if let Some(token_type) = token_type {
                        values.push(LockedValue { kind, token_type, amount, identity });
                    }
                    return Ok(consumed);
                }
                let mut cursor = offset;
                for field in fields {
                    cursor = self.read_layout(field, data, cursor, values, budget)?;
                }
                Ok(cursor)
            }
        }
    }
}

fn read_fixed(data: &[u8], offset: usize, size: usize) -> Result<usize> {
    let end = offset.checked_add(size).require("Layout decode offset overflow")?;
    ensure!(end <= data.len(), "Truncated primitive in holder payload");
    Ok(end)
}

const fn fixed_size(layout: &ResolvedType) -> usize {
    match layout {
        ResolvedType::Bool | ResolvedType::U8 => 1,
        ResolvedType::U16 => 2,
        ResolvedType::U32 => 4,
        ResolvedType::U64 => kanari_types::layout::MOVE_U64_BYTES,
        ResolvedType::U128 => 16,
        ResolvedType::U256 => 32,
        ResolvedType::Address => kanari_types::layout::MOVE_UID_BYTES,
        _ => 0,
    }
}
