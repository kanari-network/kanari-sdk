// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Multisig wallet CLI: create/propose/approve/execute/cancel/inspect a
//! `0x2::multisig` wallet. Thin wrapper over `kanari call`: every subcommand
//! builds one Move entry call (`multisig::*_entry`) with object inputs
//! resolved from on-chain state.

use crate::command::client_cli::amount::parse_human_amount;
use crate::command::client_cli::tx_submit::{
    self, EntryObject, ResolvedTx, bcs_addr, bcs_string, bcs_u64, resolve_tx,
};
use crate::command::common::{
    check_node_connection, get_rpc_endpoint, normalize_addr, resolve_sender,
};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use kanari_rpc_client::RpcClient;

const MULTISIG_MODULE: &str = kanari_types::multisig::MultisigModule::MULTISIG_MODULE;
const KANARI_COIN_TYPE: &str = kanari_types::gas_coin::GAS_COIN;

fn system_package() -> String {
    kanari_types::multisig::MultisigModule::MULTISIG_PACKAGE.to_string()
}

fn parse_addr(addr_normalized: &str) -> Result<move_core_types::account_address::AccountAddress> {
    move_core_types::account_address::AccountAddress::from_hex_literal(addr_normalized)
        .map_err(|e| anyhow::anyhow!("Invalid address {}: {:?}", addr_normalized, e))
}

fn bcs_address_vec(addrs: &[String]) -> Result<Vec<u8>> {
    // BCS `vector<address>` via the bcs crate directly. (The RPC layer
    // BCS-decodes each arg once for Move; wrapping in an extra
    // `MoveValue::Vector` layer double-encodes and fails with
    // FAILED_TO_DESERIALIZE_ARGUMENT.)
    let mut parsed = Vec::with_capacity(addrs.len());
    for a in addrs {
        parsed.push(parse_addr(a).with_context(|| format!("Invalid owner address {}", a))?);
    }
    Ok(bcs::to_bytes(&parsed)?)
}

#[derive(Subcommand, Debug)]
pub enum MultisigCommand {
    /// Create a wallet funded with `amount` split from a coin object you own
    Create {
        /// Owner addresses (comma-separated)
        #[arg(long)]
        owners: String,
        #[arg(long)]
        threshold: u64,
        /// Funding amount: whole coins (e.g. `1000`), decimal (e.g. `1.5`),
        /// or raw base units (`mist:1000`). Decimals come from the coin.
        #[arg(long)]
        amount: String,
        /// Funding coin object ID, `auto:<amount>`, or omit to
        /// auto-pick the richest coin (resolved from the API)
        #[arg(long, default_value = "")]
        coin: String,
        /// Coin type (default 0x2::kanari::KANARI)
        #[arg(long, default_value = KANARI_COIN_TYPE)]
        coin_type: String,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        password: Option<String>,
        #[arg(long = "rpc")]
        rpc_endpoint: Option<String>,
    },
    /// Propose a transfer from the wallet (proposer auto-approves)
    Propose {
        #[arg(long)]
        wallet: String,
        #[arg(long)]
        to: String,
        /// Transfer amount: whole coins (e.g. `1000`), decimal (e.g. `1.5`),
        /// or raw base units (`mist:1000`)
        #[arg(long)]
        amount: String,
        #[arg(long, default_value = "")]
        description: String,
        /// Proposal TTL in ms (0 = never expires)
        #[arg(long, default_value_t = 0)]
        ttl_ms: u64,
        #[arg(long)]
        coin_type: Option<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        password: Option<String>,
        #[arg(long = "rpc")]
        rpc_endpoint: Option<String>,
    },
    /// Approve someone else's proposal
    Approve {
        #[arg(long)]
        wallet: String,
        #[arg(long)]
        proposal: String,
        #[arg(long)]
        coin_type: Option<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        password: Option<String>,
        #[arg(long = "rpc")]
        rpc_endpoint: Option<String>,
    },
    /// Execute a proposal whose threshold is met (consumes the proposal)
    Execute {
        #[arg(long)]
        wallet: String,
        #[arg(long)]
        proposal: String,
        #[arg(long)]
        coin_type: Option<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        password: Option<String>,
        #[arg(long = "rpc")]
        rpc_endpoint: Option<String>,
    },
    /// Cancel your own live proposal (consumes the proposal)
    Cancel {
        #[arg(long)]
        wallet: String,
        #[arg(long)]
        proposal: String,
        #[arg(long)]
        coin_type: Option<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        password: Option<String>,
        #[arg(long = "rpc")]
        rpc_endpoint: Option<String>,
    },
    /// Deposit `amount` split from a coin object you own into the wallet
    Deposit {
        #[arg(long)]
        wallet: String,
        /// Deposit amount: whole coins (e.g. `1000`), decimal (e.g. `1.5`),
        /// or raw base units (`mist:1000`)
        #[arg(long)]
        amount: String,
        /// Funding coin object ID, `auto:<amount>`, or omit to
        /// auto-pick the richest coin of the wallet's type (from the API)
        #[arg(long, default_value = "")]
        coin: String,
        #[arg(long)]
        coin_type: Option<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        password: Option<String>,
        #[arg(long = "rpc")]
        rpc_endpoint: Option<String>,
    },
    /// List your coin objects (from the API) to pick --coin/--wallet IDs
    Coins {
        #[arg(long)]
        from: Option<String>,
        /// Filter by coin type (default 0x2::kanari::KANARI)
        #[arg(long, default_value = KANARI_COIN_TYPE)]
        coin_type: String,
        #[arg(long = "rpc")]
        rpc_endpoint: Option<String>,
    },
}

#[derive(Parser, Debug)]
#[clap(name = "multisig", about = "Multisig wallet operations")]
pub struct Multisig {
    #[command(subcommand)]
    pub command: MultisigCommand,
    #[clap(long = "gas-limit")]
    pub gas_limit: Option<u64>,
    #[clap(long = "gas-price")]
    pub gas_price: Option<u64>,
}

/// A coin object with its decoded balance, listed from the API.
struct ListedCoin {
    id: String,
    balance: u64,
    version: u64,
}

fn coin_balance_from_data(data: &[u8]) -> Option<u64> {
    // Coin<T> BCS: UID (32 bytes addr) ++ Balance(u64 LE), read through the
    // shared CoinModule layout helper (single source for the offset).
    kanari_types::coin::CoinModule::read_balance(data)
}

/// List owned coin objects of `coin_type` via the API (same source as
/// `kanari client objects`, but filtered + balance-decoded).
///
/// The state layer matches `object_type` exactly, and stored coin objects
/// are typed `0x2::coin::Coin<T>` — so the filter must be the full wrapper
/// type, not the bare inner `T`.
async fn list_coins(
    client: &RpcClient,
    owner_normalized: &str,
    coin_type: &str,
) -> Result<Vec<ListedCoin>> {
    // Normalize so `0x02::…` input matches canonically stored objects.
    let inner = kanari_types::coin::CoinModule::normalize_token_type(coin_type.trim());
    let wrapper = kanari_types::coin::CoinModule::coin_type(&inner);
    // Follow pages: the server caps a page, so one request could miss coins.
    const PAGE: usize = 1000;
    let mut objects = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let response = client
            .get_objects(kanari_rpc_api::GetObjectsRequest {
                owner: Some(owner_normalized.to_string()),
                owner_kind: None,
                object_type: Some(wrapper.clone()),
                min_version: None,
                max_version: None,
                limit: Some(PAGE),
                cursor: cursor.clone(),
            })
            .await
            .context("Failed to list coin objects from API")?;
        let next = response.next_cursor.clone();
        objects.extend(response.objects);
        match next {
            Some(next) if cursor.as_deref() != Some(next.as_str()) => cursor = Some(next),
            _ => break,
        }
    }
    let mut coins = Vec::new();
    for obj in objects {
        if !kanari_types::coin::CoinModule::is_coin_object_type(&obj.type_name) {
            continue;
        }
        let balance = coin_balance_from_data(&obj.data).unwrap_or(0);
        coins.push(ListedCoin { id: obj.id, balance, version: obj.version });
    }
    coins.sort_by_key(|c| std::cmp::Reverse(c.balance));
    Ok(coins)
}

/// Extract the `T` in `0x2::multisig::MultisigWallet<T>` from a wallet
/// object so callers don't have to pass `--coin-type` by hand.
async fn wallet_coin_type(client: &RpcClient, wallet_id: &str) -> Result<String> {
    let normalized = normalize_addr(wallet_id)?;
    let obj = client
        .get_object(&normalized)
        .await
        .with_context(|| format!("Failed to fetch wallet object {}", normalized))?;
    // Type looks like `0x2::multisig::MultisigWallet<0xABC::james::JAMES>`.
    let inner =
        obj.type_name.split_once('<').and_then(|(_, rest)| rest.strip_suffix('>')).ok_or_else(
            || {
                anyhow::anyhow!(
                    "Object {} is not a multisig wallet (type: {})",
                    normalized,
                    obj.type_name
                )
            },
        )?;
    Ok(inner.trim().to_string())
}

/// Prefer an explicit `--coin-type`; otherwise read `T` from the wallet
/// object via the API.
async fn resolve_wallet_coin_type(
    client: &RpcClient,
    wallet_id: &str,
    coin_type_opt: &Option<String>,
) -> Result<String> {
    if let Some(t) = coin_type_opt
        && !t.trim().is_empty()
    {
        return Ok(t.trim().to_string());
    }
    let detected = wallet_coin_type(client, wallet_id).await?;
    eprintln!("  Detected wallet coin type: {}", detected);
    Ok(detected)
}

/// Resolve `--coin`: an object ID verbatim, `auto:<amount>` to pick the
/// smallest owned coin holding at least `amount` (from the API), or empty
/// (omitted flag) to pick the richest coin outright.
async fn resolve_coin_arg(
    client: &RpcClient,
    owner_normalized: &str,
    coin_arg: &str,
    coin_type: &str,
) -> Result<String> {
    if coin_arg.trim().is_empty() {
        let coins = list_coins(client, owner_normalized, coin_type).await?;
        let picked = coins.first().ok_or_else(|| {
            anyhow::anyhow!("No owned {} coin found; check `multisig coins`", coin_type)
        })?;
        eprintln!("  Auto-picked coin {} (balance {} mist)", picked.id, picked.balance);
        return Ok(picked.id.clone());
    }
    if let Some(amount_str) = coin_arg.strip_prefix("auto:") {
        let amount = parse_human_amount(client, owner_normalized, coin_type, amount_str).await?;
        let mut coins = list_coins(client, owner_normalized, coin_type).await?;
        coins.retain(|c| c.balance >= amount);
        let picked = coins.pop().ok_or_else(|| {
            anyhow::anyhow!(
                "No owned {} coin holds >= {} mist; check `multisig coins`",
                coin_type,
                amount
            )
        })?;
        eprintln!("  Auto-picked coin {} (balance {} mist)", picked.id, picked.balance);
        return Ok(picked.id);
    }
    normalize_addr(coin_arg)
}

/// An object used by a multisig entry call, with the mutability the Move
/// signature actually needs. Marking an immutable-borrowed object as mutable
/// makes the runtime demand sender-ownership and fail co-owner calls with
#[allow(clippy::too_many_arguments)]
async fn submit_entry(
    tx: &ResolvedTx,
    client: &RpcClient,
    function: &str,
    type_args: Vec<String>,
    args: Vec<Vec<u8>>,
    objects: Vec<EntryObject>,
) -> Result<()> {
    tx_submit::submit_entry(
        tx,
        client,
        &system_package(),
        MULTISIG_MODULE,
        function,
        type_args,
        args,
        objects,
    )
    .await
}

impl Multisig {
    pub async fn execute(&self) -> Result<()> {
        match &self.command {
            MultisigCommand::Create {
                owners,
                threshold,
                amount,
                coin,
                coin_type,
                from,
                password,
                rpc_endpoint,
            } => {
                let parsed_owners: Vec<String> = owners
                    .split(',')
                    .map(|s| normalize_addr(s.trim()))
                    .collect::<Result<_>>()
                    .context("Invalid owner address list")?;
                if parsed_owners.is_empty() {
                    anyhow::bail!("Provide at least one owner via --owners");
                }
                let (tx, client) = resolve_tx(
                    from.clone(),
                    password.clone(),
                    rpc_endpoint.clone(),
                    self.gas_limit,
                    self.gas_price,
                )
                .await?;
                eprintln!(
                    "Creating multisig wallet ({} owners, threshold {})...",
                    parsed_owners.len(),
                    threshold
                );
                let coin_id =
                    resolve_coin_arg(&client, &tx.sender_normalized, coin, coin_type).await?;
                let amount_mist =
                    parse_human_amount(&client, &tx.sender_normalized, coin_type, amount).await?;
                eprintln!("  Funding wallet with {} mist...", amount_mist);
                submit_entry(
                    &tx,
                    &client,
                    kanari_types::multisig::MultisigModule::entry_functions().create_wallet_entry,
                    vec![coin_type.clone()],
                    vec![
                        bcs_address_vec(&parsed_owners)?,
                        bcs_u64(*threshold)?,
                        bcs_u64(amount_mist)?,
                    ],
                    // The source coin is an explicit mutable object input.
                    vec![EntryObject { id: coin_id, mutable: true, owner_check: false }],
                )
                .await
            }
            MultisigCommand::Propose {
                wallet,
                to,
                amount,
                description,
                ttl_ms,
                coin_type,
                from,
                password,
                rpc_endpoint,
            } => {
                let (tx, client) = resolve_tx(
                    from.clone(),
                    password.clone(),
                    rpc_endpoint.clone(),
                    self.gas_limit,
                    self.gas_price,
                )
                .await?;
                let resolved_coin_type =
                    resolve_wallet_coin_type(&client, wallet, coin_type).await?;
                let amount_mist =
                    parse_human_amount(&client, &tx.sender_normalized, &resolved_coin_type, amount)
                        .await?;
                eprintln!("Proposing transfer of {} mist to {}...", amount_mist, to);
                submit_entry(
                    &tx,
                    &client,
                    kanari_types::multisig::MultisigModule::entry_functions()
                        .propose_transfer_entry,
                    vec![resolved_coin_type],
                    vec![
                        bcs_addr(&normalize_addr(to)?)?,
                        bcs_u64(amount_mist)?,
                        bcs_string(description)?,
                        bcs_u64(*ttl_ms)?,
                    ],
                    // Propose reads the wallet through an immutable object input.
                    vec![EntryObject { id: wallet.clone(), mutable: false, owner_check: false }],
                )
                .await
            }
            MultisigCommand::Approve {
                wallet,
                proposal,
                coin_type,
                from,
                password,
                rpc_endpoint,
            } => {
                let (tx, client) = resolve_tx(
                    from.clone(),
                    password.clone(),
                    rpc_endpoint.clone(),
                    self.gas_limit,
                    self.gas_price,
                )
                .await?;
                eprintln!("Approving proposal {}...", proposal);
                let resolved_coin_type =
                    resolve_wallet_coin_type(&client, wallet, coin_type).await?;
                submit_entry(
                    &tx,
                    &client,
                    kanari_types::multisig::MultisigModule::entry_functions().approve_entry,
                    vec![resolved_coin_type],
                    vec![],
                    // Approve reads the wallet explicitly and updates the
                    // proposal by its declared mutable object input.
                    vec![
                        EntryObject { id: wallet.clone(), mutable: false, owner_check: false },
                        EntryObject { id: proposal.clone(), mutable: true, owner_check: false },
                    ],
                )
                .await
            }
            MultisigCommand::Execute {
                wallet,
                proposal,
                coin_type,
                from,
                password,
                rpc_endpoint,
            } => {
                let (tx, client) = resolve_tx(
                    from.clone(),
                    password.clone(),
                    rpc_endpoint.clone(),
                    self.gas_limit,
                    self.gas_price,
                )
                .await?;
                eprintln!("Executing proposal {}...", proposal);
                let resolved_coin_type =
                    resolve_wallet_coin_type(&client, wallet, coin_type).await?;
                submit_entry(
                    &tx,
                    &client,
                    kanari_types::multisig::MultisigModule::entry_functions().execute_entry,
                    vec![resolved_coin_type],
                    vec![],
                    // Execute mutates the wallet explicitly and updates the
                    // proposal by its declared mutable object input.
                    vec![
                        EntryObject { id: wallet.clone(), mutable: true, owner_check: false },
                        EntryObject { id: proposal.clone(), mutable: true, owner_check: false },
                    ],
                )
                .await
            }
            MultisigCommand::Cancel {
                wallet,
                proposal,
                coin_type,
                from,
                password,
                rpc_endpoint,
            } => {
                let (tx, client) = resolve_tx(
                    from.clone(),
                    password.clone(),
                    rpc_endpoint.clone(),
                    self.gas_limit,
                    self.gas_price,
                )
                .await?;
                eprintln!("Cancelling proposal {}...", proposal);
                let resolved_coin_type =
                    resolve_wallet_coin_type(&client, wallet, coin_type).await?;
                submit_entry(
                    &tx,
                    &client,
                    kanari_types::multisig::MultisigModule::entry_functions().cancel_entry,
                    vec![resolved_coin_type],
                    vec![],
                    // Cancel reads the wallet explicitly and updates the
                    // proposal by its declared mutable object input.
                    vec![
                        EntryObject { id: wallet.clone(), mutable: false, owner_check: false },
                        EntryObject { id: proposal.clone(), mutable: true, owner_check: false },
                    ],
                )
                .await
            }
            MultisigCommand::Deposit {
                wallet,
                amount,
                coin,
                coin_type,
                from,
                password,
                rpc_endpoint,
            } => {
                let (tx, client) = resolve_tx(
                    from.clone(),
                    password.clone(),
                    rpc_endpoint.clone(),
                    self.gas_limit,
                    self.gas_price,
                )
                .await?;
                // The wallet object's own T is authoritative (same detection
                // as propose/approve/execute/cancel); never assume KANARI.
                let resolved_coin_type =
                    resolve_wallet_coin_type(&client, wallet, coin_type).await?;
                let coin_id =
                    resolve_coin_arg(&client, &tx.sender_normalized, coin, &resolved_coin_type)
                        .await?;
                let amount_mist =
                    parse_human_amount(&client, &tx.sender_normalized, &resolved_coin_type, amount)
                        .await?;
                eprintln!(
                    "Depositing {} mist from coin {} into wallet {}...",
                    amount_mist, coin_id, wallet
                );
                submit_entry(
                    &tx,
                    &client,
                    kanari_types::multisig::MultisigModule::entry_functions().deposit_entry,
                    vec![resolved_coin_type],
                    vec![bcs_u64(amount_mist)?],
                    // deposit mutates both wallet and source coin.
                    vec![
                        EntryObject { id: wallet.clone(), mutable: true, owner_check: false },
                        EntryObject { id: coin_id, mutable: true, owner_check: false },
                    ],
                )
                .await
            }
            MultisigCommand::Coins { from, coin_type, rpc_endpoint } => {
                let sender_normalized = resolve_sender(from.clone())?;
                let rpc = get_rpc_endpoint(rpc_endpoint.clone());
                let client = RpcClient::new(&rpc);
                check_node_connection(&client, &rpc).await?;
                let coins = list_coins(&client, &sender_normalized, coin_type).await?;
                if coins.is_empty() {
                    eprintln!("No {} coins owned by {}", coin_type, sender_normalized);
                    return Ok(());
                }
                eprintln!("COINS ({}):", coin_type);
                for (i, c) in coins.iter().enumerate() {
                    eprintln!(
                        "  #{} ID: {}  balance: {} mist  version: {}",
                        i + 1,
                        c.id,
                        c.balance,
                        c.version
                    );
                }
                eprintln!("Use an ID as --coin, or --coin auto:<amount> (e.g. auto:1000).");
                Ok(())
            }
        }
    }
}
