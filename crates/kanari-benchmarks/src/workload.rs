// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::config::HarnessConfig;
use anyhow::{Context, Result, ensure};
use kanari_core::BlockchainEngine;
use kanari_core::kanari_move_runtime_v2::changeset::{ChangeSet, CreatedObject};
use kanari_crypto::hash_data_blake3;
use kanari_crypto::keys::{CurveType, KeyPair, keypair_from_private_key};
use kanari_types::coin::CoinModule;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::layout::{MOVE_U64_BYTES, MOVE_UID_BYTES};
use kanari_types::pay::PayModule;
use kanari_types::transaction::{
    GasPayment, ObjectInput, ObjectOwnerKind, ObjectRef, SignedTransaction, Transaction,
};
use move_core_types::account_address::AccountAddress;
use tempfile::TempDir;

pub struct PreparedEngine {
    pub engine: BlockchainEngine,
    #[allow(dead_code)]
    temp_dir: Option<TempDir>,
}

pub fn prepare_engine(use_persistent_state: bool) -> Result<PreparedEngine> {
    let temp_dir = if use_persistent_state {
        Some(tempfile::tempdir().context("failed to create temporary benchmark state dir")?)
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
    let hex_part = keypair.private_key.as_str().trim_start_matches("kanari");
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

    Ok(PreparedEngine { engine, temp_dir })
}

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
    let mut signed_txs = Vec::with_capacity(config.tx_count);

    for tx_index in 0..config.tx_count {
        let sender_index = tx_index % sender_count;
        let sender = &senders[sender_index];
        let owner = AccountAddress::from_hex_literal(&sender.address)
            .with_context(|| format!("invalid benchmark sender address {}", sender.address))?;
        let source_id = deterministic_object_id(tx_index);
        let gas_id = deterministic_gas_object_id(tx_index);
        funding.created_objects.push((
            source_id.clone(),
            new_coin_object(owner, &sender.address, &source_id, source_balance),
        ));
        funding
            .created_objects
            .push((gas_id.clone(), new_coin_object(owner, &sender.address, &gas_id, gas_balance)));
        let source_address = AccountAddress::from_hex_literal(&source_id)
            .with_context(|| format!("invalid benchmark coin object id {source_id}"))?;
        let recipient = AccountAddress::from_hex_literal("0x2222")
            .context("invalid benchmark pay recipient address")?;
        // Keep the production workload purely object-centric: move value
        // through `0x2::pay` on canonical `Coin<KANARI>` objects. No native burn
        // executor and no scalar supply mutation is involved.
        let tx = Transaction::ExecuteFunction {
            sender: sender.tagged_address(),
            module: PayModule::module_path(),
            function: PayModule::split_and_transfer_name().to_string(),
            type_args: vec![GAS_COIN.to_string()],
            args: vec![source_address.to_vec(), 1u64.to_le_bytes().to_vec(), recipient.to_vec()],
            object_inputs: vec![ObjectInput {
                object_ref: native_coin_object_ref(&source_id, source_balance),
                owner: Some(ObjectOwnerKind::AddressOwner(sender.address.clone())),
                mutable: true,
            }],
            gas_payment: Some(GasPayment {
                payment_objects: vec![native_coin_object_ref(&gas_id, gas_balance)],
                owner: sender.address.clone(),
                budget: 100_000,
                price: 1,
                coin_type: None,
                price_version: None,
            }),
            gas_limit: 100_000,
            gas_price: 1,
        };
        let mut signed_tx = SignedTransaction::new(tx);
        signed_tx
            .sign(&sender.private_key, sender.curve_type)
            .expect("transaction signing should succeed");
        signed_txs.push(signed_tx);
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

    Ok(signed_txs)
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

fn new_coin_object(
    owner: AccountAddress,
    owner_address: &str,
    object_id: &str,
    balance: u64,
) -> CreatedObject {
    CreatedObject {
        owner,
        owner_kind: ObjectOwnerKind::AddressOwner(owner_address.to_string()),
        uid: None,
        id: None,
        type_: CoinModule::coin_type(GAS_COIN),
        data: coin_data(object_id, balance),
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

fn native_coin_object_ref(object_id: &str, balance: u64) -> ObjectRef {
    ObjectRef::new(
        object_id.to_string(),
        Some(1),
        Some(format!(
            "0x{}",
            hex::encode(kanari_crypto::hash_data_blake3(&coin_data(object_id, balance)))
        )),
    )
}

fn deterministic_sender_keypair(index: usize) -> Result<KeyPair> {
    let mut seed_material = Vec::with_capacity(24);
    seed_material.extend_from_slice(b"kanari-bench-sender");
    seed_material.extend_from_slice(&(index as u64).to_le_bytes());
    let seed = hash_data_blake3(&seed_material);
    let private_key = format!("kanari{}", hex::encode(seed));
    keypair_from_private_key(&private_key, CurveType::Ed25519)
        .map_err(|e| anyhow::anyhow!("failed to derive deterministic sender keypair: {}", e))
}
