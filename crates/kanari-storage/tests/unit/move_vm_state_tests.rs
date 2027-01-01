use super::MoveVMState;
use crate::object_storage::StoredObject;
use anyhow::Result;
use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;
use std::{collections::BTreeMap, sync::Arc};

#[test]
fn canonical_stored_object_is_visible_to_move_vm() -> Result<()> {
    let state = MoveVMState::new_in_memory()?;
    let owner = AccountAddress::from_hex_literal("0x1234")?;
    let owner_id = kanari_types::object::object_id_for_address(&owner);
    let object = StoredObject {
        id: owner_id.clone(),
        owner,
        owner_kind: ObjectOwnerKind::address_owner(&owner),
        type_name: "0x2::coin::Coin<0x2::kanari::KANARI>".to_string(),
        data: vec![1, 2, 3],
        version: 1,
    };
    state.store.save(&crate::keys::object_versioned_key(&owner_id, 1), &object)?;
    state.store.save(&crate::keys::object_latest_key(&owner_id), &1u64)?;

    assert_eq!(state.try_get_object(&owner)?, Some(vec![1, 2, 3]));
    Ok(())
}

#[test]
fn staged_framework_module_shadows_canonical_until_cleared() -> Result<()> {
    let state = MoveVMState::new_in_memory()?;
    let module_id = move_core_types::language_storage::ModuleId::new(
        AccountAddress::from_hex_literal("0x2")?,
        move_core_types::identifier::Identifier::new("staged")?,
    );
    state.save_module(&module_id, b"old")?;
    assert_eq!(state.try_get_module(&module_id)?, Some(b"old".to_vec()));

    state.stage_framework_module(&module_id, b"new")?;
    assert_eq!(state.try_get_module(&module_id)?, Some(b"new".to_vec()));
    assert_eq!(
        state.pending_framework_updates()?,
        vec![(
            crate::keys::module_key(module_id.address(), module_id.name().as_str()).into_bytes(),
            Some(b"new".to_vec())
        )]
    );

    state.clear_pending_framework_updates()?;
    assert_eq!(state.try_get_module(&module_id)?, Some(b"old".to_vec()));
    Ok(())
}

#[test]
fn framework_stage_replacement_is_single_state_transition() -> Result<()> {
    let state = MoveVMState::new_in_memory()?;
    let module_id = move_core_types::language_storage::ModuleId::new(
        AccountAddress::from_hex_literal("0x2")?,
        move_core_types::identifier::Identifier::new("atomic_stage")?,
    );
    state.save_module(&module_id, b"old")?;

    state.stage_framework_module(&module_id, b"new")?;
    let key = crate::keys::module_key(module_id.address(), module_id.name().as_str());
    let set_key = {
        let mut k = b"meta:pending_framework:set:".to_vec();
        k.extend_from_slice(key.as_bytes());
        k
    };
    let del_key = {
        let mut k = b"meta:pending_framework:del:".to_vec();
        k.extend_from_slice(key.as_bytes());
        k
    };
    assert!(state.store.load::<Vec<u8>>(&set_key)?.is_some());
    assert!(state.store.load_raw(&del_key)?.is_none());
    assert_eq!(state.pending_framework_updates()?.len(), 1);

    // A delete replaces the staged write atomically; recovery can never see
    // both a write and a tombstone for the same module.
    state.stage_framework_delete(&module_id)?;
    assert!(state.store.load::<Vec<u8>>(&set_key)?.is_none());
    assert!(state.store.load_raw(&del_key)?.is_some());
    assert_eq!(state.pending_framework_updates()?, vec![(key.into_bytes(), None)]);
    Ok(())
}

#[test]
fn framework_stage_cleanup_removes_multiple_modules_as_one_batch() -> Result<()> {
    let state = MoveVMState::new_in_memory()?;
    let first = move_core_types::language_storage::ModuleId::new(
        AccountAddress::from_hex_literal("0x2")?,
        move_core_types::identifier::Identifier::new("atomic_first")?,
    );
    let second = move_core_types::language_storage::ModuleId::new(
        AccountAddress::from_hex_literal("0x2")?,
        move_core_types::identifier::Identifier::new("atomic_second")?,
    );
    state.save_module(&first, b"old-first")?;
    state.save_module(&second, b"old-second")?;
    state.stage_framework_module(&first, b"new-first")?;
    state.stage_framework_delete(&second)?;
    assert_eq!(state.pending_framework_updates()?.len(), 2);

    state.clear_pending_framework_updates()?;
    assert!(state.pending_framework_updates()?.is_empty());
    assert_eq!(state.try_get_module(&first)?, Some(b"old-first".to_vec()));
    assert_eq!(state.try_get_module(&second)?, Some(b"old-second".to_vec()));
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
    let mut object = StoredObject {
        id: object_id_hex.clone(),
        owner: object_id,
        owner_kind: ObjectOwnerKind::address_owner(&object_id),
        type_name: "0x2::test::Value".to_string(),
        data: vec![1],
        version: 1,
    };
    state.store.save(&crate::keys::object_versioned_key(&object_id_hex, 1), &object)?;
    state.store.save(&crate::keys::object_latest_key(&object_id_hex), &1u64)?;

    object.data = vec![2];
    object.version = 2;
    let updated = state.with_state_overlay(Some(Arc::new(BTreeMap::from([
        (crate::keys::object_versioned_key(&object_id_hex, 2), Some(bcs::to_bytes(&object)?)),
        (crate::keys::object_latest_key(&object_id_hex), Some(bcs::to_bytes(&2u64)?)),
    ]))));
    assert_eq!(updated.try_get_object(&object_id)?, Some(vec![2]));

    let deleted = state.with_state_overlay(Some(Arc::new(BTreeMap::from([(
        crate::keys::object_latest_key(&object_id_hex),
        None,
    )]))));
    assert_eq!(deleted.try_get_object(&object_id)?, None);
    assert_eq!(state.try_get_object(&object_id)?, Some(vec![1]));
    Ok(())
}

#[test]
fn get_all_module_ids_derives_from_package_objects_without_persisted_index() -> Result<()> {
    // No module_index list is ever written: membership derives from the
    // Package object alone (the PTB-publish path), and an overlay tombstone
    // for the package removes its modules again.
    let state = MoveVMState::new_in_memory()?;
    let publisher = AccountAddress::from_hex_literal("0x42")?;
    let package_addr = AccountAddress::from_hex_literal("0x99")?;
    let package_id = kanari_types::object::object_id_for_address(&package_addr);
    let modules: std::collections::BTreeSet<String> =
        ["alpha".to_string(), "beta".to_string()].into_iter().collect();
    let package = kanari_types::package::Package::new(package_addr, publisher, modules);
    let object = StoredObject {
        id: package_id.clone(),
        owner: publisher,
        owner_kind: kanari_types::transaction::ObjectOwnerKind::Immutable,
        type_name: kanari_types::package::PackageModule::type_tag(),
        data: bcs::to_bytes(&package)?,
        version: 1,
    };
    state.store.save(&crate::keys::object_versioned_key(&package_id, 1), &object)?;
    state.store.save(&crate::keys::object_latest_key(&package_id), &1u64)?;

    let ids = state.get_all_module_ids()?;
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&move_core_types::language_storage::ModuleId::new(
        publisher,
        move_core_types::identifier::Identifier::new("alpha")?,
    )));
    assert!(ids.contains(&move_core_types::language_storage::ModuleId::new(
        publisher,
        move_core_types::identifier::Identifier::new("beta")?,
    )));

    let tombstoned = state.with_state_overlay(Some(Arc::new(BTreeMap::from([(
        crate::keys::object_latest_key(&package_id),
        None,
    )]))));
    assert!(tombstoned.get_all_module_ids()?.is_empty());
    Ok(())
}
