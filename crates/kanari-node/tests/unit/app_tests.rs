use kanari_core::BlockchainEngine;

use super::{
    configure_consensus_signing_key, configure_engine_environment, load_or_create_p2p_identity,
    queue_network_message,
};
use crate::NetworkMode;
use crate::p2p::P2PMessage;

/// Restores one process environment variable when the test ends, so tests
/// that exercise startup configuration cannot leak into each other.
struct EnvRestore {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvRestore {
    fn capture(key: &'static str) -> Self {
        Self { key, previous: std::env::var_os(key) }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

#[test]
fn encrypted_p2p_identity_is_stable_across_restart() {
    let _guard = super::TEST_ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let temp = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("KANARI_NODE_IDENTITY_PASSWORD", "correct horse battery staple");
    }

    let first = load_or_create_p2p_identity(temp.path(), "devnet").unwrap();
    let second = load_or_create_p2p_identity(temp.path(), "devnet").unwrap();
    assert_eq!(first.public().to_peer_id(), second.public().to_peer_id());
    let stored = std::fs::read(temp.path().join("p2p-identity.key")).unwrap();
    assert_eq!(stored.first(), Some(&b'{'));

    unsafe {
        std::env::remove_var("KANARI_NODE_IDENTITY_PASSWORD");
    }
}

#[test]
fn mainnet_requires_identity_encryption_password() {
    let _guard = super::TEST_ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let temp = tempfile::tempdir().unwrap();
    unsafe {
        std::env::remove_var("KANARI_NODE_IDENTITY_PASSWORD");
        std::env::remove_var("KANARI_CONSENSUS_KEY_PASSWORD");
    }

    let error = load_or_create_p2p_identity(temp.path(), "mainnet").unwrap_err();
    assert!(error.to_string().contains("Mainnet requires"));
    assert!(!temp.path().join("p2p-identity.key").exists());
}

#[test]
fn mainnet_rejects_plaintext_consensus_key_file() {
    let _guard = super::TEST_ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let temp = tempfile::tempdir().unwrap();
    let private_key = temp.path().join("private.key");
    std::fs::write(&private_key, "11".repeat(32)).unwrap();
    unsafe {
        std::env::set_var("KANARI_NETWORK", "mainnet");
    }

    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    let error = configure_consensus_signing_key(
        &mut engine,
        &private_key,
        &temp.path().join("unused-public-keys.json"),
    )
    .unwrap_err();
    assert!(error.to_string().contains("Mainnet refuses plaintext"));

    unsafe {
        std::env::remove_var("KANARI_NETWORK");
    }
}

#[test]
fn bounded_outgoing_queue_applies_backpressure() {
    let (sender, _receiver) = tokio::sync::mpsc::channel(1);
    assert!(queue_network_message(&sender, P2PMessage::CheckpointRequest(1, 1), "first"));
    assert!(!queue_network_message(&sender, P2PMessage::CheckpointRequest(2, 2), "full"));
}

#[test]
fn engine_environment_keeps_an_existing_state_db_without_data_dir() {
    let _guard = super::TEST_ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let temp = tempfile::tempdir().unwrap();
    let state_db = temp.path().join("existing-chain-db");
    let _state = EnvRestore::capture("KANARI_STATE_DB");
    let _vm = EnvRestore::capture("KANARI_MOVE_VM_DB");
    let _wal = EnvRestore::capture("KANARI_DAG_WAL_DIR");
    unsafe {
        std::env::set_var("KANARI_STATE_DB", &state_db);
        std::env::remove_var("KANARI_MOVE_VM_DB");
        std::env::remove_var("KANARI_DAG_WAL_DIR");
    }

    configure_engine_environment(None, &NetworkMode::Devnet).unwrap();

    assert_eq!(std::env::var_os("KANARI_STATE_DB"), Some(state_db.clone().into_os_string()));
    assert_eq!(std::env::var_os("KANARI_MOVE_VM_DB"), Some(state_db.clone().into_os_string()));
    assert_eq!(std::env::var_os("KANARI_DAG_WAL_DIR"), Some(state_db.into_os_string()));
}

#[test]
fn explicit_data_dir_overrides_inherited_engine_paths() {
    let _guard = super::TEST_ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let temp = tempfile::tempdir().unwrap();
    let explicit = temp.path().join("explicit");
    let _state = EnvRestore::capture("KANARI_STATE_DB");
    let _vm = EnvRestore::capture("KANARI_MOVE_VM_DB");
    let _wal = EnvRestore::capture("KANARI_DAG_WAL_DIR");
    unsafe {
        std::env::set_var("KANARI_STATE_DB", temp.path().join("inherited-state"));
        std::env::set_var("KANARI_MOVE_VM_DB", temp.path().join("inherited-vm"));
        std::env::set_var("KANARI_DAG_WAL_DIR", temp.path().join("inherited-wal"));
    }

    configure_engine_environment(Some(&explicit), &NetworkMode::Devnet).unwrap();

    let expected = Some(explicit.into_os_string());
    assert_eq!(std::env::var_os("KANARI_STATE_DB"), expected);
    assert_eq!(std::env::var_os("KANARI_MOVE_VM_DB"), expected);
    assert_eq!(std::env::var_os("KANARI_DAG_WAL_DIR"), expected);
}

#[test]
fn merge_jwks_unions_by_kid_with_pinned_priority_and_cap() {
    use kanari_crypto::signatures::zklogin::{JwksDocument, RsaJwk};
    fn jwk(kid: &str) -> RsaJwk {
        RsaJwk {
            kid: Some(kid.to_string()),
            kty: "RSA".to_string(),
            alg: Some("RS256".to_string()),
            n: kid.to_string(),
            e: "AQAB".to_string(),
        }
    }
    let existing = JwksDocument { keys: vec![jwk("old1"), jwk("shared")] };
    let fetched = JwksDocument { keys: vec![jwk("new1"), jwk("shared")] };
    let merged = super::merge_jwks(&existing, &fetched);
    let kids: Vec<&str> = merged.keys.iter().filter_map(|k| k.kid.as_deref()).collect();
    // Pinned keys win on a kid collision; the fetched set only adds new kids.
    assert_eq!(kids, vec!["old1", "shared", "new1"]);

    // Cap: a hostile endpoint cannot grow the set past 16.
    let big = JwksDocument { keys: (0..32).map(|i| jwk(&format!("k{i}"))).collect() };
    assert_eq!(super::merge_jwks(&existing, &big).keys.len(), 16);
}
