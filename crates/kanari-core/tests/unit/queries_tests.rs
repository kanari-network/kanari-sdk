// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::engine::test_support::{fund_account_with_coin, signed_zero_uid_transfer};
use crate::{CheckpointSyncData, consensus::Checkpoint};
use kanari_types::address::Address as KanariAddress;
use kanari_types::coin::CoinModule;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::protocol::STATE_SCHEMA_VERSION;
use kanari_types::transaction::{
    ObjectChange, ObjectChangeKind, ObjectGraphEdge, ObjectGraphEdgeKind, ObjectRef,
};
use std::path::PathBuf;

#[test]
fn fresh_engine_owner_query_exposes_separate_genesis_native_gas_coin() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    assert_fresh_engine_exposes_separate_genesis_native_gas_coin(&engine);
}

#[test]
fn fresh_persistent_engine_owner_query_exposes_separate_genesis_native_gas_coin() {
    let temp_dir = tempfile::tempdir().unwrap();
    let engine = BlockchainEngine::new_dir(temp_dir.path().to_str().unwrap()).unwrap();
    assert_fresh_engine_exposes_separate_genesis_native_gas_coin(&engine);
}

#[test]
fn owner_query_derives_from_coin_objects_without_owner_metadata() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let owner = move_core_types::account_address::AccountAddress::from_hex_literal(
        "0x3ba63b92aac5f2bff87e580e820b61faf1c5fe9ae12f0bc8addd931a340b3146",
    )
    .unwrap();

    let (objects_before, balance_before) = engine
        .get_owner_info(&owner.to_hex_literal())
        .map(|info| {
            (
                info.owned_object_count.unwrap_or(0),
                info.balances.get(GAS_COIN).copied().unwrap_or(0),
            )
        })
        .unwrap_or((0, 0));

    {
        let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
        assert!(state.owner_modules(owner).unwrap().is_empty());
        state.create_coin_object(owner, GAS_COIN, 1_234).unwrap();
    }

    let info = engine
        .get_owner_info(&owner.to_hex_literal())
        .expect("an address that owns a Coin object must be queryable");
    assert_eq!(info.owner, format!("{owner:#x}"));
    assert!(info.owned_object_count.unwrap_or(0) > objects_before);
    assert_eq!(info.balances.get(GAS_COIN).copied(), Some(balance_before + 1_234));
    assert!(info.modules.is_empty());
}

#[test]
fn genesis_manifest_round_trips_and_matches_a_fresh_node() {
    let source = BlockchainEngine::new_in_memory().unwrap();
    let manifest = source.genesis_manifest("devnet").unwrap();
    let target = BlockchainEngine::new_in_memory().unwrap();

    target.validate_genesis_manifest(&manifest, "devnet").unwrap();
    assert_eq!(manifest, target.genesis_manifest("devnet").unwrap());
}

#[test]
fn genesis_manifest_rejects_network_or_root_mismatch() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let mut manifest = engine.genesis_manifest("devnet").unwrap();

    let error = engine.validate_genesis_manifest(&manifest, "mainnet").unwrap_err();
    assert!(error.to_string().contains("network mismatch"));

    manifest.network = "devnet".to_string();
    manifest.genesis_state_root = "deadbeef".to_string();
    let error = engine.validate_genesis_manifest(&manifest, "devnet").unwrap_err();
    assert!(error.to_string().contains("state root mismatch"));
}

#[test]
fn genesis_manifest_file_is_portable_json() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("nested").join("genesis.json");

    engine.write_genesis_manifest(&path, "devnet").unwrap();
    let loaded = BlockchainEngine::read_genesis_manifest(&path).unwrap();
    engine.validate_genesis_manifest(&loaded, "devnet").unwrap();
}

#[test]
fn zero_address_is_a_queryable_owner_for_shared_system_objects() {
    // Shared system objects (clock, epoch state, authenticator state)
    // live under the zero address: owner queries for it must succeed
    // with empty balances instead of "Owner not found".
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let info =
        engine.get_owner_info("0x0").expect("zero address must resolve as a queryable owner");
    assert!(info.balances.is_empty());
    assert_eq!(info.owner, "0x0000000000000000000000000000000000000000000000000000000000000000");
    // Balances endpoint path goes through the same info: empty, not error.
    let info2 = engine.try_get_owner_info("0x0").unwrap();
    assert!(info2.is_some());
}

#[test]
fn pinned_genesis_manifests_use_canonical_object_root() {
    let canonical_root = hex::encode(crate::canonical_genesis_root());
    let canonical_hash = hex::encode(Checkpoint::genesis().hash().unwrap());
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let genesis_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("genesis");
    for network in ["devnet", "testnet", "mainnet"] {
        let path = genesis_dir.join(format!("{network}-genesis.json"));
        let manifest = BlockchainEngine::read_genesis_manifest(&path).unwrap();
        engine.validate_genesis_manifest(&manifest, network).unwrap();
        assert_eq!(
            manifest.genesis_state_root, canonical_root,
            "{network}: genesis state root must be the canonical object root"
        );
        // Continuity guardrail: post-genesis framework additions (e.g.
        // `epoch_state`, loaded into the VM at startup but excluded
        // from the genesis publish) must not change the genesis root —
        // existing databases have to keep booting. Changing this pin
        // requires a deliberate genesis rebuild + DB reset decision.
        assert_eq!(
            manifest.genesis_state_root,
            "16b51652c366d4168344f3cf048eb144247becbfd81a19d3440350026370997e",
            "{network}: genesis root must stay pinned for DB continuity"
        );
        assert!(
            manifest.genesis_timestamp_ms > 0,
            "{network}: manifest must pin the actual genesis creation timestamp \
             recorded by the builder"
        );
        assert_eq!(
            manifest.state_schema_version, STATE_SCHEMA_VERSION,
            "{network}: genesis manifest must pin the current state schema"
        );
        assert_eq!(
            manifest.genesis_checkpoint_hash, canonical_hash,
            "{network}: genesis checkpoint hash must pin the canonical root"
        );
    }
}

#[test]
fn state_snapshot_round_trips_into_an_empty_data_dir() {
    let source = BlockchainEngine::new_in_memory().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let snapshot_path = directory.path().join("snapshots").join("devnet.json");
    let target_dir = directory.path().join("node5");

    let exported = source.export_state_snapshot(&snapshot_path, "devnet").unwrap();
    let imported = BlockchainEngine::import_state_snapshot(
        &snapshot_path,
        &target_dir,
        "devnet",
        &exported.checkpoint_hash,
    )
    .unwrap();

    assert_eq!(exported.checkpoint_height, imported.checkpoint_height);
    assert_eq!(exported.checkpoint_hash, imported.checkpoint_hash);
    assert_eq!(exported.state_root, imported.state_root);
}

#[test]
fn state_snapshot_rejects_untrusted_checkpoint_hash_before_import() {
    let source = BlockchainEngine::new_in_memory().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let snapshot_path = directory.path().join("snapshot.json");
    let target_dir = directory.path().join("node5");
    let _ = source.export_state_snapshot(&snapshot_path, "devnet").unwrap();

    let error = BlockchainEngine::import_state_snapshot(
        &snapshot_path,
        &target_dir,
        "devnet",
        "0xdeadbeef",
    )
    .unwrap_err();
    assert!(error.to_string().contains("externally trusted hash"));
    assert!(!target_dir.exists());
}

#[test]
fn state_snapshot_rejects_tampered_entries_before_import() {
    let source = BlockchainEngine::new_in_memory().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let snapshot_path = directory.path().join("snapshot.json");
    let target_dir = directory.path().join("node5");
    let _ = source.export_state_snapshot(&snapshot_path, "devnet").unwrap();

    let mut snapshot = BlockchainEngine::read_state_snapshot(&snapshot_path).unwrap();
    snapshot.entries[0].value.push('0');
    std::fs::write(&snapshot_path, serde_json::to_vec(&snapshot).unwrap()).unwrap();

    let error =
        BlockchainEngine::import_trusted_state_snapshot(&snapshot_path, &target_dir, "devnet")
            .unwrap_err();
    assert!(error.to_string().contains("entries hash mismatch"));
}

#[test]
fn state_snapshot_failed_post_write_verification_cleans_target_dir() {
    let source = BlockchainEngine::new_in_memory().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let snapshot_path = directory.path().join("snapshot.json");
    let bad_snapshot_path = directory.path().join("snapshot-bad-hash.json");
    let target_dir = directory.path().join("node5");
    let exported = source.export_state_snapshot(&snapshot_path, "devnet").unwrap();

    // Tamper only the checkpoint hash metadata: entries and roots stay
    // self-consistent, so the mismatch is caught by post-write verification.
    let mut snapshot = BlockchainEngine::read_state_snapshot(&snapshot_path).unwrap();
    snapshot.checkpoint_hash = "0xdeadbeef".to_string();
    std::fs::write(&bad_snapshot_path, serde_json::to_vec(&snapshot).unwrap()).unwrap();

    let error =
        BlockchainEngine::import_trusted_state_snapshot(&bad_snapshot_path, &target_dir, "devnet")
            .unwrap_err();
    assert!(error.to_string().contains("Imported snapshot checkpoint hash mismatch"));

    // The failed import rolled the target back to empty: retrying with the
    // untampered snapshot into the same directory succeeds.
    let imported = BlockchainEngine::import_state_snapshot(
        &snapshot_path,
        &target_dir,
        "devnet",
        &exported.checkpoint_hash,
    )
    .unwrap();
    assert_eq!(imported.checkpoint_hash, exported.checkpoint_hash);
}

fn assert_fresh_engine_exposes_separate_genesis_native_gas_coin(engine: &BlockchainEngine) {
    let owner = KanariAddress::DEV_ADDRESS;
    let native_coin_type = CoinModule::coin_type(GAS_COIN);

    let owner_info = engine.get_owner_info(owner).expect("dev owner should exist after genesis");
    let owned_objects = owner_info.owned_objects.expect("owner query should include object list");
    let native_coin_ids: Vec<_> = owned_objects
        .into_iter()
        .filter(|object| object.type_ == native_coin_type)
        .map(|object| object.id)
        .collect();

    assert!(
        native_coin_ids.len() >= 2,
        "fresh engine query must expose separate native transfer and gas coin objects, found {:?}",
        native_coin_ids
    );
}

#[test]
fn try_get_owner_info_ignores_noncanonical_owner_row() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let owner = KanariAddress::DEV_ADDRESS;
    let owner_addr = KanariAddress::parse_to_account_address(owner).unwrap();
    let owner_key = {
        let mut key = b"stale_owner_row:".to_vec();
        key.extend_from_slice(owner_addr.as_ref());
        key
    };
    engine.state_read().store.apply_raw_changes(&[(owner_key, vec![0x80])], &[]).unwrap();

    // Owner info is derived only from canonical objects. An arbitrary stale
    // row cannot poison it, so there is no owner-state key to special-case.
    let info = engine.try_get_owner_info(owner).unwrap().expect("owner info from objects");
    assert_eq!(info.owner, owner);
    assert!(info.modules.is_empty());
}

#[test]
fn sync_checkpoint_from_data_rejects_uncertified_checkpoint() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let prev_hash = {
        let chain = engine.blockchain.read().unwrap_or_else(|e| e.into_inner());
        chain.latest_checkpoint().hash().unwrap()
    };
    let state_root = engine.state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root();
    let checkpoint = Checkpoint::new(1, vec![], vec![], state_root, 42, prev_hash);
    let sync_data = CheckpointSyncData { checkpoint, dag_vertices: Vec::new() };

    let error = engine.sync_checkpoint_from_data(&sync_data).unwrap_err();
    assert!(error.to_string().contains("has not been committed"));
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn sync_checkpoint_from_data_rejects_root_mismatch() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let prev_hash = {
        let chain = engine.blockchain.read().unwrap_or_else(|e| e.into_inner());
        chain.latest_checkpoint().hash().unwrap()
    };
    let signed_tx = signed_zero_uid_transfer();
    let sender =
        KanariAddress::parse_to_account_address(signed_tx.transaction.sender_address()).unwrap();
    fund_account_with_coin(&engine, sender, "0xaaaa", 1_000_000);
    let checkpoint = Checkpoint::new(1, vec![], vec![signed_tx], vec![9u8; 32], 42, prev_hash);
    let sync_data = CheckpointSyncData { checkpoint, dag_vertices: Vec::new() };

    let error = engine.sync_checkpoint_from_data(&sync_data).unwrap_err();
    assert!(error.to_string().contains("has not been committed"));
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn sync_checkpoint_root_mismatch_does_not_mutate_local_state() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let height_before = engine.get_stats().height;
    let root_before = engine.latest_checkpoint_state_root_hex();
    let prev_hash = {
        let chain = engine.blockchain.read().unwrap_or_else(|e| e.into_inner());
        chain.latest_checkpoint().hash().unwrap()
    };

    // This models a peer built with a different genesis/state schema. The
    // payload is otherwise structurally valid, but its advertised root is
    // intentionally not the root produced by this node.
    let signed_tx = signed_zero_uid_transfer();
    let sender =
        KanariAddress::parse_to_account_address(signed_tx.transaction.sender_address()).unwrap();
    fund_account_with_coin(&engine, sender, "0xaaaa", 1_000_000);
    let checkpoint = Checkpoint::new(1, vec![], vec![signed_tx], vec![0xabu8; 32], 42, prev_hash);

    let error = engine
        .sync_checkpoint_from_data(&CheckpointSyncData { checkpoint, dag_vertices: Vec::new() })
        .unwrap_err();

    assert!(error.to_string().contains("has not been committed"));
    assert_eq!(engine.get_stats().height, height_before);
    assert_eq!(engine.latest_checkpoint_state_root_hex(), root_before);
}

#[test]
fn block_queries_include_checkpoint_object_changes() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let prev_hash = {
        let chain = engine.blockchain.read().unwrap_or_else(|e| e.into_inner());
        chain.latest_checkpoint().hash().unwrap()
    };
    let checkpoint = Checkpoint::new(1, vec![], vec![], vec![9u8; 32], 42, prev_hash)
        .with_object_changes(vec![ObjectChange {
            change_type: ObjectChangeKind::Created,
            object_ref: ObjectRef::new("0x1", 1, "0xabc".to_string()),
            previous_object_ref: None,
            type_: Some("0x2::test::Thing".to_string()),
            owner: None,
            previous_owner: None,
            previous_version: None,
            amount: None,
        }])
        .with_object_graph_edges(vec![ObjectGraphEdge {
            source_object_ref: ObjectRef::new(
                "0x00000000000000000000000000000000000000000000000000000000000000ab",
                1,
                "0xdef".to_string(),
            ),
            target_object_ref: ObjectRef::new("0x1", 1, "0xabc".to_string()),
            relation: ObjectGraphEdgeKind::GasCreate,
        }]);

    {
        let mut chain = engine.blockchain.write().unwrap_or_else(|e| e.into_inner());
        chain.add_checkpoint_with_validation(checkpoint, false).unwrap();
    }

    let block = engine.get_block(1).expect("block should exist");
    let full_block = engine.get_full_block(1).expect("full block should exist");
    assert_eq!(block.object_changes.len(), 1);
    assert_eq!(full_block.object_changes.len(), 1);
    assert_eq!(block.object_changes[0].object_ref.object_id, "0x1");
    assert_eq!(block.object_graph_edges.len(), 1);
    assert_eq!(full_block.object_graph_edges.len(), 1);
}

#[test]
fn block_from_full_data_rejects_invalid_hash_fields() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let mut full_block = engine.get_full_block(0).expect("genesis block should exist");

    full_block.prev_hash = "not-hex".to_string();
    let error = BlockchainEngine::try_block_from_full_data(&full_block).unwrap_err();
    assert!(error.to_string().contains("block prev_hash"), "unexpected error: {error}");

    let mut full_block = engine.get_full_block(0).expect("genesis block should exist");
    full_block.state_root = "0x01".to_string();
    let error = BlockchainEngine::try_block_from_full_data(&full_block).unwrap_err();
    assert!(error.to_string().contains("block state_root"), "unexpected error: {error}");
}
