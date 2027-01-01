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

const TESTER_ADDR: &str = "0x42";

fn create_test_package() -> Result<PathBuf> {
    let dir = tempdir()?;
    let package_dir = dir.keep();
    fs::create_dir_all(package_dir.join("sources"))?;
    let dependency_path = move_manifest::kanari_system_package_path()?;
    let manifest = format!(
        "[package]\nname = \"DynamicFieldE2E\"\n\n[dependencies]\nKanariSystem = {{ local = \"{}\" }}\n\n[addresses]\ntester = \"{}\"\n",
        dependency_path, TESTER_ADDR,
    );
    fs::write(package_dir.join("Move.toml"), manifest)?;
    fs::write(
        package_dir.join("sources").join("dynamic_field_e2e.move"),
        include_str!("move_packages/dynamic_field_e2e/sources/dynamic_field_e2e.move"),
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
            tx_hash: Some(vec![7; 32]),
            persist_runtime_state: false,
            state_view: None,
            ids_created: 0,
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

#[test]
fn dynamic_field_abort_and_edge_case_matrix() -> Result<()> {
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
        .find(|(_, c)| c.type_name.ends_with("::dynamic_field_e2e::Host"))
        .map(|(id, _)| id.clone())
        .context("host")?;

    let key7 = bcs::to_bytes(&7u64)?;
    let add = call(
        &runtime,
        &state,
        &module_id,
        "add_value",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone(), bcs::to_bytes(&41u64)?],
        true,
    )?;
    state.apply_changeset(&add)?;
    state.commit()?;

    // 1) abort-code matrix (Kanari framework contract)
    let err = call(
        &runtime,
        &state,
        &module_id,
        "add_value",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone(), bcs::to_bytes(&99u64)?],
        true,
    )
    .expect_err("duplicate add");
    assert_abort_code(&err, 0); // EFieldAlreadyExists
    let err = call(
        &runtime,
        &state,
        &module_id,
        "remove_missing",
        &host_id,
        vec![object_arg(&host_id)?, bcs::to_bytes(&999u64)?],
        true,
    )
    .expect_err("remove missing");
    assert_abort_code(&err, 1); // EFieldDoesNotExist
    let err = call(
        &runtime,
        &state,
        &module_id,
        "borrow_missing",
        &host_id,
        vec![object_arg(&host_id)?, bcs::to_bytes(&999u64)?],
        false,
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
    )
    .expect_err("borrow_mut missing");
    assert_abort_code(&err, 1);

    // 2) wrong-type borrow/borrow_mut/remove -> EFieldTypeMismatch (2)
    // (distinct from missing=1; closer to Sui semantics, Kanari code value differs from Sui numbering)
    let err = call(
        &runtime,
        &state,
        &module_id,
        "borrow_wrong_type",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        false,
    )
    .expect_err("wrong type borrow");
    assert_abort_code(&err, 2);
    let err = call(
        &runtime,
        &state,
        &module_id,
        "borrow_mut_wrong_type",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        true,
    )
    .expect_err("wrong type borrow_mut");
    assert_abort_code(&err, 2);
    let err = call(
        &runtime,
        &state,
        &module_id,
        "remove_wrong_type",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        true,
    )
    .expect_err("wrong type remove");
    assert_abort_code(&err, 2);

    // 3) same-transaction sequences
    let cs = call(
        &runtime,
        &state,
        &module_id,
        "add_remove_add_same_tx",
        &host_id,
        vec![
            object_arg(&host_id)?,
            bcs::to_bytes(&88u64)?,
            bcs::to_bytes(&1u64)?,
            bcs::to_bytes(&2u64)?,
        ],
        true,
    )?;
    state.apply_changeset(&cs)?;
    state.commit()?;
    let runtime2 =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let cs2 = call(
        &runtime2,
        &state,
        &module_id,
        "remove_then_add_same_tx",
        &host_id,
        vec![object_arg(&host_id)?, bcs::to_bytes(&88u64)?, bcs::to_bytes(&3u64)?],
        true,
    )?;
    state.apply_changeset(&cs2)?;
    state.commit()?;
    let err = call(
        &runtime2,
        &state,
        &module_id,
        "borrow_mut_after_remove_same_tx",
        &host_id,
        vec![object_arg(&host_id)?, bcs::to_bytes(&88u64)?],
        true,
    )
    .expect_err("borrow_mut after remove should fail");
    assert_abort_code(&err, 1);

    // 4) name-type separation: identical payload bytes under another name type
    // must not alias an existing field. LE bytes of this u64 start with 7, so the
    // 7-byte tail is a vector<u8> whose BCS is exactly the u64 payload.
    let collision_key = 0x0102_0304_0506_0707u64;
    let collision_bytes = bcs::to_bytes(&collision_key)?;
    // BCS-encoded vector<u8> argument: the payload is the u64 LE tail, so the
    // vector serializes to exactly the same bytes as the u64 name.
    let probe_arg = collision_bytes.clone();
    assert_eq!(
        bcs::to_bytes(&probe_arg[1..].to_vec())?,
        collision_bytes,
        "vector payload must serialize to the same bytes as the u64 name"
    );
    let cs3 = call(
        &runtime2,
        &state,
        &module_id,
        "add_u64_then_probe_bytes",
        &host_id,
        vec![object_arg(&host_id)?, collision_bytes.clone(), probe_arg],
        true,
    )?;
    state.apply_changeset(&cs3)?;
    state.commit()?;

    // 4b) the same separation holds across executions (store-level, not cache):
    // the vector<u8> name sees nothing and typed borrow misses.
    let exists_bytes = view_call(
        &runtime2,
        &state,
        &module_id,
        "has_bytes_name",
        &host_id,
        vec![object_arg(&host_id)?, collision_bytes.clone()],
        52,
    )?;
    assert_eq!(
        first_byte(&exists_bytes),
        Some(0),
        "name type must separate fields across executions"
    );
    let err = call(
        &runtime2,
        &state,
        &module_id,
        "borrow_bytes_name",
        &host_id,
        vec![object_arg(&host_id)?, collision_bytes.clone()],
        false,
    )
    .expect_err("borrow under the other name type must miss");
    assert_abort_code(&err, 1);

    // 5) remove inside one tx is visible to later exists/exists_with_type/remove.
    let cs4 = call(
        &runtime2,
        &state,
        &module_id,
        "remove_then_exists_same_tx",
        &host_id,
        vec![object_arg(&host_id)?, collision_bytes.clone()],
        true,
    )?;
    state.apply_changeset(&cs4)?;
    state.commit()?;

    // 6) borrow_mut then remove in the same tx observes the mutated value.
    let key10 = bcs::to_bytes(&10u64)?;
    let add10 = call(
        &runtime2,
        &state,
        &module_id,
        "add_value",
        &host_id,
        vec![object_arg(&host_id)?, key10.clone(), bcs::to_bytes(&7u64)?],
        true,
    )?;
    state.apply_changeset(&add10)?;
    state.commit()?;
    let cs5 = call(
        &runtime2,
        &state,
        &module_id,
        "borrow_mut_then_remove_same_tx",
        &host_id,
        vec![object_arg(&host_id)?, key10.clone()],
        true,
    )?;
    state.apply_changeset(&cs5)?;
    state.commit()?;
    let exists10 = view_call(
        &runtime2,
        &state,
        &module_id,
        "has_value",
        &host_id,
        vec![object_arg(&host_id)?, key10],
        50,
    )?;
    assert_eq!(first_byte(&exists10), Some(0), "field removed in same tx must stay removed");

    // 7) add then remove in one tx: no net dynamic-field ops are emitted.
    let key11 = bcs::to_bytes(&11u64)?;
    let net = call(
        &runtime2,
        &state,
        &module_id,
        "add_then_remove_same_tx",
        &host_id,
        vec![object_arg(&host_id)?, key11, bcs::to_bytes(&5u64)?],
        true,
    )?;
    assert!(net.added_dynamic_fields.is_empty(), "add+remove in one tx must emit no add");
    assert!(net.removed_dynamic_fields.is_empty(), "add+remove in one tx must emit no removal");
    state.apply_changeset(&net)?;
    state.commit()?;

    // 8) wrong-type borrow against a cached entry aborts with type mismatch (2).
    let key12 = bcs::to_bytes(&12u64)?;
    let add12 = call(
        &runtime2,
        &state,
        &module_id,
        "add_value",
        &host_id,
        vec![object_arg(&host_id)?, key12.clone(), bcs::to_bytes(&9u64)?],
        true,
    )?;
    state.apply_changeset(&add12)?;
    state.commit()?;
    let err = call(
        &runtime2,
        &state,
        &module_id,
        "cached_wrong_type_abort",
        &host_id,
        vec![object_arg(&host_id)?, key12],
        false,
    )
    .expect_err("wrong-type borrow on a cached entry must abort");
    assert_abort_code(&err, 2);

    // 9) borrow/mutate a field added earlier in the same tx (dirty cache path).
    let key13 = bcs::to_bytes(&13u64)?;
    let cs6 = call(
        &runtime2,
        &state,
        &module_id,
        "add_then_borrow_same_tx",
        &host_id,
        vec![object_arg(&host_id)?, key13.clone(), bcs::to_bytes(&30u64)?],
        true,
    )?;
    state.apply_changeset(&cs6)?;
    state.commit()?;
    let value13 = view_call(
        &runtime2,
        &state,
        &module_id,
        "read_value",
        &host_id,
        vec![object_arg(&host_id)?, key13],
        51,
    )?;
    assert_eq!(value13.first().cloned(), Some(bcs::to_bytes(&31u64)?));

    // 10) several fields on one object stay isolated in the cache.
    let cs7 = call(
        &runtime2,
        &state,
        &module_id,
        "add_many_then_read",
        &host_id,
        vec![object_arg(&host_id)?, bcs::to_bytes(&21u64)?, bcs::to_bytes(&22u64)?],
        true,
    )?;
    state.apply_changeset(&cs7)?;
    state.commit()?;
    Ok(())
}

// Helper for view calls that return a single value (e.g., has_value, read_value).
fn view_call(
    runtime: &MoveRuntime,
    state: &StateManager,
    module_id: &ModuleId,
    function: &str,
    host_id: &str,
    args: Vec<Vec<u8>>,
    tx_seed: u8,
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
            tx_hash: Some(vec![tx_seed; 32]),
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

/// State view that serves deliberately undecodable bytes for one object and
/// falls through to the persistent store for everything else. Matches the
/// exact versioned key, any versioned key for the same canonical id, and the
/// `object_latest` pointer (so pointer-first execution actually consults the
/// corrupted versioned bytes instead of deferring to store).
struct CorruptOverlay {
    key: Vec<u8>,
    canonical_id: String,
    version: u64,
    bytes: Vec<u8>,
}

impl kanari_move_runtime_v2::StateView for CorruptOverlay {
    fn get(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        if key == self.key.as_slice() {
            return Some(Some(self.bytes.clone()));
        }
        // Intercept latest pointer so pointer-first reads route to this
        // overlay's versioned entry (otherwise defer would fall back to store).
        let latest_key =
            kanari_move_runtime_v2::storage::keys::object_latest_key(&self.canonical_id);
        if key == latest_key.as_slice() {
            return Some(Some(bcs::to_bytes(&self.version).unwrap()));
        }
        // Also intercept any versioned key for this object.
        let prefix = format!("objectv:{}:", self.canonical_id).into_bytes();
        if key.starts_with(&prefix) {
            return Some(Some(self.bytes.clone()));
        }
        None
    }

    fn materialize(&self) -> std::collections::BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        let mut map = std::collections::BTreeMap::new();
        map.insert(self.key.clone(), Some(self.bytes.clone()));
        map
    }
}

/// Distinguish value-level corruption (typed abort) from identity-level
/// corruption (invariant violation -> storage error).
#[test]
fn dynamic_field_corruption_shape_matrix() -> Result<()> {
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
        .find(|(_, c)| c.type_name.ends_with("::dynamic_field_e2e::Host"))
        .map(|(id, _)| id.clone())
        .context("host")?;

    let key7 = bcs::to_bytes(&7u64)?;
    let add = call(
        &runtime,
        &state,
        &module_id,
        "add_value",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone(), bcs::to_bytes(&41u64)?],
        true,
    )?;
    state.apply_changeset(&add)?;
    state.commit()?;

    let field_id =
        kanari_system_natives::dynamic_field::dynamic_field_object_id(&host_id, "u64", &key7);
    let field_canonical = kanari_types::object::canonical_object_id(&field_id).unwrap();
    let field_key = current_object_store_key(&store, &field_canonical)?;
    let original: kanari_move_runtime_v2::storage::object_storage::StoredObject =
        store.load(&field_key)?.context("field object must exist")?;

    // (1) Value-level corruption: UID and name stay valid, value bytes are garbled.
    let mut corrupted = original.clone();
    corrupted.data.truncate(AccountAddress::LENGTH + key7.len());
    corrupted.data.extend_from_slice(&[0xFF, 0x00, 0x13]);
    store.save(&field_key, &corrupted)?;
    let runtime_v =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    for function in ["borrow_missing", "borrow_mut_missing", "remove_missing"] {
        let err = call(
            &runtime_v,
            &state,
            &module_id,
            function,
            &host_id,
            vec![object_arg(&host_id)?, key7.clone()],
            function != "borrow_missing",
        )
        .expect_err("corrupt value bytes must not be readable as the requested type");
        assert_abort_code(&err, 2);
    }
    let exists = view_call(
        &runtime_v,
        &state,
        &module_id,
        "has_value",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        40,
    )?;
    assert_eq!(first_byte(&exists), Some(1), "field still exists by name");
    let exists_typed = view_call(
        &runtime_v,
        &state,
        &module_id,
        "has_value_with_type",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        41,
    )?;
    // exists_with_type only compares the recorded type tag (same as Sui); it does
    // not deserialize the value, so corrupt value bytes still report a type match.
    // Only borrow/borrow_mut/remove detect byte-level corruption.
    assert_eq!(first_byte(&exists_typed), Some(1), "type-level exists still matches");
    let err = call(
        &runtime_v,
        &state,
        &module_id,
        "add_value",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone(), bcs::to_bytes(&99u64)?],
        true,
    )
    .expect_err("add must not overwrite a corrupt-but-existing field");
    assert_abort_code(&err, 0);

    // (1b) Empty value region: name matches, value bytes are empty.
    let mut corrupted = original.clone();
    corrupted.data.truncate(AccountAddress::LENGTH + key7.len());
    store.save(&field_key, &corrupted)?;
    let err = call(
        &runtime_v,
        &state,
        &module_id,
        "borrow_missing",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        false,
    )
    .expect_err("empty value region must not be readable");
    assert_abort_code(&err, 2);

    // (2) Identity corruption: stored UID does not match the derived field id.
    let mut corrupted = original.clone();
    corrupted.data[..AccountAddress::LENGTH]
        .copy_from_slice(AccountAddress::new([0xAB; 32]).as_ref());
    store.save(&field_key, &corrupted)?;
    let runtime_i =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let err = call(
        &runtime_i,
        &state,
        &module_id,
        "borrow_missing",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        false,
    )
    .expect_err("mismatched UID must not be readable");
    assert!(format!("{err:#}").contains("STORAGE_ERROR"), "{err:#}");

    // (3) Owner corruption: field object no longer owned by the parent.
    let mut corrupted = original.clone();
    corrupted.owner_kind = ObjectOwnerKind::address_owner(module_id.address());
    store.save(&field_key, &corrupted)?;
    let err = call(
        &runtime_i,
        &state,
        &module_id,
        "borrow_missing",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        false,
    )
    .expect_err("mis-owned field object must not be readable");
    assert!(format!("{err:#}").contains("STORAGE_ERROR"), "{err:#}");

    // (4) Type corruption: not a dynamic-field Field object.
    let mut corrupted = original.clone();
    corrupted.type_name = "0x2::coin::Coin<u64>".to_string();
    store.save(&field_key, &corrupted)?;
    let err = call(
        &runtime_i,
        &state,
        &module_id,
        "borrow_missing",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        false,
    )
    .expect_err("non-Field object must not be readable");
    assert!(format!("{err:#}").contains("STORAGE_ERROR"), "{err:#}");

    // (4b) Type tag is not even parseable.
    let mut corrupted = original.clone();
    corrupted.type_name = "not a type".to_string();
    store.save(&field_key, &corrupted)?;
    let err = call(
        &runtime_i,
        &state,
        &module_id,
        "borrow_missing",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        false,
    )
    .expect_err("unparseable type tag must not be readable");
    assert!(format!("{err:#}").contains("STORAGE_ERROR"), "{err:#}");

    // (4c) Field type with the wrong number of type parameters.
    let mut corrupted = original.clone();
    corrupted.type_name = "0x2::dynamic_field::Field<u64>".to_string();
    store.save(&field_key, &corrupted)?;
    let err = call(
        &runtime_i,
        &state,
        &module_id,
        "borrow_missing",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        false,
    )
    .expect_err("Field with wrong arity must not be readable");
    assert!(format!("{err:#}").contains("STORAGE_ERROR"), "{err:#}");

    // (4c-2) Name-region corruption: UID intact, one name byte flipped, so the
    // stored name no longer matches the derived field id's name.
    let mut corrupted = original.clone();
    corrupted.data[AccountAddress::LENGTH] ^= 0xFF;
    store.save(&field_key, &corrupted)?;
    let err = call(
        &runtime_i,
        &state,
        &module_id,
        "borrow_missing",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        false,
    )
    .expect_err("corrupted name region must not be readable");
    assert!(format!("{err:#}").contains("STORAGE_ERROR"), "{err:#}");

    // (4d) Overlay decode failure: the state view returns undecodable bytes for
    // the field object key (persistent store still holds the valid object).
    store.save(&field_key, &original)?;
    let field_version = store
        .load::<u64>(&kanari_move_runtime_v2::storage::keys::object_latest_key(&field_canonical))?
        .context("field latest version")?;
    let overlay = Arc::new(CorruptOverlay {
        key: field_key.clone(),
        canonical_id: field_canonical.clone(),
        version: field_version,
        bytes: vec![0xFF; 7],
    });
    let runtime_o =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let err = runtime_o
        .execute_entry_function_with_object_context_and_persistence(
            &module_id,
            "borrow_missing",
            vec![],
            vec![object_arg(&host_id)?, key7.clone()],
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
                tx_hash: Some(vec![94; 32]),
                persist_runtime_state: false,
                state_view: Some(overlay),
                ids_created: 0,
            },
        )
        .expect_err("undecodable overlay bytes must not be readable");
    let msg = format!("{err:#}");
    assert!(msg.contains("STORAGE_ERROR"), "{msg}");
    assert!(msg.to_lowercase().contains("overlay"), "{msg}");

    // (4e) Concurrent/speculative path: a writer installs corrupt bytes in a
    // multi-version state; a tracked reader records the observed version, and a
    // later incarnation change invalidates that read (Block-STM validation).
    store.save(&field_key, &original)?;
    let mv = kanari_move_runtime_v2::MultiVersionState::new(None);
    let latest_key = kanari_move_runtime_v2::storage::keys::object_latest_key(&field_canonical);
    let mut delta = kanari_move_runtime_v2::VersionDelta::new();
    // Pointer-first reads consult object_latest before the versioned entry,
    // so the speculative pointer must also be present in the MV overlay.
    delta.insert(latest_key.clone(), Some(Some(bcs::to_bytes(&field_version)?)));
    delta.insert(field_key.clone(), Some(Some(vec![0xFF; 7])));
    mv.install(1, delta);
    let log = kanari_move_runtime_v2::MultiVersionState::new_read_log();
    let tracked = mv.view_at_tracked(3, log.clone());
    let runtime_mv =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let err = runtime_mv
        .execute_entry_function_with_object_context_and_persistence(
            &module_id,
            "borrow_missing",
            vec![],
            vec![object_arg(&host_id)?, key7.clone()],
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
                tx_hash: Some(vec![95; 32]),
                persist_runtime_state: false,
                state_view: Some(tracked),
                ids_created: 0,
            },
        )
        .expect_err("corrupt speculative version must not be readable");
    assert!(format!("{err:#}").contains("STORAGE_ERROR"), "{err:#}");

    let observed = {
        let guard = log.read().unwrap_or_else(|p| p.into_inner());
        guard.get(&field_key).copied()
    };
    assert!(
        matches!(observed, Some(Some((1, _)))),
        "read must be tracked at writer 1: {observed:?}"
    );
    // A newer incarnation changes the key: the logged version no longer matches.
    let mut delta2 = kanari_move_runtime_v2::VersionDelta::new();
    delta2.insert(field_key.clone(), Some(None));
    let (_, changed) = mv.install_with_change(2, delta2);
    assert!(changed, "changing the key must report a change");
    assert_ne!(
        mv.latest_version(3, &field_key),
        observed.flatten(),
        "stale read must be invalidated"
    );

    // (5) Restoring the original object restores typed access.
    store.save(&field_key, &original)?;
    let runtime_ok =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let value = view_call(
        &runtime_ok,
        &state,
        &module_id,
        "read_value",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        42,
    )?;
    assert_eq!(value.first().cloned(), Some(bcs::to_bytes(&41u64)?));
    Ok(())
}

#[test]
fn dynamic_field_corrupt_state_matrix() -> Result<()> {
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
        .find(|(_, c)| c.type_name.ends_with("::dynamic_field_e2e::Host"))
        .map(|(id, _)| id.clone())
        .context("host")?;

    let key7 = bcs::to_bytes(&7u64)?;
    let add = call(
        &runtime,
        &state,
        &module_id,
        "add_value",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone(), bcs::to_bytes(&41u64)?],
        true,
    )?;
    state.apply_changeset(&add)?;
    state.commit()?;

    // Corrupt stored field object bytes: borrow must fail safely (no forged value).
    // For an existing field whose stored bytes no longer deserialize for the requested type,
    // Kanari now reports EFieldTypeMismatch (2) instead of collapsing to missing.
    let field_id =
        kanari_system_natives::dynamic_field::dynamic_field_object_id(&host_id, "u64", &key7);
    let field_canonical = kanari_types::object::canonical_object_id(&field_id).unwrap();
    let field_key = current_object_store_key(&store, &field_canonical)?;
    let mut obj: kanari_move_runtime_v2::storage::object_storage::StoredObject =
        store.load(&field_key)?.context("field object must exist")?;
    obj.data = vec![0u8; 8]; // malformed
    store.save(&field_key, &obj)?;

    let runtime2 =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    let err = call(
        &runtime2,
        &state,
        &module_id,
        "borrow_missing",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        false,
    )
    .expect_err("corrupt field bytes should not be borrowable");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("sub_status: Some(2)")
            || msg.contains("STORAGE_ERROR")
            || msg.to_lowercase().contains("malformed"),
        "unexpected error for corrupt field: {msg}"
    );

    // borrow_mut/remove on corrupt bytes should also fail safely (no silent success)
    let err = call(
        &runtime2,
        &state,
        &module_id,
        "borrow_mut_missing",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone()],
        true,
    )
    .expect_err("corrupt field bytes should not be borrowable mutably");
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
        vec![object_arg(&host_id)?, key7.clone()],
        true,
    )
    .expect_err("corrupt field bytes should not be removable as typed value");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("sub_status: Some(2)")
            || msg.contains("STORAGE_ERROR")
            || msg.to_lowercase().contains("malformed"),
        "unexpected: {msg}"
    );

    // On corrupted stored object bytes, Kanari currently surfaces STORAGE_ERROR for field lookups.
    // This is safe (no forged reads/writes) though less ergonomic than a typed abort.
    let err = runtime2
        .execute_function_with_object_context_returns(
            &module_id,
            "has_value",
            vec![],
            vec![AccountAddress::from_hex_literal(&host_id)?.to_vec(), key7.clone()],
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
                tx_hash: Some(vec![19; 32]),
                persist_runtime_state: false,
                state_view: None,
                ids_created: 0,
            },
        )
        .expect_err("corrupt field exists_ should fail safely");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("STORAGE_ERROR") || msg.to_lowercase().contains("malformed"),
        "unexpected: {msg}"
    );

    let err = runtime2
        .execute_function_with_object_context_returns(
            &module_id,
            "has_value_with_type",
            vec![],
            vec![AccountAddress::from_hex_literal(&host_id)?.to_vec(), key7.clone()],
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
        .expect_err("corrupt field exists_with_type should fail safely");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("STORAGE_ERROR") || msg.to_lowercase().contains("malformed"),
        "unexpected: {msg}"
    );

    // add on corrupted-but-present name should also fail safely (no overwrite)
    let err = call(
        &runtime2,
        &state,
        &module_id,
        "add_value",
        &host_id,
        vec![object_arg(&host_id)?, key7.clone(), bcs::to_bytes(&99u64)?],
        true,
    )
    .expect_err("add on corrupted existing field should not silently overwrite");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("STORAGE_ERROR")
            || msg.contains("sub_status: Some(0)")
            || msg.to_lowercase().contains("malformed"),
        "unexpected: {msg}"
    );
    Ok(())
}

/// Model-based differential test over the real VM for plain dynamic fields:
/// a random cross-transaction sequence of add/remove/write is compared with a
/// shadow map through the Move view functions after every transaction.
#[test]
fn dynamic_field_model_based_sequence() -> Result<()> {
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
        .find(|(_, c)| c.type_name.ends_with("::dynamic_field_e2e::Host"))
        .map(|(id, _)| id.clone())
        .context("host")?;

    let mut model: BTreeMap<u64, u64> = BTreeMap::new();
    let mut rng: u64 = 0x1234_ABCD_5678_EF01;
    for step in 0..14 {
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
                    "add_value",
                    &host_id,
                    vec![object_arg(&host_id)?, bcs::to_bytes(&key)?, bcs::to_bytes(&value)?],
                    true,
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
                    "remove_value",
                    &host_id,
                    vec![object_arg(&host_id)?, bcs::to_bytes(&key)?],
                    true,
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
                    "write_value",
                    &host_id,
                    vec![object_arg(&host_id)?, bcs::to_bytes(&key)?, bcs::to_bytes(&value)?],
                    true,
                )?;
                state.apply_changeset(&cs)?;
                state.commit()?;
                model.insert(key, value);
                touched = true;
            }
            3 if model.contains_key(&key) => {
                let value = (rng >> 24) % 1000;
                let cs = call(
                    &runtime,
                    &state,
                    &module_id,
                    "remove_then_add_same_tx",
                    &host_id,
                    vec![object_arg(&host_id)?, bcs::to_bytes(&key)?, bcs::to_bytes(&value)?],
                    true,
                )?;
                state.apply_changeset(&cs)?;
                state.commit()?;
                model.insert(key, value);
                touched = true;
            }
            4 if !model.contains_key(&key) => {
                let cs = call(
                    &runtime,
                    &state,
                    &module_id,
                    "add_then_remove_same_tx",
                    &host_id,
                    vec![object_arg(&host_id)?, bcs::to_bytes(&key)?, bcs::to_bytes(&1u64)?],
                    true,
                )?;
                state.apply_changeset(&cs)?;
                state.commit()?;
                // add+remove nets to nothing: the model stays absent.
                touched = true;
            }
            _ => {}
        }
        if !touched {
            continue;
        }

        let exists = view_call(
            &runtime,
            &state,
            &module_id,
            "has_value",
            &host_id,
            vec![object_arg(&host_id)?, bcs::to_bytes(&key)?],
            60,
        )?;
        assert_eq!(
            first_byte(&exists),
            Some(model.contains_key(&key) as u8),
            "step {step}: exists mismatch for key {key}"
        );
        if let Some(expected) = model.get(&key) {
            let value = view_call(
                &runtime,
                &state,
                &module_id,
                "read_value",
                &host_id,
                vec![object_arg(&host_id)?, bcs::to_bytes(&key)?],
                61,
            )?;
            assert_eq!(
                value.first().cloned(),
                Some(bcs::to_bytes(expected)?),
                "step {step}: value mismatch for key {key}"
            );
        }
    }
    Ok(())
}
