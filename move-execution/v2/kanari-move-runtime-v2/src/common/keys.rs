// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Cryptographic key utilities.

use kanari_storage::keys::OBJECT_KEY_PREFIX;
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

/// Deterministic-access fence keys (single spellings; access manifests and
/// their readers must never re-spell these literals).
pub const DELETE_MISSING_VERSION_FENCE: &[u8] = b"delete_missing_version";
pub const DYNAMIC_FIELD_MISSING_VERSION_FENCE: &[u8] = b"dynamic_field_missing_version";
pub const OBJECT_OWNED_CHILDREN_FENCE: &[u8] = b"object_owned_children:*";
pub const UNTRACED_DYNAMIC_FIELD_FENCE: &[u8] = b"dynamic_field:*";

/// Prefix of the per-owner deterministic-access key (e.g. publish/owner
/// index mutations by one sender conflict with each other).
pub const OWNER_ACCESS_PREFIX: &[u8] = b"owner:";

/// Per-owner deterministic-access key from an owner hex literal.
pub fn owner_access_key(owner_hex: &str) -> Vec<u8> {
    let mut key = OWNER_ACCESS_PREFIX.to_vec();
    key.extend_from_slice(owner_hex.as_bytes());
    key
}

pub fn collection_members_key(collection_id: &str) -> Vec<u8> {
    let mut key = COLLECTION_MEMBERS_PREFIX.to_vec();
    key.extend_from_slice(collection_id.as_bytes());
    key
}

pub fn object_key(id: &str) -> Vec<u8> {
    let mut key = OBJECT_KEY_PREFIX.to_vec();
    key.extend_from_slice(id.as_bytes());
    key
}

/// Immutable version-history entry key, delegated to the storage layer's
/// single spelling (`objectv:<id>:<version_be>`).
#[must_use]
pub fn object_versioned_key(id: &str, version: u64) -> Vec<u8> {
    kanari_storage::keys::object_versioned_key(id, version)
}

/// Latest-version pointer key, delegated to the storage layer's single
/// spelling (`object_latest:<id>`).
#[must_use]
pub fn object_latest_key(id: &str) -> Vec<u8> {
    kanari_storage::keys::object_latest_key(id)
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

/// The derived index key for an owned object, or `None` for shared objects
/// which are not owned by anyone.
///
/// Single implementation with the storage layer (`kanari_storage::keys`):
/// the runtime and the SDK must never disagree about the owner index.
pub fn owned_index_key(owner: &AccountAddress, owner_kind: &ObjectOwnerKind) -> Option<Vec<u8>> {
    kanari_storage::keys::owned_index_key(owner, owner_kind)
}

#[cfg(test)]
#[path = "../../tests/unit/keys_tests.rs"]
mod tests;
