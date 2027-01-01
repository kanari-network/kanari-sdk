// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;

// Main entry point for Kanari blockchain node
use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use kanari_core::{decode_hex_exact, write_bcs_atomically, write_file_atomically};
use kanari_crypto::keys::{CurveType, LAZA_KEY_PREFIX, generate_keypair};
use kanari_types::encoding::normalize_0x_prefixed_id;
use kanari_types::error::{KanariError, KanariUnwrapExt};
use libp2p_core::PeerId;
use tracing::info;
use zeroize::Zeroizing;

mod app;
mod config;
mod indexer;
mod otel;
mod p2p;
mod peer_store;
mod sync;
mod validator_backup;
use app::{
    RunNodeConfig, configure_consensus_signing_key, configure_fullnode_public_keys,
    consensus_key_password, create_engine, create_engine_required, create_engine_with_genesis,
    load_or_create_p2p_identity, resolve_data_dir, run_node,
};
use validator_backup::{export_validator_backup, import_validator_backup};

/// Loopback endpoint for the single-node `Local` command.
const LOCAL_RPC_HOST: &str = "127.0.0.1";
const LOCAL_RPC_PORT: u16 = 6767;

fn write_cli_line(args: std::fmt::Arguments<'_>) -> Result<()> {
    use std::io::Write;

    writeln!(std::io::stdout(), "{args}")?;
    Ok(())
}

#[derive(Clone, Debug, ValueEnum)]
pub(crate) enum NetworkMode {
    Mainnet,
    Testnet,
    Devnet,
}

impl NetworkMode {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Mainnet => "mainnet",
            Self::Testnet => "testnet",
            Self::Devnet => "devnet",
        }
    }
}

fn print_boot_banner(
    node_label: &str,
    network: &NetworkMode,
    p2p_port: u16,
    rpc_port: u16,
    rpc_host: &str,
    data_dir: &std::path::Path,
) {
    info!(
        node = node_label,
        network = network.as_str(),
        p2p_port,
        rpc_port,
        rpc_host,
        data_dir = %data_dir.display(),
        "Starting Kanari node"
    );
    info!("Initializing Kanari engine and Move runtime");
}

/// Kanari node command-line interface
#[derive(Parser)]
#[command(name = "kanari-node", about = "Kanari run server")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Commands {
    /// start the node
    Start {
        /// Network mode for runtime and production safety defaults
        #[arg(long, value_enum, default_value = "testnet")]
        network: NetworkMode,
        /// P2P listen port
        #[arg(long, default_value = "19000")]
        p2p_port: u16,
        /// RPC listen port
        #[arg(long, default_value = "19001")]
        rpc_port: u16,
        /// RPC listen host/IP (use 0.0.0.0 to bind all interfaces)
        #[arg(long, default_value = "0.0.0.0")]
        rpc_host: String,
        /// Data directory for blockchain and state storage
        #[arg(long)]
        data_dir: Option<std::path::PathBuf>,
        /// Run as relay server to help other nodes behind NAT
        #[arg(long, default_value = "false")]
        relay_server: bool,
        /// Authority ID for DAG consensus (e.g. 0x1)
        #[arg(long)]
        authority_id: Option<String>,
        /// List of authority IDs for DAG consensus (comma-separated)
        #[arg(long, value_delimiter = ',')]
        authorities: Option<Vec<String>>,
        /// File with authority IDs: JSON array or comma/whitespace/newline separated
        #[arg(long, conflicts_with = "authorities")]
        authorities_file: Option<std::path::PathBuf>,
        /// Fullnode mode: no local DAG and no consensus signing key; the node
        /// only pulls quorum-certified checkpoints from discovered peers
        /// over the P2P sync protocol and serves reads.
        #[arg(long, default_value = "false")]
        fullnode: bool,
        /// File containing an encrypted (recommended) or development-only plaintext consensus key (validator mode only)
        #[arg(long)]
        consensus_private_key_file: Option<std::path::PathBuf>,
        /// JSON file mapping authority IDs to Ed25519 consensus public keys as hex
        #[arg(long)]
        consensus_public_keys: std::path::PathBuf,
        /// Trusted libp2p peer ID to validator authority ID mapping (PEER_ID=AUTHORITY_ID)
        #[arg(long, value_name = "PEER_ID=AUTHORITY_ID", value_delimiter = ',')]
        peer_authority: Option<Vec<String>>,
        /// JSON file mapping libp2p peer IDs to validator authority IDs
        #[arg(long, value_name = "PATH")]
        peer_authority_file: Option<std::path::PathBuf>,
        /// Bootstrap peer multiaddr to connect to (can be specified multiple times)
        #[arg(long, value_name = "MULTIADDR")]
        bootstrap: Option<Vec<String>>,
        /// Genesis manifest shared by the network; validated before startup
        #[arg(long)]
        genesis: Option<std::path::PathBuf>,
        /// YAML node configuration (see NodeConfigFile); explicitly set env vars take precedence
        #[arg(long)]
        config: Option<std::path::PathBuf>,
    },
    /// Print the libp2p peer ID for a node data directory (used to build peer-authority maps)
    P2pPeerId {
        #[arg(long, value_enum, default_value = "testnet")]
        network: NetworkMode,
        #[arg(long)]
        data_dir: Option<std::path::PathBuf>,
    },
    /// Export the deterministic genesis identity for other nodes
    GenesisExport {
        #[arg(long, value_enum, default_value = "testnet")]
        network: NetworkMode,
        /// Existing node data directory to read the authoritative genesis from
        #[arg(long)]
        data_dir: Option<std::path::PathBuf>,
        #[arg(long)]
        output: std::path::PathBuf,
    },
    /// Export a committed state snapshot for a new node
    SnapshotExport {
        #[arg(long, value_enum, default_value = "testnet")]
        network: NetworkMode,
        #[arg(long)]
        data_dir: std::path::PathBuf,
        #[arg(long)]
        output: std::path::PathBuf,
    },
    /// Import and verify a committed state snapshot into an empty data dir
    SnapshotImport {
        #[arg(long, value_enum, default_value = "testnet")]
        network: NetworkMode,
        #[arg(long)]
        snapshot: std::path::PathBuf,
        #[arg(long)]
        data_dir: std::path::PathBuf,
        /// Checkpoint hash obtained from a trusted channel (required outside devnet)
        #[arg(long)]
        expected_checkpoint_hash: Option<String>,
    },
    /// Export encrypted full-validator recovery data (state, WAL, identity, keys, and genesis)
    ValidatorBackupExport {
        #[arg(long, value_enum, default_value = "testnet")]
        network: NetworkMode,
        #[arg(long)]
        data_dir: std::path::PathBuf,
        #[arg(long)]
        consensus_private_key_file: std::path::PathBuf,
        #[arg(long)]
        consensus_public_keys: std::path::PathBuf,
        #[arg(long)]
        genesis: std::path::PathBuf,
        #[arg(long)]
        output: std::path::PathBuf,
    },
    /// Restore an encrypted full-validator backup into empty directories
    ValidatorBackupImport {
        #[arg(long, value_enum, default_value = "testnet")]
        network: NetworkMode,
        #[arg(long)]
        backup: std::path::PathBuf,
        #[arg(long)]
        data_dir: std::path::PathBuf,
        /// Empty directory receiving consensus keys and genesis
        #[arg(long)]
        recovery_dir: std::path::PathBuf,
    },
    /// Run a local-only node
    Local,
    /// Generate Ed25519 consensus keys for local multi-node setup
    ConsensusKeygen {
        /// Number of authorities/nodes to generate
        #[arg(long)]
        node_count: usize,
        /// Output directory for node private seeds and public key map
        #[arg(long)]
        output_dir: std::path::PathBuf,
        /// Overwrite existing key files
        #[arg(long, default_value = "false")]
        force: bool,
    },
    /// Encrypt an existing 32-byte consensus seed without changing the authority key
    ConsensusKeyEncrypt {
        #[arg(long)]
        input: std::path::PathBuf,
        #[arg(long)]
        output: std::path::PathBuf,
        #[arg(long, default_value = "false")]
        force: bool,
    },
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread().enable_all().build()?)
}

/// Parse an authorities file: ids separated by commas/whitespace/newlines.
///
/// Duplicates are removed (a duplicated authority would inflate the committee
/// and skew quorum math), and an empty result is an error.
fn parse_authorities_text(text: &str) -> Result<Vec<String>> {
    let trimmed = text.trim();
    // `#` starts a comment to end-of-line, so operator files can annotate
    // which authority belongs to which node.
    let uncommented = trimmed
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    let ids: Vec<String> = uncommented
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    let ids: Vec<String> = ids.into_iter().filter(|id| seen.insert(id.clone())).collect();
    anyhow::ensure!(!ids.is_empty(), "Authorities list is empty");
    Ok(ids)
}

/// Normalize authority ids (`0x` prefix) and drop duplicates: a repeated
/// authority would inflate the committee and skew quorum math.
fn normalize_authorities(authorities: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    authorities
        .into_iter()
        .map(|id| normalize_0x_prefixed_id(&id))
        .filter(|id| seen.insert(id.clone()))
        .collect()
}

fn validate_start_authority_config(
    authority_id: &Option<String>,
    authorities: &Option<Vec<String>>,
) -> Result<()> {
    let Some(authorities) = authorities.as_ref() else {
        anyhow::bail!(
            "kanari-node start requires --authorities (or --authorities-file) for \
             deterministic multi-node DAG startup; use the Local command for local-only mode"
        );
    };
    anyhow::ensure!(
        !authorities.is_empty(),
        "DAG multi-node start requires a non-empty --authorities list"
    );
    let authority_id = authority_id.as_ref().context(
        "kanari-node start requires --authority-id for deterministic multi-node DAG startup",
    )?;
    let normalized_id = normalize_0x_prefixed_id(authority_id);
    anyhow::ensure!(
        authorities.iter().any(|authority| authority == &normalized_id),
        "authority id {authority_id} is not in the authorities list"
    );
    // Single-authority DAG startup is refused unconditionally: one authority
    // can equivocate undetectably, so a networked node must run a
    // quorum-backed authority set. The Local command remains the local-only
    // single-validator path and is unaffected.
    anyhow::ensure!(
        authorities.len() > 1,
        "single-authority DAG startup is not supported: configure multiple \
         authorities, or use the Local command for local-only mode"
    );
    Ok(())
}

fn insert_peer_authority(
    map: &mut BTreeMap<String, String>,
    peer_id: &str,
    authority: &str,
    authorities: &[String],
) -> Result<()> {
    let peer_id = peer_id.trim();
    let canonical_peer_id = peer_id
        .parse::<PeerId>()
        .map_err(|error| anyhow::anyhow!("Invalid libp2p peer ID {peer_id:?}: {error}"))?
        .to_string();
    let authority = normalize_0x_prefixed_id(authority.trim());
    if !authorities.iter().any(|known| known == &authority) {
        anyhow::bail!("Peer authority {authority} is not in the configured --authorities list");
    }
    if map.contains_key(&canonical_peer_id) {
        anyhow::bail!("Duplicate peer authority mapping for {canonical_peer_id}");
    }
    if map.values().any(|known| known == &authority) {
        anyhow::bail!("Authority {authority} is mapped from more than one peer ID");
    }
    map.insert(canonical_peer_id, authority);
    Ok(())
}

fn load_peer_authority_map(
    entries: Option<&Vec<String>>,
    file: Option<&std::path::Path>,
    authorities: &[String],
) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();

    if let Some(path) = file {
        // One `PEER_ID=AUTHORITY_ID` mapping per line (same syntax as the
        // `--peer-authority` CLI entries); blank lines and `#` comments are
        // ignored.
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read peer authority file {}", path.display()))?;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or_default().trim();
            if line.is_empty() {
                continue;
            }
            let (peer_id, authority) = line.split_once('=').ok_or_else(|| {
                anyhow::anyhow!(
                    "Invalid peer authority line {line:?} in {}; expected PEER_ID=AUTHORITY_ID",
                    path.display()
                )
            })?;
            insert_peer_authority(&mut map, peer_id, authority, authorities)
                .with_context(|| format!("Invalid peer authority entry in {}", path.display()))?;
        }
    }

    if let Some(entries) = entries {
        for entry in entries {
            let (peer_id, authority) = entry.split_once('=').ok_or_else(|| {
                anyhow::anyhow!("Invalid --peer-authority {entry:?}; expected PEER_ID=AUTHORITY_ID")
            })?;
            insert_peer_authority(&mut map, peer_id, authority, authorities)
                .with_context(|| format!("Invalid --peer-authority entry {entry:?}"))?;
        }
    }

    if !map.is_empty() {
        info!(
            mappings = map.len(),
            "Trusted peer-to-authority mappings loaded for admission gating"
        );
    }
    Ok(map)
}

fn require_peer_authority_map(map: &BTreeMap<String, String>) -> Result<()> {
    if map.is_empty() {
        anyhow::bail!(
            "--peer-authority or --peer-authority-file is required for validator start; \
             the catch-up admission gate cannot be disabled"
        );
    }
    Ok(())
}

fn p2p_peer_id_for_data_dir(
    data_dir: &Option<std::path::PathBuf>,
    network: &NetworkMode,
) -> Result<String> {
    let path = resolve_data_dir(data_dir.as_deref());
    let keypair = load_or_create_p2p_identity(&path, network.as_str())?;
    Ok(keypair.public().to_peer_id().to_string())
}

fn write_consensus_key_files(
    node_count: usize,
    output_dir: &std::path::Path,
    force: bool,
) -> Result<()> {
    if node_count == 0 {
        anyhow::bail!("--node-count must be at least 1");
    }

    let public_keys_path = output_dir.join("consensus-public-keys.bcs");
    if public_keys_path.exists() && !force {
        anyhow::bail!(
            "{} already exists; pass --force to overwrite consensus keys",
            public_keys_path.display()
        );
    }

    let mut public_keys = BTreeMap::new();
    for node_id in 1..=node_count {
        let keypair = generate_keypair(CurveType::Ed25519)
            .map_err(|e| KanariError::operation_failed("Failed to generate consensus key", e))?;
        let private_seed = Zeroizing::new(
            keypair
                .private_key
                .strip_prefix(LAZA_KEY_PREFIX)
                .require("Generated private key has unexpected format")?
                .to_string(),
        );
        let authority = format!("0x{}", node_id);
        let private_key_path =
            output_dir.join(format!("node{}-consensus-private-key.key", node_id));
        if private_key_path.exists() && !force {
            anyhow::bail!(
                "{} already exists; pass --force to overwrite consensus keys",
                private_key_path.display()
            );
        }

        let key_file: Vec<u8> = match consensus_key_password() {
            Some(password) => {
                let password = Zeroizing::new(password);
                let encrypted = kanari_crypto::encrypt_string(&private_seed, &password)
                    .map_err(|error| anyhow::anyhow!("Failed to encrypt consensus key: {error}"))?;
                bcs::to_bytes(&encrypted)?
            }
            _ => {
                tracing::warn!(
                    path = %private_key_path.display(),
                    "Writing a plaintext development consensus key; set KANARI_CONSENSUS_KEY_PASSWORD or KANARI_CONSENSUS_KEY_PASSWORD_FILE to encrypt it"
                );
                private_seed.as_bytes().to_vec()
            }
        };
        write_file_atomically(&private_key_path, &key_file)?;
        public_keys.insert(authority, keypair.public_key);
    }

    write_bcs_atomically(&public_keys_path, &public_keys)?;

    tracing::info!("Generated {} consensus key(s) in {}", node_count, output_dir.display());
    Ok(())
}

fn encrypt_existing_consensus_key(
    input: &std::path::Path,
    output: &std::path::Path,
    force: bool,
) -> Result<()> {
    if output.exists() && !force {
        anyhow::bail!("{} already exists; pass --force to overwrite it", output.display());
    }
    let private_seed = Zeroizing::new(std::fs::read_to_string(input)?);
    let private_seed = Zeroizing::new(private_seed.trim().to_string());
    let _decoded =
        Zeroizing::new(decode_hex_exact("consensus private key seed", &private_seed, 32)?);
    let password = Zeroizing::new(consensus_key_password().ok_or_else(|| {
        anyhow::anyhow!(
            "KANARI_CONSENSUS_KEY_PASSWORD (or KANARI_CONSENSUS_KEY_PASSWORD_FILE) is required to encrypt a consensus key"
        )
    })?);
    if password.len() < 12 {
        anyhow::bail!("consensus key password must contain at least 12 characters");
    }
    let encrypted = kanari_crypto::encrypt_string(&private_seed, &password)
        .map_err(|error| anyhow::anyhow!("Failed to encrypt consensus key: {error}"))?;
    write_bcs_atomically(output, &encrypted)?;
    Ok(())
}

fn main() -> Result<()> {
    // Initialize tracing subscriber first so all commands have log output
    tracing_subscriber::fmt().with_ansi(true).with_level(true).with_target(true).compact().init();
    if let Err(error) = otel::init_otel("kanari-node") {
        eprintln!("OpenTelemetry initialization failed: {error:#}");
    }
    let cli = Cli::parse();

    match cli.command {
        Commands::ConsensusKeygen { node_count, output_dir, force } => {
            write_consensus_key_files(node_count, &output_dir, force)
        }
        Commands::ConsensusKeyEncrypt { input, output, force } => {
            encrypt_existing_consensus_key(&input, &output, force)?;
            write_cli_line(format_args!("Encrypted consensus key written to {}", output.display()))
        }
        Commands::Start {
            network,
            p2p_port,
            rpc_port,
            rpc_host,
            data_dir,
            relay_server,
            authority_id,
            authorities,
            authorities_file,
            fullnode,
            consensus_private_key_file,
            consensus_public_keys,
            peer_authority,
            peer_authority_file,
            bootstrap,
            genesis,
            config,
        } => {
            // Initialize the global metrics registry WITH const labels before
            // anything registers into it, then add process/build-info series
            // (rendered by the RPC /metrics endpoint; uptime refreshes on render).
            let standard_labels = metrics::StandardLabels::new(
                std::env::var("KANARI_WORKSPACE").unwrap_or_else(|_| "kanari".to_string()),
                network.as_str().to_string(),
                authority_id.clone().unwrap_or_default(),
                env!("CARGO_PKG_VERSION").to_string(),
            );
            if let Err(error) = metrics::init_global_with_const_labels(standard_labels.to_map()) {
                tracing::warn!(error = %error, "global metrics already initialized; keeping existing labels");
            }
            let _process_metrics = metrics::register_process_metrics();
            if let Err(error) = metrics::register_build_info(
                env!("CARGO_PKG_VERSION"),
                option_env!("KANARI_GIT_SHA").unwrap_or("unknown"),
            ) {
                tracing::warn!(error = %error, "failed to register build info metric");
            }

            if let Some(path) = &config {
                let node_config = config::NodeConfigFile::load(path)?;
                node_config.apply();
                info!(path = %path.display(), "Applied node YAML configuration");
            }
            // `--authorities-file` is the ergonomic form for large committees
            // (e.g. 16 authorities): one file instead of a long CLI string.
            let authorities = match authorities_file {
                Some(path) => Some(parse_authorities_text(
                    &std::fs::read_to_string(&path).map_err(|error| {
                        anyhow::anyhow!(
                            "Failed to read authorities file {}: {error}",
                            path.display()
                        )
                    })?,
                )?),
                None => authorities,
            }
            .map(normalize_authorities);
            if fullnode {
                anyhow::ensure!(
                    authority_id.is_none() && consensus_private_key_file.is_none(),
                    "--fullnode takes neither --authority-id nor --consensus-private-key-file: \
                     a fullnode has no consensus identity and never signs"
                );
                anyhow::ensure!(
                    authorities.as_ref().is_some_and(|a| !a.is_empty()),
                    "--fullnode requires --authorities (or --authorities-file) for quorum verification"
                );
            } else {
                validate_start_authority_config(&authority_id, &authorities)?;
                anyhow::ensure!(
                    consensus_private_key_file.is_some(),
                    "validator start requires --consensus-private-key-file"
                );
            }
            let data_dir_path = resolve_data_dir(data_dir.as_deref());
            let node_label = authority_id
                .as_deref()
                .map(|id| format!("Kanari Node {}", id))
                .unwrap_or_else(|| "Kanari Node".to_string());
            print_boot_banner(&node_label, &network, p2p_port, rpc_port, &rpc_host, &data_dir_path);
            let mut engine = create_engine_with_genesis(&data_dir, &network, genesis.as_deref())?;
            info!("Engine initialized. Configuring authority and consensus keys");

            let auths = authorities.invariant("validated authorities must exist");
            let peer_authorities = load_peer_authority_map(
                peer_authority.as_ref(),
                peer_authority_file.as_deref(),
                &auths,
            )?;
            if fullnode {
                // No signing key, no local DAG: public keys only, so pulled
                // checkpoints can be quorum-verified. The nominal local
                // authority id is never used to sign or produce anything.
                engine.set_authorities(auths[0].clone(), auths);
                configure_fullnode_public_keys(&mut engine, &consensus_public_keys)?;
                tracing::info!("Fullnode mode: local DAG disabled, pull-sync only");
            } else {
                require_peer_authority_map(&peer_authorities)?;
                let id = authority_id.invariant("validated authority_id must exist");
                tracing::info!("Configuring Authority ID: {} with {} authorities", id, auths.len());
                engine.set_authorities(id, auths);
                configure_consensus_signing_key(
                    &mut engine,
                    consensus_private_key_file
                        .as_deref()
                        .invariant("validated consensus_private_key_file must exist"),
                    &consensus_public_keys,
                )?;
            }
            info!("Consensus keys configured. Entering node runtime");

            runtime()?.block_on(run_node(
                std::sync::Arc::new(engine),
                RunNodeConfig {
                    network: network.as_str().to_string(),
                    p2p_port,
                    rpc_port,
                    rpc_host,
                    data_dir: data_dir_path,
                    relay_server,
                    bootstrap_peers: bootstrap,
                    peer_authorities,
                    fullnode,
                },
            ))
        }
        Commands::P2pPeerId { network, data_dir } => {
            let peer_id = p2p_peer_id_for_data_dir(&data_dir, &network)?;
            write_cli_line(format_args!("{peer_id}"))
        }
        Commands::GenesisExport { network, data_dir, output } => {
            let engine = create_engine(&data_dir, &network)?;
            engine.write_genesis_manifest(&output, network.as_str())?;
            write_cli_line(format_args!("Genesis manifest written to {}", output.display()))
        }
        Commands::SnapshotExport { network, data_dir, output } => {
            let engine = create_engine_required(&data_dir, &network)?;
            let snapshot = engine.export_state_snapshot(&output, network.as_str())?;
            write_cli_line(format_args!(
                "Snapshot written to {} at height {} (state root {})",
                output.display(),
                snapshot.checkpoint_height,
                snapshot.state_root
            ))
        }
        Commands::SnapshotImport { network, snapshot, data_dir, expected_checkpoint_hash } => {
            let imported = match expected_checkpoint_hash.as_deref() {
                Some(expected) => kanari_core::BlockchainEngine::import_state_snapshot(
                    &snapshot,
                    &data_dir,
                    network.as_str(),
                    expected,
                )?,
                None if matches!(&network, NetworkMode::Devnet) => {
                    tracing::warn!(
                        "Importing devnet snapshot without an externally pinned checkpoint hash"
                    );
                    kanari_core::BlockchainEngine::import_trusted_state_snapshot(
                        &snapshot,
                        &data_dir,
                        network.as_str(),
                    )?
                }
                None => anyhow::bail!(
                    "--expected-checkpoint-hash is required for testnet/mainnet snapshot import"
                ),
            };
            write_cli_line(format_args!(
                "Snapshot imported into {} at height {} (state root {})",
                data_dir.display(),
                imported.checkpoint_height,
                imported.state_root
            ))
        }
        Commands::ValidatorBackupExport {
            network,
            data_dir,
            consensus_private_key_file,
            consensus_public_keys,
            genesis,
            output,
        } => {
            let engine = create_engine_required(&data_dir, &network)?;
            drop(load_or_create_p2p_identity(&data_dir, network.as_str())?);
            let summary = export_validator_backup(
                &engine,
                network.as_str(),
                &data_dir,
                &consensus_private_key_file,
                &consensus_public_keys,
                &genesis,
                &output,
            )?;
            write_cli_line(format_args!(
                "Encrypted validator backup written to {} at height {} (state root {}, {} recovery files)",
                output.display(),
                summary.checkpoint_height,
                summary.state_root,
                summary.included_files
            ))
        }
        Commands::ValidatorBackupImport { network, backup, data_dir, recovery_dir } => {
            let summary =
                import_validator_backup(&backup, network.as_str(), &data_dir, &recovery_dir)?;
            write_cli_line(format_args!(
                "Validator backup restored into {} at height {} (state root {}, {} recovery files in {})",
                data_dir.display(),
                summary.checkpoint_height,
                summary.state_root,
                summary.included_files,
                recovery_dir.display()
            ))
        }
        Commands::Local => {
            tracing::info!(
                "Starting local node: RPC on {LOCAL_RPC_HOST}:{LOCAL_RPC_PORT} (P2P disabled)"
            );
            let data_dir_path = std::path::PathBuf::from("./.kanari-local");
            // Ensure data directory exists
            std::fs::create_dir_all(&data_dir_path)?;
            let data_dir = Some(data_dir_path.clone());
            print_boot_banner(
                "Kanari Local Node",
                &NetworkMode::Devnet,
                0,
                LOCAL_RPC_PORT,
                LOCAL_RPC_HOST,
                &data_dir_path,
            );
            let mut engine = create_engine(&data_dir, &NetworkMode::Devnet)?;
            let consensus_dir = data_dir_path.join("consensus-keys");
            let private_key_path = consensus_dir.join("node1-consensus-private-key.key");
            let public_keys_path = consensus_dir.join("consensus-public-keys.bcs");
            match (private_key_path.exists(), public_keys_path.exists()) {
                (false, false) => {
                    write_consensus_key_files(1, &consensus_dir, false)?;
                    tracing::info!(
                        path = %consensus_dir.display(),
                        "Generated persistent single-validator consensus key for local mode"
                    );
                }
                (true, true) => {}
                _ => anyhow::bail!(
                    "Local consensus key set is incomplete in {}; remove the incomplete consensus-keys directory and retry",
                    consensus_dir.display()
                ),
            }
            engine.set_authorities(
                kanari_types::address::Address::STD_ADDRESS.to_string(),
                vec![kanari_types::address::Address::STD_ADDRESS.to_string()],
            );
            configure_consensus_signing_key(&mut engine, &private_key_path, &public_keys_path)?;
            info!("Engine initialized. Local consensus key configured; starting RPC node");
            runtime()?.block_on(run_node(
                std::sync::Arc::new(engine),
                RunNodeConfig {
                    network: NetworkMode::Devnet.as_str().to_string(),
                    p2p_port: 0,
                    rpc_port: LOCAL_RPC_PORT,
                    rpc_host: LOCAL_RPC_HOST.to_string(),
                    data_dir: data_dir_path,
                    relay_server: false,
                    bootstrap_peers: None,
                    peer_authorities: BTreeMap::new(),
                    fullnode: false,
                },
            ))
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/main_tests.rs"]
mod tests;
