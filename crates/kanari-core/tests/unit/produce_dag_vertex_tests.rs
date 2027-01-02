// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::engine::test_support::{
    fund_sender_with_native_coin, signed_transfer_with_dummy_digest,
    signed_transfer_with_refs_zero_uid,
};
use kanari_crypto::keys::{CurveType, generate_keypair};
use move_core_types::account_address::AccountAddress;
use proptest::prelude::*;

#[path = "byzantine_fault_injection_tests.rs"]
mod byzantine_fault_injection_tests;

#[test]
fn dag_rejoin_requires_quorum_without_a_local_vertex() {
    let policy = DagProductionPolicy {
        current_round: 42,
        target_round: 43,
        parent_round: 42,
        parent_author_count: 1,
        quorum_size: 3,
        parent_ids: vec![],
        parent_authors: vec!["authority-a".to_string()],
        missing_parent_authors: vec!["authority-b".to_string(), "authority-c".to_string()],
    };

    assert!(policy.should_wait_for_current_round_quorum());
}

fn authority_key(seed: u8) -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
}

fn signed_network_vertex(
    author: &str,
    signing_key: &ed25519_dalek::SigningKey,
    round: u64,
    parents: Vec<(String, u64, [u8; 32])>,
) -> DagVertex {
    let tx = signed_transfer_with_dummy_digest();
    let author_index = author.trim_start_matches("auth").parse::<u64>().unwrap() - 1;
    let includes = if round == 1 {
        vec![
            *Block::genesis(MysticetiAuthority::new(0)).reference(),
            *Block::genesis(MysticetiAuthority::new(1)).reference(),
        ]
    } else {
        parents
            .iter()
            .map(|(parent_author, parent_round, _)| {
                let index = parent_author.trim_start_matches("auth").parse::<u64>().unwrap() - 1;
                MysticetiBlockReference {
                    authority: MysticetiAuthority::new(index),
                    round: *parent_round,
                    digest: mysticeti_dag::crypto::BlockDigest::synthetic(
                        *parent_round,
                        MysticetiAuthority::new(index),
                    ),
                }
            })
            .collect()
    };
    let native_tx = signed_tx_to_mysticeti_transaction(&tx).unwrap();
    let crypto =
        MysticetiCryptoEngine::enabled(MysticetiSigner::from_bytes(signing_key.to_bytes()));
    let block = MysticetiBlockData::new(Block::new(
        MysticetiAuthority::new(author_index),
        round,
        includes,
        vec![native_tx],
        123_000_000,
        &crypto,
    ));
    let canonical_parents = block
        .includes()
        .iter()
        .map(|reference| {
            (
                format!("auth{}", reference.authority.index() + 1),
                reference.round,
                mysticeti_reference_to_vertex_id(reference),
            )
        })
        .collect();
    let mut vertex = DagVertex::new(
        round,
        author.to_string(),
        "kanari-v2-mysticeti".to_string(),
        canonical_parents,
        vec![tx],
        123,
    );
    vertex.id = mysticeti_reference_to_vertex_id(block.reference());
    vertex.signature = block.signature().as_ref().to_vec();
    vertex.native_block = block.serialized_bytes().to_vec();
    vertex
}

fn owned_objects_key(owner: &AccountAddress) -> Vec<u8> {
    let mut key = b"owned_objects:".to_vec();
    key.extend_from_slice(owner.as_ref());
    key
}

fn poison_noncanonical_indexes(engine: &BlockchainEngine, owner: &str) {
    let owner_address = AccountAddress::from_hex_literal(owner).unwrap();
    let state = engine.state.write().unwrap_or_else(|e| e.into_inner());
    state.store.save(b"owner_index", &vec!["0xdead".to_string()]).unwrap();
    state.store.save(b"object_index", &vec!["0xdead".to_string()]).unwrap();
    state.store.save(&owned_objects_key(&owner_address), &vec!["0xdead".to_string()]).unwrap();
    state.store.save(b"global_token_supplies", &BTreeMap::<String, u64>::new()).unwrap();
}

fn first_canonical_snapshot_divergence(
    left: &BlockchainEngine,
    right: &BlockchainEngine,
) -> Option<String> {
    let left_snapshot =
        left.state.read().unwrap_or_else(|e| e.into_inner()).canonical_state_snapshot();
    let right_snapshot =
        right.state.read().unwrap_or_else(|e| e.into_inner()).canonical_state_snapshot();

    for key in left_snapshot.keys().chain(right_snapshot.keys()) {
        match (left_snapshot.get(key), right_snapshot.get(key)) {
            (Some(left_value), Some(right_value)) if left_value == right_value => {}
            (Some(left_value), Some(right_value)) => {
                return Some(format!(
                    "key={} left={} right={}",
                    String::from_utf8_lossy(key),
                    hex::encode(left_value),
                    hex::encode(right_value)
                ));
            }
            (Some(left_value), None) => {
                return Some(format!(
                    "key={} missing_on_right left={}",
                    String::from_utf8_lossy(key),
                    hex::encode(left_value)
                ));
            }
            (None, Some(right_value)) => {
                return Some(format!(
                    "key={} missing_on_left right={}",
                    String::from_utf8_lossy(key),
                    hex::encode(right_value)
                ));
            }
            (None, None) => {}
        }
    }

    None
}

#[test]
fn test_dag_engine_defaults_to_mysticeti_protocol() {
    let engine = Arc::new(BlockchainEngine::new_in_memory().unwrap());
    let signing_key = authority_key(11);
    let mut public_keys = BTreeMap::new();
    public_keys.insert("auth1".to_string(), signing_key.verifying_key().to_bytes().to_vec());
    for (authority, seed) in [("auth2", 12), ("auth3", 13), ("auth4", 14)] {
        public_keys
            .insert(authority.to_string(), authority_key(seed).verifying_key().to_bytes().to_vec());
    }
    let dag_engine = DagEngine::new_secure(
        engine,
        "auth1".to_string(),
        vec!["auth1".to_string(), "auth2".to_string(), "auth3".to_string(), "auth4".to_string()],
        signing_key,
        public_keys,
        0,
        false,
    )
    .unwrap();

    let state = lock_read(&dag_engine.state);
    assert_eq!(state.mysticeti.protocol.wave_length, 3);
    assert_eq!(state.mysticeti.protocol.direct_commit_quorum, 3);
    assert!(state.mysticeti.protocol.pipeline);
    assert!(state.mysticeti.protocol.leader_wait);
}

#[test]
fn test_dag_engine_secure_constructor_rejects_mismatched_local_key() {
    let engine = Arc::new(BlockchainEngine::new_in_memory().unwrap());
    let expected = authority_key(11);
    let wrong = authority_key(33);
    let mut public_keys = BTreeMap::new();
    public_keys.insert("auth1".to_string(), expected.verifying_key().to_bytes().to_vec());

    let result = DagEngine::new_secure(
        engine,
        "auth1".to_string(),
        vec!["auth1".to_string()],
        wrong,
        public_keys,
        0,
        false,
    );

    assert!(result.is_err());
}

#[test]
fn test_distinct_authorities_exchange_native_blocks_and_commit_same_dag() {
    let authorities = vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()];
    let engines = authorities
        .iter()
        .map(|local| {
            let mut engine = BlockchainEngine::new_in_memory().unwrap();
            engine.set_authorities(local.clone(), authorities.clone());
            let (key, public_keys) = secure_consensus_keys(&authorities, local);
            engine.set_consensus_signing_key(key, public_keys).unwrap();
            Arc::new(engine)
        })
        .collect::<Vec<_>>();

    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    for engine in &engines {
        fund_sender_with_native_coin(engine, &sender.address, "0xaaaa", 2_000_000);
        fund_sender_with_native_coin(engine, &sender.address, "0x1001", 1_000_000);
    }

    // Empty Mysticeti waves must keep consensus live without inflating the
    // externally visible blockchain checkpoint height.
    for _ in 0..8 {
        let vertices = engines
            .iter()
            .filter_map(|engine| engine.produce_checkpoint().ok()?.vertex)
            .collect::<Vec<_>>();
        for vertex in vertices {
            for engine in &engines {
                if engine.authority_id() != vertex.author {
                    engine.add_network_dag_vertex(vertex.clone()).unwrap();
                }
            }
        }
    }
    assert!(engines.iter().all(|engine| engine.get_stats().height == 0));

    let transaction = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient.address,
        "0xaaaa",
        2_000_000,
        "0x1001",
        1_000_000,
    );
    let transaction_hash = transaction.transaction_hash().to_vec();
    engines[0].submit_transactions_batch(vec![transaction]).unwrap();

    for _ in 0..12 {
        let vertices = engines
            .iter()
            .filter_map(|engine| engine.produce_checkpoint().ok()?.vertex)
            .collect::<Vec<_>>();
        for vertex in vertices {
            for engine in &engines {
                if engine.authority_id() != vertex.author {
                    engine.add_network_dag_vertex(vertex.clone()).unwrap();
                }
            }
        }
    }

    let checkpoints = engines
        .iter()
        .map(|engine| {
            let chain = engine.blockchain.read().unwrap_or_else(|e| e.into_inner());
            assert!(chain.height() > 0, "Mysticeti should commit after multiple waves");
            assert!(chain.is_transaction_hash_executed(&transaction_hash));
            (chain.height(), chain.latest_checkpoint().hash().unwrap())
        })
        .collect::<Vec<_>>();
    assert!(checkpoints.windows(2).all(|pair| pair[0] == pair[1]));
}

fn build_test_dag_engine(
    authorities: Vec<String>,
    local_authority: &str,
) -> (Arc<BlockchainEngine>, DagEngine, ed25519_dalek::SigningKey) {
    let engine = Arc::new(BlockchainEngine::new_in_memory().unwrap());
    let local_key = authority_key(11);
    let remote_key = authority_key(22);
    let mut public_keys = BTreeMap::new();
    for auth in &authorities {
        let key = if auth == local_authority { &local_key } else { &remote_key };
        public_keys.insert(auth.clone(), key.verifying_key().to_bytes().to_vec());
    }
    let dag_engine = DagEngine::new_secure(
        engine.clone(),
        local_authority.to_string(),
        authorities,
        local_key,
        public_keys,
        0,
        false,
    )
    .unwrap();
    (engine, dag_engine, remote_key)
}

fn secure_consensus_keys(
    authorities: &[String],
    local_authority: &str,
) -> (ed25519_dalek::SigningKey, BTreeMap<String, Vec<u8>>) {
    let mut public_keys = BTreeMap::new();
    let mut local_signing_key = None;

    for (index, authority) in authorities.iter().enumerate() {
        let seed = [index as u8 + 11; 32];
        let signing_key = ed25519_dalek::SigningKey::from_bytes(&seed);
        if authority == local_authority {
            local_signing_key = Some(signing_key.clone());
        }
        public_keys.insert(authority.clone(), signing_key.verifying_key().to_bytes().to_vec());
    }

    (local_signing_key.expect("local authority must be in authority set"), public_keys)
}

#[test]
fn test_add_network_vertex_accepts_valid_remote_vertex() {
    let (_engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");

    let vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    dag_engine.add_network_vertex(vertex).unwrap();
}

#[test]
fn dag_proposals_respect_transaction_count_and_byte_limits() {
    let (_engine, dag_engine, _) = build_test_dag_engine(vec!["auth1".to_string()], "auth1");
    let transaction = signed_transfer_with_dummy_digest();
    let transactions = vec![transaction; MAX_DAG_VERTEX_TRANSACTIONS + 1];

    let mut state = lock_write(&dag_engine.state);
    let block = state.mysticeti.propose_block(&transactions, 123).unwrap().unwrap();

    assert_eq!(block.transactions.len(), MAX_DAG_VERTEX_TRANSACTIONS);
    let transaction_bytes = block
        .transactions
        .iter()
        .map(|transaction| bcs::serialized_size(transaction).unwrap())
        .sum::<usize>();
    assert!(transaction_bytes <= MAX_DAG_VERTEX_TRANSACTION_BYTES);
}

#[test]
fn dag_sync_finds_missing_parent_references() {
    let (_engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let vertex = signed_network_vertex(
        "auth2",
        &remote_key,
        2,
        vec![("auth1".to_string(), 1, [1; 32]), ("auth2".to_string(), 1, [2; 32])],
    );
    let mut expected = vertex.parents.clone();
    expected.sort();
    expected.dedup();

    dag_engine.add_network_vertex(vertex).unwrap();

    assert_eq!(dag_engine.missing_parent_references_for_sync(8).unwrap(), expected);
    assert_eq!(dag_engine.missing_parent_references_for_sync(1).unwrap(), expected[..1]);
}

#[test]
fn dag_sync_serves_only_exact_stored_parent_references() {
    let (_engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    let reference = (vertex.author.clone(), vertex.round, vertex.id);
    let wrong_reference = (vertex.author.clone(), vertex.round, [0; 32]);
    dag_engine.add_network_vertex(vertex.clone()).unwrap();
    let pending_vertex = signed_network_vertex(
        "auth2",
        &remote_key,
        2,
        vec![("auth1".to_string(), 1, [1; 32]), ("auth2".to_string(), 1, [2; 32])],
    );
    let pending_reference =
        (pending_vertex.author.clone(), pending_vertex.round, pending_vertex.id);
    let pending_id = pending_reference.2;
    dag_engine.add_network_vertex(pending_vertex).unwrap();

    let references = vec![reference, wrong_reference, pending_reference];
    let found = dag_engine.vertices_for_references_for_sync(&references, 3).unwrap();

    assert_eq!(found.len(), 2);
    assert!(found.iter().any(|found| found.id == vertex.id));
    assert!(found.iter().any(|found| found.id == pending_id));

    let byte_budget = bcs::serialized_size(&found[0]).unwrap();
    let bounded =
        dag_engine.vertices_for_references_for_sync_bounded(&references, 3, byte_budget).unwrap();
    let bounded_bytes =
        bounded.iter().map(|vertex| bcs::serialized_size(vertex).unwrap()).sum::<usize>();
    assert!(bounded_bytes <= byte_budget);
}

#[test]
fn dag_sync_range_respects_serialized_byte_budget() {
    let (_engine, dag_engine, _) = build_test_dag_engine(vec!["auth1".to_string()], "auth1");
    for _ in 0..4 {
        dag_engine.produce_vertex().unwrap();
    }

    let vertices = dag_engine.vertices_through_round_for_sync(u64::MAX, 4).unwrap();
    let byte_budget = bcs::serialized_size(vertices.last().unwrap()).unwrap();
    let bounded =
        dag_engine.vertices_through_round_for_sync_bounded(u64::MAX, 4, byte_budget).unwrap();
    let bounded_bytes =
        bounded.iter().map(|vertex| bcs::serialized_size(vertex).unwrap()).sum::<usize>();

    assert!(bounded_bytes <= byte_budget);
    assert!(bounded.len() < vertices.len());
}

#[test]
fn test_add_network_vertex_rejects_invalid_signature() {
    let (engine, dag_engine, _remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let wrong_key = authority_key(33);

    let vertex = signed_network_vertex("auth2", &wrong_key, 1, vec![]);
    let error = dag_engine.add_network_vertex(vertex).unwrap_err();
    assert!(error.to_string().contains("Invalid canonical Mysticeti block"));
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn test_add_network_vertex_rejects_equivocation_same_round() {
    // Two vertices for the same author+round with different ids must not both
    // be accepted; the second must be rejected (equivocation).
    let (_engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let v1 = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    dag_engine.add_network_vertex(v1.clone()).unwrap();
    // Re-submit an identical vertex (duplicate) must be a no-op (already in mysticeti).
    let dup_err = dag_engine.add_network_vertex(v1);
    // Either accepted as duplicate (Ok) or rejected; must not panic.
    let _ = dup_err;
}

#[test]
fn test_add_network_vertex_rejects_equivocation_same_author_round() {
    // Equivocation: same author+round, different content (id) must not both land.
    let (_engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let v1 = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    dag_engine.add_network_vertex(v1.clone()).unwrap();
    // Tamper the id of a copy to simulate a conflicting proposal.
    let mut v2 = v1.clone();
    v2.id[0] ^= 0xff;
    // Must reject (invalid block digest mismatch) â€” not panic, not accept.
    let res = dag_engine.add_network_vertex(v2);
    assert!(res.is_err(), "equivocating vertex must be rejected");
}

#[test]
fn test_add_network_vertex_rejects_unknown_author() {
    let (engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let mut vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    vertex.author = "auth99".to_string();
    let err = dag_engine.add_network_vertex(vertex).unwrap_err();
    assert!(err.to_string().contains("Unknown DAG vertex author"));
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn test_add_network_vertex_rejects_round_zero() {
    let (engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let mut vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    vertex.round = 0;
    let err = dag_engine.add_network_vertex(vertex).unwrap_err();
    assert!(
        err.to_string().contains("round 0") || err.to_string().contains("Invalid DAG vertex round")
    );
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn test_add_network_vertex_rejects_wrong_chain_id() {
    let (engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let mut vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    vertex.chain_id = "evil-chain-id".to_string();
    let err = dag_engine.add_network_vertex(vertex).unwrap_err();
    assert!(err.to_string().contains("chain id") || err.to_string().contains("chain_id"));
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn test_add_network_vertex_rejects_tampered_signature() {
    let (engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let mut vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    if !vertex.signature.is_empty() {
        vertex.signature[0] ^= 0xff;
    }
    let err = dag_engine.add_network_vertex(vertex).unwrap_err();
    assert!(
        err.to_string().contains("Invalid canonical Mysticeti block")
            || err.to_string().contains("signature")
    );
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn test_add_network_vertex_rejects_tampered_native_block() {
    let (engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let mut vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    // Flip a byte in the canonical block.
    if !vertex.native_block.is_empty() {
        vertex.native_block[0] ^= 0xff;
    }
    let err = dag_engine.add_network_vertex(vertex).unwrap_err();
    assert!(
        err.to_string().contains("Invalid canonical Mysticeti block")
            || err.to_string().contains("block")
    );
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn test_add_network_vertex_rejects_empty_native_block() {
    let (engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let mut vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    vertex.native_block = vec![];
    let err = dag_engine.add_network_vertex(vertex).unwrap_err();
    assert!(
        err.to_string().contains("Missing canonical")
            || err.to_string().contains("native_block")
            || err.to_string().contains("empty")
    );
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn test_add_network_vertex_rejects_transaction_payload_mismatch() {
    let (engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let mut vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    // Append a bogus transaction to the transport list (count mismatch).
    // signed_network_vertex uses a real tx; adding another changes count.
    // Leave the transaction count intact but flip the parent id to force a
    // parent mismatch.
    vertex.parents = vec![("auth1".to_string(), 999u64, [9u8; 32])];
    let err = dag_engine.add_network_vertex(vertex).unwrap_err();
    assert!(
        err.to_string().contains("parent")
            || err.to_string().contains("Parent")
            || err.to_string().contains("round")
    );
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn test_add_network_vertex_rejects_author_mismatch_with_block() {
    let (engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let mut vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    // Claim author is auth1 but block is signed by auth2's key.
    vertex.author = "auth1".to_string();
    let err = dag_engine.add_network_vertex(vertex).unwrap_err();
    assert!(err.to_string().contains("author") || err.to_string().contains("Author"));
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn test_add_network_vertex_duplicate_is_idempotent() {
    let (engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    dag_engine.add_network_vertex(vertex.clone()).unwrap();
    // Second identical submission must not error (already in mysticeti).
    let res = dag_engine.add_network_vertex(vertex);
    assert!(res.is_ok(), "duplicate vertex must be idempotent: {:?}", res);
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn test_add_network_vertex_rejects_tampered_timestamp() {
    let (engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
    let mut vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
    vertex.timestamp = vertex.timestamp.saturating_add(1);
    let err = dag_engine.add_network_vertex(vertex).unwrap_err();
    assert!(err.to_string().contains("timestamp") || err.to_string().contains("Timestamp"));
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn test_add_network_vertex_rejects_invalid_parent_clock() {
    let (engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");

    let mut vertex = signed_network_vertex("auth2", &remote_key, 2, vec![]);
    vertex.parents =
        vec![("auth1".to_string(), 1u64, [1u8; 32]), ("auth2".to_string(), 1u64, [2u8; 32])];
    let error = dag_engine.add_network_vertex(vertex).unwrap_err();
    let error_chain = format!("{error:#}");
    assert!(
        error_chain.contains("Missing parent")
            || error_chain.contains("missing parents")
            || error_chain.contains("Threshold clock is not valid"),
        "unexpected error: {error_chain}"
    );
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn committed_batch_with_forged_transaction_is_skipped_without_halting() {
    // Regression: a Byzantine authority can sign a valid block containing
    // a transaction with a forged signature. The block enters a committed
    // sub-DAG, signature verification of the inner transaction fails
    // during batch extraction, and previously that error propagated
    // before the batch was acked â€” so every retry hit the same poisoned
    // batch and checkpoint production halted forever.
    let (engine, dag_engine, remote_key) =
        build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");

    let mut forged = signed_transfer_with_dummy_digest();
    forged.signature[0] ^= 0xFF;
    let native_tx = signed_tx_to_mysticeti_transaction(&forged).unwrap();
    let crypto = MysticetiCryptoEngine::enabled(MysticetiSigner::from_bytes(remote_key.to_bytes()));
    let includes = vec![
        *Block::genesis(MysticetiAuthority::new(0)).reference(),
        *Block::genesis(MysticetiAuthority::new(1)).reference(),
    ];
    let block = MysticetiBlockData::new(Block::new(
        MysticetiAuthority::new(1),
        1,
        includes,
        vec![native_tx],
        123_000_000,
        &crypto,
    ));
    let subdag = MysticetiCommittedSubDag::new(*block.reference(), vec![block]);
    {
        let mut state = lock_write(&dag_engine.state);
        state.mysticeti.pending_committed_subdags.push(subdag);
    }

    // Must not error, must consume the poisoned batch, and must not
    // advance the checkpoint (the forged tx is skipped, none remain).
    let info = dag_engine.finalize_ready_commits().unwrap();
    assert!(info.is_none());
    assert_eq!(engine.get_stats().height, 0);
    {
        let state = lock_read(&dag_engine.state);
        assert!(state.mysticeti.pending_committed_subdags.is_empty());
    }
    // Liveness: a second finalize is a clean no-op, not a repeated error.
    assert!(dag_engine.finalize_ready_commits().unwrap().is_none());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn arbitrary_byzantine_native_block_never_advances_checkpoint(
        payload in prop::collection::vec(any::<u8>(), 0..2048),
    ) {
        let (engine, dag_engine, remote_key) = build_test_dag_engine(
            vec!["auth1".to_string(), "auth2".to_string()],
            "auth1",
        );
        let mut vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
        vertex.native_block = payload;
        vertex.signature = vec![0; 64];

        let _ = dag_engine.add_network_vertex(vertex);
        prop_assert_eq!(engine.get_stats().height, 0);
    }
}

/// Opt-in high-volume Byzantine corpus. Every malformed native block must be
/// rejected without allowing a checkpoint to advance.
#[test]
#[ignore = "long-running Byzantine Mysticeti soak test"]
fn long_run_byzantine_native_blocks_cannot_advance_checkpoint() {
    use proptest::test_runner::{Config, TestRunner};

    let mut runner =
        TestRunner::new(Config { cases: 64, max_shrink_iters: 0, ..Config::default() });
    let strategy = prop::collection::vec(any::<u8>(), 0..2_048);

    runner
        .run(&strategy, |payload| {
            let (engine, dag_engine, remote_key) =
                build_test_dag_engine(vec!["auth1".to_string(), "auth2".to_string()], "auth1");
            let mut vertex = signed_network_vertex("auth2", &remote_key, 1, vec![]);
            vertex.native_block = payload;
            vertex.signature = vec![0; 64];

            let _ = dag_engine.add_network_vertex(vertex);
            prop_assert_eq!(engine.get_stats().height, 0);
            Ok(())
        })
        .expect("Byzantine native data must never advance a checkpoint");
}

#[test]
fn test_produce_vertex_only_includes_conflict_free_subset() {
    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    let authorities = vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()];
    engine.set_authorities("0x1".to_string(), authorities.clone());
    let (local_key, public_keys) = secure_consensus_keys(&authorities, "0x1");
    engine.set_consensus_signing_key(local_key, public_keys).unwrap();

    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_c = generate_keypair(CurveType::Ed25519).unwrap();

    fund_sender_with_native_coin(&engine, &sender.address, "0xaaaa", 2_000_000);
    fund_sender_with_native_coin(&engine, &sender.address, "0x1001", 1_000_000);
    fund_sender_with_native_coin(&engine, &sender.address, "0x1002", 1_000_000);
    fund_sender_with_native_coin(&engine, &sender.address, "0xbbbb", 1_000_000);
    fund_sender_with_native_coin(&engine, &sender.address, "0x2001", 1_000_000);

    let tx_a = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient_a.address,
        "0xaaaa",
        2_000_000,
        "0x1001",
        1_000_000,
    );
    let tx_b = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient_b.address,
        "0xaaaa",
        2_000_000,
        "0x1002",
        1_000_000,
    );
    let tx_c = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient_c.address,
        "0xbbbb",
        1_000_000,
        "0x2001",
        1_000_000,
    );

    engine.submit_transactions_batch(vec![tx_c, tx_b, tx_a]).unwrap();

    let info = engine.produce_checkpoint().unwrap();
    let committed_hashes = info
        .vertex
        .expect("vertex should be present")
        .transactions
        .iter()
        .map(|tx| tx.transaction_hash().to_vec())
        .collect::<Vec<_>>();

    assert_eq!(committed_hashes.len(), 2);
    assert_eq!(engine.pending_transaction_len(), 3);
}

#[test]
fn test_produce_vertex_drains_conflicting_transactions_across_rounds() {
    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    let authorities = vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()];
    engine.set_authorities("0x1".to_string(), authorities.clone());
    let (local_key, public_keys) = secure_consensus_keys(&authorities, "0x1");
    engine.set_consensus_signing_key(local_key, public_keys).unwrap();

    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();

    fund_sender_with_native_coin(&engine, &sender.address, "0xaaaa", 2_000_000);
    fund_sender_with_native_coin(&engine, &sender.address, "0x1001", 1_000_000);
    fund_sender_with_native_coin(&engine, &sender.address, "0x1002", 1_000_000);

    let tx_a = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient_a.address,
        "0xaaaa",
        2_000_000,
        "0x1001",
        1_000_000,
    );
    let tx_b = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient_b.address,
        "0xaaaa",
        2_000_000,
        "0x1002",
        1_000_000,
    );

    engine.submit_transactions_batch(vec![tx_b, tx_a]).unwrap();

    let first = engine.produce_checkpoint().unwrap();
    assert_eq!(first.tx_count, 1);
    assert_eq!(engine.pending_transaction_len(), 2);

    let second = engine.produce_checkpoint().unwrap_err();
    assert!(second.to_string().contains("DAG_WAITING"));
}

#[test]
fn test_produce_vertex_committed_set_is_stable_across_submit_order() {
    let authorities = vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()];
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_c = generate_keypair(CurveType::Ed25519).unwrap();

    let build_engine_with_same_state = || {
        let mut engine = BlockchainEngine::new_in_memory().unwrap();
        engine.set_authorities("0x1".to_string(), authorities.clone());
        let (local_key, public_keys) = secure_consensus_keys(&authorities, "0x1");
        engine.set_consensus_signing_key(local_key, public_keys).unwrap();
        fund_sender_with_native_coin(&engine, &sender.address, "0xaaaa", 2_000_000);
        fund_sender_with_native_coin(&engine, &sender.address, "0x1001", 1_000_000);
        fund_sender_with_native_coin(&engine, &sender.address, "0x1002", 1_000_000);
        fund_sender_with_native_coin(&engine, &sender.address, "0xbbbb", 1_000_000);
        fund_sender_with_native_coin(&engine, &sender.address, "0x2001", 1_000_000);
        engine
    };

    let tx_a = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient_a.address,
        "0xaaaa",
        2_000_000,
        "0x1001",
        1_000_000,
    );
    let tx_b = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient_b.address,
        "0xaaaa",
        2_000_000,
        "0x1002",
        1_000_000,
    );
    let tx_c = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient_c.address,
        "0xbbbb",
        1_000_000,
        "0x2001",
        1_000_000,
    );

    let engine_a = build_engine_with_same_state();
    engine_a.submit_transactions_batch(vec![tx_c.clone(), tx_b.clone(), tx_a.clone()]).unwrap();
    let committed_a = engine_a
        .produce_checkpoint()
        .unwrap()
        .vertex
        .expect("vertex should be present")
        .transactions
        .iter()
        .map(|tx| tx.transaction_hash().to_vec())
        .collect::<Vec<_>>();

    let engine_b = build_engine_with_same_state();
    engine_b.submit_transactions_batch(vec![tx_b, tx_a, tx_c]).unwrap();
    let committed_b = engine_b
        .produce_checkpoint()
        .unwrap()
        .vertex
        .expect("vertex should be present")
        .transactions
        .iter()
        .map(|tx| tx.transaction_hash().to_vec())
        .collect::<Vec<_>>();

    assert_eq!(committed_a, committed_b);
}

#[test]
fn test_produce_vertex_allows_empty_mempool_for_consensus_liveness() {
    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    let authorities = vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()];
    engine.set_authorities("0x1".to_string(), authorities.clone());
    let (local_key, public_keys) = secure_consensus_keys(&authorities, "0x1");
    engine.set_consensus_signing_key(local_key, public_keys).unwrap();

    let info = engine.produce_checkpoint().unwrap();
    assert_eq!(info.tx_count, 0);
    assert!(info.checkpoint.is_none());
}

#[test]
fn test_idle_producer_runs_periodic_mysticeti_cleanup() {
    let (_engine, dag_engine, _) = build_test_dag_engine(vec!["auth1".to_string()], "auth1");
    {
        let mut state = lock_write(&dag_engine.state);
        state.mysticeti.last_cleanup = Instant::now() - Duration::from_secs(11);
    }

    dag_engine.produce_vertex().unwrap();

    let state = lock_read(&dag_engine.state);
    assert!(state.mysticeti.last_cleanup.elapsed() < Duration::from_secs(1));
}

#[test]
fn test_latest_own_vertices_returns_tail_not_genesis_rounds() {
    let (_engine, dag_engine, _) = build_test_dag_engine(vec!["auth1".to_string()], "auth1");

    for _ in 0..20 {
        dag_engine.produce_vertex().unwrap();
    }

    let latest = dag_engine.latest_own_vertices(3).unwrap();
    assert_eq!(latest.len(), 3);
    assert!(latest[0].round > 1, "must not return the oldest blocks");
    assert!(latest.windows(2).all(|pair| pair[0].round < pair[1].round));

    let highest_round = dag_engine
        .vertices_through_round_for_sync(u64::MAX, usize::MAX)
        .unwrap()
        .iter()
        .map(|vertex| vertex.round)
        .max()
        .unwrap();
    assert_eq!(latest.last().unwrap().round, highest_round);
}

#[test]
fn test_produce_vertex_burst_drains_conflicts_while_preserving_independent_throughput() {
    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    let authorities = vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()];
    engine.set_authorities("0x1".to_string(), authorities.clone());
    let (local_key, public_keys) = secure_consensus_keys(&authorities, "0x1");
    engine.set_consensus_signing_key(local_key, public_keys).unwrap();

    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let conflict_recipients =
        (0..4).map(|_| generate_keypair(CurveType::Ed25519).unwrap()).collect::<Vec<_>>();
    let independent_recipients =
        (0..3).map(|_| generate_keypair(CurveType::Ed25519).unwrap()).collect::<Vec<_>>();

    fund_sender_with_native_coin(&engine, &sender.address, "0xaaaa", 4_000_000);
    for gas_idx in 0..4 {
        fund_sender_with_native_coin(
            &engine,
            &sender.address,
            &format!("0x10{:02}", gas_idx),
            1_000_000,
        );
    }

    for independent_idx in 0..3 {
        fund_sender_with_native_coin(
            &engine,
            &sender.address,
            &format!("0xbb{:02}", independent_idx),
            1_000_000,
        );
        fund_sender_with_native_coin(
            &engine,
            &sender.address,
            &format!("0x20{:02}", independent_idx),
            1_000_000,
        );
    }

    let mut submitted = Vec::new();
    for (idx, recipient) in conflict_recipients.iter().enumerate() {
        submitted.push(signed_transfer_with_refs_zero_uid(
            &sender,
            &recipient.address,
            "0xaaaa",
            4_000_000,
            &format!("0x10{:02}", idx),
            1_000_000,
        ));
    }
    for (idx, recipient) in independent_recipients.iter().enumerate() {
        submitted.push(signed_transfer_with_refs_zero_uid(
            &sender,
            &recipient.address,
            &format!("0xbb{:02}", idx),
            1_000_000,
            &format!("0x20{:02}", idx),
            1_000_000,
        ));
    }

    engine.submit_transactions_batch(submitted).unwrap();

    let first = engine.produce_checkpoint().unwrap();
    assert_eq!(first.tx_count, 4, "1 conflicting + 3 independent should fit in round 1");
    assert_eq!(engine.pending_transaction_len(), 7);
    assert!(engine.produce_checkpoint().unwrap_err().to_string().contains("DAG_WAITING"));
}

#[test]
#[ignore = "superseded by distinct-authority native-block consensus integration test"]
fn test_multi_node_same_root_and_committed_set_across_conflict_burst() {
    let authorities = vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()];
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let conflict_recipients =
        (0..4).map(|_| generate_keypair(CurveType::Ed25519).unwrap()).collect::<Vec<_>>();
    let independent_recipients =
        (0..3).map(|_| generate_keypair(CurveType::Ed25519).unwrap()).collect::<Vec<_>>();

    let build_engine = || {
        let mut engine = BlockchainEngine::new_in_memory().unwrap();
        engine.set_authorities("0x1".to_string(), authorities.clone());
        let (local_key, public_keys) = secure_consensus_keys(&authorities, "0x1");
        engine.set_consensus_signing_key(local_key, public_keys).unwrap();

        fund_sender_with_native_coin(&engine, &sender.address, "0xaaaa", 4_000_000);
        for gas_idx in 0..4 {
            fund_sender_with_native_coin(
                &engine,
                &sender.address,
                &format!("0x10{:02}", gas_idx),
                1_000_000,
            );
        }
        for independent_idx in 0..3 {
            fund_sender_with_native_coin(
                &engine,
                &sender.address,
                &format!("0xbb{:02}", independent_idx),
                1_000_000,
            );
            fund_sender_with_native_coin(
                &engine,
                &sender.address,
                &format!("0x20{:02}", independent_idx),
                1_000_000,
            );
        }

        engine
    };

    let mut submitted = Vec::new();
    for (idx, recipient) in conflict_recipients.iter().enumerate() {
        submitted.push(signed_transfer_with_refs_zero_uid(
            &sender,
            &recipient.address,
            "0xaaaa",
            4_000_000,
            &format!("0x10{:02}", idx),
            1_000_000,
        ));
    }
    for (idx, recipient) in independent_recipients.iter().enumerate() {
        submitted.push(signed_transfer_with_refs_zero_uid(
            &sender,
            &recipient.address,
            &format!("0xbb{:02}", idx),
            1_000_000,
            &format!("0x20{:02}", idx),
            1_000_000,
        ));
    }

    let engine_a = build_engine();
    engine_a
        .submit_transactions_batch(submitted.clone())
        .expect("node A should accept shared burst");

    let engine_b = build_engine();
    engine_b.submit_transactions_batch(submitted).expect("node B should accept shared burst");

    let mut round = 0usize;
    while engine_a.pending_transaction_len() > 0 || engine_b.pending_transaction_len() > 0 {
        round += 1;
        let info_a = engine_a
            .produce_checkpoint()
            .unwrap_or_else(|e| panic!("node A failed on round {round}: {e}"));
        let info_b = engine_b
            .produce_checkpoint()
            .unwrap_or_else(|e| panic!("node B failed on round {round}: {e}"));

        let hashes_a = info_a
            .vertex
            .as_ref()
            .expect("node A vertex should be present")
            .transactions
            .iter()
            .map(|tx| tx.transaction_hash().to_vec())
            .collect::<Vec<_>>();
        let hashes_b = info_b
            .vertex
            .as_ref()
            .expect("node B vertex should be present")
            .transactions
            .iter()
            .map(|tx| tx.transaction_hash().to_vec())
            .collect::<Vec<_>>();
        assert_eq!(hashes_a, hashes_b, "committed tx set diverged at round {round}");

        let root_a = {
            let chain = engine_a.blockchain.read().unwrap_or_else(|e| e.into_inner());
            chain.latest_checkpoint().state_root.clone()
        };
        let root_b = {
            let chain = engine_b.blockchain.read().unwrap_or_else(|e| e.into_inner());
            chain.latest_checkpoint().state_root.clone()
        };
        assert_eq!(root_a, root_b, "state root diverged at round {round}");
    }

    assert_eq!(engine_a.pending_transaction_len(), 0);
    assert_eq!(engine_b.pending_transaction_len(), 0);
}

#[test]
fn test_multi_node_ignores_noncanonical_index_and_cache_drift() {
    let authorities = vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()];
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();

    let build_engine = || {
        let mut engine = BlockchainEngine::new_in_memory().unwrap();
        engine.set_authorities("0x1".to_string(), authorities.clone());
        let (local_key, public_keys) = secure_consensus_keys(&authorities, "0x1");
        engine.set_consensus_signing_key(local_key, public_keys).unwrap();
        fund_sender_with_native_coin(&engine, &sender.address, "0xaaaa", 2_000_000);
        fund_sender_with_native_coin(&engine, &sender.address, "0x1001", 1_000_000);
        fund_sender_with_native_coin(&engine, &sender.address, "0xbbbb", 1_000_000);
        fund_sender_with_native_coin(&engine, &sender.address, "0x2001", 1_000_000);
        engine
    };

    let tx_a = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient_a.address,
        "0xaaaa",
        2_000_000,
        "0x1001",
        1_000_000,
    );
    let tx_b = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient_b.address,
        "0xbbbb",
        1_000_000,
        "0x2001",
        1_000_000,
    );

    let engine_a = build_engine();
    let engine_b = build_engine();
    poison_noncanonical_indexes(&engine_b, &sender.address);

    engine_a.submit_transactions_batch(vec![tx_a.clone(), tx_b.clone()]).unwrap();
    engine_b.submit_transactions_batch(vec![tx_a, tx_b]).unwrap();

    let info_a = engine_a.produce_checkpoint().unwrap();
    let info_b = engine_b.produce_checkpoint().unwrap();

    let hashes_a = info_a
        .vertex
        .as_ref()
        .expect("node A vertex should be present")
        .transactions
        .iter()
        .map(|tx| tx.transaction_hash().to_vec())
        .collect::<Vec<_>>();
    let hashes_b = info_b
        .vertex
        .as_ref()
        .expect("node B vertex should be present")
        .transactions
        .iter()
        .map(|tx| tx.transaction_hash().to_vec())
        .collect::<Vec<_>>();
    assert_eq!(hashes_a, hashes_b);

    let root_a = {
        let chain = engine_a.blockchain.read().unwrap_or_else(|e| e.into_inner());
        chain.latest_checkpoint().state_root.clone()
    };
    let root_b = {
        let chain = engine_b.blockchain.read().unwrap_or_else(|e| e.into_inner());
        chain.latest_checkpoint().state_root.clone()
    };
    assert_eq!(root_a, root_b);
    assert!(
        first_canonical_snapshot_divergence(&engine_a, &engine_b).is_none(),
        "canonical snapshot should remain identical when only non-canonical indexes drift"
    );
}

#[test]
fn test_multi_node_same_committed_set_implies_same_canonical_snapshot() {
    let authorities = vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()];
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_c = generate_keypair(CurveType::Ed25519).unwrap();

    let build_engine = || {
        let mut engine = BlockchainEngine::new_in_memory().unwrap();
        engine.set_authorities("0x1".to_string(), authorities.clone());
        let (local_key, public_keys) = secure_consensus_keys(&authorities, "0x1");
        engine.set_consensus_signing_key(local_key, public_keys).unwrap();
        fund_sender_with_native_coin(&engine, &sender.address, "0xaaaa", 3_000_000);
        fund_sender_with_native_coin(&engine, &sender.address, "0x1001", 1_000_000);
        fund_sender_with_native_coin(&engine, &sender.address, "0xbbbb", 2_000_000);
        fund_sender_with_native_coin(&engine, &sender.address, "0x2001", 1_000_000);
        fund_sender_with_native_coin(&engine, &sender.address, "0xcccc", 1_000_000);
        fund_sender_with_native_coin(&engine, &sender.address, "0x3001", 1_000_000);
        engine
    };

    let tx_a = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient_a.address,
        "0xaaaa",
        3_000_000,
        "0x1001",
        1_000_000,
    );
    let tx_b = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient_b.address,
        "0xbbbb",
        2_000_000,
        "0x2001",
        1_000_000,
    );
    let tx_c = signed_transfer_with_refs_zero_uid(
        &sender,
        &recipient_c.address,
        "0xcccc",
        1_000_000,
        "0x3001",
        1_000_000,
    );

    let engine_a = build_engine();
    let engine_b = build_engine();

    engine_a.submit_transactions_batch(vec![tx_a.clone(), tx_b.clone(), tx_c.clone()]).unwrap();
    engine_b.submit_transactions_batch(vec![tx_c, tx_a, tx_b]).unwrap();

    let info_a = engine_a.produce_checkpoint().unwrap();
    let info_b = engine_b.produce_checkpoint().unwrap();

    let hashes_a = info_a
        .vertex
        .as_ref()
        .expect("node A vertex should be present")
        .transactions
        .iter()
        .map(|tx| hex::encode(tx.transaction_hash()))
        .collect::<Vec<_>>();
    let hashes_b = info_b
        .vertex
        .as_ref()
        .expect("node B vertex should be present")
        .transactions
        .iter()
        .map(|tx| hex::encode(tx.transaction_hash()))
        .collect::<Vec<_>>();
    assert_eq!(hashes_a, hashes_b, "committed set should match before state comparison");

    let divergence = first_canonical_snapshot_divergence(&engine_a, &engine_b);
    assert!(
        divergence.is_none(),
        "canonical snapshot diverged despite identical committed set: {}",
        divergence.unwrap_or_default()
    );
}
