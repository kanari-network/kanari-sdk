use anyhow::{Result, anyhow};
use kanari_types::object::{INITIAL_OBJECT_VERSION, UIDRecord, canonical_object_id};
use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;

use crate::changeset::CreatedObject;

/// Sui-style dynamic object field: the name is wrapped as
/// `0x2::dynamic_object_field::Wrapper<Name>`.
pub fn is_dynamic_object_field_name_type(name_type: &str) -> bool {
    name_type.contains("::dynamic_object_field::Wrapper<")
}

/// Extract child object id (UID) from a DOF field value bytes.
/// The child object's UID is the first 32 bytes of its BCS bytes.
pub fn child_object_id_from_value_bytes(value_bytes: &[u8]) -> Option<String> {
    let child_bytes = value_bytes.get(..AccountAddress::LENGTH)?;
    let addr = AccountAddress::from_bytes(child_bytes).ok()?;
    canonical_object_id(&addr.to_hex_literal())
}

/// Build the materialized child object for a DOF write.
/// The child is a real object owned by the field object.
pub fn build_child_object(
    field_id: &str,
    value_type: &str,
    value_bytes: &[u8],
) -> Result<(String, CreatedObject)> {
    let field_addr = AccountAddress::from_hex_literal(field_id)
        .map_err(|e| anyhow!("invalid dynamic object field id {field_id}: {e}"))?;
    let child_id = child_object_id_from_value_bytes(value_bytes)
        .ok_or_else(|| anyhow!("dynamic object field value missing child UID"))?;
    let child_addr = AccountAddress::from_hex_literal(&child_id)
        .map_err(|e| anyhow!("invalid dynamic object child id {child_id}: {e}"))?;
    Ok((
        child_id,
        CreatedObject {
            owner: field_addr,
            owner_kind: ObjectOwnerKind::object_owner(field_id.to_string()),
            uid: Some(UIDRecord::new(child_addr)),
            id: None,
            type_: value_type.to_string(),
            data: value_bytes.to_vec(),
            version: INITIAL_OBJECT_VERSION,
        },
    ))
}

/// For a DOF add op, compute field id and materialized child object.
pub fn child_object_for_dof_add(
    parent_id: &str,
    name_type: &str,
    name_bytes: &[u8],
    value_type: &str,
    value_bytes: &[u8],
) -> Result<(String, CreatedObject)> {
    let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        parent_id, name_type, name_bytes,
    );
    build_child_object(&field_id, value_type, value_bytes)
}

#[cfg(test)]
mod tests {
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
        let parsed =
            move_core_types::account_address::AccountAddress::from_hex_literal(&id).unwrap();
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
        assert_eq!(child.type_, "0x2::coin::Coin<u64>");
        assert_eq!(child.data, value_bytes);
        let child_addr2 =
            move_core_types::account_address::AccountAddress::from_hex_literal(&child_id).unwrap();
        assert_eq!(child_addr2, child_addr);
    }
}
