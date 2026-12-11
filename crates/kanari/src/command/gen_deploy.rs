// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Generate a PTB `Publish` deploy JSON for a Move package, optionally
//! submitting it on chain as one atomic programmable transaction block.
//!
//! This automates the manual flow of compiling a package, collecting the
//! root modules' bytecode, and hand-assembling the PTB commands file:
//! `kanari gen <package>` writes `<package>/ptb-publish.json` ready for
//! `kanari client ptb --file ...`, and `kanari gen <package> --submit`
//! additionally builds, signs, and submits the block in one step.

use super::move_cli::reroot_path;
use crate::command::client_cli::tx_submit::{resolve_tx, wait_for_commit_if_needed};
use crate::command::common::{get_rpc_endpoint, normalize_addr, resolve_transaction_gas};
use crate::command::rpc_helpers::sign_and_submit_programmable;
use crate::command::tx_output::print_transaction_status;
use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use kanari_rpc_client::RpcClient;
use kanari_types::transaction::{PtbCommand, PublishedModule};
use move_core_types::account_address::AccountAddress;
use move_package::{BuildConfig, compilation::compiled_package::CompiledPackage};
use std::collections::BTreeSet;
use std::path::PathBuf;

/// Default gas limit for `--submit`: package `init` execution (treasury/deny
/// caps, collections, metadata) routinely exceeds the interactive-wallet
/// default, and an out-of-gas abort wastes the whole publish attempt.
/// Callers can lower it explicitly; unused gas is not charged.
const GEN_SUBMIT_DEFAULT_GAS_LIMIT: u64 = 10_000_000;

/// Generate a PTB Publish deploy JSON for a Move package (optionally submit it).
#[derive(Parser, Debug)]
pub struct GenDeploy {
    /// Package directory to compile (defaults to the current directory)
    pub package_path: Option<PathBuf>,

    #[clap(flatten)]
    pub build_config: BuildConfig,

    /// Output PTB commands JSON path (default: `<package>/ptb-publish.json`)
    #[arg(short, long)]
    pub output: Option<PathBuf>,

    /// Submit the generated block on chain via PTB after writing the JSON
    /// (signs with the `--from` wallet)
    #[arg(long)]
    pub submit: bool,

    /// With `--submit`: build/validate via RPC but do not sign or submit.
    /// Without `--submit`: validate the generated block via RPC build only.
    #[arg(long)]
    pub dry_run: bool,

    /// Generate an Upgrade block instead of Publish (the package must
    /// already be published at the package address; compatibility-checked
    /// like a standalone upgrade)
    #[arg(long)]
    pub upgrade: bool,

    /// Sender address for `--submit` (must match the package address;
    /// defaults to the active wallet)
    #[arg(long)]
    pub from: Option<String>,

    /// Wallet password for `--submit` (falls back to `KANARI_WALLET_PASSWORD`
    /// or an interactive hidden prompt)
    #[arg(long)]
    pub password: Option<String>,

    #[clap(long = "rpc")]
    pub rpc_endpoint: Option<String>,

    /// Gas limit for `--submit` (default: 10000000, the protocol maximum)
    #[arg(long)]
    pub gas_limit: Option<u64>,

    #[arg(long)]
    pub gas_price: Option<u64>,
}

/// Unique dependency package addresses (short `0x…` spelling), sorted by
/// address bytes for deterministic deploy JSON.
fn dependency_addresses(addresses: impl Iterator<Item = AccountAddress>) -> Vec<String> {
    let mut unique: BTreeSet<[u8; 32]> = BTreeSet::new();
    for address in addresses {
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(address.as_ref());
        unique.insert(bytes);
    }
    unique.into_iter().map(|bytes| AccountAddress::new(bytes).to_hex_literal()).collect()
}

/// Collect the root package's modules (compiler order) and its dependency
/// addresses from a compiled package. The root address is taken from the
/// first root module; mixed-address roots are rejected.
fn collect_publish_inputs(
    compiled: &CompiledPackage,
) -> Result<(Vec<PublishedModule>, AccountAddress, Vec<String>)> {
    let mut modules = Vec::new();
    let mut root_address: Option<AccountAddress> = None;
    for unit in compiled.root_modules() {
        let module = &unit.unit.module;
        let address = *module.self_id().address();
        match root_address {
            None => root_address = Some(address),
            Some(expected) if expected != address => {
                bail!(
                    "root package modules span multiple addresses ({expected} vs {address}); refusing to generate a deploy block"
                );
            }
            _ => {}
        }
        let mut module_bytes = Vec::new();
        module.serialize(&mut module_bytes)?;
        modules.push(PublishedModule {
            module_name: module.self_id().name().to_string(),
            module_bytes,
        });
    }
    let root_address = root_address.context("package has no root modules to publish")?;
    ensure!(!modules.is_empty(), "package has no root modules to publish");

    let dependencies = dependency_addresses(
        compiled.deps_compiled_units.iter().map(|(_, unit)| *unit.unit.module.self_id().address()),
    );
    Ok((modules, root_address, dependencies))
}

/// Build the single-command PTB block that publishes (or upgrades) `modules`.
fn build_publish_command(
    modules: Vec<PublishedModule>,
    dependencies: Vec<String>,
    upgrade: bool,
) -> PtbCommand {
    if upgrade {
        PtbCommand::Upgrade { modules, dependencies, object_inputs: Vec::new() }
    } else {
        PtbCommand::Publish { modules, dependencies, object_inputs: Vec::new() }
    }
}

impl GenDeploy {
    pub async fn execute(self) -> Result<()> {
        let cwd = std::env::current_dir().context("Failed to read current directory")?;
        let input_path = self.package_path.clone().unwrap_or_else(|| PathBuf::from("."));
        let package_root = {
            let canonical = input_path.canonicalize().with_context(|| {
                format!("Failed to resolve package path {}", input_path.display())
            })?;
            move_package::source_package::layout::SourcePackageLayout::try_find_root(&canonical)
                .with_context(|| format!("No Move package root found at {}", canonical.display()))?
        };
        let output_path = match &self.output {
            Some(path) if path.is_absolute() => path.clone(),
            Some(path) => cwd.join(path),
            None => package_root.join(if self.upgrade {
                "ptb-upgrade.json"
            } else {
                "ptb-publish.json"
            }),
        };

        reroot_path(Some(input_path))?;
        eprintln!("Building Move package...");
        let compiled =
            self.build_config.compile_package(&PathBuf::from("."), &mut std::io::stderr())?;
        let (modules, root_address, dependencies) = collect_publish_inputs(&compiled)?;
        let root_address_hex = root_address.to_hex_literal();
        eprintln!("   Root modules: {}", modules.len());
        for module in &modules {
            eprintln!("     {} ({} bytes)", module.module_name, module.module_bytes.len());
        }
        eprintln!("   Package address: {root_address_hex}");
        eprintln!("   Dependencies: {}", dependencies.join(", "));

        let command = build_publish_command(modules, dependencies, self.upgrade);
        let commands = vec![command];
        let json =
            serde_json::to_string_pretty(&commands).context("Failed to serialize PTB commands")?;
        std::fs::write(&output_path, json)
            .with_context(|| format!("Failed to write deploy JSON {}", output_path.display()))?;
        eprintln!("   Deploy JSON written: {}", output_path.display());

        if self.dry_run && !self.submit {
            // Validate the generated block against the live node without a
            // wallet: the build endpoint only needs the package address.
            let rpc = get_rpc_endpoint(self.rpc_endpoint.clone());
            let client = RpcClient::new(&rpc);
            let (gas_limit, gas_price) = resolve_transaction_gas(
                Some(self.gas_limit.unwrap_or(GEN_SUBMIT_DEFAULT_GAS_LIMIT)),
                self.gas_price,
            );
            let prepared = client
                .build_programmable_transaction(
                    kanari_rpc_api::BuildProgrammableTransactionRequest {
                        sender: format!("{root_address:#x}"),
                        commands,
                        gas_limit,
                        gas_price,
                        execute_immediate: Some(true),
                    },
                )
                .await
                .context("Failed to validate deploy block via RPC build")?;
            eprintln!("Dry run: deploy block builds successfully on {rpc}.");
            if let Some(hash) = &prepared.transaction_hash {
                eprintln!("  Transaction hash: {hash}");
            }
            return Ok(());
        }

        if !self.submit {
            eprintln!("Next: submit with `kanari client ptb --file {}`", output_path.display());
            return Ok(());
        }

        let gas_limit = self.gas_limit.unwrap_or(GEN_SUBMIT_DEFAULT_GAS_LIMIT);
        let (tx, client) = resolve_tx(
            self.from.clone(),
            self.password.clone(),
            self.rpc_endpoint.clone(),
            Some(gas_limit),
            self.gas_price,
        )
        .await?;

        // The synthetic publish executes as the sender, so the sender must
        // own the package address the root modules were compiled for.
        let sender_normalized = normalize_addr(&tx.sender_normalized)?;
        ensure!(
            root_address_hex.eq_ignore_ascii_case(&sender_normalized),
            "sender {sender_normalized} does not match package address {root_address_hex}; publish would be rejected on chain"
        );

        let prepared = client
            .build_programmable_transaction(kanari_rpc_api::BuildProgrammableTransactionRequest {
                sender: tx.sender_tagged.clone(),
                commands: commands.clone(),
                gas_limit: tx.gas_limit,
                gas_price: tx.gas_price,
                execute_immediate: Some(true),
            })
            .await
            .context("Failed to build programmable transaction")?;
        if let Some(hash) = &prepared.transaction_hash {
            eprintln!("  Transaction hash: {hash}");
        }

        if self.dry_run {
            eprintln!("Dry run: deploy block built successfully, not submitted.");
            return Ok(());
        }

        let status = sign_and_submit_programmable(&client, &tx.wallet, prepared)
            .await
            .context("Failed to submit programmable transaction")?;
        print_transaction_status("  PTB: ", &status);
        wait_for_commit_if_needed(&client, &status, "PTB").await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependency_addresses_dedupes_and_sorts() {
        let deps = dependency_addresses(
            [
                AccountAddress::new([2u8; 32]),
                AccountAddress::new([1u8; 32]),
                AccountAddress::new([2u8; 32]),
            ]
            .into_iter(),
        );
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0], AccountAddress::new([1u8; 32]).to_hex_literal());
        assert_eq!(deps[1], AccountAddress::new([2u8; 32]).to_hex_literal());
    }

    #[test]
    fn build_publish_command_shape() {
        let modules =
            || vec![PublishedModule { module_name: "m".to_string(), module_bytes: vec![1, 2] }];
        let dependencies = || vec!["0x1".to_string(), "0x2".to_string()];
        match build_publish_command(modules(), dependencies(), false) {
            PtbCommand::Publish { modules, dependencies, object_inputs } => {
                assert_eq!(modules.len(), 1);
                assert_eq!(modules[0].module_name, "m");
                assert_eq!(dependencies, vec!["0x1".to_string(), "0x2".to_string()]);
                assert!(object_inputs.is_empty());
            }
            other => panic!("expected Publish command, got {other:?}"),
        }
        match build_publish_command(modules(), dependencies(), true) {
            PtbCommand::Upgrade { modules, dependencies, object_inputs } => {
                assert_eq!(modules.len(), 1);
                assert_eq!(modules[0].module_name, "m");
                assert_eq!(dependencies, vec!["0x1".to_string(), "0x2".to_string()]);
                assert!(object_inputs.is_empty());
            }
            other => panic!("expected Upgrade command, got {other:?}"),
        }
    }
}
