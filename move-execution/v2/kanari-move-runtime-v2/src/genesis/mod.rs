// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Genesis initialization for Kanari blockchain
//!
//! This module executes the framework bytecode embedded in the node binary to
//! initialize genesis state. It publishes modules in dependency order and calls
//! framework initializers through the Move VM.
//!
//! Layout: `allowlist` (frozen genesis publish set), `inits` (framework
//! `init` entries), `publish` (bundle publishing + init execution), and
//! `seed` (ownership retargets and protocol table seeding).

use crate::move_runtime::{MoveRuntime, load_system_modules};
use crate::state::StateManager;
use anyhow::{Context, Result};
use kanari_types::address::Address as KanariAddress;
use move_core_types::account_address::AccountAddress;

mod allowlist;
mod inits;
mod publish;
mod seed;

use allowlist::{GENESIS_GOVERNANCE_MODULES, GENESIS_STDLIB_MODULES, GENESIS_SYSTEM_MODULES};
use inits::{GenesisInit, governance_inits, system_inits};
use publish::publish_framework_bundle;

/// Keep only the frozen-allowlist modules of one bundle and publish them.
fn publish_bundle(
    runtime: &MoveRuntime,
    state: &mut StateManager,
    addr: AccountAddress,
    label: &str,
    mut modules: Vec<load_system_modules::DiscoveredModule>,
    allowlist: &[&str],
    inits: &[GenesisInit],
) -> Result<()> {
    // Fail loud if an allowlisted genesis module disappeared from
    // discovery: silently publishing a smaller set would move the
    // genesis root and orphan every existing database.
    for name in allowlist {
        anyhow::ensure!(
            modules.iter().any(|m| m.module_name == *name),
            "genesis allowlist module {name} missing from discovered {label} modules"
        );
    }
    modules.retain(|m| allowlist.contains(&m.module_name.as_str()));
    log::info!("Publishing {} {label} modules in dependency order", modules.len());
    publish_framework_bundle(runtime, state, addr, &modules, inits)
}

/// Initialize genesis state by executing framework modules from bytecode files
pub fn init_genesis(state: &mut StateManager) -> Result<()> {
    log::info!("=== Executing framework modules for genesis ===");

    log::info!("Loading the system framework bundle embedded in this node binary");

    // Build an in-memory runtime and preload framework/system natives.
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()
        .context("MoveRuntime initialization failed")?;
    log::info!("✓ MoveRuntime initialized with system modules");

    // Genesis publishes exactly the frozen allowlists above. Modules
    // outside them (new framework additions) still load into the VM at
    // startup — execution resolves bytecode from the module store —
    // but never enter canonical genesis state, so the genesis root
    // (and every existing database) stays valid across Move changes.
    let stdlib_modules = load_system_modules::load_embedded_move_stdlib_modules()
        .context("Failed to load embedded Move stdlib modules")?;
    publish_bundle(
        &runtime,
        state,
        KanariAddress::std_account_address(),
        "Move stdlib",
        stdlib_modules,
        GENESIS_STDLIB_MODULES,
        &[],
    )?;

    // Frozen genesis allowlist (see the `GENESIS_*_MODULES` consts):
    // post-genesis additions such as `epoch_state` load into the VM at
    // startup but never enter canonical genesis state, so Move changes
    // keep working from existing DBs instead of forcing a rebuild.
    let system_modules = load_system_modules::load_embedded_kanari_system_modules()
        .context("Failed to load embedded system modules")?;
    publish_bundle(
        &runtime,
        state,
        KanariAddress::kanari_system_account_address(),
        "framework",
        system_modules,
        GENESIS_SYSTEM_MODULES,
        &system_inits(),
    )?;

    // Publish the governance framework (0x3) and run its `init(ctx)`, which
    // shares `GovernanceState` and transfers `GovernanceCap` to the sender.
    let governance_modules = load_system_modules::load_embedded_kanari_governance_modules()
        .context("Failed to load embedded governance modules")?;
    publish_bundle(
        &runtime,
        state,
        KanariAddress::kanari_governance_account_address(),
        "governance",
        governance_modules,
        GENESIS_GOVERNANCE_MODULES,
        &governance_inits(),
    )?;

    log::info!("✓ All framework modules published");
    runtime
        .ensure_system_clock(state)
        .context("Failed to initialize system clock during genesis")?;
    log::info!("System clock initialized");
    runtime
        .ensure_deny_list(state)
        .context("Failed to initialize deny-list singleton during genesis")?;
    log::info!("Deny-list singleton initialized");
    log::info!("=== Genesis initialization complete ===");

    // Commit the accumulated genesis overlay to persistent storage.
    state.commit()?;

    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/genesis_tests.rs"]
mod tests;
