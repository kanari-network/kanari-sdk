use super::*;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::mpsc;

fn new_sync_manager() -> SyncManager {
    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    engine.set_authorities(
        "0x1".to_string(),
        vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()],
    );
    let (cmd_tx, _cmd_rx) = mpsc::channel(8);
    let sm = SyncManager::new(Arc::new(engine), "local-peer".to_string(), BTreeMap::new(), false);
    sm.set_sync_command_sender(cmd_tx);
    sm
}

#[tokio::test]
async fn pull_tick_without_peers_is_noop() {
    let sync = new_sync_manager();
    sync.pull_tick().await;
    assert_eq!(sync.engine.get_stats().height, 0);
}

#[test]
fn ranked_sync_peers_authorities_only_filters_unmapped_peers() {
    const MAPPED: &str = "12D3KooWGT4anepQWvLiVAxBKpFugMqxjwmfcoM1AGvgfYVYZMDL";
    const UNMAPPED: &str = "12D3KooWAg11aRhvVAApzAbjv89ymtuK1HgitEXYikEpa2XpLvNw";
    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    engine.set_authorities(
        "0x1".to_string(),
        vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()],
    );
    let (cmd_tx, _cmd_rx) = mpsc::channel(8);
    let mut peer_authorities = BTreeMap::new();
    peer_authorities.insert(MAPPED.to_string(), "0x1".to_string());
    let mut sync =
        SyncManager::new(Arc::new(engine), "local-peer".to_string(), peer_authorities, false);
    sync.set_sync_command_sender(cmd_tx);
    sync.peer_heights_guard().insert(MAPPED.to_string(), 10);
    sync.peer_heights_guard().insert(UNMAPPED.to_string(), 10);

    // Default policy: any ranked peer is eligible.
    let ranked = sync.ranked_sync_peers();
    assert!(ranked.iter().any(|p| p.to_string() == MAPPED));
    assert!(ranked.iter().any(|p| p.to_string() == UNMAPPED));

    // Strict allowlist: only authority-mapped peers are eligible for pull.
    let cfg = crate::sync::security::SyncSecurityConfig {
        sync_requires_authority: true,
        ..Default::default()
    };
    sync.security = crate::sync::security::SyncSecurityState::new(cfg);
    let ranked = sync.ranked_sync_peers();
    assert_eq!(ranked.len(), 1);
    assert_eq!(ranked[0].to_string(), MAPPED);
}

#[test]
fn sync_request_kinds_bcs_roundtrip() {
    let kinds = vec![
        crate::p2p::SyncRequestKind::BlockHeight,
        crate::p2p::SyncRequestKind::FullBlock { height: 1 },
        crate::p2p::SyncRequestKind::FullBlockRange { start_height: 2, limit: 3 },
        crate::p2p::SyncRequestKind::CheckpointArtifactManifest { start_height: 2, limit: 3 },
        crate::p2p::SyncRequestKind::ObjectSnapshotArtifactManifest {
            height: Some(1),
            page_limit: 10,
        },
        crate::p2p::SyncRequestKind::DagVerticesThroughRound { round: 4, limit: 5 },
        crate::p2p::SyncRequestKind::DagVerticesByReferences {
            references: vec![("0x1".to_string(), 3, [9; 32])],
        },
        crate::p2p::SyncRequestKind::SubmitDagVertex {
            vertex: kanari_core::DagVertex::new(
                4,
                "0x1".to_string(),
                "kanari-v2-mysticeti".to_string(),
                vec![],
                vec![],
                123,
            ),
        },
        crate::p2p::SyncRequestKind::StateSnapshot { height: Some(6) },
        crate::p2p::SyncRequestKind::ObjectSnapshot {
            owner: None,
            type_filter: None,
            cursor: None,
            limit: 10,
        },
    ];
    for k in kinds {
        let req = crate::p2p::SyncRequestMsg {
            protocol_version: crate::p2p::protocol::SYNC_PROTOCOL_VERSION,
            request_id: 1,
            requester_peer_id: "p".to_string(),
            kind: k,
        };
        let b = bcs::to_bytes(&req).unwrap();
        let _: crate::p2p::SyncRequestMsg = bcs::from_bytes(&b).unwrap();
    }

    let response = crate::p2p::SyncResponseMsg {
        protocol_version: crate::p2p::protocol::SYNC_PROTOCOL_VERSION,
        request_id: 1,
        requester_peer_id: "p".to_string(),
        kind: crate::p2p::SyncResponseKind::DagVerticesByReferences(vec![
            kanari_core::DagVertex::new(
                3,
                "0x1".to_string(),
                "kanari-v2-mysticeti".to_string(),
                vec![],
                vec![],
                123,
            ),
        ]),
    };
    let bytes = bcs::to_bytes(&response).unwrap();
    let _: crate::p2p::SyncResponseMsg = bcs::from_bytes(&bytes).unwrap();
}

#[test]
fn dag_vertex_submission_requires_authority_role() {
    use crate::sync::security::{SyncSecurityConfig, SyncSecurityState};

    let security = SyncSecurityState::new(SyncSecurityConfig::default());
    let kind = crate::p2p::SyncRequestKind::SubmitDagVertex {
        vertex: kanari_core::DagVertex::new(
            1,
            "0x1".to_string(),
            "kanari-v2-mysticeti".to_string(),
            vec![],
            vec![],
            123,
        ),
    };

    assert!(!security.is_kind_allowed_for_role("peer", &kind));
    assert!(security.is_kind_allowed_for_role("authority", &kind));
}

#[test]
fn dag_parent_reference_reads_follow_peer_read_policy() {
    let security =
        crate::sync::security::SyncSecurityState::new(crate::sync::security::SyncSecurityConfig {
            allow_peer_reads: false,
            ..Default::default()
        });
    let kind = crate::p2p::SyncRequestKind::DagVerticesByReferences {
        references: vec![("0x1".to_string(), 1, [1; 32])],
    };

    assert!(!security.is_kind_allowed_for_role("peer", &kind));
    assert!(security.is_kind_allowed_for_role("authority", &kind));
}

#[test]
fn malformed_sync_bcs_corpus_never_panics() {
    // Deterministic parser-fuzz regression corpus. Keep this cheap enough for
    // every CI run; cargo-fuzz can extend it with arbitrary byte generation.
    let mut seed = 0x9e37_79b9_u64;
    for len in 0..4096usize {
        let mut bytes = vec![0u8; len];
        for byte in &mut bytes {
            seed ^= seed << 7;
            seed ^= seed >> 9;
            seed ^= seed << 8;
            *byte = seed as u8;
        }
        let _ = bcs::from_bytes::<crate::p2p::SyncRequestMsg>(&bytes);
        let _ = bcs::from_bytes::<crate::p2p::SyncResponseMsg>(&bytes);
    }
}

#[test]
fn checkpoint_manifest_digest_is_stable() {
    let items = vec![
        crate::p2p::CheckpointArtifactItem {
            height: 1,
            checkpoint_hash: "aa".repeat(32),
            state_root: "bb".repeat(32),
        },
        crate::p2p::CheckpointArtifactItem {
            height: 2,
            checkpoint_hash: "cc".repeat(32),
            state_root: "dd".repeat(32),
        },
    ];
    let a = SyncManager::checkpoint_manifest_digest(1, &items);
    let b = SyncManager::checkpoint_manifest_digest(1, &items);
    let c = SyncManager::checkpoint_manifest_digest(2, &items);
    assert_eq!(a, b);
    assert_ne!(a, c);
}

#[test]
fn object_manifest_digest_changes_on_content() {
    let a = SyncManager::object_manifest_digest(10, &"11".repeat(32), &"22".repeat(32), 3);
    let b = SyncManager::object_manifest_digest(10, &"11".repeat(32), &"22".repeat(32), 4);
    assert_ne!(a, b);
}

#[test]
fn object_page_digest_changes_on_cursor() {
    let objs: Vec<kanari_rpc_api::ObjectInfo> = vec![];
    let a = SyncManager::object_page_digest(1, &"11".repeat(32), &"22".repeat(32), &None, &objs);
    let b = SyncManager::object_page_digest(
        1,
        &"11".repeat(32),
        &"22".repeat(32),
        &Some("00".to_string()),
        &objs,
    );
    assert_ne!(a, b);
}
