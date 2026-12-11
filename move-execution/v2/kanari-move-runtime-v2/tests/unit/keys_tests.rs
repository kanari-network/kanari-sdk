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
