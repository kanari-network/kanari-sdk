#![allow(dead_code)]
// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared fixtures for kanari-move-runtime-v2 integration tests.
//!
//! Included per test file via `#[path = "support/common.rs"] mod common;`
//! (same pattern as `support/move_manifest.rs`). Add new shared helpers
//! here instead of copying them into individual test files.

use anyhow::{Context, Result};
use kanari_move_runtime_v2::changeset::{ChangeSet, CreatedObject};
use kanari_move_runtime_v2::move_runtime::{EntryFunctionObjectContext, MoveRuntime};
use kanari_move_runtime_v2::state::StateManager;
use kanari_move_runtime_v2::storage::persistent_store::PersistentStore;
use kanari_types::transaction::{ObjectInput, ObjectOwnerKind, ObjectRef};
use move_core_types::account_address::AccountAddress;
use move_core_types::identifier::Identifier;
use move_core_types::language_storage::{ModuleId, TypeTag};
use move_package::BuildConfig;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::tempdir;

#[path = "move_manifest.rs"]
pub mod move_manifest;

/// Create a one-module test package depending on KanariSystem, with the
/// module source written to `sources/<module_name>.move`.
pub fn create_test_package(
    package_name: &str,
    module_name: &str,
    source: &str,
    tester_addr: &str,
) -> Result<PathBuf> {
    create_test_package_with_deps(
        package_name,
        tester_addr,
        &[("KanariSystem", move_manifest::kanari_system_package_path()?)],
        &[(&format!("{module_name}.move"), source)],
    )
}

/// Create a test package with explicit dependencies and source files
/// (`sources` maps file name -> Move source).
pub fn create_test_package_with_deps(
    package_name: &str,
    tester_addr: &str,
    dependencies: &[(&str, String)],
    sources: &[(&str, &str)],
) -> Result<PathBuf> {
    let dir = tempdir()?;
    let package_dir = dir.keep();
    fs::create_dir_all(package_dir.join("sources"))?;

    let mut manifest = format!("[package]\nname = \"{package_name}\"\n");
    if !dependencies.is_empty() {
        manifest.push_str("\n[dependencies]\n");
        for (name, path) in dependencies {
            manifest.push_str(&format!("{name} = {{ local = \"{path}\" }}\n"));
        }
    }
    manifest.push_str(&format!("\n[addresses]\ntester = \"{tester_addr}\"\n"));
    fs::write(package_dir.join("Move.toml"), manifest)?;
    for (file_name, source) in sources {
        fs::write(package_dir.join("sources").join(file_name), source)?;
    }

    Ok(package_dir)
}

pub fn compile_test_module(package_dir: &Path) -> Result<(ModuleId, Vec<u8>)> {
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

/// Compile every root module of a package (packages may declare several
/// modules; callers must publish all of them before referencing their types).
pub fn compile_test_package(package_dir: &Path) -> Result<Vec<(ModuleId, Vec<u8>)>> {
    let package = BuildConfig::default().compile_package(package_dir, &mut Vec::new())?;
    let mut modules = Vec::new();
    for unit in package.root_modules() {
        let module = &unit.unit;
        let module_id = ModuleId::new(
            AccountAddress::new(module.address.into_bytes()),
            Identifier::new(module.name.to_string())?,
        );
        modules.push((module_id, module.serialize(None)));
    }
    modules.sort_by(|left, right| left.0.name().as_str().cmp(right.0.name().as_str()));
    Ok(modules)
}

/// Execute an entry function and commit its changeset through the caller's
/// `StateManager`. This is the single test-side persistence path since the
/// runtime's standalone commit was removed: execute with
/// `persist_runtime_state: false`, then apply + commit explicitly. Callers
/// supply the `tx_hash` (each suite has its own nonce/digest scheme).
#[allow(clippy::too_many_arguments)]
pub fn execute_entry_and_commit(
    state: &mut StateManager,
    runtime: &MoveRuntime,
    module_id: &ModuleId,
    function: &str,
    type_args: Vec<TypeTag>,
    args: Vec<Vec<u8>>,
    object_inputs: Vec<ObjectInput>,
    sender: AccountAddress,
    gas_info: Option<(u64, u64)>,
    tx_hash: Vec<u8>,
) -> Result<ChangeSet> {
    let cs = runtime
        .execute_entry_function_with_object_context_and_persistence(
            module_id,
            function,
            type_args,
            args,
            EntryFunctionObjectContext {
                epoch: 0,
                object_inputs,
                sender: Some(sender),
                gas_info,
                timestamp: None,
                tx_hash: Some(tx_hash),
                state_view: None,
                ids_created: 0,
            },
        )
        .with_context(|| format!("entry {function}"))?;
    state.apply_changeset_without_supply_validation(&cs)?;
    state.commit()?;
    Ok(cs)
}

pub fn fresh_runtime() -> Result<(Arc<PersistentStore>, StateManager, MoveRuntime)> {
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let state = StateManager::new(store.clone());
    let runtime =
        MoveRuntime::new_with_kanari_natives_and_store_with_embedded_frameworks(store.clone())?;
    Ok((store, state, runtime))
}

/// A created object flattened out of a changeset for assertions.
pub struct Created {
    pub id: String,
    pub owner: AccountAddress,
    pub data: Vec<u8>,
    pub version: u64,
    pub digest: String,
}

fn flatten_created(id: &str, created: &CreatedObject) -> Created {
    Created {
        id: id.to_string(),
        owner: created.owner,
        data: created.data.clone(),
        version: created.version,
        digest: created.digest(id),
    }
}

pub fn find_created(cs: &ChangeSet, pred: impl Fn(&str) -> bool) -> Result<Created> {
    cs.created_objects
        .iter()
        .find(|(_, created)| pred(&created.type_name))
        .map(|(id, created)| flatten_created(id, created))
        .context("expected created object not found")
}

pub fn find_created_by_id(cs: &ChangeSet, id: &str) -> Result<Created> {
    cs.created_objects
        .iter()
        .find(|(created_id, _)| created_id == id)
        .map(|(created_id, created)| flatten_created(created_id, created))
        .with_context(|| format!("expected object {id} in transaction effects"))
}

pub fn owned_input(object: &Created, mutable: bool) -> ObjectInput {
    ObjectInput {
        object_ref: ObjectRef::new(object.id.clone(), object.version, object.digest.clone()),
        owner: Some(ObjectOwnerKind::address_owner(&object.owner)),
        mutable,
    }
}

pub fn coin_balance(data: &[u8]) -> u64 {
    assert!(data.len() >= 40, "coin data too short: {}", data.len());
    u64::from_le_bytes(data[32..40].try_into().expect("u64 coin balance in range"))
}

pub fn address_owner(owner: AccountAddress) -> ObjectOwnerKind {
    ObjectOwnerKind::address_owner(&owner)
}

/// Canonicalize to the full 32-byte address; raw hex-decode of short
/// literals like `0x403` would fail (odd digit count).
pub fn object_arg(object_id: &str) -> Result<Vec<u8>> {
    Ok(AccountAddress::from_hex_literal(object_id)?.to_vec())
}

pub fn object_input(state: &StateManager, object_id: &str, mutable: bool) -> Result<ObjectInput> {
    let object = state.get_object(object_id)?.context("object input must exist")?;
    // Shared refs use `initial_shared_version` (not the latest version) plus the
    // current object digest; owned refs use their current version.
    let version = object.owner_kind.initial_shared_version().unwrap_or(object.version);
    Ok(ObjectInput {
        object_ref: ObjectRef::new(object_id.to_string(), version, object.digest(object_id)),
        owner: Some(object.owner_kind),
        mutable,
    })
}

pub fn shared_object_input(
    state: &StateManager,
    object_id: &str,
    mutable: bool,
) -> Result<ObjectInput> {
    let input = object_input(state, object_id, mutable)?;
    match input.owner {
        Some(ObjectOwnerKind::Shared { .. }) => Ok(input),
        other => anyhow::bail!("expected shared object {object_id}, got owner {other:?}"),
    }
}

pub fn object_of_type(changes: &ChangeSet, type_marker: &str) -> Option<String> {
    changes
        .created_objects
        .iter()
        .find(|(_, object)| object.type_name.contains(type_marker))
        .map(|(id, _)| id.clone())
}

pub fn delivered_piece(changes: &ChangeSet, owner_hex: &str) -> Option<String> {
    changes
        .created_objects
        .iter()
        .find(|(_, object)| {
            object.type_name.contains("::Coin<") && object.owner.to_hex_literal() == owner_hex
        })
        .map(|(id, _)| id.clone())
}

/// Apply a changeset and commit it. Prefer this over repeating the pair in tests.
pub fn apply_and_commit(state: &mut StateManager, changeset: &ChangeSet) -> Result<()> {
    state.apply_changeset(changeset)?;
    state.commit()?;
    Ok(())
}
