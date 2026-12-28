// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! RPC request types.

use crate::args::deserialize_args;
use crate::fungible::FungibleAssetHolderCursor;
use crate::types::RpcObjectOwnerKindFilter;
use kanari_types::transaction::{GasPayment, ObjectInput, ObjectRef, PtbCommand};
use serde::{Deserialize, Serialize};

/// Submit object transfer request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitObjectTransferRequest {
    pub transaction: ObjectTransferData,
}

/// Build native transfer request.
///
/// Native KANARI transfer follows the shared `NativeTransferPolicyContract`:
/// the backend chooses canonical object refs and prefers distinct transfer/gas
/// coins, while allowing one coin to cover both when its balance is sufficient.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildNativeTransferRequest {
    pub sender: String,
    pub recipient: String,
    pub amount: u64,
    pub gas_limit: u64,
    pub gas_price: u64,
    /// Object ids the caller already has in-flight locally and does not want
    /// the backend selector to reuse for this build. This is advisory and is
    /// combined with the node's pending access-key snapshot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_object_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

/// Build one coin consolidation call through `0x2::pay`.
///
/// Without `recipient` this prepares `pay::join_vec` (consolidation only).
/// With `recipient` it prepares `pay::join_vec_and_pay`, using `amount` when
/// supplied and `required_amount` otherwise for the payment split. If omitted,
/// `token_type` defaults to native KANARI for existing callers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildNativeCoinConsolidationRequest {
    pub sender: String,
    pub required_amount: u64,
    /// Coin type to consolidate. Omitted by legacy native-consolidation callers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    /// When present, produce a `join_vec_and_pay` call instead of `join_vec`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipient: Option<String>,
    /// Payment amount for `join_vec_and_pay`; defaults to `required_amount`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<u64>,
    /// Object ids the caller already has in-flight locally and does not want
    /// the backend selector to reuse for this build.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_object_ids: Vec<String>,
    pub gas_limit: u64,
    pub gas_price: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

/// Object transfer submission data
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectTransferData {
    pub sender: String,
    pub coin_object_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coin_object_ref: Option<ObjectRef>,
    pub recipient: String,
    pub amount: u64,
    pub gas_limit: u64,
    pub gas_price: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gas_payment: Option<GasPayment>,
    pub signature: Option<Vec<u8>>,
    /// Canonical BCS transaction hash returned by the build endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transaction_hash: Option<Vec<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

/// Publish module request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishModuleRequest {
    pub sender: String,
    pub module_bytes: Vec<u8>,
    pub module_name: String,
    pub gas_limit: u64,
    pub gas_price: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gas_payment: Option<GasPayment>,
    pub signature: Option<Vec<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishPackageModule {
    pub module_name: String,
    pub module_bytes: Vec<u8>,
}

/// Publish package request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishPackageRequest {
    pub sender: String,
    pub modules: Vec<PublishPackageModule>,
    pub gas_limit: u64,
    pub gas_price: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gas_payment: Option<GasPayment>,
    pub signature: Option<Vec<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

/// Build publish module request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildPublishModuleRequest {
    pub sender: String,
    pub module_bytes: Vec<u8>,
    pub module_name: String,
    pub gas_limit: u64,
    pub gas_price: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

/// Build publish package request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildPublishPackageRequest {
    pub sender: String,
    pub modules: Vec<PublishPackageModule>,
    pub gas_limit: u64,
    pub gas_price: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

/// Call function request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallFunctionRequest {
    pub sender: String,
    pub package: String,
    pub module: String,
    pub function: String,
    pub type_args: Vec<String>,
    pub args: Vec<Vec<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_inputs: Option<Vec<ObjectInput>>,
    pub gas_limit: u64,
    pub gas_price: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gas_payment: Option<GasPayment>,
    pub signature: Option<Vec<u8>>,
    pub execute_immediate: Option<bool>,
}

/// Build call function request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildCallFunctionRequest {
    pub sender: String,
    pub package: String,
    pub module: String,
    pub function: String,
    pub type_args: Vec<String>,
    pub args: Vec<Vec<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_inputs: Option<Vec<ObjectInput>>,
    pub gas_limit: u64,
    pub gas_price: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

/// Build a programmable transaction (multi-call) request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildProgrammableTransactionRequest {
    pub sender: String,
    pub commands: Vec<PtbCommand>,
    pub gas_limit: u64,
    pub gas_price: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

/// Prepared programmable transaction returned by the build endpoint.
/// `transaction_bcs_hex` is the canonical unsigned PTB BCS (with the
/// selected gas payment filled in); clients sign it as-is and submit via
/// `kanari_submitProgrammableTransaction`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgrammableTransactionData {
    pub sender: String,
    pub commands: Vec<PtbCommand>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gas_payment: Option<GasPayment>,
    pub gas_limit: u64,
    pub gas_price: u64,
    pub transaction_bcs_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transaction_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

/// Submit a signed programmable transaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitProgrammableTransactionRequest {
    /// BCS bytes (hex, optional `0x` prefix) of the `SignedTransaction`.
    pub signed_transaction_bcs_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

/// Dry-run a signed programmable transaction: execute it against a state
/// snapshot and report the outcome without submitting or committing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DryRunProgrammableTransactionRequest {
    /// BCS bytes (hex, optional `0x` prefix) of the `SignedTransaction`.
    pub signed_transaction_bcs_hex: String,
}

/// Claim 100 USD from the web faucet (`kanari_requestUsdFaucet`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestUsdFaucetRequest {
    /// Recipient address (`0x`-prefixed 64 hex characters).
    pub address: String,
}

/// Build token transfer request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildTokenTransferRequest {
    pub sender: String,
    pub recipient: String,
    pub token_type: String,
    pub amount: u64,
    pub gas_limit: u64,
    pub gas_price: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

/// Build KRC-1155 transfer request (`kanari_buildKrc1155Transfer`).
///
/// Exactly one selection mode is expected:
/// - `object_id` (legacy): transfer from that specific `Balance` object.
/// - `token_type`: the RPC selects up to three owned `Balance` objects of
///   that token type whose amounts cover `amount`, so callers do not need to
///   know how the holding is split across objects.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildKrc1155TransferRequest {
    pub sender: String,
    pub recipient: String,
    /// Object id of the KRC-1155 Balance (`0x`-prefixed). Must be owned by `sender`.
    /// Ignored when `token_type` is provided.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub object_id: String,
    /// Token type address (`0x`-prefixed) whose `Balance` objects the RPC
    /// should select to cover `amount`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    /// Amount to transfer (in base units).
    pub amount: u64,
    pub gas_limit: u64,
    pub gas_price: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

/// Build NFT transfer request (`kanari_buildNftTransfer`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildNftTransferRequest {
    pub sender: String,
    pub recipient: String,
    /// Object id of the NFT (`0x`-prefixed). Must be owned by `sender`.
    pub object_id: String,
    pub gas_limit: u64,
    pub gas_price: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_immediate: Option<bool>,
}

/// Get object request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetObjectRequest {
    pub object_id: String,
}

/// Get owned objects request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetOwnedObjectsRequest {
    pub owner: String,
    pub object_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// Get objects by type request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetObjectsByTypeRequest {
    pub object_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetObjectsRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_kind: Option<RpcObjectOwnerKindFilter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_version: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetObjectByRefRequest {
    pub object_ref: ObjectRef,
}

/// Get token balance request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetTokenBalanceRequest {
    pub owner: String,
    pub token_type: String,
}

/// Get all balances for an owner request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetOwnerBalancesRequest {
    pub owner: String,
}

/// Get fungible asset summary request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetFungibleAssetRequest {
    pub token_type: String,
}

/// Get fungible asset holder list request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetFungibleAssetHoldersRequest {
    pub token_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Resume after this position. `None` starts from the top holder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<FungibleAssetHolderCursor>,
}

/// Get transactions that involve a fungible asset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetFungibleAssetTransactionsRequest {
    pub token_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// View function request (read-only, no transaction submission)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewFunctionRequest {
    pub package: String,
    pub module: String,
    pub function: String,
    pub type_args: Vec<String>,
    #[serde(deserialize_with = "deserialize_args")]
    pub args: Vec<Vec<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_inputs: Option<Vec<ObjectInput>>,
    /// Caller address. Required to read address-owned objects; shared and
    /// immutable objects need no sender.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
}
