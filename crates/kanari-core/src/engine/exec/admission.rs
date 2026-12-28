// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Admission-time transaction validation and shape checking for the blockchain engine.
//! This module provides functionality for validating transactions at the admission stage, ensuring that they conform to the expected shape and constraints before being accepted into the mempool.
//! It includes checks for transaction size, object references, gas payment validity, and other protocol-specific rules to prevent malformed or invalid transactions from entering the system.
//! The validation process helps maintain the integrity of the blockchain by rejecting transactions that do not meet the required criteria, ensuring that only well-formed transactions are processed and executed.
//!
use super::{
    Context, KanariAddress, MAX_TRANSACTION_BYTES, MAX_TRANSACTION_GAS_LIMIT,
    MAX_TRANSACTION_OBJECTS, Result, Transaction, ensure, gas_price_is_valid, parse_type_tag,
};

impl super::BlockchainEngine {
    /// Reject malformed payloads at admission so they cannot occupy a mempool
    /// lane or later become zero-gas failed checkpoint effects.
    pub(crate) fn validate_transaction_admission_shape(&self, tx: &Transaction) -> Result<()> {
        self.validate_transaction_admission_shape_with_size(tx, bcs::serialized_size(tx)?)
    }

    pub(crate) fn validate_transaction_admission_shape_with_size(
        &self,
        tx: &Transaction,
        serialized_tx_bytes: usize,
    ) -> Result<()> {
        self.validate_transaction_admission_shape_inner(tx, serialized_tx_bytes, None)
    }

    /// Admission-batch variant: the caller parsed this sender once for the whole
    /// batch. Only the sender-address parse is skipped; every other check and
    /// error message is identical to the shared implementation.
    pub(crate) fn validate_transaction_admission_shape_with_parsed_sender(
        &self,
        tx: &Transaction,
        serialized_tx_bytes: usize,
        sender_address_valid: bool,
    ) -> Result<()> {
        self.validate_transaction_admission_shape_inner(
            tx,
            serialized_tx_bytes,
            Some(sender_address_valid),
        )
    }

    pub(super) fn validate_transaction_admission_shape_inner(
        &self,
        tx: &Transaction,
        serialized_tx_bytes: usize,
        sender_address_valid: Option<bool>,
    ) -> Result<()> {
        ensure!(
            serialized_tx_bytes <= MAX_TRANSACTION_BYTES,
            "Transaction exceeds {MAX_TRANSACTION_BYTES} byte admission limit"
        );
        let object_count = tx.object_inputs().len()
            + tx.gas_payment_ref().map_or(0, |payment| payment.payment_objects.len());
        ensure!(
            object_count <= MAX_TRANSACTION_OBJECTS,
            "Transaction references {object_count} objects, exceeding maximum {MAX_TRANSACTION_OBJECTS}"
        );
        // Object ids must canonicalize: storage and access tracking key by
        // the canonical full form, so a non-hex id can never resolve.
        // Rejecting at admission keeps every downstream canonicalization
        // infallible on execution paths. Duplicates are rejected too: two
        // parameters bound to the same object (same id listed twice) make
        // apply see a delete-and-recreate of one id, which aborts the
        // checkpoint.
        let mut seen_inputs = std::collections::HashSet::new();
        for input in &tx.object_inputs() {
            let canonical = kanari_types::object::canonical_object_id(&input.object_ref.object_id)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Object input id {} is not a valid hex object address",
                        input.object_ref.object_id
                    )
                })?;
            ensure!(
                seen_inputs.insert(canonical),
                "Duplicate object input {} in one transaction",
                input.object_ref.object_id
            );
        }
        if let Some(payment) = tx.gas_payment_ref() {
            let mut seen_payments = std::collections::HashSet::new();
            for payment_object in &payment.payment_objects {
                let canonical =
                    kanari_types::object::canonical_object_id(&payment_object.object_id)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Gas payment object id {} is not a valid hex object address",
                                payment_object.object_id
                            )
                        })?;
                ensure!(
                    seen_payments.insert(canonical),
                    "Duplicate gas payment object {}",
                    payment_object.object_id
                );
            }
            // Apply settles the fee against a single gas object; multiple
            // payment objects are rejected at the RPC boundary and must not
            // slip in through gossip (apply would abort the checkpoint).
            ensure!(
                payment.payment_objects.len() <= 1,
                "Transaction declares {} gas payment objects; at most one is supported",
                payment.payment_objects.len()
            );
            // The executor settles against the protocol-fixed table, so a
            // wallet-pinned price version newer or stale relative to it must
            // never reach the mempool. `None` is treated as the current fixed
            // version for transactions without an explicit version.
            let table = kanari_types::gas_market::GasPriceTable::protocol();
            if let Err(error) = table.check_version(payment.price_version) {
                anyhow::bail!("Invalid gas price version: {error}");
            }
        }
        ensure!(
            tx.gas_limit() <= MAX_TRANSACTION_GAS_LIMIT,
            "Transaction gas limit {} exceeds protocol maximum {}",
            tx.gas_limit(),
            MAX_TRANSACTION_GAS_LIMIT
        );
        let gas_coin = kanari_adapter::tx_gas_coin_type(tx);
        ensure!(
            kanari_adapter::is_supported_gas_coin_type(&gas_coin),
            "Unsupported gas coin type: {gas_coin}"
        );
        // Backend fast-path transfers/burns must move a non-zero amount,
        // mirroring the Move coin module's EZERO_AMOUNT rule. Zero-amount
        // requests are client bugs, never valid state transitions.
        if let Some(native_call) = tx.native_call() {
            let amount = match native_call {
                kanari_types::transaction::NativeCall::Transfer { amount, .. }
                | kanari_types::transaction::NativeCall::Burn { amount } => amount,
            };
            ensure!(amount > 0, "Native transfer/burn amount must be non-zero");
        }
        match sender_address_valid {
            None => {
                KanariAddress::parse_to_account_address(tx.sender_address())
                    .context("Invalid transaction sender address")?;
            }
            Some(true) => {}
            Some(false) => anyhow::bail!("Invalid transaction sender address"),
        }

        if let Transaction::ExecuteFunction { module, type_args, .. } = tx {
            let mut parts = module.split("::");
            let address = parts.next().filter(|part| !part.is_empty()).ok_or_else(|| {
                anyhow::anyhow!("Invalid module format. Expected: address::module")
            })?;
            let module_name = parts.next().filter(|part| !part.is_empty()).ok_or_else(|| {
                anyhow::anyhow!("Invalid module format. Expected: address::module")
            })?;
            anyhow::ensure!(
                parts.next().is_none(),
                "Invalid module format. Expected: address::module"
            );
            KanariAddress::parse_to_account_address(address)
                .context("Invalid entry-function module address")?;
            move_core_types::identifier::Identifier::new(module_name)
                .context("Invalid entry-function module name")?;
            for type_arg in type_args {
                parse_type_tag(type_arg).ok_or_else(|| anyhow::anyhow!("Invalid type argument"))?;
            }
        }
        if let Transaction::Programmable { commands, .. } = tx {
            ensure!(
                !commands.is_empty(),
                "Programmable transaction must contain at least one command"
            );
            ensure!(
                commands.len() <= kanari_types::transaction::MAX_PTB_COMMANDS,
                "Programmable transaction exceeds {} commands",
                kanari_types::transaction::MAX_PTB_COMMANDS
            );
            let total_declared_inputs: usize =
                commands.iter().map(|command| command.object_inputs().len()).sum();
            for (command_index, command) in commands.iter().enumerate() {
                match command {
                    kanari_types::transaction::PtbCommand::MoveCall(call) => {
                        KanariAddress::parse_to_account_address(&call.package)
                            .context("Invalid PTB command package address")?;
                        move_core_types::identifier::Identifier::new(call.module.as_str())
                            .context("Invalid PTB command module name")?;
                        move_core_types::identifier::Identifier::new(call.function.as_str())
                            .context("Invalid PTB command function name")?;
                        for type_arg in &call.type_args {
                            parse_type_tag(type_arg).ok_or_else(|| {
                                anyhow::anyhow!("Invalid PTB command type argument")
                            })?;
                        }
                    }
                    kanari_types::transaction::PtbCommand::TransferObjects { objects, .. } => {
                        ensure!(
                            !objects.is_empty(),
                            "PTB TransferObjects requires at least one object"
                        );
                    }
                    kanari_types::transaction::PtbCommand::SplitCoins { amounts, .. } => {
                        ensure!(!amounts.is_empty(), "PTB SplitCoins requires at least one amount");
                    }
                    kanari_types::transaction::PtbCommand::MergeCoins { sources, .. } => {
                        ensure!(
                            !sources.is_empty(),
                            "PTB MergeCoins requires at least one source coin"
                        );
                    }
                    kanari_types::transaction::PtbCommand::Publish {
                        modules,
                        dependencies,
                        ..
                    }
                    | kanari_types::transaction::PtbCommand::Upgrade {
                        modules,
                        dependencies,
                        ..
                    } => {
                        ensure!(
                            !modules.is_empty(),
                            "PTB Publish/Upgrade requires at least one module"
                        );
                        for dependency in dependencies {
                            KanariAddress::parse_to_account_address(dependency)
                                .context("Invalid PTB publish dependency address")?;
                        }
                        for module in modules {
                            move_core_types::identifier::Identifier::new(
                                module.module_name.as_str(),
                            )
                            .context("Invalid PTB publish module name")?;
                            ensure!(
                                !module.module_bytes.is_empty(),
                                "PTB publish module {} has empty bytecode",
                                module.module_name
                            );
                        }
                    }
                    kanari_types::transaction::PtbCommand::MakeMoveVec { .. } => {}
                }
                // Native commands bypass VM object-binding ownership checks,
                // so a pre-existing object named by a bare Pure address must
                // be declared as a mutable input on this command. The
                // executor enforces the same rule at execution time; rejecting
                // here keeps invalid blocks out of the mempool entirely.
                let native_object_args: Vec<&kanari_types::transaction::PtbArg> = match command {
                    kanari_types::transaction::PtbCommand::TransferObjects { objects, .. } => {
                        objects.iter().collect()
                    }
                    kanari_types::transaction::PtbCommand::SplitCoins { coin, .. } => {
                        vec![coin]
                    }
                    kanari_types::transaction::PtbCommand::MergeCoins {
                        destination,
                        sources,
                        ..
                    } => std::iter::once(destination).chain(sources.iter()).collect(),
                    _ => Vec::new(),
                };
                if !native_object_args.is_empty() {
                    let mut declared_mutable: Vec<String> = Vec::new();
                    for input in command.object_inputs().iter().filter(|input| input.mutable) {
                        let canonical =
                            kanari_types::object::canonical_object_id(&input.object_ref.object_id)
                                .with_context(|| {
                                    format!(
                                        "PTB declared input object id {} is not a valid address",
                                        input.object_ref.object_id
                                    )
                                })?;
                        declared_mutable.push(canonical);
                    }
                    for arg in native_object_args {
                        if let kanari_types::transaction::PtbArg::Pure(bytes) = arg
                            && bytes.len() == 32
                        {
                            let object_id = kanari_types::object::object_id_from_address_bytes(
                                bytes,
                            )
                            .context("PTB native command object arg is not a valid address")?;
                            ensure!(
                                declared_mutable.contains(&object_id),
                                "PTB native command object {object_id} must be declared as a mutable object input"
                            );
                        }
                    }
                }
                for arg in command.all_args() {
                    match arg {
                        &kanari_types::transaction::PtbArg::CreatedObject {
                            command: src, ..
                        } => {
                            ensure!(
                                (src as usize) < command_index,
                                "PTB CreatedObject ref must point to an earlier command"
                            );
                        }
                        &kanari_types::transaction::PtbArg::Result { command: src, .. } => {
                            ensure!(
                                (src as usize) < command_index,
                                "PTB Result ref must point to an earlier command"
                            );
                        }
                        &kanari_types::transaction::PtbArg::NestedResult {
                            command: src, ..
                        } => {
                            ensure!(
                                (src as usize) < command_index,
                                "PTB NestedResult ref must point to an earlier command"
                            );
                        }
                        &kanari_types::transaction::PtbArg::Input(index) => {
                            ensure!(
                                (index as usize) < total_declared_inputs,
                                "PTB Input ref {index} out of range"
                            );
                        }
                        kanari_types::transaction::PtbArg::GasCoin => {}
                        kanari_types::transaction::PtbArg::Pure(_) => {}
                    }
                }
            }
        }
        ensure!(tx.gas_limit() > 0, "Transaction gas limit must be non-zero");
        ensure!(
            gas_price_is_valid(tx.gas_price()),
            "Transaction gas price {} is not valid for the active gas model ({}); minimum is 1 Mist",
            tx.gas_price(),
            kanari_types::gas::GAS_MODEL,
        );
        ensure!(
            tx.gas_price() <= kanari_types::gas::MAX_GAS_PRICE,
            "Transaction gas price {} exceeds the maximum {}",
            tx.gas_price(),
            kanari_types::gas::MAX_GAS_PRICE,
        );
        Ok(())
    }
}
