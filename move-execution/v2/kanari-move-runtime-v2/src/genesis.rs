// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Genesis initialization for Kanari blockchain
//!
//! This module executes the framework bytecode embedded in the node binary to
//! initialize genesis state. It publishes modules in dependency order and calls
//! framework initializers through the Move VM.

use crate::ChangeSet;
use crate::move_runtime::{MoveRuntime, SupplyValidation, load_system_modules};
use crate::state::StateManager;
use anyhow::{Context, Result, ensure};
use kanari_types::address::{Address as KanariAddress, GenesisAddresses};
use kanari_types::authenticator_state::AuthenticatorStateModule;
use kanari_types::coin::CoinModule;
use kanari_types::epoch_state::EpochStateModule;
use kanari_types::gas_coin::{GAS_COIN, GasModule};
use kanari_types::gas_market::{GasMarketModule, GasPriceTable};
use kanari_types::genesis::GenesisModule;
use kanari_types::hash::blake3;
use kanari_types::layout::MOVE_UID_BYTES;
use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;
use serde::{Deserialize, Serialize};

use std::format;

/// One-time framework initializer executed right after its module is published.
struct GenesisInit {
    /// Published module file that triggers this init (e.g. `"kanari.mv"`).
    file_name: String,
    /// Module name of the `init` function (e.g. `"kanari"`).
    module_name: &'static str,
    /// Pre-context entry arguments: empty witness encoding, or nothing.
    args: Vec<Vec<u8>>,
    /// Domain-separation seed for the init pseudo transaction hash.
    tx_hash_seed: &'static [u8],
}

/// `kanari::init(witness, ctx)` and `usd::init(witness, ctx)` run after their
/// modules are published and take an empty witness encoding. `gas_market::init(ctx)`
/// creates the empty shared `PriceTable` and caps; Rust genesis then seeds the
/// table from the protocol `GasPriceTable` and retargets the caps.
fn system_inits() -> Vec<GenesisInit> {
    vec![
        GenesisInit {
            file_name: GenesisModule::module_file_name(
                kanari_types::gas_coin::GasModule::GAS_MODULE,
            ),
            module_name: kanari_types::gas_coin::GasModule::GAS_MODULE,
            args: GenesisModule::witness_args(),
            tx_hash_seed: GenesisModule::KANARI_INIT_TX_HASH_SEED,
        },
        GenesisInit {
            file_name: GenesisModule::module_file_name(
                kanari_types::usd_coin::UsdModule::USD_MODULE,
            ),
            module_name: kanari_types::usd_coin::UsdModule::USD_MODULE,
            args: GenesisModule::witness_args(),
            tx_hash_seed: GenesisModule::USD_INIT_TX_HASH_SEED,
        },
        GenesisInit {
            file_name: GenesisModule::module_file_name(GasMarketModule::GAS_MARKET_MODULE),
            module_name: GasMarketModule::GAS_MARKET_MODULE,
            args: GenesisModule::no_args(),
            tx_hash_seed: GenesisModule::GAS_MARKET_INIT_TX_HASH_SEED,
        },
        GenesisInit {
            file_name: GenesisModule::module_file_name(AuthenticatorStateModule::MODULE),
            module_name: AuthenticatorStateModule::MODULE,
            args: GenesisModule::no_args(),
            tx_hash_seed: GenesisModule::AUTHENTICATOR_STATE_INIT_TX_HASH_SEED,
        },
    ]
}

/// `governance::init(ctx)` takes no witness, hence empty args.
fn governance_inits() -> Vec<GenesisInit> {
    vec![GenesisInit {
        file_name: GenesisModule::module_file_name(
            kanari_types::governance::GovernanceModule::GOVERNANCE_MODULE,
        ),
        module_name: kanari_types::governance::GovernanceModule::GOVERNANCE_MODULE,
        args: GenesisModule::no_args(),
        tx_hash_seed: GenesisModule::GOVERNANCE_INIT_TX_HASH_SEED,
    }]
}

/// Initialize genesis state by executing framework modules from bytecode files
pub fn init_genesis(state: &mut StateManager) -> Result<()> {
    log::info!("=== Executing framework modules for genesis ===");

    log::info!("Loading the system framework bundle embedded in this node binary");

    // Build an in-memory runtime and preload framework/system natives.
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()
        .context("MoveRuntime initialization failed")?;
    log::info!("✓ MoveRuntime initialized with system modules");

    // Genesis must publish every module that a node will later load into its
    // runtime, including the Move stdlib. Otherwise startup silently adds
    // canonical module leaves and the genesis checkpoint root no longer
    // matches the object state it is supposed to pin.
    let stdlib_addr = KanariAddress::std_account_address();
    let stdlib_modules = load_system_modules::load_embedded_move_stdlib_modules()
        .context("Failed to load embedded Move stdlib modules")?;
    log::info!("Publishing {} Move stdlib modules in dependency order", stdlib_modules.len());
    publish_framework_bundle(&runtime, state, stdlib_addr, &stdlib_modules, &[])?;

    let system_addr = KanariAddress::kanari_system_account_address();

    // Discover framework modules and publish them in dependency order.
    let mut sorted_modules = load_system_modules::load_embedded_kanari_system_modules()
        .context("Failed to load embedded system modules")?;

    // `epoch_state` is deliberately excluded from the genesis publish:
    // it arrived as a post-genesis framework addition, and publishing it
    // here would change the canonical genesis root and orphan every
    // existing database. The module still loads into the VM at startup
    // (like every framework upgrade), so contracts can call it; only
    // its canonical Package object is absent, which nothing reads —
    // the EpochState object itself is created lazily by the epoch
    // prologue. Move code changes must keep working from existing DBs
    // this way instead of forcing a genesis rebuild.
    sorted_modules.retain(|m| m.module_name != EpochStateModule::EPOCH_STATE_MODULE);

    log::info!("Discovered {} framework modules", sorted_modules.len());
    log::info!("Publishing {} framework modules in dependency order", sorted_modules.len());

    let system_inits = system_inits();
    publish_framework_bundle(&runtime, state, system_addr, &sorted_modules, &system_inits)?;

    // Publish the governance framework (0x3) and run its `init(ctx)`, which
    // shares `GovernanceState` and transfers `GovernanceCap` to the sender.
    let governance_addr = KanariAddress::kanari_governance_account_address();
    let governance_modules = load_system_modules::load_embedded_kanari_governance_modules()
        .context("Failed to load embedded governance modules")?;
    log::info!("Publishing {} governance modules in dependency order", governance_modules.len());

    let governance_inits = governance_inits();
    publish_framework_bundle(
        &runtime,
        state,
        governance_addr,
        &governance_modules,
        &governance_inits,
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

/// Publish every module of a framework bundle, logging each change and running
/// the configured initializers after their module is published.
fn publish_framework_bundle(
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

    // Log created objects for genesis diagnostics.
    if !changeset.created_objects.is_empty() {
        for (obj_id, obj) in &changeset.created_objects {
            log::info!(
                "      Created object: {} (type: {}, owner: {})",
                obj_id,
                obj.type_,
                obj.owner.to_hex_literal()
            );
        }
    }

    // Log emitted events for genesis diagnostics.
    if !changeset.events.is_empty() {
        for event in &changeset.events {
            log::info!(
                "      Event: type={}, seq={}, data_len={}",
                event.type_tag,
                event.sequence_number,
                event.event_data.len()
            );
        }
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
    module_addr: move_core_types::account_address::AccountAddress,
    module_name: &str,
    args: Vec<Vec<u8>>,
    tx_hash_seed: &[u8],
) -> Result<()> {
    log::info!("   Executing {module_name}::init() via Move VM...");

    let move_module_addr = module_addr;

    let init_tx_hash = blake3(tx_hash_seed).to_vec();

    match runtime.execute_init_function_with_context(
        move_module_addr,
        module_name,
        args,
        Some(GenesisModule::GENESIS_TIMESTAMP_MS),
        Some(init_tx_hash),
        runtime.construction_epoch,
    ) {
        Ok(mut init_changeset) => {
            // `kanari::init` mints the supply and TreasuryCap to the genesis
            // sender (the module address, `0x2`) because no wallet address
            // is baked into framework bytecode. Rust genesis owns the
            // target: retarget those exact objects to this deployment's
            // genesis dev wallet here, before commit.
            if module_name == GasModule::GAS_MODULE {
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

            // Log created objects for genesis diagnostics.
            for (obj_id, obj) in &init_changeset.created_objects {
                log::info!(
                    "      Created object: {} (type: {}, owner: {})",
                    obj_id,
                    obj.type_,
                    obj.owner.to_hex_literal()
                );
            }

            // Log emitted events for genesis diagnostics.
            if !init_changeset.events.is_empty() {
                for event in &init_changeset.events {
                    log::info!(
                        "      Event: type={}, seq={}",
                        event.type_tag,
                        event.sequence_number
                    );
                }
            }

            runtime.commit_genesis_changeset(state, &init_changeset, SupplyValidation::Enforce)?;
            Ok(())
        }
        Err(e) => {
            log::error!("   ❌ Failed to execute {module_name}::init(): {e:?}");
            Err(e).context(format!("{module_name}::init() execution failed"))
        }
    }
}

/// Move the genesis `Coin<KANARI>` objects and `TreasuryCap<KANARI>` from
/// the genesis sender placeholder ownership used inside `kanari::init`
/// (the module address, because no wallet is baked into the bytecode) to
/// this deployment's genesis dev wallet. Only objects owned by the
/// placeholder with those exact types are touched.
/// Point a just-created genesis object at its real owner (address field
/// plus the matching address-owner kind, kept in lockstep).
fn set_created_owner(obj: &mut crate::changeset::CreatedObject, owner: AccountAddress) {
    obj.owner = owner;
    obj.owner_kind = ObjectOwnerKind::address_owner(&owner);
}

fn retarget_genesis_dev_ownership(
    cs: &mut ChangeSet,
    placeholder_owner: AccountAddress,
    genesis_addresses: GenesisAddresses,
) {
    let dev = genesis_addresses.dev();
    if dev == placeholder_owner {
        return;
    }
    let coin_type = CoinModule::coin_type(GAS_COIN);
    let treasury_type = CoinModule::treasury_cap_type(GAS_COIN);
    for (_, obj) in &mut cs.created_objects {
        if obj.owner == placeholder_owner && (obj.type_ == coin_type || obj.type_ == treasury_type)
        {
            set_created_owner(obj, dev);
        }
    }
}

/// Seed genesis `gas_market` state from Rust: retarget `AdminCap` to the
/// DAO wallet and `FeederCap` to the dev wallet (both created under the
/// genesis sender placeholder in `init`), and rewrite the shared
/// `PriceTable` object's data from the protocol [`GasPriceTable`] the
/// executor enforces. `gas_market::init` itself creates only an empty
/// table, so no prices, decimals, or wallet addresses live in bytecode.
fn seed_gas_market_from_protocol(
    cs: &mut ChangeSet,
    placeholder_owner: AccountAddress,
    genesis_addresses: GenesisAddresses,
) -> Result<()> {
    let table = GasPriceTable::protocol();
    let admin_type = GasMarketModule::admin_cap_type();
    let feeder_type = GasMarketModule::feeder_cap_type();
    let price_table_type = GasMarketModule::price_table_type();
    let mut seeded_table = false;
    for (_, obj) in &mut cs.created_objects {
        if obj.owner == placeholder_owner && obj.type_ == admin_type {
            set_created_owner(obj, genesis_addresses.dao());
        } else if obj.owner == placeholder_owner && obj.type_ == feeder_type {
            set_created_owner(obj, genesis_addresses.dev());
        } else if obj.type_ == price_table_type {
            obj.data = encode_price_table_data(&obj.data, table)?;
            seeded_table = true;
        }
    }
    ensure!(seeded_table, "gas_market::init did not create a PriceTable object");
    Ok(())
}

/// Retarget the genesis `AuthenticatorState.admin` field (BCS offset
/// 32..64, right after the UID) from the genesis sender placeholder to
/// the DAO wallet. The object itself is shared from birth (`init` shares
/// it), so only the in-data admin field needs rewriting.
fn seed_authenticator_admin(cs: &mut ChangeSet, dao: AccountAddress) -> Result<()> {
    let state_type = AuthenticatorStateModule::state_type();
    let mut seeded = false;
    for (_, obj) in &mut cs.created_objects {
        if obj.type_ == state_type {
            ensure!(obj.data.len() >= 64, "AuthenticatorState data too short");
            obj.data[32..64].copy_from_slice(dao.as_ref());
            seeded = true;
        }
    }
    ensure!(seeded, "authenticator_state::init did not create an AuthenticatorState object");
    Ok(())
}

/// BCS mirror of the Move `PriceTable` layout (field-declaration order).
/// `gas_market::init` creates this struct with empty vectors; Rust genesis
/// re-encodes it seeded from the protocol table, keeping the UID prefix.
#[derive(Serialize, Deserialize)]
struct PriceTableData {
    version: u64,
    usd_per_gas_unit_micros: u64,
    configs: Vec<GasCoinConfigData>,
    prices: Vec<PriceTickData>,
    max_staleness_checkpoints: u64,
}

#[derive(Serialize, Deserialize)]
struct GasCoinConfigData {
    coin_type: String,
    decimals: u8,
    active: bool,
}

#[derive(Serialize, Deserialize)]
struct PriceTickData {
    price_usd_micros: u64,
    updated_at_ms: u64,
    checkpoint_seq: u64,
}

/// Re-encode the placeholder `PriceTable` from `gas_market::init` (empty
/// configs/prices) as the protocol table. The BCS prefix is the fixed
/// 32-byte Move `object::ID` address (no length prefix). Fails closed if
/// the placeholder is not exactly the empty table `init` creates.
fn encode_price_table_data(existing: &[u8], table: &GasPriceTable) -> Result<Vec<u8>> {
    ensure!(existing.len() >= MOVE_UID_BYTES, "truncated PriceTable UID");
    let placeholder: PriceTableData = bcs::from_bytes(&existing[MOVE_UID_BYTES..])
        .context("invalid placeholder PriceTable layout")?;
    ensure!(
        placeholder.configs.is_empty() && placeholder.prices.is_empty(),
        "expected empty placeholder PriceTable from gas_market::init"
    );
    let seeded = PriceTableData {
        version: table.version,
        usd_per_gas_unit_micros: table.usd_per_gas_unit_micros,
        configs: table
            .entries
            .iter()
            .map(|entry| GasCoinConfigData {
                coin_type: entry.coin_type.clone(),
                decimals: entry.decimals,
                active: entry.active,
            })
            .collect(),
        prices: table
            .entries
            .iter()
            .map(|entry| PriceTickData {
                price_usd_micros: entry.price_usd_micros,
                updated_at_ms: 0,
                checkpoint_seq: 0,
            })
            .collect(),
        max_staleness_checkpoints: table.max_staleness_versions,
    };
    let mut data = existing[..MOVE_UID_BYTES].to_vec();
    data.extend(bcs::to_bytes(&seeded)?);
    Ok(data)
}

#[cfg(test)]
#[path = "../tests/unit/genesis_tests.rs"]
mod tests;
