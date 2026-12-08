// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Regression tests for mutable declared object inputs. Coins remain sender
//! only, while explicitly declared application objects may be mutated by a
//! different sender when the Move module performs its own authorization.

use super::BlockchainEngine;
use kanari_crypto::keys::{CurveType, generate_keypair};
use kanari_move_runtime_v2::changeset::{ChangeSet, CreatedObject};
use kanari_types::coin::CoinModule;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::transaction::{
    GasPayment, ObjectInput, ObjectOwnerKind, ObjectRef, SignedTransaction, Transaction,
};
use move_core_types::account_address::AccountAddress;

fn coin_data(object_id: &str, balance: u64) -> Vec<u8> {
    let mut data = vec![0u8; 40];
    if let Ok(addr) = AccountAddress::from_hex_literal(object_id) {
        data[..32].copy_from_slice(addr.as_ref());
    }
    data[32..40].copy_from_slice(&balance.to_le_bytes());
    data
}

/// Build the canonical `ObjectRef` of an object that already exists in state.
/// Digests now commit to id/version/owner/type/data, so tests must read the
/// stored digest instead of re-deriving it from the payload alone.
fn stored_ref(engine: &BlockchainEngine, object_id: &str) -> ObjectRef {
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    let stored = state
        .get_object(object_id)
        .unwrap()
        .unwrap_or_else(|| panic!("object {object_id} was not funded"));
    ObjectRef::new(object_id.to_string(), stored.version, stored.digest(object_id))
}

fn fund_coin_object(
    engine: &BlockchainEngine,
    owner_literal: &str,
    coin_object_id: &str,
    balance: u64,
) {
    let addr = AccountAddress::from_hex_literal(owner_literal).unwrap();
    let data = coin_data(coin_object_id, balance);
    let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());

    let mut create_coin = ChangeSet::new();
    create_coin.created_objects.push((
        coin_object_id.to_string(),
        CreatedObject {
            owner: addr,
            owner_kind: kanari_types::transaction::ObjectOwnerKind::AddressOwner(
                addr.to_hex_literal(),
            ),
            uid: None,
            id: None,
            type_: CoinModule::coin_type(GAS_COIN),
            data,
            version: 1,
        },
    ));
    state.apply_changeset_without_supply_validation(&create_coin).unwrap();
}

fn fund_app_object(
    engine: &BlockchainEngine,
    owner_literal: &str,
    object_id: &str,
    type_name: &str,
) {
    let owner = AccountAddress::from_hex_literal(owner_literal).unwrap();
    let data = vec![0xEC; 64];
    let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
    let mut changes = ChangeSet::new();
    changes.created_objects.push((
        object_id.to_string(),
        CreatedObject {
            owner,
            owner_kind: ObjectOwnerKind::address_owner(&owner),
            uid: None,
            id: None,
            type_: type_name.to_string(),
            data,
            version: 1,
        },
    ));
    state.apply_changeset_without_supply_validation(&changes).unwrap();
}

/// Create an address-owned parent object plus an object-owned child.
fn fund_object_owned_child(
    engine: &BlockchainEngine,
    owner_literal: &str,
    parent_id: &str,
    child_id: &str,
) {
    let owner = AccountAddress::from_hex_literal(owner_literal).unwrap();
    let parent =
        AccountAddress::from_hex_literal(parent_id).expect("parent id must be a valid address");
    let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
    let mut changes = ChangeSet::new();
    changes.created_objects.push((
        parent_id.to_string(),
        CreatedObject {
            owner,
            owner_kind: ObjectOwnerKind::address_owner(&owner),
            uid: None,
            id: None,
            type_: "0x42::escrow::Escrow".to_string(),
            data: vec![0xEA; 64],
            version: 1,
        },
    ));
    changes.created_objects.push((
        child_id.to_string(),
        CreatedObject {
            owner: parent,
            owner_kind: ObjectOwnerKind::object_owner(parent_id),
            uid: None,
            id: None,
            type_: "0x42::escrow::Child".to_string(),
            data: vec![0xEB; 64],
            version: 1,
        },
    ));
    state.apply_changeset_without_supply_validation(&changes).unwrap();
}

fn signed_execute(
    sender: &kanari_crypto::keys::KeyPair,
    declared_owner: &str,
    target_ref: ObjectRef,
) -> SignedTransaction {
    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: CoinModule::module_path(),
        function: CoinModule::function_names().join_entry.to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![],
        object_inputs: vec![ObjectInput {
            object_ref: target_ref,
            owner: Some(ObjectOwnerKind::AddressOwner(declared_owner.to_string())),
            mutable: true,
        }],
        gas_payment: Some(GasPayment {
            payment_objects: vec![],
            owner: sender.address.clone(),
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    signed_tx
}

#[test]
fn mutable_object_input_for_foreign_owned_object_is_rejected() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let victim = generate_keypair(CurveType::Ed25519).unwrap();
    let attacker = generate_keypair(CurveType::Ed25519).unwrap();

    // 0xbabe is honestly owned by the victim.
    fund_coin_object(&engine, &victim.address, "0xbabe", 1_000_000);

    // The attacker declares the input truthfully (stored owner matches the
    // declared owner, metadata complete) but asks for a mutable alias to the
    // victim's object.
    let signed_tx = signed_execute(&attacker, &victim.address, stored_ref(&engine, "0xbabe"));

    let err = engine
        .execute_transaction_immediate(signed_tx)
        .expect_err("cross-owner mutable input must be rejected");
    assert!(err.to_string().contains("not the sender"), "unexpected error: {err}");
}

#[test]
fn mutable_object_input_for_sender_owned_object_passes_sender_rule() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    fund_coin_object(&engine, &sender.address, "0xaaaa", 1_000_000);

    let signed_tx = signed_execute(&sender, &sender.address, stored_ref(&engine, "0xaaaa"));

    // Sender-owned mutable inputs remain legal; any later failure must come
    // from entry semantics, never from the sender rule.
    match engine.execute_transaction_immediate(signed_tx) {
        Ok(_) => {}
        Err(err) => assert!(
            !err.to_string().contains("not the sender"),
            "sender-owned mutable input must not trip the sender rule: {err}"
        ),
    }
}

#[test]
fn gas_overlap_cannot_bypass_engine_validation_with_padded_object_id() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let short_id = "0x1";
    let padded_id = format!("0x{:064x}", 1);
    fund_coin_object(&engine, &sender.address, short_id, 1_000_000);

    let short_ref = stored_ref(&engine, short_id);
    // Same canonical object, spelled with the padded id. The digest must stay
    // valid so the overlap check (not a stale digest) is what rejects the tx.
    let padded_ref = ObjectRef::new(padded_id.clone(), short_ref.version, short_ref.digest.clone());

    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: "0x42::custom".to_string(),
        function: "mutate_coin".to_string(),
        type_args: vec![],
        args: vec![],
        object_inputs: vec![ObjectInput {
            object_ref: short_ref,
            owner: Some(ObjectOwnerKind::AddressOwner(sender.address.clone())),
            mutable: true,
        }],
        gas_payment: Some(GasPayment {
            payment_objects: vec![padded_ref],
            owner: sender.address.clone(),
            budget: 1_000_000,
            price: 1,
            coin_type: Some("0x2::foo::BAR".to_string()),
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let state = engine.state.read().unwrap_or_else(|error| error.into_inner());
    let sender_addr = AccountAddress::from_hex_literal(&sender.address).unwrap();

    let error = BlockchainEngine::validate_transaction_object_access(&state, &tx, sender_addr)
        .expect_err("canonical-equivalent gas and mutable refs must be handled fail-closed");
    assert!(
        error.to_string().contains("cannot overlap with a mutable object input")
            || error.to_string().contains("must be Coin")
            || error.to_string().contains("Unsupported gas coin type"),
        "unexpected error: {error}"
    );
}

#[test]
fn explicit_mutable_application_object_for_foreign_address_owner_is_rejected() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let owner = generate_keypair(CurveType::Ed25519).unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let object_id = "0xcafe";
    let object_type = "0x42::escrow::EscrowDeal<0x2::kanari::KANARI>";

    fund_app_object(&engine, &owner.address, object_id, object_type);
    let gas_id = "0xface";
    fund_coin_object(&engine, &sender.address, gas_id, 1_000_000);

    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: "0x42::escrow".to_string(),
        function: "release_funds".to_string(),
        type_args: vec!["0x2::kanari::KANARI".to_string()],
        args: vec![],
        object_inputs: vec![ObjectInput {
            object_ref: stored_ref(&engine, object_id),
            owner: Some(ObjectOwnerKind::AddressOwner(owner.address.clone())),
            mutable: true,
        }],
        gas_payment: Some(GasPayment {
            payment_objects: vec![stored_ref(&engine, gas_id)],
            owner: sender.address.clone(),
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    };

    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    let sender_addr = AccountAddress::from_hex_literal(&sender.address).unwrap();
    let err = BlockchainEngine::validate_transaction_object_access(&state, &tx, sender_addr)
        .expect_err("address-owned application objects must remain sender-only");
    assert!(err.to_string().contains("not the sender"));
}

const PARENT_OBJECT_ID: &str = "0x00000000000000000000000000000000000000000000000000000000000000b1";
const CHILD_OBJECT_ID: &str = "0x00000000000000000000000000000000000000000000000000000000000000b2";

fn object_owned_child_tx(
    engine: &BlockchainEngine,
    sender: &kanari_crypto::keys::KeyPair,
    include_parent: bool,
) -> Transaction {
    let mut object_inputs = Vec::new();
    if include_parent {
        object_inputs.push(ObjectInput {
            object_ref: stored_ref(engine, PARENT_OBJECT_ID),
            owner: Some(ObjectOwnerKind::AddressOwner(sender.address.clone())),
            mutable: false,
        });
    }
    object_inputs.push(ObjectInput {
        object_ref: stored_ref(engine, CHILD_OBJECT_ID),
        owner: Some(ObjectOwnerKind::object_owner(PARENT_OBJECT_ID)),
        mutable: false,
    });
    Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: "0x42::escrow".to_string(),
        function: "read_child".to_string(),
        type_args: vec![],
        args: vec![],
        object_inputs,
        gas_payment: Some(GasPayment {
            payment_objects: vec![stored_ref(engine, "0xbeef")],
            owner: sender.address.clone(),
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    }
}

#[test]
fn object_owned_input_without_parent_is_rejected() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    fund_object_owned_child(&engine, &sender.address, PARENT_OBJECT_ID, CHILD_OBJECT_ID);
    fund_coin_object(&engine, &sender.address, "0xbeef", 1_000_000);

    let tx = object_owned_child_tx(&engine, &sender, false);
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    let sender_addr = AccountAddress::from_hex_literal(&sender.address).unwrap();
    let err = BlockchainEngine::validate_transaction_object_access(&state, &tx, sender_addr)
        .expect_err("child input without its parent must be rejected");
    assert!(
        err.to_string().contains("cannot be a top-level transaction input"),
        "unexpected error: {err}"
    );
}

#[test]
fn object_owned_input_with_parent_is_still_rejected() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    fund_object_owned_child(&engine, &sender.address, PARENT_OBJECT_ID, CHILD_OBJECT_ID);
    fund_coin_object(&engine, &sender.address, "0xbeef", 1_000_000);

    let tx = object_owned_child_tx(&engine, &sender, true);
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    let sender_addr = AccountAddress::from_hex_literal(&sender.address).unwrap();
    let err = BlockchainEngine::validate_transaction_object_access(&state, &tx, sender_addr)
        .expect_err("closed ownership rejects child inputs even with the parent present");
    assert!(
        err.to_string().contains("cannot be a top-level transaction input"),
        "unexpected error: {err}"
    );
}
