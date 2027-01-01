use anyhow::Result;
use kanari_move_runtime_v2::state::StateManager;
use kanari_move_runtime_v2::storage::object_storage::StoredObject;
use kanari_move_runtime_v2::storage::persistent_store::PersistentStore;
use kanari_types::package::{Package, PackageModule};
use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;
use std::collections::BTreeSet;
use std::sync::Arc;

fn save_versioned_object(state: &StateManager, object: &StoredObject) -> Result<()> {
    let canonical = kanari_types::object::canonical_object_id(&object.id)
        .ok_or_else(|| anyhow::anyhow!("invalid object id {}", object.id))?;
    let latest_key = kanari_move_runtime_v2::storage::keys::object_latest_key(&canonical);
    let versioned_key =
        kanari_move_runtime_v2::storage::keys::object_versioned_key(&canonical, object.version);
    state.store.save(&latest_key, &object.version)?;
    state.store.save(&versioned_key, object)?;
    Ok(())
}

#[test]
fn package_covered_module_bytecode_changes_canonical_state_root() -> Result<()> {
    // Commitment is driven by Package-object coverage (publisher + module
    // names), not by the legacy `module_index` list: a module blob whose
    // publisher has a Package object naming it enters the canonical root.
    let state = StateManager::new_in_memory();
    let publisher = AccountAddress::from_hex_literal("0x1")?;
    let package_addr = AccountAddress::from_hex_literal("0x99")?;
    let package_id = kanari_types::object::object_id_for_address(&package_addr);
    let package =
        Package::new(package_addr, publisher, BTreeSet::from(["AuditModule".to_string()]));
    let stored = StoredObject {
        id: package_id.clone(),
        owner: publisher,
        owner_kind: ObjectOwnerKind::Immutable,
        type_name: PackageModule::type_tag(),
        data: bcs::to_bytes(&package)?,
        version: 1,
    };
    save_versioned_object(&state, &stored)?;

    let module_key = b"module:0x1:AuditModule";
    state.store.save(module_key, &vec![1u8, 2, 3])?;
    let first_root = state.compute_state_root();

    state.store.save(module_key, &vec![1u8, 2, 4])?;
    let second_root = state.compute_state_root();

    assert_ne!(
        first_root, second_root,
        "Package-covered Move module bytecode must be committed by the canonical state root"
    );
    Ok(())
}

#[test]
fn orphan_module_key_does_not_enter_canonical_state_root() -> Result<()> {
    let state = StateManager::new_in_memory();
    let before = state.compute_state_root();

    state.store.save(b"module:0x1:UnindexedLocalModule", &vec![9u8, 9, 9])?;

    assert_eq!(
        before,
        state.compute_state_root(),
        "unindexed runtime-local module blobs must not enter canonical state"
    );
    Ok(())
}

#[test]
fn move_resource_bytes_are_not_canonical_state() -> Result<()> {
    let state = StateManager::new_in_memory();
    let before = state.compute_state_root();

    state.store.save(b"resource:0x1:0x1::audit::Resource", &vec![7u8, 8, 9])?;

    assert_eq!(
        before,
        state.compute_state_root(),
        "object-only state must ignore legacy global-storage resource keys"
    );
    Ok(())
}

#[test]
fn shared_objects_are_canonical_and_reconstruct_without_indexes() -> Result<()> {
    let source_store = Arc::new(PersistentStore::open_in_memory()?);
    let source = StateManager::new(source_store);
    let address = AccountAddress::from_hex_literal("0xabc")?;
    let object_id = kanari_types::object::object_id_for_address(&address);
    let object = StoredObject {
        id: object_id.clone(),
        owner: AccountAddress::from_hex_literal("0x0")?,
        owner_kind: ObjectOwnerKind::Shared { initial_shared_version: 1 },
        type_name: "0x2::example::SharedObject".to_string(),
        data: vec![1, 2, 3],
        version: 1,
    };
    save_versioned_object(&source, &object)?;
    source.store.save(b"df:legacy", &vec![4u8, 5])?;
    source.store.save(b"resource:0x2:legacy", &vec![6u8, 7])?;

    let snapshot = source.try_canonical_state_snapshot()?;
    let canonical = kanari_types::object::canonical_object_id(&object_id).unwrap();
    assert!(snapshot.contains_key(format!("object:{canonical}").as_bytes()));
    assert!(!snapshot.contains_key(b"df:legacy".as_slice()));
    assert!(!snapshot.contains_key(b"resource:0x2:legacy".as_slice()));

    let reconstructed_store = Arc::new(PersistentStore::open_in_memory()?);
    let reconstructed = StateManager::new(reconstructed_store);
    save_versioned_object(&reconstructed, &object)?;
    assert_eq!(source.try_compute_state_root()?, reconstructed.try_compute_state_root()?);
    Ok(())
}
