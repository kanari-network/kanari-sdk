// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Cryptographic key utilities.

use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;

/// Canonical keys for derived index lists. These are the single source
/// for index-key spellings across the runtime; builders and predicates
/// below (and callers in state modules) must use these constants.
pub const OBJECT_INDEX_KEY: &[u8] = b"object_index";
pub const MODULE_INDEX_KEY: &[u8] = b"module_index";
pub const NFT_COLLECTION_INDEX_KEY: &[u8] = b"nft_collection_index";
pub const OWNER_INDEX_KEY: &[u8] = b"owner_index";
/// Index of immutable `0x2::package::Package` objects. It makes published
/// packages canonical SMT leaves without introducing per-address metadata.
pub const PACKAGE_INDEX_KEY: &[u8] = b"package_index";
pub const OWNED_OBJECTS_PREFIX: &[u8] = b"owned_objects:";
pub const OWNED_BY_OBJECT_PREFIX: &[u8] = b"owned_by_object:";
pub const COLLECTION_MEMBERS_PREFIX: &[u8] = b"collection_members:";

pub fn collection_members_key(collection_id: &str) -> Vec<u8> {
    let mut key = COLLECTION_MEMBERS_PREFIX.to_vec();
    key.extend_from_slice(collection_id.as_bytes());
    key
}

pub fn object_key(id: &str) -> Vec<u8> {
    let mut key = b"object:".to_vec();
    key.extend_from_slice(id.as_bytes());
    key
}

pub fn module_key(address: &AccountAddress, module_name: &str) -> String {
    format!("module:{}:{}", address.to_hex_literal(), module_name)
}

/// Index of objects whose owner is an address account.
///
/// Object-owned children deliberately use a different key space so an address
/// query can never observe a child object that merely happens to have the same
/// 32-byte parent id.
pub fn owned_objects_key(owner: &AccountAddress) -> Vec<u8> {
    let mut key = OWNED_OBJECTS_PREFIX.to_vec();
    key.extend_from_slice(owner.as_ref());
    key
}

/// Index of objects owned by another object (`Owner::Object`).
pub fn object_owned_objects_key(parent: &AccountAddress) -> Vec<u8> {
    let mut key = OWNED_BY_OBJECT_PREFIX.to_vec();
    key.extend_from_slice(parent.as_ref());
    key
}

/// The derived index key for an owned object, or `None` for shared/immutable
/// objects which are not owned by anyone.
pub fn owned_index_key(owner: &AccountAddress, owner_kind: &ObjectOwnerKind) -> Option<Vec<u8>> {
    match owner_kind {
        // Address-owned and immutable-owned objects both belong to the
        // owner's owned-objects list (Sui semantics: immutable objects
        // such as packages are owned by their publisher address).
        // Shared objects have no owning account and stay unindexed here.
        ObjectOwnerKind::AddressOwner(_) | ObjectOwnerKind::Immutable => {
            Some(owned_objects_key(owner))
        }
        ObjectOwnerKind::ObjectOwner(_) => Some(object_owned_objects_key(owner)),
        ObjectOwnerKind::Shared { .. } => None,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/keys_tests.rs"]
mod tests;
