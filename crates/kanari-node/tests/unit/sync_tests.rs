use std::sync::Arc;

use super::*;
use kanari_core::Checkpoint;
use libp2p_identity::Keypair;
use tokio::sync::mpsc;

fn new_sync_manager() -> SyncManager {
    new_sync_manager_with_urls(&[])
}

fn new_sync_manager_with_urls(urls: &[&str]) -> SyncManager {
    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    engine.set_authorities(
        "0x1".to_string(),
        vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()],
    );
    let engine = Arc::new(engine);
    let peer_authorities =
        [("peer-1".to_string(), "0x1".to_string()), ("peer-2".to_string(), "0x2".to_string())]
            .into_iter()
            .collect();
    let (network_tx, _network_rx) = mpsc::channel(128);
    SyncManager::new(
        engine,
        network_tx,
        "local-peer".to_string(),
        None,
        peer_authorities,
        urls.iter().map(|u| u.to_string()).collect(),
        false,
    )
}

fn peer_info(height: u64, checkpoint: &str, state_root: &str) -> PeerInfoMsg {
    PeerInfoMsg {
        height,
        peer_id: "peer-1".to_string(),
        timestamp: 1,
        latest_checkpoint_hash: checkpoint.to_string(),
        latest_state_root: state_root.to_string(),
        total_transactions: 0,
    }
}

fn apply_empty_checkpoint(engine: &BlockchainEngine, sequence: u64) {
    let prev_hash = {
        let chain = engine.blockchain.read().unwrap_or_else(|e| e.into_inner());
        chain.latest_checkpoint().hash().unwrap()
    };
    let state_root = engine.state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root();
    let checkpoint = Checkpoint::new(sequence, vec![], vec![], state_root, sequence, prev_hash);
    engine.apply_checkpoint(checkpoint).unwrap();
}

#[tokio::test]
async fn authenticated_source_rejects_spoofed_peer_info_identity() {
    let sync = new_sync_manager();
    let source = Keypair::generate_ed25519().public().to_peer_id();
    let spoofed = PeerInfoMsg {
        height: 10_000,
        peer_id: Keypair::generate_ed25519().public().to_peer_id().to_string(),
        timestamp: 1,
        latest_checkpoint_hash: "spoofed".to_string(),
        latest_state_root: "spoofed".to_string(),
        total_transactions: 0,
    };

    sync.handle_message(AuthenticatedP2PMessage { source, message: P2PMessage::PeerInfo(spoofed) })
        .await;

    assert!(sync.peer_heights_guard().is_empty());
    assert!(sync.divergent_peers_guard().is_empty());
}

#[tokio::test]
async fn authority_looking_peer_id_is_not_trusted_without_mapping() {
    // No peer authorities mapping at all: peer-1 must not be trusted.
    let sync = {
        let mut engine = BlockchainEngine::new_in_memory().unwrap();
        engine.set_authorities(
            "0x1".to_string(),
            vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()],
        );
        let (network_tx, _rx) = mpsc::channel(128);
        SyncManager::new(
            Arc::new(engine),
            network_tx,
            "local-peer".to_string(),
            None,
            Default::default(),
            vec![],
            false,
        )
    };
    let stats = sync.engine.get_stats();
    let mut info = peer_info(stats.height + 10, "peer-checkpoint", "peer-root");
    info.peer_id = "0x1".to_string();

    sync.handle_peer_info(info).await;

    assert!(sync.peer_heights_guard().is_empty());
    assert_eq!(sync.max_eligible_peer_height(), 0);
    drop(sync);
}

#[tokio::test]
async fn mapped_validator_height_arms_admission_signal() {
    let sync = new_sync_manager();
    let stats = sync.engine.get_stats();

    sync.handle_peer_info(peer_info(stats.height + 5, "peer-checkpoint", "peer-root")).await;

    assert_eq!(sync.max_eligible_peer_height(), stats.height + 5);
}

#[test]
fn peer_mapping_never_changes_consensus_committee() {
    let sync = new_sync_manager();
    assert_eq!(
        sync.engine.authorities().to_vec(),
        vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()]
    );
}

#[tokio::test]
async fn test_divergent_peer_is_quarantined_from_sync_targets() {
    let sync = new_sync_manager();
    let stats = sync.engine.get_stats();
    let local_checkpoint_hash = sync.engine.latest_checkpoint_hash_hex();

    sync.handle_peer_info(peer_info(stats.height, &local_checkpoint_hash, "deadbeef")).await;

    assert!(sync.is_peer_divergent("peer-1"));
    assert_eq!(sync.max_eligible_peer_height(), 0);
}

#[tokio::test]
async fn test_peer_with_same_height_but_different_root_is_never_selected() {
    let sync = new_sync_manager();
    let stats = sync.engine.get_stats();
    let local_checkpoint_hash = sync.engine.latest_checkpoint_hash_hex();
    let local_root = sync.engine.latest_checkpoint_state_root_hex();

    sync.handle_peer_info(peer_info(
        stats.height,
        &local_checkpoint_hash,
        "different-runtime-root",
    ))
    .await;

    assert_ne!(local_root, "different-runtime-root");
    assert!(sync.is_peer_divergent("peer-1"));
    assert_eq!(sync.max_eligible_peer_height(), 0);
}

#[tokio::test]
async fn test_divergent_peer_does_not_block_a_healthy_sync_source() {
    let sync = new_sync_manager();
    let stats = sync.engine.get_stats();
    let local_checkpoint_hash = sync.engine.latest_checkpoint_hash_hex();

    sync.handle_peer_info(peer_info(
        stats.height,
        &local_checkpoint_hash,
        "incompatible-state-root",
    ))
    .await;

    let mut healthy = peer_info(stats.height + 1, "peer-checkpoint", "peer-root");
    healthy.peer_id = "peer-2".to_string();
    sync.handle_peer_info(healthy).await;

    assert!(sync.is_peer_divergent("peer-1"));
    assert_eq!(sync.max_eligible_peer_height(), stats.height + 1);
}

#[tokio::test]
async fn test_divergent_peer_is_released_only_after_matching_again() {
    let sync = new_sync_manager();
    let stats = sync.engine.get_stats();
    let local_checkpoint_hash = sync.engine.latest_checkpoint_hash_hex();
    let local_state_root = sync.engine.latest_checkpoint_state_root_hex();

    sync.handle_peer_info(peer_info(
        stats.height,
        &local_checkpoint_hash,
        "incompatible-state-root",
    ))
    .await;
    assert!(sync.is_peer_divergent("peer-1"));

    sync.handle_peer_info(peer_info(stats.height, &local_checkpoint_hash, &local_state_root)).await;

    assert!(!sync.is_peer_divergent("peer-1"));
}

#[tokio::test]
async fn test_divergent_peer_is_released_when_its_tip_becomes_canonical_history() {
    let sync = new_sync_manager();
    let historical_height = sync.engine.get_stats().height;
    let historical_root = sync.engine.latest_checkpoint_state_root_hex();

    sync.divergent_peers_guard().insert(
        "peer-1".to_string(),
        DivergentPeerInfo {
            height: historical_height,
            last_seen_ms: 0,
            latest_state_root: historical_root,
        },
    );
    apply_empty_checkpoint(&sync.engine, historical_height + 1);

    let mut recovered = peer_info(historical_height + 2, "future-checkpoint", "future-state-root");
    recovered.peer_id = "peer-1".to_string();
    sync.handle_peer_info(recovered).await;

    assert!(!sync.is_peer_divergent("peer-1"));
}

#[tokio::test]
async fn test_checkpoint_hash_mismatch_with_same_state_root_is_eligible() {
    let sync = new_sync_manager();
    let stats = sync.engine.get_stats();
    let local_state_root = sync.engine.latest_checkpoint_state_root_hex();

    sync.handle_peer_info(peer_info(stats.height, "different-checkpoint", &local_state_root)).await;

    assert!(!sync.is_peer_divergent("peer-1"));
    assert_eq!(sync.max_eligible_peer_height(), stats.height);
}

#[test]
fn checkpoint_reconstruction_hash_matches_served_hash() {
    let producer = BlockchainEngine::new_in_memory().unwrap();
    apply_empty_checkpoint(&producer, 1);
    let full = producer.get_full_block(1).expect("full block 1");
    let checkpoint = checkpoint_from_full_block(&full).unwrap();
    let served = decode_hex_exact("checkpoint hash", &full.hash, 32).unwrap();
    assert_eq!(checkpoint.hash().unwrap(), served);

    // A tampered served block reconstructs to a different hash, which the
    // pull path rejects before applying anything.
    let mut tampered = full.clone();
    tampered.state_root = "ab".repeat(32);
    let tampered_cp = checkpoint_from_full_block(&tampered).unwrap();
    assert_ne!(tampered_cp.hash().unwrap(), served);
}

#[tokio::test]
async fn pull_tick_applies_next_checkpoint_from_authority_rpc() {
    // Single-authority committee: the producer's own signature is the quorum.
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
    let authority_key = signing_key.verifying_key().to_bytes().to_vec();
    let expected_pubkeys: std::collections::BTreeMap<String, Vec<u8>> =
        [("0x1".to_string(), authority_key)].into_iter().collect();

    let mut producer = BlockchainEngine::new_in_memory().unwrap();
    producer.set_authorities("0x1".to_string(), vec!["0x1".to_string()]);
    producer.set_consensus_signing_key(signing_key, expected_pubkeys.clone()).unwrap();
    apply_empty_checkpoint(&producer, 1);
    let producer = Arc::new(producer);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = kanari_rpc_server::start_server_on_listener(listener, producer, |_| Ok(())).await;
    });

    // Fullnode consumer: public keys only (no signing key, no local DAG).
    let mut consumer = BlockchainEngine::new_in_memory().unwrap();
    consumer.set_authorities("0x1".to_string(), vec!["0x1".to_string()]);
    consumer.set_authority_public_keys(expected_pubkeys).unwrap();
    let (network_tx, _rx) = mpsc::channel(128);
    let url = format!("http://{addr}");
    let sync = SyncManager::new(
        Arc::new(consumer),
        network_tx,
        "local-peer".to_string(),
        None,
        Default::default(),
        vec![url],
        true,
    );
    assert_eq!(sync.engine.get_stats().height, 0);
    sync.pull_tick().await;
    assert_eq!(sync.engine.get_stats().height, 1);
}

#[tokio::test]
async fn pull_tick_with_unreachable_authority_is_noop_not_fallback() {
    let sync = new_sync_manager_with_urls(&["http://127.0.0.1:1"]);
    sync.pull_tick().await;
    assert_eq!(sync.engine.get_stats().height, 0);
}
