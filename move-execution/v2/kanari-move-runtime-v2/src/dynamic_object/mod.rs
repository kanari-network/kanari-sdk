use anyhow::{Result, anyhow};
use kanari_types::address::Address;
use kanari_types::object::{INITIAL_OBJECT_VERSION, UIDRecord, canonical_object_id};
use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;
use move_core_types::language_storage::StructTag;
use std::str::FromStr;

use crate::changeset::CreatedObject;

/// Sui-style dynamic object field: the name is wrapped as
/// `0x2::dynamic_object_field::Wrapper<Name>`.
///
/// Address-strict: a user module named `dynamic_object_field` must not be
/// mistaken for the canonical wrapper (its value is not materialized as a
/// child object, so supply decoding must not discard it).
pub fn is_dynamic_object_field_name_type(name_type: &str) -> bool {
    match StructTag::from_str(name_type) {
        Ok(tag) => {
            tag.address == kanari_types::address::Address::kanari_system_account_address()
                && tag.module.as_str() == "dynamic_object_field"
                && tag.name.as_str() == "Wrapper"
        }
        Err(_) => false,
    }
}

pub const DYNAMIC_FIELD_MODULE: &str = "dynamic_field";
pub const DYNAMIC_FIELD_STRUCT: &str = "Field";

/// Canonical `0x2::dynamic_field::Field<K, V>` type predicate
/// (address-strict, exactly two type parameters).
pub fn is_dynamic_field_type(type_name: &str) -> bool {
    StructTag::from_str(type_name).is_ok_and(|tag| {
        tag.address == Address::kanari_system_account_address()
            && tag.module.as_str() == DYNAMIC_FIELD_MODULE
            && tag.name.as_str() == DYNAMIC_FIELD_STRUCT
            && tag.type_params.len() == 2
    })
}

/// Canonical prefix of a dynamic-field object type (`0x2::dynamic_field::Field<`).
pub fn dynamic_field_type_prefix() -> String {
    format!(
        "{}::{}::{}<",
        Address::KANARI_SYSTEM_ADDRESS,
        DYNAMIC_FIELD_MODULE,
        DYNAMIC_FIELD_STRUCT
    )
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
            type_name: value_type.to_string(),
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
#[path = "../../tests/unit/dynamic_object_tests.rs"]
mod tests;
