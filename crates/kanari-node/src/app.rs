// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Context, Result};
use kanari_core::{
    BlockchainEngine, decode_hex_exact, read_json_file, write_file_atomically,
    write_json_pretty_atomically,
};
use kanari_rpc_api::{CanonicalStateSnapshotResponse, CompareCanonicalStateSnapshotRequest};
use kanari_rpc_server::start_server_on_listener;
use kanari_types::gas_coin::GasModule;
use libp2p_core::Multiaddr;
use libp2p_identity::Keypair;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::time::sleep;
use zeroize::Zeroizing;

#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

use crate::NetworkMode;
use crate::config::NodeRuntimeConfig;
use crate::indexer::NodeIndexer;
use crate::p2p::{P2PEventHandler, P2PMessage, P2PNetwork};
use crate::peer_store::PeerStore;
use crate::sync::SyncManager;

pub fn default_data_dir() -> std::path::PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    std::path::PathBuf::from(home).join(".kanari").join("db").join("kanari-db")
}

/// One effective data directory for every node component (engine, P2P
/// identity, peer store, indexer, DAG WAL).
///
/// An explicit `--data-dir` wins; otherwise an embedding application's
/// `KANARI_STATE_DB` is authoritative; only then the CLI default.
pub fn resolve_data_dir(data_dir: Option<&std::path::Path>) -> std::path::PathBuf {
    data_dir
        .map(std::path::Path::to_path_buf)
        .or_else(|| std::env::var_os("KANARI_STATE_DB").map(std::path::PathBuf::from))
        .unwrap_or_else(default_data_dir)
}

fn env_write_guard() -> &'static Mutex<()> {
    static ENV_WRITE_GUARD: OnceLock<Mutex<()>> = OnceLock::new();
    ENV_WRITE_GUARD.get_or_init(|| Mutex::new(()))
}

fn path_to_env_value(path: &std::path::Path) -> Result<&str> {
    path.to_str().ok_or_else(|| anyhow::anyhow!("Invalid data directory path: {}", path.display()))
}

fn short_value(value: impl AsRef<str>) -> String {
    let value = value.as_ref();
    if value.len() <= 48 {
        value.to_string()
    } else {
        format!("{}...{}", &value[..24], &value[value.len() - 16..])
    }
}

fn divergence_snapshot_dump_dir() -> Option<PathBuf> {
    std::env::var("KANARI_DIVERGENCE_SNAPSHOT_DIR").ok().map(PathBuf::from)
}

fn divergence_reference_snapshot_path() -> Option<PathBuf> {
    std::env::var("KANARI_DIVERGENCE_REFERENCE_SNAPSHOT").ok().map(PathBuf::from)
}

fn sanitize_path_component(value: &str) -> String {
    value
        .chars()
        .map(|ch| match ch {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => ch,
            _ => '_',
        })
        .collect()
}

fn write_snapshot_dump(path: &Path, snapshot: &CanonicalStateSnapshotResponse) {
    if let Err(error) = write_json_pretty_atomically(path, snapshot) {
        tracing::warn!("Failed to write startup divergence snapshot {}: {}", path.display(), error);
    } else {
        tracing::info!("Wrote startup divergence snapshot to {}", path.display());
    }
}

fn emit_startup_divergence_diagnostics(engine: &Arc<BlockchainEngine>, local_peer_id: &str) {
    let snapshot = match engine.canonical_state_snapshot_response(None, None) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::error!(
                peer_id = local_peer_id,
                "Failed to read startup canonical state snapshot: {error:#}"
            );
            return;
        }
    };

    tracing::info!(
        height = snapshot.height,
        state_root = snapshot.state_root,
        entries = snapshot.entry_count,
        peer_id = local_peer_id,
        "Startup canonical state snapshot ready"
    );

    if let Some(reference_path) = divergence_reference_snapshot_path() {
        match read_json_file::<CanonicalStateSnapshotResponse>(&reference_path).ok() {
            Some(reference) => {
                let diff = match engine.compare_canonical_state_snapshot(
                    &CompareCanonicalStateSnapshotRequest { entries: reference.entries.clone() },
                ) {
                    Ok(diff) => diff,
                    Err(error) => {
                        tracing::error!(reference_file = %reference_path.display(), "Failed to compare startup canonical state snapshot: {error:#}");
                        return;
                    }
                };
                if let Some(first_divergence) = diff.first_divergence {
                    tracing::warn!(
                        reference_file = %reference_path.display(),
                        reference_height = reference.height,
                        reference_state_root = reference.state_root,
                        first_divergence,
                        "Startup divergence detected against reference snapshot"
                    );
                } else {
                    tracing::info!(
                        reference_file = %reference_path.display(),
                        reference_height = reference.height,
                        reference_state_root = reference.state_root,
                        "Startup snapshot matches reference"
                    );
                }
            }
            None => tracing::warn!(
                reference_file = %reference_path.display(),
                "Failed to load startup divergence reference snapshot"
            ),
        }
    }

    if let Some(dir) = divergence_snapshot_dump_dir() {
        let filename =
            format!("startup-h{}-{}.json", snapshot.height, sanitize_path_component(local_peer_id));
        write_snapshot_dump(&dir.join(filename), &snapshot);
    }
}

fn configure_engine_environment(
    data_dir: Option<&std::path::Path>,
    network: &NetworkMode,
) -> Result<()> {
    let _env_guard = env_write_guard().lock().unwrap_or_else(|e| e.into_inner());

    // Safety: this runs during CLI startup before the Tokio runtime is created
    // and before any background worker threads are spawned.
    unsafe {
        std::env::set_var("KANARI_NETWORK", network.as_str());
    }

    {
        // An explicit --data-dir is authoritative. Without it, an embedding
        // application may already have selected the chain database through
        // KANARI_STATE_DB; overwriting that with the CLI default would silently
        // start the node on a different (empty) database. Resolve the base
        // directory once and only fill in unset companion paths: the DAG WAL
        // must persist alongside the chain DB (an ephemeral WAL lets the node
        // re-sign rounds it already signed after a restart), and the Move VM
        // store must not split away from chain state.
        let dir = resolve_data_dir(data_dir);
        let dir_str = path_to_env_value(&dir)?;
        // Safety: guarded by the same startup-only contract described above.
        unsafe {
            std::env::set_var("KANARI_STATE_DB", dir_str);
            if data_dir.is_some() {
                std::env::set_var("KANARI_MOVE_VM_DB", dir_str);
                std::env::set_var("KANARI_DAG_WAL_DIR", dir_str);
            } else {
                if std::env::var_os("KANARI_MOVE_VM_DB").is_none() {
                    std::env::set_var("KANARI_MOVE_VM_DB", dir_str);
                }
                if std::env::var_os("KANARI_DAG_WAL_DIR").is_none() {
                    std::env::set_var("KANARI_DAG_WAL_DIR", dir_str);
                }
            }
        }
    }

    // zkLogin admission trust roots (fail-closed): without a configured
    // ceremony VK pin + provider allow-lists + pinned JWKS, every zkLogin
    // transaction is rejected at signature verification. See
    // `kanari_crypto::signatures::zk_authenticator::ZkLoginAdmissionPolicy`.
    match kanari_crypto::signatures::zk_authenticator::zklogin_admission_policy_from_env() {
        Ok(Some(policy)) => {
            kanari_crypto::signatures::zk_authenticator::install_zklogin_admission_policy(policy);
            tracing::info!("zkLogin admission policy installed from environment");
        }
        Ok(None) => {
            tracing::warn!(
                "KANARI_ZKLOGIN_* unset: zkLogin admission disabled, all zkLogin transactions will be rejected"
            );
        }
        Err(e) => {
            anyhow::bail!("Invalid zkLogin admission policy: {e}");
        }
    }

    Ok(())
}

pub fn create_engine(
    data_dir: &Option<std::path::PathBuf>,
    network: &NetworkMode,
) -> Result<BlockchainEngine> {
    create_engine_with_genesis(data_dir, network, None)
}

pub fn create_engine_required(
    data_dir: &std::path::Path,
    network: &NetworkMode,
) -> Result<BlockchainEngine> {
    configure_engine_environment(Some(data_dir), network)?;
    tracing::info!("Using required data directory: {}", data_dir.display());
    let engine = BlockchainEngine::new_dir_required(path_to_env_value(data_dir)?)?;
    install_authenticator_vk_pins(&engine)?;
    Ok(engine)
}

/// Load ceremony VK pins from the on-chain `AuthenticatorState` object
/// (authoritative source) into the installed zkLogin admission policy.
/// Runs once at startup after the engine (and its genesis state) exists;
/// pin rotation subsequently requires a node restart to take effect.
fn install_authenticator_vk_pins(engine: &BlockchainEngine) -> Result<()> {
    use kanari_crypto::signatures::zk_authenticator::{
        install_zklogin_admission_policy, zklogin_admission_policy,
    };
    let type_str = kanari_types::authenticator_state::AuthenticatorStateModule::state_type();
    let objs = engine.get_objects_by_type(&type_str)?;
    if objs.is_empty() {
        tracing::warn!(
            "no AuthenticatorState object found; zkLogin proof VK pins stay empty (proof bundles rejected)"
        );
        return Ok(());
    }
    anyhow::ensure!(
        objs.len() == 1,
        "expected exactly one AuthenticatorState object, found {}",
        objs.len()
    );
    let pins =
        kanari_types::authenticator_state::AuthenticatorStateModule::parse_vk_pins(&objs[0].data)
            .map_err(anyhow::Error::msg)?;
    match zklogin_admission_policy() {
        Some(mut policy) => {
            let count = pins.len();
            policy.vk_pins = pins;
            install_zklogin_admission_policy(policy);
            tracing::info!("installed {count} zkLogin VK pin(s) from authenticator state");
        }
        None if !pins.is_empty() => {
            tracing::warn!(
                "authenticator state has {} VK pin(s) but no zkLogin env policy is installed; \
                 admission stays disabled",
                pins.len()
            );
        }
        None => {}
    }
    Ok(())
}

pub fn create_engine_with_genesis(
    data_dir: &Option<std::path::PathBuf>,
    network: &NetworkMode,
    genesis_path: Option<&std::path::Path>,
) -> Result<BlockchainEngine> {
    configure_engine_environment(data_dir.as_deref(), network)?;
    let engine = if let Some(dir) = data_dir {
        tracing::info!("Using data directory: {}", dir.display());
        let dir_str = path_to_env_value(dir)?;
        BlockchainEngine::new_dir(dir_str)?
    } else {
        BlockchainEngine::new()?
    };

    if let Some(path) = genesis_path {
        let manifest = BlockchainEngine::read_genesis_manifest(path)?;
        engine.validate_genesis_manifest(&manifest, network.as_str())?;
        tracing::info!(path = %path.display(), "Genesis manifest validated");
        if manifest.genesis_timestamp_ms > 0
            && engine.pin_genesis_timestamp(manifest.genesis_timestamp_ms)
        {
            tracing::info!(
                genesis_timestamp_ms = manifest.genesis_timestamp_ms,
                "Pinned manifest genesis timestamp as epoch anchor"
            );
        }
    }

    install_authenticator_vk_pins(&engine)?;
    Ok(engine)
}

pub fn configure_consensus_signing_key(
    engine: &mut BlockchainEngine,
    private_key_path: &std::path::Path,
    public_keys_path: &std::path::Path,
) -> Result<()> {
    let key_file = Zeroizing::new(std::fs::read_to_string(private_key_path).map_err(|error| {
        anyhow::anyhow!(
            "Failed to read consensus private key file {}: {}",
            private_key_path.display(),
            error
        )
    })?);
    let trimmed = key_file.trim();
    let private_key_hex = if trimmed.starts_with('{') {
        let encrypted: kanari_crypto::EncryptedData =
            serde_json::from_str(trimmed).map_err(|error| {
                anyhow::anyhow!(
                    "Invalid encrypted consensus key file {}: {}",
                    private_key_path.display(),
                    error
                )
            })?;
        let password =
            Zeroizing::new(std::env::var("KANARI_CONSENSUS_KEY_PASSWORD").map_err(|_| {
                anyhow::anyhow!(
                    "KANARI_CONSENSUS_KEY_PASSWORD is required to decrypt {}",
                    private_key_path.display()
                )
            })?);
        kanari_crypto::decrypt_string_zeroizing(&encrypted, &password)
            .map_err(|error| anyhow::anyhow!("Failed to decrypt consensus key: {error}"))?
    } else {
        if BlockchainEngine::network_name().eq_ignore_ascii_case("mainnet") {
            anyhow::bail!(
                "Mainnet refuses plaintext consensus key file {}; encrypt it by setting KANARI_CONSENSUS_KEY_PASSWORD when running consensus-keygen",
                private_key_path.display()
            );
        }
        tracing::warn!(
            path = %private_key_path.display(),
            "Using a plaintext consensus key for a non-mainnet network"
        );
        Zeroizing::new(trimmed.to_string())
    };
    let mut private_key_bytes =
        decode_hex_exact("consensus private key seed", &private_key_hex, 32)?;
    let private_key_arr: [u8; 32] = private_key_bytes
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("Invalid consensus private key seed length"))?;
    zeroize::Zeroize::zeroize(&mut private_key_bytes);
    let private_key = Zeroizing::new(private_key_arr);
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&private_key);

    let public_key_hex_by_authority: BTreeMap<String, String> = read_json_file(public_keys_path)
        .with_context(|| {
            format!("Invalid consensus public keys JSON {}", public_keys_path.display())
        })?;

    let mut public_keys = BTreeMap::new();
    for (authority, key_hex) in public_key_hex_by_authority {
        public_keys.insert(authority, decode_hex_exact("consensus public key", &key_hex, 32)?);
    }
    // One signing key must never count as two authorities: quorum would then
    // be reachable by a single compromised key.
    {
        let mut seen: BTreeMap<Vec<u8>, String> = BTreeMap::new();
        for (authority, key) in &public_keys {
            if let Some(other) = seen.insert(key.clone(), authority.clone()) {
                anyhow::bail!(
                    "Consensus public key for authority {authority} is also used by authority {other}"
                );
            }
        }
    }

    engine.set_consensus_signing_key(signing_key, public_keys)?;

    // Optional epoch committee schedule: JSON list of
    // {"epoch":N,"authorities":[...],"public_keys":{authority:hex32}}.
    // Identities/public keys only — signing secrets stay with each
    // authority. Unset = the configured roster serves every epoch.
    if let Ok(schedule_path) = std::env::var("KANARI_EPOCH_COMMITTEES_PATH") {
        let raw: serde_json::Value = read_json_file(std::path::Path::new(&schedule_path))
            .with_context(|| format!("Invalid epoch committees JSON {}", schedule_path))?;
        let entries = raw.as_array().context("epoch committees file must be a JSON list")?;
        let mut schedule = Vec::with_capacity(entries.len());
        for entry in entries {
            let epoch = entry
                .get("epoch")
                .and_then(|v| v.as_u64())
                .context("epoch committee entry missing numeric epoch")?;
            let authorities: Vec<String> = entry
                .get("authorities")
                .and_then(|v| v.as_array())
                .context("epoch committee entry missing authorities list")?
                .iter()
                .map(|a| a.as_str().map(str::to_string).context("authority id must be a string"))
                .collect::<Result<Vec<_>>>()?;
            let keys_obj = entry
                .get("public_keys")
                .and_then(|v| v.as_object())
                .context("epoch committee entry missing public_keys object")?;
            let mut committee_public_keys = BTreeMap::new();
            for (authority, key_hex) in keys_obj {
                let key_hex =
                    key_hex.as_str().context("committee public key must be a hex string")?;
                committee_public_keys.insert(
                    authority.clone(),
                    decode_hex_exact("committee public key", key_hex, 32)?,
                );
            }
            schedule.push(kanari_types::epoch_state::EpochCommittee {
                epoch,
                authorities,
                public_keys: committee_public_keys,
            });
        }
        engine.set_epoch_committees(schedule)?;
        tracing::info!("installed epoch committee schedule from {}", schedule_path);
    }

    Ok(())
}

fn log_shutdown() {
    tracing::info!("Shutdown signal received. Cleaning up and exiting...");
}

fn genesis_root_info(engine: &BlockchainEngine) -> (String, usize) {
    match engine.get_block(0) {
        Some(block) => {
            let size = block.hash.len() / 2;
            (block.hash, size)
        }
        None => ("unknown".to_string(), 0),
    }
}

fn node_secret_password() -> Option<Zeroizing<String>> {
    std::env::var("KANARI_NODE_IDENTITY_PASSWORD")
        .or_else(|_| std::env::var("KANARI_CONSENSUS_KEY_PASSWORD"))
        .ok()
        .filter(|password| !password.is_empty())
        .map(Zeroizing::new)
}

pub fn load_or_create_p2p_identity(data_dir: &std::path::Path, network: &str) -> Result<Keypair> {
    let path = data_dir.join("p2p-identity.key");
    let mainnet = network.eq_ignore_ascii_case("mainnet");

    if path.exists() {
        let stored = Zeroizing::new(std::fs::read(&path)?);
        let encoded = if stored.first() == Some(&b'{') {
            let encrypted: kanari_crypto::EncryptedData = serde_json::from_slice(&stored)
                .map_err(|error| anyhow::anyhow!("Invalid encrypted P2P identity: {error}"))?;
            let password = node_secret_password().ok_or_else(|| {
                anyhow::anyhow!(
                    "KANARI_NODE_IDENTITY_PASSWORD (or KANARI_CONSENSUS_KEY_PASSWORD) is required to decrypt {}",
                    path.display()
                )
            })?;
            kanari_crypto::decrypt_data_zeroizing(&encrypted, password.as_str())
                .map_err(|error| anyhow::anyhow!("Failed to decrypt P2P identity: {error}"))?
        } else {
            if mainnet {
                anyhow::bail!(
                    "Mainnet refuses plaintext P2P identity {}; remove it and set KANARI_NODE_IDENTITY_PASSWORD to generate an encrypted identity",
                    path.display()
                );
            }
            tracing::warn!(path = %path.display(), "Using plaintext P2P identity on a non-mainnet network");
            Zeroizing::new(stored.to_vec())
        };
        return Keypair::from_protobuf_encoding(&encoded)
            .map_err(|error| anyhow::anyhow!("Invalid P2P identity {}: {error}", path.display()));
    }

    let keypair = Keypair::generate_ed25519();
    let encoded = Zeroizing::new(
        keypair
            .to_protobuf_encoding()
            .map_err(|error| anyhow::anyhow!("Failed to encode P2P identity: {error}"))?,
    );
    let stored = match node_secret_password() {
        Some(password) => serde_json::to_vec_pretty(
            &kanari_crypto::encrypt_data(&encoded, password.as_str())
                .map_err(|error| anyhow::anyhow!("Failed to encrypt P2P identity: {error}"))?,
        )?,
        None if mainnet => anyhow::bail!(
            "Mainnet requires KANARI_NODE_IDENTITY_PASSWORD (or KANARI_CONSENSUS_KEY_PASSWORD) before generating its P2P identity"
        ),
        None => {
            tracing::warn!(path = %path.display(), "Writing plaintext P2P identity for a non-mainnet network");
            encoded.to_vec()
        }
    };
    write_file_atomically(&path, &stored)?;
    Ok(keypair)
}

fn queue_network_message(
    network_tx: &tokio::sync::mpsc::Sender<crate::p2p::QueuedP2PMessage>,
    msg: P2PMessage,
    failure_context: &str,
) -> bool {
    match network_tx.try_send(crate::p2p::QueuedP2PMessage::new(msg)) {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!("{}: {}", failure_context, e);
            false
        }
    }
}

fn serialize_and_queue_message<T: Serialize>(
    network_tx: &tokio::sync::mpsc::Sender<crate::p2p::QueuedP2PMessage>,
    value: &T,
    wrap: impl FnOnce(String) -> P2PMessage,
    serialize_context: &str,
    send_context: &str,
) -> Option<usize> {
    match serde_json::to_string(value) {
        Ok(payload) => {
            let payload_len = payload.len();
            queue_network_message(network_tx, wrap(payload), send_context);
            Some(payload_len)
        }
        Err(e) => {
            tracing::error!("{}: {}", serialize_context, e);
            None
        }
    }
}

fn detect_local_ip() -> Option<String> {
    std::net::UdpSocket::bind("0.0.0.0:0").ok().and_then(|socket| {
        if socket.connect("8.8.8.8:80").is_ok() {
            socket.local_addr().ok().map(|a| a.ip().to_string())
        } else {
            None
        }
    })
}

fn current_chain_height(engine: &Arc<BlockchainEngine>) -> u64 {
    engine.blockchain.read().unwrap_or_else(|e| e.into_inner()).height()
}

fn extract_failed_tx_hash(error_text: &str) -> Option<Vec<u8>> {
    let marker = "Execution failed for tx ";
    let start = error_text.find(marker)? + marker.len();
    let rest = &error_text[start..];
    let end = rest.find(' ')?;
    hex::decode(&rest[..end]).ok()
}

fn should_drop_invalid_pending_transaction(error_text: &str) -> bool {
    error_text.contains("cannot overlap with a mutable object input")
        || error_text.contains("Gas payment object")
        || error_text.contains("Insufficient native coin object balance for gas")
        || error_text.contains("does not exist")
        || error_text.contains("version mismatch")
        || error_text.contains("digest mismatch")
}

/// Union of two JWKS documents by `kid` (fetched keys first), capped
/// at 16 keys so a hostile/broken endpoint cannot grow the pin set
/// without bound. Overlap keeps yesterday's keys valid through a
/// provider rotation window.
fn merge_jwks(
    existing: &kanari_crypto::signatures::zklogin::JwksDocument,
    fetched: &kanari_crypto::signatures::zklogin::JwksDocument,
) -> kanari_crypto::signatures::zklogin::JwksDocument {
    use kanari_crypto::signatures::zklogin::JwksDocument;
    let mut keys = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Existing (pinned) keys win on a `kid` collision: a fetched key must
    // never silently replace a configured trust root.
    for k in existing.keys.iter().chain(fetched.keys.iter()) {
        let kid = k.kid.clone().unwrap_or_default();
        if !kid.is_empty() && !seen.insert(kid) {
            continue;
        }
        keys.push(k.clone());
        if keys.len() >= 16 {
            break;
        }
    }
    JwksDocument { keys }
}

/// One JWKS refresh: fetch the provider set (`KANARI_ZKLOGIN_JWKS_URL`,
/// default Google certs), union it with the pinned set, and reinstall
/// the admission policy only when a genuinely new `kid` appeared.
async fn refresh_zklogin_jwks_once() -> Result<()> {
    use kanari_crypto::signatures::zk_authenticator::{
        install_zklogin_admission_policy, zklogin_admission_policy,
    };
    let Some(mut policy) = zklogin_admission_policy() else {
        return Ok(());
    };
    let pinned = policy.pinned_jwks.clone().ok_or_else(|| anyhow::anyhow!("no pinned JWKS"))?;
    let url = std::env::var("KANARI_ZKLOGIN_JWKS_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://www.googleapis.com/oauth2/v3/certs".to_string());
    let client = reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?;
    let mut resp = client.get(&url).send().await?;
    anyhow::ensure!(resp.status().is_success(), "JWKS fetch HTTP {}", resp.status());
    // Stream with a hard cap instead of buffering the whole body first: a
    // hostile endpoint could otherwise make the node allocate without bound
    // before the size check ran.
    const MAX_JWKS_BYTES: usize = 256 * 1024;
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        anyhow::ensure!(
            bytes.len().saturating_add(chunk.len()) <= MAX_JWKS_BYTES,
            "JWKS response too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    let fetched: kanari_crypto::signatures::zklogin::JwksDocument =
        serde_json::from_slice(&bytes).context("fetched JWKS is not valid JSON")?;
    anyhow::ensure!(!fetched.keys.is_empty(), "fetched JWKS has no keys");
    let merged = merge_jwks(&pinned, &fetched);
    if merged.keys.len() == pinned.keys.len() {
        tracing::debug!("zkLogin JWKS refresh: no new provider keys");
        return Ok(());
    }
    tracing::info!(
        "zkLogin JWKS refreshed: {} -> {} keys (replay guard reset by policy reinstall)",
        pinned.keys.len(),
        merged.keys.len()
    );
    policy.pinned_jwks = Some(merged);
    install_zklogin_admission_policy(policy);
    Ok(())
}

/// Spawn the periodic JWKS refresher (12h). No-op when no admission
/// policy is installed (zkLogin disabled — nothing to refresh).
fn spawn_zklogin_jwks_refresh() {
    if kanari_crypto::signatures::zk_authenticator::zklogin_admission_policy().is_none() {
        return;
    }
    tokio::spawn(async move {
        loop {
            sleep(Duration::from_secs(12 * 3600)).await;
            if let Err(e) = refresh_zklogin_jwks_once().await {
                tracing::warn!("zkLogin JWKS refresh failed (keeping pinned set): {e:#}");
            }
        }
    });
}

pub async fn run_node(
    engine: Arc<BlockchainEngine>,
    network: String,
    p2p_port: u16,
    rpc_port: u16,
    rpc_host: String,
    data_dir: std::path::PathBuf,
    relay_server: bool,
    bootstrap_peers: Option<Vec<String>>,
    peer_authorities: BTreeMap<String, String>,
) -> Result<()> {
    engine.validate_runtime_health()?;
    let runtime_guards = engine.runtime_guard_config();
    let stats = engine.get_stats();

    let total_supply_str = GasModule::format_gas(stats.total_supply);

    let (genesis_root, size_bytes) = genesis_root_info(&engine);
    let genesis_addresses = engine.genesis_addresses();
    let dao_addr = genesis_addresses.dao().to_hex_literal();
    let dev_addr = genesis_addresses.dev().to_hex_literal();
    tracing::info!(
        network = %network,
        checkpoint = stats.height,
        txs = stats.total_transactions,
        owners = stats.total_owners,
        supply = %total_supply_str,
        "Kanari blockchain node starting"
    );
    tracing::info!(
        strict_persistence = runtime_guards.strict_persistence_required,
        strict_checkpoint_roots = runtime_guards.strict_checkpoint_roots,
        fail_fast_supply = runtime_guards.fail_fast_supply_enabled,
        "Runtime guards"
    );
    tracing::info!(
        root = %format!("0x{}", short_value(&genesis_root)),
        size_bytes,
        dao = %short_value(&dao_addr),
        sequencer = %short_value(&dev_addr),
        "System addresses"
    );

    // Backpressure prevents compressed-message queues from growing without bound.
    let p2p_channel_capacity = NodeRuntimeConfig::p2p_channel_capacity();
    let (p2p_msg_tx, mut p2p_msg_rx) =
        tokio::sync::mpsc::channel::<crate::p2p::AuthenticatedP2PMessage>(p2p_channel_capacity);
    let (network_tx, network_rx) =
        tokio::sync::mpsc::channel::<crate::p2p::QueuedP2PMessage>(p2p_channel_capacity);

    let keypair = load_or_create_p2p_identity(&data_dir, &network)?;
    let peer_id = keypair.public().to_peer_id().to_string();
    tracing::info!(peer_id = %short_value(&peer_id), "Node peer identity ready");
    emit_startup_divergence_diagnostics(&engine, &peer_id);
    spawn_zklogin_jwks_refresh();

    let node_indexer = match NodeIndexer::new(data_dir.clone()) {
        Ok(idx) => {
            tracing::info!("Blockchain indexer initialized successfully");
            Some(idx)
        }
        Err(e) => {
            tracing::warn!("Failed to initialize indexer: {}. Indexing will be disabled.", e);
            None
        }
    };

    let sync_manager = Arc::new(SyncManager::new(
        engine.clone(),
        network_tx.clone(),
        peer_id.clone(),
        node_indexer.as_ref().map(|idx| idx.indexer().clone()),
        peer_authorities,
    ));
    sync_manager.clone().start().await;

    if p2p_port > 0 {
        let peer_store_path = PeerStore::default_path(&data_dir.display().to_string());
        let mut peer_store = PeerStore::load(peer_store_path.clone()).unwrap_or_else(|e| {
            tracing::warn!("Failed to load peer store: {}, creating new one", e);
            PeerStore::new(peer_store_path)
        });
        peer_store.cleanup_old_peers(7 * 24 * 60 * 60);

        let mut p2p_network = P2PNetwork::new(keypair, p2p_port, relay_server)?;
        tracing::info!(p2p_port, "P2P network initialized");
        if relay_server {
            tracing::info!(
                "Relay server mode: ENABLED - This node will help relay traffic for NAT'd peers"
            );
        }

        if let Some(bootstrap_list) = bootstrap_peers {
            for bootstrap_addr in bootstrap_list {
                match bootstrap_addr.parse::<Multiaddr>() {
                    Ok(addr) => {
                        tracing::info!("Connecting to bootstrap peer: {}", addr);
                        if let Err(e) = p2p_network.swarm.dial(addr.clone()) {
                            tracing::warn!("Failed to dial bootstrap peer {}: {}", addr, e);
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Invalid bootstrap multiaddr {}: {}", bootstrap_addr, e);
                    }
                }
            }
        }

        let peer_store_arc = Arc::new(tokio::sync::Mutex::new(peer_store));
        let mut event_handler = P2PEventHandler::new(p2p_network, p2p_msg_tx)
            .with_outgoing(network_rx)
            .with_peer_store(peer_store_arc.clone());
        tokio::spawn(async move {
            event_handler.run().await;
        });

        let sync_for_messages = sync_manager.clone();
        tokio::spawn(async move {
            let max_concurrent_sync_messages = NodeRuntimeConfig::max_concurrent_sync_messages();
            let permits = Arc::new(tokio::sync::Semaphore::new(max_concurrent_sync_messages));
            while let Some(msg) = p2p_msg_rx.recv().await {
                let permit = match permits.clone().acquire_owned().await {
                    Ok(permit) => permit,
                    Err(_) => break,
                };
                let sync = sync_for_messages.clone();
                let task = tokio::spawn(async move {
                    let _permit = permit;
                    sync.handle_message(msg).await;
                });
                tokio::spawn(async move {
                    match task.await {
                        Ok(()) => {}
                        Err(e) if e.is_panic() => tracing::error!(
                            "[P2P] Sync message handler panicked; continuing: {}",
                            e
                        ),
                        Err(e) => tracing::error!(
                            "[P2P] Sync message handler task failed; continuing: {}",
                            e
                        ),
                    }
                });
            }
            tracing::warn!(
                "[P2P] Incoming P2P message receiver closed; network gossip will no longer reach sync manager"
            );
        });

        let sync_for_broadcast = sync_manager.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(500)).await;
            loop {
                sync_for_broadcast.broadcast_peer_info().await;
                sleep(Duration::from_secs(1)).await;
            }
        });
    } else {
        tracing::info!("P2P disabled; running in local-only mode");
    }

    let bind_addr = format!("{}:{}", rpc_host, rpc_port);
    let is_loopback_host = matches!(rpc_host.as_str(), "127.0.0.1" | "localhost" | "::1");
    let auth_configured =
        std::env::var("KANARI_RPC_AUTH_TOKEN").ok().is_some_and(|v| !v.trim().is_empty());
    if !is_loopback_host && !auth_configured {
        anyhow::bail!(
            "Refusing to bind RPC to non-loopback address without KANARI_RPC_AUTH_TOKEN; set KANARI_RPC_AUTH_TOKEN (gates privileged RPC endpoints; public reads/submits stay open)"
        );
    }

    let display_ip = if rpc_host == "0.0.0.0" {
        detect_local_ip().unwrap_or_else(|| "127.0.0.1".to_string())
    } else {
        rpc_host.clone()
    };
    tracing::info!(listen = %bind_addr, public_url = %format!("http://{}:{}", display_ip, rpc_port), "Starting JSON-RPC HTTP server");

    // Bind before spawning: an unbindable address must abort startup, not be
    // logged as "ready" while the server task quietly dies.
    let rpc_listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Failed to bind RPC address {bind_addr}"))?;
    let engine_for_rpc = engine.clone();
    let network_tx_for_rpc = network_tx.clone();
    tokio::spawn(async move {
        if let Err(e) = start_server_on_listener(rpc_listener, engine_for_rpc, move |signed_tx| {
            let payload = serde_json::to_string(&signed_tx)?;
            if let Err(error) = network_tx_for_rpc
                .try_send(crate::p2p::QueuedP2PMessage::new(P2PMessage::NewTransaction(payload)))
            {
                tracing::warn!(
                    error = %error,
                    "P2P transaction broadcast queue is full; transaction remains accepted locally"
                );
            }
            Ok(())
        })
        .await
        {
            tracing::error!("RPC server error: {}", e);
        }
    });

    sleep(Duration::from_millis(500)).await;
    let ready_stats = engine.get_stats();
    tracing::info!(
        listen = %bind_addr,
        public_url = %format!("http://{}:{}", display_ip, rpc_port),
        env = %network,
        checkpoint = ready_stats.height,
        pending = ready_stats.pending_transactions,
        "Kanari RPC service ready"
    );

    let mut last_stats_log = Instant::now() - Duration::from_secs(2);
    let mut last_pending_count = ready_stats.pending_transactions;
    let mut pending_gossip_ready_at: Option<Instant> = None;
    let mut last_dag_attempt = Instant::now() - Duration::from_secs(1);
    let mut last_dag_rebroadcast = Instant::now() - Duration::from_secs(1);
    let mut last_pending_cert_check = Instant::now() - Duration::from_secs(1);

    loop {
        let stats = engine.get_stats();
        if last_stats_log.elapsed() >= Duration::from_secs(2) {
            last_stats_log = Instant::now();
            tracing::info!(
                height = stats.height,
                txs = stats.total_transactions,
                pending = stats.pending_transactions,
                "Node status"
            );

            if let Some(ref node_idx) = node_indexer
                && stats.height > 0
                && stats.height.is_multiple_of(10)
            {
                match node_idx.get_stats() {
                    Ok(idx_stats) => tracing::info!("[INDEXER] {}", idx_stats),
                    Err(e) => tracing::warn!("[INDEXER] Failed to get stats: {}", e),
                }
            }
        }

        let mut did_work = false;
        let mut idle_delay = Duration::from_millis(50);

        if stats.pending_transactions > last_pending_count {
            pending_gossip_ready_at = Some(Instant::now() + Duration::from_millis(150));
        } else if stats.pending_transactions == 0 {
            pending_gossip_ready_at = None;
        }
        last_pending_count = stats.pending_transactions;

        let pending_gossip_ready = match pending_gossip_ready_at {
            Some(ready_at) => Instant::now() >= ready_at,
            None => true,
        };

        if stats.pending_transactions > 0 && !pending_gossip_ready {
            idle_delay = Duration::from_millis(10);
        }

        let dag_attempt_interval = if stats.pending_transactions > 0 && pending_gossip_ready {
            Duration::from_millis(100)
        } else {
            // Keep Mysticeti warm while idle without continuously signing,
            // serializing, and gossiping empty blocks. Pending work still
            // switches back to the low-latency cadence immediately.
            Duration::from_secs(2)
        };
        if last_pending_cert_check.elapsed() >= Duration::from_secs(1) {
            last_pending_cert_check = Instant::now();
            // Try to finalize pending quorum checkpoint if cert became complete.
            match engine.try_finalize_pending_quorum_checkpoint() {
                Ok(true) => {
                    did_work = true;
                    tracing::info!("Finalized pending checkpoint after quorum cert reached");
                }
                Ok(false) => {}
                Err(e) => tracing::debug!("Pending quorum checkpoint not finalized: {e:#}"),
            }
            // Re-announce pending checkpoint cert for aggregation.
            if let Ok(Some(pending)) = engine.load_pending_quorum_checkpoint() {
                let sync_data = kanari_core::CheckpointSyncData {
                    checkpoint: pending,
                    dag_vertices: Vec::new(),
                };
                let _ = serialize_and_queue_message(
                    &network_tx,
                    &sync_data,
                    P2PMessage::NewCheckpoint,
                    "Failed to serialize pending checkpoint cert for broadcast",
                    "Failed to queue pending checkpoint cert broadcast",
                );
            }
        }

        let should_produce_pending =
            pending_gossip_ready && last_dag_attempt.elapsed() >= dag_attempt_interval;

        if should_produce_pending {
            last_dag_attempt = Instant::now();
            match engine.produce_checkpoint() {
                Ok(block_info) => {
                    did_work = true;

                    if block_info.tx_count == 0 {
                        tracing::debug!("DAG idle vertex (round #{}) produced", block_info.round);
                    } else {
                        tracing::info!(
                            "DAG Vertex (Round #{}) produced: {} txs ({} executed, {} failed)",
                            block_info.round,
                            block_info.tx_count,
                            block_info.executed,
                            block_info.failed
                        );
                    }

                    if let Some(vertex) = block_info.vertex {
                        if let Some(vertex_len) = serialize_and_queue_message(
                            &network_tx,
                            &vertex,
                            P2PMessage::NewDagVertex,
                            "Failed to serialize DAG vertex for broadcast",
                            "Failed to queue DAG vertex broadcast",
                        ) {
                            if block_info.tx_count == 0 {
                                tracing::debug!(
                                    "Broadcasting idle DAG vertex {} (round {}, {} bytes)",
                                    block_info.vertex_id,
                                    block_info.round,
                                    vertex_len
                                );
                            } else {
                                tracing::info!(
                                    "Broadcasting DAG vertex {} (round {}) to network ({} bytes)",
                                    block_info.vertex_id,
                                    block_info.round,
                                    vertex_len
                                );
                            }
                        }
                    } else {
                        tracing::warn!("No vertex in block_info to broadcast");
                    }

                    if let Some(ref node_idx) = node_indexer {
                        let current_height = current_chain_height(&engine);
                        if let Some(full_block_data) = engine.get_full_block(current_height) {
                            match BlockchainEngine::try_block_from_full_data(&full_block_data) {
                                Ok(block) => match node_idx.index_block(&block) {
                                    Ok(_) => {
                                        if current_height.is_multiple_of(100) {
                                            tracing::info!(
                                                "[INDEXER] Indexed locally produced block #{}",
                                                current_height
                                            );
                                        }
                                    }
                                    Err(e) => {
                                        tracing::error!(
                                            "[INDEXER] Failed to index locally produced block #{}: {}",
                                            current_height,
                                            e
                                        );
                                    }
                                },
                                Err(e) => {
                                    tracing::error!(
                                        "[INDEXER] Failed to materialize locally produced block #{}: {}",
                                        current_height,
                                        e
                                    );
                                }
                            }
                        }
                    }

                    if block_info.checkpoint.is_some() {
                        let current_height = current_chain_height(&engine);
                        match engine.get_checkpoint_sync(current_height) {
                            Ok(Some(checkpoint_sync)) => {
                                serialize_and_queue_message(
                                    &network_tx,
                                    &checkpoint_sync,
                                    P2PMessage::NewCheckpoint,
                                    "Failed to serialize checkpoint for broadcast",
                                    "Failed to queue checkpoint broadcast",
                                );
                            }
                            Ok(None) => tracing::warn!(
                                checkpoint = current_height,
                                "Produced checkpoint is missing from the local checkpoint index; not broadcasting"
                            ),
                            Err(error) => tracing::error!(
                                checkpoint = current_height,
                                error = %error,
                                "Failed to prepare locally produced checkpoint for broadcast"
                            ),
                        }
                    }
                }
                Err(e) => {
                    let error_text = format!("{:#}", e);
                    if error_text.contains("DAG_WAITING")
                        || error_text.contains("SYNC_WAITING")
                        || error_text.contains("Not enough parents for quorum")
                    {
                        tracing::debug!("Checkpoint production waiting: {}", error_text);
                        if stats.pending_transactions > 0 {
                            idle_delay = Duration::from_millis(50);
                        }
                        if last_dag_rebroadcast.elapsed() >= Duration::from_secs(1) {
                            last_dag_rebroadcast = Instant::now();
                            sync_manager
                                .broadcast_latest_dag_vertices(4, "while waiting for quorum")
                                .await;
                            sync_manager.request_dag_vertices_for_quorum().await;
                        }
                    } else if should_drop_invalid_pending_transaction(&error_text) {
                        let failed_hash = extract_failed_tx_hash(&error_text).or_else(|| {
                            // Older/nested error wrappers may omit the tx hash. The
                            // producer executes the conflict-free snapshot in canonical
                            // order, so its first transaction is the one that failed.
                            engine
                                .pending_conflict_free_transactions_snapshot()
                                .first()
                                .map(|tx| tx.transaction_hash().to_vec())
                        });
                        if let Some(tx_hash) = failed_hash {
                            let removed = engine.remove_pending_transactions_by_hashes(
                                std::slice::from_ref(&tx_hash),
                            );
                            if !removed.is_empty() {
                                for tx in &removed {
                                    tracing::warn!(
                                        tx_hash = %hex::encode(tx.signed_tx.transaction_hash()),
                                        sender = %tx.signed_tx.transaction.sender_address(),
                                        "Dropped invalid pending transaction after deterministic execution failure"
                                    );
                                }
                                tracing::info!(
                                    "Released object/gas reservations for invalid pending transaction"
                                );
                                idle_delay = Duration::from_millis(10);
                            } else {
                                tracing::error!("Checkpoint production failed: {:#}", e);
                            }
                        } else {
                            tracing::error!("Checkpoint production failed: {:#}", e);
                        }
                    } else if !error_text.contains("DAG not ready") {
                        tracing::error!("Checkpoint production failed: {:#}", e);
                    }
                }
            }
        }

        if !did_work {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    log_shutdown();
                    break;
                }
                _ = sleep(idle_delay) => {}
            }
        } else if tokio::time::timeout(Duration::from_millis(1), tokio::signal::ctrl_c())
            .await
            .is_ok()
        {
            log_shutdown();
            break;
        }
    }

    tracing::info!("Node shutdown complete.");
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/app_tests.rs"]
mod security_tests;
