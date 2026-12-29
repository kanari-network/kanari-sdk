// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Merge fragmented coin objects into as few objects as possible.
//!
//! Every partial payment creates new recipient/fee coin objects, so wallets
//! accumulate many small coins over time. This command repeatedly builds a
//! native coin consolidation transaction (`pay::join_vec`) through the RPC
//! builder — which reserves a separate gas coin and never joins it — until
//! at most one spendable coin of the requested type remains.

use crate::command::client_cli::tx_submit::{resolve_tx, wait_for_commit_with_timeout};
use crate::command::rpc_helpers::sign_and_call_function;
use crate::command::tx_output::print_transaction_status;
use anyhow::{Context, Result};
use clap::Parser;
use kanari_rpc_api::{BuildNativeCoinConsolidationRequest, GetObjectsRequest};
use kanari_rpc_client::RpcClient;
use kanari_types::coin::CoinModule;
use kanari_types::gas_coin::GAS_COIN;
use std::time::Duration;

const MAX_CONSOLIDATION_BATCHES: usize = 32;

#[derive(Parser, Debug)]
pub struct Consolidate {
    /// Coin type to consolidate (default 0x2::kanari::KANARI)
    #[arg(long)]
    pub coin_type: Option<String>,
    #[arg(long)]
    pub from: Option<String>,
    #[arg(long)]
    pub password: Option<String>,
    #[clap(long = "rpc")]
    pub rpc_endpoint: Option<String>,
    #[clap(long = "gas-limit")]
    pub gas_limit: Option<u64>,
    #[clap(long = "gas-price")]
    pub gas_price: Option<u64>,
}

/// Spendable coins of `token_type` owned by `owner_normalized`, largest first.
async fn list_spendable_coins(
    client: &RpcClient,
    owner_normalized: &str,
    token_type: &str,
) -> Result<Vec<(String, u64)>> {
    // Follow pages: the server caps a page (1000 here), so a single request
    // would silently miss coins beyond the first page.
    const PAGE: usize = 1000;
    let mut objects = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let response = client
            .get_objects(GetObjectsRequest {
                owner: Some(owner_normalized.to_string()),
                owner_kind: None,
                object_type: Some(CoinModule::coin_type(token_type)),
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
    let mut coins: Vec<(String, u64)> = objects
        .iter()
        .filter(|object| CoinModule::is_coin_object_type(&object.type_name))
        .filter_map(|object| {
            CoinModule::read_balance(&object.data)
                .filter(|balance| *balance > 0)
                .map(|balance| (object.id.clone(), balance))
        })
        .collect();
    coins.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    Ok(coins)
}

impl Consolidate {
    pub async fn execute(&self) -> Result<()> {
        let (tx, client) = resolve_tx(
            self.from.clone(),
            self.password.clone(),
            self.rpc_endpoint.clone(),
            self.gas_limit,
            self.gas_price,
        )
        .await?;

        let token_type =
            CoinModule::normalize_token_type(self.coin_type.as_deref().unwrap_or(GAS_COIN).trim());

        // Join batches are capped by a conservative per-coin gas estimate
        // so one batch fits the transaction gas limit; a batch that still
        // commits as failed (e.g. out of gas) halves the cap for the next.
        let mut batch_cap = consolidation_batch_cap(tx.gas_limit);

        for batch in 0..MAX_CONSOLIDATION_BATCHES {
            let coins = list_spendable_coins(&client, &tx.sender_normalized, &token_type).await?;
            if coins.len() <= 1 {
                eprintln!(
                    "Nothing to consolidate: {} spendable Coin<{}> object(s) found.",
                    coins.len(),
                    token_type
                );
                return Ok(());
            }

            // Target everything except the smallest coin (and, when there
            // are at least three coins, the dominant largest coin — see
            // `consolidation_target`): the RPC selector picks
            // largest-first and reserves a separate gas coin, so the
            // smallest coin is the slack that keeps progress possible.
            let (excluded_object_ids, initial_required, smallest) =
                consolidation_target(&coins, batch_cap);
            let mut required = initial_required;

            let prepared = loop {
                let request = BuildNativeCoinConsolidationRequest {
                    sender: tx.sender_tagged.clone(),
                    required_amount: required,
                    token_type: Some(token_type.clone()),
                    recipient: None,
                    amount: None,
                    excluded_object_ids: excluded_object_ids.clone(),
                    gas_limit: tx.gas_limit,
                    gas_price: tx.gas_price,
                    execute_immediate: None,
                };
                match client.build_native_coin_consolidation(request).await {
                    Ok(prepared) => {
                        // Joining fewer than two coins cannot make progress
                        // (join_vec of a single coin is a no-op that only
                        // burns gas), so the wallet is consolidated as far
                        // as the gas-coin reserve allows.
                        let join_count =
                            prepared.object_inputs.as_ref().map(|inputs| inputs.len()).unwrap_or(0);
                        if join_count < 2 {
                            eprintln!(
                                "Consolidation done: remaining Coin<{}> objects could not be joined further (gas coin reserve).",
                                token_type
                            );
                            return Ok(());
                        }
                        break prepared;
                    }
                    Err(error) => {
                        let message = format!("{error:#}");
                        if message.contains("at most 256") && required > 0 {
                            // Halve the target: join only the largest half of
                            // the coins in this batch (256-coin join cap).
                            let keep = coins.len() / 2;
                            let halved: u64 = coins
                                .iter()
                                .take(keep.max(1))
                                .fold(0u64, |sum, (_, balance)| sum.saturating_add(*balance));
                            if halved == 0 || halved >= required {
                                return Err(error)
                                    .context("Failed to build coin consolidation transaction");
                            }
                            required = halved;
                            continue;
                        }
                        if message.contains("Insufficient Coin<") {
                            // The selector reserves a separate gas coin, so
                            // the joinable maximum (total - gas coin) can be
                            // below the initial target (total - smallest).
                            // Its error reports that exact maximum
                            // ("selected X, required Y"): retrying with
                            // required == X makes the selector take every
                            // remaining joinable coin. (Halving would let
                            // the single largest remaining coin satisfy the
                            // target alone and join nothing.)
                            if let Some(selected) =
                                parse_selected_amount(&message).filter(|s| *s < required)
                            {
                                required = selected;
                                continue;
                            }
                            match consolidation_retry_required(required, smallest) {
                                Some(reduced) => {
                                    required = reduced;
                                    continue;
                                }
                                None => {
                                    eprintln!(
                                        "Consolidation done: remaining Coin<{}> objects could not be joined further (gas coin reserve).",
                                        token_type
                                    );
                                    return Ok(());
                                }
                            }
                        }
                        if message.contains("at least one spendable object") {
                            eprintln!(
                                "Consolidation done: remaining Coin<{}> objects could not be joined further (gas coin reserve).",
                                token_type
                            );
                            return Ok(());
                        }
                        return Err(error)
                            .context("Failed to build coin consolidation transaction");
                    }
                }
            };

            eprintln!(
                "Consolidating Coin<{}> objects (batch {}/{})...",
                token_type,
                batch + 1,
                MAX_CONSOLIDATION_BATCHES
            );
            let status = sign_and_call_function(&client, &tx.wallet, prepared)
                .await
                .context("Failed to submit coin consolidation transaction")?;
            print_transaction_status("  Consolidate: ", &status);
            // Nodes under load (or with slow block production) can take far
            // longer than the shared 20s wait used by interactive commands;
            // consolidation batches are background maintenance, so wait
            // patiently instead of aborting mid-sequence.
            let final_status = wait_for_commit_with_timeout(
                &client,
                &status,
                "Consolidate",
                Duration::from_secs(180),
            )
            .await?;
            if !final_status.success {
                batch_cap = (batch_cap / 2).max(2);
                eprintln!(
                    "  Consolidate batch failed; reducing batch size to {batch_cap} coins and retrying..."
                );
                continue;
            }
        }

        eprintln!(
            "Stopped after {MAX_CONSOLIDATION_BATCHES} consolidation batches; re-run to continue consolidating remaining Coin<{}> objects.",
            token_type
        );
        Ok(())
    }
}

/// Maximum coins to join in one batch for a given gas limit, using a
/// conservative per-coin estimate (loading + joining each coin object)
/// plus a base cost. Joining hundreds of coins in one transaction runs
/// far past the default 100k limit and commits as out-of-gas, so batches
/// stay small even though the RPC-side join cap is much higher.
fn consolidation_batch_cap(gas_limit: u64) -> usize {
    ((gas_limit.saturating_sub(10_000) / 6_000) as usize).clamp(8, 256)
}

/// Per-batch consolidation target for `coins` (largest first): returns
/// `(excluded_object_ids, required_amount, smallest_balance)`.
///
/// The single largest coin is excluded whenever at least three coins
/// exist. The RPC selector picks largest-first, so one dominant coin
/// (e.g. 99.99% of the wallet total) would satisfy any backoff-halved
/// target on its own and the build would select only that coin — joining
/// a single coin is a no-op, and the remaining dust would never be
/// touched. Excluding it makes the target cover the rest of the wallet
/// instead, capped at `max_coins` largest remaining coins so the batch
/// fits the gas limit (see `consolidation_batch_cap`); when the cap
/// covers the whole pool, the target is the full pool sum and the
/// selector's gas reserve shortfall is absorbed by the exact-total
/// retry in the caller. Pool coins beyond the cap are excluded by id
/// as well: otherwise the exact-total retry would re-select the entire
/// pool (hundreds of coins) and blow the gas limit again.
fn consolidation_target(coins: &[(String, u64)], max_coins: usize) -> (Vec<String>, u64, u64) {
    let smallest = coins.last().map(|(_, balance)| *balance).unwrap_or(0);
    let (mut excluded, pool) =
        if coins.len() > 2 { (vec![coins[0].0.clone()], &coins[1..]) } else { (Vec::new(), coins) };
    let take = pool.len().min(max_coins.max(1));
    excluded.extend(pool[take..].iter().map(|(id, _)| id.clone()));
    let required = pool[..take].iter().fold(0u64, |sum, (_, balance)| sum.saturating_add(*balance));
    (excluded, required, smallest)
}

/// Extract the selector's reported joinable total from an
/// `Insufficient Coin<...>` error message (`selected {X}, required {Y}`).
fn parse_selected_amount(message: &str) -> Option<u64> {
    let start = message.find("selected ")? + "selected ".len();
    let rest = &message[start..];
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    rest[..end].parse().ok()
}

/// Next consolidation target after the RPC selector reports the joinable
/// maximum (total minus the reserved gas coin) is below `required`:
/// halve the amount and retry. Returns `None` once the target has shrunk
/// to the smallest coin, where no smaller useful target exists.
fn consolidation_retry_required(required: u64, smallest: u64) -> Option<u64> {
    if required <= smallest { None } else { Some(required / 2) }
}

#[cfg(test)]
mod tests {
    use super::{
        consolidation_batch_cap, consolidation_retry_required, consolidation_target,
        parse_selected_amount,
    };

    #[test]
    fn retry_required_halves_until_smallest_coin() {
        assert_eq!(consolidation_retry_required(1_000_000, 1), Some(500_000));
        assert_eq!(consolidation_retry_required(3, 1), Some(1));
        assert_eq!(consolidation_retry_required(1, 1), None);
        assert_eq!(consolidation_retry_required(0, 1), None);
        // Progress is guaranteed while a retry is offered.
        let mut required = 999_983u64;
        while let Some(next) = consolidation_retry_required(required, 7) {
            assert!(next < required);
            required = next;
        }
        assert!(required <= 7);
    }

    #[test]
    fn consolidation_target_excludes_dominant_coin() {
        // One dominant coin plus dust: the target must cover the dust
        // pool (here both remaining coins, under the batch cap), not the
        // dominant coin.
        let coins = vec![
            ("huge".to_string(), 997_859_999_987_763u64),
            ("dust2".to_string(), 600_000_000_000u64),
            ("dust1".to_string(), 100u64),
        ];
        let (excluded, required, smallest) = consolidation_target(&coins, 256);
        assert_eq!(excluded, vec!["huge".to_string()]);
        assert_eq!(required, 600_000_000_100);
        assert_eq!(smallest, 100);
    }

    #[test]
    fn parse_selected_amount_extracts_selector_total() {
        let message = "RPC error: Transaction error: Insufficient Coin<0x2::kanari::KANARI> \
            balance for consolidation after reserving a separate gas coin: \
            selected 127999999625, required 128999999525. One separate gas coin \
            is reserved and never joined. (code: -32002, reason: insufficient_coin_balance)";
        assert_eq!(parse_selected_amount(message), Some(127_999_999_625));
        assert_eq!(parse_selected_amount("no selector total here"), None);
        assert_eq!(parse_selected_amount("selected , required 5"), None);
    }

    #[test]
    fn consolidation_target_two_coins_excludes_nothing() {
        let coins = vec![("a".to_string(), 5u64), ("b".to_string(), 3u64)];
        let (excluded, required, smallest) = consolidation_target(&coins, 256);
        assert!(excluded.is_empty());
        assert_eq!(required, 8);
        assert_eq!(smallest, 3);
    }

    #[test]
    fn consolidation_batch_cap_scales_with_gas_limit() {
        assert_eq!(consolidation_batch_cap(100_000), 15);
        assert_eq!(consolidation_batch_cap(1_000_000), 165);
        assert_eq!(consolidation_batch_cap(0), 8);
        assert_eq!(consolidation_batch_cap(u64::MAX), 256);
    }

    #[test]
    fn consolidation_target_caps_batch_at_max_coins() {
        // Dominant coin plus 300 uniform dust coins: one batch targets
        // only the largest `max_coins` dust coins so it fits the gas
        // limit instead of joining everything at once.
        let mut coins = vec![("huge".to_string(), 1_000_000_000_000u64)];
        for index in 0..300 {
            coins.push((format!("dust{index}"), 1_000u64));
        }
        let (excluded, required, smallest) = consolidation_target(&coins, 15);
        // Dominant coin plus every dust coin beyond the batch cap are
        // excluded, so the selector (and its gas reserve) only ever sees
        // this batch's coins.
        assert_eq!(excluded.len(), 286);
        assert_eq!(excluded[0], "huge");
        assert_eq!(excluded[1], "dust15");
        assert_eq!(required, 15_000);
        assert_eq!(smallest, 1_000);
    }
}
