// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Publishing framework bundles and executing their `init` functions at genesis.

use super::inits::GenesisInit;
use super::seed::{
    retarget_genesis_dev_ownership, seed_authenticator_admin, seed_gas_market_from_protocol,
};
use crate::ChangeSet;
use crate::move_runtime::{MoveRuntime, SupplyValidation, load_system_modules};
use crate::state::StateManager;
use anyhow::{Context, Result};
use kanari_types::authenticator_state::AuthenticatorStateModule;
use kanari_types::gas_coin::GasModule;
use kanari_types::gas_market::GasMarketModule;
use kanari_types::genesis::GenesisModule;
use kanari_types::hash::blake3;
use kanari_types::usd_coin::UsdModule;
use move_core_types::account_address::AccountAddress;

/// Publish every module of a framework bundle, logging each change and running
/// the configured initializers after their module is published.
pub(super) fn publish_framework_bundle(
    runtime: &MoveRuntime,
    state: &mut StateManager,
    addr: AccountAddress,
    modules: &[load_system_modules::DiscoveredModule],
    inits: &[GenesisInit],
) -> Result<()> {
    for (idx, module) in modules.iter().enumerate() {
        let module_name = &module.file_name;
        log::info!("[{}/{}] Publishing {}...", idx + 1, modules.len(), module_name);

        let changeset = match runtime.bootstrap_module_with_context_and_persistence(
            module.bytes.clone(),
            addr,
            None, // No gas info for genesis
            None, // No timestamp
            None, // No transaction hash
            true, // Persist genesis framework state
            runtime.construction_epoch,
        ) {
            Ok(changeset) => changeset,
            Err(e) => {
                log::error!("   ❌ Failed to publish {module_name}: {e:?}");
                return Err(e).context(format!("Failed to publish module: {module_name}"));
            }
        };

        log_genesis_changeset(&changeset);

        // Persist state and object side effects for this module publish.
        runtime.commit_genesis_changeset(state, &changeset, SupplyValidation::Enforce)?;

        // Run the configured `init` once the triggering module is published.
        if let Some(init) = inits.iter().find(|i| i.file_name == *module_name) {
            execute_framework_init(
                runtime,
                state,
                addr,
                init.module_name,
                init.args.clone(),
                init.tx_hash_seed,
            )?;
        }
    }

    Ok(())
}

/// Log a genesis publish changeset for diagnostics.
fn log_genesis_changeset(changeset: &ChangeSet) {
    log::info!(
        "   ✓ Published successfully ({} objects created, {} events)",
        changeset.created_objects.len(),
        changeset.events.len()
    );
    log_genesis_created_objects(changeset);
}

/// Log created objects and emitted events of a genesis changeset.
fn log_genesis_created_objects(changeset: &ChangeSet) {
    for (obj_id, obj) in &changeset.created_objects {
        log::info!(
            "      Created object: {} (type: {}, owner: {})",
            obj_id,
            obj.type_name,
            obj.owner.to_hex_literal()
        );
    }
    for event in &changeset.events {
        log::info!(
            "      Event: type={}, seq={}, data_len={}",
            event.type_tag,
            event.sequence_number,
            event.event_data.len()
        );
    }
}

/// Execute a framework module's `init(witness, ctx)` once at genesis.
///
/// `module_name` is both the published module and the witness type name
/// (e.g. `kanari`); `tx_hash_seed` domain-separates the init pseudo
/// transaction hash so replay tooling can attribute each init separately.
/// `args` holds the pre-context entry arguments: the empty witness encoding
/// for `init(witness, ctx)` modules, or nothing for plain `init(ctx)`.
fn execute_framework_init(
    runtime: &MoveRuntime,
    state: &mut StateManager,
    module_addr: AccountAddress,
    module_name: &str,
    args: Vec<Vec<u8>>,
    tx_hash_seed: &[u8],
) -> Result<()> {
    log::info!("   Executing {module_name}::init() via Move VM...");

    let init_tx_hash = blake3(tx_hash_seed).to_vec();

    match runtime.execute_init_function_with_context(
        module_addr,
        module_name,
        args,
        Some(GenesisModule::GENESIS_TIMESTAMP_MS),
        Some(init_tx_hash),
        runtime.construction_epoch,
    ) {
        Ok(mut init_changeset) => {
            // `kanari::init` mints the supply and TreasuryCap to the genesis
            // sender (the module address, `0x2`) because no wallet address
            // is baked into framework bytecode; `usd::init` likewise
            // transfers its TreasuryCap to the genesis sender. Rust genesis
            // owns the target: retarget those exact objects to this
            // deployment's genesis dev wallet here, before commit.
            if module_name == GasModule::GAS_MODULE || module_name == UsdModule::USD_MODULE {
                retarget_genesis_dev_ownership(
                    &mut init_changeset,
                    module_addr,
                    state.genesis_addresses(),
                );
            }
            if module_name == GasMarketModule::GAS_MARKET_MODULE {
                seed_gas_market_from_protocol(
                    &mut init_changeset,
                    module_addr,
                    state.genesis_addresses(),
                )?;
            }
            if module_name == AuthenticatorStateModule::MODULE {
                seed_authenticator_admin(&mut init_changeset, state.genesis_addresses().dao())?;
            }
            log::info!(
                "   ✓ {module_name}::init() executed ({} objects created, {} events)",
                init_changeset.created_objects.len(),
                init_changeset.events.len()
            );
            log_genesis_created_objects(&init_changeset);

            runtime.commit_genesis_changeset(state, &init_changeset, SupplyValidation::Enforce)?;
            Ok(())
        }
        Err(e) => {
            log::error!("   ❌ Failed to execute {module_name}::init(): {e:?}");
            Err(e).context(format!("{module_name}::init() execution failed"))
        }
    }
}
