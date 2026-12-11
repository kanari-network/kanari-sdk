// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Object-derived supply: wallet-visible balances and coins locked inside holder
//! objects. Both are read from canonical `Coin<T>`/`Balance<T>` bytes; no stored
//! ledger row or separate supply table is consulted.

use super::{
    AccountAddress, BTreeMap, BTreeSet, BalanceModule, CoinModule, Context, FromStr, GAS_COIN,
    KanariUnwrapExt, OWNER_INDEX_KEY, ObjectOwnerKind, ObjectSupplyInventory, Result, StateManager,
    StoredObject, StructTag, canonical_object_id, ensure, object_key, owned_objects_key,
};
use crate::common::keys::OBJECT_INDEX_KEY;
use anyhow::bail;
use kanari_types::genesis::GenesisModule;
use kanari_types::layout::{MOVE_U64_BYTES, MOVE_UID_BYTES};
use kanari_types::object::INITIAL_OBJECT_VERSION;
use kanari_types::stdlib::OptionModule;
use move_binary_format::file_format::{CompiledModule, SignatureToken, StructFieldInformation};
use move_core_types::identifier::Identifier;
use move_core_types::language_storage::TypeTag;
use rayon::prelude::*;

const MAX_DECODE_DEPTH: usize = 64;
const MAX_VECTOR_ELEMENTS: usize = 1_000_000;

/// A resolved Move layout with generic parameters substituted.
#[derive(Clone, Debug)]
enum ResolvedType {
    Bool,
    U8,
    U16,
    U32,
    U64,
    U128,
    U256,
    Address,
    /// Phantom token marker from an object type parameter. It has no storable
    /// layout of its own and is only used to reconstruct `Coin<T>`/`Balance<T>`
    /// tags while decoding fields.
    Opaque(TypeTag),
    Vector(Box<Self>),
    /// `std::option::Option<T>` has a one-byte vector length (0 or 1) in BCS.
    Option {
        tag: StructTag,
        inner: Box<Self>,
    },
    Struct {
        tag: StructTag,
        fields: Vec<Self>,
    },
}

#[derive(Clone, Copy)]
enum LockedKind {
    Coin,
    Balance,
}

#[derive(Clone)]
struct LockedValue {
    kind: LockedKind,
    token_type: String,
    amount: u64,
    identity: Vec<u8>,
}

/// Rewrite embedded-`Balance` identities (raw amount bytes at decode time)
/// into holder-scoped unique identities. Equal amounts in different
/// holders — or in different fields of the same holder — are distinct
/// physical balances and must each be counted; identity by amount alone
/// undercounts locked supply and fails strict validation. The occurrence
/// counter follows deterministic layout-walk order.
fn namespace_balance_identities(object_id: &str, values: &mut [LockedValue]) {
    let mut occurrence = 0u64;
    for value in values.iter_mut() {
        if matches!(value.kind, LockedKind::Balance) {
            value.identity = format!("{object_id}:balance:{occurrence}").into_bytes();
            occurrence += 1;
        }
    }
}

type ModuleCache = BTreeMap<(AccountAddress, String), CompiledModule>;

impl ResolvedType {
    fn type_tag(&self) -> Option<TypeTag> {
        match self {
            Self::Bool => Some(TypeTag::Bool),
            Self::U8 => Some(TypeTag::U8),
            Self::U16 => Some(TypeTag::U16),
            Self::U32 => Some(TypeTag::U32),
            Self::U64 => Some(TypeTag::U64),
            Self::U128 => Some(TypeTag::U128),
            Self::U256 => Some(TypeTag::U256),
            Self::Address => Some(TypeTag::Address),
            Self::Opaque(tag) => Some(tag.clone()),
            Self::Vector(inner) => inner.type_tag().map(|tag| TypeTag::Vector(Box::new(tag))),
            Self::Option { tag, .. } => Some(TypeTag::Struct(Box::new(tag.clone()))),
            Self::Struct { tag, .. } => Some(TypeTag::Struct(Box::new(tag.clone()))),
        }
    }

    fn locked_kind(&self) -> Option<LockedKind> {
        let Self::Struct { tag, .. } = self else {
            return None;
        };
        if CoinModule::is_coin_struct_tag(tag) {
            return Some(LockedKind::Coin);
        }
        if BalanceModule::is_balance_struct_tag(tag) {
            return Some(LockedKind::Balance);
        }
        None
    }
}

impl StateManager {
    /// Create an address-owned `Coin<T>` object and return its canonical id.
    pub fn create_coin_object(
        &mut self,
        owner: AccountAddress,
        token_type: &str,
        amount: u64,
    ) -> Result<String> {
        let token_type = CoinModule::normalize_token_type(token_type);
        let coin_type = CoinModule::coin_type(&token_type);
        let mut data = vec![0u8; MOVE_UID_BYTES];
        data.extend_from_slice(&amount.to_le_bytes());

        let mut ordinal = GenesisModule::INITIAL_ORDINAL;
        let object_id = loop {
            let mut hasher = sha3::Sha3_256::new();
            use sha3::Digest;
            hasher.update(CoinModule::COIN_OBJECT_ID_DOMAIN);
            hasher.update(owner.as_ref());
            hasher.update(token_type.as_bytes());
            hasher.update(amount.to_le_bytes());
            hasher.update(ordinal.to_le_bytes());
            let candidate = format!("0x{}", hex::encode(hasher.finalize()));
            if self.load_stored_object_by_any_id(&candidate)?.is_none() {
                break Self::canonical_owned_object_id(&candidate)?;
            }
            ordinal = ordinal.checked_add(1).require("Coin object id derivation overflow")?;
        };

        let stored = StoredObject {
            id: object_id.clone(),
            owner,
            owner_kind: ObjectOwnerKind::address_owner(&owner),
            type_name: coin_type,
            data,
            version: INITIAL_OBJECT_VERSION,
        };
        self.save_internal(&object_key(&object_id), &stored)?;
        self.add_to_index_list(OBJECT_INDEX_KEY, object_id.clone())?;
        self.add_to_index_list(&owned_objects_key(&owner), object_id.clone())?;
        self.add_to_index_list(OWNER_INDEX_KEY, owner.to_hex_literal())?;
        Ok(object_id)
    }

    /// Recompute the complete object-derived supply view.
    ///
    /// A `Coin<T>`/`Balance<T>` embedded in another object's BCS payload is
    /// locked. The payload is decoded using the published Move layout for the
    /// holder type, so an unrelated scalar field with the same number cannot be
    /// mistaken for a balance.
    pub(crate) fn compute_object_supply_inventory(&self) -> Result<ObjectSupplyInventory> {
        // Strict validation only needs the canonical type and payload. Going
        // through `query_objects` would additionally parse every object id into
        // UID/ID records and normalize every owner for all ~N objects on every
        // checkpoint. Read the canonical `StoredObject` bytes directly from the
        // derived object index instead; a missing or malformed entry still fails
        // closed exactly as `query_objects` would.
        // Enumerate objects from the derived index UNION a direct store key
        // scan: a desynced index (missing entries) must not hide canonical
        // objects from supply accounting — hidden coins/caps would escape
        // issued/visible/locked totals and duplicate-cap detection while
        // remaining spendable by id. Overlay tombstones exclude committed
        // objects deleted in this view; indexed-but-missing entries still
        // fail closed in the load below.
        let mut object_id_set: BTreeSet<String> =
            self.load_index_list(OBJECT_INDEX_KEY)?.into_iter().collect();
        for key in self.store.list_keys_with_prefix(b"object:")? {
            if matches!(self.overlay.get(&key), Some(None)) {
                continue;
            }
            if let Some(id) = key.strip_prefix(b"object:".as_slice())
                && let Ok(id) = std::str::from_utf8(id)
            {
                object_id_set.insert(id.to_string());
            }
        }
        let object_ids: Vec<String> = object_id_set.into_iter().collect();
        // The reads are independent and order-insensitive; rayon's indexed
        // collect preserves the canonical index order for deterministic errors.
        let objects = object_ids
            .into_par_iter()
            .map(|object_id| -> Result<(String, StoredObject)> {
                let canonical_id = canonical_object_id(&object_id).ok_or_else(|| {
                    anyhow::anyhow!("Object index references invalid object {object_id}")
                })?;
                let stored =
                    self.load_internal::<StoredObject>(&object_key(&canonical_id))?.ok_or_else(
                        || anyhow::anyhow!("Object index references missing object {object_id}"),
                    )?;
                Ok((canonical_id, stored))
            })
            .collect::<Result<Vec<_>>>()?;

        // Derive total issued supply from the same canonical object pass. Sui's
        // accumulator design keeps this running value instead of re-reading the
        // object store once per token during validation. Duplicate caps remain
        // a protocol error, so a stale or ambiguous authority cannot pass.
        let mut issued = BTreeMap::<String, u64>::new();
        for (object_id, object) in &objects {
            let Some((cap_token, cap_supply)) =
                Self::treasury_cap_token_supply(&object.type_name, &object.data)
            else {
                continue;
            };
            let token_type = CoinModule::normalize_token_type(&cap_token);
            ensure!(
                issued.insert(token_type.clone(), cap_supply).is_none(),
                "Duplicate TreasuryCap objects for token {token_type}: {object_id}"
            );
        }

        let mut standalone_coins = BTreeMap::<String, (String, u64, Vec<u8>)>::new();
        let mut standalone_balances =
            BTreeMap::<String, (String, u64, [u8; MOVE_U64_BYTES])>::new();

        for (object_id, object) in &objects {
            let Some((token_type, amount)) =
                Self::balance_token_amount(&object.type_name, &object.data)
            else {
                continue;
            };
            let canonical_id = Self::canonical_owned_object_id(object_id)?;
            let struct_tag = StructTag::from_str(&object.type_name)
                .context("Malformed canonical coin object type")?;
            if CoinModule::is_coin_struct_tag(&struct_tag) {
                let blob = object
                    .data
                    .get(
                        ..kanari_types::layout::MOVE_UID_BYTES
                            + kanari_types::layout::MOVE_U64_BYTES,
                    )
                    .context("Malformed Coin object payload")?
                    .to_vec();
                standalone_coins.insert(canonical_id, (token_type, amount, blob));
            } else {
                let value = kanari_types::layout::read_tail_u64(&object.data)
                    .context("Malformed Balance object payload")?
                    .to_le_bytes();
                standalone_balances.insert(canonical_id, (token_type, amount, value));
            }
        }

        // Standalone coins keyed by their full blob for O(1) locked
        // matching below (blob embeds the coin UID, so it is unique).
        let standalone_coins_by_blob: BTreeMap<&Vec<u8>, (&String, &String, &u64)> =
            standalone_coins
                .iter()
                .map(|(object_id, (token_type, amount, blob))| {
                    (blob, (object_id, token_type, amount))
                })
                .collect();

        let mut module_cache = ModuleCache::new();
        let mut locked_values: Vec<LockedValue> = Vec::new();
        for (object_id, object) in &objects {
            if Self::balance_token_amount(&object.type_name, &object.data).is_some()
                // Package objects are runtime metadata, not Move structs with a
                // published field layout. They cannot hold a coin.
                || kanari_types::package::PackageModule::is_package_type(&object.type_name)
                || !Self::is_object_locked_coin_holder_type(&object.type_name)
            {
                continue;
            }
            let holder_types = Self::holder_token_types(&object.type_name);
            // Fail closed when the holder's module is not published: a
            // faithfully created object always has a published layout, so
            // an unpublished holder type means the object's embedded
            // balances cannot be accounted for. Previously this fell into
            // the ignore branch below (no canonical embedded bytes matched
            // and no type parameters), silently undercounting locked
            // supply until strict validation halted at the checkpoint.
            {
                let holder_tag = StructTag::from_str(&object.type_name)
                    .with_context(|| format!("Malformed holder object type for {object_id}"))?;
                if self
                    .load_module(holder_tag.address, holder_tag.module.as_str(), &mut module_cache)
                    .is_err()
                {
                    anyhow::bail!(
                        "Fail-closed decode of holder object {object_id} ({}): \
                         published module {}::{} is missing",
                        object.type_name,
                        holder_tag.address,
                        holder_tag.module
                    );
                }
            }
            let decoded = if Self::is_dynamic_field_type(&object.type_name) {
                self.decode_dynamic_field_locked_values(
                    object_id,
                    &object.type_name,
                    &object.data,
                    &holder_types,
                    &mut module_cache,
                )
            } else {
                self.decode_locked_values(
                    object_id,
                    &object.type_name,
                    &object.data,
                    &holder_types,
                    &mut module_cache,
                )
            };
            // Fail closed on ANY decode failure: this loop only visits
            // holder-like types whose modules verified as published above,
            // so a layout-decode failure means stored bytes no longer
            // match the published layout (corruption or incompatible
            // upgrade). Silently skipping would undercount locked supply
            // here and halt later at strict checkpoint validation anyway,
            // with a less diagnosable error.
            match decoded {
                Ok(values) => locked_values.extend(values),
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "Fail-closed decode of holder object {object_id} ({})",
                            object.type_name
                        )
                    });
                }
            }
        }

        let mut locked_object_ids = BTreeSet::new();
        let mut locked_identities = BTreeSet::new();
        let mut locked = BTreeMap::<String, u64>::new();
        for value in locked_values {
            if !locked_identities.insert((value.kind as u8, value.identity.clone())) {
                continue;
            }
            let mut matched_standalone = false;
            match value.kind {
                LockedKind::Coin => {
                    if let Some(&(object_id, token_type, amount)) =
                        standalone_coins_by_blob.get(&value.identity)
                    {
                        ensure!(
                            token_type.as_str() == value.token_type && *amount == value.amount,
                            "Embedded Coin payload does not match canonical object {object_id}"
                        );
                        matched_standalone = true;
                        locked_object_ids.insert(object_id.clone());
                    }
                }
                LockedKind::Balance => {
                    // Embedded balances carry no UID, so amount bytes alone
                    // cannot identify a standalone Balance object: distinct
                    // equal-amount balances must each count. The holder-
                    // scoped identity assigned at decode time dedupes repeat
                    // decodings of the same embedded balance; matching by
                    // amount against standalone objects would conflate
                    // distinct balances and undercount locked supply.
                }
            }
            // A matched standalone object is reclassified from visible to
            // locked below. Count the decoded value only when the bytes exist
            // solely inside the holder, otherwise the same coin is counted twice.
            if !matched_standalone {
                let total = locked.entry(value.token_type).or_insert(0);
                *total = total.checked_add(value.amount).require("Locked token supply overflow")?;
            }
        }

        let mut inventory = ObjectSupplyInventory { issued, ..Default::default() };
        for (object_id, (token_type, amount, _)) in standalone_coins {
            let target = if locked_object_ids.contains(&object_id) {
                &mut inventory.locked
            } else {
                &mut inventory.visible
            };
            let total = target.entry(token_type).or_insert(0);
            *total = total.checked_add(amount).require("Wallet coin supply overflow")?;
        }
        for (object_id, (token_type, amount, _)) in standalone_balances {
            let target = if locked_object_ids.contains(&object_id) {
                &mut inventory.locked
            } else {
                &mut inventory.visible
            };
            let total = target.entry(token_type).or_insert(0);
            *total = total.checked_add(amount).require("Wallet balance supply overflow")?;
        }
        for (token_type, amount) in locked {
            let total = inventory.locked.entry(token_type).or_insert(0);
            *total = total.checked_add(amount).require("Locked token supply overflow")?;
        }
        Ok(inventory)
    }

    fn decode_locked_values(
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
        let consumed = self.read_layout(&layout, data, 0, &mut values)?;
        ensure!(
            consumed == data.len(),
            "Holder object {object_id} has {} trailing bytes after layout decode",
            data.len() - consumed
        );
        for value in &values {
            ensure!(
                holder_types.is_empty() || holder_types.contains(&value.token_type),
                "Holder object {object_id} ({type_name}) cannot hold token {}",
                value.token_type
            );
        }
        namespace_balance_identities(object_id, &mut values);
        Ok(values)
    }

    fn is_dynamic_field_type(type_name: &str) -> bool {
        StructTag::from_str(type_name).is_ok_and(|tag| {
            tag.address.to_hex_literal() == "0x2"
                && tag.module.as_str() == "dynamic_field"
                && tag.name.as_str() == "Field"
                && tag.type_params.len() == 2
        })
    }

    fn decode_dynamic_field_locked_values(
        &self,
        object_id: &str,
        type_name: &str,
        data: &[u8],
        holder_types: &BTreeSet<String>,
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
        let value_start = self.read_layout(&name_layout, data, name_start, &mut values)?;
        let consumed = self.read_layout(&value_layout, data, value_start, &mut values)?;
        ensure!(
            consumed == data.len(),
            "Dynamic-field object {object_id} has {} trailing bytes after layout decode",
            data.len() - consumed
        );
        for value in &values {
            ensure!(
                holder_types.is_empty() || holder_types.contains(&value.token_type),
                "Dynamic-field object {object_id} ({type_name}) cannot hold token {}",
                value.token_type
            );
        }
        namespace_balance_identities(object_id, &mut values);
        Ok(values)
    }

    fn resolve_type_tag(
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

    fn load_module(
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

    fn resolve_struct_type(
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

    fn resolve_signature_token(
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
    ) -> Result<usize> {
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
                    cursor = self.read_layout(inner, data, cursor, values)?;
                }
                Ok(cursor)
            }
            ResolvedType::Vector(inner) => {
                let (length, mut cursor) = kanari_types::bcs_codec::read_uleb128(data, offset)
                    .context("Malformed ULEB128 length")?;
                ensure!(length <= MAX_VECTOR_ELEMENTS, "Move vector too large: {length}");
                for _ in 0..length {
                    cursor = self.read_layout(inner, data, cursor, values)?;
                }
                Ok(cursor)
            }
            ResolvedType::Struct { tag, fields } => {
                if let Some(kind) = layout.locked_kind() {
                    let token_type = CoinModule::token_type_from_struct_tag(tag)
                        .context("Coin/Balance layout has no token type")?;
                    let token_type = CoinModule::normalize_token_type(&token_type);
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
                    };
                    values.push(LockedValue { kind, token_type, amount, identity });
                    return Ok(consumed);
                }
                let mut cursor = offset;
                for field in fields {
                    cursor = self.read_layout(field, data, cursor, values)?;
                }
                Ok(cursor)
            }
        }
    }

    fn holder_token_types(type_name: &str) -> BTreeSet<String> {
        let Ok(struct_tag) = StructTag::from_str(type_name) else {
            return BTreeSet::new();
        };
        let mut token_types = BTreeSet::new();
        for param in &struct_tag.type_params {
            Self::collect_type_token_types(param, &mut token_types);
        }
        token_types
    }

    fn collect_type_token_types(type_tag: &TypeTag, token_types: &mut BTreeSet<String>) {
        match type_tag {
            TypeTag::Vector(inner) => Self::collect_type_token_types(inner, token_types),
            TypeTag::Struct(struct_tag) => {
                token_types.insert(CoinModule::normalize_token_type(&struct_tag.to_string()));
                for param in &struct_tag.type_params {
                    Self::collect_type_token_types(param, token_types);
                }
            }
            _ => {}
        }
    }

    /// Wallet-visible supply is derived exclusively from standalone `Coin<T>` /
    /// `Balance<T>` objects. Owner-state balances never shadow object inventory.
    pub(crate) fn compute_wallet_supply_index(&self) -> Result<BTreeMap<String, u64>> {
        Ok(self.compute_object_supply_inventory()?.visible)
    }

    pub fn resolve_owner_token_balances(
        &self,
        owner: AccountAddress,
    ) -> Result<BTreeMap<String, u64>> {
        self.compute_owned_token_balances(owner)
    }

    pub fn resolve_owner_token_balance(
        &self,
        owner: AccountAddress,
        token_type: &str,
    ) -> Result<u64> {
        let token_type = CoinModule::normalize_token_type(token_type);
        Ok(self.resolve_owner_token_balances(owner)?.get(&token_type).copied().unwrap_or(0))
    }

    pub fn resolve_owner_native_balance(&self, owner: AccountAddress) -> Result<u64> {
        self.resolve_owner_token_balance(owner, GAS_COIN)
    }

    pub fn compute_owned_token_balances(
        &self,
        owner: AccountAddress,
    ) -> Result<BTreeMap<String, u64>> {
        let mut aggregated: BTreeMap<String, u64> = BTreeMap::new();
        let mut seen_objects = BTreeSet::new();

        for object_id in self.get_owned_objects(&owner)? {
            let Some(canonical_id) = crate::common::ids::canonical_object_id(&object_id) else {
                continue;
            };
            if !seen_objects.insert(canonical_id) {
                continue;
            }
            let Some(obj) = self.get_object(&object_id)? else {
                continue;
            };
            let Some((token_type, amount)) = Self::balance_token_amount(&obj.type_, &obj.data)
            else {
                continue;
            };
            let entry = aggregated.entry(token_type).or_insert(0);
            *entry = entry.checked_add(amount).require("Owned token balance overflow")?;
        }

        Ok(aggregated)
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
