use super::MoveVMState;
use crate::storage::object_storage::StoredObject;
use anyhow::Result;
use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;
use std::{collections::BTreeMap, sync::Arc};

#[test]
fn canonical_stored_object_is_visible_to_move_vm() -> Result<()> {
    let state = MoveVMState::new_in_memory()?;
    let owner = AccountAddress::from_hex_literal("0x1234")?;
    let owner_id = kanari_types::object::object_id_for_address(&owner);
    let key = format!("object:{owner_id}");
    let object = StoredObject {
        id: owner_id,
        owner,
        owner_kind: ObjectOwnerKind::address_owner(&owner),
        type_name: "0x2::coin::Coin<0x2::kanari::KANARI>".to_string(),
        data: vec![1, 2, 3],
        version: 1,
    };
    state.store.save(key.as_bytes(), &object)?;

    assert_eq!(state.try_get_object(&owner)?, Some(vec![1, 2, 3]));
    Ok(())
}

#[test]
fn corrupted_module_bytes_are_reported_as_storage_error() -> Result<()> {
    let state = MoveVMState::new_in_memory()?;
    let module_id = move_core_types::language_storage::ModuleId::new(
        AccountAddress::from_hex_literal("0x42")?,
        move_core_types::identifier::Identifier::new("broken")?,
    );
    let key = format!("module:{}:{}", module_id.address().to_hex_literal(), module_id.name());
    state.store.apply_raw_changes(&[(key.into_bytes(), vec![0x80])], &[])?;

    assert!(state.try_get_module(&module_id).is_err());
    Ok(())
}

#[test]
fn overlay_object_update_and_delete_shadow_persistent_state() -> Result<()> {
    let state = MoveVMState::new_in_memory()?;
    let object_id = AccountAddress::from_hex_literal("0x1234")?;
    let object_id_hex = kanari_types::object::object_id_for_address(&object_id);
    let key = format!("object:{object_id_hex}").into_bytes();
    let mut object = StoredObject {
        id: object_id_hex,
        owner: object_id,
        owner_kind: ObjectOwnerKind::address_owner(&object_id),
        type_name: "0x2::test::Value".to_string(),
        data: vec![1],
        version: 1,
    };
    state.store.save(&key, &object)?;

    object.data = vec![2];
    object.version = 2;
    let updated = state.with_overlay(Some(Arc::new(BTreeMap::from([(
        key.clone(),
        Some(bcs::to_bytes(&object)?),
    )]))));
    assert_eq!(updated.try_get_object(&object_id)?, Some(vec![2]));

    let deleted = state.with_overlay(Some(Arc::new(BTreeMap::from([(key, None)]))));
    assert_eq!(deleted.try_get_object(&object_id)?, None);
    assert_eq!(state.try_get_object(&object_id)?, Some(vec![1]));
    Ok(())
}
