use super::*;

#[test]
fn detects_wrapper_name() {
    assert!(is_dynamic_object_field_name_type("0x2::dynamic_object_field::Wrapper<u64>"));
    assert!(!is_dynamic_object_field_name_type("0x2::dynamic_field::Field<u64, u64>"));
}

#[test]
fn child_object_id_reads_uid_prefix() {
    let mut bytes = vec![0u8; 40];
    bytes[0] = 0xAA;
    bytes[31] = 0xBB;
    let id = child_object_id_from_value_bytes(&bytes).expect("id");
    let expected = format!("0x{}", hex::encode(&bytes[..32]));
    // canonical_object_id may normalize, but should represent same bytes
    let parsed = move_core_types::account_address::AccountAddress::from_hex_literal(&id).unwrap();
    let expected_addr =
        move_core_types::account_address::AccountAddress::from_bytes(&bytes[..32]).unwrap();
    assert_eq!(parsed, expected_addr);
    assert!(!expected.is_empty());
}

#[test]
fn build_child_object_is_object_owned_by_field() {
    let field_id = "0x0000000000000000000000000000000000000000000000000000000000000002";
    let mut value_bytes = vec![0u8; 40];
    value_bytes[31] = 0x33;
    let (child_id, child) =
        build_child_object(field_id, "0x2::coin::Coin<u64>", &value_bytes).unwrap();
    let child_addr =
        move_core_types::account_address::AccountAddress::from_hex_literal(&child_id).unwrap();
    assert!(child.uid.is_some());
    assert_eq!(
        child.owner,
        move_core_types::account_address::AccountAddress::from_hex_literal(field_id).unwrap()
    );
    assert_eq!(child.owner_kind, ObjectOwnerKind::object_owner(field_id.to_string()));
    assert_eq!(child.version, kanari_types::object::INITIAL_OBJECT_VERSION);
    assert_eq!(child.type_name, "0x2::coin::Coin<u64>");
    assert_eq!(child.data, value_bytes);
    let child_addr2 =
        move_core_types::account_address::AccountAddress::from_hex_literal(&child_id).unwrap();
    assert_eq!(child_addr2, child_addr);
}
