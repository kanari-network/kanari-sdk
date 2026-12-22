// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::config::{HarnessConfig, WorkloadKind};
use anyhow::{Context, Result, ensure};
use kanari_core::BlockchainEngine;
use kanari_core::kanari_move_runtime_v2::changeset::{ChangeSet, CreatedObject};
use kanari_crypto::hash_data_blake3;
use kanari_crypto::keys::{CurveType, keypair_from_private_key};
use kanari_types::coin::CoinModule;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::layout::{MOVE_U64_BYTES, MOVE_UID_BYTES};
use kanari_types::pay::PayModule;
use kanari_types::transaction::{
    GasPayment, ObjectInput, ObjectOwnerKind, ObjectRef, SignedTransaction, Transaction,
};
use kanari_types::transfer::TransferModule;
use move_core_types::account_address::AccountAddress;
use rayon::prelude::*;
use std::sync::Arc;
use tempfile::TempDir;

pub struct PreparedEngine {
    pub engine: BlockchainEngine,
    /// Holds the benchmark RocksDB temp dir alive for the engine's lifetime.
    _temp_dir: Option<TempDir>,
}

pub fn prepare_engine(use_persistent_state: bool) -> Result<PreparedEngine> {
    let temp_dir = if use_persistent_state {
        Some(tempfile::tempdir().context("failed to create benchmark RocksDB temp dir")?)
    } else {
        None
    };
    let mut engine = if let Some(dir) = &temp_dir {
        BlockchainEngine::new_dir(
            dir.path()
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("benchmark state dir is not valid UTF-8"))?,
        )?
    } else {
        BlockchainEngine::new_in_memory()?
    };

    let keypair = kanari_crypto::keys::generate_keypair(CurveType::Ed25519)?;
    let hex_part = kanari_crypto::keys::extract_raw_key(keypair.private_key.as_str());
    let signing_key_bytes_vec =
        hex::decode(hex_part).context("Failed to decode private key hex")?;
    let signing_key_bytes: [u8; 32] = signing_key_bytes_vec
        .try_into()
        .map_err(|_| anyhow::anyhow!("Invalid private key length: expected 32 bytes"))?;
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&signing_key_bytes);

    let mut authority_public_keys = std::collections::BTreeMap::new();
    authority_public_keys
        .insert(engine.authority_id().to_string(), signing_key.verifying_key().to_bytes().to_vec());
    engine.set_consensus_signing_key(signing_key, authority_public_keys)?;

    Ok(PreparedEngine { engine, _temp_dir: temp_dir })
}

/// Build a funded owned-object workload.
///
/// - `Split`: `pay::split_and_transfer` (mutates source coin, creates split coin)
/// - `Transfer`: `transfer::transfer` (moves full object ownership, bumps version)
///
/// Both use distinct source/gas objects per tx so execution is conflict-free.
pub fn build_funded_owned_fastpath_workload(
    engine: &BlockchainEngine,
    config: &HarnessConfig,
    sender_count: usize,
) -> Result<Vec<SignedTransaction>> {
    let senders: Vec<_> =
        (0..sender_count).map(deterministic_sender_keypair).collect::<Result<_>>()?;
    let mut funding = ChangeSet::new();
    // The mutable source coin and the gas coin must be distinct objects: the
    // executor rejects a gas payment that overlaps a mutable object input.
    let source_balance = 1_000_000u64;
    let gas_balance = 1_000_000u64;
    let tx_count =
        u64::try_from(config.tx_count).context("benchmark tx count does not fit in u64")?;
    let funded_amount = tx_count
        .checked_mul(source_balance.checked_add(gas_balance).context("benchmark funding overflow")?)
        .context("benchmark funding amount overflow")?;

    let recipient = AccountAddress::from_hex_literal("0x2222")
        .context("invalid benchmark pay recipient address")?;
    let coin_object_type = CoinModule::coin_type(GAS_COIN);
    let coin_inner_type = GAS_COIN.to_string();

    // Precompute per-tx object material once (id/data/ref) so we don't rebuild
    // BCS-shaped bytes repeatedly during parallel signing.
    let mut plans: Vec<TxPlan> = Vec::with_capacity(config.tx_count);
    for tx_index in 0..config.tx_count {
        let sender_index = tx_index % sender_count;
        let sender = &senders[sender_index];
        let owner = AccountAddress::from_hex_literal(&sender.address)
            .with_context(|| format!("invalid benchmark sender address {}", sender.address))?;
        let source_id = deterministic_object_id(tx_index);
        let gas_id = deterministic_gas_object_id(tx_index);
        let source_data = coin_data(&source_id, source_balance);
        let gas_data = coin_data(&gas_id, gas_balance);
        let source_ref = native_coin_object_ref_from_parts(
            &source_id,
            &sender.address,
            &coin_object_type,
            &source_data,
        );
        let gas_ref = native_coin_object_ref_from_parts(
            &gas_id,
            &sender.address,
            &coin_object_type,
            &gas_data,
        );
        funding.created_objects.push((
            source_id.clone(),
            new_coin_object_with_data(owner, &sender.address, &coin_object_type, source_data),
        ));
        funding.created_objects.push((
            gas_id.clone(),
            new_coin_object_with_data(owner, &sender.address, &coin_object_type, gas_data),
        ));
        plans.push(TxPlan { sender_index, source_id, source_ref, gas_ref });
    }

    {
        let mut state = engine.state_write();
        let cap_type = CoinModule::treasury_cap_type(GAS_COIN);
        let caps = state.get_objects_by_type(&cap_type)?;
        ensure!(
            caps.len() == 1,
            "expected exactly one native TreasuryCap for benchmark funding, found {}",
            caps.len()
        );
        let (cap_id, cap_object) =
            caps.into_iter().next().ok_or_else(|| anyhow::anyhow!("native TreasuryCap missing"))?;
        let issued = state.issued_supply_for_token(GAS_COIN)?;
        let next_issued = issued
            .checked_add(funded_amount)
            .context("benchmark native TreasuryCap supply overflow")?;
        ensure!(
            cap_object.data.len() >= MOVE_UID_BYTES + MOVE_U64_BYTES,
            "malformed native TreasuryCap object data"
        );

        // New `Coin<KANARI>` objects are only valid when the existing
        // `TreasuryCap<KANARI>` object is raised by the same amount. Update that
        // object in place so its id, owner and type stay canonical; creating a
        // fresh cap would produce a duplicate authority and fail validation.
        let mut updated_cap = cap_object;
        updated_cap.data[MOVE_UID_BYTES..MOVE_UID_BYTES + MOVE_U64_BYTES]
            .copy_from_slice(&next_issued.to_le_bytes());
        funding.created_objects.push((cap_id, updated_cap));

        state
            .apply_changeset_without_supply_validation(&funding)
            .context("failed to fund owned-fastpath benchmark senders")?;
        // Fail closed before durability, like Sui's accumulator settlement:
        // the strict object-derived invariant is checked on the exact candidate.
        state
            .validate_no_lost_tokens()
            .context("benchmark funding state violates the no-lost-token invariant")?;
        state.commit().context("failed to commit owned-fastpath benchmark funding state")?;
        // `commit()` invalidates the inventory cache because the funding writes
        // touch canonical coins/caps. Seed it again from the committed state so
        // the first checkpoint can reuse the validated inventory instead of
        // repeating the full canonical scan. This is setup-only work and stays
        // outside the measured benchmark window.
        state
            .validate_no_lost_tokens_and_cache()
            .context("committed benchmark funding state violates the no-lost-token invariant")?;
    }

    // Sign in parallel: each tx is independent (distinct objects, deterministic keys).
    let senders = Arc::new(senders);
    let recipient_bytes = recipient.to_vec();
    let workload = config.workload.clone();
    let signed_txs = plans
        .into_par_iter()
        .map(|plan| {
            let sender = &senders[plan.sender_index];
            let tx = build_workload_tx(
                &workload,
                sender,
                &plan,
                &recipient_bytes,
                &coin_inner_type,
                &coin_object_type,
            )?;
            let mut signed_tx = SignedTransaction::new(tx);
            signed_tx
                .sign(&sender.private_key, sender.curve_type)
                .map_err(|e| anyhow::anyhow!("transaction signing failed: {e}"))?;
            Ok::<SignedTransaction, anyhow::Error>(signed_tx)
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(signed_txs)
}

struct TxPlan {
    sender_index: usize,
    source_id: String,
    source_ref: ObjectRef,
    gas_ref: ObjectRef,
}

fn build_workload_tx(
    workload: &WorkloadKind,
    sender: &kanari_crypto::keys::KeyPair,
    plan: &TxPlan,
    recipient_bytes: &[u8],
    coin_inner_type: &str,
    coin_object_type: &str,
) -> Result<Transaction> {
    let gas_payment = Some(GasPayment {
        payment_objects: vec![plan.gas_ref.clone()],
        owner: sender.address.clone(),
        budget: 100_000,
        price: 1,
        coin_type: None,
        price_version: None,
    });
    let object_inputs = vec![ObjectInput {
        object_ref: plan.source_ref.clone(),
        owner: Some(ObjectOwnerKind::AddressOwner(sender.address.clone())),
        mutable: true,
    }];

    match workload {
        WorkloadKind::Split => {
            let source_address = AccountAddress::from_hex_literal(&plan.source_id)
                .with_context(|| format!("invalid benchmark coin object id {}", plan.source_id))?;
            Ok(Transaction::ExecuteFunction {
                sender: sender.tagged_address(),
                module: PayModule::module_path(),
                function: PayModule::split_and_transfer_name().to_string(),
                type_args: vec![coin_inner_type.to_string()],
                args: vec![
                    source_address.to_vec(),
                    1u64.to_le_bytes().to_vec(),
                    recipient_bytes.to_vec(),
                ],
                object_inputs,
                gas_payment,
                gas_limit: 100_000,
                gas_price: 1,
            })
        }
        WorkloadKind::Transfer => {
            // `transfer::transfer<T>(obj: T, recipient: address, _ctx: &mut TxContext)`
            // exercises full object ownership transfer + version bump.
            let source_address = AccountAddress::from_hex_literal(&plan.source_id)
                .with_context(|| format!("invalid benchmark object id {}", plan.source_id))?;
            Ok(Transaction::ExecuteFunction {
                sender: sender.tagged_address(),
                module: TransferModule::module_path(),
                function: TransferModule::ENTRY_TRANSFER.to_string(),
                type_args: vec![coin_object_type.to_string()],
                args: vec![source_address.to_vec(), recipient_bytes.to_vec()],
                object_inputs,
                gas_payment,
                gas_limit: 100_000,
                gas_price: 1,
            })
        }
    }
}

fn deterministic_object_id(tx_index: usize) -> String {
    deterministic_id(b"kanari-bench-owned-object", tx_index)
}

fn deterministic_gas_object_id(tx_index: usize) -> String {
    deterministic_id(b"kanari-bench-gas-object", tx_index)
}

fn deterministic_id(label: &[u8], tx_index: usize) -> String {
    let mut material = Vec::with_capacity(label.len() + 8);
    material.extend_from_slice(label);
    material.extend_from_slice(&(tx_index as u64).to_le_bytes());
    let digest = hash_data_blake3(&material);
    format!("0x{}", hex::encode(&digest[..32]))
}

fn new_coin_object_with_data(
    owner: AccountAddress,
    owner_address: &str,
    coin_type: &str,
    data: Vec<u8>,
) -> CreatedObject {
    CreatedObject {
        owner,
        owner_kind: ObjectOwnerKind::AddressOwner(owner_address.to_string()),
        uid: None,
        id: None,
        type_name: coin_type.to_string(),
        data,
        version: 1,
    }
}

/// Canonical `Coin<T>` bytes: the Move `UID` is the object id itself. A zero
/// UID would make `object::save_object` write a phantom `0x000..0` object and
/// break the object-derived supply invariant on the first split.
fn coin_data(object_id: &str, balance: u64) -> Vec<u8> {
    let id = AccountAddress::from_hex_literal(object_id).expect("benchmark object id must be hex");
    let mut data = vec![0u8; MOVE_UID_BYTES + MOVE_U64_BYTES];
    data[..MOVE_UID_BYTES].copy_from_slice(id.as_ref());
    data[MOVE_UID_BYTES..].copy_from_slice(&balance.to_le_bytes());
    data
}

fn native_coin_object_ref_from_parts(
    object_id: &str,
    owner_address: &str,
    type_name: &str,
    data: &[u8],
) -> ObjectRef {
    let owner_kind = ObjectOwnerKind::AddressOwner(owner_address.to_string());
    ObjectRef::new(
        object_id.to_string(),
        1,
        kanari_types::transaction::object_digest_v1(object_id, 1, &owner_kind, type_name, data),
    )
}

fn deterministic_sender_keypair(index: usize) -> Result<kanari_crypto::keys::KeyPair> {
    let mut seed_material = Vec::with_capacity(24);
    seed_material.extend_from_slice(b"kanari-bench-sender");
    seed_material.extend_from_slice(&(index as u64).to_le_bytes());
    let seed = hash_data_blake3(&seed_material);
    let private_key = format!("{}{}", kanari_crypto::keys::LAZA_KEY_PREFIX, hex::encode(seed));
    keypair_from_private_key(&private_key, CurveType::Ed25519)
        .map_err(|e| anyhow::anyhow!("failed to derive deterministic sender keypair: {}", e))
}
