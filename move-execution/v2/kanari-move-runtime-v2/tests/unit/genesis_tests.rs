// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use kanari_types::address::{Address as KanariAddress, GenesisAddresses};
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::gas_market::GasMarketModule;

const TOTAL_SUPPLY_MIST: u64 = 11_000_000 * 1_000_000_000;

fn stored_objects_by_type(
    state: &StateManager,
    type_name: &str,
) -> Vec<crate::storage::object_storage::StoredObject> {
    let entries = state.store().logical_entries().expect("store entries");
    let mut pointers: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    let mut versioned: std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<u64, crate::storage::object_storage::StoredObject>,
    > = std::collections::BTreeMap::new();
    for (key, value) in &entries {
        if let Some(raw_id) = key.strip_prefix(crate::storage::keys::OBJECT_LATEST_KEY_PREFIX) {
            let Ok(raw_id) = std::str::from_utf8(raw_id) else { continue };
            let Some(id) = kanari_types::object::canonical_object_id(raw_id) else {
                continue;
            };
            if let Ok(version) = bcs::from_bytes::<u64>(value) {
                pointers.insert(id, version);
            }
        } else if let Some((id, version)) = crate::storage::keys::parse_object_versioned_key(key) {
            if let Ok(object) =
                bcs::from_bytes::<crate::storage::object_storage::StoredObject>(value)
            {
                versioned.entry(id).or_default().insert(version, object);
            }
        }
    }
    let mut objects = Vec::new();
    for (id, by_version) in &versioned {
        let Some(version) = pointers.get(id) else { continue };
        if let Some(object) = by_version.get(version)
            && object.type_name == type_name
        {
            objects.push(object.clone());
        }
    }
    objects
}

fn assert_gas_market_seeded_by_rust(
    state: &StateManager,
    expected_admin: AccountAddress,
    expected_feeder: AccountAddress,
) {
    // Rust genesis seeds the PriceTable from the protocol table and
    // retargets both caps from the genesis sender placeholder
    // (`gas_market::init` transfers them to the sender, `0x2`).
    let admins = stored_objects_by_type(state, &GasMarketModule::admin_cap_type());
    assert_eq!(admins.len(), 1);
    assert_eq!(admins[0].owner, expected_admin);
    let feeders = stored_objects_by_type(state, &GasMarketModule::feeder_cap_type());
    assert_eq!(feeders.len(), 1);
    assert_eq!(feeders[0].owner, expected_feeder);
    let tables = stored_objects_by_type(state, &GasMarketModule::price_table_type());
    assert_eq!(tables.len(), 1);
    for coin_type in [b"0x2::kanari::KANARI".as_slice(), b"0x2::usd::USD".as_slice()] {
        assert!(
            tables[0].data.windows(coin_type.len()).any(|window| window == coin_type),
            "PriceTable must be seeded by Rust with settlement coin {coin_type:?}"
        );
    }
}

#[test]
fn genesis_dev_override_retargets_initial_supply() {
    let custom_dev = AccountAddress::from_hex_literal("0x42").expect("valid dev address");
    let dao_bytes: [u8; 32] =
        GenesisAddresses::canonical().dao().to_vec().try_into().expect("32-byte dao");
    let dev_bytes: [u8; 32] = custom_dev.to_vec().try_into().expect("32-byte dev");
    let cfg = GenesisAddresses::new(dev_bytes, dao_bytes).expect("valid genesis pair");

    let state = StateManager::try_new_in_memory_with_genesis_addresses(cfg)
        .expect("genesis with custom dev must succeed");
    assert_eq!(state.genesis_addresses(), cfg);
    assert_eq!(
        state.resolve_owner_token_balance(custom_dev, GAS_COIN).expect("custom dev balance"),
        TOTAL_SUPPLY_MIST
    );
    assert_eq!(
        state
            .resolve_owner_token_balance(KanariAddress::dev_account_address(), GAS_COIN)
            .expect("canonical dev balance"),
        0
    );
    assert_gas_market_seeded_by_rust(&state, cfg.dao(), custom_dev);
}

#[test]
fn genesis_canonical_dev_keeps_initial_supply() {
    let state = StateManager::new_in_memory();
    assert!(state.genesis_addresses().is_canonical());
    assert_eq!(
        state
            .resolve_owner_token_balance(KanariAddress::dev_account_address(), GAS_COIN)
            .expect("canonical dev balance"),
        TOTAL_SUPPLY_MIST
    );
    assert_gas_market_seeded_by_rust(
        &state,
        KanariAddress::dao_account_address(),
        KanariAddress::dev_account_address(),
    );
}

#[test]
fn genesis_creates_authenticator_state_with_dao_admin() {
    use kanari_types::authenticator_state::AuthenticatorStateModule;

    let state = StateManager::new_in_memory();
    let objects = stored_objects_by_type(&state, &AuthenticatorStateModule::state_type());
    assert_eq!(
        objects.len(),
        1,
        "exactly one AuthenticatorState must exist at genesis (state_type={}, type_names containing 'authenticator': {:?})",
        AuthenticatorStateModule::state_type(),
        state
            .store()
            .logical_entries()
            .expect("store entries")
            .into_iter()
            .filter_map(|(_, value)| {
                bcs::from_bytes::<crate::storage::object_storage::StoredObject>(&value)
                    .ok()
                    .map(|o| o.type_name)
            })
            .filter(|t| t.contains("authenticator") || t.contains("Authenticator"))
            .collect::<Vec<_>>()
    );
    // BCS layout: UID(32) || admin(32) || vec<u64 len + pin[32]>...
    let admin_bytes = &objects[0].data[32..64];
    assert_eq!(admin_bytes, GenesisAddresses::canonical().dao().as_ref());
    let pins = AuthenticatorStateModule::parse_vk_pins(&objects[0].data)
        .expect("genesis AuthenticatorState must parse");
    assert!(pins.is_empty(), "genesis AuthenticatorState starts with no VK pins");
    // Shared object: no single owner (owner_kind shared).
    assert!(
        objects[0].owner_kind.is_shared(),
        "AuthenticatorState must be a shared object, got {:?}",
        objects[0].owner_kind
    );
}

#[test]
fn genesis_root_matches_between_in_memory_and_persistent() {
    let mem = StateManager::new_in_memory();
    let mem_root = mem.try_compute_state_root().expect("mem root");
    let dir = tempfile::tempdir().expect("tempdir");
    let store = std::sync::Arc::new(
        crate::storage::persistent_store::PersistentStore::open_with_path(Some(
            dir.path().to_path_buf(),
        ))
        .expect("store"),
    );
    let persisted =
        StateManager::try_new_with_genesis_addresses(store, GenesisAddresses::canonical())
            .expect("persisted genesis");
    assert_eq!(mem_root, persisted.try_compute_state_root().expect("persisted root"));
}
