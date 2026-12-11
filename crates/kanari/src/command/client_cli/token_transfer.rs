// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::command::client_cli::amount::parse_human_amount;
use crate::command::common::{
    check_node_connection, get_rpc_endpoint, get_sender_for_tx, load_wallet_for, normalize_addr,
    resolve_sender, resolve_transaction_gas,
};
use crate::command::rpc_helpers::{
    should_wait_for_commit, sign_and_call_function, wait_for_transaction_commit,
};
use crate::command::tx_output::print_transaction_status;
use anyhow::{Context, Result, ensure};
use clap::Parser;
use kanari_rpc_api::{BuildNativeCoinConsolidationRequest, BuildTokenTransferRequest};
use kanari_rpc_client::RpcClient;
use std::time::Duration;

#[derive(Parser, Debug)]
pub struct TokenTransfer {
    #[arg(short, long)]
    pub from: Option<String>,
    #[arg(short, long)]
    pub to: String,
    #[arg(long)]
    pub token: String,
    #[arg(
        long,
        value_name = "AMOUNT",
        help = "Human token amount (e.g. 1.25); use mist:<integer> for raw base units"
    )]
    pub amount: String,
    /// Wallet password. If omitted, KANARI_WALLET_PASSWORD or the interactive prompt is used.
    #[arg(short, long)]
    pub password: Option<String>,
    #[clap(long = "rpc")]
    pub rpc_endpoint: Option<String>,
}

impl TokenTransfer {
    pub async fn execute(&self) -> Result<()> {
        let rpc = get_rpc_endpoint(self.rpc_endpoint.clone());
        let from_addr = resolve_sender(self.from.clone())?;
        let to_addr = normalize_addr(&self.to)?;
        let wallet = load_wallet_for(&from_addr, self.password.clone())?;
        let (gas_limit, gas_price) = resolve_transaction_gas(None, None);

        let client = RpcClient::new(&rpc);
        check_node_connection(&client, &rpc).await?;
        let amount = parse_human_amount(&client, &from_addr, &self.token, &self.amount).await?;
        ensure!(amount > 0, "--amount must be greater than zero");

        eprintln!("Transferring {} {} token...", self.amount, self.token);
        eprintln!("  Amount (base units): {}", amount);
        eprintln!("  From: {}", from_addr);
        eprintln!("  To: {}", to_addr);

        let sender_tagged = get_sender_for_tx(&wallet, &from_addr)?;

        let prepared = match client
            .build_token_transfer(BuildTokenTransferRequest {
                sender: sender_tagged.clone(),
                recipient: to_addr.clone(),
                token_type: self.token.clone(),
                amount,
                gas_limit,
                gas_price,
                execute_immediate: None,
            })
            .await
        {
            Ok(prepared) => prepared,
            Err(build_err) => {
                // No single coin covers the amount: fall back to the
                // consolidation builder with a recipient, which joins the
                // selected coins and pays in ONE transaction
                // (`pay::join_vec_and_pay`) instead of requiring a separate
                // consolidation transaction first.
                eprintln!(
                    "  Single-coin token transfer unavailable ({build_err:#}); trying atomic join+pay..."
                );
                let join_prepared = client
                    .build_native_coin_consolidation(BuildNativeCoinConsolidationRequest {
                        sender: sender_tagged.clone(),
                        required_amount: amount,
                        token_type: Some(self.token.clone()),
                        recipient: Some(to_addr.clone()),
                        amount: Some(amount),
                        excluded_object_ids: Vec::new(),
                        gas_limit,
                        gas_price,
                        execute_immediate: None,
                    })
                    .await
                    .map_err(|join_err| {
                        anyhow::anyhow!(
                            "Failed to build token transfer transaction: {:#}; join+pay also failed: {:#}",
                            build_err,
                            join_err
                        )
                    })?;
                eprintln!("  Gas Limit: {}", join_prepared.gas_limit);
                eprintln!("  Gas Price: {} Mist/gas", join_prepared.gas_price);

                submit_and_wait(&client, &wallet, join_prepared).await?;
                return Ok(());
            }
        };

        if let Some(object_inputs) = &prepared.object_inputs
            && let Some(primary) = object_inputs.first()
        {
            eprintln!("  Using coin object: {}", primary.object_ref.object_id);
        }
        if let Some(gas_payment) = &prepared.gas_payment
            && let Some(gas_object) = gas_payment.payment_objects.first()
        {
            eprintln!("  Gas payment object: {}", gas_object.object_id);
        }
        eprintln!("  Gas Limit: {}", prepared.gas_limit);
        eprintln!("  Gas Price: {} Mist/gas", prepared.gas_price);

        submit_and_wait(&client, &wallet, prepared).await
    }
}

/// Sign, submit, and wait for commit when needed. Shared by the single-coin
/// and join+pay paths above.
async fn submit_and_wait(
    client: &RpcClient,
    wallet: &kanari_crypto::wallet::Wallet,
    prepared: kanari_rpc_api::CallFunctionRequest,
) -> Result<()> {
    eprintln!("  Submitting transaction to node...");
    let status = sign_and_call_function(client, wallet, prepared)
        .await
        .context("Failed to submit transaction")?;

    print_transaction_status("  ", &status);
    if should_wait_for_commit(status.success, status.previewed, status.submitted, status.committed)
    {
        eprintln!("  Waiting for transaction commit...");
        let committed = wait_for_transaction_commit(
            client,
            &status.hash,
            Duration::from_secs(20),
            Duration::from_millis(400),
        )
        .await?;
        print_transaction_status("  Final: ", &committed);
    }
    Ok(())
}
