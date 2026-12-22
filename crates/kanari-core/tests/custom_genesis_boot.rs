// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! A fresh database created with custom genesis addresses must boot, and must
//! keep booting after the environment overrides are gone (the pair persisted at
//! genesis is authoritative).
//!
//! Kept as its own integration test binary: the env overrides are
//! process-global and must not race the unit tests' engines.

use kanari_core::{BlockchainEngine, genesis_root_for_addresses};

#[test]
fn custom_genesis_addresses_boot_and_survive_restart() {
    let dev = "0x00000000000000000000000000000000000000000000000000000000000000d1";
    let dao = "0x00000000000000000000000000000000000000000000000000000000000000a0";
    let dir = tempfile::tempdir().expect("temp dir");

    // SAFETY: this integration test binary runs this single test on its own
    // process, so no other thread reads the environment concurrently.
    unsafe {
        std::env::set_var("KANARI_GENESIS_DEV_ADDRESS", dev);
        std::env::set_var("KANARI_GENESIS_DAO_ADDRESS", dao);
    }

    let engine = BlockchainEngine::new_dir(dir.path().to_str().expect("utf8 temp path"))
        .expect("fresh database with custom genesis addresses must boot");
    let addresses = engine.genesis_addresses();
    assert_eq!(
        addresses.dev(),
        move_core_types::account_address::AccountAddress::from_hex_literal(dev).unwrap()
    );
    assert_eq!(
        addresses.dao(),
        move_core_types::account_address::AccountAddress::from_hex_literal(dao).unwrap()
    );
    assert_eq!(
        engine.latest_checkpoint_state_root_hex(),
        hex::encode(genesis_root_for_addresses(addresses)),
        "genesis checkpoint must commit to the custom pair's root"
    );
    drop(engine);

    // Restart WITHOUT the env overrides: the persisted pair is authoritative.
    unsafe {
        std::env::remove_var("KANARI_GENESIS_DEV_ADDRESS");
        std::env::remove_var("KANARI_GENESIS_DAO_ADDRESS");
    }
    let engine = BlockchainEngine::new_dir(dir.path().to_str().expect("utf8 temp path"))
        .expect("restart without the env overrides must boot from the persisted pair");
    assert_eq!(engine.genesis_addresses(), addresses);
}
