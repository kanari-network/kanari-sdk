// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::address::{Address, AddressParseError};
use crate::event::Event;
use move_core_types::account_address::AccountAddress;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ObjectOwnerKind {
    AddressOwner(String),
    Shared {
        initial_shared_version: u64,
    },
    Immutable,
    /// Sui `Owner::ObjectOwner`: the object is owned by another object.
    ///
    /// The payload is the canonical object id of the parent. Appended last so
    /// existing BCS-encoded checkpoints keep their variant discriminants.
    ObjectOwner(String),
}

impl ObjectOwnerKind {
    /// Build an address owner using the runtime's canonical `to_hex_literal`
    /// spelling. Do not switch this to full object-ID form: it is persisted.
    #[must_use]
    pub fn address_owner(address: &AccountAddress) -> Self {
        Self::AddressOwner(address.to_hex_literal())
    }

    /// Build an object owner from a canonical parent object id.
    #[must_use]
    pub fn object_owner(object_id: impl Into<String>) -> Self {
        Self::ObjectOwner(object_id.into())
    }

    /// Whether this owner variant is an address account.
    #[must_use]
    pub fn is_address_owned(&self) -> bool {
        matches!(self, Self::AddressOwner(_))
    }

    /// Whether this owner variant is another object.
    #[must_use]
    pub fn is_object_owned(&self) -> bool {
        matches!(self, Self::ObjectOwner(_))
    }

    /// Whether this owner variant is a shared object.
    #[must_use]
    pub fn is_shared(&self) -> bool {
        matches!(self, Self::Shared { .. })
    }

    /// The version at which a shared object first entered shared ownership.
    #[must_use]
    pub fn initial_shared_version(&self) -> Option<u64> {
        match self {
            Self::Shared { initial_shared_version } => Some(*initial_shared_version),
            Self::AddressOwner(_) | Self::Immutable | Self::ObjectOwner(_) => None,
        }
    }

    /// Version that must appear in an `ObjectRef` for this owner kind.
    ///
    /// Shared objects are addressed by their stable initial shared version while
    /// their digest commits to current state. All other owner kinds use the
    /// object's stored version.
    pub fn ref_version(&self, stored_version: u64) -> u64 {
        self.initial_shared_version().unwrap_or(stored_version)
    }

    /// Whether this owner variant is immutable.
    #[must_use]
    pub fn is_immutable(&self) -> bool {
        matches!(self, Self::Immutable)
    }

    /// The parent object id when this is an object-owned object.
    #[must_use]
    pub fn owner_object_id(&self) -> Option<&str> {
        match self {
            Self::ObjectOwner(object_id) => Some(object_id),
            Self::AddressOwner(_) | Self::Shared { .. } | Self::Immutable => None,
        }
    }

    /// The owning address for both address-owned and object-owned variants.
    ///
    /// Object ids are 32-byte addresses, so an object owner is representable as
    /// an address. The two ownership forms still live in **separate** indexes
    /// (`owned_objects:<address>` vs `object_owned_objects:<address>`); this
    /// helper only exposes the raw address. `Shared`/`Immutable` have no owning
    /// address.
    #[must_use]
    pub fn owner_address(&self) -> Option<AccountAddress> {
        match self {
            Self::AddressOwner(owner) | Self::ObjectOwner(owner) => {
                AccountAddress::from_hex_literal(owner).ok()
            }
            Self::Shared { .. } | Self::Immutable => None,
        }
    }

    /// Whether this variant has an owning address (address or object owner).
    #[must_use]
    pub fn is_owned(&self) -> bool {
        self.owner_address().is_some()
    }

    /// Parse with the strict runtime rule (`AccountAddress::from_hex_literal`).
    #[must_use]
    pub fn address_account_strict(&self) -> Option<AccountAddress> {
        match self {
            Self::AddressOwner(owner) => AccountAddress::from_hex_literal(owner).ok(),
            Self::ObjectOwner(_) | Self::Shared { .. } | Self::Immutable => None,
        }
    }

    /// Parse with the tolerant SDK-boundary rule used for API transactions.
    pub fn address_account_parsed(&self) -> Result<Option<AccountAddress>, AddressParseError> {
        match self {
            Self::AddressOwner(owner) => Address::parse_to_account_address(owner).map(Some),
            Self::ObjectOwner(_) | Self::Shared { .. } | Self::Immutable => Ok(None),
        }
    }
}

/// Domain separator for the canonical Kanari object digest.
///
/// This is a Kanari-specific object model (not Sui wire compatible), so the
/// digest is versioned explicitly. Bump the version whenever the commitment
/// layout changes.
pub const OBJECT_DIGEST_DOMAIN_V1: &[u8] = b"kanari/object/v1";

/// Canonical object digest for the Kanari object model.
///
/// The digest commits to the **whole mutable object state**:
///
/// ```text
/// blake3(
///   len(domain) || domain ||
///   len(id) || id ||
///   version_le ||
///   len(owner_bcs) || owner_bcs ||
///   len(type_name) || type_name ||
///   len(data) || data
/// )
/// ```
///
/// Consequences (enforced by tests):
/// - changing the identity, owner, version, type name or payload changes the
///   digest,
/// - a digest is therefore a commitment to the whole object, not just its
///   payload bytes.
#[must_use]
pub fn object_digest_v1(
    id: &str,
    version: u64,
    owner_kind: &ObjectOwnerKind,
    type_name: &str,
    data: &[u8],
) -> String {
    let owner_bytes =
        bcs::to_bytes(owner_kind).expect("ObjectOwnerKind is BCS-serializable and cannot fail");
    // Object ids may arrive in short (`0xabc`) or non-canonical hex spelling.
    // Commit to the canonical 32-byte form so equivalent spellings of the same
    // object produce the same digest. Non-hex ids (only seen in malformed
    // input) fall back to the raw bytes instead of silently disappearing.
    let canonical_id = crate::object::canonical_object_id(id);
    let id_bytes = canonical_id.as_deref().unwrap_or(id).as_bytes();
    let mut buf = Vec::with_capacity(
        OBJECT_DIGEST_DOMAIN_V1.len()
            + 8
            + id_bytes.len()
            + 8
            + 8
            + owner_bytes.len()
            + 8
            + type_name.len()
            + 8
            + data.len()
            + 32,
    );
    push_len_prefixed(&mut buf, OBJECT_DIGEST_DOMAIN_V1);
    push_len_prefixed(&mut buf, id_bytes);
    buf.extend_from_slice(&version.to_le_bytes());
    push_len_prefixed(&mut buf, &owner_bytes);
    push_len_prefixed(&mut buf, type_name.as_bytes());
    push_len_prefixed(&mut buf, data);
    crate::hash::blake3_hex_0x(&buf)
}

fn push_len_prefixed(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    buf.extend_from_slice(bytes);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectRef {
    pub object_id: String,
    pub version: u64,
    pub digest: String,
}

impl ObjectRef {
    pub fn new(object_id: impl Into<String>, version: u64, digest: impl Into<String>) -> Self {
        Self { object_id: object_id.into(), version, digest: digest.into() }
    }

    pub const fn has_full_metadata(&self) -> bool {
        self.version != 0 && !self.digest.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectInput {
    pub object_ref: ObjectRef,
    pub owner: Option<ObjectOwnerKind>,
    pub mutable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GasPayment {
    pub payment_objects: Vec<ObjectRef>,
    pub owner: String,
    pub budget: u64,
    pub price: u64,
    /// Settlement coin type, e.g. `0x2::kanari::KANARI`.
    ///
    /// `None` means the legacy native gas coin and keeps every checkpoint
    /// written before multi-coin gas readable through the JSON API (`serde`
    /// fills `None` for missing fields). New BCS-encoded transactions always
    /// populate this field, so a node upgraded to multi-coin gas only replays
    /// post-upgrade history — reset devnet data on upgrade.
    #[serde(default)]
    pub coin_type: Option<String>,
    /// Pinned consensus [`crate::gas_market::GasPriceTable`] version the wallet
    /// quoted against. Currently version 1 is protocol-fixed; `None` maps to
    /// that version for legacy transactions.
    #[serde(default)]
    pub price_version: Option<u64>,
}

impl GasPayment {
    /// Canonical settlement coin type (defaults to native KANARI).
    ///
    /// Always normalized, so `0x02::..` style spellings behave identically to
    /// `0x2::..` everywhere gas is validated or charged.
    pub fn gas_coin_type(&self) -> String {
        let raw = self.coin_type.clone().unwrap_or_else(|| crate::gas_coin::GAS_COIN.to_string());
        crate::coin::CoinModule::normalize_token_type(&raw)
    }

    /// Whether this payment settles in native KANARI (legacy path).
    pub fn is_native_payment(&self) -> bool {
        crate::coin::CoinModule::is_native_token_type(&self.gas_coin_type())
    }

    /// Parse the payment owner with the strict runtime rule.
    #[must_use]
    pub fn owner_account_strict(&self) -> Option<AccountAddress> {
        AccountAddress::from_hex_literal(&self.owner).ok()
    }

    /// Parse the payment owner with the tolerant SDK-boundary rule.
    pub fn owner_account_parsed(&self) -> Result<AccountAddress, AddressParseError> {
        Address::parse_to_account_address(&self.owner)
    }

    /// Constructor used by wallets: explicit coin selection.
    pub fn new_with_coin(
        payment_objects: Vec<ObjectRef>,
        owner: String,
        budget: u64,
        price: u64,
        coin_type: Option<String>,
        price_version: Option<u64>,
    ) -> Self {
        Self { payment_objects, owner, budget, price, coin_type, price_version }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedModule {
    pub module_name: String,
    pub module_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ObjectChangeKind {
    Created,
    Mutated,
    Deleted,
    Transferred,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ObjectGraphEdgeKind {
    InputCreate,
    InputMutate,
    InputDelete,
    InputTransfer,
    SharedInputCreate,
    SharedInputMutate,
    SharedInputDelete,
    SharedInputTransfer,
    ImmutableInputCreate,
    ImmutableInputMutate,
    ImmutableInputDelete,
    ImmutableInputTransfer,
    GasCreate,
    GasMutate,
    GasDelete,
    GasTransfer,
    CallContextCreate,
    VersionSuccessor,
    Delete,
    OwnershipTransfer,
}

impl ObjectGraphEdgeKind {
    /// Stable sort key equal to the former `Debug` string ordering, without
    /// allocating one `String` per comparison on the effects hot path.
    pub fn sort_key(&self) -> &'static str {
        match self {
            Self::InputCreate => "InputCreate",
            Self::InputMutate => "InputMutate",
            Self::InputDelete => "InputDelete",
            Self::InputTransfer => "InputTransfer",
            Self::SharedInputCreate => "SharedInputCreate",
            Self::SharedInputMutate => "SharedInputMutate",
            Self::SharedInputDelete => "SharedInputDelete",
            Self::SharedInputTransfer => "SharedInputTransfer",
            Self::ImmutableInputCreate => "ImmutableInputCreate",
            Self::ImmutableInputMutate => "ImmutableInputMutate",
            Self::ImmutableInputDelete => "ImmutableInputDelete",
            Self::ImmutableInputTransfer => "ImmutableInputTransfer",
            Self::GasCreate => "GasCreate",
            Self::GasMutate => "GasMutate",
            Self::GasDelete => "GasDelete",
            Self::GasTransfer => "GasTransfer",
            Self::CallContextCreate => "CallContextCreate",
            Self::VersionSuccessor => "VersionSuccessor",
            Self::Delete => "Delete",
            Self::OwnershipTransfer => "OwnershipTransfer",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectGraphEdge {
    pub source_object_ref: ObjectRef,
    pub target_object_ref: ObjectRef,
    pub relation: ObjectGraphEdgeKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectChange {
    pub change_type: ObjectChangeKind,
    pub object_ref: ObjectRef,
    pub previous_object_ref: Option<ObjectRef>,
    pub type_name: Option<String>,
    pub owner: Option<ObjectOwnerKind>,
    pub previous_owner: Option<ObjectOwnerKind>,
    pub previous_version: Option<u64>,
    /// Coin balance carried by this object after the change, in base units.
    /// Set only for `Created` / `Transferred` coin objects (what the
    /// recipient actually received). Always `None` for `Mutated` (the
    /// balance there is a remainder, not a transferred amount) and for
    /// non-coin objects. `None` also covers history written before this
    /// field existed — clients must render those as amount unknown.
    ///
    /// NOTE: `default` without `skip_serializing_if` is load-bearing:
    /// `ObjectChange` is BCS-persisted in checkpoints, and BCS is not
    /// self-describing — skipping `None` on write would misalign every
    /// subsequent field on read.
    #[serde(default)]
    pub amount: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionEffects {
    pub status: String,
    pub gas_used: u64,
    pub gas_payment: Option<GasPayment>,
    #[serde(default)]
    pub input_objects: Vec<ObjectRef>,
    #[serde(default)]
    pub shared_inputs: Vec<ObjectRef>,
    #[serde(default)]
    pub immutable_inputs: Vec<ObjectRef>,
    #[serde(default)]
    pub gas_object_refs: Vec<ObjectRef>,
    pub object_changes: Vec<ObjectChange>,
    #[serde(default)]
    pub created: Vec<ObjectChange>,
    #[serde(default)]
    pub mutated: Vec<ObjectChange>,
    #[serde(default)]
    pub deleted: Vec<ObjectChange>,
    #[serde(default)]
    pub transferred: Vec<ObjectChange>,
    #[serde(default)]
    pub causal_edges: Vec<ObjectGraphEdge>,
    pub error_message: Option<String>,
    #[serde(default)]
    pub events: Vec<Event>,
}

#[cfg(test)]
mod object_digest_tests {
    use super::*;

    fn addr(byte: u8) -> String {
        format!("0x{}", hex::encode([byte; 32]))
    }

    fn digest(version: u64, owner: &ObjectOwnerKind, type_name: &str, data: &[u8]) -> String {
        object_digest_v1(&addr(9), version, owner, type_name, data)
    }

    #[test]
    fn digest_changes_when_id_changes() {
        let owner = ObjectOwnerKind::AddressOwner(addr(1));
        let a = object_digest_v1(&addr(9), 1, &owner, "0x2::t::T", b"data");
        let b = object_digest_v1(&addr(10), 1, &owner, "0x2::t::T", b"data");
        assert_ne!(a, b, "object id change must change digest");
    }

    #[test]
    fn digest_canonicalizes_equivalent_id_spellings() {
        let owner = ObjectOwnerKind::AddressOwner(addr(1));
        let short = "0x9";
        let full = format!("0x{:0>64}", "9");
        assert_eq!(
            object_digest_v1(short, 1, &owner, "0x2::t::T", b"data"),
            object_digest_v1(&full, 1, &owner, "0x2::t::T", b"data"),
            "short and full forms of the same object id must commit identically"
        );
    }

    #[test]
    fn digest_is_deterministic_and_domain_separated() {
        let owner = ObjectOwnerKind::AddressOwner(addr(1));
        let a = digest(1, &owner, "0x2::coin::Coin<0x2::kanari::KANARI>", b"payload");
        let b = digest(1, &owner, "0x2::coin::Coin<0x2::kanari::KANARI>", b"payload");
        assert_eq!(a, b);
        assert!(a.starts_with("0x"));
        assert_eq!(a.len(), 66);
    }

    #[test]
    fn digest_changes_when_owner_changes() {
        let data = b"same payload";
        let v1 = digest(1, &ObjectOwnerKind::AddressOwner(addr(1)), "0x2::t::T", data);
        let v2 = digest(1, &ObjectOwnerKind::AddressOwner(addr(2)), "0x2::t::T", data);
        let v3 =
            digest(1, &ObjectOwnerKind::Shared { initial_shared_version: 1 }, "0x2::t::T", data);
        assert_ne!(v1, v2, "address owner change must change digest");
        assert_ne!(v1, v3, "owner kind change must change digest");
    }

    #[test]
    fn digest_changes_when_version_changes() {
        let owner = ObjectOwnerKind::AddressOwner(addr(1));
        let v1 = digest(1, &owner, "0x2::t::T", b"data");
        let v2 = digest(2, &owner, "0x2::t::T", b"data");
        assert_ne!(v1, v2, "version change must change digest");
    }

    #[test]
    fn digest_changes_when_type_or_data_changes() {
        let owner = ObjectOwnerKind::AddressOwner(addr(1));
        let base = digest(1, &owner, "0x2::t::T", b"data");
        let other_type = digest(1, &owner, "0x2::t::U", b"data");
        let other_data = digest(1, &owner, "0x2::t::T", b"datA");
        assert_ne!(base, other_type);
        assert_ne!(base, other_data);
    }

    #[test]
    fn digest_length_prefixes_prevent_field_smearing() {
        // ("ab", "c") and ("a", "bc") must not collide.
        let owner = ObjectOwnerKind::AddressOwner(addr(1));
        let a = digest(1, &owner, "ab", b"c");
        let b = digest(1, &owner, "a", b"bc");
        assert_ne!(a, b);
    }
}
