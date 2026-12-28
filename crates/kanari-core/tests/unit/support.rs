// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared helpers for kanari-core unit tests (standardized test support).
//!
//! Every core test module (engine, attack, queries, checkpoint DAG) must
//! build its fixtures through this module instead of keeping local copies.
//! Helpers come in named variants where historical tests depend on subtly
//! different fixture semantics; the variant name documents the difference:
//!
//! - canonical [`fund_sender_with_coin`] / [`signed_transfer_with_refs`]:
//!   coin data carries the object id in the UID slot, refs digest over
//!   that data, and funding syncs the TreasuryCap total in the same apply.
//! - `*_untracked`: funding without any TreasuryCap sync (attack tests).
//! - `*_zero_uid`: coin data with an all-zero UID slot (queries/DAG tests
//!   whose inline digest computations assume zero-UID data).
//! - `fund_sender_with_native_coin`: two-step funding via the persisted
//!   issued-supply scalar (DAG vertex tests, native coin only).
//!
//! Do not add new per-file copies: extend this module instead.

use crate::engine::BlockchainEngine;
use kanari_adapter::changeset::{ChangeSet, CreatedObject};
use kanari_crypto::keys::{CurveType, KeyPair, generate_keypair};
use kanari_types::coin::CoinModule;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::transaction::{
    GasPayment, ObjectOwnerKind, ObjectRef, SignedTransaction, Transaction, object_digest_v1,
};
use move_core_types::account_address::AccountAddress;

pub(crate) fn snapshot_preview(engine: &BlockchainEngine, limit: usize) -> String {
    format!(
        "{:?}",
        engine
            .try_canonical_state_snapshot_dump(Some(limit))
            .expect("canonical snapshot dump requires readable, well-formed persistent state")
    )
}

pub(crate) fn native_coin_data(object_id: &str, balance: u64) -> Vec<u8> {
    let mut coin_data = vec![0u8; 40];
    if let Ok(addr) = AccountAddress::from_hex_literal(object_id) {
        coin_data[..32].copy_from_slice(addr.as_ref());
    }
    coin_data[32..40].copy_from_slice(&balance.to_le_bytes());
    coin_data
}

pub(crate) fn native_coin_object_ref(
    sender_address: &str,
    object_id: &str,
    balance: u64,
) -> ObjectRef {
    let coin_data = native_coin_data(object_id, balance);
    let owner_kind = ObjectOwnerKind::AddressOwner(
        AccountAddress::from_hex_literal(sender_address).unwrap().to_hex_literal(),
    );
    let digest =
        object_digest_v1(object_id, 1, &owner_kind, &CoinModule::coin_type(GAS_COIN), &coin_data);
    ObjectRef::new(object_id.to_string(), 1, digest)
}

/// Legacy helper for tests that don't have a clear sender address.
/// Uses the object_id as the owner (incorrect but matches old test expectations).
pub(crate) fn native_coin_object_ref_legacy(object_id: &str, balance: u64) -> ObjectRef {
    native_coin_object_ref(object_id, object_id, balance)
}

pub(crate) fn signed_transfer_from(sender: &KeyPair) -> SignedTransaction {
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let sender_addr = &sender.address;
    let tx = Transaction::new_transfer_with_object_ref(
        sender.tagged_address(),
        native_coin_object_ref(sender_addr, "0xaaaa", 1_000_000),
        recipient.address,
        1,
    );
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    signed_tx
}

/// Attack-test variant: the coin ref uses the legacy (object-id-as-owner)
/// digest instead of the sender-address digest.
pub(crate) fn signed_transfer_from_legacy(sender: &KeyPair) -> SignedTransaction {
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let tx = Transaction::new_transfer_with_object_ref(
        sender.tagged_address(),
        native_coin_object_ref_legacy("0xaaaa", 1_000_000),
        recipient.address,
        1,
    );
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    signed_tx
}

pub(crate) fn signed_transfer_with_refs(
    sender: &KeyPair,
    recipient: &str,
    coin_object_id: &str,
    coin_balance: u64,
    gas_object_id: &str,
    gas_balance: u64,
) -> SignedTransaction {
    let sender_addr = &sender.address;
    let mut tx = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        native_coin_object_ref(sender_addr, coin_object_id, coin_balance),
        recipient.to_string(),
        1,
        100_000,
        1,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut tx {
        gas_payment.payment_objects =
            vec![native_coin_object_ref(sender_addr, gas_object_id, gas_balance)];
    }
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    signed_tx
}

/// Like [`signed_transfer_with_refs`] but takes the coin `ObjectRef`
/// verbatim (e.g. the ref discovered from a changeset that minted the
/// coin mid-wave) instead of recomputing its digest from assumed data.
pub(crate) fn signed_transfer_with_explicit_ref(
    sender: &KeyPair,
    recipient: &str,
    coin_ref: ObjectRef,
    gas_object_id: &str,
    gas_balance: u64,
) -> SignedTransaction {
    let mut tx = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        coin_ref,
        recipient.to_string(),
        1,
        100_000,
        1,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut tx {
        gas_payment.payment_objects =
            vec![native_coin_object_ref(&sender.address, gas_object_id, gas_balance)];
    }
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    signed_tx
}

/// DAG-test variant: refs digest over zero-UID coin data with the owner
/// kind spelled from the sender's tagged address. Must be paired with
/// [`fund_sender_with_native_coin`], whose funded coin data is also
/// zero-UID.
pub(crate) fn signed_transfer_with_refs_zero_uid(
    sender: &KeyPair,
    recipient: &str,
    coin_object_id: &str,
    coin_balance: u64,
    gas_object_id: &str,
    gas_balance: u64,
) -> SignedTransaction {
    let mut coin_data = vec![0u8; 40];
    coin_data[32..40].copy_from_slice(&coin_balance.to_le_bytes());
    let mut gas_data = vec![0u8; 40];
    gas_data[32..40].copy_from_slice(&gas_balance.to_le_bytes());

    let coin_owner_kind = ObjectOwnerKind::AddressOwner(sender.address.clone());
    let gas_owner_kind = ObjectOwnerKind::AddressOwner(sender.address.clone());

    let mut tx = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        ObjectRef::new(
            coin_object_id,
            1,
            object_digest_v1(
                coin_object_id,
                1,
                &coin_owner_kind,
                &CoinModule::coin_type(GAS_COIN),
                &coin_data,
            ),
        ),
        recipient.to_string(),
        1,
        100_000,
        1,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut tx {
        gas_payment.payment_objects = vec![ObjectRef::new(
            gas_object_id,
            1,
            object_digest_v1(
                gas_object_id,
                1,
                &gas_owner_kind,
                &CoinModule::coin_type(GAS_COIN),
                &gas_data,
            ),
        )];
    }
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    signed_tx
}

/// Queries-test variant: self-contained sender/recipient pair with
/// zero-UID coin data (see [`fund_account_with_coin`]).
pub(crate) fn signed_zero_uid_transfer() -> SignedTransaction {
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let mut coin_data = vec![0u8; 40];
    coin_data[32..40].copy_from_slice(&1_000_000u64.to_le_bytes());
    let owner_kind = ObjectOwnerKind::AddressOwner(sender.address.clone());
    let tx = Transaction::new_transfer_with_object_ref(
        sender.tagged_address(),
        ObjectRef::new(
            "0xaaaa",
            1,
            object_digest_v1(
                "0xaaaa",
                1,
                &owner_kind,
                &CoinModule::coin_type(GAS_COIN),
                &coin_data,
            ),
        ),
        recipient.address,
        1,
    );
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    signed_tx
}

/// DAG-test variant: transfer whose coin ref digest is a dummy string;
/// only the transaction hash/signature matter to vertex fixtures.
pub(crate) fn signed_transfer_with_dummy_digest() -> SignedTransaction {
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let tx = Transaction::new_transfer_with_object_ref(
        sender.tagged_address(),
        ObjectRef::new("0xaaaa", 1, "0xtestdigest".to_string()),
        recipient.address,
        1,
    );
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    signed_tx
}

pub(crate) fn signed_native_burn_with_gas_object(
    sender: &KeyPair,
    coin_object_id: &str,
    coin_balance: u64,
) -> SignedTransaction {
    let sender_addr = &sender.address;
    let mut tx = Transaction::new_burn_with_gas(sender.tagged_address(), 1, 100_000, 1);
    if let Transaction::ExecuteFunction { gas_payment, .. } = &mut tx {
        *gas_payment = Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(
                sender_addr,
                coin_object_id,
                coin_balance,
            )],
            owner: sender.address.clone(),
            budget: 100_000,
            price: 1,
            coin_type: None,
            price_version: None,
        });
    }
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    signed_tx
}

pub(crate) fn ptb_sign(sender: &KeyPair, ptb: Transaction) -> SignedTransaction {
    let mut signed = SignedTransaction::new(ptb);
    signed.sign(&sender.private_key, sender.curve_type).unwrap();
    signed
}

pub(crate) fn sender_account(sender: &KeyPair) -> AccountAddress {
    AccountAddress::from_hex_literal(&sender.address).unwrap()
}

pub(crate) fn transaction_coin_balance(data: &[u8]) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&data[32..40]);
    u64::from_le_bytes(bytes)
}

/// Canonical funding: creates the coin and syncs the matching TreasuryCap
/// total in the same apply (when a cap object exists), so supply views
/// stay consistent for both native and non-native token types.
pub(crate) fn fund_sender_with_coin(
    engine: &BlockchainEngine,
    address: &str,
    coin_object_id: &str,
    balance: u64,
) {
    fund_sender_with_coin_type(engine, address, coin_object_id, balance, GAS_COIN);
}

pub(crate) fn fund_sender_with_coin_type(
    engine: &BlockchainEngine,
    address: &str,
    coin_object_id: &str,
    balance: u64,
    token_type: &str,
) {
    let addr = AccountAddress::from_hex_literal(address).unwrap();
    let coin_data = native_coin_data(coin_object_id, balance);
    let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());

    let mut create_coin = ChangeSet::new();
    create_coin.created_objects.push((
        coin_object_id.to_string(),
        CreatedObject {
            owner: addr,
            owner_kind: ObjectOwnerKind::AddressOwner(addr.to_hex_literal()),
            uid: None,
            id: None,
            type_name: CoinModule::coin_type(token_type),
            data: coin_data,
            version: 1,
        },
    ));
    // Track non-native supply in the treasury object so supply invariants
    // (visible <= total) hold when the funded coin is later used as gas.
    // Updating the TreasuryCap object's data keeps the on-chain total in step
    // with the visible balance, and persist_treasury_cap_state syncs the
    // persisted supply record for subsequent mints to read. Native supply is
    // derived from the coin objects themselves, so no scalar update is needed.
    let normalized = CoinModule::normalize_token_type(token_type);
    let cap_type = format!("0x2::coin::TreasuryCap<{normalized}>");
    if let Ok(caps) = state.query_objects(None, None, Some(&cap_type), None, None)
        && let Some((cap_id, _)) = caps.into_iter().next()
        && let Ok(Some(stored)) = state.get_object(&cap_id)
    {
        let current = if stored.data.len() >= 40 {
            u64::from_le_bytes(stored.data[32..40].try_into().unwrap_or([0; 8]))
        } else {
            0
        };
        let next_total = current.saturating_add(balance);
        let mut updated = stored;
        updated.data[32..40].copy_from_slice(&next_total.to_le_bytes());
        updated.version = updated.version.saturating_add(1);
        create_coin.created_objects.push((
            cap_id,
            CreatedObject {
                owner: updated.owner,
                owner_kind: updated.owner_kind,
                uid: updated.uid,
                id: updated.id,
                type_name: updated.type_name,
                data: updated.data,
                version: updated.version,
            },
        ));
    }
    state.apply_changeset_without_supply_validation(&create_coin).unwrap();
}

/// Attack-test variant: creates the coin with no TreasuryCap sync at all.
pub(crate) fn fund_sender_with_coin_untracked(
    engine: &BlockchainEngine,
    owner: &str,
    coin_object_id: &str,
    balance: u64,
) {
    fund_sender_with_coin_type_untracked(engine, owner, coin_object_id, balance, GAS_COIN);
}

pub(crate) fn fund_sender_with_coin_type_untracked(
    engine: &BlockchainEngine,
    owner: &str,
    coin_object_id: &str,
    balance: u64,
    token_type: &str,
) {
    let addr = AccountAddress::from_hex_literal(owner).unwrap();
    let data = native_coin_data(coin_object_id, balance);
    let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
    let mut cs = ChangeSet::new();
    cs.created_objects.push((
        coin_object_id.to_string(),
        CreatedObject {
            owner: addr,
            owner_kind: ObjectOwnerKind::AddressOwner(addr.to_hex_literal()),
            uid: None,
            id: None,
            type_name: CoinModule::coin_type(token_type),
            data,
            version: 1,
        },
    ));
    state.apply_changeset_without_supply_validation(&cs).unwrap();
}

/// DAG-test variant (native coin only): zero-UID coin data, then a second
/// apply syncing the TreasuryCap from the persisted issued-supply scalar.
/// Requires a fresh engine with the native TreasuryCap present.
pub(crate) fn fund_sender_with_native_coin(
    engine: &BlockchainEngine,
    address: &str,
    coin_object_id: &str,
    balance: u64,
) {
    let owner = AccountAddress::from_hex_literal(address).unwrap();
    let mut coin_data = vec![0u8; 40];
    coin_data[32..40].copy_from_slice(&balance.to_le_bytes());
    let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
    let cap_type = CoinModule::treasury_cap_type(GAS_COIN);
    let (cap_id, cap) = state
        .get_objects_by_type(&cap_type)
        .unwrap()
        .into_iter()
        .next()
        .expect("fresh engine must have a native TreasuryCap object");

    let mut create_coin = ChangeSet::new();
    create_coin.created_objects.push((
        coin_object_id.to_string(),
        CreatedObject {
            owner,
            owner_kind: ObjectOwnerKind::AddressOwner(owner.to_hex_literal()),
            uid: None,
            id: None,
            type_name: CoinModule::coin_type(GAS_COIN),
            data: coin_data,
            version: 1,
        },
    ));
    state.apply_changeset_without_supply_validation(&create_coin).unwrap();

    let issued = state.issued_supply_for_token(GAS_COIN).unwrap();
    let mut cap_data = cap.data.clone();
    cap_data[32..40].copy_from_slice(&issued.saturating_add(balance).to_le_bytes());
    let mut update_cap = ChangeSet::new();
    update_cap.created_objects.push((
        cap_id,
        CreatedObject {
            owner: cap.owner,
            owner_kind: cap.owner_kind,
            uid: cap.uid,
            id: cap.id,
            type_name: cap.type_name,
            data: cap_data,
            version: cap.version,
        },
    ));
    state.apply_changeset_without_supply_validation(&update_cap).unwrap();
}

/// Queries-test variant: zero-UID coin data for an `AccountAddress` owner,
/// with the TreasuryCap synced from the persisted issued-supply scalar.
pub(crate) fn fund_account_with_coin(
    engine: &BlockchainEngine,
    owner: AccountAddress,
    coin_object_id: &str,
    balance: u64,
) {
    let mut coin_data = vec![0u8; 40];
    coin_data[32..40].copy_from_slice(&balance.to_le_bytes());
    let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
    let cap_type = CoinModule::treasury_cap_type(GAS_COIN);
    let (cap_id, cap) = state
        .get_objects_by_type(&cap_type)
        .unwrap()
        .into_iter()
        .next()
        .expect("fresh engine must have a native TreasuryCap object");

    let mut create_coin = ChangeSet::new();
    create_coin.created_objects.push((
        coin_object_id.to_string(),
        CreatedObject {
            owner,
            owner_kind: ObjectOwnerKind::AddressOwner(owner.to_hex_literal()),
            uid: None,
            id: None,
            type_name: format!("0x2::coin::Coin<{GAS_COIN}>"),
            data: coin_data,
            version: 1,
        },
    ));
    state.apply_changeset_without_supply_validation(&create_coin).unwrap();

    let issued = state.issued_supply_for_token(GAS_COIN).unwrap();
    let mut cap_data = cap.data.clone();
    cap_data[32..40].copy_from_slice(&issued.saturating_add(balance).to_le_bytes());
    let mut update_cap = ChangeSet::new();
    update_cap.created_objects.push((
        cap_id,
        CreatedObject {
            owner: cap.owner,
            owner_kind: cap.owner_kind,
            uid: cap.uid,
            id: cap.id,
            type_name: cap.type_name,
            data: cap_data,
            version: cap.version,
        },
    ));
    state.apply_changeset_without_supply_validation(&update_cap).unwrap();
}

/// Single-hash committed check for tests, delegating to the batch form.
///
/// This used to be a `#[allow(dead_code)]` inherent method on the engine
/// (`history.rs`), retained only for this test suite. It lives here now
/// so production code carries no test-only surface.
pub(crate) trait CommittedCheckExt {
    fn try_is_transaction_committed(&self, tx_hash: &[u8]) -> anyhow::Result<bool>;
}

impl CommittedCheckExt for BlockchainEngine {
    fn try_is_transaction_committed(&self, tx_hash: &[u8]) -> anyhow::Result<bool> {
        Ok(self.try_are_transactions_committed(&[tx_hash.to_vec()])?[0])
    }
}
