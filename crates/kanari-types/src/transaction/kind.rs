// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::gas_coin::GasModule;
use crate::object::object_id_for_address;
use kanari_crypto::hash_data_blake3;
use move_core_types::account_address::AccountAddress;
use serde::{Deserialize, Serialize};
use tracing::error;

use super::{
    GasPayment, NativeCall, ObjectInput, ObjectOwnerKind, ObjectRef, PtbCommand, PublishedModule,
};

/// Transaction types in Kanari blockchain
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Transaction {
    /// Publish a Move module
    PublishModule {
        sender: String,
        module_bytes: Vec<u8>,
        module_name: String,
        gas_payment: Option<GasPayment>,
        gas_limit: u64,
        gas_price: u64,
    },
    /// Publish a Move package as one atomic transaction.
    PublishPackage {
        sender: String,
        modules: Vec<PublishedModule>,
        gas_payment: Option<GasPayment>,
        gas_limit: u64,
        gas_price: u64,
    },
    /// Upgrade an existing Move module.
    UpgradeModule {
        sender: String,
        module_bytes: Vec<u8>,
        module_name: String,
        gas_payment: Option<GasPayment>,
        gas_limit: u64,
        gas_price: u64,
    },
    /// Upgrade an existing Move package as one atomic transaction.
    UpgradePackage {
        sender: String,
        modules: Vec<PublishedModule>,
        gas_payment: Option<GasPayment>,
        gas_limit: u64,
        gas_price: u64,
    },
    /// Execute a Move function
    ExecuteFunction {
        sender: String,
        module: String,
        function: String,
        type_args: Vec<String>,
        args: Vec<Vec<u8>>,
        object_inputs: Vec<ObjectInput>,
        gas_payment: Option<GasPayment>,
        gas_limit: u64,
        gas_price: u64,
    },
    /// Programmable transaction block (PTB v1): a sequence of Move calls
    /// executed atomically as one transaction. Appended last so existing
    /// variant discriminants (and persisted BCS) are unchanged.
    ///
    /// Each command declares its own object inputs and full positional args.
    /// Later commands may reference objects created by earlier commands via
    /// `PtbArg::CreatedObject`, return values via `PtbArg::Result`, and
    /// vector elements via `PtbArg::NestedResult`. Publish/upgrade commands
    /// are not part of the block language; publish with the standalone
    /// package transactions instead.
    Programmable {
        sender: String,
        commands: Vec<PtbCommand>,
        gas_payment: Option<GasPayment>,
        gas_limit: u64,
        gas_price: u64,
    },
}

impl Transaction {
    pub fn hash(&self) -> Vec<u8> {
        let serialized = match bcs::to_bytes(self) {
            Ok(b) => b,
            Err(e) => {
                error!("Failed to serialize Transaction for hashing: {}", e);
                Vec::new()
            }
        };
        hash_data_blake3(&serialized)
    }

    /// Hash transaction bytes that were already serialized from this value.
    /// Callers on hot paths use this to avoid serializing the same transaction
    /// multiple times for hashing and size accounting.
    #[must_use]
    pub fn hash_from_serialized(serialized: &[u8]) -> Vec<u8> {
        hash_data_blake3(serialized)
    }

    pub fn sender(&self) -> &str {
        match self {
            Transaction::PublishModule { sender, .. }
            | Transaction::PublishPackage { sender, .. }
            | Transaction::UpgradeModule { sender, .. }
            | Transaction::UpgradePackage { sender, .. } => sender,
            Transaction::ExecuteFunction { sender, .. } => sender,
            Transaction::Programmable { sender, .. } => sender,
        }
    }

    pub fn sender_address(&self) -> &str {
        self.sender()
    }

    pub fn gas_limit(&self) -> u64 {
        match self {
            Transaction::PublishModule { gas_limit, .. }
            | Transaction::PublishPackage { gas_limit, .. }
            | Transaction::UpgradeModule { gas_limit, .. }
            | Transaction::UpgradePackage { gas_limit, .. } => *gas_limit,
            Transaction::ExecuteFunction { gas_limit, .. } => *gas_limit,
            Transaction::Programmable { gas_limit, .. } => *gas_limit,
        }
    }

    pub fn gas_price(&self) -> u64 {
        match self {
            Transaction::PublishModule { gas_price, .. }
            | Transaction::PublishPackage { gas_price, .. }
            | Transaction::UpgradeModule { gas_price, .. }
            | Transaction::UpgradePackage { gas_price, .. } => *gas_price,
            Transaction::ExecuteFunction { gas_price, .. } => *gas_price,
            Transaction::Programmable { gas_price, .. } => *gas_price,
        }
    }

    /// Get conflict keys for this transaction.
    /// Transactions with overlapping conflict keys must be executed sequentially.
    pub fn get_conflict_keys(&self) -> Vec<String> {
        let object_access_keys = self.object_access_keys();
        self.get_conflict_keys_with_object_keys(&object_access_keys)
    }

    /// Same conflict keys as [`Self::get_conflict_keys`], reusing object keys the
    /// caller already computed for access-lane accounting. Ordering and spelling
    /// of every key are unchanged.
    pub fn get_conflict_keys_with_object_keys(&self, object_access_keys: &[String]) -> Vec<String> {
        let mut keys = Vec::new();

        if !object_access_keys.is_empty() {
            keys.extend(object_access_keys.iter().cloned());
        }

        match self {
            Transaction::ExecuteFunction { args, .. }
                if keys.is_empty() && self.native_call().is_some() =>
            {
                for arg in args {
                    if arg.len() == 32
                        && let Ok(addr) = AccountAddress::from_bytes(arg)
                    {
                        keys.push(format!("object:{}", object_id_for_address(&addr)));
                        continue;
                    }

                    // 2. Extract String from Argument (support both BCS String and Raw UTF-8)
                    let parsed_string = bcs::from_bytes::<String>(arg)
                        .or_else(|_| std::str::from_utf8(arg).map(|s| s.to_string()));

                    if let Ok(s) = parsed_string {
                        let s_trim = s.trim();

                        // Force add 0x prefix if missing
                        let hex_str = if !s_trim.starts_with("0x") {
                            format!("0x{}", s_trim)
                        } else {
                            s_trim.to_string()
                        };

                        // Use from_hex_literal to handle length and convert to Lowercase
                        if let Ok(addr) = AccountAddress::from_hex_literal(&hex_str) {
                            keys.push(format!("object:{}", object_id_for_address(&addr)));
                        }
                    }
                }
            }
            Transaction::PublishModule { module_name, .. }
            | Transaction::UpgradeModule { module_name, .. } => {
                keys.push(format!("module:{}", module_name));
            }
            Transaction::PublishPackage { modules, .. }
            | Transaction::UpgradePackage { modules, .. } => {
                keys.extend(modules.iter().map(|module| format!("module:{}", module.module_name)));
            }
            Transaction::ExecuteFunction { .. } | Transaction::Programmable { .. } => {}
        }
        keys.sort();
        keys.dedup();
        keys
    }

    pub fn object_inputs(&self) -> Vec<ObjectInput> {
        match self {
            Transaction::Programmable { commands, .. } => commands
                .iter()
                .flat_map(|command| command.object_inputs().iter().cloned())
                .collect(),
            _ => self.object_inputs_ref().to_vec(),
        }
    }

    /// Borrowed object inputs for hot admission paths that only read metadata.
    /// Programmable transactions carry per-command inputs with no single
    /// contiguous slice, so this returns `&[]` for them; callers that need
    /// the union use [`Self::object_inputs`] or [`Self::object_access_keys`].
    pub fn object_inputs_ref(&self) -> &[ObjectInput] {
        match self {
            Transaction::ExecuteFunction { object_inputs, .. } => object_inputs.as_slice(),
            Transaction::PublishModule { .. }
            | Transaction::PublishPackage { .. }
            | Transaction::UpgradeModule { .. }
            | Transaction::UpgradePackage { .. }
            | Transaction::Programmable { .. } => &[],
        }
    }

    /// Borrowed gas payment for hot admission paths that only read metadata.
    pub fn gas_payment_ref(&self) -> Option<&GasPayment> {
        match self {
            Transaction::ExecuteFunction { gas_payment, .. }
            | Transaction::PublishModule { gas_payment, .. }
            | Transaction::PublishPackage { gas_payment, .. }
            | Transaction::UpgradeModule { gas_payment, .. }
            | Transaction::UpgradePackage { gas_payment, .. }
            | Transaction::Programmable { gas_payment, .. } => gas_payment.as_ref(),
        }
    }

    /// Non-cloning shared-input probe for hot-path eligibility checks.
    pub fn has_shared_object_input(&self) -> bool {
        match self {
            Transaction::ExecuteFunction { object_inputs, .. } => object_inputs
                .iter()
                .any(|input| matches!(input.owner, Some(ObjectOwnerKind::Shared { .. }))),
            Transaction::Programmable { commands, .. } => commands
                .iter()
                .flat_map(|command| command.object_inputs().iter())
                .any(|input| matches!(input.owner, Some(ObjectOwnerKind::Shared { .. }))),
            _ => false,
        }
    }

    pub fn gas_payment(&self) -> Option<GasPayment> {
        match self {
            Transaction::ExecuteFunction { gas_payment, .. } => gas_payment.clone(),
            Transaction::PublishModule { gas_payment, .. }
            | Transaction::PublishPackage { gas_payment, .. }
            | Transaction::UpgradeModule { gas_payment, .. }
            | Transaction::UpgradePackage { gas_payment, .. }
            | Transaction::Programmable { gas_payment, .. } => gas_payment.clone(),
        }
    }

    pub fn requires_strict_object_metadata(&self) -> bool {
        matches!(
            self,
            Transaction::ExecuteFunction { .. }
                | Transaction::PublishModule { .. }
                | Transaction::PublishPackage { .. }
                | Transaction::UpgradeModule { .. }
                | Transaction::UpgradePackage { .. }
                | Transaction::Programmable { .. }
        )
    }

    pub fn object_access_keys(&self) -> Vec<String> {
        // Sui-style conflict identity: object reference = id + version.
        // Access role must not create a separate namespace, otherwise
        // read/write and gas/input aliases look disjoint.
        let mut keys = match self {
            Transaction::Programmable { commands, .. } => commands
                .iter()
                .flat_map(|command| command.object_inputs().iter())
                .map(|input| {
                    format!("object:{}:{}", input.object_ref.object_id, input.object_ref.version)
                })
                .collect::<Vec<_>>(),
            _ => self
                .object_inputs_ref()
                .iter()
                .map(|input| {
                    format!("object:{}:{}", input.object_ref.object_id, input.object_ref.version)
                })
                .collect::<Vec<_>>(),
        };

        if let Some(gas_payment) = self.gas_payment_ref() {
            keys.extend(
                gas_payment
                    .payment_objects
                    .iter()
                    .map(|payment| format!("object:{}:{}", payment.object_id, payment.version)),
            );
        }

        keys.sort();
        keys.dedup();
        keys
    }

    pub fn primary_access_key(&self) -> String {
        use super::access_keys::PreferredAccess;
        match super::access_keys::preferred_access(self) {
            PreferredAccess::MutObject(input) => {
                format!("mut:object:{}:{}", input.object_ref.object_id, input.object_ref.version)
            }
            PreferredAccess::Object(input) => {
                format!("ro:object:{}:{}", input.object_ref.object_id, input.object_ref.version)
            }
            PreferredAccess::GasPayment(payment) => {
                format!("mut:gas:{}:{}", payment.object_id, payment.version)
            }
            PreferredAccess::Owner(sender) => format!("owner:{sender}"),
        }
    }

    /// Congestion key for the hot object touched by this transaction.
    pub fn congestion_access_key(&self) -> String {
        use super::access_keys::PreferredAccess;
        match super::access_keys::preferred_access(self) {
            PreferredAccess::MutObject(input) | PreferredAccess::Object(input) => {
                format!("object:{}:{}", input.object_ref.object_id, input.object_ref.version)
            }
            PreferredAccess::GasPayment(payment) => {
                format!("object:{}:{}", payment.object_id, payment.version)
            }
            PreferredAccess::Owner(sender) => format!("owner:{sender}"),
        }
    }

    pub fn native_call(&self) -> Option<NativeCall> {
        let Transaction::ExecuteFunction { module, function, args, object_inputs, .. } = self
        else {
            return None;
        };

        if module.as_str() != GasModule::MODULE_PATH {
            return None;
        }

        match function.as_str() {
            function_name
                if function_name == GasModule::function_names().transfer && args.len() >= 3 =>
            {
                // The ABI carries the authoritative coin address in args[0]. Object
                // inputs are not ordered, so using the first input can select the
                // wrong coin when callers include additional inputs.
                let coin_object_id = AccountAddress::from_bytes(args.first()?.as_slice())
                    .ok()
                    .map(|addr| object_id_for_address(&addr))?;
                // Keep the native fast path fail-closed: the ABI coin must be a
                // mutable object input. Other shapes go through full Move execution.
                if !object_inputs.iter().any(|input| {
                    input.mutable
                        && AccountAddress::from_hex_literal(&input.object_ref.object_id)
                            .map(|address| object_id_for_address(&address) == coin_object_id)
                            .unwrap_or(false)
                }) {
                    return None;
                }
                let amount = bcs::from_bytes::<u64>(args.get(1)?).ok()?;
                let recipient =
                    AccountAddress::from_bytes(args.get(2)?.as_slice()).ok()?.to_hex_literal();
                Some(NativeCall::Transfer { coin_object_id, recipient, amount })
            }
            function_name
                if function_name == GasModule::function_names().burn && !args.is_empty() =>
            {
                let amount = bcs::from_bytes::<u64>(args.last()?).ok()?;
                Some(NativeCall::Burn { amount })
            }
            _ => None,
        }
    }

    pub fn is_native_balance_call(&self) -> bool {
        self.native_call().is_some()
    }

    pub fn tx_type_label(&self) -> &'static str {
        if let Some(native_call) = self.native_call() {
            return native_call.tx_type_label();
        }

        let names = GasModule::function_names();
        match self {
            Transaction::PublishModule { .. } => "publish_module",
            Transaction::PublishPackage { .. } => "publish_package",
            Transaction::UpgradeModule { .. } => "upgrade_module",
            Transaction::UpgradePackage { .. } => "upgrade_package",
            Transaction::ExecuteFunction { module, function, .. }
                if module == &GasModule::module_path() && function == names.transfer =>
            {
                names.transfer
            }
            Transaction::ExecuteFunction { module, function, .. }
                if module == &GasModule::module_path() && function == names.burn =>
            {
                names.burn
            }
            Transaction::ExecuteFunction { .. } => "call",
            Transaction::Programmable { .. } => "programmable",
        }
    }

    /// Create an object-input KANARI Move transfer transaction with default gas settings.
    pub fn new_transfer(from: String, coin_object_ref: ObjectRef, to: String, amount: u64) -> Self {
        Self::new_transfer_with_gas(from, coin_object_ref, to, amount, 100_000, 1000)
    }

    pub fn new_transfer_with_gas(
        from: String,
        coin_object_ref: ObjectRef,
        to: String,
        amount: u64,
        gas_limit: u64,
        gas_price: u64,
    ) -> Self {
        Self::new_transfer_with_object_ref_and_gas(
            from,
            coin_object_ref,
            to,
            amount,
            gas_limit,
            gas_price,
        )
    }

    pub fn new_transfer_with_object_ref(
        from: String,
        coin_object_ref: ObjectRef,
        to: String,
        amount: u64,
    ) -> Self {
        Self::new_transfer_with_object_ref_and_gas(from, coin_object_ref, to, amount, 100_000, 1000)
    }

    pub fn new_transfer_with_object_ref_and_gas(
        from: String,
        coin_object_ref: ObjectRef,
        to: String,
        amount: u64,
        gas_limit: u64,
        gas_price: u64,
    ) -> Self {
        let coin_object_addr = AccountAddress::from_hex_literal(&coin_object_ref.object_id)
            .unwrap_or(AccountAddress::ZERO);
        let recipient_addr = AccountAddress::from_hex_literal(&to).unwrap_or(AccountAddress::ZERO);

        Self::ExecuteFunction {
            sender: from.clone(),
            module: GasModule::module_path(),
            function: GasModule::function_names().transfer.to_string(),
            type_args: vec![],
            args: vec![
                coin_object_addr.to_vec(),
                bcs::to_bytes(&amount).unwrap_or_default(),
                recipient_addr.to_vec(),
            ],
            object_inputs: vec![ObjectInput {
                object_ref: coin_object_ref.clone(),
                owner: Some(ObjectOwnerKind::AddressOwner(from.clone())),
                mutable: true,
            }],
            gas_payment: Some(GasPayment {
                payment_objects: vec![coin_object_ref],
                owner: from,
                budget: gas_limit,
                price: gas_price,
                coin_type: None,
                price_version: None,
            }),
            gas_limit,
            gas_price,
        }
    }

    /// Create a burn transaction with default gas settings
    pub fn new_burn(from: String, amount: u64) -> Self {
        Self::new_burn_with_gas(from, amount, 100_000, 1000)
    }

    pub fn new_burn_with_gas(from: String, amount: u64, gas_limit: u64, gas_price: u64) -> Self {
        Self::ExecuteFunction {
            sender: from.clone(),
            module: GasModule::module_path(),
            function: GasModule::function_names().burn.to_string(),
            type_args: vec![],
            args: vec![bcs::to_bytes(&amount).unwrap_or_default()],
            object_inputs: Vec::new(),
            gas_payment: Some(GasPayment {
                payment_objects: Vec::new(),
                owner: from,
                budget: gas_limit,
                price: gas_price,
                coin_type: None,
                price_version: None,
            }),
            gas_limit,
            gas_price,
        }
    }
}
