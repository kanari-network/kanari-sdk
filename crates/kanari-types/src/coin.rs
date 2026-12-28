// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::address::Address;
use crate::balance::BalanceRecord;
use crate::object::UIDRecord;
use anyhow::{Context, Result};
use move_core_types::{
    account_address::AccountAddress,
    identifier::Identifier,
    language_storage::{ModuleId, StructTag, TypeTag},
};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

/// Host-side view of a canonical `Coin<T>` object.
///
/// The object payload is the authority; this mirror exists only for host
/// construction and conversion, never as a separate balance record.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CoinRecord {
    pub id: UIDRecord,
    pub balance: BalanceRecord,
}

impl CoinRecord {
    /// Create a new coin from a balance and UID
    pub fn new(id: UIDRecord, balance: BalanceRecord) -> Self {
        Self { id, balance }
    }

    /// Get coin value
    pub fn value(&self) -> u64 {
        self.balance.value()
    }

    /// Burn coin and return value (consumes coin)
    pub fn burn(self) -> u64 {
        self.balance.destroy()
    }

    /// Convert coin into its inner BalanceRecord
    pub fn into_balance(self) -> BalanceRecord {
        self.balance
    }

    /// Construct a coin from a BalanceRecord and UID
    pub fn from_balance(id: UIDRecord, balance: BalanceRecord) -> Self {
        Self::new(id, balance)
    }

    /// Split off `amount` from this coin, returning a new coin with that amount.
    /// Caller must provide the `new_id` for the created coin.
    pub fn split(&mut self, amount: u64, new_id: UIDRecord) -> Self {
        let new_balance = self.balance.split(amount);
        Self::new(new_id, new_balance)
    }

    /// Join another coin into this one (adds value), rejecting overflow
    pub fn join(&mut self, other: CoinRecord) -> anyhow::Result<()> {
        self.balance.merge(other.balance)
    }
}

/// Convenience metadata view for host APIs.
///
/// This is **not** the BCS layout of the on-chain `CoinMetadata<T>` object.
/// Object readers must decode the Move field order (`id`, `decimals`, `name`,
/// `symbol`, `description`, `icon_url`) from the object payload.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CurrencyMetadata {
    pub symbol: Vec<u8>,
    pub name: Vec<u8>,
    pub description: Vec<u8>,
    pub decimals: u8,
    pub icon_url: Option<Vec<u8>>,
}

impl CurrencyMetadata {
    /// Create new metadata
    pub fn new(
        symbol: Vec<u8>,
        name: Vec<u8>,
        description: Vec<u8>,
        decimals: u8,
        icon_url: Option<Vec<u8>>,
    ) -> Self {
        Self { symbol, name, description, decimals, icon_url }
    }

    /// Get symbol as string
    pub fn symbol_str(&self) -> Result<String> {
        String::from_utf8(self.symbol.clone()).context("Invalid UTF-8 in symbol")
    }

    /// Get name as string
    pub fn name_str(&self) -> Result<String> {
        String::from_utf8(self.name.clone()).context("Invalid UTF-8 in name")
    }
}

/// Treasury capability (tracks total supply and acts as mint/burn authority)
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TreasuryCap {
    pub total_supply: u64,
}

impl TreasuryCap {
    /// Create a new treasury cap with zero supply
    pub fn new() -> Self {
        Self { total_supply: 0 }
    }

    /// Get total supply tracked by this cap
    pub fn total_supply(&self) -> u64 {
        self.total_supply
    }

    /// Mint new coins, increasing the tracked total supply and returning a CoinRecord
    pub fn mint(&mut self, amount: u64, new_id: UIDRecord) -> CoinRecord {
        assert!(amount > 0, "zero amount");
        let new_total = self.total_supply.checked_add(amount).expect("overflow");
        self.total_supply = new_total;
        CoinRecord::new(new_id, BalanceRecord::new(amount))
    }

    /// Burn coins and decrease tracked total supply. Returns burned value.
    pub fn burn(&mut self, coin: CoinRecord) -> u64 {
        let value = coin.burn();
        assert!(self.total_supply >= value, "underflow");
        self.total_supply -= value;
        value
    }
}

impl Default for TreasuryCap {
    fn default() -> Self {
        Self::new()
    }
}

/// Coin module constants and utilities
pub struct CoinModule;

impl CoinModule {
    pub const COIN_MODULE: &'static str = "coin";
    /// Name of the Coin struct in Move
    pub const COIN_STRUCT: &'static str = "Coin";
    /// Name of the TreasuryCap struct in Move
    pub const TREASURY_CAP_STRUCT: &'static str = "TreasuryCap";
    /// Name of the CoinMetadata struct in Move
    pub const COIN_METADATA_STRUCT: &'static str = "CoinMetadata";
    /// Per-call `divide_into_n` fan-out cap, mirroring `coin::MAX_SPLIT_PARTS`.
    pub const MAX_SPLIT_PARTS: u64 = 1024;

    /// Domain separator for host-derived `Coin<T>` object ids.
    pub const COIN_OBJECT_ID_DOMAIN: &'static [u8] = b"Kanari-Coin-Object-v1\0";

    /// Domain separator for host-derived `TreasuryCap<T>` object ids.
    pub const TREASURY_CAP_OBJECT_ID_DOMAIN: &'static [u8] = b"Kanari-TreasuryCap-Object-v1\0";

    /// Domain separator for host-derived gas-fee `Coin<T>` object ids.
    pub const FEE_COIN_OBJECT_ID_DOMAIN: &'static [u8] = b"Kanari-Fee-Coin-v1\0";

    /// Abort codes from `coin.move` (`EInvalidArg`, `ENotEnough`, ...).
    pub const E_INVALID_ARG: u64 = 1;
    pub const E_NOT_ENOUGH: u64 = 2;
    pub const E_ZERO_AMOUNT: u64 = 3;
    pub const E_OVERFLOW: u64 = 4;
    pub const E_UNDERFLOW: u64 = 5;
    pub const E_INVALID_DECIMALS: u64 = 6;
    pub const E_TOO_MANY_PARTS: u64 = 7;
    /// Move `EGlobalPauseNotAllowed`.
    pub const E_GLOBAL_PAUSE_NOT_ALLOWED: u64 = 8;

    /// Get the module ID for kanari_system::coin
    pub fn get_module_id() -> Result<ModuleId> {
        let address = AccountAddress::from_hex_literal(Address::KANARI_SYSTEM_ADDRESS)
            .context("Invalid system address")?;

        let module_name = Identifier::new(Self::COIN_MODULE).context("Invalid coin module name")?;

        Ok(ModuleId::new(address, module_name))
    }

    /// Fully qualified Move module path.
    pub fn module_path() -> String {
        format!("{}::{}", Address::KANARI_SYSTEM_ADDRESS, Self::COIN_MODULE)
    }

    /// Extract the `T` of a canonical `0x2::coin::Coin<T>` object type.
    ///
    /// Returns `None` for any other type (never misreads a DeFi object that
    /// happens to share the layout) or for non-system coin addresses.
    pub fn token_type_of_coin_object(object_type: &str) -> Option<String> {
        let tag = TypeTag::from_str(object_type).ok()?;
        let TypeTag::Struct(st) = tag else {
            return None;
        };
        if st.module.as_str() != Self::COIN_MODULE || st.name.as_str() != Self::COIN_STRUCT {
            return None;
        }
        if st.type_params.len() != 1 {
            return None;
        }
        let expected = AccountAddress::from_hex_literal(Address::KANARI_SYSTEM_ADDRESS).ok()?;
        if st.address != expected {
            return None;
        }
        Some(st.type_params[0].to_string())
    }

    /// Fully qualified `Coin<T>` object type for a token type.
    pub fn coin_type(token_type: &str) -> String {
        format!("{}::{}<{}>", Self::module_path(), Self::COIN_STRUCT, token_type)
    }

    /// Fully qualified `CoinMetadata<T>` object type.
    ///
    /// Metadata is an object, never a scalar cache record. Readers derive this
    /// canonical type from the normalized token type so display data comes
    /// from the same object that Move mutates.
    pub fn coin_metadata_type(token_type: &str) -> String {
        format!(
            "{}::{}<{}>",
            Self::module_path(),
            Self::COIN_METADATA_STRUCT,
            Self::normalize_token_type(token_type)
        )
    }

    /// Fully qualified `TreasuryCap<T>` object type.
    pub fn treasury_cap_type(token_type: &str) -> String {
        format!("{}::{}<{}>", Self::module_path(), Self::TREASURY_CAP_STRUCT, token_type)
    }

    /// Canonical address of the unique `TreasuryCap<T>` object for a token.
    ///
    /// Supply authority is this object's bytes; there is deliberately no
    /// scalar `supply:`/`treasury:` record. Deriving the id here keeps object
    /// creation and conflict fences on the same canonical identity.
    pub fn treasury_cap_address(token_type: &str) -> AccountAddress {
        let mut seed = Self::TREASURY_CAP_OBJECT_ID_DOMAIN.to_vec();
        seed.extend_from_slice(Self::normalize_token_type(token_type).as_bytes());
        AccountAddress::new(crate::hash::blake3(&seed))
    }

    /// Canonical object id of the unique `TreasuryCap<T>` object for a token.
    pub fn treasury_cap_object_id(token_type: &str) -> String {
        Self::treasury_cap_address(token_type).to_hex_literal()
    }

    /// Whether a type name is a `CoinMetadata<T>` object type, matching the
    /// module and struct name regardless of the publishing address.
    pub fn is_coin_metadata_type(type_name: &str) -> bool {
        type_name.contains(&format!("::{}::{}<", Self::COIN_MODULE, Self::COIN_METADATA_STRUCT))
    }

    /// Whether an object type is a `Coin<T>` object type.
    pub fn is_coin_object_type(object_type: &str) -> bool {
        // Canonical system coin only: address-strict prefix, so a
        // look-alike `Coin` struct from another publisher's `coin` module
        // (any address) never classifies as a canonical coin.
        let Some(rest) = object_type.strip_prefix(Address::KANARI_SYSTEM_ADDRESS) else {
            return false;
        };
        rest.starts_with(&format!("::{}::{}<", Self::COIN_MODULE, Self::COIN_STRUCT))
    }

    /// Extract the inner type `T` of a `Coin<T>` object type string
    /// (e.g. `0x2::coin::Coin<0xabc::my_coin::MY_COIN>` ->
    /// `0xabc::my_coin::MY_COIN`). Returns `None` for non-coin types and
    /// malformed strings.
    pub fn inner_type(object_type: &str) -> Option<String> {
        if !Self::is_coin_object_type(object_type) {
            return None;
        }
        let marker = format!("{}<", Self::COIN_STRUCT);
        let start = object_type.find(&marker)? + marker.len();
        object_type[start..].strip_suffix('>').map(str::to_string)
    }

    /// Canonicalize a Move token type while preserving unknown legacy spellings.
    pub fn normalize_token_type(token_type: &str) -> String {
        // `TypeTag::from_str(GAS_COIN).to_string()` is `GAS_COIN` verbatim;
        // skip the parse for the exact canonical spelling (hot path).
        if token_type == crate::gas_coin::GAS_COIN {
            return token_type.to_owned();
        }
        TypeTag::from_str(token_type)
            .map(|tag| tag.to_string())
            .unwrap_or_else(|_| token_type.to_string())
    }

    /// Whether a token type is native KANARI after canonicalization.
    pub fn is_native_token_type(token_type: &str) -> bool {
        Self::normalize_token_type(token_type) == crate::gas_coin::GAS_COIN
    }

    /// Whether a struct tag is the canonical `0x2::coin::Coin<T>`.
    #[must_use]
    pub fn is_coin_struct_tag(struct_tag: &StructTag) -> bool {
        // Address-strict: a same-named struct from another publisher's
        // `coin` module is not the canonical system coin (supply
        // accounting must never count it).
        struct_tag.address == Address::kanari_system_account_address()
            && struct_tag.module.as_str() == Self::COIN_MODULE
            && struct_tag.name.as_str() == Self::COIN_STRUCT
    }

    /// Whether a struct tag is the canonical `0x2::coin::TreasuryCap<T>`.
    #[must_use]
    pub fn is_treasury_cap_struct_tag(struct_tag: &StructTag) -> bool {
        struct_tag.address == Address::kanari_system_account_address()
            && struct_tag.module.as_str() == Self::COIN_MODULE
            && struct_tag.name.as_str() == Self::TREASURY_CAP_STRUCT
    }

    /// Canonical token type from the first struct type parameter.
    #[must_use]
    pub fn token_type_from_struct_tag(struct_tag: &StructTag) -> Option<String> {
        if let Some(TypeTag::Struct(inner)) = struct_tag.type_params.first() {
            Some(format!("{inner}"))
        } else {
            None
        }
    }

    /// Extract `T` from a `TreasuryCap<T>` object type string.
    #[must_use]
    pub fn treasury_cap_token_type(object_type: &str) -> Option<String> {
        let Ok(TypeTag::Struct(tag)) = TypeTag::from_str(object_type) else {
            return None;
        };
        if !Self::is_treasury_cap_struct_tag(&tag) {
            return None;
        }
        Self::token_type_from_struct_tag(&tag)
    }

    /// Read the `u64` supply from a `TreasuryCap<T>` blob.
    ///
    /// Callers must verify the struct tag first; this only owns the offset.
    #[must_use]
    pub fn read_treasury_cap_supply(data: &[u8]) -> Option<u64> {
        Self::read_balance(data)
    }

    /// Protocol-constant decimals for whitelisted settlement coins.
    ///
    /// KANARI is 9 decimals and USD is 6 decimals. Any other token must use
    /// on-chain `CoinMetadata`; this helper never invents decimals for it.
    pub fn settlement_token_decimals(token_type: &str) -> Option<u8> {
        let normalized = Self::normalize_token_type(token_type);
        if normalized == crate::gas_coin::GAS_COIN {
            Some(crate::gas_coin::GasModule::KANARI_DECIMALS as u8)
        } else if normalized == crate::usd_coin::USD_COIN {
            Some(crate::usd_coin::UsdModule::USD_DECIMALS as u8)
        } else {
            None
        }
    }

    /// Read the `u64` balance from the canonical `Coin<T>` BCS layout.
    pub fn read_balance(data: &[u8]) -> Option<u64> {
        crate::layout::read_u64_at(data, crate::layout::MOVE_UID_BYTES)
    }

    /// Write the `u64` balance into the canonical `Coin<T>` BCS layout.
    /// Returns `false` if the data is too short or the struct tag is not `Coin<T>`.
    pub fn write_balance_to_object(data: &mut [u8], struct_tag: &StructTag, amount: u64) -> bool {
        if !Self::is_coin_struct_tag(struct_tag) {
            return false;
        }
        crate::layout::write_u64_at(data, crate::layout::MOVE_UID_BYTES, amount)
    }

    /// Extract the coin balance from an object, gated on the object actually
    /// being a canonical `0x2::coin::Coin<T>`. Returns `None` for any other
    /// type (never misreads a DeFi object that happens to share the layout)
    /// or for short/corrupt data.
    pub fn coin_balance_from_object(object_type: &str, data: &[u8]) -> Option<u64> {
        Self::token_type_of_coin_object(object_type)?;
        Self::read_balance(data)
    }

    /// Match the canonical `Coin<T>` object type spelling for `token_type`.
    pub fn is_coin_type_for(object_type: &str, token_type: &str) -> bool {
        // Allocation-free segment compare built from the same constants as
        // `coin_type` (no duplicated literals, no formatting allocation).
        let mut prefix = [0u8; 128];
        let mut len = 0usize;
        let mut push = |part: &str| -> bool {
            if len + part.len() > prefix.len() {
                return false;
            }
            prefix[len..len + part.len()].copy_from_slice(part.as_bytes());
            len += part.len();
            true
        };
        if !push(Address::KANARI_SYSTEM_ADDRESS)
            || !push("::")
            || !push(CoinModule::COIN_MODULE)
            || !push("::")
            || !push(CoinModule::COIN_STRUCT)
            || !push("<")
        {
            return false;
        }
        let prefix = std::str::from_utf8(&prefix[..len]).unwrap_or_default();
        object_type.len() == prefix.len() + token_type.len() + 1
            && object_type.starts_with(prefix)
            && object_type.ends_with('>')
            && &object_type[prefix.len()..object_type.len() - 1] == token_type
    }

    /// Whether a type path without generic arguments is a `Coin` outer type,
    /// i.e. `0x2::coin::Coin`.
    pub fn is_coin_outer(type_path: &str) -> bool {
        let type_path = type_path.trim();
        type_path.ends_with(&format!("::{}::{}", Self::COIN_MODULE, Self::COIN_STRUCT))
    }

    /// Get function names used in coin module
    pub fn function_names() -> CoinFunctions {
        CoinFunctions {
            max_split_parts: "max_split_parts",
            create_currency: "create_currency",
            create_regulated_currency: "create_regulated_currency",
            type_key_for_testing: "type_key_for_testing",
            deny_list_add: "deny_list_add",
            deny_list_remove: "deny_list_remove",
            deny_list_contains: "deny_list_contains",
            deny_list_pause: "deny_list_pause",
            deny_list_unpause: "deny_list_unpause",
            deny_list_paused: "deny_list_paused",
            is_denied: "is_denied",
            is_paused: "is_paused",
            create_regulated_currency_v2: "create_regulated_currency_v2",
            deny_cap_v2_allows_global_pause: "deny_cap_v2_allows_global_pause",
            deny_list_v2_add: "deny_list_v2_add",
            deny_list_v2_remove: "deny_list_v2_remove",
            deny_list_v2_contains: "deny_list_v2_contains",
            deny_list_v2_enable_global_pause: "deny_list_v2_enable_global_pause",
            deny_list_v2_disable_global_pause: "deny_list_v2_disable_global_pause",
            deny_list_v2_is_global_pause_enabled: "deny_list_v2_is_global_pause_enabled",
            mint: "mint",
            mint_and_transfer: "mint_and_transfer",
            burn: "burn",
            into_balance: "into_balance",
            from_balance: "from_balance",
            total_supply: "total_supply",
            value: "value",
            zero: "zero",
            split: "split",
            join: "join",
            join_entry: "join_entry",
            destroy_zero: "destroy_zero",
            divide_into_n: "divide_into_n",
            update_icon_url: "update_icon_url",
            update_name: "update_name",
            update_symbol: "update_symbol",
            update_description: "update_description",
        }
    }
}

/// Coin module function names, mirroring the public API of `coin.move` in
/// source order.
pub struct CoinFunctions {
    pub max_split_parts: &'static str,
    pub create_currency: &'static str,
    pub create_regulated_currency: &'static str,
    pub type_key_for_testing: &'static str,
    pub deny_list_add: &'static str,
    pub deny_list_remove: &'static str,
    pub deny_list_contains: &'static str,
    pub deny_list_pause: &'static str,
    pub deny_list_unpause: &'static str,
    pub deny_list_paused: &'static str,
    pub is_denied: &'static str,
    pub is_paused: &'static str,
    pub create_regulated_currency_v2: &'static str,
    pub deny_cap_v2_allows_global_pause: &'static str,
    pub deny_list_v2_add: &'static str,
    pub deny_list_v2_remove: &'static str,
    pub deny_list_v2_contains: &'static str,
    pub deny_list_v2_enable_global_pause: &'static str,
    pub deny_list_v2_disable_global_pause: &'static str,
    pub deny_list_v2_is_global_pause_enabled: &'static str,
    pub mint: &'static str,
    pub mint_and_transfer: &'static str,
    pub burn: &'static str,
    pub into_balance: &'static str,
    pub from_balance: &'static str,
    pub total_supply: &'static str,
    pub value: &'static str,
    pub zero: &'static str,
    pub split: &'static str,
    pub join: &'static str,
    pub join_entry: &'static str,
    pub destroy_zero: &'static str,
    pub divide_into_n: &'static str,
    pub update_icon_url: &'static str,
    pub update_name: &'static str,
    pub update_symbol: &'static str,
    pub update_description: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address::Address as KanariAddress;

    #[test]
    fn test_coin_creation() {
        let uid = UIDRecord::from_hex_literal(KanariAddress::STD_ADDRESS).unwrap();
        let balance = BalanceRecord::new(1000);
        let coin = CoinRecord::new(uid, balance);
        assert_eq!(coin.value(), 1000);
    }

    #[test]
    fn test_coin_burn() {
        let uid = UIDRecord::from_hex_literal(KanariAddress::KANARI_SYSTEM_ADDRESS).unwrap();
        let balance = BalanceRecord::new(500);
        let coin = CoinRecord::new(uid, balance);
        let value = coin.burn();
        assert_eq!(value, 500);
    }

    #[test]
    fn test_metadata() {
        let metadata = CurrencyMetadata::new(
            b"KANARI".to_vec(),
            b"Kanari Coin".to_vec(),
            b"Native coin of Kanari".to_vec(),
            9u8,
            None,
        );
        assert_eq!(metadata.symbol_str().unwrap(), "KANARI");
        assert_eq!(metadata.name_str().unwrap(), "Kanari Coin");
        assert_eq!(metadata.decimals, 9u8);
    }

    #[test]
    fn coin_layout_balance_reader_is_bounded() {
        assert_eq!(CoinModule::read_balance(&[0; 39]), None);

        let mut bytes = vec![0u8; 40];
        bytes[32..40].copy_from_slice(&42u64.to_le_bytes());
        assert_eq!(CoinModule::read_balance(&bytes), Some(42));
    }

    #[test]
    fn coin_object_token_type_extraction_is_gated() {
        assert_eq!(
            CoinModule::token_type_of_coin_object("0x2::coin::Coin<0x2::kanari::KANARI>"),
            Some("0x2::kanari::KANARI".to_string())
        );
        assert_eq!(
            CoinModule::token_type_of_coin_object("0x2::coin::Coin<0x2::james::JAMES>"),
            Some("0x2::james::JAMES".to_string())
        );
        assert_eq!(
            CoinModule::token_type_of_coin_object("0x2::coin::TreasuryCap<0x2::kanari::KANARI>"),
            None
        );
        assert_eq!(
            CoinModule::token_type_of_coin_object("0x3::coin::Coin<0x2::kanari::KANARI>"),
            None
        );
        assert_eq!(CoinModule::token_type_of_coin_object("not-a-type"), None);
    }

    #[test]
    fn token_type_normalization_is_canonical_and_legacy_safe() {
        assert_eq!(CoinModule::normalize_token_type("0x2::kanari::KANARI"), "0x2::kanari::KANARI");
        assert_eq!(CoinModule::normalize_token_type("not-a-type"), "not-a-type");
    }

    #[test]
    fn native_token_type_check_is_canonical() {
        assert!(CoinModule::is_native_token_type("0x2::kanari::KANARI"));
        assert!(CoinModule::is_native_token_type("0x02::kanari::KANARI"));
        assert!(!CoinModule::is_native_token_type(crate::usd_coin::USD_COIN));
        assert!(!CoinModule::is_native_token_type("not-a-type"));
    }

    #[test]
    fn settlement_token_decimals_cover_kanari_and_usd() {
        assert_eq!(CoinModule::settlement_token_decimals("0x2::kanari::KANARI"), Some(9));
        assert_eq!(CoinModule::settlement_token_decimals("0x02::usd::USD"), Some(6));
        assert_eq!(CoinModule::settlement_token_decimals("0xabc::thb::THB"), None);
        assert_eq!(CoinModule::settlement_token_decimals("not-a-type"), None);
    }
}
