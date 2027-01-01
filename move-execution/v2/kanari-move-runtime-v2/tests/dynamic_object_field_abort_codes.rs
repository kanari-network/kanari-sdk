use anyhow::{Context, Result};
use kanari_move_runtime_v2::move_runtime::{EntryFunctionObjectContext, MoveRuntime};
use kanari_move_runtime_v2::state::StateManager;
use kanari_move_runtime_v2::storage::persistent_store::PersistentStore;
use kanari_types::transaction::{ObjectInput, ObjectOwnerKind, ObjectRef};
use move_core_types::account_address::AccountAddress;
use move_core_types::identifier::Identifier;
use move_core_types::language_storage::ModuleId;
use move_package::BuildConfig;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::tempdir;

#[path = "support/move_manifest.rs"]
mod move_manifest;

const TESTER_ADDR: &str = "0x43";

fn create_test_package() -> Result<PathBuf> {
    let dir = tempdir()?;
    let package_dir = dir.keep();
    fs::create_dir_all(package_dir.join("sources"))?;
    let dependency_path = move_manifest::kanari_system_package_path()?;
    let manifest = format!(
        "[package]\nname = \"DynamicObjectFieldE2E\"\n\n[dependencies]\nKanariSystem = {{ local = \"{}\" }}\n\n[addresses]\ntester = \"{}\"\n",
        dependency_path, TESTER_ADDR,
    );
    fs::write(package_dir.join("Move.toml"), manifest)?;
    fs::write(
        package_dir.join("sources").join("dynamic_object_field_e2e.move"),
        include_str!(
            "move_packages/dynamic_object_field_e2e/sources/dynamic_object_field_e2e.move"
        ),
    )?;
    Ok(package_dir)
}

fn compile_test_module(package_dir: &Path) -> Result<(ModuleId, Vec<u8>)> {
    let package = BuildConfig::default().compile_package(package_dir, &mut Vec::new())?;
    let unit =
        package.root_modules().next().context("compiled package should contain a root module")?;
    let module = &unit.unit;
    let module_id = ModuleId::new(
        AccountAddress::new(module.address.into_bytes()),
        Identifier::new(module.name.to_string())?,
    );
    Ok((module_id, module.serialize(None)))
}

fn object_arg(object_id: &str) -> Result<Vec<u8>> {
    let clean = object_id.strip_prefix("0x").unwrap_or(object_id);
    hex::decode(clean).context("decode object id argument")
}

/// Resolve the authoritative stored key of a committed object in the
/// versioned-only layout: `object_latest:<id>` (u64) -> `objectv:<id>:<v>`.
/// The legacy bare `object:<id>` key is no longer persisted.
fn current_object_store_key(store: &PersistentStore, object_id: &str) -> Result<Vec<u8>> {
    let canonical =
        kanari_types::object::canonical_object_id(object_id).context("canonicalize object id")?;
    let latest_key = kanari_move_runtime_v2::storage::keys::object_latest_key(&canonical);
    let version = store.load::<u64>(&latest_key)?.context("object latest pointer missing")?;
    Ok(kanari_move_runtime_v2::storage::keys::object_versioned_key(&canonical, version))
}

fn host_object_input(
    state: &StateManager,
    host_id: &str,
    owner: AccountAddress,
    mutable: bool,
) -> Result<ObjectInput> {
    let object = state.get_object(host_id)?.context("host object must exist")?;
    Ok(ObjectInput {
        object_ref: ObjectRef::new(host_id.to_string(), object.version, object.digest(host_id)),
        owner: Some(ObjectOwnerKind::address_owner(&owner)),
        mutable,
    })
}

fn call(
    runtime: &MoveRuntime,
    state: &StateManager,
    module_id: &ModuleId,
    function: &str,
    host_id: &str,
    args: Vec<Vec<u8>>,
    mutable: bool,
    ids_created: u64,
) -> Result<kanari_move_runtime_v2::changeset::ChangeSet> {
    runtime.execute_entry_function_with_object_context_and_persistence(
        module_id,
        function,
        vec![],
        args,
        EntryFunctionObjectContext {
            epoch: 0,
            object_inputs: vec![host_object_input(state, host_id, *module_id.address(), mutable)?],
            sender: Some(*module_id.address()),
            gas_info: None,
            timestamp: None,
            tx_hash: Some({
                static C: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(1);
                vec![C.fetch_add(1, std::sync::atomic::Ordering::Relaxed); 32]
            }),
            persist_runtime_state: false,
            state_view: None,
            ids_created,
        },
    )
}

fn assert_abort_code(err: &anyhow::Error, code: u64) {
    let msg = format!("{err:#}");
    assert!(
        msg.contains(&format!("sub_status: Some({code})"))
            || msg.contains(&format!(", {code})"))
            || msg.contains(&format!("code {code}")),
        "expected abort code {code}, got: {msg}"
    );
}

fn view(
    runtime: &MoveRuntime,
    state: &StateManager,
    module_id: &ModuleId,
    function: &str,
    host_id: &str,
    args: Vec<Vec<u8>>,
) -> Result<Vec<Vec<u8>>> {
    let out = runtime.execute_function_with_object_context_returns(
        module_id,
        function,
        vec![],
        args,
        EntryFunctionObjectContext {
            epoch: 0,
            object_inputs: vec![host_object_input(state, host_id, *module_id.address(), false)?],
            sender: Some(*module_id.address()),
            gas_info: None,
            timestamp: None,
            tx_hash: Some({
                static C: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(100);
                vec![C.fetch_add(1, std::sync::atomic::Ordering::Relaxed); 32]
            }),
            persist_runtime_state: false,
            state_view: None,
            ids_created: 0,
        },
    )?;
    Ok(out.1)
}

fn first_byte(bytes: &[Vec<u8>]) -> Option<u8> {
    bytes.first().and_then(|v| v.first().copied())
}

#[test]
fn dynamic_object_field_abort_and_edge_case_matrix() -> Result<()> {
    let package_dir = create_test_package()?;
    let (module_id, module_bytes) = compile_test_module(&package_dir)?;
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let mut state = StateManager::new(store.clone());
    let runtime =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let _ = runtime.publish_module(module_bytes, *module_id.address(), None, None)?;

    let create_host = runtime.execute_entry_function(
        &module_id,
        "create_host",
        vec![],
        vec![],
        Some(*module_id.address()),
        None,
        None,
    )?;
    state.apply_changeset(&create_host)?;
    state.commit()?;
    let host_id = create_host
        .created_objects
        .iter()
        .find(|(_, c)| c.type_name.ends_with("::dynamic_object_field_e2e::Host"))
        .map(|(id, _)| id.clone())
        .context("host")?;

    let key3 = bcs::to_bytes(&3u64)?;
    let add = call(
        &runtime,
        &state,
        &module_id,
        "add_child",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone(), bcs::to_bytes(&500u64)?],
        true,
        1,
    )?;
    state.apply_changeset(&add)?;
    state.commit()?;

    // duplicate add
    let err = call(
        &runtime,
        &state,
        &module_id,
        "add_child",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone(), bcs::to_bytes(&501u64)?],
        true,
        1,
    )
    .expect_err("duplicate add");
    assert_abort_code(&err, 0);

    // missing
    let err = call(
        &runtime,
        &state,
        &module_id,
        "remove_missing",
        &host_id,
        vec![object_arg(&host_id)?, bcs::to_bytes(&999u64)?],
        true,
        0,
    )
    .expect_err("remove missing");
    assert_abort_code(&err, 1);
    let err = call(
        &runtime,
        &state,
        &module_id,
        "borrow_missing",
        &host_id,
        vec![object_arg(&host_id)?, bcs::to_bytes(&999u64)?],
        false,
        0,
    )
    .expect_err("borrow missing");
    assert_abort_code(&err, 1);
    let err = call(
        &runtime,
        &state,
        &module_id,
        "borrow_mut_missing",
        &host_id,
        vec![object_arg(&host_id)?, bcs::to_bytes(&999u64)?],
        true,
        0,
    )
    .expect_err("borrow_mut missing");
    assert_abort_code(&err, 1);

    // wrong type -> EFieldTypeMismatch (2)
    let err = call(
        &runtime,
        &state,
        &module_id,
        "borrow_wrong_type",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
        false,
        0,
    )
    .expect_err("wrong type borrow");
    assert_abort_code(&err, 2);
    let err = call(
        &runtime,
        &state,
        &module_id,
        "remove_wrong_type",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
        true,
        0,
    )
    .expect_err("wrong type remove");
    assert_abort_code(&err, 2);

    // remove then add again across txs with SAME key: allowed (dynamic field object id is derived;
    // remove deletes the field object record and re-add recreates it).
    let rm = call(
        &runtime,
        &state,
        &module_id,
        "remove_child",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
        true,
        0,
    )?;
    state.apply_changeset(&rm)?;
    state.commit()?;
    let add2 = call(
        &runtime,
        &state,
        &module_id,
        "add_child",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone(), bcs::to_bytes(&777u64)?],
        true,
        1,
    )?;
    state.apply_changeset(&add2)?;
    state.commit()?;

    // different key also works
    let key4 = bcs::to_bytes(&4u64)?;
    let add_other = call(
        &runtime,
        &state,
        &module_id,
        "add_child",
        &host_id,
        vec![object_arg(&host_id)?, key4, bcs::to_bytes(&888u64)?],
        true,
        1,
    )?;
    state.apply_changeset(&add_other)?;
    state.commit()?;

    // same-tx remove then borrow must abort with the does-not-exist code.
    let err = call(
        &runtime,
        &state,
        &module_id,
        "remove_then_borrow_same_tx",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
        true,
        0,
    )
    .expect_err("borrow after same-tx DOF remove must fail");
    assert_abort_code(&err, 1);

    // same-tx remove then re-add under the same key: derived field object id is
    // reused (delete + recreate in one changeset).
    let recreated = call(
        &runtime,
        &state,
        &module_id,
        "remove_then_add_same_tx",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone(), bcs::to_bytes(&1234u64)?],
        true,
        1,
    )?;
    state.apply_changeset(&recreated)?;
    state.commit()?;
    let exists = view(
        &runtime,
        &state,
        &module_id,
        "has_child",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
    )?;
    assert_eq!(first_byte(&exists), Some(1), "re-added DOF must exist");
    let value = view(
        &runtime,
        &state,
        &module_id,
        "read_child_value",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
    )?;
    assert_eq!(value.first().cloned(), Some(bcs::to_bytes(&1234u64)?));

    // children visibility within one tx: add -> 1, remove -> 0, exists -> false,
    // and the add+remove pair emits no net dynamic-field ops.
    let key5 = bcs::to_bytes(&5u64)?;
    let churn = call(
        &runtime,
        &state,
        &module_id,
        "add_children_remove_same_tx",
        &host_id,
        vec![object_arg(&host_id)?, key5, bcs::to_bytes(&321u64)?],
        true,
        1,
    )?;
    assert!(churn.added_dynamic_fields.is_empty(), "add+remove in one tx must emit no add");
    assert!(churn.removed_dynamic_fields.is_empty(), "add+remove in one tx must emit no removal");
    state.apply_changeset(&churn)?;
    state.commit()?;

    // remove DOF and transfer the child out in the same tx: the child must
    // survive under its new owner instead of being deleted as orphan cleanup.
    let recipient = *module_id.address();
    let key6 = bcs::to_bytes(&6u64)?;
    let add6 = call(
        &runtime,
        &state,
        &module_id,
        "add_child",
        &host_id,
        vec![object_arg(&host_id)?, key6.clone(), bcs::to_bytes(&500u64)?],
        true,
        1,
    )?;
    state.apply_changeset(&add6)?;
    state.commit()?;
    let rm_transfer = call(
        &runtime,
        &state,
        &module_id,
        "remove_child_and_transfer",
        &host_id,
        vec![object_arg(&host_id)?, key6.clone(), recipient.to_vec()],
        true,
        0,
    )?;
    let transferred: Vec<String> = rm_transfer
        .created_objects
        .iter()
        .filter(|(_, c)| matches!(c.owner_kind, ObjectOwnerKind::AddressOwner(_)))
        .map(|(id, _)| id.clone())
        .collect();
    assert!(!transferred.is_empty(), "transferred child must be reported as created");
    for child in &transferred {
        assert!(
            !rm_transfer.deleted_objects.contains(child),
            "transferred child must not be deleted"
        );
    }
    state.apply_changeset(&rm_transfer)?;
    state.commit()?;
    for child in &transferred {
        let stored = state.get_object(child)?.expect("transferred child exists");
        assert_eq!(stored.owner_kind, ObjectOwnerKind::address_owner(&recipient));
    }
    let exists6 = view(
        &runtime,
        &state,
        &module_id,
        "has_child",
        &host_id,
        vec![object_arg(&host_id)?, key6],
    )?;
    assert_eq!(first_byte(&exists6), Some(0), "removed DOF must be gone");

    // nested dynamic field on a DOF child: removing the child cascades to it.
    let key7 = bcs::to_bytes(&7u64)?;
    let add_nested = call(
        &runtime,
        &state,
        &module_id,
        "add_child_with_nested_field",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone(), bcs::to_bytes(&600u64)?],
        true,
        1,
    )?;
    state.apply_changeset(&add_nested)?;
    state.commit()?;
    let field7_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &host_id,
        "0x2::dynamic_object_field::Wrapper<u64>",
        &key7,
    );
    let field7 = state.get_object(&field7_id)?.expect("dof field exists");
    let value_start = AccountAddress::LENGTH + key7.len();
    let child_addr = AccountAddress::from_bytes(
        &field7.data[value_start..value_start + AccountAddress::LENGTH],
    )?;
    let child7_id =
        kanari_types::object::canonical_object_id(&child_addr.to_hex_literal()).expect("child id");
    let nested_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &child7_id,
        "u64",
        &bcs::to_bytes(&1u64)?,
    );
    assert!(state.get_object(&child7_id)?.is_some(), "child materialized");
    assert!(state.get_object(&nested_id)?.is_some(), "nested field exists");

    let rm7 = call(
        &runtime,
        &state,
        &module_id,
        "remove_child",
        &host_id,
        vec![object_arg(&host_id)?, key7],
        true,
        0,
    )?;
    state.apply_changeset(&rm7)?;
    state.commit()?;
    assert!(state.get_object(&field7_id)?.is_none(), "dof field gone");
    assert!(state.get_object(&child7_id)?.is_none(), "child gone");
    assert!(state.get_object(&nested_id)?.is_none(), "nested field must cascade with the child");

    // nested DOF two levels deep: deleting the outer child must cascade the
    // inner field object and the grandchild.
    let k1 = bcs::to_bytes(&31u64)?;
    let k2 = bcs::to_bytes(&32u64)?;
    let cs_nested = call(
        &runtime,
        &state,
        &module_id,
        "add_nested_child",
        &host_id,
        vec![object_arg(&host_id)?, k1.clone(), k2.clone(), bcs::to_bytes(&900u64)?],
        true,
        2,
    )?;
    state.apply_changeset(&cs_nested)?;
    state.commit()?;
    let outer_field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &host_id,
        "0x2::dynamic_object_field::Wrapper<u64>",
        &k1,
    );
    let outer_field = state.get_object(&outer_field_id)?.expect("outer dof field");
    let vstart = AccountAddress::LENGTH + k1.len();
    let child1_addr =
        AccountAddress::from_bytes(&outer_field.data[vstart..vstart + AccountAddress::LENGTH])?;
    let child1_id = kanari_types::object::canonical_object_id(&child1_addr.to_hex_literal())
        .expect("child1 id");
    let inner_field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &child1_id,
        "0x2::dynamic_object_field::Wrapper<u64>",
        &k2,
    );
    let inner_field = state.get_object(&inner_field_id)?.expect("inner dof field");
    let vstart2 = AccountAddress::LENGTH + k2.len();
    let child2_addr =
        AccountAddress::from_bytes(&inner_field.data[vstart2..vstart2 + AccountAddress::LENGTH])?;
    let child2_id = kanari_types::object::canonical_object_id(&child2_addr.to_hex_literal())
        .expect("child2 id");

    let rm_outer = call(
        &runtime,
        &state,
        &module_id,
        "remove_child",
        &host_id,
        vec![object_arg(&host_id)?, k1],
        true,
        0,
    )?;
    state.apply_changeset(&rm_outer)?;
    state.commit()?;
    assert!(state.get_object(&outer_field_id)?.is_none(), "outer field gone");
    assert!(state.get_object(&child1_id)?.is_none(), "child1 gone");
    assert!(state.get_object(&inner_field_id)?.is_none(), "inner field cascaded");
    assert!(state.get_object(&child2_id)?.is_none(), "grandchild cascaded");

    // remove DOF and freeze the child in the same tx: the child must survive
    // as an immutable object instead of being deleted as orphan cleanup.
    let key8 = bcs::to_bytes(&8u64)?;
    let add8 = call(
        &runtime,
        &state,
        &module_id,
        "add_child",
        &host_id,
        vec![object_arg(&host_id)?, key8.clone(), bcs::to_bytes(&700u64)?],
        true,
        1,
    )?;
    state.apply_changeset(&add8)?;
    state.commit()?;
    let field8_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &host_id,
        "0x2::dynamic_object_field::Wrapper<u64>",
        &key8,
    );
    let field8 = state.get_object(&field8_id)?.expect("dof field exists");
    let value_start = AccountAddress::LENGTH + key8.len();
    let child8_addr = AccountAddress::from_bytes(
        &field8.data[value_start..value_start + AccountAddress::LENGTH],
    )?;
    let child8_id =
        kanari_types::object::canonical_object_id(&child8_addr.to_hex_literal()).expect("child id");

    let rm8 = call(
        &runtime,
        &state,
        &module_id,
        "remove_child_and_freeze",
        &host_id,
        vec![object_arg(&host_id)?, key8],
        true,
        0,
    )?;
    state.apply_changeset(&rm8)?;
    state.commit()?;
    assert!(!rm8.deleted_objects.contains(&child8_id), "frozen child must not be deleted");
    let frozen = state.get_object(&child8_id)?.expect("frozen child exists");
    assert_eq!(frozen.owner_kind, ObjectOwnerKind::Immutable);

    // remove DOF and share the child in the same tx: survives as shared.
    let key9 = bcs::to_bytes(&9u64)?;
    let add9 = call(
        &runtime,
        &state,
        &module_id,
        "add_child",
        &host_id,
        vec![object_arg(&host_id)?, key9.clone(), bcs::to_bytes(&800u64)?],
        true,
        1,
    )?;
    state.apply_changeset(&add9)?;
    state.commit()?;
    let field9_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &host_id,
        "0x2::dynamic_object_field::Wrapper<u64>",
        &key9,
    );
    let field9 = state.get_object(&field9_id)?.expect("dof field exists");
    let value_start = AccountAddress::LENGTH + key9.len();
    let child9_addr = AccountAddress::from_bytes(
        &field9.data[value_start..value_start + AccountAddress::LENGTH],
    )?;
    let child9_id =
        kanari_types::object::canonical_object_id(&child9_addr.to_hex_literal()).expect("child id");

    let rm9 = call(
        &runtime,
        &state,
        &module_id,
        "remove_child_and_share",
        &host_id,
        vec![object_arg(&host_id)?, key9],
        true,
        0,
    )?;
    state.apply_changeset(&rm9)?;
    state.commit()?;
    assert!(!rm9.deleted_objects.contains(&child9_id), "shared child must not be deleted");
    let shared = state.get_object(&child9_id)?.expect("shared child exists");
    assert!(
        matches!(shared.owner_kind, ObjectOwnerKind::Shared { .. }),
        "child must be shared, got {:?}",
        shared.owner_kind
    );
    Ok(())
}

#[test]
fn dynamic_object_field_corrupt_state_matrix() -> Result<()> {
    let package_dir = create_test_package()?;
    let (module_id, module_bytes) = compile_test_module(&package_dir)?;
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let mut state = StateManager::new(store.clone());
    let runtime =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let _ = runtime.publish_module(module_bytes, *module_id.address(), None, None)?;
    let create_host = runtime.execute_entry_function(
        &module_id,
        "create_host",
        vec![],
        vec![],
        Some(*module_id.address()),
        None,
        None,
    )?;
    state.apply_changeset(&create_host)?;
    state.commit()?;
    let host_id = create_host
        .created_objects
        .iter()
        .find(|(_, c)| c.type_name.ends_with("::dynamic_object_field_e2e::Host"))
        .map(|(id, _)| id.clone())
        .context("host")?;

    let key3 = bcs::to_bytes(&3u64)?;
    let add = call(
        &runtime,
        &state,
        &module_id,
        "add_child",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone(), bcs::to_bytes(&500u64)?],
        true,
        1,
    )?;
    state.apply_changeset(&add)?;
    state.commit()?;

    let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &host_id,
        "0x2::dynamic_object_field::Wrapper<u64>",
        &key3,
    );
    let field_canonical = kanari_types::object::canonical_object_id(&field_id).unwrap();
    let actual_key = current_object_store_key(&store, &field_canonical)?;
    let mut obj: kanari_move_runtime_v2::storage::object_storage::StoredObject =
        store.load(&actual_key)?.context("field object must exist")?;
    let original_field = obj.clone();
    obj.data = vec![0u8; 8]; // malformed
    store.save(&actual_key, &obj)?;

    let runtime2 =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let err = call(
        &runtime2,
        &state,
        &module_id,
        "borrow_missing",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
        false,
        0,
    )
    .expect_err("corrupt DOF bytes should not be borrowable");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("sub_status: Some(2)")
            || msg.contains("STORAGE_ERROR")
            || msg.to_lowercase().contains("malformed"),
        "unexpected: {msg}"
    );

    let err = call(
        &runtime2,
        &state,
        &module_id,
        "borrow_mut_missing",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
        true,
        0,
    )
    .expect_err("corrupt DOF bytes should not be borrowable mutably");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("sub_status: Some(2)")
            || msg.contains("STORAGE_ERROR")
            || msg.to_lowercase().contains("malformed"),
        "unexpected: {msg}"
    );

    let err = call(
        &runtime2,
        &state,
        &module_id,
        "remove_missing",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
        true,
        0,
    )
    .expect_err("corrupt DOF bytes should not be removable as typed value");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("sub_status: Some(2)")
            || msg.contains("STORAGE_ERROR")
            || msg.to_lowercase().contains("malformed"),
        "unexpected: {msg}"
    );

    let err = runtime2
        .execute_function_with_object_context_returns(
            &module_id,
            "has_child",
            vec![],
            vec![AccountAddress::from_hex_literal(&host_id)?.to_vec(), key3.clone()],
            EntryFunctionObjectContext {
                epoch: 0,
                object_inputs: vec![host_object_input(
                    &state,
                    &host_id,
                    *module_id.address(),
                    false,
                )?],
                sender: Some(*module_id.address()),
                gas_info: None,
                timestamp: None,
                tx_hash: Some(vec![20; 32]),
                persist_runtime_state: false,
                state_view: None,
                ids_created: 0,
            },
        )
        .expect_err("corrupt DOF exists_ should fail safely");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("STORAGE_ERROR") || msg.to_lowercase().contains("malformed"),
        "unexpected: {msg}"
    );

    let err = runtime2
        .execute_function_with_object_context_returns(
            &module_id,
            "has_child_with_type",
            vec![],
            vec![AccountAddress::from_hex_literal(&host_id)?.to_vec(), key3.clone()],
            EntryFunctionObjectContext {
                epoch: 0,
                object_inputs: vec![host_object_input(
                    &state,
                    &host_id,
                    *module_id.address(),
                    false,
                )?],
                sender: Some(*module_id.address()),
                gas_info: None,
                timestamp: None,
                tx_hash: Some(vec![21; 32]),
                persist_runtime_state: false,
                state_view: None,
                ids_created: 0,
            },
        )
        .expect_err("corrupt DOF exists_with_type should fail safely");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("STORAGE_ERROR") || msg.to_lowercase().contains("malformed"),
        "unexpected: {msg}"
    );

    let err = call(
        &runtime2,
        &state,
        &module_id,
        "add_child",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone(), bcs::to_bytes(&777u64)?],
        true,
        1,
    )
    .expect_err("add on corrupted existing DOF should not overwrite");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("STORAGE_ERROR")
            || msg.contains("sub_status: Some(0)")
            || msg.to_lowercase().contains("malformed"),
        "unexpected: {msg}"
    );

    // Value-level corruption: UID and name stay valid, only value bytes are garbled.
    let mut corrupted = original_field.clone();
    corrupted.data.truncate(AccountAddress::LENGTH + key3.len());
    corrupted.data.extend_from_slice(&[0xFF, 0x00, 0x13]);
    store.save(&actual_key, &corrupted)?;
    let runtime_v =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    for function in ["borrow_missing", "borrow_mut_missing", "remove_missing"] {
        let err = call(
            &runtime_v,
            &state,
            &module_id,
            function,
            &host_id,
            vec![object_arg(&host_id)?, key3.clone()],
            function != "borrow_missing",
            0,
        )
        .expect_err("corrupt DOF value bytes must not be readable as the requested type");
        assert_abort_code(&err, 2);
    }
    // exists_ stays true by name; exists_with_type compares the recorded type tag
    // only (same as Sui), so byte-level corruption is invisible to it.
    let exists = view(
        &runtime_v,
        &state,
        &module_id,
        "has_child",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
    )?;
    assert_eq!(first_byte(&exists), Some(1), "DOF still exists by name");
    let exists_wrong = view(
        &runtime_v,
        &state,
        &module_id,
        "has_child_with_wrong_type",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
    )?;
    assert_eq!(first_byte(&exists_wrong), Some(0), "wrong value type must not match");

    // `id()`/field_id derives the child id from the stored value: a value
    // shorter than a UID aborts with EInvalidChildId (3) instead of panicking.
    let err = view(
        &runtime_v,
        &state,
        &module_id,
        "child_id",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
    )
    .expect_err("short DOF value must abort in field_id");
    assert_abort_code(&err, 3);

    // Identity corruption: stored UID does not match the derived field id.
    let mut corrupted = original_field.clone();
    corrupted.data[..AccountAddress::LENGTH]
        .copy_from_slice(AccountAddress::new([0xCD; 32]).as_ref());
    store.save(&actual_key, &corrupted)?;
    let runtime_i =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let err = call(
        &runtime_i,
        &state,
        &module_id,
        "borrow_missing",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
        false,
        0,
    )
    .expect_err("mismatched DOF UID must not be readable");
    assert!(format!("{err:#}").contains("STORAGE_ERROR"), "{err:#}");

    // Restoring the original object restores typed access.
    store.save(&actual_key, &original_field)?;
    let runtime_ok =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let value = view(
        &runtime_ok,
        &state,
        &module_id,
        "read_child_value",
        &host_id,
        vec![object_arg(&host_id)?, key3.clone()],
    )?;
    assert_eq!(value.first().cloned(), Some(bcs::to_bytes(&500u64)?));
    Ok(())
}

/// Model-based differential test over the real VM: a random sequence of
/// cross-transaction DOF operations is compared, after every transaction,
/// against a shadow map through the Move view functions.
#[test]
fn dynamic_object_field_model_based_sequence() -> Result<()> {
    let package_dir = create_test_package()?;
    let (module_id, module_bytes) = compile_test_module(&package_dir)?;
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let mut state = StateManager::new(store.clone());
    let runtime =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let _ = runtime.publish_module(module_bytes, *module_id.address(), None, None)?;
    let create_host = runtime.execute_entry_function(
        &module_id,
        "create_host",
        vec![],
        vec![],
        Some(*module_id.address()),
        None,
        None,
    )?;
    state.apply_changeset(&create_host)?;
    state.commit()?;
    let host_id = create_host
        .created_objects
        .iter()
        .find(|(_, c)| c.type_name.ends_with("::dynamic_object_field_e2e::Host"))
        .map(|(id, _)| id.clone())
        .context("host")?;
    let recipient = *module_id.address();

    let mut model: BTreeMap<u64, u64> = BTreeMap::new();
    let mut rng: u64 = 0xA5A5_1234_9876_4321;
    for step in 0..8 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let key = rng % 3;
        let op = (rng >> 40) % 5;
        let mut touched = false;
        match op {
            0 if !model.contains_key(&key) => {
                let value = (rng >> 8) % 1000;
                let cs = call(
                    &runtime,
                    &state,
                    &module_id,
                    "add_child",
                    &host_id,
                    vec![object_arg(&host_id)?, bcs::to_bytes(&key)?, bcs::to_bytes(&value)?],
                    true,
                    1,
                )?;
                state.apply_changeset(&cs)?;
                state.commit()?;
                model.insert(key, value);
                touched = true;
            }
            1 if model.contains_key(&key) => {
                let cs = call(
                    &runtime,
                    &state,
                    &module_id,
                    "remove_child",
                    &host_id,
                    vec![object_arg(&host_id)?, bcs::to_bytes(&key)?],
                    true,
                    0,
                )?;
                state.apply_changeset(&cs)?;
                state.commit()?;
                model.remove(&key);
                touched = true;
            }
            2 if model.contains_key(&key) => {
                let value = (rng >> 16) % 1000;
                let cs = call(
                    &runtime,
                    &state,
                    &module_id,
                    "write_child_value",
                    &host_id,
                    vec![object_arg(&host_id)?, bcs::to_bytes(&key)?, bcs::to_bytes(&value)?],
                    true,
                    0,
                )?;
                state.apply_changeset(&cs)?;
                state.commit()?;
                model.insert(key, value);
                touched = true;
            }
            3 if model.contains_key(&key) => {
                let cs = call(
                    &runtime,
                    &state,
                    &module_id,
                    "remove_child_and_transfer",
                    &host_id,
                    vec![object_arg(&host_id)?, bcs::to_bytes(&key)?, recipient.to_vec()],
                    true,
                    0,
                )?;
                state.apply_changeset(&cs)?;
                state.commit()?;
                model.remove(&key);
                touched = true;
            }
            4 if model.contains_key(&key) => {
                let value = (rng >> 24) % 1000;
                let cs = call(
                    &runtime,
                    &state,
                    &module_id,
                    "remove_then_add_same_tx",
                    &host_id,
                    vec![object_arg(&host_id)?, bcs::to_bytes(&key)?, bcs::to_bytes(&value)?],
                    true,
                    1,
                )?;
                state.apply_changeset(&cs)?;
                state.commit()?;
                model.insert(key, value);
                touched = true;
            }
            _ => {}
        }
        if !touched {
            continue;
        }

        let exists = view(
            &runtime,
            &state,
            &module_id,
            "has_child",
            &host_id,
            vec![object_arg(&host_id)?, bcs::to_bytes(&key)?],
        )?;
        assert_eq!(
            first_byte(&exists),
            Some(model.contains_key(&key) as u8),
            "step {step}: exists mismatch for key {key}"
        );
        if let Some(expected) = model.get(&key) {
            let value = view(
                &runtime,
                &state,
                &module_id,
                "read_child_value",
                &host_id,
                vec![object_arg(&host_id)?, bcs::to_bytes(&key)?],
            )?;
            assert_eq!(
                value.first().cloned(),
                Some(bcs::to_bytes(expected)?),
                "step {step}: value mismatch for key {key}"
            );
        }
        let count = view(
            &runtime,
            &state,
            &module_id,
            "child_count",
            &host_id,
            vec![object_arg(&host_id)?, bcs::to_bytes(&0u64)?],
        )?;
        assert_eq!(
            count.first().cloned(),
            Some(bcs::to_bytes(&(model.len() as u64))?),
            "step {step}: child count mismatch"
        );
    }
    Ok(())
}
