// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Cryptographic key utilities.

use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;

#[must_use]
pub fn collection_members_key(collection_id: &str) -> Vec<u8> {
    let mut key = b"collection_members:".to_vec();
    key.extend_from_slice(collection_id.as_bytes());
    key
}

#[must_use]
pub fn object_key(id: &str) -> Vec<u8> {
    let mut key = b"object:".to_vec();
    key.extend_from_slice(id.as_bytes());
    key
}

#[must_use]
pub fn module_key(address: &AccountAddress, module_name: &str) -> String {
    format!("module:{}:{}", address.to_hex_literal(), module_name)
}

/// Index of objects whose owner is an address account.
///
/// Object-owned children deliberately use a different key space so an address
/// query can never observe a child object that merely happens to have the same
/// 32-byte parent id.
#[must_use]
pub fn owned_objects_key(owner: &AccountAddress) -> Vec<u8> {
    let mut key = b"owned_objects:".to_vec();
    key.extend_from_slice(owner.as_ref());
    key
}

/// Index of objects owned by another object (`Owner::Object`).
#[must_use]
pub fn object_owned_objects_key(parent: &AccountAddress) -> Vec<u8> {
    let mut key = b"owned_by_object:".to_vec();
    key.extend_from_slice(parent.as_ref());
    key
}

/// The derived index key for an owned object, or `None` for shared/immutable
/// objects which are not owned by anyone.
#[must_use]
pub fn owned_index_key(owner: &AccountAddress, owner_kind: &ObjectOwnerKind) -> Option<Vec<u8>> {
    match owner_kind {
        ObjectOwnerKind::AddressOwner(_) => Some(owned_objects_key(owner)),
        ObjectOwnerKind::ObjectOwner(_) => Some(object_owned_objects_key(owner)),
        ObjectOwnerKind::Shared { .. } | ObjectOwnerKind::Immutable => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_and_object_indexes_never_share_a_key() {
        let owner = AccountAddress::new([7; 32]);
        let address_key =
            owned_index_key(&owner, &ObjectOwnerKind::AddressOwner(owner.to_hex_literal()))
                .expect("address owner has an index");
        let object_key =
            owned_index_key(&owner, &ObjectOwnerKind::object_owner(owner.to_hex_literal()))
                .expect("object owner has an index");
        assert_ne!(address_key, object_key);
    }
}
