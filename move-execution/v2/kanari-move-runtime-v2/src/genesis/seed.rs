// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Post-`init` genesis seeding: ownership retargets and protocol table seeding.

use crate::ChangeSet;
use anyhow::{Context, Result, ensure};
use kanari_types::address::GenesisAddresses;
use kanari_types::authenticator_state::AuthenticatorStateModule;
use kanari_types::coin::CoinModule;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::gas_market::{GasMarketModule, GasPriceTable};
use kanari_types::layout::MOVE_UID_BYTES;
use kanari_types::transaction::ObjectOwnerKind;
use kanari_types::usd_coin::USD_COIN;
use move_core_types::account_address::AccountAddress;
use serde::{Deserialize, Serialize};

/// Point a just-created genesis object at its real owner (address field
/// plus the matching address-owner kind, kept in lockstep).
fn set_created_owner(obj: &mut crate::changeset::CreatedObject, owner: AccountAddress) {
    obj.owner = owner;
    obj.owner_kind = ObjectOwnerKind::address_owner(&owner);
}

/// Move the genesis `Coin<KANARI>` objects, `TreasuryCap<KANARI>`, and
/// `TreasuryCap<USD>` from the genesis sender placeholder ownership used
/// inside `kanari::init` / `usd::init` (the module address, because no
/// wallet is baked into the bytecode) to this deployment's genesis dev
/// wallet. Only objects owned by the placeholder with those exact types
/// are touched.
pub(super) fn retarget_genesis_dev_ownership(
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
    let usd_treasury_type = CoinModule::treasury_cap_type(USD_COIN);
    for (_, obj) in &mut cs.created_objects {
        if obj.owner == placeholder_owner
            && (obj.type_name == coin_type
                || obj.type_name == treasury_type
                || obj.type_name == usd_treasury_type)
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
pub(super) fn seed_gas_market_from_protocol(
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
        if obj.owner == placeholder_owner && obj.type_name == admin_type {
            set_created_owner(obj, genesis_addresses.dao());
        } else if obj.owner == placeholder_owner && obj.type_name == feeder_type {
            set_created_owner(obj, genesis_addresses.dev());
        } else if obj.type_name == price_table_type {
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
pub(super) fn seed_authenticator_admin(cs: &mut ChangeSet, dao: AccountAddress) -> Result<()> {
    let state_type = AuthenticatorStateModule::state_type();
    let mut seeded = false;
    for (_, obj) in &mut cs.created_objects {
        if obj.type_name == state_type {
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
