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
use kanari_types::genesis::GenesisModule;
use kanari_types::layout::{MOVE_U64_BYTES, MOVE_UID_BYTES};
use kanari_types::object::INITIAL_OBJECT_VERSION;
use move_binary_format::file_format::CompiledModule;
use move_core_types::language_storage::TypeTag;
use rayon::prelude::*;

/// A resolved Move layout with generic parameters substituted.
#[derive(Clone, Debug)]
pub(super) enum ResolvedType {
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
pub(super) enum LockedKind {
    Coin,
    Balance,
    /// `0x2::balance::Supply<T>`: mint authority, not locked value.
    Supply,
    /// `0x2::coin::TreasuryCap<T>` embedded in another object: mint
    /// authority, not locked value. Only the top-level cap object was
    /// recognized before, so a cap nested in a holder/field/table looked
    /// unbacked and halted the checkpoint.
    TreasuryCap,
}

#[derive(Clone)]
pub(super) struct LockedValue {
    pub(super) kind: LockedKind,
    pub(super) token_type: String,
    pub(super) amount: u64,
    pub(super) identity: Vec<u8>,
}

pub(super) type ModuleCache = BTreeMap<(AccountAddress, String), CompiledModule>;

impl ResolvedType {
    pub(super) fn type_tag(&self) -> Option<TypeTag> {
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

    pub(super) fn locked_kind(&self) -> Option<LockedKind> {
        let Self::Struct { tag, .. } = self else {
            return None;
        };
        if CoinModule::is_coin_struct_tag(tag) {
            return Some(LockedKind::Coin);
        }
        if BalanceModule::is_balance_struct_tag(tag) {
            return Some(LockedKind::Balance);
        }
        if BalanceModule::is_supply_struct_tag(tag) {
            return Some(LockedKind::Supply);
        }
        if CoinModule::is_treasury_cap_struct_tag(tag) {
            return Some(LockedKind::TreasuryCap);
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

        // The coin's UID is its own object address. A zero UID would make every
        // coin share the same UID, so any Move code deriving from it would
        // alias them.
        let object_address = AccountAddress::from_hex_literal(&object_id)
            .require("Derived coin object id must be an address")?;
        let mut data = Vec::with_capacity(MOVE_UID_BYTES + MOVE_U64_BYTES);
        data.extend_from_slice(object_address.as_ref());
        data.extend_from_slice(&amount.to_le_bytes());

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
        // fail closed in the load below. One shared implementation with the
        // cap reads (`supply_store`).
        let object_ids: Vec<String> = self.canonical_object_ids_for_supply()?.into_iter().collect();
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

        // One parallel classification pass per object. Each helper used to
        // re-parse `StructTag` from the type string, and the loops below
        // called them up to three times per object serially; on a 30k-object
        // state that parsing dominated strict checkpoint validation. The
        // indexed parallel collect keeps results aligned with `objects`, so
        // every loop below consumes identical values in identical order.
        struct Classified {
            cap: Option<(String, u64)>,
            balance: Option<(String, u64)>,
            is_coin: bool,
            holder: bool,
        }
        let classified: Vec<Classified> = objects
            .par_iter()
            .map(|(_, object)| {
                let balance = Self::balance_token_amount(&object.type_name, &object.data);
                let is_coin = balance.is_some()
                    && StructTag::from_str(&object.type_name)
                        .is_ok_and(|tag| CoinModule::is_coin_struct_tag(&tag));
                let holder = balance.is_none()
                    && !kanari_types::package::PackageModule::is_package_type(&object.type_name)
                    && Self::is_object_locked_coin_holder_type(&object.type_name);
                Classified {
                    cap: Self::treasury_cap_token_supply(&object.type_name, &object.data),
                    balance,
                    is_coin,
                    holder,
                }
            })
            .collect();

        // Derive total issued supply from the same canonical object pass. Sui's
        // accumulator design keeps this running value instead of re-reading the
        // object store once per token during validation. Duplicate caps remain
        // a protocol error, so a stale or ambiguous authority cannot pass.
        let mut issued = BTreeMap::<String, u64>::new();
        for ((object_id, _), classified) in objects.iter().zip(&classified) {
            let Some((cap_token, cap_supply)) = &classified.cap else {
                continue;
            };
            let token_type = CoinModule::normalize_token_type(cap_token);
            ensure!(
                issued.insert(token_type.clone(), *cap_supply).is_none(),
                "Duplicate TreasuryCap objects for token {token_type}: {object_id}"
            );
        }

        // Build standalone entries in parallel (canonical-id formatting and
        // payload slicing are per-object and independent), then insert
        // serially in the original order so duplicate-key overwrite and
        // first-error semantics are unchanged.
        enum Standalone {
            Coin(String, String, u64, Vec<u8>),
            Balance(String, String, u64, [u8; MOVE_U64_BYTES]),
        }
        let standalone_entries: Vec<Option<Result<Standalone>>> = objects
            .par_iter()
            .zip(&classified)
            .map(|((object_id, object), classified)| {
                let Some((token_type, amount)) = &classified.balance else {
                    return None;
                };
                let (token_type, amount) = (token_type.clone(), *amount);
                Some((|| -> Result<Standalone> {
                    let canonical_id = Self::canonical_owned_object_id(object_id)?;
                    if classified.is_coin {
                        let blob = object
                            .data
                            .get(
                                ..kanari_types::layout::MOVE_UID_BYTES
                                    + kanari_types::layout::MOVE_U64_BYTES,
                            )
                            .context("Malformed Coin object payload")?
                            .to_vec();
                        Ok(Standalone::Coin(canonical_id, token_type, amount, blob))
                    } else {
                        let value = kanari_types::layout::read_tail_u64(&object.data)
                            .context("Malformed Balance object payload")?
                            .to_le_bytes();
                        Ok(Standalone::Balance(canonical_id, token_type, amount, value))
                    }
                })())
            })
            .collect();

        let mut standalone_coins = BTreeMap::<String, (String, u64, Vec<u8>)>::new();
        let mut standalone_balances =
            BTreeMap::<String, (String, u64, [u8; MOVE_U64_BYTES])>::new();
        for entry in standalone_entries {
            match entry {
                Some(Ok(Standalone::Coin(id, token_type, amount, blob))) => {
                    standalone_coins.insert(id, (token_type, amount, blob));
                }
                Some(Ok(Standalone::Balance(id, token_type, amount, value))) => {
                    standalone_balances.insert(id, (token_type, amount, value));
                }
                Some(Err(error)) => return Err(error),
                None => {}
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
        for ((object_id, object), classified) in objects.iter().zip(&classified) {
            // `holder` already excludes standalone coins/balances and Package
            // objects (runtime metadata, not Move structs that can hold a coin).
            if !classified.holder {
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
            let decoded = if crate::dynamic_object::is_dynamic_field_type(&object.type_name) {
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
                LockedKind::Supply | LockedKind::TreasuryCap => {
                    // Mint authority, not locked value: a Supply<T> (or an
                    // embedded TreasuryCap<T>) is the authority backing T
                    // coins, so it raises issued supply (otherwise a coin
                    // minted through it looks unbacked and halts the
                    // checkpoint).
                    let total = issued.entry(value.token_type.clone()).or_insert(0);
                    *total = total
                        .checked_add(value.amount)
                        .require("Issued supply overflow from mint authority")?;
                    continue;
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
            let Some((token_type, amount)) = Self::balance_token_amount(&obj.type_name, &obj.data)
            else {
                continue;
            };
            let entry = aggregated.entry(token_type).or_insert(0);
            *entry = entry.checked_add(amount).require("Owned token balance overflow")?;
        }

        Ok(aggregated)
    }
}
