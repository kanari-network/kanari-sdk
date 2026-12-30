// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Generate genesis manifest JSON files pinning the genesis checkpoint
//! hash and state root for a deployment genesis-address pair.
//! `cargo run -p kanari-genesis` (from the repo root) rewrites
//! `crates/kanari-genesis/<network>-genesis.json` for devnet/testnet/mainnet,
//! replacing the manual paste-the-computed-pins workflow.

use anyhow::{Context, Result, ensure};
use clap::Parser;
use kanari_core::engine::GenesisManifest;
use kanari_core::write_file_atomically;
use kanari_core::{Checkpoint, genesis_root_for_addresses};
use kanari_types::address::GenesisAddresses;
use kanari_types::protocol::{GENESIS_MANIFEST_FORMAT_VERSION, STATE_SCHEMA_VERSION};
use move_core_types::account_address::AccountAddress;
use std::path::PathBuf;

const DEFAULT_NETWORKS: [&str; 3] = ["devnet", "testnet", "mainnet"];

/// Generate genesis manifest JSON files pinning genesis root/hash.
#[derive(Parser, Debug)]
#[command(
    name = "kanari-genesis",
    about = "Generate genesis manifest JSON files pinning the genesis checkpoint hash and state root"
)]
struct GenGenesis {
    /// Networks to generate (comma-separated; default: devnet,testnet,mainnet)
    #[arg(long, value_delimiter = ',')]
    network: Vec<String>,

    /// Output directory (default: crates/kanari-genesis)
    #[arg(long, default_value = "crates/kanari-genesis")]
    out_dir: PathBuf,

    /// Genesis dev wallet override (default: canonical dev wallet)
    #[arg(long)]
    dev_address: Option<String>,

    /// Genesis DAO fee-collector override (default: canonical DAO wallet)
    #[arg(long)]
    dao_address: Option<String>,

    /// Genesis creation timestamp (ms) to pin. Default: now (the actual
    /// genesis creation moment, Sui-style: epoch 0 starts at real
    /// genesis time). Pass an explicit value only when launching a
    /// brand-new network genesis at a chosen moment; existing DBs
    /// anchored differently will (correctly) refuse this manifest.
    #[arg(long)]
    genesis_timestamp_ms: Option<u64>,
}

impl GenGenesis {
    fn genesis_addresses(&self) -> Result<GenesisAddresses> {
        let canonical = GenesisAddresses::canonical();
        let parse =
            |raw: &Option<String>, fallback: AccountAddress, flag: &str| -> Result<[u8; 32]> {
                match raw {
                    None => fallback
                        .to_vec()
                        .try_into()
                        .map_err(|_| anyhow::anyhow!("{flag} fallback must be 32 bytes")),
                    Some(raw) => {
                        let account = AccountAddress::from_hex_literal(raw.trim())
                            .with_context(|| format!("{flag} is not a valid address: {raw:?}"))?;
                        account.to_vec().try_into().map_err(|_| {
                            anyhow::anyhow!("{flag} must resolve to a 32-byte address")
                        })
                    }
                }
            };
        GenesisAddresses::new(
            parse(&self.dev_address, canonical.dev(), "--dev-address")?,
            parse(&self.dao_address, canonical.dao(), "--dao-address")?,
        )
        .context("Invalid genesis address pair")
    }

    fn execute(self) -> Result<()> {
        let addresses = self.genesis_addresses()?;
        let root = genesis_root_for_addresses(addresses);
        let hash = hex::encode(
            Checkpoint::genesis_with_state_root(root.clone())
                .hash()
                .context("Failed to compute genesis checkpoint hash")?,
        );
        let root_hex = hex::encode(&root);

        // Genesis creation time (now, unless explicitly overridden),
        // pinned into every manifest written by this run: fresh nodes
        // initializing from a manifest adopt it as the epoch anchor, so
        // all nodes share one genesis moment — epoch 0 starts at the
        // network's actual birth, like Sui's genesis epoch start.
        // Regenerating manifests for an existing network writes a new
        // timestamp that existing DBs at height > 0 will refuse:
        // re-anchoring a live network is a (correctly) refused act.
        let genesis_timestamp_ms = self.genesis_timestamp_ms.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        });
        ensure!(genesis_timestamp_ms > 0, "genesis timestamp must be positive");

        let networks: Vec<String> = if self.network.is_empty() {
            DEFAULT_NETWORKS.iter().map(|name| name.to_string()).collect()
        } else {
            self.network.clone()
        };
        ensure!(!networks.is_empty(), "at least one --network is required");

        for network in &networks {
            ensure!(
                !network.is_empty()
                    && !network.contains('/')
                    && !network.contains('\\')
                    && network != "."
                    && network != "..",
                "invalid network name: {network:?}"
            );
            let manifest = GenesisManifest {
                format_version: GENESIS_MANIFEST_FORMAT_VERSION,
                network: network.clone(),
                protocol_version: env!("CARGO_PKG_VERSION").to_string(),
                state_schema_version: STATE_SCHEMA_VERSION.to_string(),
                genesis_checkpoint_hash: hash.clone(),
                genesis_state_root: root_hex.clone(),
                genesis_timestamp_ms,
            };
            let path = self.out_dir.join(format!("{network}-genesis.json"));
            let manifest_bytes = serde_json::to_vec_pretty(&manifest)
                .context("Failed to encode genesis manifest")?;
            write_file_atomically(&path, &manifest_bytes)
                .with_context(|| format!("Failed to write genesis manifest {}", path.display()))?;
            // The atomic writer leaves its sibling lock file behind; the
            // lock is already released, so clean it up.
            let _ = std::fs::remove_file(format!("{}.lock", path.display()));
            eprintln!(
                "wrote {} (state_root={}, checkpoint_hash={})",
                path.display(),
                root_hex,
                hash
            );
        }

        if !addresses.is_canonical() {
            eprintln!(
                "note: non-canonical genesis addresses dev={} dao={}; \
                 nodes must be started with matching KANARI_GENESIS_DEV_ADDRESS / \
                 KANARI_GENESIS_DAO_ADDRESS at genesis creation",
                addresses.dev().to_hex_literal(),
                addresses.dao().to_hex_literal()
            );
        }
        Ok(())
    }
}

fn main() -> Result<()> {
    GenGenesis::parse().execute()
}
