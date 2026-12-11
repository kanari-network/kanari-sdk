// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::address::Address;
use crate::object::{UIDRecord, object_id_for_address};
use move_core_types::account_address::AccountAddress;
use serde::{Deserialize, Serialize};

/// Host-side mirror of the canonical `NftCap` Move object.
///
/// Its `UID.address` is the object id; the cap is never stored under a scalar
/// `nft:` record.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct NftCapRecord {
    pub id: UIDRecord,
    pub remaining: u64,
    pub issued_counter: u64,
    pub collection_id: AccountAddress,
}

impl NftCapRecord {
    /// Create a new NftCap
    pub fn new(
        id: UIDRecord,
        remaining: u64,
        issued_counter: u64,
        collection_id: AccountAddress,
    ) -> Self {
        Self { id, remaining, issued_counter, collection_id }
    }

    pub fn remaining(&self) -> u64 {
        self.remaining
    }

    pub fn issued(&self) -> u64 {
        self.issued_counter
    }

    /// Consume one supply unit for minting (panics on no supply)
    pub fn consume_for_mint(&mut self) {
        assert!(self.remaining > 0, "no supply");
        self.issued_counter = self.issued_counter.saturating_add(1);
        self.remaining = self.remaining.saturating_sub(1);
    }

    /// Return one supply unit to the cap (used on burn)
    pub fn return_from_burn(&mut self) {
        self.remaining = self.remaining.saturating_add(1);
    }

    pub fn cap_collection_id(&self) -> AccountAddress {
        self.collection_id
    }

    /// Canonical object id of this cap. The `UID` address is the object
    /// identity, exactly as for every other Move object.
    pub fn object_id(&self) -> String {
        object_id_for_address(&self.id.address())
    }
}

/// Collection module constants and utilities
pub struct CollectionModule;

impl CollectionModule {
    pub const COLLECTION_MODULE: &'static str = "collection";
    pub const COLLECTION_STRUCT: &'static str = "Collection";
    pub const NFTCAP_STRUCT: &'static str = "NftCap";

    /// Legacy module name of the NFT definition.
    pub const NFT_MODULE: &'static str = "nft";
    pub const NFT_STRUCT: &'static str = "Nft";

    /// Abort codes from `collection.move`.
    pub const E_NO_SUPPLY: u64 = 1;
    pub const E_NOT_COLLECTION_CREATOR: u64 = 2;
    pub const E_CAP_COLLECTION_MISMATCH: u64 = 3;

    /// Fully qualified `NftCap` object type. The cap is a normal Move object,
    /// not a scalar `nft:` record.
    pub fn nft_cap_type() -> String {
        format!(
            "{}::{}::{}",
            Address::KANARI_SYSTEM_ADDRESS,
            Self::COLLECTION_MODULE,
            Self::NFTCAP_STRUCT
        )
    }

    /// Whether a type name is an `NftCap` object type.
    pub fn is_nft_cap_type(type_name: &str) -> bool {
        type_name.contains(&format!("::{}::{}", Self::COLLECTION_MODULE, Self::NFTCAP_STRUCT))
    }

    /// Whether a type name is a `Collection` object type.
    pub fn is_collection_type(type_name: &str) -> bool {
        type_name.contains(&format!("::{}::{}", Self::COLLECTION_MODULE, Self::COLLECTION_STRUCT))
    }
    /// Get function names used in collection module
    pub fn function_names() -> CollectionFunctions {
        CollectionFunctions {
            create_collection: "create_collection",
            collection_id: "collection_id",
            cap_collection_id: "cap_collection_id",
            collection_creator: "collection_creator",
            max_supply: "max_supply",
            update_metadata: "update_metadata",
            remaining: "remaining",
            issued: "issued",
            consume_for_mint: "consume_for_mint",
            return_from_burn: "return_from_burn",
            transfer_collection: "transfer_collection",
            transfer_cap: "transfer_cap",
        }
    }
}

/// Collection module function names
pub struct CollectionFunctions {
    pub create_collection: &'static str,
    pub collection_id: &'static str,
    pub cap_collection_id: &'static str,
    pub collection_creator: &'static str,
    pub max_supply: &'static str,
    pub update_metadata: &'static str,
    pub remaining: &'static str,
    pub issued: &'static str,
    pub consume_for_mint: &'static str,
    pub return_from_burn: &'static str,
    pub transfer_collection: &'static str,
    pub transfer_cap: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address::Address as KanariAddress;

    #[test]
    fn test_nftcap_consume_and_return() {
        let uid = UIDRecord::from_hex_literal(KanariAddress::STD_ADDRESS).unwrap();
        let mut cap = NftCapRecord::new(
            uid,
            2,
            0,
            AccountAddress::from_hex_literal(KanariAddress::STD_ADDRESS).unwrap(),
        );

        assert_eq!(cap.remaining(), 2);
        cap.consume_for_mint();
        assert_eq!(cap.remaining(), 1);
        assert_eq!(cap.issued(), 1);

        cap.return_from_burn();
        assert_eq!(cap.remaining(), 2);
    }
}
