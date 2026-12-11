// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Submit a programmable transaction block (multi-call PTB) atomically.
//!
//! Two ways to describe the block:
//!
//! - `--file commands.json`: a JSON array in the RPC `PtbCommand` format
//!   (the same shape accepted by `kanari_buildProgrammableTransaction`):
//!   each entry is `{"MoveCall": {package, module, function, type_args, args,
//!   object_inputs}}`, `{"TransferObjects": {objects, address, object_inputs}}`,
//!   `{"SplitCoins": {coin, amounts, object_inputs}}`,
//!   `{"MergeCoins": {destination, sources, object_inputs}}`,
//!   `{"MakeMoveVec": {elements, object_inputs}}`,
//!   `{"Publish": {modules: [{module_name, module_bytes}], object_inputs}}`, or
//!   `{"Upgrade": {modules: [{module_name, module_bytes}], object_inputs}}`.
//!   Arguments are
//!   `{"Pure": [...bytes]}`, `{"CreatedObject": {"command": n, "index": m}}`,
//!   `{"Result": {"command": n, "index": m}}`, or
//!   `{"NestedResult": {"command": n, "result": r, "index": m}}`.
//!   In `object_inputs` you may also put a bare object id string; the CLI
//!   resolves it to a full input (version/digest/owner) via RPC.
//! - `--coin <id> --pay <recipient:amount> ...`: split one coin into one
//!   payment coin per recipient and transfer them, all in a single atomic
//!   block, without writing JSON at all.
//!
//! Sender and gas payment are filled in by the CLI / RPC builder; all
//! commands execute atomically or not at all.

use crate::command::client_cli::tx_submit::{resolve_tx, wait_for_commit_if_needed};
use crate::command::rpc_helpers::{object_input_from_object_id, sign_and_submit_programmable};
use crate::command::tx_output::print_transaction_status;
use anyhow::{Context, Result, ensure};
use clap::Parser;
use kanari_rpc_api::BuildProgrammableTransactionRequest;
use kanari_rpc_client::RpcClient;
use kanari_types::transaction::{
    MAX_PTB_COMMANDS, ObjectInput, PtbBuilder, PtbBuilderArg, PtbCommand,
};
use move_core_types::account_address::AccountAddress;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Parser, Debug)]
pub struct Ptb {
    /// JSON file containing the PTB commands as an array of `PtbCommand`
    /// (omit when using --coin/--pay)
    #[arg(long)]
    pub file: Option<PathBuf>,
    /// Coin object id to split payments from (used with --pay)
    #[arg(long)]
    pub coin: Option<String>,
    /// One payment per flag: `<recipient>:<amount>` (repeatable, used with --coin)
    #[arg(long = "pay")]
    pub pay: Vec<String>,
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
    /// Build and validate the transaction through RPC, but do not sign or submit it
    #[arg(long)]
    pub dry_run: bool,
}

/// Parse one `--pay <recipient>:<amount>` spec. The amount is taken after
/// the last colon so tagged addresses (`Curve:0x...`) parse correctly.
fn parse_pay_spec(spec: &str) -> Result<(AccountAddress, u64)> {
    let (recipient, amount) = spec
        .rsplit_once(':')
        .with_context(|| format!("Invalid --pay value {spec:?} (expected <recipient>:<amount>)"))?;
    let recipient = AccountAddress::from_hex_literal(recipient)
        .with_context(|| format!("Invalid --pay recipient in {spec:?}"))?;
    let amount: u64 =
        amount.trim().parse().with_context(|| format!("Invalid --pay amount in {spec:?}"))?;
    ensure!(amount > 0, "Invalid --pay amount in {spec:?}: amount must be positive");
    Ok((recipient, amount))
}

/// Build the atomic multi-payment block with the shared `PtbBuilder`:
/// split the coin into one coin per payment, then transfer each created
/// coin to its recipient via the builder's result handles.
fn build_pay_commands(
    coin_input: ObjectInput,
    payments: &[(AccountAddress, u64)],
) -> Result<Vec<PtbCommand>> {
    ensure!(!payments.is_empty(), "at least one --pay payment is required");
    let mut builder = PtbBuilder::new("unused-sender");
    let coin_arg = PtbBuilderArg::object(coin_input)?;
    let payment_coins =
        builder.split_coins(coin_arg, payments.iter().map(|(_, amount)| *amount).collect());
    for (payment_coin, (recipient, _)) in payment_coins.into_iter().zip(payments.iter()) {
        builder.transfer_objects(vec![payment_coin], PtbBuilderArg::pure_address(recipient));
    }
    Ok(builder.into_commands())
}

/// Collect object-id shorthands used anywhere in `object_inputs` arrays.
fn collect_object_input_shorthands(value: &serde_json::Value, ids: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, entry) in map {
                if key == "object_inputs"
                    && let serde_json::Value::Array(inputs) = entry
                {
                    for input in inputs {
                        if let serde_json::Value::String(id) = input
                            && !ids.contains(id)
                        {
                            ids.push(id.clone());
                        }
                    }
                }
                collect_object_input_shorthands(entry, ids);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_object_input_shorthands(item, ids);
            }
        }
        _ => {}
    }
}

/// Replace object-id string shorthands in `object_inputs` arrays with the
/// resolved full `ObjectInput` values from `resolved`.
fn replace_object_input_shorthands(
    value: &mut serde_json::Value,
    resolved: &HashMap<String, ObjectInput>,
) -> Result<()> {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::Array(inputs)) = map.get_mut("object_inputs") {
                for input in inputs.iter_mut() {
                    if let serde_json::Value::String(id) = input {
                        let resolved_input = resolved.get(id).with_context(|| {
                            format!("No resolved object input for shorthand id {id}")
                        })?;
                        *input = serde_json::to_value(resolved_input)
                            .context("Failed to serialize resolved object input")?;
                    }
                }
            }
            for entry in map.values_mut() {
                replace_object_input_shorthands(entry, resolved)?;
            }
            Ok(())
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                replace_object_input_shorthands(item, resolved)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

impl Ptb {
    async fn load_commands(
        &self,
        client: &RpcClient,
        sender_normalized: &str,
    ) -> Result<Vec<PtbCommand>> {
        let pay_mode = self.coin.is_some() || !self.pay.is_empty();
        match (&self.file, pay_mode) {
            (Some(file), false) => {
                let commands_json = std::fs::read_to_string(file).with_context(|| {
                    format!("Failed to read PTB commands file {}", file.display())
                })?;
                let mut json: serde_json::Value = serde_json::from_str(&commands_json).context(
                    "Failed to parse PTB commands file (expected a JSON array of PtbCommand)",
                )?;

                // Resolve bare object-id shorthands in object_inputs via RPC
                // so authors do not have to copy version/digest by hand.
                let mut shorthand_ids = Vec::new();
                collect_object_input_shorthands(&json, &mut shorthand_ids);
                if !shorthand_ids.is_empty() {
                    let mut resolved = HashMap::new();
                    for id in &shorthand_ids {
                        let input =
                            object_input_from_object_id(client, id, Some(sender_normalized))
                                .await
                                .with_context(|| format!("Failed to resolve object input {id}"))?;
                        resolved.insert(id.clone(), input);
                    }
                    replace_object_input_shorthands(&mut json, &resolved)?;
                }

                let commands: Vec<PtbCommand> = serde_json::from_value(json).context(
                    "Failed to parse PTB commands file (expected a JSON array of PtbCommand)",
                )?;
                Ok(commands)
            }
            (None, true) => {
                let coin_id = self.coin.as_ref().context("--coin is required when using --pay")?;
                let mut payments = Vec::with_capacity(self.pay.len());
                for spec in &self.pay {
                    payments.push(parse_pay_spec(spec)?);
                }
                let coin_input =
                    object_input_from_object_id(client, coin_id, Some(sender_normalized))
                        .await
                        .with_context(|| format!("Failed to resolve --coin object {coin_id}"))?;
                build_pay_commands(coin_input, &payments)
            }
            (Some(_), true) => {
                anyhow::bail!("--file cannot be combined with --coin/--pay")
            }
            (None, false) => {
                anyhow::bail!("Either --file or --coin with at least one --pay is required")
            }
        }
    }

    pub async fn execute(&self) -> Result<()> {
        let (tx, client) = resolve_tx(
            self.from.clone(),
            self.password.clone(),
            self.rpc_endpoint.clone(),
            self.gas_limit,
            self.gas_price,
        )
        .await?;

        let commands = self.load_commands(&client, &tx.sender_normalized).await?;
        ensure!(
            !commands.is_empty() && commands.len() <= MAX_PTB_COMMANDS,
            "Programmable transaction must contain between 1 and {MAX_PTB_COMMANDS} commands"
        );

        let prepared = client
            .build_programmable_transaction(BuildProgrammableTransactionRequest {
                sender: tx.sender_tagged.clone(),
                commands,
                gas_limit: tx.gas_limit,
                gas_price: tx.gas_price,
                execute_immediate: Some(true),
            })
            .await
            .context("Failed to build programmable transaction")?;

        let command_count = prepared.commands.len();
        eprintln!("  PTB commands: {command_count}");
        eprintln!("  Gas Limit: {}", prepared.gas_limit);
        eprintln!("  Gas Price: {} Mist/gas", prepared.gas_price);
        if let Some(hash) = &prepared.transaction_hash {
            eprintln!("  Transaction hash: {hash}");
        }

        if self.dry_run {
            eprintln!("Dry run: programmable transaction built successfully, not submitted.");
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
    use kanari_types::transaction::{ObjectOwnerKind, ObjectRef, PtbArg};

    fn dummy_input(object_id: &str) -> ObjectInput {
        ObjectInput {
            object_ref: ObjectRef::new(object_id.to_string(), 7, "digest".to_string()),
            owner: Some(ObjectOwnerKind::AddressOwner("0x1".to_string())),
            mutable: true,
        }
    }

    #[test]
    fn parse_pay_spec_handles_plain_and_tagged_recipients() {
        let (recipient, amount) = parse_pay_spec(
            "0x00000000000000000000000000000000000000000000000000000000000000aa:42000",
        )
        .unwrap();
        assert_eq!(amount, 42_000);
        assert_eq!(
            recipient,
            AccountAddress::from_hex_literal(
                "0x00000000000000000000000000000000000000000000000000000000000000aa"
            )
            .unwrap()
        );

        let (tagged_amount_recipient, tagged_amount) = parse_pay_spec("0x2:7").unwrap();
        assert_eq!(tagged_amount, 7);
        assert_eq!(tagged_amount_recipient, AccountAddress::from_hex_literal("0x2").unwrap());
    }

    #[test]
    fn parse_pay_spec_rejects_bad_amounts() {
        assert!(parse_pay_spec("0x2").is_err());
        assert!(parse_pay_spec("0x2:0").is_err());
        assert!(parse_pay_spec("0x2:notanumber").is_err());
        assert!(parse_pay_spec("not-an-address:5").is_err());
    }

    #[test]
    fn build_pay_commands_splits_then_transfers_each_coin() {
        let coin_id = "0x0000000000000000000000000000000000000000000000000000000000000b01";
        let payments = vec![
            (AccountAddress::from_hex_literal("0xaa").unwrap(), 100_000u64),
            (AccountAddress::from_hex_literal("0xbb").unwrap(), 200_000u64),
        ];
        let commands = build_pay_commands(dummy_input(coin_id), &payments).unwrap();
        assert_eq!(commands.len(), 3);
        match &commands[0] {
            PtbCommand::SplitCoins { coin, amounts, object_inputs } => {
                assert_eq!(amounts.len(), 2);
                assert_eq!(amounts[0], PtbArg::pure_u64(100_000));
                assert_eq!(amounts[1], PtbArg::pure_u64(200_000));
                assert!(matches!(coin, PtbArg::Pure(bytes) if bytes.len() == 32));
                assert_eq!(object_inputs.len(), 1);
            }
            other => panic!("expected SplitCoins first, got {other:?}"),
        }
        for (index, command) in commands[1..].iter().enumerate() {
            match command {
                PtbCommand::TransferObjects { objects, .. } => {
                    assert_eq!(
                        objects[0],
                        PtbArg::NestedResult { command: 0, result: 0, index: index as u16 }
                    );
                }
                other => panic!("expected TransferObjects, got {other:?}"),
            }
        }
    }

    #[test]
    fn object_input_shorthand_resolution_replaces_only_string_entries() {
        let mut json = serde_json::json!([{
            "SplitCoins": {
                "coin": {"Pure": [1, 2, 3]},
                "amounts": [],
                "object_inputs": ["0xabc", {"object_ref": {"object_id": "0xdef", "version": 1, "digest": "d"}, "owner": null, "mutable": false}]
            }
        }]);
        let mut ids = Vec::new();
        collect_object_input_shorthands(&json, &mut ids);
        assert_eq!(ids, vec!["0xabc".to_string()]);

        let mut resolved = HashMap::new();
        resolved.insert("0xabc".to_string(), dummy_input("0xabc"));
        replace_object_input_shorthands(&mut json, &resolved).unwrap();
        let inputs = &json[0]["SplitCoins"]["object_inputs"];
        assert_eq!(inputs[0]["object_ref"]["object_id"], "0xabc");
        assert_eq!(inputs[0]["object_ref"]["version"], 7);
        assert_eq!(inputs[1]["object_ref"]["object_id"], "0xdef", "full entries stay untouched");

        // Missing resolution is an error, not a silent pass-through.
        let missing = HashMap::new();
        let mut json2 = serde_json::json!([{"SplitCoins": {"object_inputs": ["0xmissing"]}}]);
        assert!(replace_object_input_shorthands(&mut json2, &missing).is_err());
    }
}
