// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Programmable transaction block (PTB) types: command and argument
//! vocabularies for `Transaction::Programmable`, kept apart from the
//! transaction-kind dispatch in `kind` so the block language can evolve
//! without touching every other transaction variant.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::{ObjectInput, PublishedModule};

/// Maximum number of commands in one programmable transaction block.
pub const MAX_PTB_COMMANDS: usize = 256;

/// One argument in a programmable transaction command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[must_use]
pub enum PtbArg {
    /// Raw BCS bytes for one positional argument (object parameters carry
    /// their 32-byte address, exactly like `ExecuteFunction::args`).
    Pure(Vec<u8>),
    /// Reference an object created by an earlier command in the same block:
    /// `command` is the producing command index and `index` the position in
    /// its newly-created-objects list (changeset order, excluding mutations
    /// of pre-existing working-state objects and gas fee coins).
    /// Resolves to the created object's address bytes, and the executor
    /// synthesizes its object input from the working state.
    CreatedObject { command: u16, index: u16 },
    /// Reference the `index`-th return value of an earlier command (Sui-style
    /// `Result`). Resolves to that value's raw BCS bytes. When the return
    /// value is an object created by that command, it resolves to the
    /// object's address bytes instead and the executor synthesizes its
    /// object input from the working state.
    Result { command: u16, index: u16 },
    /// Reference element `index` of the vector return value `result` of an
    /// earlier command (Sui-style `NestedResult`), e.g. one coin of a
    /// `vector<Coin<T>>` returned by `coin::divide_into_n`. The vector must
    /// consist of fixed-size elements (the executor infers the element size
    /// from the encoded length); object elements resolve like `Result`.
    NestedResult { command: u16, result: u16, index: u16 },
    /// Reference an object input declared somewhere in this block by its
    /// index into the flattened `object_inputs` across all commands (in
    /// declaration order) — the tx-level shared-input spelling. This is
    /// how one declared object is reused by several commands without
    /// re-declaring it (the executor re-syncs its ref from the working
    /// state, like other declared inputs).
    Input(u16),
    /// Reference the transaction's gas payment coin (first payment
    /// object), Sui-style `tx.gasCoin`. Resolves to its address and
    /// synthesizes its object input like other object references.
    GasCoin,
}

/// One step of a programmable transaction block, mirroring Sui's PTB command
/// kinds that Kanari's Move-only executor can support directly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[must_use]
pub enum PtbCommand {
    /// A single Move call (see [`PtbMoveCall`]).
    MoveCall(PtbMoveCall),
    /// Transfer `objects` to `address`, executed natively by the executor
    /// (owner change on the working state, no Move call).
    TransferObjects { objects: Vec<PtbArg>, address: PtbArg, object_inputs: Vec<ObjectInput> },
    /// Split `coin` into one new coin per entry in `amounts`, executed
    /// natively. The command's result is a `vector<Coin<T>>` BCS value in
    /// amounts order, consumable via `NestedResult` (or the created coins
    /// via `CreatedObject`).
    SplitCoins { coin: PtbArg, amounts: Vec<PtbArg>, object_inputs: Vec<ObjectInput> },
    /// Merge every coin in `sources` into `destination`, executed natively.
    /// Sources are deleted after their balances move.
    MergeCoins { destination: PtbArg, sources: Vec<PtbArg>, object_inputs: Vec<ObjectInput> },
    /// Build a `vector<T>` BCS value from `elements`; the command produces
    /// no state change, only the vector as its single return value.
    MakeMoveVec { elements: Vec<PtbArg>, object_inputs: Vec<ObjectInput> },
    /// Publish a package from `modules`, executed as a synthetic
    /// `PublishPackage` transaction inside the block (same semantics as
    /// the standalone publish). Objects the publish creates (package,
    /// upgrade capability) are reachable from later commands via
    /// `CreatedObject` indices in changeset order.
    Publish {
        modules: Vec<PublishedModule>,
        dependencies: Vec<String>,
        object_inputs: Vec<ObjectInput>,
    },
    /// Upgrade a previously published package from `modules`, executed as
    /// a synthetic `UpgradePackage` transaction inside the block (same
    /// semantics and policy checks as the standalone upgrade).
    Upgrade {
        modules: Vec<PublishedModule>,
        dependencies: Vec<String>,
        object_inputs: Vec<ObjectInput>,
    },
}

impl PtbCommand {
    /// Object inputs declared upfront for this command (union semantics are
    /// the caller's job, exactly like `PtbMoveCall::object_inputs`).
    pub fn object_inputs(&self) -> &[ObjectInput] {
        match self {
            PtbCommand::MoveCall(call) => call.object_inputs.as_slice(),
            PtbCommand::TransferObjects { object_inputs, .. }
            | PtbCommand::SplitCoins { object_inputs, .. }
            | PtbCommand::MergeCoins { object_inputs, .. }
            | PtbCommand::MakeMoveVec { object_inputs, .. }
            | PtbCommand::Publish { object_inputs, .. }
            | PtbCommand::Upgrade { object_inputs, .. } => object_inputs.as_slice(),
        }
    }

    /// Every `PtbArg` this command consumes, in evaluation order.
    pub fn all_args(&self) -> Vec<&PtbArg> {
        match self {
            PtbCommand::MoveCall(call) => call.args.iter().collect(),
            PtbCommand::TransferObjects { objects, address, .. } => {
                objects.iter().chain(std::iter::once(address)).collect()
            }
            PtbCommand::SplitCoins { coin, amounts, .. } => {
                std::iter::once(coin).chain(amounts.iter()).collect()
            }
            PtbCommand::MergeCoins { destination, sources, .. } => {
                std::iter::once(destination).chain(sources.iter()).collect()
            }
            PtbCommand::MakeMoveVec { elements, .. } => elements.iter().collect(),
            PtbCommand::Publish { .. } | PtbCommand::Upgrade { .. } => Vec::new(),
        }
    }

    /// Mutable counterpart of [`Self::all_args`], same evaluation order.
    pub fn all_args_mut(&mut self) -> Vec<&mut PtbArg> {
        match self {
            PtbCommand::MoveCall(call) => call.args.iter_mut().collect(),
            PtbCommand::TransferObjects { objects, address, .. } => {
                objects.iter_mut().chain(std::iter::once(address)).collect()
            }
            PtbCommand::SplitCoins { coin, amounts, .. } => {
                std::iter::once(coin).chain(amounts.iter_mut()).collect()
            }
            PtbCommand::MergeCoins { destination, sources, .. } => {
                std::iter::once(destination).chain(sources.iter_mut()).collect()
            }
            PtbCommand::MakeMoveVec { elements, .. } => elements.iter_mut().collect(),
            PtbCommand::Publish { .. } | PtbCommand::Upgrade { .. } => Vec::new(),
        }
    }
}

/// One Move call inside a programmable transaction block (PTB v1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[must_use]
pub struct PtbMoveCall {
    /// Package address (e.g. `0x2`).
    pub package: String,
    /// Module name (e.g. `pay`).
    pub module: String,
    pub function: String,
    pub type_args: Vec<String>,
    /// Full positional arguments in parameter order. Object parameters are
    /// additionally bound from `object_inputs` (or synthesized for
    /// `PtbArg::CreatedObject` references).
    pub args: Vec<PtbArg>,
    pub object_inputs: Vec<ObjectInput>,
}

impl PtbArg {
    /// BCS-encode a `u64` pure argument (the common amount shape).
    pub fn pure_u64(value: u64) -> Self {
        Self::Pure(bcs::to_bytes(&value).expect("u64 BCS encoding cannot fail"))
    }

    /// BCS-encode a `u128` pure argument.
    pub fn pure_u128(value: u128) -> Self {
        Self::Pure(bcs::to_bytes(&value).expect("u128 BCS encoding cannot fail"))
    }

    /// BCS-encode a `bool` pure argument.
    pub fn pure_bool(value: bool) -> Self {
        Self::Pure(bcs::to_bytes(&value).expect("bool BCS encoding cannot fail"))
    }

    /// BCS-encode a Move `String` pure argument.
    pub fn pure_string(value: &str) -> Self {
        Self::Pure(bcs::to_bytes(&value.to_string()).expect("string BCS encoding cannot fail"))
    }

    /// A pure argument carrying an address (object parameters and plain
    /// `address` parameters share this 32-byte BCS shape).
    pub fn pure_address(address: &move_core_types::account_address::AccountAddress) -> Self {
        Self::Pure(address.to_vec())
    }

    /// Wrap already-encoded BCS bytes as a pure argument.
    pub fn pure_bytes(bytes: Vec<u8>) -> Self {
        Self::Pure(bytes)
    }
}

impl PtbCommand {
    /// `TransferObjects` with no upfront declarations (pure-object
    /// references still need `object_inputs` when they name pre-existing
    /// objects — use the struct literal form for those).
    pub fn transfer_objects(objects: Vec<PtbArg>, address: PtbArg) -> Self {
        Self::TransferObjects { objects, address, object_inputs: Vec::new() }
    }

    /// `SplitCoins` splitting `coin` into one new coin per amount.
    pub fn split_coins(
        coin: PtbArg,
        amounts: Vec<PtbArg>,
        object_inputs: Vec<ObjectInput>,
    ) -> Self {
        Self::SplitCoins { coin, amounts, object_inputs }
    }

    /// `MergeCoins` merging every source into the destination coin.
    pub fn merge_coins(
        destination: PtbArg,
        sources: Vec<PtbArg>,
        object_inputs: Vec<ObjectInput>,
    ) -> Self {
        Self::MergeCoins { destination, sources, object_inputs }
    }

    /// `MakeMoveVec` building a vector value from `elements`.
    pub fn make_move_vec(elements: Vec<PtbArg>) -> Self {
        Self::MakeMoveVec { elements, object_inputs: Vec::new() }
    }
}

/// An argument under construction in a [`PtbBuilder`]. Unlike [`PtbArg`],
/// `Object` carries the full input so the builder can register it on the
/// consuming command automatically — the ergonomic equivalent of Sui's
/// `tx.object(...)` / `tx.pure(...)` / result handles.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum PtbBuilderArg {
    /// Raw BCS bytes as a pure argument.
    Pure(Vec<u8>),
    /// A pre-existing object: resolves to its address and registers the
    /// input (deduplicated by object id) on the consuming command.
    Object(ObjectInput, move_core_types::account_address::AccountAddress),
    /// Object created by an earlier command (`CreatedObject`).
    CreatedObject { command: u16, index: u16 },
    /// Whole return value of an earlier command (`Result`).
    Result { command: u16, index: u16 },
    /// One element of a vector return value (`NestedResult`).
    NestedResult { command: u16, result: u16, index: u16 },
    /// A tx-level object input registered via `PtbBuilder::object_input`;
    /// attached to the first command that consumes it.
    Input(u16),
    /// The transaction's gas payment coin (`PtbBuilder::gas_coin`).
    GasCoin,
}

impl PtbBuilderArg {
    /// Wrap an object input for use as an argument. The input's id must be
    /// a hex object address (the canonical form every input carries).
    pub fn object(input: ObjectInput) -> anyhow::Result<Self> {
        let address = move_core_types::account_address::AccountAddress::from_hex_literal(
            &input.object_ref.object_id,
        )
        .map_err(|error| {
            anyhow::anyhow!("Invalid object input id {}: {error}", input.object_ref.object_id)
        })?;
        Ok(Self::Object(input, address))
    }

    /// BCS-encode a `u64` pure argument.
    pub fn pure_u64(value: u64) -> Self {
        match PtbArg::pure_u64(value) {
            PtbArg::Pure(bytes) => Self::Pure(bytes),
            _ => unreachable!("pure_u64 always builds a Pure arg"),
        }
    }

    /// BCS-encode a `u128` pure argument.
    pub fn pure_u128(value: u128) -> Self {
        match PtbArg::pure_u128(value) {
            PtbArg::Pure(bytes) => Self::Pure(bytes),
            _ => unreachable!("pure_u128 always builds a Pure arg"),
        }
    }

    /// BCS-encode a `bool` pure argument.
    pub fn pure_bool(value: bool) -> Self {
        match PtbArg::pure_bool(value) {
            PtbArg::Pure(bytes) => Self::Pure(bytes),
            _ => unreachable!("pure_bool always builds a Pure arg"),
        }
    }

    /// BCS-encode a Move `String` pure argument.
    pub fn pure_string(value: &str) -> Self {
        match PtbArg::pure_string(value) {
            PtbArg::Pure(bytes) => Self::Pure(bytes),
            _ => unreachable!("pure_string always builds a Pure arg"),
        }
    }

    /// A pure argument carrying an address (object or plain `address`).
    pub fn pure_address(address: &move_core_types::account_address::AccountAddress) -> Self {
        Self::Pure(address.to_vec())
    }

    /// Wrap already-encoded BCS bytes as a pure argument.
    pub fn pure_bytes(bytes: Vec<u8>) -> Self {
        Self::Pure(bytes)
    }

    fn into_ptb_arg(self, register: &mut Vec<ObjectInput>) -> PtbArg {
        match self {
            Self::Pure(bytes) => PtbArg::Pure(bytes),
            Self::Object(input, address) => {
                if !register
                    .iter()
                    .any(|existing| existing.object_ref.object_id == input.object_ref.object_id)
                {
                    register.push(input);
                }
                PtbArg::Pure(address.to_vec())
            }
            Self::CreatedObject { command, index } => PtbArg::CreatedObject { command, index },
            Self::Result { command, index } => PtbArg::Result { command, index },
            Self::NestedResult { command, result, index } => {
                PtbArg::NestedResult { command, result, index }
            }
            Self::Input(index) => PtbArg::Input(index),
            Self::GasCoin => PtbArg::GasCoin,
        }
    }
}

impl From<PtbArg> for PtbBuilderArg {
    fn from(arg: PtbArg) -> Self {
        match arg {
            PtbArg::Pure(bytes) => Self::Pure(bytes),
            PtbArg::CreatedObject { command, index } => Self::CreatedObject { command, index },
            PtbArg::Result { command, index } => Self::Result { command, index },
            PtbArg::NestedResult { command, result, index } => {
                Self::NestedResult { command, result, index }
            }
            PtbArg::Input(index) => Self::Input(index),
            PtbArg::GasCoin => Self::GasCoin,
        }
    }
}

/// Handle to the command a builder just appended, for threading its
/// results into later commands (Sui's returned-value handles). Ignoring
/// the handle is fine — commands whose results nothing consumes just
/// drop it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtbCallHandle {
    command: u16,
}

impl PtbCallHandle {
    /// The `index`-th return value of this command as an argument.
    pub fn result(&self, index: u16) -> PtbBuilderArg {
        PtbBuilderArg::Result { command: self.command, index }
    }

    /// Element `index` of return value `result` (a vector) of this command.
    pub fn nested(&self, result: u16, index: u16) -> PtbBuilderArg {
        PtbBuilderArg::NestedResult { command: self.command, result, index }
    }

    /// The `index`-th object newly created by this command.
    pub fn created(&self, index: u16) -> PtbBuilderArg {
        PtbBuilderArg::CreatedObject { command: self.command, index }
    }

    /// The command index this handle refers to.
    pub fn command(&self) -> u16 {
        self.command
    }
}

/// Chainable builder for programmable transaction blocks, modeled on Sui's
/// `Transaction` builder: split coins and thread the resulting handles,
/// transfer objects, and call Move functions with pure/object/result
/// arguments without hand-writing BCS or tracking command indices.
///
/// # Example
/// ```
/// use kanari_types::transaction::{
///     ObjectInput, ObjectRef, PtbBuilder, PtbBuilderArg, Transaction,
/// };
///
/// let mut builder = PtbBuilder::new("0x1");
/// let coin_input = ObjectInput {
///     object_ref: ObjectRef::new(
///         "0x0000000000000000000000000000000000000000000000000000000000000001",
///         1,
///         "digest".to_string(),
///     ),
///     owner: None,
///     mutable: true,
/// };
/// let coins = builder.split_coins(PtbBuilderArg::object(coin_input).unwrap(), vec![100, 200]);
/// builder.transfer_objects(vec![coins[0].clone()], PtbBuilderArg::pure_u64(7));
/// let Transaction::Programmable { commands, .. } = builder.build() else {
///     panic!("builder always builds a Programmable transaction");
/// };
/// assert_eq!(commands.len(), 2);
/// ```
#[derive(Debug, Clone)]
#[must_use]
pub struct PtbBuilder {
    sender: String,
    commands: Vec<PtbCommand>,
    gas_payment: Option<crate::transaction::GasPayment>,
    gas_limit: u64,
    gas_price: u64,
    /// Tx-level object inputs registered via `object_input`, in
    /// registration order. Each is attached to the first command that
    /// references it by `Input` index; later commands reference it (and
    /// the executor re-syncs its ref) without re-declaring it.
    tx_object_inputs: Vec<ObjectInput>,
    attached_tx_inputs: HashSet<u16>,
}

impl PtbBuilder {
    /// Start a block for `sender` (tagged or plain address spelling).
    pub fn new(sender: impl Into<String>) -> Self {
        Self {
            sender: sender.into(),
            commands: Vec::new(),
            gas_payment: None,
            gas_limit: 1_000_000,
            gas_price: 1,
            tx_object_inputs: Vec::new(),
            attached_tx_inputs: HashSet::new(),
        }
    }

    /// Register a tx-level object input and return its argument handle.
    /// The same input object registers once (by object id) and can then
    /// be referenced from any number of later commands via `Input`;
    /// it is attached to the first command that consumes it.
    pub fn object_input(&mut self, input: ObjectInput) -> anyhow::Result<PtbBuilderArg> {
        move_core_types::account_address::AccountAddress::from_hex_literal(
            &input.object_ref.object_id,
        )
        .map_err(|error| {
            anyhow::anyhow!("Invalid object input id {}: {error}", input.object_ref.object_id)
        })?;
        if let Some(existing) = self
            .tx_object_inputs
            .iter()
            .position(|registered| registered.object_ref.object_id == input.object_ref.object_id)
        {
            return Ok(PtbBuilderArg::Input(existing as u16));
        }
        let index = u16::try_from(self.tx_object_inputs.len())
            .map_err(|_| anyhow::anyhow!("Too many tx-level PTB inputs"))?;
        self.tx_object_inputs.push(input);
        Ok(PtbBuilderArg::Input(index))
    }

    /// The transaction's gas payment coin as an argument (Sui's
    /// `tx.gasCoin`). Resolves at execution time to the first gas
    /// payment object selected for this block.
    pub fn gas_coin(&self) -> PtbBuilderArg {
        PtbBuilderArg::GasCoin
    }

    /// Set the gas payment (usually selected by the RPC build endpoint).
    pub fn gas_payment(&mut self, payment: crate::transaction::GasPayment) -> &mut Self {
        self.gas_payment = Some(payment);
        self
    }

    /// Set the cumulative gas limit for the whole block.
    pub fn gas_limit(&mut self, gas_limit: u64) -> &mut Self {
        self.gas_limit = gas_limit;
        self
    }

    /// Set the gas price.
    pub fn gas_price(&mut self, gas_price: u64) -> &mut Self {
        self.gas_price = gas_price;
        self
    }

    /// Commands appended so far.
    pub fn commands(&self) -> &[PtbCommand] {
        &self.commands
    }

    /// Consume the builder and return just the commands (for callers that
    /// hand them to the RPC build endpoint for gas selection).
    pub fn into_commands(self) -> Vec<PtbCommand> {
        self.commands
    }

    fn next_command_index(&self) -> u16 {
        u16::try_from(self.commands.len()).expect("PTB command index exceeds u16 range")
    }

    fn resolve_args(&mut self, args: Vec<PtbBuilderArg>) -> (Vec<PtbArg>, Vec<ObjectInput>) {
        let mut registered: Vec<ObjectInput> = Vec::new();
        let resolved: Vec<PtbArg> =
            args.into_iter().map(|arg| arg.into_ptb_arg(&mut registered)).collect();
        self.attach_tx_inputs(&resolved, &mut registered);
        (resolved, registered)
    }

    /// Attach tx-level inputs referenced by `Input` args to this command,
    /// each on first use only (later commands reference the flattened
    /// declaration order without re-declaring).
    fn attach_tx_inputs(&mut self, args: &[PtbArg], inputs: &mut Vec<ObjectInput>) {
        for arg in args {
            if let PtbArg::Input(index) = arg
                && self.attached_tx_inputs.insert(*index)
                && let Some(input) = self.tx_object_inputs.get(*index as usize)
                && !inputs.iter().any(|i| i.object_ref.object_id == input.object_ref.object_id)
            {
                inputs.push(input.clone());
            }
        }
    }

    /// Append a Move call; returns a handle for threading its results.
    pub fn move_call(
        &mut self,
        package: impl Into<String>,
        module: impl Into<String>,
        function: impl Into<String>,
        type_args: Vec<String>,
        args: Vec<PtbBuilderArg>,
    ) -> PtbCallHandle {
        let command = self.next_command_index();
        let (resolved_args, object_inputs) = self.resolve_args(args);
        self.commands.push(PtbCommand::MoveCall(PtbMoveCall {
            package: package.into(),
            module: module.into(),
            function: function.into(),
            type_args,
            args: resolved_args,
            object_inputs,
        }));
        PtbCallHandle { command }
    }

    /// Split `coin` into one new coin per amount; returns one argument
    /// handle per created coin (in amounts order), ready to spend or
    /// transfer in later commands.
    pub fn split_coins(&mut self, coin: PtbBuilderArg, amounts: Vec<u64>) -> Vec<PtbBuilderArg> {
        let command = self.next_command_index();
        let (resolved_coin, object_inputs) = self.resolve_args(vec![coin]);
        self.commands.push(PtbCommand::SplitCoins {
            coin: resolved_coin.into_iter().next().expect("one coin argument"),
            amounts: amounts.iter().map(|amount| PtbArg::pure_u64(*amount)).collect(),
            object_inputs,
        });
        (0..amounts.len())
            .map(|index| PtbBuilderArg::NestedResult { command, result: 0, index: index as u16 })
            .collect()
    }

    /// Split `coin` into a single new coin of `amount`.
    pub fn split_coin(&mut self, coin: PtbBuilderArg, amount: u64) -> PtbBuilderArg {
        self.split_coins(coin, vec![amount]).into_iter().next().expect("one amount yields one coin")
    }

    /// Merge every source coin into `destination`.
    pub fn merge_coins(
        &mut self,
        destination: PtbBuilderArg,
        sources: Vec<PtbBuilderArg>,
    ) -> PtbCallHandle {
        let command = self.next_command_index();
        let mut all = vec![destination];
        all.extend(sources);
        let (resolved, object_inputs) = self.resolve_args(all);
        let mut resolved = resolved.into_iter();
        let destination = resolved.next().expect("destination argument");
        self.commands.push(PtbCommand::MergeCoins {
            destination,
            sources: resolved.collect(),
            object_inputs,
        });
        PtbCallHandle { command }
    }

    /// Transfer `objects` to `address`.
    pub fn transfer_objects(
        &mut self,
        objects: Vec<PtbBuilderArg>,
        address: PtbBuilderArg,
    ) -> PtbCallHandle {
        let command = self.next_command_index();
        let mut all = objects;
        all.push(address);
        let (resolved, object_inputs) = self.resolve_args(all);
        let mut resolved = resolved.into_iter();
        let address = resolved.next_back().expect("address argument");
        self.commands.push(PtbCommand::TransferObjects {
            objects: resolved.collect(),
            address,
            object_inputs,
        });
        PtbCallHandle { command }
    }

    /// Build a `vector` value from `elements`; returns the whole vector as
    /// a `Result` argument for the next command.
    pub fn make_move_vec(&mut self, elements: Vec<PtbBuilderArg>) -> PtbBuilderArg {
        let command = self.next_command_index();
        let (resolved, object_inputs) = self.resolve_args(elements);
        self.commands.push(PtbCommand::MakeMoveVec { elements: resolved, object_inputs });
        PtbBuilderArg::Result { command, index: 0 }
    }

    /// Publish a package from `modules` inside the block, declaring the
    /// external package `dependencies` (addresses) it links against —
    /// each must already be published in state when the block executes.
    /// Returns a handle for threading its created objects (package,
    /// upgrade capability) into later commands.
    pub fn publish(
        &mut self,
        modules: Vec<PublishedModule>,
        dependencies: Vec<String>,
    ) -> PtbCallHandle {
        let command = self.next_command_index();
        self.commands.push(PtbCommand::Publish {
            modules,
            dependencies,
            object_inputs: Vec::new(),
        });
        PtbCallHandle { command }
    }

    /// Upgrade a previously published package from `modules` inside the
    /// block; same semantics as the standalone upgrade transaction.
    pub fn upgrade(
        &mut self,
        modules: Vec<PublishedModule>,
        dependencies: Vec<String>,
    ) -> PtbCallHandle {
        let command = self.next_command_index();
        self.commands.push(PtbCommand::Upgrade {
            modules,
            dependencies,
            object_inputs: Vec::new(),
        });
        PtbCallHandle { command }
    }

    /// Finish the block as an unsigned programmable transaction. Gas
    /// payment stays unset unless provided, so the RPC build endpoint can
    /// still select it.
    pub fn build(mut self) -> super::Transaction {
        self.remap_input_indices();
        super::Transaction::Programmable {
            sender: self.sender,
            commands: self.commands,
            gas_payment: self.gas_payment,
            gas_limit: self.gas_limit,
            gas_price: self.gas_price,
        }
    }

    /// `object_input` hands out *registration-order* indices, but the executor
    /// resolves `PtbArg::Input(i)` positionally in the flattened per-command
    /// input union, which is *first-reference* order. Remap every `Input` to
    /// the union position of the object it was registered for, so a command
    /// can never bind a different signed object than the one it named.
    fn remap_input_indices(&mut self) {
        if self.tx_object_inputs.is_empty() {
            return;
        }
        let union_ids: Vec<&str> = self
            .commands
            .iter()
            .flat_map(|command| command.object_inputs().iter())
            .map(|input| input.object_ref.object_id.as_str())
            .collect();
        let positions: Vec<Option<u16>> = self
            .tx_object_inputs
            .iter()
            .map(|input| {
                union_ids
                    .iter()
                    .position(|id| *id == input.object_ref.object_id)
                    .and_then(|position| u16::try_from(position).ok())
            })
            .collect();
        for command in &mut self.commands {
            for arg in command.all_args_mut() {
                if let PtbArg::Input(index) = arg
                    && let Some(Some(position)) = positions.get(*index as usize)
                {
                    *index = *position;
                }
            }
        }
    }
}
