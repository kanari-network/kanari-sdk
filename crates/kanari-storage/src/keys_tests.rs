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

#[test]
fn immutable_objects_are_indexed_under_their_owner_like_the_runtime() {
    let owner = AccountAddress::new([9; 32]);
    assert_eq!(
        owned_index_key(&owner, &ObjectOwnerKind::Immutable),
        Some(owned_objects_key(&owner)),
        "must match the runtime's Sui-style immutable ownership indexing"
    );
    assert_eq!(
        owned_index_key(&owner, &ObjectOwnerKind::Shared { initial_shared_version: 1 }),
        None
    );
}
