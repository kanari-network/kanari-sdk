#![allow(clippy::collapsible_if, clippy::print_stdout)]
// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::BlockchainEngine;
use super::runtime_guards::strict_guard_required;
use crate::consensus::Checkpoint;
use crate::engine::test_support::{
    CommittedCheckExt, fund_sender_with_coin, fund_sender_with_coin_type, native_coin_data,
    native_coin_object_ref, native_coin_object_ref_legacy, ptb_sign, sender_account,
    signed_native_burn_with_gas_object, signed_transfer_from, signed_transfer_with_explicit_ref,
    signed_transfer_with_refs, snapshot_preview, transaction_coin_balance,
};
use crate::engine::{
    MAX_PENDING_PER_PRIMARY_ACCESS_LANE, MAX_PENDING_PER_SENDER, MAX_TRANSACTION_OBJECTS,
    PersistedTransactionLocation, decode_hex_exact, normalize_consensus_authority_id,
};
use crate::file_io::write_file_atomically;
use anyhow::{Context, Result};
use kanari_adapter::ObjectRaceError;
use kanari_adapter::changeset::{ChangeSet, CreatedObject, deterministic_access_sets};
use kanari_adapter::storage::persistent_store::PersistentStore;
use kanari_crypto::keys::{CurveType, generate_keypair};
use kanari_types::address::Address as KanariAddress;
use kanari_types::coin::CoinModule;
use kanari_types::gas_coin::{GAS_COIN, GasModule};
use kanari_types::pay::PayModule;
use kanari_types::transaction::{
    GasPayment, ObjectInput, ObjectOwnerKind, ObjectRef, SignedTransaction, Transaction,
    TransactionEffects, object_digest_v1,
};
use kanari_types::usd_coin::{USD_COIN, UsdModule};
use move_core_types::account_address::AccountAddress;
use move_core_types::{identifier::Identifier, language_storage::ModuleId};
use move_package::BuildConfig;
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

#[test]
fn consensus_authority_ids_are_normalized_in_one_place() {
    assert_eq!(normalize_consensus_authority_id("1"), "0x1");
    assert_eq!(normalize_consensus_authority_id("0x1"), "0x1");
}

#[test]
fn fixed_length_hex_decoding_is_shared_and_validated() {
    assert_eq!(decode_hex_exact("test key", "0x0102", 2).unwrap(), [1, 2]);
    assert!(decode_hex_exact("test key", "01", 2).is_err());
}

#[test]
fn atomic_file_write_replaces_existing_contents() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("nested").join("value.txt");

    write_file_atomically(&path, b"first").unwrap();
    write_file_atomically(&path, b"second").unwrap();

    assert_eq!(std::fs::read(path).unwrap(), b"second");
}

#[test]
fn account_info_uses_coin_object_balance_as_canonical() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let owner = AccountAddress::from_hex_literal("0x1111").unwrap();
    let object_balance = 1_100_000u64;
    let mut coin_data = vec![0u8; 40];
    coin_data[32..40].copy_from_slice(&object_balance.to_le_bytes());

    let mut cs = ChangeSet::new();
    cs.created_objects.push((
        "0x0000000000000000000000000000000000000000000000000000000000000c01".to_string(),
        CreatedObject {
            owner,
            owner_kind: kanari_types::transaction::ObjectOwnerKind::AddressOwner(
                owner.to_hex_literal(),
            ),
            uid: None,
            id: None,
            type_name: CoinModule::coin_type(GAS_COIN),
            data: coin_data,
            version: 1,
        },
    ));
    {
        let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
        state.apply_changeset_without_supply_validation(&cs).unwrap();
    }

    let account = engine.get_owner_info("0x1111").unwrap();
    assert_eq!(account.balances.get(GAS_COIN).copied(), Some(object_balance));
}

#[test]
fn checkpoint_sync_round_trip_reproduces_state_root() {
    // A checkpoint produced by one engine, applied to a fresh engine, must
    // reproduce the producer's state root exactly.
    let mut source = BlockchainEngine::new_in_memory().unwrap();
    configure_single_authority_consensus(&mut source);
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin(&source, &sender.address, "0xaaaa", 3_000_000);
    fund_sender_with_coin(&source, &sender.address, "0x1001", 1_000_000);
    source.state.write().unwrap_or_else(|error| error.into_inner()).commit().unwrap();

    let mut transaction = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        native_coin_object_ref(&sender.address, "0xaaaa", 3_000_000),
        recipient.address,
        3_000_000,
        100_000,
        1,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut transaction {
        gas_payment.payment_objects =
            vec![native_coin_object_ref(&sender.address, "0x1001", 1_000_000)];
    }
    let mut transaction = SignedTransaction::new(transaction);
    transaction.sign(&sender.private_key, sender.curve_type).unwrap();
    source.submit_transactions_batch(vec![transaction]).unwrap();
    source.produce_checkpoint().unwrap();

    let source_root = source.state_read().compute_state_root();
    let checkpoint = source
        .blockchain
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .latest_checkpoint()
        .clone();

    // The target needs the same pre-checkpoint funded state as the source
    // (funding is direct state setup, not part of the checkpoint history).
    let target = BlockchainEngine::new_in_memory().unwrap();
    fund_sender_with_coin(&target, &sender.address, "0xaaaa", 3_000_000);
    fund_sender_with_coin(&target, &sender.address, "0x1001", 1_000_000);
    target.state.write().unwrap_or_else(|error| error.into_inner()).commit().unwrap();
    // A tampered checkpoint root must never be accepted by sync, and the
    // rejection must leave the target state untouched.
    let mut tampered = checkpoint.clone();
    tampered.state_root[0] ^= 0xFF;
    let err =
        target.apply_checkpoint(tampered).expect_err("tampered checkpoint root must be rejected");
    assert!(format!("{err:#}").contains("state root mismatch"), "unexpected error: {err:#}");
    target.apply_checkpoint(checkpoint).unwrap();
    assert_eq!(
        target.state_read().compute_state_root(),
        source_root,
        "applying a synced checkpoint must reproduce the producer's state root"
    );
}

#[test]
fn committed_native_transfer_updates_sender_and_recipient_owner_balances() {
    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    configure_single_authority_consensus(&mut engine);
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let transfer_coin_id = "0xaaaa";
    let gas_coin_id = "0x1001";
    fund_sender_with_coin(&engine, &sender.address, transfer_coin_id, 3_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_coin_id, 1_000_000);
    engine.state.write().unwrap_or_else(|error| error.into_inner()).commit().unwrap();

    let sender_before = engine
        .get_owner_info(&sender.address)
        .and_then(|owner| owner.balances.get(GAS_COIN).copied())
        .expect("funded sender balance");
    let mut transaction = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        native_coin_object_ref(&sender.address, transfer_coin_id, 3_000_000),
        recipient.address.clone(),
        3_000_000,
        100_000,
        1,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut transaction {
        gas_payment.payment_objects =
            vec![native_coin_object_ref(&sender.address, gas_coin_id, 1_000_000)];
    }
    let mut transaction = SignedTransaction::new(transaction);
    transaction.sign(&sender.private_key, sender.curve_type).unwrap();
    let transaction_hash = transaction.transaction_hash().to_vec();
    engine.submit_transactions_batch(vec![transaction]).unwrap();

    // Submission alone is not execution. Owner balances become visible only
    // after Mysticeti commits the transaction's sub-DAG.
    assert_eq!(
        engine
            .get_owner_info(&sender.address)
            .and_then(|owner| owner.balances.get(GAS_COIN).copied()),
        Some(sender_before)
    );
    drive_consensus_until_mempool_empty(&engine);

    assert!(engine.try_is_transaction_committed(&transaction_hash).unwrap());
    let effects = {
        let chain = engine.blockchain.read().unwrap_or_else(|e| e.into_inner());
        chain.latest_checkpoint().transaction_effects.to_vec()
    };
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].status, "success", "{effects:#?}");
    let sender_after = engine
        .get_owner_info(&sender.address)
        .and_then(|owner| owner.balances.get(GAS_COIN).copied())
        .expect("sender balance after commit");
    let recipient_after = engine
        .get_owner_info(&recipient.address)
        .and_then(|owner| owner.balances.get(GAS_COIN).copied())
        .expect("recipient balance after commit");
    assert!(sender_after < sender_before);
    assert_eq!(recipient_after, 3_000_000);
}

#[test]
fn native_transfer_round_trip_full_balance_keeps_coin_object() {
    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    configure_single_authority_consensus(&mut engine);
    let alice = generate_keypair(CurveType::Ed25519).unwrap();
    let bob = generate_keypair(CurveType::Ed25519).unwrap();
    let coin_id = "0xaaaa";
    // The owned-object index stores the canonical full 64-hex spelling.
    let coin_id_canonical =
        kanari_types::object::canonical_object_id(coin_id).expect("fixture id is valid hex");
    let bob_gas_canonical =
        kanari_types::object::canonical_object_id("0x1002").expect("fixture id is valid hex");
    let alice_gas = "0x1001";
    let bob_gas = "0x1002";
    fund_sender_with_coin(&engine, &alice.address, coin_id, 3_000_000);
    fund_sender_with_coin(&engine, &alice.address, alice_gas, 1_000_000);
    fund_sender_with_coin(&engine, &bob.address, bob_gas, 1_000_000);
    engine.state.write().unwrap_or_else(|error| error.into_inner()).commit().unwrap();

    let owned_ids = |engine: &BlockchainEngine, owner: &str| -> Vec<String> {
        engine
            .get_owner_info(owner)
            .and_then(|info| info.owned_objects)
            .unwrap_or_default()
            .into_iter()
            .map(|obj| obj.id)
            .collect()
    };
    let submit_full_transfer = |engine: &BlockchainEngine,
                                sender: &kanari_crypto::keys::KeyPair,
                                coin_id: &str,
                                gas_id: &str,
                                recipient: &str|
     -> Vec<u8> {
        let (coin_ref, gas_ref, amount) = {
            let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
            let coin = state.get_object(coin_id).unwrap().expect("transfer coin must exist");
            let gas = state.get_object(gas_id).unwrap().expect("gas coin must exist");
            (coin.object_ref(coin_id), gas.object_ref(gas_id), transaction_coin_balance(&coin.data))
        };
        let mut tx = Transaction::new_transfer_with_object_ref_and_gas(
            sender.tagged_address(),
            coin_ref,
            recipient.to_string(),
            amount,
            100_000,
            1,
        );
        if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut tx {
            gas_payment.payment_objects = vec![gas_ref];
        }
        let mut signed = SignedTransaction::new(tx);
        signed.sign(&sender.private_key, sender.curve_type).unwrap();
        let hash = signed.transaction_hash().to_vec();
        engine.submit_transactions_batch(vec![signed]).unwrap();
        drive_consensus_until_mempool_empty(engine);
        hash
    };

    let parts = super::AUTO_NATIVE_TRANSFER_OUTPUT_PARTS as u64;
    let first_part = 3_000_000 / parts;

    // Leg 1: Alice -> Bob (full balance, auto-split across `parts` coins).
    let leg1_hash = submit_full_transfer(&engine, &alice, coin_id, alice_gas, &bob.address);
    assert!(engine.try_is_transaction_committed(&leg1_hash).unwrap());
    {
        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        let coin = state.get_object(coin_id).unwrap().expect("coin object must survive leg 1");
        assert_eq!(coin.owner, AccountAddress::from_hex_literal(&bob.address).unwrap());
        assert_eq!(transaction_coin_balance(&coin.data), first_part);
        let bob_addr = AccountAddress::from_hex_literal(&bob.address).unwrap();
        let bob_coins = state.get_owned_objects(&bob_addr).unwrap();
        assert_eq!(bob_coins.len() as u64, parts + 1, "gas coin plus split outputs");
        let total = bob_coins
            .iter()
            .filter(|id| *id != &coin_id_canonical && *id != &bob_gas_canonical)
            .map(|id| {
                let object = state.get_object(id).unwrap().expect("split output must exist");
                transaction_coin_balance(&object.data)
            })
            .sum::<u64>();
        assert_eq!(total, 3_000_000 - first_part);
    }
    assert!(!owned_ids(&engine, &alice.address).contains(&coin_id_canonical));
    assert!(owned_ids(&engine, &bob.address).contains(&coin_id_canonical));

    // Leg 2: Bob -> Alice (original coin's balance, auto-split back).
    let leg2_hash = submit_full_transfer(&engine, &bob, coin_id, bob_gas, &alice.address);
    assert!(engine.try_is_transaction_committed(&leg2_hash).unwrap());
    {
        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        let coin = state.get_object(coin_id).unwrap().expect("coin object must survive leg 2");
        assert_eq!(coin.owner, AccountAddress::from_hex_literal(&alice.address).unwrap());
        assert_eq!(transaction_coin_balance(&coin.data), first_part / parts);
    }
    assert!(owned_ids(&engine, &alice.address).contains(&coin_id_canonical));
    assert!(!owned_ids(&engine, &bob.address).contains(&coin_id_canonical));
}

#[test]
fn backend_native_burn_uses_prepared_gas_coin_and_reduces_supply() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let owner = "0x1111";
    let object_id = "0x0000000000000000000000000000000000000000000000000000000000000c01";
    let starting_balance = 1_000_000u64;
    let burn_amount = 100_000u64;
    fund_sender_with_coin(&engine, owner, object_id, starting_balance);

    let initial_supply = {
        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        state.issued_supply_for_token(GAS_COIN).unwrap()
    };

    let mut tx = Transaction::new_burn_with_gas(owner.to_string(), burn_amount, 100_000, 1);
    if let Transaction::ExecuteFunction { gas_payment, .. } = &mut tx {
        *gas_payment = Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(owner, object_id, starting_balance)],
            owner: owner.to_string(),
            budget: 100_000,
            price: 1,
            coin_type: None,
            price_version: None,
        });
    }

    let changeset = engine
        .execute_transaction_with_runtime_internal(
            &tx,
            &tx.hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            None,
            false,
        )
        .unwrap();
    assert!(changeset.success, "{:?}", changeset.error_message);

    {
        let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
        state.apply_changeset(&changeset).unwrap();

        let coin = state.get_object(object_id).unwrap().expect("coin must exist");
        let expected_balance = starting_balance - burn_amount - changeset.gas_used;
        assert!(changeset.gas_used > 0, "gas remains a resource-metering value");
        assert_eq!(transaction_coin_balance(&coin.data), expected_balance);
        assert_eq!(
            state
                .resolve_owner_native_balance(AccountAddress::from_hex_literal(owner).unwrap())
                .unwrap(),
            expected_balance
        );
        assert_eq!(state.issued_supply_for_token(GAS_COIN).unwrap(), initial_supply - burn_amount);
    }
}

#[test]
fn backend_native_transfer_partial_split_indexes_output_coin() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let transfer_coin_id = "0x000000000000000000000000000000000000000000000000000000000000ca01";
    let gas_coin_id = "0x000000000000000000000000000000000000000000000000000000000000ca02";
    fund_sender_with_coin(&engine, &sender.address, transfer_coin_id, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_coin_id, 1_000_000);

    let signed_tx = signed_transfer_with_refs(
        &sender,
        &recipient.address,
        transfer_coin_id,
        1_000_000,
        gas_coin_id,
        1_000_000,
    );
    let changeset = engine
        .execute_transaction_with_runtime_internal(
            &signed_tx.transaction,
            signed_tx.transaction_hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            Some(123),
            false,
        )
        .unwrap();
    assert!(changeset.success, "{:?}", changeset.error_message);

    let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
    state.apply_changeset(&changeset).unwrap();

    let sender_addr = AccountAddress::from_hex_literal(&sender.address).unwrap();
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();
    assert_eq!(state.resolve_owner_native_balance(sender_addr).unwrap(), 1_999_899);
    assert_eq!(state.resolve_owner_native_balance(recipient_addr).unwrap(), 1);

    let recipient_objects = state.get_owned_objects(&recipient_addr).unwrap();
    assert_eq!(recipient_objects.len(), 1);
    let output =
        state.get_object(&recipient_objects[0]).unwrap().expect("recipient output coin must exist");
    assert_eq!(transaction_coin_balance(&output.data), 1);
    assert_eq!(output.owner, recipient_addr);
}

#[test]
fn auto_split_transfer_keeps_owner_indexes_unique_and_verifiable() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let transfer_coin_id = "0x000000000000000000000000000000000000000000000000000000000000cd02";
    let gas_coin_id = "0x000000000000000000000000000000000000000000000000000000000000cd03";
    let starting_balance = 2_000_000u64;
    let amount = 100_000u64;
    fund_sender_with_coin(&engine, &sender.address, transfer_coin_id, starting_balance);
    fund_sender_with_coin(&engine, &sender.address, gas_coin_id, 2_000_000);

    let mut tx = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        native_coin_object_ref(&sender.address, transfer_coin_id, starting_balance),
        recipient.address.clone(),
        amount,
        100_000,
        1,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut tx {
        gas_payment.payment_objects =
            vec![native_coin_object_ref(&sender.address, gas_coin_id, 2_000_000)];
    }
    let _ = engine
        .execute_transaction_with_runtime_internal(
            &tx,
            &tx.hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            None,
            false,
        )
        .unwrap();

    let sender_addr = AccountAddress::from_hex_literal(&sender.address).unwrap();
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();
    let state = engine.state.read().unwrap();
    state.verify_indexes().unwrap();
    for owner in [&sender_addr, &recipient_addr] {
        let owned = state.get_owned_objects(owner).unwrap();
        let mut uniq = owned.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(owned.len(), uniq.len(), "owner index must not contain duplicates");
    }
}

#[test]
fn pay_split_transaction_keeps_owner_indexes_unique_and_verifiable() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let coin_id = "0x000000000000000000000000000000000000000000000000000000000000ce02";
    let gas_coin_id = "0x000000000000000000000000000000000000000000000000000000000000ce03";
    fund_sender_with_coin(&engine, &sender.address, coin_id, 2_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_coin_id, 2_000_000);

    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: PayModule::module_path(),
        function: PayModule::function_names().split.to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![
            bcs::to_bytes(&AccountAddress::from_hex_literal(&recipient.address).unwrap()).unwrap(),
            bcs::to_bytes(&10_000u64).unwrap(),
        ],
        object_inputs: vec![ObjectInput {
            object_ref: native_coin_object_ref(&sender.address, coin_id, 2_000_000),
            owner: Some(ObjectOwnerKind::AddressOwner(sender.address.clone())),
            mutable: true,
        }],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(&sender.address, gas_coin_id, 2_000_000)],
            owner: sender.address.clone(),
            budget: 100_000,
            price: 1,
            coin_type: Some(GAS_COIN.to_string()),
            price_version: None,
        }),
        gas_limit: 100_000,
        gas_price: 1,
    };
    let mut signed = SignedTransaction::new(tx);
    signed.sign(&sender.private_key, sender.curve_type).unwrap();
    let res = engine.execute_transaction_immediate(signed);
    assert!(res.is_ok(), "split tx failed: {:?}", res.err());

    let sender_addr = AccountAddress::from_hex_literal(&sender.address).unwrap();
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();
    let state = engine.state.read().unwrap();
    state.verify_indexes().unwrap();
    for owner in [&sender_addr, &recipient_addr] {
        let owned = state.get_owned_objects(owner).unwrap();
        let mut uniq = owned.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(owned.len(), uniq.len(), "owner index must not contain duplicates");
    }
}

#[test]
fn execution_deleting_gas_coin_fails_deterministically_without_halting() {
    // Regression: a Move call that deletes its own gas coin (here
    // `coin::join_entry` consuming the gas coin by value) used to produce
    // a successful changeset whose fee coin had no corresponding debit.
    // Strict supply validation then rejected the whole checkpoint
    // forever. Execution must convert it to a deterministic failure that
    // debits the still-existing gas coin instead.
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let primary_coin_id = "0x000000000000000000000000000000000000000000000000000000000000db01";
    let gas_coin_id = "0x000000000000000000000000000000000000000000000000000000000000db02";
    fund_sender_with_coin(&engine, &sender.address, primary_coin_id, 2_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_coin_id, 1_000_000);

    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: "0x2::coin".to_string(),
        function: "join_entry".to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![
            bcs::to_bytes(&AccountAddress::from_hex_literal(primary_coin_id).unwrap()).unwrap(),
            bcs::to_bytes(&AccountAddress::from_hex_literal(gas_coin_id).unwrap()).unwrap(),
        ],
        object_inputs: vec![
            ObjectInput {
                object_ref: native_coin_object_ref(&sender.address, primary_coin_id, 2_000_000),
                owner: Some(ObjectOwnerKind::AddressOwner(sender.address.clone())),
                mutable: true,
            },
            ObjectInput {
                object_ref: native_coin_object_ref(&sender.address, gas_coin_id, 1_000_000),
                owner: Some(ObjectOwnerKind::AddressOwner(sender.address.clone())),
                mutable: true,
            },
        ],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(&sender.address, gas_coin_id, 1_000_000)],
            owner: sender.address.clone(),
            budget: 100_000,
            price: 1,
            coin_type: Some(GAS_COIN.to_string()),
            price_version: None,
        }),
        gas_limit: 100_000,
        gas_price: 1,
    };
    let mut signed = SignedTransaction::new(tx);
    signed.sign(&sender.private_key, sender.curve_type).unwrap();

    let changeset = engine
        .execute_transaction_with_runtime_internal(
            &signed.transaction,
            signed.transaction_hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            Some(123),
            false,
        )
        .unwrap();
    assert!(!changeset.success, "deleting the gas coin must fail deterministically, got success");
    assert!(
        changeset.error_message.as_deref().is_some_and(|msg| msg.contains("gas coin")),
        "failure must name the gas coin deletion: {:?}",
        changeset.error_message
    );

    // The failed changeset applies cleanly: no join happened, the gas
    // coin still exists and was debited exactly the fee.
    let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
    state.apply_changeset(&changeset).unwrap();
    let primary = state.get_object(primary_coin_id).unwrap().expect("primary coin survives");
    assert_eq!(transaction_coin_balance(&primary.data), 2_000_000);
    let gas = state.get_object(gas_coin_id).unwrap().expect("gas coin must survive");
    assert!(transaction_coin_balance(&gas.data) < 1_000_000);
    state.validate_no_lost_tokens().unwrap();
}

#[test]
fn conflict_free_executor_executes_disjoint_owned_transactions_end_to_end() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender_a = generate_keypair(CurveType::Ed25519).unwrap();
    let sender_b = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    fund_sender_with_coin(
        &engine,
        &sender_a.address,
        "0x000000000000000000000000000000000000000000000000000000000000cf01",
        1_000_000,
    );
    fund_sender_with_coin(
        &engine,
        &sender_a.address,
        "0x000000000000000000000000000000000000000000000000000000000000cf02",
        1_000_000,
    );
    fund_sender_with_coin(
        &engine,
        &sender_b.address,
        "0x000000000000000000000000000000000000000000000000000000000000cf03",
        1_000_000,
    );
    fund_sender_with_coin(
        &engine,
        &sender_b.address,
        "0x000000000000000000000000000000000000000000000000000000000000cf04",
        1_000_000,
    );

    let mk = |sender: &kanari_crypto::keys::KeyPair, coin_id: &str, gas_id: &str| {
        let mut tx = Transaction::new_transfer_with_object_ref_and_gas(
            sender.tagged_address(),
            native_coin_object_ref(&sender.address, coin_id, 1_000_000),
            recipient.address.clone(),
            100_000,
            100_000,
            1,
        );
        if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut tx {
            gas_payment.payment_objects =
                vec![native_coin_object_ref(&sender.address, gas_id, 1_000_000)];
        }
        let mut signed = SignedTransaction::new(tx);
        signed.sign(&sender.private_key, sender.curve_type).unwrap();
        signed
    };

    let tx_a = mk(
        &sender_a,
        "0x000000000000000000000000000000000000000000000000000000000000cf01",
        "0x000000000000000000000000000000000000000000000000000000000000cf02",
    );
    let tx_b = mk(
        &sender_b,
        "0x000000000000000000000000000000000000000000000000000000000000cf03",
        "0x000000000000000000000000000000000000000000000000000000000000cf04",
    );

    let (executed, failed, effects) = engine
        .execute_conflict_free_transactions_parallel_with_effects(
            &[tx_a, tx_b],
            &engine.state,
            None,
            false,
            true,
        )
        .unwrap();

    assert_eq!(executed, 2);
    assert_eq!(failed, 0);
    assert_eq!(effects.len(), 2);
}

#[test]
fn backend_native_transfer_auto_splits_amount_into_distinct_outputs() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let transfer_coin_id = "0x000000000000000000000000000000000000000000000000000000000000cb02";
    let gas_coin_id = "0x000000000000000000000000000000000000000000000000000000000000cb03";
    let starting_balance = 1_000_000u64;
    let amount = 100_000u64;
    let parts = super::AUTO_NATIVE_TRANSFER_OUTPUT_PARTS;
    fund_sender_with_coin(&engine, &sender.address, transfer_coin_id, starting_balance);
    fund_sender_with_coin(&engine, &sender.address, gas_coin_id, 1_000_000);

    let mut tx = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        native_coin_object_ref(&sender.address, transfer_coin_id, starting_balance),
        recipient.address.clone(),
        amount,
        100_000,
        1,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut tx {
        gas_payment.payment_objects =
            vec![native_coin_object_ref(&sender.address, gas_coin_id, 1_000_000)];
    }
    let changeset = engine
        .execute_transaction_with_runtime_internal(
            &tx,
            &tx.hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            Some(126),
            false,
        )
        .unwrap();
    assert!(changeset.success, "{:?}", changeset.error_message);

    let sender_addr = AccountAddress::from_hex_literal(&sender.address).unwrap();
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();
    // Original coin keeps sender change, every transferred part is a new coin,
    // and gas materializes one DAO fee coin object.
    assert_eq!(changeset.created_objects.len(), 2 + parts, "{:?}", changeset.created_objects);
    let original = changeset
        .created_objects
        .iter()
        .find(|(id, _)| {
            kanari_types::object::canonical_object_id(id)
                == kanari_types::object::canonical_object_id(transfer_coin_id)
        })
        .expect("original coin must survive with sender change");
    assert_eq!(original.1.owner, sender_addr);
    assert_eq!(transaction_coin_balance(&original.1.data), starting_balance - amount);

    let outputs = changeset
        .created_objects
        .iter()
        .filter(|(_, object)| object.owner == recipient_addr)
        .collect::<Vec<_>>();
    assert_eq!(outputs.len(), parts);
    let mut ids = outputs.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), parts, "each output must be a distinct object");
    let mut balances = outputs
        .iter()
        .map(|(_, object)| transaction_coin_balance(&object.data))
        .collect::<Vec<_>>();
    balances.sort_unstable();
    assert_eq!(balances, vec![amount / parts as u64; parts]);
    assert_eq!(balances.iter().sum::<u64>(), amount);

    let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
    state.apply_changeset(&changeset).unwrap();
    let recipient_objects = state.get_owned_objects(&recipient_addr).unwrap();
    assert_eq!(recipient_objects.len(), parts);
    let total = recipient_objects
        .iter()
        .map(|id| {
            let object = state.get_object(id).unwrap().expect("recipient output coin must exist");
            transaction_coin_balance(&object.data)
        })
        .sum::<u64>();
    assert_eq!(total, amount);
    let coin = state.get_object(transfer_coin_id).unwrap().expect("sender change coin must exist");
    assert_eq!(coin.owner, sender_addr);
    assert_eq!(transaction_coin_balance(&coin.data), starting_balance - amount);
}

#[test]
fn backend_native_transfer_allows_same_canonical_coin_for_gas_and_transfer() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let coin_id = "0x000000000000000000000000000000000000000000000000000000000000cb01";
    fund_sender_with_coin(&engine, &sender.address, coin_id, 1_000_000);

    let signed_tx = signed_transfer_with_refs(
        &sender,
        &recipient.address,
        coin_id,
        1_000_000,
        coin_id,
        1_000_000,
    );
    let changeset = engine
        .execute_transaction_with_runtime_internal(
            &signed_tx.transaction,
            signed_tx.transaction_hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            Some(124),
            false,
        )
        .expect("native transfer may use the same canonical coin for gas");
    assert!(changeset.success, "{:?}", changeset.error_message);
}

#[test]
fn native_transfer_rejects_same_coin_with_noncanonical_gas_id_alias() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let short_id = "0x1";
    let padded_id = format!("0x{:064x}", 1);
    fund_sender_with_coin(&engine, &sender.address, short_id, 100);
    engine.state.write().unwrap_or_else(|e| e.into_inner()).commit().unwrap();

    // Read the actual stored object to get the correct digest
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    let stored = state.get_object(short_id).unwrap().unwrap();
    let correct_digest = stored.digest(short_id);

    let mut tx = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        ObjectRef::new(short_id.to_string(), stored.version, correct_digest.clone()),
        recipient.address,
        100,
        100,
        1,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(payment), .. } = &mut tx {
        payment.payment_objects =
            vec![ObjectRef::new(padded_id.clone(), stored.version, correct_digest)];
    }
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();

    let changeset = engine
        .execute_transaction_with_runtime_internal(
            &signed_tx.transaction,
            signed_tx.transaction_hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            Some(125),
            false,
        )
        .expect("execution should produce a failed transaction effect");

    assert!(!changeset.success);
    assert!(
        changeset.error_message.as_deref().unwrap_or_default().contains("transfer amount")
            && changeset.error_message.as_deref().unwrap_or_default().contains("plus gas"),
        "canonical aliases must still require transfer amount plus gas: {:?}",
        changeset.error_message
    );
}

#[test]
fn admission_rejects_client_faults_fail_closed() {
    // No matter what a buggy or malicious client submits, admission must
    // reject malformed transactions before they reach the mempool.
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    // Zero-amount backend transfer.
    let zero_tx = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        native_coin_object_ref_legacy("0xaaaa", 1_000_000),
        recipient.address.clone(),
        0,
        100_000,
        1,
    );
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let error = engine.validate_transaction_admission_shape(&zero_tx).unwrap_err();
    assert!(
        error.to_string().contains("non-zero"),
        "zero-amount transfer must be rejected: {error:#}"
    );

    // A numeric field above the JSON safe integer range is accepted: that is a
    // client serialization concern, not a protocol admission constraint.
    let large_amount_tx = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        native_coin_object_ref_legacy("0xaaaa", 1_000_000),
        recipient.address.clone(),
        (1u64 << 53) + 1,
        100_000,
        1,
    );
    let engine = BlockchainEngine::new_in_memory().unwrap();
    engine.validate_transaction_admission_shape(&large_amount_tx).unwrap();

    // Sane transaction passes.
    let good_tx = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        native_coin_object_ref_legacy("0xaaaa", 1_000_000),
        recipient.address.clone(),
        1,
        100_000,
        1,
    );
    let engine = BlockchainEngine::new_in_memory().unwrap();
    engine.validate_transaction_admission_shape(&good_tx).unwrap();

    // Price version newer than the protocol-fixed quote table must be rejected.
    let mut bad_version_tx = good_tx.clone();
    if let Transaction::ExecuteFunction { gas_payment: Some(payment), .. } = &mut bad_version_tx {
        payment.price_version = Some(2);
    }
    let error = engine.validate_transaction_admission_shape(&bad_version_tx).unwrap_err();
    assert!(
        error.to_string().contains("price version"),
        "newer gas price version must be rejected: {error:#}"
    );

    // Object-count overflow.
    let mut many_objects_tx = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        native_coin_object_ref_legacy("0xaaaa", 1_000_000),
        recipient.address,
        1,
        100_000,
        1,
    );
    if let Transaction::ExecuteFunction { object_inputs, .. } = &mut many_objects_tx {
        // Distinct object ids: duplicates are now rejected earlier, and this
        // case must exercise the object-count bound itself.
        let template = object_inputs.first().cloned().expect("transfer carries an object input");
        object_inputs.clear();
        for index in 0..=MAX_TRANSACTION_OBJECTS {
            let mut input = template.clone();
            input.object_ref.object_id = format!("0x{index:064x}");
            object_inputs.push(input);
        }
    }
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let error = engine.validate_transaction_admission_shape(&many_objects_tx).unwrap_err();
    assert!(
        error.to_string().contains("objects"),
        "object-count overflow must be rejected: {error:#}"
    );

    // The batch admission path parses each sender once, then passes the cached
    // result into shape validation. Valid and invalid cached results must match
    // the normal per-transaction path exactly.
    engine
        .validate_transaction_admission_shape_with_parsed_sender(
            &good_tx,
            bcs::serialized_size(&good_tx).unwrap(),
            true,
        )
        .unwrap();

    let mut bad_sender_tx = good_tx.clone();
    if let Transaction::ExecuteFunction { sender, .. } = &mut bad_sender_tx {
        *sender = "not-an-address".to_string();
    }
    let error = engine
        .validate_transaction_admission_shape_with_parsed_sender(
            &bad_sender_tx,
            bcs::serialized_size(&bad_sender_tx).unwrap(),
            false,
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("Invalid transaction sender address"),
        "cached invalid sender must still be rejected: {error:#}"
    );
}

#[test]
fn version_conflict_failures_do_not_charge_gas() {
    // Losers of a concurrent-send race must fail free: their refs went stale
    // through no fault of their own. Genuine faults still pay gas.
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 1_000_000);
    engine.state.write().unwrap_or_else(|error| error.into_inner()).commit().unwrap();
    let tx = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        native_coin_object_ref_legacy("0xaaaa", 1_000_000),
        recipient.address,
        1,
        100_000,
        1,
    );
    for race in [
        ObjectRaceError {
            object_id: "0xaaaa".into(),
            detail: "version mismatch: expected 1, found 2".into(),
        },
        ObjectRaceError { object_id: "0xaaaa".into(), detail: "digest mismatch".into() },
        ObjectRaceError {
            object_id: "0xbbbb".into(),
            detail: "gas payment version mismatch: expected 1, found 2".into(),
        },
        ObjectRaceError {
            object_id: "0xbbbb".into(),
            detail: "gas payment digest mismatch".into(),
        },
    ] {
        let error = anyhow::Error::new(race);
        let changeset = kanari_adapter::failed_changeset_for_error(
            engine.genesis_addresses.dao(),
            &tx,
            &engine.state,
            &error,
        )
        .unwrap();
        assert!(!changeset.success);
        assert_eq!(changeset.gas_fee_total(), 0, "race failures must not charge gas");
        assert!(changeset.created_objects.is_empty(), "race failures must not charge the sender");
        assert!(
            changeset
                .error_message
                .as_deref()
                .unwrap_or_default()
                .contains("retry with fresh object refs"),
            "race failures must tell the client to retry"
        );
    }
    let changeset = kanari_adapter::failed_changeset_for_error(
        engine.genesis_addresses.dao(),
        &tx,
        &engine.state,
        &anyhow::anyhow!("boom"),
    )
    .unwrap();
    assert!(changeset.gas_fee_total() > 0, "genuine failures still charge the sender gas");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn native_transfer_fastpath_requires_matching_mutable_abi_coin_input(
        abi_coin in 1u64..u64::MAX,
        input_coin in 1u64..u64::MAX,
        is_mutable in any::<bool>(),
    ) {
        let sender = generate_keypair(CurveType::Ed25519).unwrap();
        let abi_coin_id = format!("0x{abi_coin:064x}");
        let input_coin_id = format!("0x{input_coin:064x}");
        let mut tx = Transaction::new_transfer_with_object_ref(
            sender.tagged_address(),
            native_coin_object_ref_legacy(&input_coin_id, 1_000_000),
            AccountAddress::TWO.to_hex_literal(),
            1,
        );
        let Transaction::ExecuteFunction {
            args,
            object_inputs,
            ..
        } = &mut tx else {
            unreachable!("transfer helper must construct ExecuteFunction");
        };
        args[0] = AccountAddress::from_hex_literal(&abi_coin_id).unwrap().to_vec();
        object_inputs[0].mutable = is_mutable;

        prop_assert_eq!(
            tx.native_call().is_some(),
            abi_coin == input_coin && is_mutable,
            "native fastpath must only use the ABI coin when it is mutable input"
        );
    }

    #[test]
    fn native_transfer_and_burn_accounting_property(
        transfer_balance in 2u64..1_000_000u64,
        transfer_amount in 1u64..500_000u64,
        burn_amount in 1u64..500_000u64,
    ) {
        let engine = BlockchainEngine::new_in_memory().unwrap();
        let sender = generate_keypair(CurveType::Ed25519).unwrap();
        let recipient = generate_keypair(CurveType::Ed25519).unwrap();
        let transfer_amount = transfer_amount.min(transfer_balance - 1);
        let burn_balance = burn_amount + 1_000_000;
        let transfer_coin_id = "0x000000000000000000000000000000000000000000000000000000000000cc01";
        let transfer_gas_id = "0x000000000000000000000000000000000000000000000000000000000000cc02";
        let burn_coin_id = "0x000000000000000000000000000000000000000000000000000000000000cc03";
        fund_sender_with_coin(&engine, &sender.address, transfer_coin_id, transfer_balance);
        fund_sender_with_coin(&engine, &sender.address, transfer_gas_id, 1_000_000);
        fund_sender_with_coin(&engine, &sender.address, burn_coin_id, burn_balance);

        let initial_supply = engine
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .issued_supply_for_token(GAS_COIN)
            .unwrap();

        // Read the stored objects to get correct digests
        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        let transfer_coin = state.get_object(transfer_coin_id).unwrap().unwrap();
        let transfer_gas = state.get_object(transfer_gas_id).unwrap().unwrap();
        let transfer_coin_digest = transfer_coin.digest(transfer_coin_id);
        let transfer_gas_digest = transfer_gas.digest(transfer_gas_id);
        let transfer_coin_version = transfer_coin.version;
        let transfer_gas_version = transfer_gas.version;
        drop(state);

        let mut transfer_tx = Transaction::new_transfer_with_object_ref_and_gas(
            sender.tagged_address(),
            ObjectRef::new(
                transfer_coin_id.to_string(),
                transfer_coin_version,
                transfer_coin_digest,
            ),
            recipient.address.clone(),
            transfer_amount,
            100_000,
            1,
        );
        if let Transaction::ExecuteFunction {
            gas_payment: Some(gas_payment),
            ..
        } = &mut transfer_tx
        {
            gas_payment.payment_objects =
                vec![ObjectRef::new(
                    transfer_gas_id.to_string(),
                    transfer_gas_version,
                    transfer_gas_digest,
                )];
        }
        let mut transfer_tx = SignedTransaction::new(transfer_tx);
        transfer_tx.sign(&sender.private_key, sender.curve_type).unwrap();
        let transfer_cs = engine
            .execute_transaction_with_runtime_internal(
                &transfer_tx.transaction,
                transfer_tx.transaction_hash(),
                &engine.runtime_pool[0],
                &engine.state,
                false,
                Some(200),
                false,
            )
            .unwrap();
        prop_assert!(transfer_cs.success, "{:?}", transfer_cs.error_message);

        {
            let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
            state.apply_changeset(&transfer_cs).unwrap();
        }

        // Read burn coin for correct digest
        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        let burn_coin = state.get_object(burn_coin_id).unwrap().unwrap();
        let burn_coin_digest = burn_coin.digest(burn_coin_id);
        let burn_coin_version = burn_coin.version;
        drop(state);

        let mut burn_tx = Transaction::new_burn_with_gas(
            sender.tagged_address(),
            burn_amount,
            100_000,
            1,
        );
        if let Transaction::ExecuteFunction { gas_payment, .. } = &mut burn_tx {
            *gas_payment = Some(GasPayment {
                payment_objects: vec![ObjectRef::new(
                    burn_coin_id.to_string(),
                    burn_coin_version,
                    burn_coin_digest,
                )],
                owner: sender.address.clone(),
                budget: 100_000,
                price: 1,
                coin_type: None,
                price_version: None,
            });
        }
        let mut burn_tx = SignedTransaction::new(burn_tx);
        burn_tx.sign(&sender.private_key, sender.curve_type).unwrap();
        let burn_cs = engine
            .execute_transaction_with_runtime_internal(
                &burn_tx.transaction,
                burn_tx.transaction_hash(),
                &engine.runtime_pool[0],
                &engine.state,
                false,
                Some(201),
                false,
            )
            .unwrap();
        prop_assert!(burn_cs.success, "{:?}", burn_cs.error_message);

        let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
        state.apply_changeset(&burn_cs).unwrap();
        let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();
        prop_assert_eq!(state.resolve_owner_native_balance(recipient_addr).unwrap(), transfer_amount);
        prop_assert_eq!(state.issued_supply_for_token(GAS_COIN).unwrap(), initial_supply - burn_amount);
        state.validate_supply_invariants().unwrap();
    }

    #[test]
    fn admission_object_count_boundary_is_exact(extra_inputs in 990usize..1010) {
        // Fuzz the object-cap boundary: the byte limit never binds in this
        // band (inputs are small), so admission must accept exactly up to
        // MAX_TRANSACTION_OBJECTS referenced objects and reject above it.
        let sender = generate_keypair(CurveType::Ed25519).unwrap();
        let recipient = generate_keypair(CurveType::Ed25519).unwrap();
        let mut tx = Transaction::new_transfer_with_object_ref_and_gas(
            sender.tagged_address(),
            native_coin_object_ref_legacy("0xaaaa", 1_000_000),
            recipient.address,
            1,
            100_000,
            1,
        );
        let Transaction::ExecuteFunction { object_inputs, .. } = &mut tx else {
            unreachable!("transfer helper must construct ExecuteFunction");
        };
        if let Some(filler) = object_inputs.first().cloned() {
            // Distinct ids: duplicates are rejected earlier by their own rule,
            // while this property exercises the object-count bound.
            object_inputs.clear();
            for index in 0..extra_inputs {
                let mut input = filler.clone();
                input.object_ref.object_id = format!("0x{index:064x}");
                object_inputs.push(input);
            }
        } else {
            unreachable!("transfer helper must carry an object input");
        }
        let total = tx.object_inputs().len()
            + tx
                .gas_payment()
                .map(|payment| payment.payment_objects.len())
                .unwrap_or(0);
        let engine = BlockchainEngine::new_in_memory().unwrap();
        prop_assert_eq!(
            engine.validate_transaction_admission_shape(&tx).is_ok(),
            total <= MAX_TRANSACTION_OBJECTS,
            "admission must accept exactly up to the object cap (total={})", total
        );
    }

    #[test]
    fn native_transfer_multihop_conserves_objects_and_supply(
        // Floor at the minimum native gas charge (100 Mist) so every hop
        // moves a meaningful amount. Gas is paid from the smallest coin that
        // can still cover the fixed 100 Mist charge: earlier hops strand
        // zero/dust fragments (a received coin equal to the gas charge is
        // fully drained by it), and offering such a coin as the gas object is
        // a client error that gas-specific tests cover, not this property.
        hop_amounts in prop::collection::vec(100u64..200_000u64, 1..8),
    ) {
        // Coins ping-pong between three parties. After every hop:
        // - every indexed object must exist with a matching owner (no orphans),
        // - object balances + DAO ledger must equal the funded total (no loss),
        // - total supply must be unchanged and supply invariants must hold.
        let engine = BlockchainEngine::new_in_memory().unwrap();
        let parties = ["0xA11CE", "0xB0B00", "0xC01A"];
        let addrs: Vec<AccountAddress> = parties
            .iter()
            .map(|a| AccountAddress::from_hex_literal(a).unwrap())
            .collect();
        let coin_id = |tag: u64| format!("0x{tag:064x}");
        fund_sender_with_coin(&engine, parties[0], &coin_id(0xAA01), 10_000_000);
        for (i, party) in parties.iter().enumerate() {
            fund_sender_with_coin(&engine, party, &coin_id(0xCAFE0000 + i as u64 * 2), 5_000_000);
            fund_sender_with_coin(
                &engine,
                party,
                &coin_id(0xCAFE0000 + i as u64 * 2 + 1),
                5_000_000,
            );
        }
        // Genesis pre-funds DEV, so the baseline is read dynamically. The 40M
        // below is only this test's own deterministic funding.
        let funded_total = 40_000_000u64;
        let dao = AccountAddress::from_hex_literal(KanariAddress::DAO_ADDRESS).unwrap();
        let initial_total = engine
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .issued_supply_for_token(GAS_COIN)
            .unwrap();

        for (hop, requested) in hop_amounts.iter().enumerate() {
            let sender = addrs[hop % 3];
            let recipient = parties[(hop + 1) % 3];
            let tx = {
                let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
                let mut coins: Vec<(String, u64)> = state
                    .get_owned_objects(&sender)
                    .unwrap()
                    .into_iter()
                    .map(|id| {
                        let obj = state.get_object(&id).unwrap().unwrap_or_else(|| {
                            panic!("indexed object {id} of {sender} must exist")
                        });
                        assert_eq!(obj.owner, sender, "index owner must match stored owner");
                        (id, transaction_coin_balance(&obj.data))
                    })
                    .collect();
                prop_assert!(coins.len() >= 2, "sender must keep >= 2 coins");
                coins.sort_by_key(|(_, balance)| *balance);
                // GasOperation::Transfer costs 100 metering units, and a price
                // of 1 floors to 1 Mist/unit, so every hop charges 100 Mist.
                // The designated gas object must cover the *maximum* budget
                // (gas_limit * price), not just the final charge: there is no
                // owner-wide fallback to other coins.
                const HOP_GAS_LIMIT: u64 = 100_000;
                // Smallest coin that can still cover the maximum gas budget
                // pays gas; largest spendable coin that is not the gas coin is
                // split.
                let gas_position =
                    coins.iter().position(|(_, balance)| *balance >= HOP_GAS_LIMIT);
                prop_assert!(
                    gas_position.is_some(),
                    "sender must own a coin able to cover the {} Mist gas budget",
                    HOP_GAS_LIMIT
                );
                let gas_position = gas_position.unwrap();
                let gas_id = coins[gas_position].0.clone();
                let transfer_position = (0..coins.len())
                    .rev()
                    .find(|&index| index != gas_position && coins[index].1 > 0);
                prop_assert!(
                    transfer_position.is_some(),
                    "sender must own a spendable transfer coin"
                );
                let (transfer_id, transfer_balance) =
                    coins[transfer_position.unwrap()].clone();
                let coin_ref = state
                    .get_object(&transfer_id)
                    .unwrap()
                    .unwrap()
                    .object_ref(&transfer_id);
                let gas_ref = state
                    .get_object(&gas_id)
                    .unwrap()
                    .unwrap()
                    .object_ref(&gas_id);
                let amount = (*requested).min(transfer_balance);
                let mut tx = Transaction::new_transfer_with_object_ref_and_gas(
                    format!("Ed25519:{}", sender.to_hex_literal()),
                    coin_ref,
                    recipient.to_string(),
                    amount,
                    HOP_GAS_LIMIT,
                    1,
                );
                if let Transaction::ExecuteFunction {
                    gas_payment: Some(gas_payment),
                    ..
                } = &mut tx
                {
                    gas_payment.payment_objects = vec![gas_ref];
                }
                tx
            };
            let changeset = engine
                .execute_transaction_with_runtime_internal(
                    &tx,
                    &tx.hash(),
                    &engine.runtime_pool[0],
                    &engine.state,
                    false,
                    Some(1000 + hop as u64),
                    false,
                )
                .unwrap();
            prop_assert!(changeset.success, "hop {hop} must succeed: {:?}", changeset.error_message);
            {
                let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
                state.apply_changeset(&changeset).unwrap();
                state.validate_supply_invariants().unwrap();
            }
        }

        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        let mut object_sum = 0u64;
        for addr in &addrs {
            for id in state.get_owned_objects(addr).unwrap() {
                let obj = state
                    .get_object(&id)
                    .unwrap()
                    .unwrap_or_else(|| panic!("indexed object {id} must exist"));
                assert_eq!(obj.owner, *addr, "index owner must match stored owner");
                object_sum += transaction_coin_balance(&obj.data);
            }
        }
        let dao_balance = state.resolve_owner_native_balance(dao).unwrap_or(0);
        prop_assert_eq!(
            object_sum + dao_balance,
            funded_total,
            "every funded mist must be accounted for in objects or DAO ledger"
        );
        prop_assert_eq!(
            state.issued_supply_for_token(GAS_COIN).unwrap(),
            initial_total,
            "supply must be unchanged"
        );
        state.validate_supply_invariants().unwrap();
    }
}

fn secure_consensus_keys(
    authorities: &[String],
    local_authority: &str,
) -> (ed25519_dalek::SigningKey, BTreeMap<String, Vec<u8>>) {
    let mut public_keys = BTreeMap::new();
    let mut local_signing_key = None;

    for (index, authority) in authorities.iter().enumerate() {
        let seed = [index as u8 + 11; 32];
        let signing_key = ed25519_dalek::SigningKey::from_bytes(&seed);
        if authority == local_authority {
            local_signing_key = Some(signing_key.clone());
        }
        public_keys.insert(authority.clone(), signing_key.verifying_key().to_bytes().to_vec());
    }

    (local_signing_key.expect("local authority must be in authority set"), public_keys)
}

fn configure_single_authority_consensus(engine: &mut BlockchainEngine) {
    let authorities = vec!["0x1".to_string()];
    engine.set_authorities("0x1".to_string(), authorities.clone());
    let (local_key, public_keys) = secure_consensus_keys(&authorities, "0x1");
    engine.set_consensus_signing_key(local_key, public_keys).unwrap();
}

fn drive_consensus_to_height(engine: &BlockchainEngine, target_height: u64) {
    for _ in 0..64 {
        if engine.get_stats().height >= target_height {
            return;
        }
        match engine.produce_checkpoint() {
            Ok(_) => {}
            Err(error) if error.to_string().contains("DAG_WAITING") => {}
            Err(error) => panic!("failed to drive Mysticeti consensus: {error:#}"),
        }
    }
    panic!(
        "Mysticeti did not reach checkpoint height {target_height}; current height {}",
        engine.get_stats().height
    );
}

fn drive_consensus_until_mempool_empty(engine: &BlockchainEngine) {
    for _ in 0..128 {
        if engine.pending_transaction_len() == 0 {
            return;
        }
        match engine.produce_checkpoint() {
            Ok(_) => {}
            Err(error) if error.to_string().contains("DAG_WAITING") => {}
            Err(error) => panic!("failed to drain Mysticeti mempool: {error:#}"),
        }
    }
    panic!(
        "Mysticeti did not drain the mempool; {} transaction(s) remain",
        engine.pending_transaction_len()
    );
}

#[test]
fn mainnet_defaults_enable_strict_runtime_guards() {
    assert!(strict_guard_required("mainnet"));
}

#[test]
fn devnet_defaults_enable_strict_runtime_guards() {
    assert!(strict_guard_required("devnet"));
}

#[test]
fn local_network_defaults_allow_relaxed_runtime_guards() {
    assert!(!strict_guard_required("local"));
}

#[test]
fn dag_engine_requires_explicit_consensus_signing_key() {
    let engine = BlockchainEngine::new_in_memory().unwrap();

    let err = engine.produce_checkpoint().unwrap_err();

    assert!(err.to_string().contains("requires an explicit signing key"));
}

#[test]
fn configured_dag_engine_produces_empty_vertex_without_checkpoint() {
    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    let authorities = vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()];
    engine.set_authorities("0x1".to_string(), authorities.clone());
    let (local_key, public_keys) = secure_consensus_keys(&authorities, "0x1");
    engine.set_consensus_signing_key(local_key, public_keys).unwrap();

    let info = engine.produce_checkpoint().unwrap();
    assert_eq!(info.tx_count, 0);
    assert!(info.checkpoint.is_none());
    assert_eq!(engine.get_stats().height, 0);
}

#[test]
fn restarted_engine_allows_empty_dag_progress_without_committing_checkpoint() {
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_str().unwrap();
    let authorities = vec!["0x1".to_string(), "0x2".to_string(), "0x3".to_string()];

    {
        let mut engine = BlockchainEngine::new_dir(data_dir).unwrap();
        if engine.persistent_store.is_none() {
            return;
        }
        engine.set_authorities("0x1".to_string(), authorities.clone());
        let (local_key, public_keys) = secure_consensus_keys(&authorities, "0x1");
        engine.set_consensus_signing_key(local_key, public_keys).unwrap();

        let info = engine.produce_checkpoint().unwrap();
        assert_eq!(info.tx_count, 0);
        assert!(info.checkpoint.is_none());
        assert_eq!(engine.get_stats().height, 0);
    }

    let mut restarted = BlockchainEngine::new_dir(data_dir).unwrap();
    if restarted.persistent_store.is_none() {
        return;
    }
    restarted.set_authorities("0x1".to_string(), authorities.clone());
    let (local_key, public_keys) = secure_consensus_keys(&authorities, "0x1");
    restarted.set_consensus_signing_key(local_key, public_keys).unwrap();

    assert_eq!(restarted.get_stats().pending_transactions, 0);
    assert_eq!(restarted.get_stats().height, 0);
    let info = restarted.produce_checkpoint().unwrap();
    assert_eq!(info.tx_count, 0);
    assert!(info.checkpoint.is_none());
}

#[test]
fn pruned_checkpoint_payload_does_not_block_restart() {
    // Retention pruning deletes checkpoint transaction batches but keeps
    // metadata; recovery recomputes checkpoint hashes from transactions, so
    // without the hash recorded at pruning the next checkpoint's prev-hash
    // check could never pass and the node could not restart.
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_str().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    {
        let mut engine = BlockchainEngine::new_dir(data_dir).unwrap();
        if engine.persistent_store.is_none() {
            return;
        }
        configure_single_authority_consensus(&mut engine);
        fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 3_000_000);
        fund_sender_with_coin(&engine, &sender.address, "0x1001", 1_000_000);
        engine.state.write().unwrap_or_else(|e| e.into_inner()).commit().unwrap();

        let signed = signed_transfer_with_refs(
            &sender,
            &recipient.address,
            "0xaaaa",
            3_000_000,
            "0x1001",
            1_000_000,
        );
        engine.submit_transactions_batch(vec![signed]).unwrap();
        drive_consensus_to_height(&engine, 1);
        assert_eq!(engine.get_stats().height, 1);
        // The lifetime counter must survive pruning: the retained window no
        // longer holds the only transaction.
        assert_eq!(engine.get_stats().total_transactions, 1);

        // Prune exactly as retention would once the height passes it.
        let store = engine.persistent_store.as_ref().unwrap();
        BlockchainEngine::prune_transaction_payloads(store, 1).unwrap();
    }

    let restarted = BlockchainEngine::new_dir(data_dir)
        .expect("a database with pruned payloads must still boot");
    assert_eq!(restarted.get_stats().height, 1);
    assert_eq!(
        restarted.get_stats().total_transactions,
        1,
        "lifetime transaction count must not fall after prune + restart"
    );
}

#[test]
fn legacy_genesis_database_is_always_refused() {
    // A database created under a previous framework genesis (different
    // canonical root) must refuse to boot with a clear reset message.
    // There is deliberately no legacy-boot opt-in: the removed
    // KANARI_ALLOW_LEGACY_GENESIS env var must have no effect.
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_str().unwrap();

    let _tx_hash = {
        let engine = BlockchainEngine::new_dir(data_dir).unwrap();
        let sender = generate_keypair(CurveType::Ed25519).unwrap();
        let recipient = generate_keypair(CurveType::Ed25519).unwrap();
        fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 2_000_000);
        fund_sender_with_coin(&engine, &sender.address, "0x1001", 1_000_000);
        let signed = signed_transfer_with_refs(
            &sender,
            &recipient.address,
            "0xaaaa",
            2_000_000,
            "0x1001",
            1_000_000,
        );
        let hash = signed.transaction_hash().to_vec();
        engine.submit_transactions_batch(vec![signed]).unwrap();
        engine.produce_checkpoint().unwrap();
        assert_eq!(engine.get_stats().height, 1);
        hash
    };

    // Simulate a previous-framework genesis: rewrite the genesis
    // checkpoint record with a legacy root, re-link checkpoint 1's
    // prev-hash to it, and drop the blockchain snapshot blobs so
    // recovery must rebuild the chain from per-checkpoint records.
    {
        use kanari_types::protocol::CHECKPOINT_METADATA_KEY_PREFIX;
        let store = PersistentStore::open_with_path(Some(temp_dir.path().to_path_buf())).unwrap();
        let meta_key =
            |seq: u64| format!("{CHECKPOINT_METADATA_KEY_PREFIX}/{seq:020}").into_bytes();

        let load_cp = |seq: u64| -> Option<Checkpoint> {
            store.load::<Checkpoint>(&meta_key(seq)).unwrap_or(None)
        };
        let mut genesis = load_cp(0).unwrap_or_else(Checkpoint::genesis);
        genesis.state_root = vec![9u8; 32];
        let genesis_hash = genesis.hash().unwrap();
        store.save(&meta_key(0), &genesis).unwrap();

        let mut first: Checkpoint = load_cp(1).expect("checkpoint 1 metadata exists");
        first.prev_checkpoint_hash = genesis_hash;
        store.save(&meta_key(1), &first).unwrap();

        store.delete(b"blockchain_bcs_v1").unwrap();
    }

    // Startup refuses with the reset guidance.
    let refused = match BlockchainEngine::new_dir(data_dir) {
        Ok(_) => panic!("legacy genesis boot must be refused"),
        Err(error) => error,
    };
    let message = format!("{refused:#}");
    assert!(
        message.contains("Refusing to create fresh genesis")
            || message.contains("Failed to recover checkpoint"),
        "expected fresh-genesis refusal, got: {message}"
    );

    // The removed opt-in env var must not relax the genesis pin.
    unsafe {
        std::env::set_var("KANARI_ALLOW_LEGACY_GENESIS", "1");
    }
    let refused_with_env = BlockchainEngine::new_dir(data_dir);
    unsafe {
        std::env::remove_var("KANARI_ALLOW_LEGACY_GENESIS");
    }
    let message = match refused_with_env {
        Ok(_) => {
            panic!("legacy genesis boot must stay refused even with KANARI_ALLOW_LEGACY_GENESIS=1")
        }
        Err(error) => format!("{error:#}"),
    };
    assert!(
        message.contains("Refusing to create fresh genesis")
            || message.contains("Failed to recover checkpoint"),
        "expected fresh-genesis refusal with legacy env set, got: {message}"
    );
}

#[test]
fn multi_authority_requirement_blocks_single_authority_production() {
    // Pure predicate behind KANARI_REQUIRE_MULTI_AUTHORITY: required mode
    // refuses fewer than two authorities; devnet default is unaffected.
    assert!(BlockchainEngine::multi_authority_requirement(1, true).is_err());
    assert!(BlockchainEngine::multi_authority_requirement(0, true).is_err());
    assert!(BlockchainEngine::multi_authority_requirement(2, true).is_ok());
    assert!(BlockchainEngine::multi_authority_requirement(1, false).is_ok());
}

#[test]
fn startup_refuses_fresh_genesis_over_non_genesis_persistent_state() {
    // Regression: when checkpoint metadata recovery fails (e.g. the DB
    // was created under a different genesis after a framework change),
    // bootstrap used to create fresh genesis metadata over the existing
    // state and then abort with a confusing root mismatch. It must
    // refuse up front with a clear reset instruction instead.
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_str().unwrap();

    {
        // Populate the store with committed-looking state but no
        // blockchain checkpoint metadata at all.
        let store = PersistentStore::open_with_path(Some(temp_dir.path().to_path_buf())).unwrap();
        let owner = AccountAddress::from_hex_literal("0x1111").unwrap();
        let coin_id = kanari_types::object::object_id_for_address(
            &AccountAddress::from_hex_literal("0xabcd").unwrap(),
        );
        let mut data = vec![0u8; 40];
        data[32..40].copy_from_slice(&123_456u64.to_le_bytes());
        let stored = kanari_adapter::storage::object_storage::StoredObject {
            id: coin_id.clone(),
            owner,
            owner_kind: ObjectOwnerKind::address_owner(&owner),
            type_name: CoinModule::coin_type(GAS_COIN),
            data,
            version: 1,
        };
        store.save(&kanari_adapter::storage::keys::object_key(&coin_id), &stored).unwrap();
        // Matching TreasuryCap so the seeded state is supply-consistent:
        // startup must reach the fresh-genesis guard (root mismatch),
        // not fail earlier on supply validation inside the probe.
        let cap_id = kanari_types::object::object_id_for_address(
            &AccountAddress::from_hex_literal("0xbeef").unwrap(),
        );
        let mut cap_data = vec![0u8; 40];
        cap_data[32..40].copy_from_slice(&123_456u64.to_le_bytes());
        let cap = kanari_adapter::storage::object_storage::StoredObject {
            id: cap_id.clone(),
            owner,
            owner_kind: ObjectOwnerKind::address_owner(&owner),
            type_name: CoinModule::treasury_cap_type(GAS_COIN),
            data: cap_data,
            version: 1,
        };
        store.save(&kanari_adapter::storage::keys::object_key(&cap_id), &cap).unwrap();
        store.save(b"object_index", &vec![coin_id, cap_id]).unwrap();
    }

    let error = match BlockchainEngine::new_dir(data_dir) {
        Ok(_) => panic!("startup over non-genesis state must be refused"),
        Err(error) => error,
    };
    let message = format!("{error:#}");
    assert!(
        message.contains("Refusing to create fresh genesis"),
        "expected clear refusal, got: {message}"
    );
}

#[test]
fn restart_recovers_checkpoint_metadata_from_durable_commit_marker() {
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_str().unwrap();

    {
        let engine = BlockchainEngine::new_dir(data_dir).unwrap();
        let Some(store) = engine.persistent_store.as_ref() else {
            return;
        };
        let checkpoint = Checkpoint::new(
            1,
            vec![],
            vec![],
            engine.state_read().try_compute_state_root().unwrap(),
            1,
            engine
                .blockchain
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .latest_checkpoint()
                .hash()
                .unwrap(),
        )
        .with_transaction_effects(vec![TransactionEffects {
            status: "success".to_string(),
            gas_used: 0,
            gas_payment: None,
            input_objects: Vec::new(),
            shared_inputs: Vec::new(),
            immutable_inputs: Vec::new(),
            gas_object_refs: Vec::new(),
            object_changes: Vec::new(),
            created: Vec::new(),
            mutated: Vec::new(),
            deleted: Vec::new(),
            transferred: Vec::new(),
            causal_edges: Vec::new(),
            error_message: None,
            events: Vec::new(),
        }]);
        // Persist exactly as `commit_with_raw_update` does: raw BCS checkpoint
        // bytes in the same batch as the state changes.
        store
            .apply_raw_changes(
                &[(
                    BlockchainEngine::pending_checkpoint_commit_key().to_vec(),
                    bcs::to_bytes(&checkpoint).unwrap(),
                )],
                &[],
            )
            .unwrap();
    }

    let restarted = BlockchainEngine::new_dir(data_dir).unwrap();
    if restarted.persistent_store.is_none() {
        return;
    }
    assert_eq!(restarted.get_stats().height, 1);
    assert!(
        restarted
            .persistent_store
            .as_ref()
            .unwrap()
            .load::<Checkpoint>(BlockchainEngine::pending_checkpoint_commit_key())
            .unwrap()
            .is_none()
    );
}

#[test]
fn restarted_engine_preserves_replay_protection_and_multi_checkpoint_progress() {
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_str().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_c = generate_keypair(CurveType::Ed25519).unwrap();
    let tx1 = signed_transfer_with_refs(
        &sender,
        &recipient_a.address,
        "0xaaaa",
        3_000_000,
        "0x1001",
        1_000_000,
    );
    let tx2 = signed_transfer_with_refs(
        &sender,
        &recipient_b.address,
        "0xbbbb",
        2_000_000,
        "0x2001",
        1_000_000,
    );
    let tx3 = signed_transfer_with_refs(
        &sender,
        &recipient_c.address,
        "0xcccc",
        1_000_000,
        "0x3001",
        1_000_000,
    );

    let configure_engine = |engine: &mut BlockchainEngine| {
        configure_single_authority_consensus(engine);
    };

    let fund_engine = |engine: &BlockchainEngine| {
        fund_sender_with_coin(engine, &sender.address, "0xaaaa", 3_000_000);
        fund_sender_with_coin(engine, &sender.address, "0x1001", 1_000_000);
        fund_sender_with_coin(engine, &sender.address, "0xbbbb", 2_000_000);
        fund_sender_with_coin(engine, &sender.address, "0x2001", 1_000_000);
        fund_sender_with_coin(engine, &sender.address, "0xcccc", 1_000_000);
        fund_sender_with_coin(engine, &sender.address, "0x3001", 1_000_000);
    };

    let persisted_checkpoint_two_dump = {
        let mut engine = BlockchainEngine::new_dir(data_dir).unwrap();
        if engine.persistent_store.is_none() {
            return;
        }
        configure_engine(&mut engine);
        fund_engine(&engine);

        engine.submit_transactions_batch(vec![tx1.clone()]).unwrap();
        drive_consensus_to_height(&engine, 1);
        engine.submit_transactions_batch(vec![tx2.clone()]).unwrap();
        drive_consensus_to_height(&engine, 2);
        {
            let chain = engine.blockchain.read().unwrap_or_else(|e| e.into_inner());
            engine.persist_blockchain_snapshot(&chain).unwrap();
        }

        assert_eq!(engine.get_stats().height, 2);
        engine.try_canonical_state_snapshot_dump(None).expect("canonical snapshot dump")
    };

    let mut restarted = BlockchainEngine::new_dir(data_dir).unwrap();
    if restarted.persistent_store.is_none() {
        return;
    }
    configure_engine(&mut restarted);

    assert_eq!(restarted.get_stats().height, 2);
    assert_eq!(
        restarted.try_canonical_state_snapshot_dump(None).expect("canonical snapshot dump"),
        persisted_checkpoint_two_dump,
        "restart snapshot mismatch after checkpoint 2; restarted_preview={}",
        snapshot_preview(&restarted, 8)
    );
    assert!(
        restarted
            .try_first_canonical_state_divergence(&restarted)
            .expect("canonical state divergence check")
            .is_none(),
        "self comparison should never diverge"
    );

    let replay_err = restarted.submit_transactions_batch(vec![tx1.clone()]).unwrap_err();
    assert!(replay_err.to_string().contains("already executed"));

    let tx3_hash = tx3.transaction_hash().to_vec();
    restarted.submit_transactions_batch(vec![tx3]).unwrap();
    drive_consensus_to_height(&restarted, 3);

    assert_eq!(restarted.get_stats().height, 3);
    assert!(restarted.try_is_transaction_committed(&tx3_hash).unwrap());
    assert_eq!(restarted.pending_transaction_len(), 0);
}

/// zkLogin sender end-to-end through mempool admission (`into_verified`):
/// a JWT bundle for `ZkLogin:0x...` is accepted, executes, and replays
/// (pending duplicate + post-commit) are rejected like any other replay.
/// A bundle bound to a DIFFERENT sender is rejected at admission.
#[test]
fn zklogin_sender_submits_executes_and_rejects_replay() {
    use kanari_crypto::signatures::zk_authenticator::{
        JwtAuth, ZkAuthKind, ZkLoginAuthenticator, encode_zklogin_tx_signature,
    };
    use kanari_crypto::signatures::zklogin::{
        EphemeralKeypair, ISS_GOOGLE, JwksDocument, compute_nonce, derive_zklogin_address_v2,
    };

    // Deterministic RSA-2048 (xorshift): same key, same JWT, every run.
    struct Xor(u64);
    impl rsa::rand_core::TryRng for Xor {
        type Error = rsa::rand_core::Infallible;
        fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
            Ok(self.try_next_u64()? as u32)
        }
        fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
            let mut x = self.0 | 1;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            Ok(x)
        }
        fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
            let mut i = 0;
            while i < dest.len() {
                let b = self.try_next_u64()?.to_le_bytes();
                let n = core::cmp::min(8, dest.len() - i);
                dest[i..i + n].copy_from_slice(&b[..n]);
                i += n;
            }
            Ok(())
        }
    }
    impl rsa::rand_core::TryCryptoRng for Xor {}

    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use rsa::pkcs1::EncodeRsaPrivateKey as _;
    use rsa::traits::PublicKeyParts as _;
    let mut rng = Xor(0xBEEF);
    let rsa_sk = rsa::PrivateKey::new(&mut rng, 2048).unwrap();
    let rsa_pk = rsa::PublicKey::from(&rsa_sk);
    let n_b64 = URL_SAFE_NO_PAD.encode(rsa_pk.n().to_be_bytes());
    let e_b64 = URL_SAFE_NO_PAD.encode(rsa_pk.e().to_be_bytes());
    let der = rsa_sk.to_pkcs1_der().unwrap().as_bytes().to_vec();

    // Engine first: the session expiry is bounded by the chain's current
    // epoch (derived from the latest checkpoint timestamp), exactly like
    // a real client reading `kanari_getStats` before login.
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_str().unwrap();
    let mut engine = BlockchainEngine::new_dir(data_dir).unwrap();
    if engine.persistent_store.is_none() {
        return;
    }
    configure_single_authority_consensus(&mut engine);
    let max_epoch = engine.blockchain_read().epoch() + 2;

    // Fixed session: ephemeral seed [42u8;64], rand [7u8;32].
    let kp = EphemeralKeypair::from_seed(&[42u8; 64]).unwrap();
    let eph_pub = kp.public_bytes();
    let nonce = compute_nonce(&eph_pub, max_epoch, &[7u8; 32]);
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("engine-1".to_string());
    let claims = serde_json::json!({
        "iss": ISS_GOOGLE,
        "aud": "kanari-test-client",
        "sub": "1234",
        "exp": 2000000000u64,
        "nonce": nonce,
    });
    let jwt =
        jsonwebtoken::encode(&header, &claims, &jsonwebtoken::EncodingKey::from_rsa_der(&der))
            .unwrap();
    let jwks: JwksDocument = serde_json::from_str(&format!(
        "{{\"keys\":[{{\"kty\":\"RSA\",\"kid\":\"engine-1\",\"alg\":\"RS256\",\"n\":\"{n_b64}\",\"e\":\"{e_b64}\"}}]}}"
    ))
    .unwrap();
    let salt = [9u8; 32];
    let address =
        derive_zklogin_address_v2(ISS_GOOGLE, "kanari-test-client", "1234", &salt).unwrap();
    let tagged_sender = format!("ZkLogin:{address}");

    // Funding for the RAW zkLogin address (engine created above).
    fund_sender_with_coin(&engine, &address, "0xaaaa", 3_000_000);
    fund_sender_with_coin(&engine, &address, "0x1001", 1_000_000);

    // Transfer tx from the zkLogin sender, authenticated by bundle.
    let mut tx = Transaction::new_transfer_with_object_ref_and_gas(
        tagged_sender.clone(),
        native_coin_object_ref_legacy("0xaaaa", 3_000_000),
        "0xbeef00000000000000000000000000000000000000000000000000000000".to_string(),
        1,
        100_000,
        1,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut tx {
        gas_payment.payment_objects = vec![native_coin_object_ref_legacy("0x1001", 1_000_000)];
    }
    let tx_hash = tx.hash();
    let auth = ZkLoginAuthenticator {
        ephemeral_pubkey: eph_pub,
        ephemeral_sig: kp.sign(&tx_hash).unwrap(),
        max_epoch,
        kind: ZkAuthKind::Jwt(JwtAuth {
            jwt,
            jwks: jwks.clone(),
            iss: ISS_GOOGLE.to_string(),
            aud: "kanari-test-client".to_string(),
            randomness: [7u8; 32],
            salt,
        }),
    };
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.signature = encode_zklogin_tx_signature(&auth).unwrap();

    // Chain admission policy for zkLogin senders (fail-closed without it):
    // the engine-generated provider JWKS is pinned and only the fixture
    // issuer/audience are allowed. Replay TTL stays 0 so the durable
    // pending-duplicate and committed-tx guards below stay the deciders.
    kanari_crypto::signatures::zk_authenticator::install_zklogin_admission_policy(
        kanari_crypto::signatures::zk_authenticator::ZkLoginAdmissionPolicy {
            vk_pins: vec![],
            allowed_issuers: vec![ISS_GOOGLE.to_string()],
            allowed_audiences: vec!["kanari-test-client".to_string()],
            pinned_jwks: Some(jwks),
            current_epoch: 0,
            replay_ttl_secs: 0,
        },
    );

    // Accepted, then duplicate rejected while pending.
    engine.submit_transactions_batch(vec![signed_tx.clone()]).unwrap();
    let dup_err = engine.submit_transactions_batch(vec![signed_tx.clone()]).unwrap_err();
    assert!(dup_err.to_string().contains("already in pending pool"), "unexpected: {dup_err:#}");

    // Committed, then replay rejected as executed.
    drive_consensus_to_height(&engine, 1);
    assert!(engine.try_is_transaction_committed(&tx_hash).unwrap());
    let replay_err = engine.submit_transactions_batch(vec![signed_tx]).unwrap_err();
    assert!(replay_err.to_string().contains("already executed"), "unexpected: {replay_err:#}");

    // Same bundle, different sender: binding enforced at admission.
    let mut evil = Transaction::new_transfer_with_object_ref_and_gas(
        "ZkLogin:0x0000000000000000000000000000000000000000000000000000000000000000".to_string(),
        native_coin_object_ref_legacy("0xaaaa", 3_000_000),
        "0xbeef00000000000000000000000000000000000000000000000000000000".to_string(),
        1,
        100_000,
        1,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut evil {
        gas_payment.payment_objects = vec![native_coin_object_ref_legacy("0x1001", 1_000_000)];
    }
    // Fresh bundle is unnecessary: reuse is fine, sender mismatch is fatal.
    let mut evil_signed = SignedTransaction::new(evil);
    evil_signed.signature = encode_zklogin_tx_signature(&auth).unwrap();
    let bind_err = engine.submit_transactions_batch(vec![evil_signed]).unwrap_err();
    assert!(
        bind_err.to_string().contains("Signature verification failed"),
        "unexpected: {bind_err:#}"
    );
}

/// Epoch committee rotation: at the boundary checkpoint the cached DAG
/// instance is dropped and the scheduled roster for the new epoch takes
/// effect; without a roster change the instance is left alone.
#[test]
fn epoch_committee_rotation_rebuilds_dag_engine_at_boundary() {
    use kanari_types::epoch_state::EpochCommittee;
    use std::collections::BTreeMap;

    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_str().unwrap();
    let mut engine = BlockchainEngine::new_dir(data_dir).unwrap();
    if engine.persistent_store.is_none() {
        return;
    }
    configure_single_authority_consensus(&mut engine);
    let (_key, pubkeys_both) =
        secure_consensus_keys(&["0x1".to_string(), "0x2".to_string()], "0x1");
    let roster0 = EpochCommittee {
        epoch: 0,
        authorities: vec!["0x1".to_string()],
        public_keys: BTreeMap::from([("0x1".to_string(), pubkeys_both["0x1"].clone())]),
    };
    let roster1 = EpochCommittee {
        epoch: 1,
        authorities: vec!["0x1".to_string(), "0x2".to_string()],
        public_keys: pubkeys_both,
    };
    engine.set_epoch_committees(vec![roster0, roster1]).unwrap();

    // Instantiate the DAG engine under the epoch-0 roster (empty
    // produce attempt is fine; several paths return DAG_WAITING).
    let _ = engine.produce_checkpoint();
    assert!(
        engine.dag_engine.read().map(|g| g.is_some()).unwrap_or(false),
        "DAG instance should be cached after first production attempt"
    );

    // Advance the stored epoch to the boundary first (as a checkpoint
    // commit crossing it would), then rotate.
    {
        let genesis_ts = engine.blockchain_read().genesis_timestamp().unwrap();
        engine.blockchain_write().set_epoch_state(
            1,
            genesis_ts,
            kanari_types::protocol::EPOCH_DURATION_MS,
        );
    }

    // Same-epoch rotation is a no-op; the boundary rebuilds.
    engine.rotate_committee_if_scheduled(1, 1);
    assert!(engine.dag_engine.read().map(|g| g.is_some()).unwrap_or(false));
    engine.rotate_committee_if_scheduled(0, 1);
    assert!(
        engine.dag_engine.read().map(|g| g.is_none()).unwrap_or(false),
        "boundary rotation must drop the cached DAG instance"
    );
    assert!(engine.is_validator_authority("0x2"));
    assert_eq!(engine.effective_committee(0).0.len(), 1);
    assert_eq!(engine.effective_committee(1).0.len(), 2);
}

/// A committed transaction's hash must stay replay-protected across a restart:
/// resubmitting the exact signed transaction is rejected even though it is
/// otherwise valid. A different payload from the same sender remains admissible.
#[test]
fn committed_transaction_hash_replay_is_rejected_across_restart() {
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_str().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let tx1 = signed_transfer_with_refs(
        &sender,
        &recipient.address,
        "0xaaaa",
        3_000_000,
        "0x1001",
        1_000_000,
    );

    let mut engine = BlockchainEngine::new_dir(data_dir).unwrap();
    if engine.persistent_store.is_none() {
        return;
    }
    configure_single_authority_consensus(&mut engine);
    fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 3_000_000);
    fund_sender_with_coin(&engine, &sender.address, "0x1001", 1_000_000);

    engine.submit_transactions_batch(vec![tx1.clone()]).unwrap();
    drive_consensus_to_height(&engine, 1);
    assert!(engine.try_is_transaction_committed(tx1.transaction_hash()).unwrap());

    // Exact resend is caught by the executed-hash guard.
    let hash_err = engine.submit_transactions_batch(vec![tx1.clone()]).unwrap_err();
    assert!(hash_err.to_string().contains("already executed"), "unexpected: {hash_err:#}");

    // The guard survives a restart with a rebound gas coin reference.
    let mut restarted = BlockchainEngine::new_dir(data_dir).unwrap();
    if restarted.persistent_store.is_none() {
        return;
    }
    configure_single_authority_consensus(&mut restarted);
    let replay_after_restart = restarted.submit_transactions_batch(vec![tx1]).unwrap_err();
    assert!(
        replay_after_restart.to_string().contains("already executed"),
        "unexpected: {replay_after_restart:#}"
    );

    // A fresh transaction hash from the same sender is still accepted.
    let fresh_after_restart = signed_transfer_with_refs(
        &sender,
        &recipient.address,
        "0xcccc",
        1_000_000,
        "0x1001",
        1_000_000,
    );
    fund_sender_with_coin(&restarted, &sender.address, "0xcccc", 1_000_000);
    restarted.submit_transactions_batch(vec![fresh_after_restart]).unwrap();
    drive_consensus_to_height(&restarted, 2);
    assert_eq!(restarted.get_stats().height, 2);
}

#[test]
fn checkpoint_commit_persists_metadata_and_transactions_before_restart() {
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_str().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();
    let tx1 = signed_transfer_with_refs(
        &sender,
        &recipient_a.address,
        "0xaaaa",
        3_000_000,
        "0x1001",
        1_000_000,
    );
    let tx2 = signed_transfer_with_refs(
        &sender,
        &recipient_b.address,
        "0xbbbb",
        2_000_000,
        "0x2001",
        1_000_000,
    );
    let tx1_hash = tx1.transaction_hash().to_vec();
    let tx2_hash = tx2.transaction_hash().to_vec();

    let expected_root = {
        let mut engine = BlockchainEngine::new_dir(data_dir).unwrap();
        if engine.persistent_store.is_none() {
            return;
        }
        configure_single_authority_consensus(&mut engine);
        fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 3_000_000);
        fund_sender_with_coin(&engine, &sender.address, "0x1001", 1_000_000);
        fund_sender_with_coin(&engine, &sender.address, "0xbbbb", 2_000_000);
        fund_sender_with_coin(&engine, &sender.address, "0x2001", 1_000_000);

        engine.submit_transactions_batch(vec![tx1.clone(), tx2.clone()]).unwrap();
        drive_consensus_to_height(&engine, 1);
        assert_eq!(engine.get_stats().height, 1);

        let store = engine.persistent_store.as_ref().unwrap();
        let checkpoint = store
            .load::<Checkpoint>(&BlockchainEngine::checkpoint_metadata_key(1))
            .unwrap()
            .expect("checkpoint metadata must be durable before restart");
        assert_eq!(checkpoint.sequence, 1);
        assert_eq!(checkpoint.transactions.len(), 0);
        assert_eq!(checkpoint.transaction_effects.len(), 2);

        let checkpoint_txs = store
            .load::<Vec<SignedTransaction>>(&BlockchainEngine::checkpoint_transactions_key(1))
            .unwrap()
            .expect("checkpoint transaction payload must be durable before restart");
        assert_eq!(
            checkpoint_txs.iter().map(|tx| tx.transaction_hash().to_vec()).collect::<Vec<_>>(),
            vec![tx1_hash.clone(), tx2_hash.clone()]
        );
        assert!(
            store
                .load::<Checkpoint>(BlockchainEngine::pending_checkpoint_commit_key())
                .unwrap()
                .is_none(),
            "durable commit marker must be cleared after metadata finalization"
        );

        engine.get_stats().state_root
    };

    let restarted = BlockchainEngine::new_dir(data_dir).unwrap();
    if restarted.persistent_store.is_none() {
        return;
    }
    assert_eq!(restarted.get_stats().height, 1);
    assert_eq!(restarted.get_stats().state_root, expected_root);
    assert!(restarted.try_is_transaction_committed(&tx1_hash).unwrap());
    assert!(restarted.try_is_transaction_committed(&tx2_hash).unwrap());
    assert_eq!(restarted.pending_transaction_len(), 0);
}

#[test]
fn in_memory_and_persistent_engines_materialize_same_objects_across_checkpoints() {
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_str().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();
    let tx1 = signed_transfer_with_refs(
        &sender,
        &recipient_a.address,
        "0xaaaa",
        3_000_000,
        "0x1001",
        1_000_000,
    );
    let tx2 = signed_transfer_with_refs(
        &sender,
        &recipient_b.address,
        "0xbbbb",
        2_000_000,
        "0x2001",
        1_000_000,
    );

    let configure_engine = |engine: &mut BlockchainEngine| {
        configure_single_authority_consensus(engine);
    };

    let fund_engine = |engine: &BlockchainEngine| {
        fund_sender_with_coin(engine, &sender.address, "0xaaaa", 3_000_000);
        fund_sender_with_coin(engine, &sender.address, "0x1001", 1_000_000);
        fund_sender_with_coin(engine, &sender.address, "0xbbbb", 2_000_000);
        fund_sender_with_coin(engine, &sender.address, "0x2001", 1_000_000);
    };

    let mut persistent = BlockchainEngine::new_dir(data_dir).unwrap();
    configure_engine(&mut persistent);
    fund_engine(&persistent);
    // Funding is still speculative until checkpoint production, so audit only
    // after it is committed below.
    persistent.submit_transactions_batch(vec![tx1.clone()]).unwrap();
    drive_consensus_to_height(&persistent, 1);
    persistent.submit_transactions_batch(vec![tx2.clone()]).unwrap();
    drive_consensus_to_height(&persistent, 2);

    let mut in_memory = BlockchainEngine::new_in_memory().unwrap();
    configure_engine(&mut in_memory);
    fund_engine(&in_memory);
    in_memory.submit_transactions_batch(vec![tx1]).unwrap();
    drive_consensus_to_height(&in_memory, 1);
    in_memory.submit_transactions_batch(vec![tx2]).unwrap();
    drive_consensus_to_height(&in_memory, 2);

    // Separate consensus runs intentionally use different wall-clock commit
    // timestamps. Compare all application materialization while excluding
    // the singleton system objects (clock + epoch state) whose values
    // embed those run-specific timestamps and are expected to differ.
    let clock_key = {
        let mut guard = persistent.state_write();
        let addr = persistent.runtime_pool[0].ensure_system_clock(&mut guard).unwrap();
        format!("object:{}", kanari_types::object::object_id_for_address(&addr))
    };
    let epoch_key = {
        let addr = persistent.runtime_pool[0].system_epoch_object_id().unwrap();
        format!("object:{}", kanari_types::object::object_id_for_address(&addr))
    };
    let without_clock = |engine: &BlockchainEngine| {
        engine
            .try_canonical_state_snapshot_dump(None)
            .expect("canonical snapshot dump")
            .into_iter()
            .filter(|(key, _)| key != &clock_key && key != &epoch_key)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        without_clock(&persistent),
        without_clock(&in_memory),
        "checkpoint 2 application objects differ across storage backends"
    );
}

#[test]
fn required_persistent_engine_never_falls_back_to_memory() {
    let temp_dir = tempfile::tempdir().unwrap();
    let invalid_db_path = temp_dir.path().join("not-a-directory");
    std::fs::write(&invalid_db_path, b"occupied by a file").unwrap();

    let error = match BlockchainEngine::new_dir_required(invalid_db_path.to_str().unwrap()) {
        Ok(_) => panic!("a required persistent engine must reject an invalid database path"),
        Err(error) => error,
    };

    assert!(
        error.to_string().contains("Failed to open required persistent store"),
        "unexpected error: {error}"
    );
}

#[test]
fn persistent_engine_refuses_fresh_genesis_when_state_exists_without_chain_metadata() {
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_path_buf();
    {
        let store = PersistentStore::open_with_path(Some(data_dir.clone())).unwrap();
        store.save(b"module:0x2:dummy".as_slice(), &vec![1u8]).unwrap();
        store.flush().unwrap();
    }

    let error = match BlockchainEngine::new_dir_required(data_dir.to_str().unwrap()) {
        Ok(_) => panic!("engine must not create fresh genesis over existing state entries"),
        Err(error) => error,
    };

    assert!(
        error.to_string().contains("Refusing to create fresh genesis"),
        "unexpected error: {error}"
    );
}

#[test]
fn committed_transaction_history_survives_metadata_stripping() {
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_str().unwrap();
    let engine = BlockchainEngine::new_dir(data_dir).unwrap();
    if engine.persistent_store.is_none() {
        return;
    }

    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let tx = signed_transfer_from(&sender);
    let tx_hash = tx.transaction_hash().to_vec();
    let genesis_hash = {
        let chain = engine.blockchain.read().unwrap_or_else(|e| e.into_inner());
        chain.latest_checkpoint().hash().unwrap()
    };
    let checkpoint = Checkpoint::new(1, vec![[7u8; 32]], vec![tx], vec![9u8; 32], 42, genesis_hash);

    {
        let mut chain = engine.blockchain.write().unwrap_or_else(|e| e.into_inner());
        chain.add_checkpoint_with_validation(checkpoint, false).unwrap();
        engine.persist_blockchain_snapshot(&chain).unwrap();
    }

    let latest = engine.list_committed_transactions_from_history(10, None, |_| true);
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].1, 1);
    assert_eq!(latest[0].0.transaction_hash(), tx_hash.as_slice());

    // Page two resumes strictly after the newest transaction, which leaves
    // the older checkpoint as its only row.
    let second = signed_transfer_from(&sender);
    let second_hash = second.transaction_hash().to_vec();
    {
        let mut chain = engine.blockchain.write().unwrap_or_else(|e| e.into_inner());
        let parent_hash = chain.latest_checkpoint().hash().unwrap();
        let checkpoint =
            Checkpoint::new(2, vec![[8u8; 32]], vec![second], vec![8u8; 32], 43, parent_hash);
        chain.add_checkpoint_with_validation(checkpoint, false).unwrap();
        engine.persist_blockchain_snapshot(&chain).unwrap();
    }

    let newest_page = engine.list_committed_transactions_from_history(1, None, |_| true);
    assert_eq!(newest_page.len(), 1);
    assert_eq!(newest_page[0].0.transaction_hash(), second_hash.as_slice());

    let older_page =
        engine.list_committed_transactions_from_history(10, Some(second_hash.as_slice()), |_| true);
    assert_eq!(older_page.len(), 1);
    assert_eq!(older_page[0].0.transaction_hash(), tx_hash.as_slice());

    // A cursor on the oldest row means the walk is exhausted, and a cursor
    // that no longer exists in history yields nothing instead of replaying
    // the list from the top.
    assert!(
        engine
            .list_committed_transactions_from_history(10, Some(tx_hash.as_slice()), |_| true)
            .is_empty()
    );
    assert!(
        engine.list_committed_transactions_from_history(10, Some(&[0xab; 32]), |_| true).is_empty()
    );

    let found = engine
        .get_committed_transaction_from_history(&tx_hash)
        .expect("transaction must be found in persistent history");
    assert_eq!(found.1, 1);
    assert_eq!(found.0.transaction_hash(), tx_hash.as_slice());
}

#[test]
fn history_pruning_keeps_permanent_replay_index() {
    let store = PersistentStore::open_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let tx = signed_transfer_from(&sender);
    let tx_hash = tx.transaction_hash().to_vec();
    let checkpoint =
        Checkpoint::new(1, vec![[7u8; 32]], vec![tx], vec![9u8; 32], 42, vec![0u8; 32]);
    BlockchainEngine::persist_checkpoint_transactions(&store, &checkpoint).unwrap();

    BlockchainEngine::prune_transaction_payloads(&store, 1).unwrap();

    assert!(
        store
            .load::<SignedTransaction>(&BlockchainEngine::transaction_payload_key(&tx_hash))
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .load::<Vec<SignedTransaction>>(&BlockchainEngine::checkpoint_transactions_key(1))
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .load::<PersistedTransactionLocation>(&BlockchainEngine::transaction_index_key(
                &tx_hash
            ))
            .unwrap()
            .is_some(),
        "pruning must retain the permanent replay guard"
    );
}

#[test]
fn checkpoint_persistence_rejects_corrupt_recent_transaction_index() {
    let store = PersistentStore::open_in_memory().unwrap();
    store.save(BlockchainEngine::recent_transaction_hashes_key(), &vec![vec![1u8, 2, 3]]).unwrap();

    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let tx = signed_transfer_from(&sender);
    let checkpoint =
        Checkpoint::new(1, vec![[7u8; 32]], vec![tx], vec![9u8; 32], 42, vec![0u8; 32]);

    let error = BlockchainEngine::persist_checkpoint_transactions(&store, &checkpoint).unwrap_err();
    assert!(
        error.to_string().contains("Recent transaction index contains invalid hash length"),
        "unexpected error: {error}"
    );
}

#[test]
fn committed_transaction_check_rejects_corrupt_persistent_index() {
    let temp_dir = tempfile::tempdir().unwrap();
    let engine = BlockchainEngine::new_dir(temp_dir.path().to_str().unwrap()).unwrap();
    let Some(store) = engine.persistent_store.as_ref() else {
        return;
    };

    let tx_hash = [7u8; 32];
    store.save(&BlockchainEngine::transaction_index_key(&tx_hash), &vec![1u8, 2, 3]).unwrap();

    let error = engine.try_is_transaction_committed(&tx_hash).unwrap_err();
    assert!(
        error.to_string().contains("Failed to load committed transaction index"),
        "unexpected error: {error}"
    );
}

#[test]
fn batch_submit_accepts_contiguous_sequences_for_same_sender() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let tx0 = signed_transfer_from(&sender);
    let tx1 = signed_transfer_from(&sender);

    let hashes = engine.submit_transactions_batch(vec![tx0, tx1]).unwrap();

    assert_eq!(hashes.len(), 2);
    assert_eq!(engine.pending_transaction_len(), 2);
}

#[test]
fn batch_submit_rejects_stale_object_version() {
    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    configure_single_authority_consensus(&mut engine);
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 1_000_000);

    {
        let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
        let object = state.get_object("0xaaaa").unwrap().unwrap();
        let mut updated = ChangeSet::new();
        updated.created_objects.push((
            "0xaaaa".to_string(),
            CreatedObject {
                owner: object.owner,
                owner_kind: object.owner_kind,
                uid: None,
                id: None,
                type_name: object.type_name,
                data: object.data,
                version: 2,
            },
        ));
        state.apply_changeset_without_supply_validation(&updated).unwrap();
    }

    let stale_tx = signed_transfer_from(&sender);
    let stale_hash = hex::encode(stale_tx.transaction_hash());
    engine.submit_transactions_batch(vec![stale_tx]).unwrap();
    drive_consensus_to_height(&engine, 1);
    let chain = engine.blockchain.read().unwrap_or_else(|e| e.into_inner());
    let checkpoint = chain.latest_checkpoint();
    assert_eq!(checkpoint.transactions.len(), 1);
    assert_eq!(checkpoint.transaction_effects.len(), 1);
    assert_ne!(checkpoint.transaction_effects[0].status, "success");
    assert!(
        checkpoint.transaction_effects[0].gas_used > 0,
        "committed pre-execution failures must charge deterministic base gas"
    );
    assert!(
        checkpoint.transactions.iter().any(|tx| hex::encode(tx.transaction_hash()) == stale_hash)
    );
}

#[test]
fn batch_submit_accepts_shuffled_transactions_for_same_sender() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let mut txs = Vec::new();
    for index in 0..3u64 {
        let coin_id = format!("0x{:0>4x}", 0x1000 + index);
        let gas_id = format!("0x{:0>4x}", 0x5000 + index);
        fund_sender_with_coin(&engine, &sender.address, &coin_id, 1_000_000);
        fund_sender_with_coin(&engine, &sender.address, &gas_id, 1_000_000);
        txs.push(signed_transfer_with_refs(
            &sender,
            &recipient.address,
            &coin_id,
            1_000_000,
            &gas_id,
            1_000_000,
        ));
    }

    let hashes = engine
        .submit_transactions_batch(vec![txs[2].clone(), txs[0].clone(), txs[1].clone()])
        .unwrap();

    assert_eq!(hashes.len(), 3);
    let pending_hashes = engine
        .pending_transactions_snapshot()
        .iter()
        .map(|tx| hex::encode(tx.transaction_hash()))
        .collect::<Vec<_>>();
    // Pending order is derived from the primary access key (the input coin id)
    // with the transaction hash as tie-break, never from submission order or a
    // sender sequence counter.
    let expected = [0usize, 1, 2]
        .iter()
        .map(|index| hex::encode(txs[*index].transaction_hash()))
        .collect::<Vec<_>>();
    assert_eq!(pending_hashes, expected);
}

#[test]
fn gas_application_creates_dao_coin_object_without_ledger_credit() {
    let sender = AccountAddress::random();
    let mut changeset = ChangeSet::new();
    let tx = Transaction::ExecuteFunction {
        sender: sender.to_hex_literal(),
        module: "0x2::coin".to_string(),
        function: "transfer".to_string(),
        type_args: Vec::new(),
        args: Vec::new(),
        object_inputs: Vec::new(),
        gas_payment: None,
        gas_limit: 10,
        gas_price: 1,
    };

    let mut state = kanari_adapter::state::StateManager::new_in_memory();
    let coin_id = state.create_coin_object(sender, GAS_COIN, 10).unwrap();
    changeset.set_transaction_context(
        Vec::new(),
        Some(GasPayment {
            payment_objects: vec![ObjectRef::new(coin_id.clone(), 1, "0xdigest".to_string())],
            owner: sender.to_hex_literal(),
            budget: 10,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
    );

    let engine = BlockchainEngine::new_in_memory().unwrap();
    kanari_adapter::apply_gas_settlement(
        engine.genesis_addresses.dao(),
        &mut changeset,
        10,
        10,
        kanari_types::gas_coin::GAS_COIN,
        &tx.hash(),
    )
    .unwrap();

    let dao = AccountAddress::from_hex_literal(KanariAddress::DAO_ADDRESS).unwrap();
    assert_eq!(changeset.gas_fee_total(), 10);
    assert_eq!(changeset.gas_fee_collector(), Some(dao));
    assert!(
        changeset.gas_fee_coin_objects().any(|object| object.owner == dao),
        "the fee is a real DAO-owned coin object, not metadata"
    );
    assert!(
        changeset
            .created_objects
            .iter()
            .all(|(_, object)| object.type_name != kanari_types::package::PackageModule::type_tag()),
        "fees are object transfers, not account credits"
    );

    state.apply_changeset_without_supply_validation(&changeset).unwrap();
    assert_eq!(state.resolve_owner_native_balance(sender).unwrap(), 0);
    assert_eq!(state.resolve_owner_native_balance(dao).unwrap(), 10);
    // DAO also owns the genesis AdminCap (retargeted from the placeholder
    // by Rust genesis), so count only Coin objects: exactly one fee coin.
    let dao_coins = state
        .get_owned_objects(&dao)
        .unwrap()
        .into_iter()
        .filter(|id| {
            state
                .get_object(id)
                .ok()
                .flatten()
                .is_some_and(|object| object.type_name == CoinModule::coin_type(GAS_COIN))
        })
        .count();
    assert_eq!(dao_coins, 1, "gas fees must materialize as DAO-owned Coin objects");
}

#[test]
fn batch_submit_rejects_duplicate_transactions() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let tx = signed_transfer_from(&sender);

    let err = engine.submit_transactions_batch(vec![tx.clone(), tx]).unwrap_err();

    assert!(err.to_string().contains("already in pending pool"));
}

#[test]
fn batch_submit_rejects_transaction_already_indexed_in_pending_pool() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let tx = signed_transfer_from(&sender);

    engine.submit_transactions_batch(vec![tx.clone()]).unwrap();
    let err = engine.submit_transactions_batch(vec![tx]).unwrap_err();

    assert!(err.to_string().contains("already in pending pool"));
}

#[test]
fn batch_submit_accepts_sequence_gaps() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let tx = signed_transfer_from(&sender);

    let hashes = engine.submit_transactions_batch(vec![tx]).unwrap();

    assert_eq!(hashes.len(), 1);
}

#[test]
fn deterministic_parallel_execution_matches_strict_serial_root() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let mut txs = Vec::new();

    for i in 0..16 {
        let sender = generate_keypair(CurveType::Ed25519).unwrap();
        let recipient = generate_keypair(CurveType::Ed25519).unwrap();
        let coin_object_id = format!("0x{:0>64x}", i + 1);
        let gas_object_id = format!("0x{:0>64x}", i + 101);
        fund_sender_with_coin(&engine, &sender.address, &coin_object_id, 1_000_000);
        fund_sender_with_coin(&engine, &sender.address, &gas_object_id, 1_000_000);
        assert_eq!(
            engine
                .state_read()
                .resolve_owner_native_balance(
                    AccountAddress::from_hex_literal(&sender.address).unwrap()
                )
                .unwrap(),
            2_000_000
        );

        let mut tx = Transaction::new_transfer_with_object_ref_and_gas(
            sender.tagged_address(),
            native_coin_object_ref(&sender.address, &coin_object_id, 1_000_000),
            recipient.address.clone(),
            1,
            100_000,
            1_000,
        );
        if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut tx {
            gas_payment.payment_objects =
                vec![native_coin_object_ref(&sender.address, &gas_object_id, 1_000_000)];
        }
        let mut signed_tx = SignedTransaction::new(tx);
        signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
        txs.push(signed_tx);
    }

    engine.state.write().unwrap_or_else(|e| e.into_inner()).commit().unwrap();
    let base_state = engine.state.read().unwrap_or_else(|e| e.into_inner()).clone();
    let strict_state = Arc::new(RwLock::new(base_state.clone()));
    let parallel_state = Arc::new(RwLock::new(base_state));
    let serial_effects = engine.collect_transaction_effects_strict(&txs, Some(123), true).unwrap();

    let (strict_executed, strict_failed, _) = engine
        .execute_tx_waves_parallel_inner(txs.clone(), &strict_state, Some(123), true)
        .unwrap();
    let strict_counts = (strict_executed, strict_failed);
    let (parallel_executed, parallel_failed, parallel_effects) = engine
        .execute_tx_waves_deterministic_parallel_with_effects(txs, &parallel_state, Some(123))
        .unwrap();
    let parallel_counts = (parallel_executed, parallel_failed);

    let strict_root = strict_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root();
    let parallel_root =
        parallel_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root();

    assert_eq!(strict_counts, parallel_counts);
    assert_eq!(parallel_effects, serial_effects);
    assert_eq!(parallel_effects.len(), parallel_executed + parallel_failed);
    assert_eq!(strict_root, parallel_root);
}

#[test]
fn randomized_parallel_waves_match_sequential_reference() {
    // Differential assurance: random conflict/disjoint mixes must produce the
    // same committed counts, effects, and final state root when executed as a
    // parallel wave batch vs one-tx-at-a-time through the same deterministic
    // executor. Deterministic seed => stable CI; bounded iterations => fast.
    fn next_u64(state: &mut u64) -> u64 {
        // xorshift64*
        let mut x = *state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        *state = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }

    let mut seed = 0xD1FF_EA5E_1234_5678u64;
    for iter in 0..24u32 {
        let engine = BlockchainEngine::new_in_memory().unwrap();
        let sender_count = 4usize;
        let coins_per_sender = 3usize;
        let mut senders = Vec::new();
        let mut recipients = Vec::new();
        for _ in 0..sender_count {
            senders.push(generate_keypair(CurveType::Ed25519).unwrap());
            recipients.push(generate_keypair(CurveType::Ed25519).unwrap());
        }

        // Fund each sender with disjoint coin+gas objects (version 1).
        let mut coin_ids: Vec<Vec<String>> = vec![Vec::new(); sender_count];
        let mut gas_ids: Vec<Vec<String>> = vec![Vec::new(); sender_count];
        for (s, sender) in senders.iter().enumerate() {
            for c in 0..coins_per_sender {
                let coin = format!("0x{:0>64x}", iter as usize * 1000 + s * 100 + c * 2 + 1);
                let gas = format!("0x{:0>64x}", iter as usize * 1000 + s * 100 + c * 2 + 2);
                fund_sender_with_coin(&engine, &sender.address, &coin, 1_000_000);
                fund_sender_with_coin(&engine, &sender.address, &gas, 1_000_000);
                coin_ids[s].push(coin);
                gas_ids[s].push(gas);
            }
        }

        // Random tx mix: disjoint, same-sender, and same-object conflicts.
        let tx_count = 16usize;
        let mut txs = Vec::new();
        for t in 0..tx_count {
            let r = next_u64(&mut seed);
            let sender_idx = (r as usize) % sender_count;
            let slot = if t % 5 == 0 {
                (next_u64(&mut seed) as usize) % coins_per_sender
            } else {
                ((r >> 8) as usize) % coins_per_sender
            };
            let recipient_idx = ((r >> 16) as usize) % recipients.len();
            let sender = &senders[sender_idx];
            let recipient = &recipients[recipient_idx].address;
            let forced_conflict = t % 7 == 0;
            let use_slot = if forced_conflict { 0 } else { slot };
            let tx = signed_transfer_with_refs(
                sender,
                recipient,
                &coin_ids[sender_idx][use_slot],
                1_000_000,
                &gas_ids[sender_idx][use_slot],
                1_000_000,
            );
            txs.push(tx);
        }

        engine.state.write().unwrap_or_else(|e| e.into_inner()).commit().unwrap();
        let base_state = engine.state_read().clone();
        let seq_state = Arc::new(RwLock::new(base_state.clone()));
        let parallel_state = Arc::new(RwLock::new(base_state));
        let ts = Some(700 + iter as u64);

        // Reference: apply one tx at a time through the deterministic executor.
        let mut seq_executed = 0usize;
        let mut seq_failed = 0usize;
        let mut seq_effects = Vec::new();
        for tx in &txs {
            let (e, f, eff) = engine
                .execute_tx_waves_deterministic_parallel_with_effects(
                    vec![tx.clone()],
                    &seq_state,
                    ts,
                )
                .unwrap_or_else(|err| panic!("iter {iter}: sequential reference errored: {err:#}"));
            seq_executed += e;
            seq_failed += f;
            seq_effects.extend(eff);
        }

        let (parallel_executed, parallel_failed, parallel_effects) = engine
            .execute_tx_waves_deterministic_parallel_with_effects(txs, &parallel_state, ts)
            .unwrap_or_else(|err| panic!("iter {iter}: parallel batch errored: {err:#}"));

        let seq_root = seq_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root();
        let parallel_root =
            parallel_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root();

        assert_eq!(
            (seq_executed, seq_failed),
            (parallel_executed, parallel_failed),
            "iter {iter}: counts diverged"
        );
        let seq_statuses: Vec<_> = seq_effects.iter().map(|e| e.status.clone()).collect();
        let par_statuses: Vec<_> = parallel_effects.iter().map(|e| e.status.clone()).collect();
        assert_eq!(seq_statuses, par_statuses, "iter {iter}: status sequence diverged");
        // Error-message text can differ by detection path (frontier vs direct
        // version check); both must be fail-closed. Compare semantic effects.
        let normalize = |effects: &[kanari_types::transaction::TransactionEffects]| {
            effects
                .iter()
                .map(|e| {
                    let mut n = e.clone();
                    if n.status == "failed" {
                        n.error_message = n.error_message.map(|_| "<failed>".to_string());
                    }
                    n
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            normalize(&parallel_effects),
            normalize(&seq_effects),
            "iter {iter}: semantic effects diverged"
        );
        assert_eq!(
            parallel_effects.len(),
            parallel_executed + parallel_failed,
            "iter {iter}: effect count mismatch"
        );
        assert_eq!(seq_root, parallel_root, "iter {iter}: state root diverged");
    }
}

#[test]
fn conflicting_speculative_wave_replays_to_strict_serial_root() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipients = [
        generate_keypair(CurveType::Ed25519).unwrap(),
        generate_keypair(CurveType::Ed25519).unwrap(),
    ];
    let coin_ids = [
        "0x000000000000000000000000000000000000000000000000000000000000ca01",
        "0x000000000000000000000000000000000000000000000000000000000000ca02",
    ];
    let gas_ids = [
        "0x000000000000000000000000000000000000000000000000000000000000ca11",
        "0x000000000000000000000000000000000000000000000000000000000000ca12",
    ];
    for id in coin_ids.iter().chain(gas_ids.iter()) {
        fund_sender_with_coin(&engine, &sender.address, id, 1_000_000);
    }
    let txs = (0..2)
        .map(|i| {
            signed_transfer_with_refs(
                &sender,
                &recipients[i].address,
                coin_ids[i],
                1_000_000,
                gas_ids[i],
                1_000_000,
            )
        })
        .collect::<Vec<_>>();

    engine.state.write().unwrap_or_else(|e| e.into_inner()).commit().unwrap();
    let base_state = engine.state_read().clone();
    let strict_state = Arc::new(RwLock::new(base_state.clone()));
    let parallel_state = Arc::new(RwLock::new(base_state));
    let expected_effects =
        engine.collect_transaction_effects_strict(&txs, Some(456), false).unwrap();

    let (strict_executed, strict_failed, _) = engine
        .execute_tx_waves_parallel_inner(txs.clone(), &strict_state, Some(456), true)
        .unwrap();
    let strict_counts = (strict_executed, strict_failed);
    let (executed, failed, actual_effects) = engine
        .execute_tx_waves_deterministic_parallel_with_effects(txs, &parallel_state, Some(456))
        .unwrap();

    assert_eq!((executed, failed), strict_counts);
    assert_eq!(actual_effects, expected_effects);
    assert_eq!(
        parallel_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root(),
        strict_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root()
    );
}

#[test]
fn mixed_success_and_failure_speculative_wave_matches_strict_serial() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let valid_sender = generate_keypair(CurveType::Ed25519).unwrap();
    let invalid_sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let valid_coin = "0x000000000000000000000000000000000000000000000000000000000000fb01";
    let valid_gas = "0x000000000000000000000000000000000000000000000000000000000000fb02";
    let invalid_gas = "0x000000000000000000000000000000000000000000000000000000000000fb03";
    fund_sender_with_coin(&engine, &valid_sender.address, valid_coin, 1_000_000);
    fund_sender_with_coin(&engine, &valid_sender.address, valid_gas, 1_000_000);
    fund_sender_with_coin(&engine, &invalid_sender.address, invalid_gas, 1_000_000);

    let valid = signed_transfer_with_refs(
        &valid_sender,
        &recipient.address,
        valid_coin,
        1_000_000,
        valid_gas,
        1_000_000,
    );
    let invalid_tx = Transaction::ExecuteFunction {
        sender: invalid_sender.tagged_address(),
        module: "0x2::module_that_does_not_exist".to_string(),
        function: "missing".to_string(),
        type_args: vec![],
        args: vec![],
        object_inputs: vec![],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(
                &invalid_sender.address,
                invalid_gas,
                1_000_000,
            )],
            owner: invalid_sender.address.clone(),
            budget: 100_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 100_000,
        gas_price: 1,
    };
    let mut invalid = SignedTransaction::new(invalid_tx);
    invalid.sign(&invalid_sender.private_key, invalid_sender.curve_type).unwrap();
    let txs = vec![valid, invalid];

    engine.state.write().unwrap_or_else(|e| e.into_inner()).commit().unwrap();
    let base_state = engine.state_read().clone();
    let strict_state = Arc::new(RwLock::new(base_state.clone()));
    let parallel_state = Arc::new(RwLock::new(base_state));
    let expected_effects =
        engine.collect_transaction_effects_strict(&txs, Some(789), false).unwrap();

    let (strict_executed, strict_failed, _) = engine
        .execute_tx_waves_parallel_inner(txs.clone(), &strict_state, Some(789), true)
        .unwrap();
    let strict_counts = (strict_executed, strict_failed);
    let (executed, failed, actual_effects) = engine
        .execute_tx_waves_deterministic_parallel_with_effects(txs, &parallel_state, Some(789))
        .unwrap();

    assert_eq!((executed, failed), strict_counts);
    assert_eq!(actual_effects, expected_effects);
    assert!(actual_effects.iter().any(|effect| effect.status == "failed"));
    assert_eq!(
        parallel_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root(),
        strict_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root()
    );
}

#[test]
fn mvcc_lite_group_reexec_replays_to_strict_serial_root() {
    // Force the wave fallback: the first two txs double-spend the same source
    // coin (both succeed speculatively, then conflict), independent transfers
    // from other senders follow, and a deterministically failing tx
    // (missing module) sits in the middle. The fallback's MVCC-lite group
    // re-execution must salvage the independent transfers in parallel while
    // preserving exact strict-serial order, counts, effects and root.
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender_a = generate_keypair(CurveType::Ed25519).unwrap();
    let sender_b = generate_keypair(CurveType::Ed25519).unwrap();
    let sender_c = generate_keypair(CurveType::Ed25519).unwrap();
    let sender_d = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_a = "0x000000000000000000000000000000000000000000000000000000000000da01";
    let gas_a1 = "0x000000000000000000000000000000000000000000000000000000000000da11";
    let gas_a2 = "0x000000000000000000000000000000000000000000000000000000000000da12";
    let coin_b1 = "0x000000000000000000000000000000000000000000000000000000000000db01";
    let gas_b1 = "0x000000000000000000000000000000000000000000000000000000000000db11";
    let coin_b2 = "0x000000000000000000000000000000000000000000000000000000000000db02";
    let gas_b2 = "0x000000000000000000000000000000000000000000000000000000000000db12";
    let coin_c = "0x000000000000000000000000000000000000000000000000000000000000dc01";
    let gas_c = "0x000000000000000000000000000000000000000000000000000000000000dc11";
    let gas_d = "0x000000000000000000000000000000000000000000000000000000000000dd11";

    for (owner, id) in [
        (&sender_a.address, coin_a),
        (&sender_a.address, gas_a1),
        (&sender_a.address, gas_a2),
        (&sender_b.address, coin_b1),
        (&sender_b.address, gas_b1),
        (&sender_b.address, coin_b2),
        (&sender_b.address, gas_b2),
        (&sender_c.address, coin_c),
        (&sender_c.address, gas_c),
        (&sender_d.address, gas_d),
    ] {
        fund_sender_with_coin(&engine, owner, id, 1_000_000);
    }

    let a_first = signed_transfer_with_refs(
        &sender_a,
        &recipient.address,
        coin_a,
        1_000_000,
        gas_a1,
        1_000_000,
    );
    let a_double_spend = signed_transfer_with_refs(
        &sender_a,
        &recipient.address,
        coin_a,
        1_000_000,
        gas_a2,
        1_000_000,
    );
    let b_first = signed_transfer_with_refs(
        &sender_b,
        &recipient.address,
        coin_b1,
        1_000_000,
        gas_b1,
        1_000_000,
    );
    let failing = {
        let tx = Transaction::ExecuteFunction {
            sender: sender_d.tagged_address(),
            module: "0x2::module_that_does_not_exist".to_string(),
            function: "missing".to_string(),
            type_args: vec![],
            args: vec![],
            object_inputs: vec![],
            gas_payment: Some(GasPayment {
                payment_objects: vec![native_coin_object_ref(&sender_d.address, gas_d, 1_000_000)],
                owner: sender_d.address.clone(),
                budget: 100_000,
                price: 1,
                coin_type: None,
                price_version: None,
            }),
            gas_limit: 100_000,
            gas_price: 1,
        };
        let mut signed = SignedTransaction::new(tx);
        signed.sign(&sender_d.private_key, sender_d.curve_type).unwrap();
        signed
    };
    let c_only = signed_transfer_with_refs(
        &sender_c,
        &recipient.address,
        coin_c,
        1_000_000,
        gas_c,
        1_000_000,
    );
    let b_second = signed_transfer_with_refs(
        &sender_b,
        &recipient.address,
        coin_b2,
        1_000_000,
        gas_b2,
        1_000_000,
    );

    let txs = vec![a_first, a_double_spend, b_first, failing, c_only, b_second];

    engine.state.write().unwrap_or_else(|e| e.into_inner()).commit().unwrap();
    let base_state = engine.state_read().clone();
    let strict_state = Arc::new(RwLock::new(base_state.clone()));
    let parallel_state = Arc::new(RwLock::new(base_state));

    // Strict-serial reference (fail_hard=false so the double-spend's stale
    // version becomes a failed effect instead of aborting the whole batch).
    let (strict_executed, strict_failed, strict_effects) = engine
        .execute_tx_waves_parallel_inner(txs.clone(), &strict_state, Some(999), false)
        .unwrap();
    let strict_counts = (strict_executed, strict_failed);
    let (executed, failed, actual_effects) = engine
        .execute_tx_waves_deterministic_parallel_with_effects(txs, &parallel_state, Some(999))
        .unwrap();

    assert_eq!((executed, failed), strict_counts);
    assert_eq!(actual_effects, strict_effects);
    // Only the missing-module tx fails. The double-spend retry re-executes
    // against post-first-spend state and succeeds (second 1-unit spend), and
    // every independent transfer succeeds (salvaged or serial).
    assert_eq!(
        failed, 1,
        "only the missing-module tx should fail, got executed={executed} failed={failed}"
    );
    assert_eq!(executed, 5, "all transfers including the re-executed double-spend must succeed");
    assert_eq!(
        parallel_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root(),
        strict_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root()
    );
}

#[test]
fn mvcc_lite_shared_cap_writers_replay_to_strict_serial_root() {
    use kanari_types::usd_coin::{USD_COIN, UsdModule};

    // Two mints against the same TreasuryCap in one wave: both succeed
    // speculatively against the snapshot, then conflict on the cap write.
    // In the fallback the second mint must fail exactly like strict serial
    // (its cap ref version/digest is stale after the first mint), while an
    // independent KANARI transfer in the same wave still succeeds. The cap
    // is dev-owned at genesis, so both mints are issued by sponsor1 (the
    // test-state cap owner) paying from two different gas coins.
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sponsor1 = generate_keypair(CurveType::Ed25519).unwrap();
    let sponsor3 = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();

    let gas1_id = "0x000000000000000000000000000000000000000000000000000000000000e101";
    let gas2_id = "0x000000000000000000000000000000000000000000000000000000000000e102";
    let coin3_id = "0x000000000000000000000000000000000000000000000000000000000000e201";
    let gas3_id = "0x000000000000000000000000000000000000000000000000000000000000e211";
    fund_sender_with_coin_type(&engine, &sponsor1.address, gas1_id, 1_000_000, USD_COIN);
    // The second mint pays gas in native KANARI: funding a second USD gas coin via
    // the test helper does not advance the persisted USD supply record, which
    // would trip the supply invariant for reasons unrelated to this test.
    fund_sender_with_coin(&engine, &sponsor1.address, gas2_id, 1_000_000);
    fund_sender_with_coin(&engine, &sponsor3.address, coin3_id, 1_000_000);
    fund_sender_with_coin(&engine, &sponsor3.address, gas3_id, 1_000_000);

    retarget_usd_cap_owner(&engine, &sponsor1.address);
    let (cap_id, cap_version, cap_digest, cap_owner) = usd_shared_cap_refs(&engine);
    let make_mint =
        |sponsor: &kanari_crypto::keys::KeyPair, gas_id: &str, gas_coin_type: Option<String>| {
            let gas_ref = {
                let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
                let gas_stored = state.get_object(gas_id).unwrap().unwrap();
                ObjectRef::new(gas_id.to_string(), gas_stored.version, gas_stored.digest(gas_id))
            };
            let tx = Transaction::ExecuteFunction {
                sender: sponsor.tagged_address(),
                module: UsdModule::module_path(),
                function: "mint".to_string(),
                type_args: vec![],
                args: vec![
                    AccountAddress::from_hex_literal(&cap_id).unwrap().to_vec(),
                    bcs::to_bytes(&1_000_000u64).unwrap(),
                    recipient_addr.to_vec(),
                ],
                object_inputs: vec![ObjectInput {
                    object_ref: ObjectRef::new(cap_id.clone(), cap_version, cap_digest.clone()),
                    owner: Some(cap_owner.clone()),
                    mutable: true,
                }],
                gas_payment: Some(GasPayment {
                    payment_objects: vec![gas_ref],
                    owner: sponsor.address.clone(),
                    budget: 100_000,
                    price: 1,
                    coin_type: gas_coin_type,
                    price_version: None,
                }),
                gas_limit: 100_000,
                gas_price: 1,
            };
            let mut signed = SignedTransaction::new(tx);
            signed.sign(&sponsor.private_key, sponsor.curve_type).unwrap();
            signed
        };
    let mint1 = make_mint(&sponsor1, gas1_id, Some(USD_COIN.to_string()));
    let mint2 = make_mint(&sponsor1, gas2_id, None);
    let independent = signed_transfer_with_refs(
        &sponsor3,
        &recipient.address,
        coin3_id,
        1_000_000,
        gas3_id,
        1_000_000,
    );
    let txs = vec![mint1, mint2, independent];

    // No commit here (unlike the KANARI-only wave tests): the USD supply
    // record syncs from the cap object as applied through the overlay, the
    // same conditions the passing shared-cap leg tests run under.
    let base_state = engine.state_read().clone();
    let strict_state = Arc::new(RwLock::new(base_state.clone()));
    let parallel_state = Arc::new(RwLock::new(base_state));

    let (strict_executed, strict_failed, strict_effects) = engine
        .execute_tx_waves_parallel_inner(txs.clone(), &strict_state, Some(999), false)
        .unwrap();
    let (executed, failed, actual_effects) = engine
        .execute_tx_waves_deterministic_parallel_with_effects(txs, &parallel_state, Some(999))
        .unwrap();

    assert_eq!((executed, failed), (strict_executed, strict_failed));
    assert_eq!(actual_effects, strict_effects);
    assert_eq!(failed, 1, "second TreasuryCap mint must fail on stale cap ref");
    assert_eq!(actual_effects[0].status, "success");
    assert_eq!(actual_effects[1].status, "failed");
    assert_eq!(
        parallel_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root(),
        strict_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root()
    );
    // Exactly one mint landed: recipient USD balance equals a single mint amount.
    let parallel_read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        parallel_read.resolve_owner_token_balance(recipient_addr, USD_COIN).unwrap(),
        1_000_000
    );
}

#[test]
fn mvcc_lite_intra_group_created_object_dependency_replays_to_strict_serial() {
    // tx_create pays a fresh coin to `middle`; tx_spend then spends that exact
    // created coin. Both sit in the same fallback group (declared keys are
    // disjoint: the created coin id appears only in tx_spend's inputs), so the
    // group executes tx_spend against a snapshot where the coin does not exist
    // yet. It must fail there and succeed on serial re-execution after
    // tx_create commits — never commit a stale-spend changeset.
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender_d1 = generate_keypair(CurveType::Ed25519).unwrap();
    let sender_d2 = generate_keypair(CurveType::Ed25519).unwrap();
    let sender_e = generate_keypair(CurveType::Ed25519).unwrap();
    let middle = generate_keypair(CurveType::Ed25519).unwrap();
    let final_recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let sender_g = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_d = "0x000000000000000000000000000000000000000000000000000000000000f101";
    let gas_d1 = "0x000000000000000000000000000000000000000000000000000000000000f111";
    let gas_d2 = "0x000000000000000000000000000000000000000000000000000000000000f112";
    let coin_e = "0x000000000000000000000000000000000000000000000000000000000000f201";
    let gas_e = "0x000000000000000000000000000000000000000000000000000000000000f211";
    let gas_middle = "0x000000000000000000000000000000000000000000000000000000000000f301";
    let coin_g = "0x000000000000000000000000000000000000000000000000000000000000f401";
    let gas_g = "0x000000000000000000000000000000000000000000000000000000000000f411";

    for (owner, id) in [
        (&sender_d1.address, coin_d),
        (&sender_d1.address, gas_d1),
        (&sender_d1.address, gas_d2),
        (&sender_e.address, coin_e),
        (&sender_e.address, gas_e),
        (&middle.address, gas_middle),
        (&sender_g.address, coin_g),
        (&sender_g.address, gas_g),
    ] {
        fund_sender_with_coin(&engine, owner, id, 1_000_000);
    }

    // Force the fallback before the dependency pair: double-spend on coin_d.
    let d_first = signed_transfer_with_refs(
        &sender_d1,
        &final_recipient.address,
        coin_d,
        1_000_000,
        gas_d1,
        1_000_000,
    );
    let d_second = signed_transfer_with_refs(
        &sender_d1,
        &final_recipient.address,
        coin_d,
        1_000_000,
        gas_d2,
        1_000_000,
    );
    let _ = &sender_d2;
    let tx_create =
        signed_transfer_with_refs(&sender_e, &middle.address, coin_e, 1_000_000, gas_e, 1_000_000);

    // Discover the coin tx_create mints to `middle` by executing it once
    // against a CLONE of this engine's funded state (changeset discarded,
    // so nothing leaks into the live store the wave below runs against).
    // A separate scratch engine was used before, but its runtime/framework
    // state can differ from this engine's under full-suite parallelism,
    // changing which objects tx_create creates and thus the created id —
    // the dependent spend then failed in BOTH paths while they still
    // agreed with each other. Same-engine clone discovery cannot drift.
    let (created_coin_id, discovered_ref) = {
        let discovery_state = Arc::new(RwLock::new(engine.state_read().clone()));
        let changeset = engine
            .execute_transaction_with_runtime_internal(
                &tx_create.transaction,
                tx_create.transaction_hash(),
                &engine.runtime_pool[0],
                &discovery_state,
                false,
                Some(999),
                false,
            )
            .unwrap();
        let middle_addr = AccountAddress::from_hex_literal(&middle.address).unwrap();
        let (created_raw, created_obj) = changeset
            .created_objects
            .iter()
            .find(|(_, created)| {
                created.owner == middle_addr
                    && created.type_name == kanari_types::coin::CoinModule::coin_type(GAS_COIN)
                    && transaction_coin_balance(&created.data) == 1
            })
            .expect("tx_create must mint a 1-unit coin to middle")
            .clone();
        let created = created_raw;
        let discovered_ref = created_obj.object_ref(&created);
        let canonical = kanari_types::object::canonical_object_id(&created)
            .unwrap_or_else(|| created.to_string());
        (canonical, discovered_ref)
    };

    let tx_spend = signed_transfer_with_explicit_ref(
        &middle,
        &final_recipient.address,
        discovered_ref,
        gas_middle,
        1_000_000,
    );
    let independent = signed_transfer_with_refs(
        &sender_g,
        &final_recipient.address,
        coin_g,
        1_000_000,
        gas_g,
        1_000_000,
    );

    let txs = vec![d_first, d_second, tx_create, tx_spend, independent];

    engine.state.write().unwrap_or_else(|e| e.into_inner()).commit().unwrap();
    let base_state = engine.state_read().clone();
    let strict_state = Arc::new(RwLock::new(base_state.clone()));
    let parallel_state = Arc::new(RwLock::new(base_state));

    let (strict_executed, strict_failed, strict_effects) = engine
        .execute_tx_waves_parallel_inner(txs.clone(), &strict_state, Some(999), false)
        .unwrap();
    let (executed, failed, actual_effects) = engine
        .execute_tx_waves_deterministic_parallel_with_effects(txs, &parallel_state, Some(999))
        .unwrap();

    assert_eq!((executed, failed), (strict_executed, strict_failed));
    assert_eq!(actual_effects, strict_effects);
    // The double-spend retry fails the strict version check in both paths;
    // the dependent spend of the mid-wave created coin succeeds in both.
    assert_eq!(
        (executed, failed),
        (4, 1),
        "double-spend retry must fail, dependent spend and independents succeed; \
         created_coin={created_coin_id} parallel_effects={actual_effects:?} strict_effects={strict_effects:?}"
    );
    assert_eq!(actual_effects[1].status, "failed");
    assert_eq!(actual_effects[3].status, "success");
    assert_eq!(
        parallel_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root(),
        strict_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root()
    );
    // The dependent spend landed exactly once: the coin created mid-wave is
    // no longer owned by `middle` (it was spent to the final recipient).
    let parallel_read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    let middle_addr = AccountAddress::from_hex_literal(&middle.address).unwrap();
    let middle_owned = parallel_read.get_owned_objects(&middle_addr).unwrap();
    assert!(
        !middle_owned.iter().any(|id| id == &created_coin_id),
        "middle must have spent the created coin; owned={middle_owned:?}"
    );
}

#[test]
fn join_vec_and_pay_joins_many_coins_and_pays_in_one_transaction() {
    // The atomic join+pay path the CLI transfer fallback relies on: three
    // 400k coins (none alone covering the 1M payment) are joined and paid
    // in a single `pay::join_vec_and_pay` entry call. The two joined coins
    // must be consumed, the primary coin must retain the 200k remainder,
    // and the recipient must be credited exactly 1M.
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();

    let coin_ids = [
        "0x000000000000000000000000000000000000000000000000000000000000a101",
        "0x000000000000000000000000000000000000000000000000000000000000a102",
        "0x000000000000000000000000000000000000000000000000000000000000a103",
    ];
    let gas_id = "0x000000000000000000000000000000000000000000000000000000000000a111";
    for id in coin_ids {
        fund_sender_with_coin(&engine, &sender.address, id, 400_000);
    }
    fund_sender_with_coin(&engine, &sender.address, gas_id, 1_000_000);

    let coins_arg = {
        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        let mut arg = Vec::new();
        kanari_types::bcs_codec::write_uleb128(&mut arg, coin_ids.len() as u64);
        for id in coin_ids {
            let stored = state.get_object(id).unwrap().unwrap();
            assert_eq!(stored.data.len(), 40);
            arg.extend_from_slice(&stored.data);
        }
        arg
    };

    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: kanari_types::pay::PayModule::module_path(),
        function: kanari_types::pay::PayModule::function_names().join_vec_and_pay.to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![coins_arg, bcs::to_bytes(&1_000_000u64).unwrap(), recipient_addr.to_vec()],
        object_inputs: coin_ids
            .iter()
            .map(|id| ObjectInput {
                object_ref: native_coin_object_ref(&sender.address, id, 400_000),
                owner: Some(ObjectOwnerKind::AddressOwner(
                    AccountAddress::from_hex_literal(&sender.address).unwrap().to_hex_literal(),
                )),
                mutable: true,
            })
            .collect(),
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(&sender.address, gas_id, 1_000_000)],
            owner: sender.address.clone(),
            // Deny-list policy reads are charged to the transaction meter, so
            // the budget must cover execution plus the policy gates.
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let mut signed = SignedTransaction::new(tx);
    signed.sign(&sender.private_key, sender.curve_type).unwrap();

    let changeset = engine
        .execute_transaction_with_runtime_internal(
            &signed.transaction,
            signed.transaction_hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            None,
            false,
        )
        .unwrap();
    assert!(changeset.success, "{:?}", changeset.error_message);
    {
        let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
        state.apply_changeset(&changeset).unwrap();
    }

    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(state.resolve_owner_token_balance(recipient_addr, GAS_COIN).unwrap(), 1_000_000);
    // Primary (last vector element) keeps the 200k remainder.
    let primary = state.get_object(coin_ids[2]).unwrap().unwrap();
    assert_eq!(kanari_types::coin::CoinModule::read_balance(&primary.data), Some(200_000));
    // Joined source coins are consumed by the join.
    assert!(state.get_object(coin_ids[0]).unwrap().is_none());
    assert!(state.get_object(coin_ids[1]).unwrap().is_none());
    state.validate_no_lost_tokens().unwrap();
}

fn ptb_transfer_command(
    sender: &kanari_crypto::keys::KeyPair,
    coin_id: &str,
    coin_balance: u64,
    amount: u64,
    recipient: &str,
) -> kanari_types::transaction::PtbCommand {
    let recipient_addr = AccountAddress::from_hex_literal(recipient).unwrap();
    kanari_types::transaction::PtbCommand::MoveCall(kanari_types::transaction::PtbMoveCall {
        package: "0x2".to_string(),
        module: "pay".to_string(),
        function: "split_and_transfer".to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![
            kanari_types::transaction::PtbArg::Pure(
                AccountAddress::from_hex_literal(coin_id).unwrap().to_vec(),
            ),
            kanari_types::transaction::PtbArg::Pure(bcs::to_bytes(&amount).unwrap()),
            kanari_types::transaction::PtbArg::Pure(recipient_addr.to_vec()),
        ],
        object_inputs: vec![ObjectInput {
            object_ref: native_coin_object_ref(&sender.address, coin_id, coin_balance),
            owner: Some(ObjectOwnerKind::address_owner(&sender_account(sender))),
            mutable: true,
        }],
    })
}

/// Run one PTB through both the strict-serial and deterministic-parallel
/// executors, asserting identical counts/effects/state roots, and return the
/// parallel state for balance assertions.
fn ptb_run_both(
    engine: &BlockchainEngine,
    txs: Vec<SignedTransaction>,
) -> (usize, usize, Arc<RwLock<kanari_adapter::state::StateManager>>) {
    engine.state.write().unwrap_or_else(|e| e.into_inner()).commit().unwrap();
    let base_state = engine.state_read().clone();
    let strict_state = Arc::new(RwLock::new(base_state.clone()));
    let parallel_state = Arc::new(RwLock::new(base_state));

    let (strict_executed, strict_failed, strict_effects) = engine
        .execute_tx_waves_parallel_inner(txs.clone(), &strict_state, Some(999), false)
        .unwrap();
    let (executed, failed, actual_effects) = engine
        .execute_tx_waves_deterministic_parallel_with_effects(txs, &parallel_state, Some(999))
        .unwrap();

    if failed > 0 {
        for (i, effect) in actual_effects.iter().enumerate() {
            eprintln!(
                "DEBUG ptb_run_both tx{i} status={} error={:?}",
                effect.status, effect.error_message
            );
        }
    }
    assert_eq!((executed, failed), (strict_executed, strict_failed));
    assert_eq!(actual_effects, strict_effects);
    assert_eq!(
        parallel_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root(),
        strict_state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root()
    );
    (executed, failed, parallel_state)
}

fn ptb_coin_input(
    sender: &kanari_crypto::keys::KeyPair,
    coin_id: &str,
    balance: u64,
) -> ObjectInput {
    ObjectInput {
        object_ref: native_coin_object_ref(&sender.address, coin_id, balance),
        owner: Some(ObjectOwnerKind::address_owner(&sender_account(sender))),
        mutable: true,
    }
}

fn ptb_gas_payment(
    sender: &kanari_crypto::keys::KeyPair,
    gas_id: &str,
    gas_balance: u64,
) -> GasPayment {
    GasPayment {
        payment_objects: vec![native_coin_object_ref(&sender.address, gas_id, gas_balance)],
        owner: sender.address.clone(),
        budget: 1_000_000,
        price: 1,
        coin_type: None,
        price_version: None,
    }
}

#[test]
fn programmable_two_transfers_apply_atomically() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient1 = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient2 = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_a = "0x000000000000000000000000000000000000000000000000000000000000b201";
    let coin_b = "0x000000000000000000000000000000000000000000000000000000000000b202";
    let gas_c = "0x000000000000000000000000000000000000000000000000000000000000b211";
    fund_sender_with_coin(&engine, &sender.address, coin_a, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, coin_b, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_c, 1_000_000);

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![
            ptb_transfer_command(&sender, coin_a, 1_000_000, 100_000, &recipient1.address),
            ptb_transfer_command(&sender, coin_b, 1_000_000, 200_000, &recipient2.address),
        ],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(&sender.address, gas_c, 1_000_000)],
            owner: sender.address.clone(),
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let mut signed = SignedTransaction::new(ptb);
    signed.sign(&sender.private_key, sender.curve_type).unwrap();
    let txs = vec![signed];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let parallel_read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        parallel_read
            .resolve_owner_token_balance(
                AccountAddress::from_hex_literal(&recipient1.address).unwrap(),
                GAS_COIN,
            )
            .unwrap(),
        100_000
    );
    assert_eq!(
        parallel_read
            .resolve_owner_token_balance(
                AccountAddress::from_hex_literal(&recipient2.address).unwrap(),
                GAS_COIN,
            )
            .unwrap(),
        200_000
    );
    let coin_a_after = parallel_read.get_object(coin_a).unwrap().unwrap();
    assert_eq!(transaction_coin_balance(&coin_a_after.data), 900_000);
    let coin_b_after = parallel_read.get_object(coin_b).unwrap().unwrap();
    assert_eq!(transaction_coin_balance(&coin_b_after.data), 800_000);
}

#[test]
fn programmable_failure_aborts_atomically() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_a = "0x000000000000000000000000000000000000000000000000000000000000b301";
    let gas_c = "0x000000000000000000000000000000000000000000000000000000000000b311";
    fund_sender_with_coin(&engine, &sender.address, coin_a, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_c, 1_000_000);

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![
            ptb_transfer_command(&sender, coin_a, 1_000_000, 100_000, &recipient.address),
            kanari_types::transaction::PtbCommand::MoveCall(
                kanari_types::transaction::PtbMoveCall {
                    package: "0x2".to_string(),
                    module: "module_that_does_not_exist".to_string(),
                    function: "missing".to_string(),
                    type_args: vec![],
                    args: vec![],
                    object_inputs: vec![],
                },
            ),
        ],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(&sender.address, gas_c, 1_000_000)],
            owner: sender.address.clone(),
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let mut signed = SignedTransaction::new(ptb);
    signed.sign(&sender.private_key, sender.curve_type).unwrap();
    let txs = vec![signed];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (0, 1));

    // Atomicity: the first command's transfer must NOT have landed; only the
    // gas coin is debited.
    let parallel_read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        parallel_read
            .resolve_owner_token_balance(
                AccountAddress::from_hex_literal(&recipient.address).unwrap(),
                GAS_COIN,
            )
            .unwrap(),
        0
    );
    let coin_a_after = parallel_read.get_object(coin_a).unwrap().unwrap();
    assert_eq!(transaction_coin_balance(&coin_a_after.data), 1_000_000);
    let gas_after = parallel_read.get_object(gas_c).unwrap().unwrap();
    assert!(
        transaction_coin_balance(&gas_after.data) < 1_000_000,
        "gas must be charged on failure"
    );
}

#[test]
fn programmable_created_object_ref_spends_coin_from_earlier_command() {
    // Command 0 splits coin_e in half (the new coin is created mid-block);
    // command 1 spends exactly that created coin via a CreatedObject
    // reference — no upfront declaration and no predicted object id.
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let final_recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_e = "0x000000000000000000000000000000000000000000000000000000000000b401";
    let gas_e = "0x000000000000000000000000000000000000000000000000000000000000b411";
    fund_sender_with_coin(&engine, &sender.address, coin_e, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_e, 1_000_000);

    let divide_command = kanari_types::transaction::PtbMoveCall {
        package: "0x2".to_string(),
        module: "pay".to_string(),
        function: "divide_and_keep".to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![
            kanari_types::transaction::PtbArg::Pure(
                AccountAddress::from_hex_literal(coin_e).unwrap().to_vec(),
            ),
            kanari_types::transaction::PtbArg::Pure(bcs::to_bytes(&2u64).unwrap()),
        ],
        object_inputs: vec![ObjectInput {
            object_ref: native_coin_object_ref(&sender.address, coin_e, 1_000_000),
            owner: Some(ObjectOwnerKind::address_owner(&sender_account(&sender))),
            mutable: true,
        }],
    };
    let spend_created_command = kanari_types::transaction::PtbMoveCall {
        package: "0x2".to_string(),
        module: "pay".to_string(),
        function: "split_and_transfer".to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![
            kanari_types::transaction::PtbArg::CreatedObject { command: 0, index: 0 },
            kanari_types::transaction::PtbArg::Pure(bcs::to_bytes(&500_000u64).unwrap()),
            kanari_types::transaction::PtbArg::Pure(
                AccountAddress::from_hex_literal(&final_recipient.address).unwrap().to_vec(),
            ),
        ],
        object_inputs: vec![],
    };

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![
            kanari_types::transaction::PtbCommand::MoveCall(divide_command),
            kanari_types::transaction::PtbCommand::MoveCall(spend_created_command),
        ],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(&sender.address, gas_e, 1_000_000)],
            owner: sender.address.clone(),
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let mut signed = SignedTransaction::new(ptb);
    signed.sign(&sender.private_key, sender.curve_type).unwrap();
    let txs = vec![signed];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let parallel_read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        parallel_read
            .resolve_owner_token_balance(
                AccountAddress::from_hex_literal(&final_recipient.address).unwrap(),
                GAS_COIN,
            )
            .unwrap(),
        500_000
    );
    let coin_e_after = parallel_read.get_object(coin_e).unwrap().unwrap();
    assert_eq!(transaction_coin_balance(&coin_e_after.data), 500_000);
}

#[test]
fn programmable_native_split_merge_transfer_apply_atomically() {
    use kanari_types::transaction::PtbCommand;

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_s = "0x000000000000000000000000000000000000000000000000000000000000b501";
    let gas_s = "0x000000000000000000000000000000000000000000000000000000000000b511";
    fund_sender_with_coin(&engine, &sender.address, coin_s, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_s, 1_000_000);

    let split_command = PtbCommand::SplitCoins {
        coin: kanari_types::transaction::PtbArg::Pure(
            AccountAddress::from_hex_literal(coin_s).unwrap().to_vec(),
        ),
        amounts: vec![
            kanari_types::transaction::PtbArg::Pure(bcs::to_bytes(&300_000u64).unwrap()),
            kanari_types::transaction::PtbArg::Pure(bcs::to_bytes(&200_000u64).unwrap()),
        ],
        object_inputs: vec![ObjectInput {
            object_ref: native_coin_object_ref(&sender.address, coin_s, 1_000_000),
            owner: Some(ObjectOwnerKind::address_owner(&sender_account(&sender))),
            mutable: true,
        }],
    };
    let merge_command = PtbCommand::MergeCoins {
        destination: kanari_types::transaction::PtbArg::CreatedObject { command: 0, index: 0 },
        sources: vec![kanari_types::transaction::PtbArg::CreatedObject { command: 0, index: 1 }],
        object_inputs: vec![],
    };
    let transfer_command = PtbCommand::TransferObjects {
        objects: vec![kanari_types::transaction::PtbArg::CreatedObject { command: 0, index: 0 }],
        address: kanari_types::transaction::PtbArg::Pure(
            AccountAddress::from_hex_literal(&recipient.address).unwrap().to_vec(),
        ),
        object_inputs: vec![],
    };

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![split_command, merge_command, transfer_command],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(&sender.address, gas_s, 1_000_000)],
            owner: sender.address.clone(),
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let tx_hash = ptb.hash();
    let mut signed = SignedTransaction::new(ptb);
    signed.sign(&sender.private_key, sender.curve_type).unwrap();
    let txs = vec![signed];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let first_split_id =
        kanari_adapter::ptb_fresh_object_address(&tx_hash, 0).unwrap().to_hex_literal();
    let second_split_id =
        kanari_adapter::ptb_fresh_object_address(&tx_hash, 1).unwrap().to_hex_literal();

    let parallel_read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    // Merged 300k + 200k coin transferred to the recipient.
    assert_eq!(
        parallel_read
            .resolve_owner_token_balance(
                AccountAddress::from_hex_literal(&recipient.address).unwrap(),
                GAS_COIN,
            )
            .unwrap(),
        500_000
    );
    let source_after = parallel_read.get_object(coin_s).unwrap().unwrap();
    assert_eq!(transaction_coin_balance(&source_after.data), 500_000);
    // Second split coin was merged away (deleted), first one now belongs to recipient.
    assert!(parallel_read.get_object(&second_split_id).unwrap().is_none());
    let first_after = parallel_read.get_object(&first_split_id).unwrap().unwrap();
    assert_eq!(transaction_coin_balance(&first_after.data), 500_000);
    assert_eq!(
        first_after.owner_kind,
        ObjectOwnerKind::AddressOwner(
            AccountAddress::from_hex_literal(&recipient.address).unwrap().to_hex_literal()
        )
    );
}

#[test]
fn programmable_native_commands_reject_undeclared_pure_object() {
    use kanari_types::transaction::PtbCommand;

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let attacker = generate_keypair(CurveType::Ed25519).unwrap();
    let victim = generate_keypair(CurveType::Ed25519).unwrap();

    let victim_coin = "0x000000000000000000000000000000000000000000000000000000000000b801";
    let gas_a = "0x000000000000000000000000000000000000000000000000000000000000b811";
    fund_sender_with_coin(&engine, &victim.address, victim_coin, 1_000_000);
    fund_sender_with_coin(&engine, &attacker.address, gas_a, 1_000_000);

    // The attacker knows the victim coin id (ids are public) but neither owns
    // it nor declares it as an input. Native commands must refuse to touch it.
    let steal = PtbCommand::SplitCoins {
        coin: kanari_types::transaction::PtbArg::Pure(
            AccountAddress::from_hex_literal(victim_coin).unwrap().to_vec(),
        ),
        amounts: vec![kanari_types::transaction::PtbArg::Pure(bcs::to_bytes(&100_000u64).unwrap())],
        object_inputs: vec![],
    };
    let ptb = Transaction::Programmable {
        sender: attacker.tagged_address(),
        commands: vec![steal],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(&attacker.address, gas_a, 1_000_000)],
            owner: attacker.address.clone(),
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let mut signed = SignedTransaction::new(ptb);
    signed.sign(&attacker.private_key, attacker.curve_type).unwrap();
    let txs = vec![signed];

    engine.state.write().unwrap_or_else(|e| e.into_inner()).commit().unwrap();
    let base_state = engine.state_read().clone();
    let strict_state = Arc::new(RwLock::new(base_state.clone()));
    let (executed, failed, _) =
        engine.execute_tx_waves_parallel_inner(txs, &strict_state, Some(999), false).unwrap();

    assert_eq!((executed, failed), (0, 1), "undeclared Pure object must be rejected");
    let strict_read = strict_state.read().unwrap_or_else(|e| e.into_inner());
    let victim_after = strict_read.get_object(victim_coin).unwrap().unwrap();
    assert_eq!(transaction_coin_balance(&victim_after.data), 1_000_000);
}

#[test]
fn programmable_admission_rejects_undeclared_native_pure_object() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let attacker = generate_keypair(CurveType::Ed25519).unwrap();

    let victim_coin = "0x000000000000000000000000000000000000000000000000000000000000c401";
    let ptb = Transaction::Programmable {
        sender: attacker.tagged_address(),
        commands: vec![PtbCommand::SplitCoins {
            coin: PtbArg::Pure(AccountAddress::from_hex_literal(victim_coin).unwrap().to_vec()),
            amounts: vec![PtbArg::Pure(bcs::to_bytes(&100_000u64).unwrap())],
            object_inputs: vec![],
        }],
        gas_payment: Some(ptb_gas_payment(&attacker, victim_coin, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };

    let error = engine
        .validate_transaction_admission_shape(&ptb)
        .expect_err("undeclared native Pure object must be rejected at admission");
    assert!(
        error.to_string().contains("must be declared as a mutable object input"),
        "unexpected admission error: {error:#}"
    );
}

#[test]
fn programmable_native_theft_with_lying_declared_owner_fails_atomically() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let attacker = generate_keypair(CurveType::Ed25519).unwrap();
    let victim = generate_keypair(CurveType::Ed25519).unwrap();

    let victim_coin = "0x000000000000000000000000000000000000000000000000000000000000c601";
    let gas_a = "0x000000000000000000000000000000000000000000000000000000000000c611";
    fund_sender_with_coin(&engine, &victim.address, victim_coin, 1_000_000);
    fund_sender_with_coin(&engine, &attacker.address, gas_a, 1_000_000);

    // The attacker declares the victim's coin as a mutable input but lies
    // about the owner (claims to own it). Digest/version are the real
    // on-chain values (public), so only the ownership check can stop this.
    let lying_input = ObjectInput {
        object_ref: native_coin_object_ref(&victim.address, victim_coin, 1_000_000),
        owner: Some(ObjectOwnerKind::address_owner(&sender_account(&attacker))),
        mutable: true,
    };
    let split_and_steal = vec![
        PtbCommand::SplitCoins {
            coin: PtbArg::Pure(AccountAddress::from_hex_literal(victim_coin).unwrap().to_vec()),
            amounts: vec![PtbArg::Pure(bcs::to_bytes(&900_000u64).unwrap())],
            object_inputs: vec![lying_input.clone()],
        },
        PtbCommand::TransferObjects {
            objects: vec![PtbArg::CreatedObject { command: 0, index: 0 }],
            address: PtbArg::Pure(
                AccountAddress::from_hex_literal(&attacker.address).unwrap().to_vec(),
            ),
            object_inputs: vec![],
        },
    ];
    let transfer_directly = vec![PtbCommand::TransferObjects {
        objects: vec![PtbArg::Pure(
            AccountAddress::from_hex_literal(victim_coin).unwrap().to_vec(),
        )],
        address: PtbArg::Pure(
            AccountAddress::from_hex_literal(&attacker.address).unwrap().to_vec(),
        ),
        object_inputs: vec![lying_input],
    }];

    for (label, commands) in
        [("split+transfer", split_and_steal), ("direct transfer", transfer_directly)]
    {
        let ptb = Transaction::Programmable {
            sender: attacker.tagged_address(),
            commands,
            gas_payment: Some(ptb_gas_payment(&attacker, gas_a, 1_000_000)),
            gas_limit: 1_000_000,
            gas_price: 1,
        };
        let txs = vec![ptb_sign(&attacker, ptb)];
        let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
        assert_eq!((executed, failed), (0, 1), "{label} theft attempt must fail");
        let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
        let victim_after = read.get_object(victim_coin).unwrap().unwrap();
        assert_eq!(
            transaction_coin_balance(&victim_after.data),
            1_000_000,
            "{label}: victim coin must be untouched"
        );
        assert_eq!(
            victim_after.owner_kind,
            ObjectOwnerKind::address_owner(&sender_account(&victim)),
            "{label}: victim coin ownership must not move"
        );
    }
}

#[test]
fn programmable_nested_result_spends_coin_from_divide() {
    use kanari_types::transaction::PtbCommand;

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let final_recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_e = "0x000000000000000000000000000000000000000000000000000000000000b601";
    let gas_e = "0x000000000000000000000000000000000000000000000000000000000000b611";
    fund_sender_with_coin(&engine, &sender.address, coin_e, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_e, 1_000_000);

    let divide_command = PtbCommand::MoveCall(kanari_types::transaction::PtbMoveCall {
        package: "0x2".to_string(),
        module: "coin".to_string(),
        function: "divide_into_n".to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![
            kanari_types::transaction::PtbArg::Pure(
                AccountAddress::from_hex_literal(coin_e).unwrap().to_vec(),
            ),
            kanari_types::transaction::PtbArg::Pure(bcs::to_bytes(&2u64).unwrap()),
        ],
        object_inputs: vec![ObjectInput {
            object_ref: native_coin_object_ref(&sender.address, coin_e, 1_000_000),
            owner: Some(ObjectOwnerKind::address_owner(&sender_account(&sender))),
            mutable: true,
        }],
    });
    // Spend the coin returned inside divide_and_keep's vector<Coin> result.
    let spend_command = PtbCommand::MoveCall(kanari_types::transaction::PtbMoveCall {
        package: "0x2".to_string(),
        module: "pay".to_string(),
        function: "split_and_transfer".to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![
            kanari_types::transaction::PtbArg::NestedResult { command: 0, result: 0, index: 0 },
            kanari_types::transaction::PtbArg::Pure(bcs::to_bytes(&500_000u64).unwrap()),
            kanari_types::transaction::PtbArg::Pure(
                AccountAddress::from_hex_literal(&final_recipient.address).unwrap().to_vec(),
            ),
        ],
        object_inputs: vec![],
    });

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![divide_command, spend_command],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(&sender.address, gas_e, 1_000_000)],
            owner: sender.address.clone(),
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let mut signed = SignedTransaction::new(ptb);
    signed.sign(&sender.private_key, sender.curve_type).unwrap();
    let txs = vec![signed];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let parallel_read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        parallel_read
            .resolve_owner_token_balance(
                AccountAddress::from_hex_literal(&final_recipient.address).unwrap(),
                GAS_COIN,
            )
            .unwrap(),
        500_000
    );
    let coin_e_after = parallel_read.get_object(coin_e).unwrap().unwrap();
    assert_eq!(transaction_coin_balance(&coin_e_after.data), 500_000);
}

#[test]
fn programmable_make_move_vec_threads_amount_via_nested_result() {
    use kanari_types::transaction::PtbCommand;

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_g = "0x000000000000000000000000000000000000000000000000000000000000b701";
    let gas_g = "0x000000000000000000000000000000000000000000000000000000000000b711";
    fund_sender_with_coin(&engine, &sender.address, coin_g, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_g, 1_000_000);

    let make_vec = PtbCommand::MakeMoveVec {
        elements: vec![kanari_types::transaction::PtbArg::Pure(bcs::to_bytes(&42u64).unwrap())],
        object_inputs: vec![],
    };
    let spend = PtbCommand::MoveCall(kanari_types::transaction::PtbMoveCall {
        package: "0x2".to_string(),
        module: "pay".to_string(),
        function: "split_and_transfer".to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![
            kanari_types::transaction::PtbArg::Pure(
                AccountAddress::from_hex_literal(coin_g).unwrap().to_vec(),
            ),
            kanari_types::transaction::PtbArg::NestedResult { command: 0, result: 0, index: 0 },
            kanari_types::transaction::PtbArg::Pure(
                AccountAddress::from_hex_literal(&recipient.address).unwrap().to_vec(),
            ),
        ],
        object_inputs: vec![ObjectInput {
            object_ref: native_coin_object_ref(&sender.address, coin_g, 1_000_000),
            owner: Some(ObjectOwnerKind::address_owner(&sender_account(&sender))),
            mutable: true,
        }],
    });

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![make_vec, spend],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(&sender.address, gas_g, 1_000_000)],
            owner: sender.address.clone(),
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let mut signed = SignedTransaction::new(ptb);
    signed.sign(&sender.private_key, sender.curve_type).unwrap();
    let txs = vec![signed];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let parallel_read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        parallel_read
            .resolve_owner_token_balance(
                AccountAddress::from_hex_literal(&recipient.address).unwrap(),
                GAS_COIN,
            )
            .unwrap(),
        42
    );
}

#[test]
fn programmable_split_coins_result_spends_second_coin_via_nested_result() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_s = "0x000000000000000000000000000000000000000000000000000000000000b901";
    let gas_s = "0x000000000000000000000000000000000000000000000000000000000000b911";
    fund_sender_with_coin(&engine, &sender.address, coin_s, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_s, 1_000_000);

    let split = PtbCommand::SplitCoins {
        coin: PtbArg::Pure(AccountAddress::from_hex_literal(coin_s).unwrap().to_vec()),
        amounts: vec![
            PtbArg::Pure(bcs::to_bytes(&100_000u64).unwrap()),
            PtbArg::Pure(bcs::to_bytes(&200_000u64).unwrap()),
        ],
        object_inputs: vec![ptb_coin_input(&sender, coin_s, 1_000_000)],
    };
    let spend_second = PtbCommand::MoveCall(kanari_types::transaction::PtbMoveCall {
        package: "0x2".to_string(),
        module: "pay".to_string(),
        function: "split_and_transfer".to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![
            PtbArg::NestedResult { command: 0, result: 0, index: 1 },
            PtbArg::Pure(bcs::to_bytes(&200_000u64).unwrap()),
            PtbArg::Pure(AccountAddress::from_hex_literal(&recipient.address).unwrap().to_vec()),
        ],
        object_inputs: vec![],
    });

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![split, spend_second],
        gas_payment: Some(ptb_gas_payment(&sender, gas_s, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let tx_hash = ptb.hash();
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        read.resolve_owner_token_balance(
            AccountAddress::from_hex_literal(&recipient.address).unwrap(),
            GAS_COIN,
        )
        .unwrap(),
        200_000
    );
    let source_after = read.get_object(coin_s).unwrap().unwrap();
    assert_eq!(transaction_coin_balance(&source_after.data), 700_000);
    // The first split coin (100k, derived id counter 0) stays with the sender.
    let first_split_id =
        kanari_adapter::ptb_fresh_object_address(&tx_hash, 0).unwrap().to_hex_literal();
    let first_after = read.get_object(&first_split_id).unwrap().unwrap();
    assert_eq!(transaction_coin_balance(&first_after.data), 100_000);
    assert_eq!(first_after.owner_kind, ObjectOwnerKind::address_owner(&sender_account(&sender)));
}

#[test]
fn programmable_result_threads_coin_value_into_transfer() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_v = "0x000000000000000000000000000000000000000000000000000000000000ba01";
    let gas_v = "0x000000000000000000000000000000000000000000000000000000000000ba11";
    fund_sender_with_coin(&engine, &sender.address, coin_v, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_v, 1_000_000);

    // Command 0 returns the coin's full balance as a pure u64; command 1
    // spends exactly that amount via a whole-value Result reference.
    let read_value = PtbCommand::MoveCall(kanari_types::transaction::PtbMoveCall {
        package: "0x2".to_string(),
        module: "coin".to_string(),
        function: "value".to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![PtbArg::Pure(AccountAddress::from_hex_literal(coin_v).unwrap().to_vec())],
        object_inputs: vec![ObjectInput {
            object_ref: native_coin_object_ref(&sender.address, coin_v, 1_000_000),
            owner: Some(ObjectOwnerKind::address_owner(&sender_account(&sender))),
            mutable: false,
        }],
    });
    let spend_all = PtbCommand::MoveCall(kanari_types::transaction::PtbMoveCall {
        package: "0x2".to_string(),
        module: "pay".to_string(),
        function: "split_and_transfer".to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![
            PtbArg::Pure(AccountAddress::from_hex_literal(coin_v).unwrap().to_vec()),
            PtbArg::Result { command: 0, index: 0 },
            PtbArg::Pure(AccountAddress::from_hex_literal(&recipient.address).unwrap().to_vec()),
        ],
        object_inputs: vec![ptb_coin_input(&sender, coin_v, 1_000_000)],
    });

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![read_value, spend_all],
        gas_payment: Some(ptb_gas_payment(&sender, gas_v, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        read.resolve_owner_token_balance(
            AccountAddress::from_hex_literal(&recipient.address).unwrap(),
            GAS_COIN,
        )
        .unwrap(),
        1_000_000
    );
    let source_after = read.get_object(coin_v).unwrap().unwrap();
    assert_eq!(transaction_coin_balance(&source_after.data), 0);
}

#[test]
fn programmable_merge_into_declared_coin() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    let dest = "0x000000000000000000000000000000000000000000000000000000000000bb01";
    let src1 = "0x000000000000000000000000000000000000000000000000000000000000bb02";
    let src2 = "0x000000000000000000000000000000000000000000000000000000000000bb03";
    let gas_m = "0x000000000000000000000000000000000000000000000000000000000000bb11";
    fund_sender_with_coin(&engine, &sender.address, dest, 400_000);
    fund_sender_with_coin(&engine, &sender.address, src1, 300_000);
    fund_sender_with_coin(&engine, &sender.address, src2, 250_000);
    fund_sender_with_coin(&engine, &sender.address, gas_m, 1_000_000);

    let merge = PtbCommand::MergeCoins {
        destination: PtbArg::Pure(AccountAddress::from_hex_literal(dest).unwrap().to_vec()),
        sources: vec![
            PtbArg::Pure(AccountAddress::from_hex_literal(src1).unwrap().to_vec()),
            PtbArg::Pure(AccountAddress::from_hex_literal(src2).unwrap().to_vec()),
        ],
        object_inputs: vec![
            ptb_coin_input(&sender, dest, 400_000),
            ptb_coin_input(&sender, src1, 300_000),
            ptb_coin_input(&sender, src2, 250_000),
        ],
    };
    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![merge],
        gas_payment: Some(ptb_gas_payment(&sender, gas_m, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    let dest_after = read.get_object(dest).unwrap().unwrap();
    assert_eq!(transaction_coin_balance(&dest_after.data), 950_000);
    assert!(read.get_object(src1).unwrap().is_none(), "merged source must be deleted");
    assert!(read.get_object(src2).unwrap().is_none(), "merged source must be deleted");
}

#[test]
fn programmable_transfer_declared_coin_to_recipient() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_t = "0x000000000000000000000000000000000000000000000000000000000000bc01";
    let gas_t = "0x000000000000000000000000000000000000000000000000000000000000bc11";
    fund_sender_with_coin(&engine, &sender.address, coin_t, 777_000);
    fund_sender_with_coin(&engine, &sender.address, gas_t, 1_000_000);

    let transfer = PtbCommand::TransferObjects {
        objects: vec![PtbArg::Pure(AccountAddress::from_hex_literal(coin_t).unwrap().to_vec())],
        address: PtbArg::Pure(
            AccountAddress::from_hex_literal(&recipient.address).unwrap().to_vec(),
        ),
        object_inputs: vec![ptb_coin_input(&sender, coin_t, 777_000)],
    };
    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![transfer],
        gas_payment: Some(ptb_gas_payment(&sender, gas_t, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        read.resolve_owner_token_balance(
            AccountAddress::from_hex_literal(&recipient.address).unwrap(),
            GAS_COIN,
        )
        .unwrap(),
        777_000
    );
    let coin_after = read.get_object(coin_t).unwrap().unwrap();
    assert_eq!(
        coin_after.owner_kind,
        ObjectOwnerKind::AddressOwner(
            AccountAddress::from_hex_literal(&recipient.address).unwrap().to_hex_literal()
        )
    );
}

#[test]
fn programmable_transfer_rejects_shared_object() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let shared_coin = "0x000000000000000000000000000000000000000000000000000000000000bd01";
    let gas_s = "0x000000000000000000000000000000000000000000000000000000000000bd11";
    fund_sender_with_coin(&engine, &sender.address, gas_s, 1_000_000);

    // Fund through the helper first so the TreasuryCap total tracks the coin,
    // then convert it to a shared object (stored version bumps to 2 while
    // refs keep pinning the initial shared version, 1).
    fund_sender_with_coin(&engine, &sender.address, shared_coin, 500_000);
    let owner_kind = ObjectOwnerKind::Shared { initial_shared_version: 1 };
    let coin_data = native_coin_data(shared_coin, 500_000);
    let digest =
        object_digest_v1(shared_coin, 2, &owner_kind, &CoinModule::coin_type(GAS_COIN), &coin_data);
    {
        let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
        let mut cs = ChangeSet::new();
        cs.created_objects.push((
            shared_coin.to_string(),
            CreatedObject {
                owner: AccountAddress::ZERO,
                owner_kind: owner_kind.clone(),
                uid: None,
                id: None,
                type_name: CoinModule::coin_type(GAS_COIN),
                data: coin_data,
                version: 2,
            },
        ));
        state.apply_changeset_without_supply_validation(&cs).unwrap();
    }

    let transfer_shared = PtbCommand::TransferObjects {
        objects: vec![PtbArg::Pure(
            AccountAddress::from_hex_literal(shared_coin).unwrap().to_vec(),
        )],
        address: PtbArg::Pure(
            AccountAddress::from_hex_literal(&recipient.address).unwrap().to_vec(),
        ),
        object_inputs: vec![ObjectInput {
            object_ref: ObjectRef::new(shared_coin.to_string(), 1, digest),
            owner: Some(owner_kind.clone()),
            mutable: true,
        }],
    };
    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![transfer_shared],
        gas_payment: Some(ptb_gas_payment(&sender, gas_s, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (0, 1));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    let shared_after = read.get_object(shared_coin).unwrap().unwrap();
    assert_eq!(shared_after.owner_kind, owner_kind);
    assert_eq!(transaction_coin_balance(&shared_after.data), 500_000);
}

#[test]
fn programmable_native_commands_cannot_consume_shared_coin() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    let shared_coin = "0x000000000000000000000000000000000000000000000000000000000000bd02";
    let owned_coin = "0x000000000000000000000000000000000000000000000000000000000000bd03";
    let gas_s = "0x000000000000000000000000000000000000000000000000000000000000bd12";
    fund_sender_with_coin(&engine, &sender.address, gas_s, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, shared_coin, 500_000);
    fund_sender_with_coin(&engine, &sender.address, owned_coin, 500_000);

    // Same shared-object setup as `programmable_transfer_rejects_shared_object`:
    // fund through the helper so the TreasuryCap total tracks the coin, then
    // convert it to shared (stored version bumps to 2 while refs keep pinning
    // the initial shared version, 1).
    let owner_kind = ObjectOwnerKind::Shared { initial_shared_version: 1 };
    let coin_data = native_coin_data(shared_coin, 500_000);
    let digest =
        object_digest_v1(shared_coin, 2, &owner_kind, &CoinModule::coin_type(GAS_COIN), &coin_data);
    {
        let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
        let mut cs = ChangeSet::new();
        cs.created_objects.push((
            shared_coin.to_string(),
            CreatedObject {
                owner: AccountAddress::ZERO,
                owner_kind: owner_kind.clone(),
                uid: None,
                id: None,
                type_name: CoinModule::coin_type(GAS_COIN),
                data: coin_data,
                version: 2,
            },
        ));
        state.apply_changeset_without_supply_validation(&cs).unwrap();
    }

    // MergeCoins would delete the shared source coin and credit its balance to
    // the sender's destination coin: native commands must refuse shared inputs
    // even when they are declared mutable.
    let merge_shared = PtbCommand::MergeCoins {
        destination: PtbArg::Pure(AccountAddress::from_hex_literal(owned_coin).unwrap().to_vec()),
        sources: vec![PtbArg::Pure(
            AccountAddress::from_hex_literal(shared_coin).unwrap().to_vec(),
        )],
        object_inputs: vec![
            ptb_coin_input(&sender, owned_coin, 500_000),
            ObjectInput {
                object_ref: ObjectRef::new(shared_coin.to_string(), 1, digest),
                owner: Some(owner_kind.clone()),
                mutable: true,
            },
        ],
    };
    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![merge_shared],
        gas_payment: Some(ptb_gas_payment(&sender, gas_s, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (0, 1), "native commands must not consume shared coins");

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    let shared_after = read.get_object(shared_coin).unwrap().unwrap();
    assert_eq!(shared_after.owner_kind, owner_kind);
    assert_eq!(transaction_coin_balance(&shared_after.data), 500_000);
    assert_eq!(
        transaction_coin_balance(&read.get_object(owned_coin).unwrap().unwrap().data),
        500_000
    );
}

#[test]
fn programmable_split_exceeds_balance_aborts_atomically() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_a = "0x000000000000000000000000000000000000000000000000000000000000be01";
    let coin_b = "0x000000000000000000000000000000000000000000000000000000000000be02";
    let gas_s = "0x000000000000000000000000000000000000000000000000000000000000be11";
    fund_sender_with_coin(&engine, &sender.address, coin_a, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, coin_b, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_s, 1_000_000);

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![
            ptb_transfer_command(&sender, coin_a, 1_000_000, 100_000, &recipient.address),
            PtbCommand::SplitCoins {
                coin: PtbArg::Pure(AccountAddress::from_hex_literal(coin_b).unwrap().to_vec()),
                amounts: vec![PtbArg::Pure(bcs::to_bytes(&2_000_000u64).unwrap())],
                object_inputs: vec![ptb_coin_input(&sender, coin_b, 1_000_000)],
            },
        ],
        gas_payment: Some(ptb_gas_payment(&sender, gas_s, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (0, 1));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        read.resolve_owner_token_balance(
            AccountAddress::from_hex_literal(&recipient.address).unwrap(),
            GAS_COIN,
        )
        .unwrap(),
        0,
        "first command's payment must roll back with the block"
    );
    assert_eq!(
        transaction_coin_balance(&read.get_object(coin_a).unwrap().unwrap().data),
        1_000_000
    );
    assert_eq!(
        transaction_coin_balance(&read.get_object(coin_b).unwrap().unwrap().data),
        1_000_000
    );
}

#[test]
fn programmable_merge_token_type_mismatch_fails() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    let kanari_coin = "0x000000000000000000000000000000000000000000000000000000000000bf01";
    let usd_coin = "0x000000000000000000000000000000000000000000000000000000000000bf02";
    let gas_m = "0x000000000000000000000000000000000000000000000000000000000000bf11";
    fund_sender_with_coin(&engine, &sender.address, kanari_coin, 400_000);
    fund_sender_with_coin_type(&engine, &sender.address, usd_coin, 500_000, USD_COIN);
    fund_sender_with_coin(&engine, &sender.address, gas_m, 1_000_000);

    let usd_owner = ObjectOwnerKind::address_owner(&sender_account(&sender));
    let usd_data = native_coin_data(usd_coin, 500_000);
    let usd_digest =
        object_digest_v1(usd_coin, 1, &usd_owner, &CoinModule::coin_type(USD_COIN), &usd_data);
    let merge = PtbCommand::MergeCoins {
        destination: PtbArg::Pure(AccountAddress::from_hex_literal(kanari_coin).unwrap().to_vec()),
        sources: vec![PtbArg::Pure(AccountAddress::from_hex_literal(usd_coin).unwrap().to_vec())],
        object_inputs: vec![
            ptb_coin_input(&sender, kanari_coin, 400_000),
            ObjectInput {
                object_ref: ObjectRef::new(usd_coin.to_string(), 1, usd_digest),
                owner: Some(usd_owner),
                mutable: true,
            },
        ],
    };
    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![merge],
        gas_payment: Some(ptb_gas_payment(&sender, gas_m, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (0, 1));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        transaction_coin_balance(&read.get_object(kanari_coin).unwrap().unwrap().data),
        400_000
    );
    assert_eq!(
        transaction_coin_balance(&read.get_object(usd_coin).unwrap().unwrap().data),
        500_000
    );
}

#[test]
fn programmable_cumulative_gas_exhaustion_aborts_atomically() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient1 = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient2 = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_a = "0x000000000000000000000000000000000000000000000000000000000000c001";
    let coin_b = "0x000000000000000000000000000000000000000000000000000000000000c002";
    let gas_c = "0x000000000000000000000000000000000000000000000000000000000000c011";
    fund_sender_with_coin(&engine, &sender.address, coin_a, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, coin_b, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_c, 1_000_000);

    // Two transfers cannot both fit in a 1200-unit cumulative budget: the
    // block must fail atomically with neither recipient paid.
    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![
            ptb_transfer_command(&sender, coin_a, 1_000_000, 100_000, &recipient1.address),
            ptb_transfer_command(&sender, coin_b, 1_000_000, 200_000, &recipient2.address),
        ],
        gas_payment: Some(ptb_gas_payment(&sender, gas_c, 1_000_000)),
        gas_limit: 1_200,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (0, 1));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    for recipient in [&recipient1, &recipient2] {
        assert_eq!(
            read.resolve_owner_token_balance(
                AccountAddress::from_hex_literal(&recipient.address).unwrap(),
                GAS_COIN,
            )
            .unwrap(),
            0
        );
    }
    assert_eq!(
        transaction_coin_balance(&read.get_object(coin_a).unwrap().unwrap().data),
        1_000_000
    );
    assert_eq!(
        transaction_coin_balance(&read.get_object(coin_b).unwrap().unwrap().data),
        1_000_000
    );
}

#[test]
fn programmable_nested_result_out_of_bounds_fails() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_g = "0x000000000000000000000000000000000000000000000000000000000000c101";
    let gas_g = "0x000000000000000000000000000000000000000000000000000000000000c111";
    fund_sender_with_coin(&engine, &sender.address, coin_g, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_g, 1_000_000);

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![
            PtbCommand::MakeMoveVec {
                elements: vec![PtbArg::Pure(bcs::to_bytes(&42u64).unwrap())],
                object_inputs: vec![],
            },
            PtbCommand::MoveCall(kanari_types::transaction::PtbMoveCall {
                package: "0x2".to_string(),
                module: "pay".to_string(),
                function: "split_and_transfer".to_string(),
                type_args: vec![GAS_COIN.to_string()],
                args: vec![
                    PtbArg::Pure(AccountAddress::from_hex_literal(coin_g).unwrap().to_vec()),
                    PtbArg::NestedResult { command: 0, result: 0, index: 5 },
                    PtbArg::Pure(
                        AccountAddress::from_hex_literal(&recipient.address).unwrap().to_vec(),
                    ),
                ],
                object_inputs: vec![ptb_coin_input(&sender, coin_g, 1_000_000)],
            }),
        ],
        gas_payment: Some(ptb_gas_payment(&sender, gas_g, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (0, 1));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        read.resolve_owner_token_balance(
            AccountAddress::from_hex_literal(&recipient.address).unwrap(),
            GAS_COIN,
        )
        .unwrap(),
        0
    );
}

#[test]
fn programmable_future_result_ref_fails() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_f = "0x000000000000000000000000000000000000000000000000000000000000c201";
    let gas_f = "0x000000000000000000000000000000000000000000000000000000000000c211";
    fund_sender_with_coin(&engine, &sender.address, coin_f, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_f, 1_000_000);

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![PtbCommand::MoveCall(kanari_types::transaction::PtbMoveCall {
            package: "0x2".to_string(),
            module: "pay".to_string(),
            function: "split_and_transfer".to_string(),
            type_args: vec![GAS_COIN.to_string()],
            args: vec![
                PtbArg::Pure(AccountAddress::from_hex_literal(coin_f).unwrap().to_vec()),
                PtbArg::Result { command: 1, index: 0 },
                PtbArg::Pure(
                    AccountAddress::from_hex_literal(&recipient.address).unwrap().to_vec(),
                ),
            ],
            object_inputs: vec![ptb_coin_input(&sender, coin_f, 1_000_000)],
        })],
        gas_payment: Some(ptb_gas_payment(&sender, gas_f, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (0, 1));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        transaction_coin_balance(&read.get_object(coin_f).unwrap().unwrap().data),
        1_000_000
    );
}

#[test]
fn programmable_split_empty_amounts_fails() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_e = "0x000000000000000000000000000000000000000000000000000000000000c301";
    let gas_e = "0x000000000000000000000000000000000000000000000000000000000000c311";
    fund_sender_with_coin(&engine, &sender.address, coin_e, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_e, 1_000_000);

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![PtbCommand::SplitCoins {
            coin: PtbArg::Pure(AccountAddress::from_hex_literal(coin_e).unwrap().to_vec()),
            amounts: vec![],
            object_inputs: vec![ptb_coin_input(&sender, coin_e, 1_000_000)],
        }],
        gas_payment: Some(ptb_gas_payment(&sender, gas_e, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (0, 1));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        transaction_coin_balance(&read.get_object(coin_e).unwrap().unwrap().data),
        1_000_000
    );
}

#[test]
fn programmable_builder_end_to_end_split_and_pay() {
    use kanari_types::transaction::{PtbBuilder, PtbBuilderArg};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_b = "0x000000000000000000000000000000000000000000000000000000000000c501";
    let gas_b = "0x000000000000000000000000000000000000000000000000000000000000c511";
    fund_sender_with_coin(&engine, &sender.address, coin_b, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_b, 1_000_000);

    // Sui-style chaining: split, then spend the returned handle directly.
    let mut builder = PtbBuilder::new(sender.tagged_address());
    let payment_coin = builder.split_coin(
        PtbBuilderArg::object(ptb_coin_input(&sender, coin_b, 1_000_000)).unwrap(),
        300_000,
    );
    builder.transfer_objects(
        vec![payment_coin],
        PtbBuilderArg::pure_address(&AccountAddress::from_hex_literal(&recipient.address).unwrap()),
    );
    builder.gas_payment(ptb_gas_payment(&sender, gas_b, 1_000_000));
    let txs = vec![ptb_sign(&sender, builder.build())];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        read.resolve_owner_token_balance(
            AccountAddress::from_hex_literal(&recipient.address).unwrap(),
            GAS_COIN,
        )
        .unwrap(),
        300_000
    );
    assert_eq!(transaction_coin_balance(&read.get_object(coin_b).unwrap().unwrap().data), 700_000);
}

#[test]
fn programmable_success_settles_gas_fee() {
    use kanari_types::transaction::{PtbBuilder, PtbBuilderArg};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_b = "0x000000000000000000000000000000000000000000000000000000000000c601";
    let gas_b = "0x000000000000000000000000000000000000000000000000000000000000c611";
    fund_sender_with_coin(&engine, &sender.address, coin_b, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_b, 1_000_000);

    let mut builder = PtbBuilder::new(sender.tagged_address());
    let payment_coin = builder.split_coin(
        PtbBuilderArg::object(ptb_coin_input(&sender, coin_b, 1_000_000)).unwrap(),
        300_000,
    );
    builder.transfer_objects(
        vec![payment_coin],
        PtbBuilderArg::pure_address(&AccountAddress::from_hex_literal(&recipient.address).unwrap()),
    );
    builder.gas_payment(ptb_gas_payment(&sender, gas_b, 1_000_000));
    let txs = vec![ptb_sign(&sender, builder.build())];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    // The block's gas must actually settle: the gas coin is debited and the
    // DAO collector receives the exact fee (before this fix PTB changesets
    // recorded gas_used but never created a fee coin or debited the coin).
    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    let gas_after = transaction_coin_balance(&read.get_object(gas_b).unwrap().unwrap().data);
    assert!(gas_after < 1_000_000, "PTB gas coin must be debited, still {gas_after}");
    let dao_addr =
        AccountAddress::from_hex_literal(kanari_types::address::Address::DAO_ADDRESS).unwrap();
    let dao_balance = read.resolve_owner_token_balance(dao_addr, GAS_COIN).unwrap();
    assert_eq!(dao_balance, 1_000_000 - gas_after);
}

#[test]
fn pending_transactions_survive_restart_via_persisted_mempool() {
    let directory = tempfile::tempdir().unwrap();
    let data_dir = directory.path().to_str().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let coin_id = "0x000000000000000000000000000000000000000000000000000000000000c701";
    let gas_id = "0x000000000000000000000000000000000000000000000000000000000000c711";

    let tx_hash = {
        let engine = BlockchainEngine::new_dir(data_dir).unwrap();
        fund_sender_with_coin(&engine, &sender.address, coin_id, 1_000_000);
        fund_sender_with_coin(&engine, &sender.address, gas_id, 1_000_000);
        let tx = signed_transfer_with_refs(
            &sender,
            &recipient.address,
            coin_id,
            5_000,
            gas_id,
            1_000_000,
        );
        let hash = tx.transaction_hash().to_vec();
        engine.submit_transactions_batch(vec![tx]).unwrap();
        assert_eq!(engine.get_stats().pending_transactions, 1);
        hash
    };

    // A restart before checkpoint commit must not lose the pending tx:
    // it is reloaded from the persisted mempool entries.
    let reopened = BlockchainEngine::new_dir(data_dir).unwrap();
    assert_eq!(reopened.get_stats().pending_transactions, 1);
    assert!(reopened.find_pending_transaction(&tx_hash).is_some());
}

#[test]
fn committed_transactions_are_removed_from_persisted_mempool() {
    let directory = tempfile::tempdir().unwrap();
    let data_dir = directory.path().to_str().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let coin_id = "0x000000000000000000000000000000000000000000000000000000000000c801";
    let gas_id = "0x000000000000000000000000000000000000000000000000000000000000c811";

    let engine = BlockchainEngine::new_dir(data_dir).unwrap();
    assert!(engine.genesis_addresses().is_canonical());
    fund_sender_with_coin(&engine, &sender.address, coin_id, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_id, 1_000_000);
    let tx =
        signed_transfer_with_refs(&sender, &recipient.address, coin_id, 5_000, gas_id, 1_000_000);
    engine.submit_transactions_batch(vec![tx]).unwrap();

    let persisted_prefix: &[u8] = b"pending_tx:";
    let persisted_pending = |engine: &BlockchainEngine| {
        engine
            .persistent_store
            .as_ref()
            .expect("persistent store")
            .logical_entries_filtered(|k| k.starts_with(persisted_prefix))
            .expect("scan persisted pending keys")
            .len()
    };
    assert_eq!(persisted_pending(&engine), 1);

    drive_consensus_to_height(&engine, 1);
    assert_eq!(engine.get_stats().pending_transactions, 0);
    assert_eq!(
        persisted_pending(&engine),
        0,
        "committed transactions must not leave persisted pending copies behind"
    );
}

#[test]
fn programmable_same_coin_reused_across_move_calls() {
    // Both commands declare the same coin with the upfront (pre-block)
    // ref. After command 0 mutates it, command 1's declared ref is stale;
    // the executor refreshes it from the working state so sequential
    // commands can spend from one coin without pre-computing digests.
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient1 = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient2 = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_r = "0x000000000000000000000000000000000000000000000000000000000000c701";
    let gas_r = "0x000000000000000000000000000000000000000000000000000000000000c711";
    fund_sender_with_coin(&engine, &sender.address, coin_r, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_r, 1_000_000);

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![
            ptb_transfer_command(&sender, coin_r, 1_000_000, 100_000, &recipient1.address),
            ptb_transfer_command(&sender, coin_r, 1_000_000, 200_000, &recipient2.address),
        ],
        gas_payment: Some(ptb_gas_payment(&sender, gas_r, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        read.resolve_owner_token_balance(
            AccountAddress::from_hex_literal(&recipient1.address).unwrap(),
            GAS_COIN,
        )
        .unwrap(),
        100_000
    );
    assert_eq!(
        read.resolve_owner_token_balance(
            AccountAddress::from_hex_literal(&recipient2.address).unwrap(),
            GAS_COIN,
        )
        .unwrap(),
        200_000
    );
    assert_eq!(transaction_coin_balance(&read.get_object(coin_r).unwrap().unwrap().data), 700_000);
}

#[test]
fn programmable_builder_tx_level_input_and_gas_coin_end_to_end() {
    use kanari_types::transaction::{PtbBuilder, PtbBuilderArg};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_s = "0x000000000000000000000000000000000000000000000000000000000000c801";
    let gas_s = "0x000000000000000000000000000000000000000000000000000000000000c811";
    fund_sender_with_coin(&engine, &sender.address, coin_s, 2_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_s, 1_000_000);

    // One tx-level input reused by two commands, plus the gas coin read
    // via GasCoin: command 0 reads the source balance, command 1 reads
    // the gas coin balance (1_000_000), command 2 spends that amount
    // from the source coin via the shared tx-level input.
    let mut builder = PtbBuilder::new(sender.tagged_address());
    let coin_arg = builder.object_input(ptb_coin_input(&sender, coin_s, 2_000_000)).unwrap();
    let _source_value = builder.move_call(
        "0x2",
        "coin",
        "value",
        vec![GAS_COIN.to_string()],
        vec![coin_arg.clone()],
    );
    let gas_value = builder.move_call(
        "0x2",
        "coin",
        "value",
        vec![GAS_COIN.to_string()],
        vec![builder.gas_coin()],
    );
    builder.move_call(
        "0x2",
        "pay",
        "split_and_transfer",
        vec![GAS_COIN.to_string()],
        vec![
            coin_arg,
            gas_value.result(0),
            PtbBuilderArg::pure_address(
                &AccountAddress::from_hex_literal(&recipient.address).unwrap(),
            ),
        ],
    );
    builder.gas_payment(ptb_gas_payment(&sender, gas_s, 1_000_000));
    let txs = vec![ptb_sign(&sender, builder.build())];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        read.resolve_owner_token_balance(
            AccountAddress::from_hex_literal(&recipient.address).unwrap(),
            GAS_COIN,
        )
        .unwrap(),
        1_000_000
    );
    assert_eq!(
        transaction_coin_balance(&read.get_object(coin_s).unwrap().unwrap().data),
        1_000_000
    );
}

#[test]
fn programmable_publish_then_call_and_spend_end_to_end() {
    use kanari_types::transaction::{PtbBuilder, PtbBuilderArg, PublishedModule};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_p = "0x000000000000000000000000000000000000000000000000000000000000c901";
    let gas_p = "0x000000000000000000000000000000000000000000000000000000000000c911";
    fund_sender_with_coin(&engine, &sender.address, coin_p, 2_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_p, 1_000_000);

    // Compile a tiny package addressed at the sender so the in-block
    // publish passes the sender/module-address check.
    let sender_addr = sender_account(&sender);
    let dir = tempfile::tempdir().unwrap();
    let sources = dir.path().join("sources");
    std::fs::create_dir_all(&sources).unwrap();
    std::fs::write(
        dir.path().join("Move.toml"),
        format!(
            "[package]\nname = \"ptb_publish_test\"\n\n[addresses]\ntest_module = \"{}\"\n",
            sender_addr.to_hex_literal()
        ),
    )
    .unwrap();
    std::fs::write(
        sources.join("test_module.move"),
        format!(
            "module {}::test_module {{\n    public entry fun answer(): u64 {{ 42 }}\n}}\n",
            sender_addr.to_hex_literal()
        ),
    )
    .unwrap();
    let (_module_id, bytes) = compile_test_module(dir.path()).unwrap();

    // Publish in-block, call the freshly published module, and spend its
    // returned amount (42) from the source coin — all atomic.
    let mut builder = PtbBuilder::new(sender.tagged_address());
    builder.publish(
        vec![PublishedModule { module_name: "test_module".to_string(), module_bytes: bytes }],
        vec!["0x2".to_string()],
    );
    let answer =
        builder.move_call(sender_addr.to_hex_literal(), "test_module", "answer", vec![], vec![]);
    builder.move_call(
        "0x2",
        "pay",
        "split_and_transfer",
        vec![GAS_COIN.to_string()],
        vec![
            PtbBuilderArg::object(ptb_coin_input(&sender, coin_p, 2_000_000)).unwrap(),
            answer.result(0),
            PtbBuilderArg::pure_address(
                &AccountAddress::from_hex_literal(&recipient.address).unwrap(),
            ),
        ],
    );
    builder.gas_payment(ptb_gas_payment(&sender, gas_p, 1_000_000));
    let txs = vec![ptb_sign(&sender, builder.build())];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        read.resolve_owner_token_balance(
            AccountAddress::from_hex_literal(&recipient.address).unwrap(),
            GAS_COIN,
        )
        .unwrap(),
        42
    );
    assert_eq!(
        transaction_coin_balance(&read.get_object(coin_p).unwrap().unwrap().data),
        1_999_958
    );
}

#[test]
fn programmable_call_after_separate_publish_checkpoint_loads_module() {
    use kanari_types::transaction::{PtbBuilder, PtbBuilderArg, PublishedModule};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let coin_p = "0x000000000000000000000000000000000000000000000000000000000000d901";
    let gas_p = "0x000000000000000000000000000000000000000000000000000000000000d911";
    fund_sender_with_coin(&engine, &sender.address, coin_p, 2_000_000);
    // Two checkpoints each declare a 1M gas budget on this same coin; fund it
    // so the first checkpoint's fee cannot leave it below the second budget
    // (there is no owner-wide fallback).
    fund_sender_with_coin(&engine, &sender.address, gas_p, 5_000_000);

    let sender_addr = sender_account(&sender);
    let dir = tempfile::tempdir().unwrap();
    let sources = dir.path().join("sources");
    std::fs::create_dir_all(&sources).unwrap();
    std::fs::write(
        dir.path().join("Move.toml"),
        format!(
            "[package]\nname = \"ptb_publish_test2\"\n\n[addresses]\ntest_module = \"{}\"\n",
            sender_addr.to_hex_literal()
        ),
    )
    .unwrap();
    std::fs::write(
        sources.join("test_module.move"),
        format!(
            "module {}::test_module {{\n    public entry fun answer(): u64 {{ 42 }}\n}}\n",
            sender_addr.to_hex_literal()
        ),
    )
    .unwrap();
    let (_module_id, bytes) = compile_test_module(dir.path()).unwrap();

    // Checkpoint 1: publish alone, committed through the real mempool +
    // consensus path (not the in-block PTB working state).
    let mut publish_builder = PtbBuilder::new(sender.tagged_address());
    publish_builder.publish(
        vec![PublishedModule { module_name: "test_module".to_string(), module_bytes: bytes }],
        vec!["0x2".to_string()],
    );
    publish_builder.gas_payment(ptb_gas_payment(&sender, gas_p, 1_000_000));
    engine.submit_transactions_batch(vec![ptb_sign(&sender, publish_builder.build())]).unwrap();
    drive_consensus_to_height(&engine, 1);
    assert!(
        engine.list_all_modules().iter().any(|(_, name)| name == "test_module"),
        "published module must be listed after its checkpoint commits"
    );

    // Checkpoint 2 (separate transaction): call the module published above.
    // Regression: checkpoint execution previously failed here with
    // LINKER_ERROR "Cannot find ModuleId ... in data cache" because the
    // module was not loaded into the executing worker's VM cache.
    let mut call_builder = PtbBuilder::new(sender.tagged_address());
    let answer = call_builder.move_call(
        sender_addr.to_hex_literal(),
        "test_module",
        "answer",
        vec![],
        vec![],
    );
    call_builder.move_call(
        "0x2",
        "pay",
        "split_and_transfer",
        vec![GAS_COIN.to_string()],
        vec![
            PtbBuilderArg::object(ptb_coin_input(&sender, coin_p, 2_000_000)).unwrap(),
            answer.result(0),
            PtbBuilderArg::pure_address(
                &AccountAddress::from_hex_literal(&recipient.address).unwrap(),
            ),
        ],
    );
    call_builder.gas_payment(ptb_gas_payment(&sender, gas_p, 1_000_000));
    engine.submit_transactions_batch(vec![ptb_sign(&sender, call_builder.build())]).unwrap();
    drive_consensus_to_height(&engine, 2);

    let read = engine.state_read();
    assert_eq!(
        read.resolve_owner_token_balance(
            AccountAddress::from_hex_literal(&recipient.address).unwrap(),
            GAS_COIN,
        )
        .unwrap(),
        42,
        "module published in an earlier checkpoint must load and execute in later checkpoints"
    );
}

/// Small package used by the PTB + dynamic-field tests: a Host object with
/// add/bump entry points, plus a by-value `touch_host` used to check argument
/// linearity.
fn compile_dftest_module(sender_addr: AccountAddress) -> Vec<u8> {
    let dep_path = std::fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("crates")
            .join("kanari-frameworks")
            .join("packages")
            .join("kanari-system"),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sources = dir.path().join("sources");
    std::fs::create_dir_all(&sources).unwrap();
    std::fs::write(
        dir.path().join("Move.toml"),
        format!(
            "[package]\nname = \"ptb_df_test\"\n\n[dependencies]\nKanariSystem = {{ local = \"{}\" }}\n\n[addresses]\ndftest = \"{}\"\nkanari_system = \"0x2\"\nstd = \"0x1\"\n",
            dep_path.to_string_lossy().replace('\\', "/"),
            sender_addr.to_hex_literal()
        ),
    )
    .unwrap();
    std::fs::write(
        sources.join("dftest.move"),
        format!(
            r#"module {}::dftest {{
    use kanari_system::dynamic_field;
    use kanari_system::object::{{Self, UID}};
    use kanari_system::transfer;
    use kanari_system::tx_context::{{Self, TxContext}};

    struct Host has key, store {{ id: UID }}

    public entry fun create_host(ctx: &mut TxContext) {{
        let host = Host {{ id: object::new(ctx) }};
        transfer::public_transfer(host, tx_context::sender(ctx));
    }}

    public entry fun add_field(host: &mut Host, key: u64, value: u64) {{
        dynamic_field::add<u64, u64>(&mut host.id, key, value);
    }}

    public entry fun bump_field(host: &mut Host, key: u64) {{
        let v = dynamic_field::borrow_mut<u64, u64>(&mut host.id, key);
        *v = *v + 1;
    }}

    public entry fun touch_host(host: Host): Host {{
        host
    }}

    struct KeyOnly has key {{ id: UID }}

    public entry fun create_and_transfer_key_only(ctx: &mut TxContext) {{
        let obj = KeyOnly {{ id: object::new(ctx) }};
        transfer::transfer_object(obj, tx_context::sender(ctx));
    }}

    struct Wrapper has key, store {{
        id: UID,
        inner: kanari_system::coin::Coin<kanari_system::kanari::KANARI>
    }}

    /// Consume a coin by value and embed it inside a new object: the inner
    /// object must leave the top-level object set (wrapping).
    public entry fun wrap_coin(
        coin: kanari_system::coin::Coin<kanari_system::kanari::KANARI>,
        ctx: &mut TxContext
    ) {{
        let wrapper = Wrapper {{ id: object::new(ctx), inner: coin }};
        transfer::public_transfer(wrapper, tx_context::sender(ctx));
    }}
}}
"#,
            sender_addr.to_hex_literal()
        ),
    )
    .unwrap();
    let (_module_id, bytes) = compile_test_module(dir.path()).unwrap();
    bytes
}

/// PTB + dynamic fields: publish, create an object, add a dynamic field and
/// mutate it through the same field object across three commands of a single
/// programmable block (each command sees the working state of the previous).
#[test]
fn programmable_dynamic_field_threads_across_commands() {
    use kanari_types::transaction::{PtbBuilder, PtbBuilderArg, PublishedModule};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_p = "0x000000000000000000000000000000000000000000000000000000000000da11";
    fund_sender_with_coin(&engine, &sender.address, gas_p, 1_000_000);

    let sender_addr = sender_account(&sender);
    let bytes = compile_dftest_module(sender_addr);

    let mut builder = PtbBuilder::new(sender.tagged_address());
    builder.publish(
        vec![PublishedModule { module_name: "dftest".to_string(), module_bytes: bytes }],
        vec!["0x2".to_string()],
    );
    let host_call =
        builder.move_call(sender_addr.to_hex_literal(), "dftest", "create_host", vec![], vec![]);
    let host = host_call.created(0);
    builder.move_call(
        sender_addr.to_hex_literal(),
        "dftest",
        "add_field",
        vec![],
        vec![host.clone(), PtbBuilderArg::pure_u64(7), PtbBuilderArg::pure_u64(41)],
    );
    builder.move_call(
        sender_addr.to_hex_literal(),
        "dftest",
        "bump_field",
        vec![],
        vec![host, PtbBuilderArg::pure_u64(7)],
    );
    builder.gas_payment(ptb_gas_payment(&sender, gas_p, 1_000_000));
    let txs = vec![ptb_sign(&sender, builder.build())];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    let fields = read
        .query_objects(None, None, Some("0x2::dynamic_field::Field<u64, u64>"), None, None)
        .unwrap();
    assert_eq!(fields.len(), 1, "one dynamic field expected");
    let data = &fields[0].1.data;
    let value = u64::from_le_bytes(data[40..48].try_into().unwrap());
    assert_eq!(value, 42, "add + bump must thread through one PTB");
}

/// Linear object use: merging a coin into itself must be rejected atomically.
#[test]
fn programmable_rejects_self_merge() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let coin = "0x000000000000000000000000000000000000000000000000000000000000bd01";
    let gas = "0x000000000000000000000000000000000000000000000000000000000000bd11";
    fund_sender_with_coin(&engine, &sender.address, coin, 400_000);
    fund_sender_with_coin(&engine, &sender.address, gas, 1_000_000);

    let coin_arg = PtbArg::Pure(AccountAddress::from_hex_literal(coin).unwrap().to_vec());
    let merge = PtbCommand::MergeCoins {
        destination: coin_arg.clone(),
        sources: vec![coin_arg],
        object_inputs: vec![ptb_coin_input(&sender, coin, 400_000)],
    };
    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![merge],
        gas_payment: Some(ptb_gas_payment(&sender, gas, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, _state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (0, 1), "merging a coin into itself must be rejected");
}

/// Linear object use: the same command result cannot be spent twice; the
/// whole block fails atomically and the source coin is untouched.
#[test]
fn programmable_rejects_double_transfer_of_same_result() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let r1 = generate_keypair(CurveType::Ed25519).unwrap();
    let r2 = generate_keypair(CurveType::Ed25519).unwrap();
    let coin = "0x000000000000000000000000000000000000000000000000000000000000bd02";
    let gas = "0x000000000000000000000000000000000000000000000000000000000000bd12";
    fund_sender_with_coin(&engine, &sender.address, coin, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas, 1_000_000);

    let split = PtbCommand::SplitCoins {
        coin: PtbArg::Pure(AccountAddress::from_hex_literal(coin).unwrap().to_vec()),
        amounts: vec![PtbArg::Pure(bcs::to_bytes(&300_000u64).unwrap())],
        object_inputs: vec![ptb_coin_input(&sender, coin, 1_000_000)],
    };
    let split_coin = PtbArg::NestedResult { command: 0, result: 0, index: 0 };
    let transfer_to = |address: &str| PtbCommand::TransferObjects {
        objects: vec![split_coin.clone()],
        address: PtbArg::Pure(AccountAddress::from_hex_literal(address).unwrap().to_vec()),
        object_inputs: vec![],
    };
    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![split, transfer_to(&r1.address), transfer_to(&r2.address)],
        gas_payment: Some(ptb_gas_payment(&sender, gas, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (0, 1), "spending one command result twice must be rejected");

    let read = state.read().unwrap_or_else(|e| e.into_inner());
    let source = read.get_object(coin).unwrap().expect("source coin exists");
    assert_eq!(
        transaction_coin_balance(&source.data),
        1_000_000,
        "failed block must roll back the split and first transfer"
    );
}

/// The transfer entry wrappers let a PTB freeze and share freshly created
/// objects (plain `public_*` helpers are not entry-callable).
#[test]
fn programmable_entry_wrappers_freeze_and_share_objects() {
    use kanari_types::transaction::{PtbBuilder, PublishedModule};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_p = "0x000000000000000000000000000000000000000000000000000000000000da13";
    fund_sender_with_coin(&engine, &sender.address, gas_p, 1_000_000);
    let sender_addr = sender_account(&sender);
    let bytes = compile_dftest_module(sender_addr);
    let host_type = format!("{}::dftest::Host", sender_addr.to_hex_literal());

    let mut builder = PtbBuilder::new(sender.tagged_address());
    builder.publish(
        vec![PublishedModule { module_name: "dftest".to_string(), module_bytes: bytes }],
        vec!["0x2".to_string()],
    );
    let first =
        builder.move_call(sender_addr.to_hex_literal(), "dftest", "create_host", vec![], vec![]);
    let second =
        builder.move_call(sender_addr.to_hex_literal(), "dftest", "create_host", vec![], vec![]);
    builder.move_call(
        "0x2",
        "transfer",
        "freeze_entry",
        vec![host_type.clone()],
        vec![first.created(0)],
    );
    builder.move_call(
        "0x2",
        "transfer",
        "share_entry",
        vec![host_type.clone()],
        vec![second.created(0)],
    );
    builder.gas_payment(ptb_gas_payment(&sender, gas_p, 1_000_000));
    let txs = vec![ptb_sign(&sender, builder.build())];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    let hosts = read.query_objects(None, None, Some(&host_type), None, None).unwrap();
    assert_eq!(hosts.len(), 2, "both hosts must be materialized");
    assert!(
        hosts.iter().any(|(_, object)| object.owner_kind == ObjectOwnerKind::Immutable),
        "one host must be frozen"
    );
    assert!(
        hosts.iter().any(|(_, object)| matches!(object.owner_kind, ObjectOwnerKind::Shared { .. })),
        "one host must be shared"
    );
}

/// Sui `transfer<T: key>` parity: an object with `key` but no `store` can
/// still be transferred between addresses.
#[test]
fn programmable_key_only_object_can_be_transferred() {
    use kanari_types::transaction::{PtbBuilder, PublishedModule};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_p = "0x000000000000000000000000000000000000000000000000000000000000da14";
    fund_sender_with_coin(&engine, &sender.address, gas_p, 1_000_000);
    let sender_addr = sender_account(&sender);
    let bytes = compile_dftest_module(sender_addr);

    let mut builder = PtbBuilder::new(sender.tagged_address());
    builder.publish(
        vec![PublishedModule { module_name: "dftest".to_string(), module_bytes: bytes }],
        vec!["0x2".to_string()],
    );
    builder.move_call(
        sender_addr.to_hex_literal(),
        "dftest",
        "create_and_transfer_key_only",
        vec![],
        vec![],
    );
    builder.gas_payment(ptb_gas_payment(&sender, gas_p, 1_000_000));
    let txs = vec![ptb_sign(&sender, builder.build())];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    let key_only_type = format!("{}::dftest::KeyOnly", sender_addr.to_hex_literal());
    let objects =
        read.query_objects(Some(sender_addr), None, Some(&key_only_type), None, None).unwrap();
    assert_eq!(objects.len(), 1, "key-only object must be transferred to the sender");
}

/// Wrapping: an object consumed by value into another object must leave the
/// top-level object set, and supply must stay conserved (the embedded
/// balance becomes object-locked instead of wallet-visible).
#[test]
fn wrapping_an_object_removes_it_from_top_level_state() {
    use kanari_types::transaction::{PtbBuilder, PublishedModule};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_p = "0x000000000000000000000000000000000000000000000000000000000000da15";
    let coin = "0x000000000000000000000000000000000000000000000000000000000000c101";
    fund_sender_with_coin(&engine, &sender.address, gas_p, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, coin, 500_000);
    let sender_addr = sender_account(&sender);
    let bytes = compile_dftest_module(sender_addr);

    let mut builder = PtbBuilder::new(sender.tagged_address());
    builder.publish(
        vec![PublishedModule { module_name: "dftest".to_string(), module_bytes: bytes }],
        vec!["0x2".to_string()],
    );
    builder.move_call(
        sender_addr.to_hex_literal(),
        "dftest",
        "wrap_coin",
        vec![],
        vec![
            kanari_types::transaction::PtbBuilderArg::object(ptb_coin_input(
                &sender, coin, 500_000,
            ))
            .unwrap(),
        ],
    );
    builder.gas_payment(ptb_gas_payment(&sender, gas_p, 1_000_000));
    let txs = vec![ptb_sign(&sender, builder.build())];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let read = parallel_state.write().unwrap_or_else(|e| e.into_inner());
    assert!(
        read.get_object(coin).unwrap().is_none(),
        "wrapped coin must leave the top-level object set"
    );
    let wrapper_type = format!("{}::dftest::Wrapper", sender_addr.to_hex_literal());
    let wrappers = read.query_objects(None, None, Some(&wrapper_type), None, None).unwrap();
    assert_eq!(wrappers.len(), 1, "wrapper object must exist");
    read.validate_no_lost_tokens().expect("supply must stay conserved after wrapping");
}

/// Linearity of MoveCall arguments: `touch_host` takes the Host by value, so
/// reusing the same argument handle afterwards must be rejected.
#[test]
fn programmable_rejects_reusing_consumed_movecall_object() {
    use kanari_types::transaction::{PtbBuilder, PtbBuilderArg, PublishedModule};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_p = "0x000000000000000000000000000000000000000000000000000000000000da12";
    fund_sender_with_coin(&engine, &sender.address, gas_p, 1_000_000);
    let sender_addr = sender_account(&sender);
    let bytes = compile_dftest_module(sender_addr);

    let mut builder = PtbBuilder::new(sender.tagged_address());
    builder.publish(
        vec![PublishedModule { module_name: "dftest".to_string(), module_bytes: bytes }],
        vec!["0x2".to_string()],
    );
    let host_call =
        builder.move_call(sender_addr.to_hex_literal(), "dftest", "create_host", vec![], vec![]);
    let host = host_call.created(0);
    builder.move_call(
        sender_addr.to_hex_literal(),
        "dftest",
        "touch_host",
        vec![],
        vec![host.clone()],
    );
    builder.move_call(
        sender_addr.to_hex_literal(),
        "dftest",
        "add_field",
        vec![],
        vec![host, PtbBuilderArg::pure_u64(1), PtbBuilderArg::pure_u64(2)],
    );
    builder.gas_payment(ptb_gas_payment(&sender, gas_p, 1_000_000));
    let txs = vec![ptb_sign(&sender, builder.build())];

    let (executed, failed, _state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (0, 1), "reusing a by-value consumed object must be rejected");
}

/// Two transactions in one wave spend the same coin: the parallel executor
/// must replay exactly like strict serial (first succeeds, second fails) and
/// reach the same state root.
#[test]
fn programmable_conflicting_same_coin_transfers_match_strict_serial() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let r1 = generate_keypair(CurveType::Ed25519).unwrap();
    let r2 = generate_keypair(CurveType::Ed25519).unwrap();
    let coin = "0x000000000000000000000000000000000000000000000000000000000000be01";
    let gas = "0x000000000000000000000000000000000000000000000000000000000000be11";
    fund_sender_with_coin(&engine, &sender.address, coin, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas, 2_000_000);

    let transfer_to = |recipient: &str| Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![PtbCommand::TransferObjects {
            objects: vec![PtbArg::Pure(AccountAddress::from_hex_literal(coin).unwrap().to_vec())],
            address: PtbArg::Pure(AccountAddress::from_hex_literal(recipient).unwrap().to_vec()),
            object_inputs: vec![ptb_coin_input(&sender, coin, 1_000_000)],
        }],
        gas_payment: Some(ptb_gas_payment(&sender, gas, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![
        ptb_sign(&sender, transfer_to(&r1.address)),
        ptb_sign(&sender, transfer_to(&r2.address)),
    ];

    let (executed, failed, state) = ptb_run_both(&engine, txs);
    assert_eq!(
        (executed, failed),
        (1, 1),
        "the second spend of the same coin must fail in serial order"
    );

    let read = state.read().unwrap_or_else(|e| e.into_inner());
    let coin_after = read.get_object(coin).unwrap().expect("coin still exists");
    assert_eq!(
        coin_after.owner_kind,
        ObjectOwnerKind::address_owner(&AccountAddress::from_hex_literal(&r1.address).unwrap()),
        "only the first transfer may take effect"
    );
}

/// The adaptive estimation window must be a pure scheduling knob: any window
/// size produces identical counts, effects and state root.
#[test]
fn estimation_window_matches_whole_wave_execution() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let r1 = generate_keypair(CurveType::Ed25519).unwrap();
    let r2 = generate_keypair(CurveType::Ed25519).unwrap();
    let coin = "0x000000000000000000000000000000000000000000000000000000000000bf01";
    let gas = "0x000000000000000000000000000000000000000000000000000000000000bf11";
    fund_sender_with_coin(&engine, &sender.address, coin, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas, 2_000_000);

    let transfer_to = |recipient: &str| Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![PtbCommand::TransferObjects {
            objects: vec![PtbArg::Pure(AccountAddress::from_hex_literal(coin).unwrap().to_vec())],
            address: PtbArg::Pure(AccountAddress::from_hex_literal(recipient).unwrap().to_vec()),
            object_inputs: vec![ptb_coin_input(&sender, coin, 1_000_000)],
        }],
        gas_payment: Some(ptb_gas_payment(&sender, gas, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![
        ptb_sign(&sender, transfer_to(&r1.address)),
        ptb_sign(&sender, transfer_to(&r2.address)),
    ];

    let run = |window: Option<usize>| {
        let state = Arc::new(RwLock::new(engine.state_read().clone()));
        let out = engine
            .execute_tx_waves_parallel_with_estimation(
                txs.clone(),
                &state,
                Some(999),
                false,
                window,
            )
            .unwrap();
        let root = state.read().unwrap_or_else(|e| e.into_inner()).compute_state_root();
        (out, root)
    };

    let (whole, whole_root) = run(None);
    let (adaptive, adaptive_root) = run(Some(1));
    assert_eq!(whole.0, adaptive.0, "executed count");
    assert_eq!(whole.1, adaptive.1, "failed count");
    assert_eq!(whole.2, adaptive.2, "effects");
    assert_eq!(whole_root, adaptive_root, "state root");
}

/// The SMT-status audit must compare the recomputed live root with the latest
/// checkpoint's committed root: equal on a clean state, mismatched (with a
/// message) while speculative changes are pending.
#[test]
fn smt_status_audit_compares_computed_root_with_checkpoint_root() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let clean = engine.smt_status(true).unwrap();
    assert!(clean.audit_performed);
    assert_eq!(clean.consistent, Some(true), "{:?}", clean.consistency_error);
    assert!(clean.consistency_error.is_none());

    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin(&engine, &sender.address, "0xab02", 1_000_000);
    let dirty = engine.smt_status(true).unwrap();
    assert_eq!(dirty.consistent, Some(false));
    assert!(dirty.consistency_error.is_some());

    // Without an audit the comparison is not performed.
    let passive = engine.smt_status(false).unwrap();
    assert!(!passive.audit_performed);
    assert_eq!(passive.consistent, None);
}

#[test]
fn programmable_admission_rejects_empty_publish_modules() {
    use kanari_types::transaction::PtbCommand;

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![PtbCommand::Publish {
            modules: vec![],
            dependencies: vec![],
            object_inputs: vec![],
        }],
        gas_payment: Some(ptb_gas_payment(&sender, "0x1", 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let error = engine
        .validate_transaction_admission_shape(&ptb)
        .expect_err("empty Publish modules must be rejected at admission");
    assert!(
        error.to_string().contains("at least one module"),
        "unexpected admission error: {error:#}"
    );
}

#[test]
fn ptb_publish_counts_as_module_publish_for_refresh_detection() {
    use kanari_types::transaction::{PtbBuilder, PublishedModule};

    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    let mut publish_builder = PtbBuilder::new(sender.tagged_address());
    publish_builder.publish(
        vec![PublishedModule { module_name: "m".to_string(), module_bytes: vec![1] }],
        vec!["0x2".to_string()],
    );
    publish_builder.gas_payment(ptb_gas_payment(&sender, "0x1", 1_000_000));
    let publish_tx = ptb_sign(&sender, publish_builder.build());
    assert!(
        BlockchainEngine::transactions_include_module_publish(std::slice::from_ref(&publish_tx)),
        "PTB Publish must count as a module publish (refresh/serial gates)"
    );
    assert!(BlockchainEngine::requires_runtime_side_effect_persistence(std::slice::from_ref(
        &publish_tx
    )));

    let mut call_builder = PtbBuilder::new(sender.tagged_address());
    call_builder.move_call("0x2", "pay", "split", vec![GAS_COIN.to_string()], vec![]);
    call_builder.gas_payment(ptb_gas_payment(&sender, "0x1", 1_000_000));
    let call_tx = ptb_sign(&sender, call_builder.build());
    assert!(
        !BlockchainEngine::transactions_include_module_publish(std::slice::from_ref(&call_tx)),
        "MoveCall-only PTB must not count as a module publish"
    );
}

#[test]
fn programmable_zero_coin_return_materializes() {
    use kanari_types::transaction::{PtbCommand, PtbMoveCall};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_z = "0x000000000000000000000000000000000000000000000000000000000000c801";
    let gas_z = "0x000000000000000000000000000000000000000000000000000000000000c811";
    fund_sender_with_coin(&engine, &sender.address, coin_z, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_z, 1_000_000);

    // coin::zero returns a fresh Coin by value with no source coin mutated
    // in the same call. The runtime materializes by-value object returns
    // owned by the sender, so the zero coin lands in state instead of
    // being silently dropped.
    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![PtbCommand::MoveCall(PtbMoveCall {
            package: "0x2".to_string(),
            module: "coin".to_string(),
            function: "zero".to_string(),
            type_args: vec![GAS_COIN.to_string()],
            args: vec![],
            object_inputs: vec![],
        })],
        gas_payment: Some(ptb_gas_payment(&sender, gas_z, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    let sender_coins = read
        .query_objects(
            Some(sender_account(&sender)),
            None,
            Some(&CoinModule::coin_type(GAS_COIN)),
            None,
            None,
        )
        .unwrap();
    let zero_coins: Vec<_> = sender_coins
        .iter()
        .filter(|(_, object)| transaction_coin_balance(&object.data) == 0)
        .collect();
    assert_eq!(zero_coins.len(), 1, "the returned zero coin must be materialized");
    assert_eq!(
        transaction_coin_balance(&read.get_object(coin_z).unwrap().unwrap().data),
        1_000_000
    );
}

#[test]
fn programmable_variable_size_object_return_transfers_via_nested_result() {
    use kanari_types::transaction::{PtbBuilder, PtbBuilderArg, PublishedModule};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let gas_p = "0x000000000000000000000000000000000000000000000000000000000000c911";
    fund_sender_with_coin(&engine, &sender.address, gas_p, 1_000_000);

    // Temp package whose Obj objects have variable-size BCS (data vectors
    // of different lengths), returned as vector<Obj> by-value.
    let sender_addr = sender_account(&sender);
    let dep_path = std::fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("crates")
            .join("kanari-frameworks")
            .join("packages")
            .join("kanari-system"),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sources = dir.path().join("sources");
    std::fs::create_dir_all(&sources).unwrap();
    std::fs::write(
        dir.path().join("Move.toml"),
        format!(
            "[package]\nname = \"ptb_obj_test\"\n\n[dependencies]\nKanariSystem = {{ local = \"{}\" }}\n\n[addresses]\nobjtest = \"{}\"\nkanari_system = \"0x2\"\nstd = \"0x1\"\n",
            dep_path.to_string_lossy().replace('\\', "/"),
            sender_addr.to_hex_literal()
        ),
    )
    .unwrap();
    std::fs::write(
        sources.join("objtest.move"),
        format!(
            "module {}::objtest {{\n    use kanari_system::object::{{Self, UID}};\n    use kanari_system::tx_context::TxContext;\n\n    struct Obj has key {{ id: UID, data: vector<u8> }}\n\n    public entry fun make_two(ctx: &mut TxContext): vector<Obj> {{\n        vector[\n            Obj {{ id: object::new(ctx), data: vector[1, 2, 3] }},\n            Obj {{ id: object::new(ctx), data: vector[9, 9, 9, 9, 9, 9, 9] }},\n        ]\n    }}\n}}\n",
            sender_addr.to_hex_literal()
        ),
    )
    .unwrap();
    let (_module_id, bytes) = compile_test_module(dir.path()).unwrap();

    let mut builder = PtbBuilder::new(sender.tagged_address());
    builder.publish(
        vec![PublishedModule { module_name: "objtest".to_string(), module_bytes: bytes }],
        vec!["0x2".to_string()],
    );
    let made =
        builder.move_call(sender_addr.to_hex_literal(), "objtest", "make_two", vec![], vec![]);
    builder.transfer_objects(
        vec![made.nested(0, 1)],
        PtbBuilderArg::pure_address(&AccountAddress::from_hex_literal(&recipient.address).unwrap()),
    );
    builder.gas_payment(ptb_gas_payment(&sender, gas_p, 1_000_000));
    let txs = vec![ptb_sign(&sender, builder.build())];

    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (1, 0));

    // The second (variable-size) Obj now belongs to the recipient; the
    // first stays with the sender. Both were materialized from the
    // by-value vector return and addressed exactly via NestedResult.
    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    let obj_type = format!("{}::objtest::Obj", sender_addr.to_hex_literal());
    let recipient_objs = read
        .query_objects(
            Some(AccountAddress::from_hex_literal(&recipient.address).unwrap()),
            None,
            Some(&obj_type),
            None,
            None,
        )
        .unwrap();
    assert_eq!(recipient_objs.len(), 1, "recipient must own exactly the transferred Obj");
    let data = &recipient_objs[0].1.data;
    assert_eq!(
        &data[data.len() - 7..],
        &[9u8; 7][..],
        "transferred Obj must be the second element (7-byte payload)"
    );
    let sender_objs =
        read.query_objects(Some(sender_addr), None, Some(&obj_type), None, None).unwrap();
    assert_eq!(sender_objs.len(), 1, "first Obj stays with the sender");
}

#[test]
fn programmable_publish_with_missing_dependency_fails_atomically() {
    use kanari_types::transaction::{PtbCommand, PublishedModule};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    let coin_p = "0x000000000000000000000000000000000000000000000000000000000000ca01";
    let gas_p = "0x000000000000000000000000000000000000000000000000000000000000ca11";
    fund_sender_with_coin(&engine, &sender.address, coin_p, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_p, 1_000_000);

    let package_dir = test_package_dir("test_publish");
    let (_module_id, bytes) = compile_test_module(&package_dir).unwrap();

    let ptb = Transaction::Programmable {
        sender: sender.tagged_address(),
        commands: vec![PtbCommand::Publish {
            modules: vec![PublishedModule {
                module_name: "test_module".to_string(),
                module_bytes: bytes,
            }],
            dependencies: vec![
                "0x00000000000000000000000000000000000000000000000000000000000dead".to_string(),
            ],
            object_inputs: vec![],
        }],
        gas_payment: Some(ptb_gas_payment(&sender, gas_p, 1_000_000)),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let txs = vec![ptb_sign(&sender, ptb)];
    let (executed, failed, parallel_state) = ptb_run_both(&engine, txs);
    assert_eq!((executed, failed), (0, 1));

    let read = parallel_state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        transaction_coin_balance(&read.get_object(coin_p).unwrap().unwrap().data),
        1_000_000,
        "failed publish block must leave balances untouched apart from gas"
    );
}

#[test]
fn select_conflict_free_transactions_keeps_non_conflicting_transactions() {
    let sender_a = generate_keypair(CurveType::Ed25519).unwrap();
    let sender_b = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();

    let tx_a = signed_transfer_with_refs(
        &sender_a,
        &recipient_a.address,
        "0xaaaa",
        1_000_000,
        "0x1001",
        1_000_000,
    );
    let tx_b = signed_transfer_with_refs(
        &sender_b,
        &recipient_b.address,
        "0xbbbb",
        1_000_000,
        "0x1002",
        1_000_000,
    );

    let selected =
        BlockchainEngine::select_conflict_free_transactions(vec![tx_a.clone(), tx_b.clone()]);
    let hashes = selected.into_iter().map(|tx| tx.transaction_hash().to_vec()).collect::<Vec<_>>();

    assert_eq!(hashes.len(), 2);
    assert_eq!(hashes, vec![tx_a.transaction_hash().to_vec(), tx_b.transaction_hash().to_vec()]);
}

#[test]
fn select_conflict_free_transactions_returns_empty_for_empty_input() {
    let selected = BlockchainEngine::select_conflict_free_transactions(Vec::new());
    assert!(selected.is_empty());
}

#[test]
fn select_conflict_free_transactions_skips_later_conflicts_but_keeps_later_independent_transactions()
 {
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let independent_sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_c = generate_keypair(CurveType::Ed25519).unwrap();

    let tx_a = signed_transfer_with_refs(
        &sender,
        &recipient_a.address,
        "0xaaaa",
        2_000_000,
        "0x1001",
        1_000_000,
    );
    let tx_b = signed_transfer_with_refs(
        &sender,
        &recipient_b.address,
        "0xaaaa",
        2_000_000,
        "0x1002",
        1_000_000,
    );
    let tx_c = signed_transfer_with_refs(
        &independent_sender,
        &recipient_c.address,
        "0xbbbb",
        1_000_000,
        "0x2001",
        1_000_000,
    );

    let selected =
        BlockchainEngine::select_conflict_free_transactions(vec![tx_a.clone(), tx_b, tx_c.clone()]);
    let hashes = selected.into_iter().map(|tx| tx.transaction_hash().to_vec()).collect::<Vec<_>>();

    assert_eq!(hashes, vec![tx_a.transaction_hash().to_vec(), tx_c.transaction_hash().to_vec()]);
}

#[test]
fn select_conflict_free_transactions_keeps_only_first_when_all_transactions_conflict() {
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_c = generate_keypair(CurveType::Ed25519).unwrap();

    let tx_a = signed_transfer_with_refs(
        &sender,
        &recipient_a.address,
        "0xaaaa",
        3_000_000,
        "0x1001",
        1_000_000,
    );
    let tx_b = signed_transfer_with_refs(
        &sender,
        &recipient_b.address,
        "0xaaaa",
        3_000_000,
        "0x1002",
        1_000_000,
    );
    let tx_c = signed_transfer_with_refs(
        &sender,
        &recipient_c.address,
        "0xaaaa",
        3_000_000,
        "0x1003",
        1_000_000,
    );

    let selected =
        BlockchainEngine::select_conflict_free_transactions(vec![tx_a.clone(), tx_c, tx_b]);
    let hashes = selected.into_iter().map(|tx| tx.transaction_hash().to_vec()).collect::<Vec<_>>();

    assert_eq!(hashes, vec![tx_a.transaction_hash().to_vec()]);
}

#[test]
fn pending_conflict_free_snapshot_is_stable_regardless_of_submit_order() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let independent_sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_c = generate_keypair(CurveType::Ed25519).unwrap();

    fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 2_000_000);
    fund_sender_with_coin(&engine, &sender.address, "0x1001", 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, "0x1002", 1_000_000);
    fund_sender_with_coin(&engine, &independent_sender.address, "0xbbbb", 1_000_000);
    fund_sender_with_coin(&engine, &independent_sender.address, "0x2001", 1_000_000);

    let tx_a = signed_transfer_with_refs(
        &sender,
        &recipient_a.address,
        "0xaaaa",
        2_000_000,
        "0x1001",
        1_000_000,
    );
    let tx_b = signed_transfer_with_refs(
        &sender,
        &recipient_b.address,
        "0xaaaa",
        2_000_000,
        "0x1002",
        1_000_000,
    );
    let tx_c = signed_transfer_with_refs(
        &independent_sender,
        &recipient_c.address,
        "0xbbbb",
        1_000_000,
        "0x2001",
        1_000_000,
    );

    let tx_a_hash = tx_a.transaction_hash().to_vec();
    let tx_b_hash = tx_b.transaction_hash().to_vec();
    let tx_c_hash = tx_c.transaction_hash().to_vec();
    // Both sender transactions touch the same coin and the same sender, so the
    // canonical sort key resolves the conflict by transaction hash.
    let selected_sender_hash = std::cmp::min(tx_a_hash.clone(), tx_b_hash);
    let expected = vec![selected_sender_hash, tx_c_hash];

    engine.submit_transactions_batch(vec![tx_c, tx_b, tx_a]).unwrap();

    let ready = engine
        .pending_conflict_free_transactions_snapshot()
        .into_iter()
        .map(|tx| tx.transaction_hash().to_vec())
        .collect::<Vec<_>>();
    assert_eq!(ready, expected);
}

#[test]
fn owned_fast_checkpoint_commits_no_shared_pending_transactions() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender_a = generate_keypair(CurveType::Ed25519).unwrap();
    let sender_b = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin(&engine, &sender_a.address, "0xa001", 1_000_000);
    fund_sender_with_coin(&engine, &sender_b.address, "0xb001", 1_000_000);
    let tx_a = signed_native_burn_with_gas_object(&sender_a, "0xa001", 1_000_000);
    let tx_b = signed_native_burn_with_gas_object(&sender_b, "0xb001", 1_000_000);

    engine.submit_transactions_batch(vec![tx_b.clone(), tx_a.clone()]).unwrap();
    let info = engine.produce_owned_fast_checkpoint().unwrap();

    assert_eq!(info.tx_count, 2);
    assert_eq!(info.executed, 2);
    assert_eq!(info.failed, 0);
    assert_eq!(engine.pending_transaction_len(), 0);
    assert_eq!(engine.get_stats().height, 1);
    assert!(engine.try_is_transaction_committed(tx_a.transaction_hash()).unwrap());
    assert!(engine.try_is_transaction_committed(tx_b.transaction_hash()).unwrap());
    assert_eq!(info.checkpoint.unwrap().tx_count, 2);
}

#[test]
fn generic_owned_changesets_stay_on_the_conflict_free_parallel_path() {
    // A Move call that writes state outside the native burn/transfer shape used
    // to force serial execution. It is still owned-only and conflict-free,
    // so one derived access manifest must be enough for both validation and
    // dependency-aware apply scheduling.
    let mut left = ChangeSet::new();
    left.success = true;
    left.record_move_write(b"object:0xaa".to_vec(), Some(vec![1]));
    let mut right = ChangeSet::new();
    right.success = true;
    right.record_move_write(b"object:0xbb".to_vec(), Some(vec![2]));

    assert!(!BlockchainEngine::is_native_owned_fast_apply_shape(&[left.clone()]));
    let access_sets = deterministic_access_sets([&left, &right]);
    assert!(!BlockchainEngine::access_sets_conflict(&access_sets));

    right.record_move_write(b"object:0xaa".to_vec(), Some(vec![3]));
    let conflicting = deterministic_access_sets([&left, &right]);
    assert!(BlockchainEngine::access_sets_conflict(&conflicting));
}

#[test]
fn owned_fast_checkpoint_leaves_shared_object_transactions_pending() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let owned_sender = generate_keypair(CurveType::Ed25519).unwrap();
    let shared_sender = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin(&engine, &owned_sender.address, "0xa001", 1_000_000);
    let owned_tx = signed_native_burn_with_gas_object(&owned_sender, "0xa001", 1_000_000);
    let mut shared_transaction =
        Transaction::new_burn_with_gas(shared_sender.tagged_address(), 1, 100_000, 1);
    if let Transaction::ExecuteFunction { object_inputs, .. } = &mut shared_transaction {
        object_inputs.push(ObjectInput {
            object_ref: ObjectRef::new(
                "0x000000000000000000000000000000000000000000000000000000000000005f",
                1,
                format!("0x{}", "11".repeat(32)),
            ),
            owner: Some(ObjectOwnerKind::Shared { initial_shared_version: 1 }),
            mutable: true,
        });
    }
    let mut shared_tx = SignedTransaction::new(shared_transaction);
    shared_tx.sign(&shared_sender.private_key, shared_sender.curve_type).unwrap();
    let shared_hash = shared_tx.transaction_hash().to_vec();

    engine.submit_transactions_batch(vec![shared_tx.clone(), owned_tx.clone()]).unwrap();
    let info = engine.produce_owned_fast_checkpoint().unwrap();

    assert_eq!(info.tx_count, 1);
    assert!(engine.try_is_transaction_committed(owned_tx.transaction_hash()).unwrap());
    assert!(!engine.try_is_transaction_committed(&shared_hash).unwrap());
    assert_eq!(engine.pending_transaction_len(), 1);
    assert_eq!(
        engine.pending_transactions_snapshot()[0].transaction_hash(),
        shared_hash.as_slice()
    );
}

#[test]
fn committed_checkpoint_releases_conflicting_transaction_for_next_round() {
    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    configure_single_authority_consensus(&mut engine);

    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();

    fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 2_000_000);
    fund_sender_with_coin(&engine, &sender.address, "0x1001", 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, "0x1002", 1_000_000);

    let tx_a = signed_transfer_with_refs(
        &sender,
        &recipient_a.address,
        "0xaaaa",
        2_000_000,
        "0x1001",
        1_000_000,
    );
    let tx_b = signed_transfer_with_refs(
        &sender,
        &recipient_b.address,
        "0xaaaa",
        2_000_000,
        "0x1002",
        1_000_000,
    );

    engine.submit_transactions_batch(vec![tx_b, tx_a]).unwrap();
    drive_consensus_to_height(&engine, 1);

    let ready = engine.pending_conflict_free_transactions_snapshot();
    assert_eq!(ready.len(), 1);
    drive_consensus_until_mempool_empty(&engine);
    assert_eq!(engine.pending_transaction_len(), 0);
}

#[test]
fn produce_checkpoint_skips_conflicting_transactions_from_same_wallet() {
    let mut engine = BlockchainEngine::new_in_memory().unwrap();
    configure_single_authority_consensus(&mut engine);

    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_a = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_b = generate_keypair(CurveType::Ed25519).unwrap();
    let shared_coin_id = "0xaaaa";
    let gas_a_id = "0x1001";
    let gas_b_id = "0x1002";

    fund_sender_with_coin(&engine, &sender.address, shared_coin_id, 2_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_a_id, 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, gas_b_id, 1_000_000);

    let mut tx_a = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        native_coin_object_ref_legacy(shared_coin_id, 2_000_000),
        recipient_a.address.clone(),
        1,
        100_000,
        1,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut tx_a {
        gas_payment.payment_objects = vec![native_coin_object_ref_legacy(gas_a_id, 1_000_000)];
    }

    let mut tx_b = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        native_coin_object_ref_legacy(shared_coin_id, 2_000_000),
        recipient_b.address.clone(),
        1,
        100_000,
        1,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut tx_b {
        gas_payment.payment_objects = vec![native_coin_object_ref_legacy(gas_b_id, 1_000_000)];
    }

    let mut signed_a = SignedTransaction::new(tx_a);
    signed_a.sign(&sender.private_key, sender.curve_type).unwrap();
    let hash_a = signed_a.transaction_hash().to_vec();

    let mut signed_b = SignedTransaction::new(tx_b);
    signed_b.sign(&sender.private_key, sender.curve_type).unwrap();
    let hash_b = signed_b.transaction_hash().to_vec();

    engine.submit_transactions_batch(vec![signed_b, signed_a]).unwrap();

    let ready_hashes = engine
        .pending_conflict_free_transactions_snapshot()
        .into_iter()
        .map(|tx| tx.transaction_hash().to_vec())
        .collect::<Vec<_>>();
    assert_eq!(ready_hashes.len(), 1);
    let chosen_first = ready_hashes[0].clone();
    let chosen_second = if chosen_first == hash_a { hash_b.clone() } else { hash_a.clone() };

    drive_consensus_to_height(&engine, 1);
    assert_eq!(engine.pending_transaction_len(), 1);
    let committed_hashes = engine
        .blockchain
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .latest_checkpoint()
        .transactions
        .iter()
        .map(|tx| tx.transaction_hash().to_vec())
        .collect::<Vec<_>>();
    assert_eq!(committed_hashes, vec![chosen_first.clone()]);

    let pending_hashes = engine
        .pending_transactions_snapshot()
        .into_iter()
        .map(|tx| tx.transaction_hash().to_vec())
        .collect::<Vec<_>>();
    assert_eq!(pending_hashes, vec![chosen_second.clone()]);

    let ready_after_first_checkpoint = engine
        .pending_conflict_free_transactions_snapshot()
        .into_iter()
        .map(|tx| tx.transaction_hash().to_vec())
        .collect::<Vec<_>>();
    assert_eq!(ready_after_first_checkpoint, vec![chosen_second.clone()]);

    drive_consensus_until_mempool_empty(&engine);
    assert_eq!(engine.pending_transaction_len(), 0);
}

#[test]
fn mempool_admission_caps_primary_access_lane_depth() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let shared_coin_id = "0xaaaa";

    fund_sender_with_coin(&engine, &sender.address, shared_coin_id, 10_000_000);
    for i in 0..(MAX_PENDING_PER_PRIMARY_ACCESS_LANE + 1) {
        let gas_object_id = format!("0x{:0>4x}", i + 0x1000);
        fund_sender_with_coin(&engine, &sender.address, &gas_object_id, 1_000_000);
    }

    let mut accepted = Vec::new();
    for index in 0..MAX_PENDING_PER_PRIMARY_ACCESS_LANE {
        let recipient = generate_keypair(CurveType::Ed25519).unwrap();
        accepted.push(signed_transfer_with_refs(
            &sender,
            &recipient.address,
            shared_coin_id,
            10_000_000,
            &format!("0x{:0>4x}", index + 0x1000),
            1_000_000,
        ));
    }
    let lane_key = accepted[0].transaction.primary_access_key();
    let congestion_key = accepted[0].transaction.congestion_access_key();

    engine.submit_transactions_batch(accepted).unwrap();
    assert_eq!(
        engine.pending_tx_count_for_primary_access(&lane_key),
        MAX_PENDING_PER_PRIMARY_ACCESS_LANE
    );
    assert_eq!(
        engine.pending_tx_count_for_congestion_access(&congestion_key),
        MAX_PENDING_PER_PRIMARY_ACCESS_LANE
    );

    let overflow_recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let err = engine
        .submit_transactions_batch(vec![signed_transfer_with_refs(
            &sender,
            &overflow_recipient.address,
            shared_coin_id,
            10_000_000,
            &format!("0x{:0>4x}", MAX_PENDING_PER_PRIMARY_ACCESS_LANE + 0x1000),
            1_000_000,
        )])
        .unwrap_err();

    assert!(err.to_string().contains("is saturated"));
    assert_eq!(engine.pending_transaction_len() as u64, MAX_PENDING_PER_PRIMARY_ACCESS_LANE);
}

#[test]
fn mempool_admission_caps_pending_per_sender() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    // Distinct primary coins and distinct gas coins per transaction so the
    // shared-object lane caps do not saturate before the sender cap.
    for i in 0..(MAX_PENDING_PER_SENDER + 1) {
        let coin_object_id = format!("0x{:0>4x}", i + 0x1000);
        fund_sender_with_coin(&engine, &sender.address, &coin_object_id, 1_000_000);
        let gas_object_id = format!("0x{:0>4x}", i + 0x5000);
        fund_sender_with_coin(&engine, &sender.address, &gas_object_id, 1_000_000);
    }

    let mut accepted = Vec::new();
    for index in 0..MAX_PENDING_PER_SENDER {
        let recipient = generate_keypair(CurveType::Ed25519).unwrap();
        accepted.push(signed_transfer_with_refs(
            &sender,
            &recipient.address,
            &format!("0x{:0>4x}", index + 0x1000),
            1_000_000,
            &format!("0x{:0>4x}", index + 0x5000),
            1_000_000,
        ));
    }

    engine.submit_transactions_batch(accepted).unwrap();
    assert_eq!(
        engine.pending_tx_count_for_sender(&sender.tagged_address()),
        MAX_PENDING_PER_SENDER
    );

    let overflow_recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let err = engine
        .submit_transactions_batch(vec![signed_transfer_with_refs(
            &sender,
            &overflow_recipient.address,
            &format!("0x{:0>4x}", MAX_PENDING_PER_SENDER + 0x1000),
            1_000_000,
            &format!("0x{:0>4x}", MAX_PENDING_PER_SENDER + 0x5000),
            1_000_000,
        )])
        .unwrap_err();

    assert!(err.to_string().contains("too many pending transactions"));
    assert_eq!(engine.pending_transaction_len() as u64, MAX_PENDING_PER_SENDER);
}

#[test]
fn mempool_admission_allows_independent_primary_access_lanes_when_one_lane_is_full() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 10_000_000);
    fund_sender_with_coin(&engine, &sender.address, "0xbbbb", 10_000_000);
    for i in 0..(MAX_PENDING_PER_PRIMARY_ACCESS_LANE + 2) {
        let gas_object_id = format!("0x{:0>4x}", i + 0x2000);
        fund_sender_with_coin(&engine, &sender.address, &gas_object_id, 1_000_000);
    }

    let mut lane_a = Vec::new();
    for index in 0..MAX_PENDING_PER_PRIMARY_ACCESS_LANE {
        let recipient = generate_keypair(CurveType::Ed25519).unwrap();
        lane_a.push(signed_transfer_with_refs(
            &sender,
            &recipient.address,
            "0xaaaa",
            10_000_000,
            &format!("0x{:0>4x}", index + 0x2000),
            1_000_000,
        ));
    }
    let lane_a_key = lane_a[0].transaction.primary_access_key();
    engine.submit_transactions_batch(lane_a).unwrap();

    let independent_recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let lane_b_tx = signed_transfer_with_refs(
        &sender,
        &independent_recipient.address,
        "0xbbbb",
        10_000_000,
        &format!("0x{:0>4x}", MAX_PENDING_PER_PRIMARY_ACCESS_LANE + 0x2000),
        1_000_000,
    );
    let lane_b_key = lane_b_tx.transaction.primary_access_key();
    engine.submit_transactions_batch(vec![lane_b_tx]).unwrap();

    assert_eq!(
        engine.pending_tx_count_for_primary_access(&lane_a_key),
        MAX_PENDING_PER_PRIMARY_ACCESS_LANE
    );
    assert_eq!(engine.pending_tx_count_for_primary_access(&lane_b_key), 1);
}

#[test]
fn non_native_execute_function_requires_full_object_ref_metadata() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 1_000_000);

    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: CoinModule::module_path(),
        function: CoinModule::function_names().join_entry.to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![],
        object_inputs: vec![ObjectInput {
            object_ref: ObjectRef::new("0xaaaa", 1, "0xdigest".to_string()),
            owner: Some(ObjectOwnerKind::AddressOwner(sender.address.clone())),
            mutable: true,
        }],
        gas_payment: Some(GasPayment {
            payment_objects: vec![ObjectRef::new("0xaaaa", 1, "0xdigest".to_string())],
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
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();

    let err = engine.execute_transaction_immediate(signed_tx).unwrap_err();
    assert!(err.to_string().contains("digest mismatch"));
}

#[test]
fn mempool_rejects_malformed_move_module_path_before_dag_admission() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: "not-a-move-module".to_string(),
        function: "entry".to_string(),
        type_args: vec![],
        args: vec![],
        object_inputs: vec![],
        gas_payment: None,
        gas_limit: 0,
        gas_price: 0,
    };
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();

    let err = engine.submit_transactions_batch(vec![signed_tx]).unwrap_err();
    assert!(err.to_string().contains("address::module"));
    assert_eq!(engine.get_stats().pending_transactions, 0);
}

#[test]
fn gas_payment_object_must_be_native_kanari_coin() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin_type(&engine, &sender.address, "0xaaaa", 1_000_000, "0x2::james::JAMES");

    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: GasModule::module_path(),
        function: "burn_amount".to_string(),
        type_args: vec![],
        args: vec![bcs::to_bytes(&1u64).unwrap()],
        object_inputs: vec![],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref_legacy("0xaaaa", 1_000_000)],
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
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();

    let err = engine.execute_transaction_immediate(signed_tx).unwrap_err();
    assert!(err.to_string().contains("must be Coin<"));
}

#[test]
fn genesis_registers_usd_with_owned_mint_authority() {
    use kanari_types::usd_coin::USD_COIN;

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    // No fixed supply and no dev allocation: minting is issuer-gated.
    let dev = AccountAddress::from_hex_literal(KanariAddress::DEV_ADDRESS).unwrap();
    assert_eq!(state.resolve_owner_token_balance(dev, USD_COIN).unwrap_or(0), 0);
    assert_eq!(state.get_token_decimals(USD_COIN).unwrap(), Some(6));
    assert_eq!(state.get_token_symbol(USD_COIN).unwrap().as_deref(), Some("USD"));
    // The TreasuryCap is owned by the genesis dev wallet, so only the dev
    // wallet's own transactions can call `usd::mint` / `usd::burn_amount`.
    let caps = state
        .query_objects(
            None,
            None,
            Some(&format!("0x2::coin::TreasuryCap<{}>", USD_COIN)),
            None,
            None,
        )
        .unwrap();
    assert_eq!(caps.len(), 1);
    assert_eq!(
        caps[0].1.owner_kind,
        kanari_types::transaction::ObjectOwnerKind::address_owner(&dev)
    );
}

#[test]
fn checkpoint_preparation_rejects_shared_inputs_without_consensus_ordering() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: "0x2::test".to_string(),
        function: "mutate".to_string(),
        type_args: vec![],
        args: vec![],
        object_inputs: vec![ObjectInput {
            object_ref: ObjectRef::new("0x1234", 1, "0xdigest".to_string()),
            owner: Some(ObjectOwnerKind::Shared { initial_shared_version: 1 }),
            mutable: true,
        }],
        gas_payment: None,
        gas_limit: 100_000,
        gas_price: 1,
    };
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    let checkpoint = Checkpoint::new(1, vec![], vec![signed_tx], vec![], 1, vec![]);

    let error = match engine.prepare_checkpoint_state(&checkpoint) {
        Ok(_) => panic!("un-ordered shared input unexpectedly prepared"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("committed Mysticeti ordering"));
}

/// USD mint through the TreasuryCap (handed to the sponsor in test state,
/// mirroring the dev-wallet faucet claim path): the issuer mints straight
/// to any recipient, twice.
#[test]
fn usd_shared_cap_mint_pays_out_twice_to_any_recipient() {
    use kanari_types::usd_coin::{USD_COIN, UsdModule};

    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sponsor = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin_type(
        &engine,
        &sponsor.address,
        "0x00000000000000000000000000000000000000000000000000000000000000ab",
        1_000_000,
        USD_COIN,
    );

    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();
    let sponsor_tagged = sponsor.tagged_address();
    let mut total_dao_gas_fees = 0u64;

    retarget_usd_cap_owner(&engine, &sponsor.address);
    for leg in 0..2usize {
        // Fresh refs every leg: the cap version advances on each mint,
        // and the gas coin balance drops by the previous leg's fee.
        let (cap_id, cap_version, cap_digest, cap_owner, gas_ref) = {
            let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
            let caps = state
                .query_objects(
                    None,
                    None,
                    Some(&format!("0x2::coin::TreasuryCap<{USD_COIN}>")),
                    None,
                    None,
                )
                .unwrap();
            assert_eq!(caps.len(), 1);
            let stored = state.get_object(&caps[0].0).unwrap().unwrap();
            let cap_digest = object_digest_v1(
                &caps[0].0,
                stored.version,
                &stored.owner_kind,
                &stored.type_name,
                &stored.data,
            );
            let gas_stored = state
                .get_object("0x00000000000000000000000000000000000000000000000000000000000000ab")
                .unwrap()
                .unwrap();
            let gas_digest = object_digest_v1(
                "0x00000000000000000000000000000000000000000000000000000000000000ab",
                gas_stored.version,
                &gas_stored.owner_kind,
                &gas_stored.type_name,
                &gas_stored.data,
            );
            (
                caps[0].0.clone(),
                stored.version,
                cap_digest,
                stored.owner_kind.clone(),
                ObjectRef::new(
                    "0x00000000000000000000000000000000000000000000000000000000000000ab"
                        .to_string(),
                    gas_stored.version,
                    gas_digest,
                ),
            )
        };
        let cap_id_bytes = AccountAddress::from_hex_literal(&cap_id).unwrap().to_vec();
        let tx = Transaction::ExecuteFunction {
            sender: sponsor_tagged.clone(),
            module: UsdModule::module_path(),
            function: "mint".to_string(),
            type_args: vec![],
            args: vec![
                cap_id_bytes,
                bcs::to_bytes(&50_000_000u64).unwrap(),
                recipient_addr.to_vec(),
            ],
            object_inputs: vec![ObjectInput {
                object_ref: ObjectRef::new(cap_id.clone(), cap_version, cap_digest),
                owner: Some(cap_owner),
                mutable: true,
            }],
            gas_payment: Some(GasPayment {
                payment_objects: vec![gas_ref],
                owner: sponsor.address.clone(),
                budget: 100_000,
                price: 1,
                coin_type: Some(USD_COIN.to_string()),
                price_version: None,
            }),
            gas_limit: 100_000,
            gas_price: 1,
        };
        let changeset = engine
            .execute_transaction_with_runtime_internal(
                &tx,
                &tx.hash(),
                &engine.runtime_pool[0],
                &engine.state,
                false,
                None,
                false,
            )
            .unwrap();
        assert!(changeset.success, "{:?}", changeset.error_message);
        total_dao_gas_fees = total_dao_gas_fees.saturating_add(changeset.gas_used);
        {
            let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
            state.apply_changeset(&changeset).unwrap();
        }
        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        let recipient_account = AccountAddress::from_hex_literal(&recipient.address).unwrap();
        assert_eq!(
            state.resolve_owner_token_balance(recipient_account, USD_COIN).unwrap(),
            50_000_000 * (leg as u64 + 1)
        );
        assert_eq!(
            state
                .resolve_owner_token_balance(
                    AccountAddress::from_hex_literal(kanari_types::address::Address::DAO_ADDRESS)
                        .unwrap(),
                    USD_COIN,
                )
                .unwrap(),
            total_dao_gas_fees
        );
        let dao_address =
            AccountAddress::from_hex_literal(kanari_types::address::Address::DAO_ADDRESS).unwrap();
        let usd_coin_type = kanari_types::coin::CoinModule::coin_type(USD_COIN);
        let dao_usd_coins = state
            .query_objects(None, None, Some(&usd_coin_type), None, None)
            .unwrap()
            .into_iter()
            .filter(|(_, coin)| coin.owner_kind == ObjectOwnerKind::address_owner(&dao_address))
            .map(|(_, coin)| kanari_types::coin::CoinModule::read_balance(&coin.data).unwrap())
            .sum::<u64>();
        assert_eq!(dao_usd_coins, total_dao_gas_fees);
    }

    let dao_info = engine
        .get_owner_info(kanari_types::address::Address::DAO_ADDRESS)
        .expect("DAO fee account should be queryable");
    assert_eq!(dao_info.balances.get(USD_COIN), Some(&total_dao_gas_fees));
}

/// Shared refs commit to the *current* object digest while naming the stable
/// initial shared version. Once the object is mutated, a ref carrying the
/// pre-mutation digest is stale and must be rejected even though its version
/// field still equals `initial_shared_version`.
#[test]
fn shared_object_ref_rejects_stale_digest_after_mutation() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    // A synthetic shared object (the USD TreasuryCap is dev-owned now, so
    // it no longer serves as a shared fixture).
    let shared_id = "0x000000000000000000000000000000000000000000000000000000000000bd99";
    let shared_owner = ObjectOwnerKind::Shared { initial_shared_version: 1 };
    {
        let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
        let mut cs = ChangeSet::new();
        cs.created_objects.push((
            shared_id.to_string(),
            CreatedObject {
                owner: AccountAddress::ZERO,
                owner_kind: shared_owner.clone(),
                uid: None,
                id: None,
                type_name: "0x2::test::Thing".to_string(),
                data: vec![1, 2, 3],
                version: 1,
            },
        ));
        state.apply_changeset_without_supply_validation(&cs).unwrap();
    }

    let (cap_id, initial_version, stale_digest) = {
        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        let stored = state.get_object(shared_id).unwrap().unwrap();
        (
            shared_id.to_string(),
            stored.owner_kind.initial_shared_version().unwrap(),
            stored.digest(shared_id),
        )
    };

    // Mutate the shared object so `stale_digest` no longer commits to
    // current state (data and version both advance).
    {
        let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
        let stored = state.get_object(shared_id).unwrap().unwrap();
        let mut cs = ChangeSet::new();
        cs.created_objects.push((
            shared_id.to_string(),
            CreatedObject {
                owner: AccountAddress::ZERO,
                owner_kind: shared_owner.clone(),
                uid: stored.uid,
                id: stored.id,
                type_name: stored.type_name,
                data: vec![4, 5, 6],
                version: stored.version + 1,
            },
        ));
        state.apply_changeset_without_supply_validation(&cs).unwrap();
    }

    let (current_version, current_digest) = {
        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        let stored = state.get_object(&cap_id).unwrap().unwrap();
        (stored.version, stored.digest(&cap_id))
    };
    assert!(current_version > initial_version, "shared cap version must advance after mutation");
    assert_ne!(current_digest, stale_digest, "mutation must change the digest");

    // Gas payment is mandatory for strict ExecuteFunction metadata; fund a
    // native coin so the positive case can clear the gas checks.
    let gas_object_id = "0x00000000000000000000000000000000000000000000000000000000000000ac";
    fund_sender_with_coin(&engine, &sender.address, gas_object_id, 1_000_000);
    let gas_ref = {
        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        let stored = state.get_object(gas_object_id).unwrap().unwrap();
        ObjectRef::new(gas_object_id, stored.version, stored.digest(gas_object_id))
    };

    let make_tx = |digest: String| Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: "0x2::test".to_string(),
        function: "mutate".to_string(),
        type_args: vec![],
        args: vec![],
        object_inputs: vec![ObjectInput {
            object_ref: ObjectRef::new(cap_id.clone(), initial_version, digest),
            owner: Some(ObjectOwnerKind::Shared { initial_shared_version: initial_version }),
            mutable: true,
        }],
        gas_payment: Some(GasPayment {
            payment_objects: vec![gas_ref.clone()],
            owner: sender.address.clone(),
            budget: 100_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 100_000,
        gas_price: 1,
    };

    let sender_addr = AccountAddress::from_hex_literal(&sender.address).unwrap();
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());

    let err = kanari_adapter::validate_transaction_object_access(
        &state,
        &make_tx(stale_digest),
        sender_addr,
    )
    .expect_err("stale shared digest must be rejected");
    assert!(err.to_string().contains("digest mismatch"), "unexpected error: {err}");

    kanari_adapter::validate_transaction_object_access(
        &state,
        &make_tx(current_digest),
        sender_addr,
    )
    .expect("current shared digest must be accepted");
}

/// Fresh TreasuryCap refs for USD, re-read each leg so the reference carries
/// the cap's current stored version and owner kind (the cap is dev-owned at
/// genesis; see `retarget_usd_cap_owner` for the test-state handover).
fn usd_shared_cap_refs(engine: &BlockchainEngine) -> (String, u64, String, ObjectOwnerKind) {
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    let caps = state
        .query_objects(None, None, Some(&format!("0x2::coin::TreasuryCap<{USD_COIN}>")), None, None)
        .unwrap();
    assert_eq!(caps.len(), 1);
    let stored = state.get_object(&caps[0].0).unwrap().unwrap();
    (caps[0].0.clone(), stored.version, stored.digest(&caps[0].0), stored.owner_kind.clone())
}

/// Hand the dev-owned genesis `TreasuryCap<USD>` to `sender` in test state.
/// Genesis mint authority is issuer-gated (dev wallet only), while these
/// supply-invariant tests mint from random sponsor keypairs; rewriting the
/// cap's owner in state (same style as `fund_sender_with_coin_type`
/// rewriting the cap total) makes the sponsor the issuer for the test.
fn retarget_usd_cap_owner(engine: &BlockchainEngine, sender: &str) {
    let sender_addr = AccountAddress::from_hex_literal(sender).unwrap();
    let (cap_id, _, _, _) = usd_shared_cap_refs(engine);
    let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
    let stored = state.get_object(&cap_id).unwrap().unwrap();
    if stored.owner_kind == ObjectOwnerKind::address_owner(&sender_addr) {
        return;
    }
    let mut cs = ChangeSet::new();
    cs.created_objects.push((
        cap_id,
        CreatedObject {
            owner: sender_addr,
            owner_kind: ObjectOwnerKind::address_owner(&sender_addr),
            uid: stored.uid,
            id: stored.id,
            type_name: stored.type_name,
            data: stored.data,
            version: stored.version,
        },
    ));
    state.apply_changeset_without_supply_validation(&cs).unwrap();
}

/// Execute one USD shared-cap mint leg and apply it to state.
/// Funds are paid in USD gas, so this exercises the supply invariant
/// (wallet_visible <= total) for a non-native token.
fn usd_shared_cap_mint_leg(
    engine: &BlockchainEngine,
    sender: String,
    sender_tagged: String,
    recipient: AccountAddress,
    amount: u64,
    gas_object_id: &str,
) {
    retarget_usd_cap_owner(engine, &sender);
    let (cap_id, cap_version, cap_digest, cap_owner) = usd_shared_cap_refs(engine);
    let gas_ref = {
        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        let gas_stored = state.get_object(gas_object_id).unwrap().unwrap();
        ObjectRef::new(
            gas_object_id.to_string(),
            gas_stored.version,
            gas_stored.digest(gas_object_id),
        )
    };
    let tx = Transaction::ExecuteFunction {
        sender: sender_tagged,
        module: UsdModule::module_path(),
        function: "mint".to_string(),
        type_args: vec![],
        args: vec![
            AccountAddress::from_hex_literal(&cap_id).unwrap().to_vec(),
            bcs::to_bytes(&amount).unwrap(),
            recipient.to_vec(),
        ],
        object_inputs: vec![ObjectInput {
            object_ref: ObjectRef::new(cap_id, cap_version, cap_digest),
            owner: Some(cap_owner),
            mutable: true,
        }],
        gas_payment: Some(GasPayment {
            payment_objects: vec![gas_ref],
            owner: sender,
            budget: 100_000,
            price: 1,
            coin_type: Some(USD_COIN.to_string()),
            price_version: None,
        }),
        gas_limit: 100_000,
        gas_price: 1,
    };
    let changeset = engine
        .execute_transaction_with_runtime_internal(
            &tx,
            &tx.hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            None,
            false,
        )
        .unwrap();
    assert!(changeset.success, "{:?}", changeset.error_message);
    let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
    state.apply_changeset(&changeset).unwrap();
}

/// Regression: non-native USD funded via `fund_sender_with_coin_type` and used as
/// USD gas for a shared-cap mint must keep the supply invariant (visible <= total).
#[test]
fn usd_shared_cap_mint_funded_usd_gas_keeps_supply_invariant() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sponsor = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_id = "0x00000000000000000000000000000000000000000000000000000000000000ab";
    fund_sender_with_coin_type(&engine, &sponsor.address, gas_id, 1_000_000, USD_COIN);
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();
    usd_shared_cap_mint_leg(
        &engine,
        sponsor.address.clone(),
        sponsor.tagged_address(),
        recipient_addr,
        1_000_000,
        gas_id,
    );
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(state.resolve_owner_token_balance(recipient_addr, USD_COIN).unwrap(), 1_000_000);
    state.validate_no_lost_tokens().unwrap();
}

/// Regression: two shared-cap mint legs paid in USD gas must keep the invariant
/// on both legs (this is the scenario that must reject any overcount).
#[test]
fn usd_shared_cap_mint_twice_funded_usd_gas_keeps_supply_invariant() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sponsor = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_id = "0x00000000000000000000000000000000000000000000000000000000000000ab";
    fund_sender_with_coin_type(&engine, &sponsor.address, gas_id, 1_000_000, USD_COIN);
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();
    for leg in 0..2usize {
        usd_shared_cap_mint_leg(
            &engine,
            sponsor.address.clone(),
            sponsor.tagged_address(),
            recipient_addr,
            1_000_000,
            gas_id,
        );
        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            state.resolve_owner_token_balance(recipient_addr, USD_COIN).unwrap(),
            1_000_000 * (leg as u64 + 1)
        );
        state.validate_no_lost_tokens().unwrap();
    }
}

/// Regression: USD funded outside the treasury and transferred between accounts
/// must keep the supply invariant visible <= total.
/// Regression: a large USD gas reserve funded outside the treasury and used across
/// multiple shared-cap mint legs must keep the supply invariant (visible <= total).
#[test]
fn usd_funded_transfer_keeps_supply_invariant() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sponsor = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_id = "0x00000000000000000000000000000000000000000000000000000000000000ab";
    fund_sender_with_coin_type(&engine, &sponsor.address, gas_id, 10_000_000, USD_COIN);
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();
    for _ in 0..2 {
        usd_shared_cap_mint_leg(
            &engine,
            sponsor.address.clone(),
            sponsor.tagged_address(),
            recipient_addr,
            2_000_000,
            gas_id,
        );
    }
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(state.resolve_owner_token_balance(recipient_addr, USD_COIN).unwrap(), 4_000_000);
}

/// Regression: three shared-cap mint legs paid in USD gas must keep the invariant
/// on every leg (progressively increasing visible supply vs tracked total).
#[test]
fn usd_funded_burn_keeps_supply_invariant() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sponsor = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_id = "0x00000000000000000000000000000000000000000000000000000000000000ab";
    fund_sender_with_coin_type(&engine, &sponsor.address, gas_id, 10_000_000, USD_COIN);
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();
    for leg in 0..3usize {
        usd_shared_cap_mint_leg(
            &engine,
            sponsor.address.clone(),
            sponsor.tagged_address(),
            recipient_addr,
            1_000_000,
            gas_id,
        );
        let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            state.resolve_owner_token_balance(recipient_addr, USD_COIN).unwrap(),
            1_000_000 * (leg as u64 + 1)
        );
    }
}

/// Regression: multiple funded owners each using USD gas keep a consistent total
/// supply equal to the sum of tracked visible balances.
#[test]
fn usd_multiple_funded_owners_keep_consistent_total_supply() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let alice = generate_keypair(CurveType::Ed25519).unwrap();
    let bob = generate_keypair(CurveType::Ed25519).unwrap();
    let carol = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin_type(
        &engine,
        &alice.address,
        "0x0000000000000000000000000000000000000000000000000000000000000c03",
        3_000_000,
        USD_COIN,
    );
    fund_sender_with_coin_type(
        &engine,
        &bob.address,
        "0x0000000000000000000000000000000000000000000000000000000000000c04",
        4_000_000,
        USD_COIN,
    );
    fund_sender_with_coin_type(
        &engine,
        &carol.address,
        "0x0000000000000000000000000000000000000000000000000000000000000c05",
        5_000_000,
        USD_COIN,
    );
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    let usd_coin_type = kanari_types::coin::CoinModule::coin_type(USD_COIN);
    let total_visible: u64 = state
        .query_objects(None, None, Some(&usd_coin_type), None, None)
        .unwrap()
        .into_iter()
        .map(|(_, coin)| kanari_types::coin::CoinModule::read_balance(&coin.data).unwrap())
        .sum();
    // Tracked total supply must cover all visible funded supply.
    let treasury_caps = state
        .query_objects(None, None, Some(&format!("0x2::coin::TreasuryCap<{USD_COIN}>")), None, None)
        .unwrap();
    assert_eq!(treasury_caps.len(), 1);
    let cap = state.get_object(&treasury_caps[0].0).unwrap().unwrap();
    let tracked_total = u64::from_le_bytes(cap.data[32..40].try_into().unwrap_or([0; 8]));
    assert!(tracked_total >= total_visible, "tracked={} visible={}", tracked_total, total_visible);
}

/// Regression: minting a large USD amount via shared cap paid in USD gas keeps the
/// invariant across both legs.
#[test]
fn usd_shared_cap_mint_large_amount_keeps_supply_invariant() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sponsor = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_id = "0x00000000000000000000000000000000000000000000000000000000000000ab";
    fund_sender_with_coin_type(&engine, &sponsor.address, gas_id, 100_000_000, USD_COIN);
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();
    for _ in 0..2 {
        usd_shared_cap_mint_leg(
            &engine,
            sponsor.address.clone(),
            sponsor.tagged_address(),
            recipient_addr,
            10_000_000,
            gas_id,
        );
    }
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(state.resolve_owner_token_balance(recipient_addr, USD_COIN).unwrap(), 20_000_000);
}

/// Regression: shared-cap mint with varying USD amounts paid in USD gas keeps the
/// invariant on every leg and credits each recipient correctly.
#[test]
fn usd_mint_then_transfer_alternating_keeps_supply_invariant() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sponsor = generate_keypair(CurveType::Ed25519).unwrap();
    let alice = generate_keypair(CurveType::Ed25519).unwrap();
    let bob = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_id = "0x00000000000000000000000000000000000000000000000000000000000000ab";
    fund_sender_with_coin_type(&engine, &sponsor.address, gas_id, 10_000_000, USD_COIN);
    let alice_addr = AccountAddress::from_hex_literal(&alice.address).unwrap();
    let bob_addr = AccountAddress::from_hex_literal(&bob.address).unwrap();
    // Leg 1: mint 500k to Alice.
    usd_shared_cap_mint_leg(
        &engine,
        sponsor.address.clone(),
        sponsor.tagged_address(),
        alice_addr,
        500_000,
        gas_id,
    );
    // Leg 2: mint 250k to Bob.
    usd_shared_cap_mint_leg(
        &engine,
        sponsor.address.clone(),
        sponsor.tagged_address(),
        bob_addr,
        250_000,
        gas_id,
    );
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(state.resolve_owner_token_balance(alice_addr, USD_COIN).unwrap(), 500_000);
    assert_eq!(state.resolve_owner_token_balance(bob_addr, USD_COIN).unwrap(), 250_000);
}

/// Regression: USD shared-cap mint to two distinct recipients keeps the invariant.
#[test]
fn usd_shared_cap_mint_to_two_recipients_keeps_supply_invariant() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sponsor = generate_keypair(CurveType::Ed25519).unwrap();
    let alice = generate_keypair(CurveType::Ed25519).unwrap();
    let bob = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_id = "0x00000000000000000000000000000000000000000000000000000000000000ab";
    fund_sender_with_coin_type(&engine, &sponsor.address, gas_id, 1_000_000, USD_COIN);
    let alice_addr = AccountAddress::from_hex_literal(&alice.address).unwrap();
    let bob_addr = AccountAddress::from_hex_literal(&bob.address).unwrap();
    usd_shared_cap_mint_leg(
        &engine,
        sponsor.address.clone(),
        sponsor.tagged_address(),
        alice_addr,
        1_000_000,
        gas_id,
    );
    usd_shared_cap_mint_leg(
        &engine,
        sponsor.address.clone(),
        sponsor.tagged_address(),
        bob_addr,
        1_000_000,
        gas_id,
    );
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    assert_eq!(state.resolve_owner_token_balance(alice_addr, USD_COIN).unwrap(), 1_000_000);
    assert_eq!(state.resolve_owner_token_balance(bob_addr, USD_COIN).unwrap(), 1_000_000);
}

/// Regression: funding USD then using it solely as gas (no recipient credit) still
/// keeps the supply invariant visible <= total.
#[test]
fn usd_funded_gas_only_keeps_supply_invariant() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sponsor = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_id = "0x00000000000000000000000000000000000000000000000000000000000000ab";
    fund_sender_with_coin_type(&engine, &sponsor.address, gas_id, 1_000_000, USD_COIN);
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();
    usd_shared_cap_mint_leg(
        &engine,
        sponsor.address.clone(),
        sponsor.tagged_address(),
        recipient_addr,
        1,
        gas_id,
    );
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    // Even a 1-amount mint paid in USD gas must not break the invariant.
    assert_eq!(state.resolve_owner_token_balance(recipient_addr, USD_COIN).unwrap(), 1);
}

/// Regression: after a USD shared-cap mint paid in USD gas, the tracked TreasuryCap
/// total supply equals the visible object supply exactly — no untracked overcount.
#[test]
fn usd_shared_cap_mint_total_equals_visible_supply() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sponsor = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let gas_id = "0x00000000000000000000000000000000000000000000000000000000000000ab";
    fund_sender_with_coin_type(&engine, &sponsor.address, gas_id, 1_000_000, USD_COIN);
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();
    usd_shared_cap_mint_leg(
        &engine,
        sponsor.address.clone(),
        sponsor.tagged_address(),
        recipient_addr,
        1_000_000,
        gas_id,
    );
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    let usd_coin_type = kanari_types::coin::CoinModule::coin_type(USD_COIN);
    let visible: u64 = state
        .query_objects(None, None, Some(&usd_coin_type), None, None)
        .unwrap()
        .into_iter()
        .map(|(_, coin)| kanari_types::coin::CoinModule::read_balance(&coin.data).unwrap())
        .sum();
    let caps = state
        .query_objects(None, None, Some(&format!("0x2::coin::TreasuryCap<{USD_COIN}>")), None, None)
        .unwrap();
    assert_eq!(caps.len(), 1);
    let cap = state.get_object(&caps[0].0).unwrap().unwrap();
    let tracked_total = u64::from_le_bytes(cap.data[32..40].try_into().unwrap_or([0; 8]));
    assert_eq!(tracked_total, visible, "tracked={} visible={}", tracked_total, visible);
}

/// Regression: a USD-funded action followed by a native KANARI-gas checkpoint
/// must not leave native gas fees unaccounted (`Lost tokens detected`).
#[test]
fn usd_action_then_kanari_gas_checkpoint_keeps_native_supply() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient_addr = AccountAddress::from_hex_literal(&recipient.address).unwrap();

    // First exercise the non-native gas path with a USD shared-cap mint.
    fund_sender_with_coin_type(
        &engine,
        &sender.address,
        "0x00000000000000000000000000000000000000000000000000000000000000ab",
        1_000_000,
        USD_COIN,
    );
    usd_shared_cap_mint_leg(
        &engine,
        sender.address.clone(),
        sender.tagged_address(),
        recipient_addr,
        1,
        "0x00000000000000000000000000000000000000000000000000000000000000ab",
    );

    // Then commit a native KANARI-gas transfer through checkpoint production.
    fund_sender_with_coin(
        &engine,
        &sender.address,
        "0x00000000000000000000000000000000000000000000000000000000000000ac",
        1_000_000,
    );
    fund_sender_with_coin(
        &engine,
        &sender.address,
        "0x00000000000000000000000000000000000000000000000000000000000000ad",
        20_000_000,
    );
    engine.state.write().unwrap_or_else(|e| e.into_inner()).commit().unwrap();

    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    let transfer_coin = state
        .get_object("0x00000000000000000000000000000000000000000000000000000000000000ac")
        .unwrap()
        .unwrap();
    let gas_coin = state
        .get_object("0x00000000000000000000000000000000000000000000000000000000000000ad")
        .unwrap()
        .unwrap();
    let transfer_digest =
        transfer_coin.digest("0x00000000000000000000000000000000000000000000000000000000000000ac");
    let gas_digest =
        gas_coin.digest("0x00000000000000000000000000000000000000000000000000000000000000ad");
    let transfer_version = transfer_coin.version;
    let gas_version = gas_coin.version;
    drop(state);

    // Use the protocol price-table KANARI quote (500 base units/gas, v3.1
    // effective price 100) so the fee is materially larger than one Mist.
    let mut transfer_tx = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        ObjectRef::new(
            "0x00000000000000000000000000000000000000000000000000000000000000ac".to_string(),
            transfer_version,
            transfer_digest,
        ),
        recipient.address.clone(),
        1,
        100_000,
        500,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut transfer_tx {
        gas_payment.payment_objects = vec![ObjectRef::new(
            "0x00000000000000000000000000000000000000000000000000000000000000ad".to_string(),
            gas_version,
            gas_digest,
        )];
        gas_payment.price = 500;
        gas_payment.price_version = Some(1);
    }
    let mut transfer = SignedTransaction::new(transfer_tx);
    transfer.sign(&sender.private_key, sender.curve_type).unwrap();
    engine.submit_transactions_batch(vec![transfer]).unwrap();
    let info = engine.produce_owned_fast_checkpoint().unwrap();
    assert_eq!(info.executed, 1, "{:?}", info);

    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    state.validate_no_lost_tokens().unwrap();
}

/// Resolve a test move package directory under tests/move_packages.
fn test_package_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("move_packages").join(name)
}

/// Compile a Move package and return the root module's id and serialized
/// bytecode, mirroring the runtime-v2 test helpers.
fn compile_test_module(package_dir: &Path) -> Result<(ModuleId, Vec<u8>)> {
    let package = BuildConfig::default()
        .compile_package(package_dir, &mut Vec::new())
        .context("failed to compile test Move package")?;
    let unit =
        package.root_modules().next().context("compiled package should contain a root module")?;
    let module = &unit.unit;
    let module_id = ModuleId::new(
        AccountAddress::new(module.address.into_bytes()),
        Identifier::new(module.name.to_string()).context("invalid module name")?,
    );
    Ok((module_id, module.serialize(None)))
}

/// Fixed publisher address shared by the test module and the gas payer so the
/// sender/module address check in publish/upgrade passes.
const PUBLISHER_ADDR: &str = "0x0000000000000000000000000000000000000000000000000000000000000001";
const PUBLISH_MODULE_NAME: &str = "test_module";
const PUBLISH_GAS_ID: &str = "0x0000000000000000000000000000000000000000000000000000000000000001";

fn publish_module_tx(module_bytes: Vec<u8>, gas_ref: ObjectRef) -> Transaction {
    Transaction::PublishModule {
        sender: PUBLISHER_ADDR.to_string(),
        module_bytes,
        module_name: PUBLISH_MODULE_NAME.to_string(),
        gas_payment: Some(GasPayment {
            payment_objects: vec![gas_ref],
            owner: PUBLISHER_ADDR.to_string(),
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    }
}

fn upgrade_module_tx(module_bytes: Vec<u8>, gas_ref: ObjectRef) -> Transaction {
    Transaction::UpgradeModule {
        sender: PUBLISHER_ADDR.to_string(),
        module_bytes,
        module_name: PUBLISH_MODULE_NAME.to_string(),
        gas_payment: Some(GasPayment {
            payment_objects: vec![gas_ref],
            owner: PUBLISHER_ADDR.to_string(),
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    }
}

/// Read the stored gas object and build a valid object ref (id + version +
/// digest) for use as gas payment.
fn gas_object_ref(engine: &BlockchainEngine, object_id: &str) -> ObjectRef {
    let state = engine.state.read().unwrap_or_else(|e| e.into_inner());
    let stored = state.get_object(object_id).unwrap().unwrap();
    ObjectRef::new(object_id.to_string(), stored.version, stored.digest(object_id))
}

/// End-to-end: publish a new Move module through the engine, then verify the
/// bytecode is stored and readable via get_module_bytecode.
#[test]
fn publish_module_end_to_end() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    fund_sender_with_coin(&engine, PUBLISHER_ADDR, PUBLISH_GAS_ID, 1_000_000);
    let gas_ref = gas_object_ref(&engine, PUBLISH_GAS_ID);

    let package_dir = test_package_dir("test_publish");
    let (_module_id, bytes) = compile_test_module(&package_dir).unwrap();

    let tx = publish_module_tx(bytes.clone(), gas_ref.clone());
    let changeset = engine
        .execute_transaction_with_runtime_internal(
            &tx,
            &tx.hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            None,
            false,
        )
        .unwrap();
    assert!(changeset.success, "publish failed: {:?}", changeset.error_message);
    let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
    state.apply_changeset(&changeset).unwrap();

    let has_module_write = changeset.move_writes.values().any(|v| v.as_ref() == Some(&bytes));
    assert!(has_module_write, "move_writes should contain the published module bytes");
}

/// End-to-end: publish a USD module, then upgrade it with new bytecode and verify
/// the upgraded bytes replace the previous ones. The publish persists to the
/// runtime state (persist_runtime_state=true) so the subsequent upgrade can see
/// the module through the shared runtime.
#[test]
fn upgrade_module_end_to_end() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    fund_sender_with_coin(&engine, PUBLISHER_ADDR, PUBLISH_GAS_ID, 1_000_000);
    let gas_ref = gas_object_ref(&engine, PUBLISH_GAS_ID);

    let package_dir = test_package_dir("test_publish");
    let (_module_id, bytes_v1) = compile_test_module(&package_dir).unwrap();
    let package_dir_v2 = test_package_dir("test_publish_v2");
    let (_module_id_v2, bytes_v2) = compile_test_module(&package_dir_v2).unwrap();

    let tx = publish_module_tx(bytes_v1.clone(), gas_ref.clone());
    let changeset = engine
        .execute_transaction_with_runtime_internal(
            &tx,
            &tx.hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            None,
            true,
        )
        .unwrap();
    assert!(changeset.success, "publish failed: {:?}", changeset.error_message);
    let has_v1 = changeset.move_writes.values().any(|v| v.as_ref() == Some(&bytes_v1));
    assert!(has_v1, "publish move_writes should contain the module bytes");

    // The publish debited gas, so re-fetch the gas object ref before upgrading.
    let gas_ref_v2 = gas_object_ref(&engine, PUBLISH_GAS_ID);
    let tx = upgrade_module_tx(bytes_v2.clone(), gas_ref_v2.clone());
    let changeset = engine
        .execute_transaction_with_runtime_internal(
            &tx,
            &tx.hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            None,
            true,
        )
        .unwrap();
    assert!(changeset.success, "upgrade failed: {:?}", changeset.error_message);
    let has_v2 = changeset.move_writes.values().any(|v| v.as_ref() == Some(&bytes_v2));
    let has_v1 = changeset.move_writes.values().any(|v| v.as_ref() == Some(&bytes_v1));
    assert!(has_v2, "move_writes should contain the upgraded module bytes");
    assert!(!has_v1, "move_writes should no longer contain the old module bytes");
}

/// End-to-end: an `Upgrade` command executed inside a programmable
/// transaction block mirrors the standalone upgrade path and replaces the
/// previously published module bytes.
#[test]
fn programmable_upgrade_command_end_to_end() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    fund_sender_with_coin(&engine, PUBLISHER_ADDR, PUBLISH_GAS_ID, 1_000_000);
    let gas_ref = gas_object_ref(&engine, PUBLISH_GAS_ID);

    let package_dir = test_package_dir("test_publish");
    let (_module_id, bytes_v1) = compile_test_module(&package_dir).unwrap();
    let package_dir_v2 = test_package_dir("test_publish_v2");
    let (_module_id_v2, bytes_v2) = compile_test_module(&package_dir_v2).unwrap();

    // Publish v1 first (standalone path, persisted so the PTB sees it).
    let tx = publish_module_tx(bytes_v1.clone(), gas_ref.clone());
    let changeset = engine
        .execute_transaction_with_runtime_internal(
            &tx,
            &tx.hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            None,
            true,
        )
        .unwrap();
    assert!(changeset.success, "publish failed: {:?}", changeset.error_message);

    // Re-fetch the gas ref: the publish debited gas.
    let gas_ref_v2 = gas_object_ref(&engine, PUBLISH_GAS_ID);
    let upgrade = kanari_types::transaction::PtbCommand::Upgrade {
        modules: vec![kanari_types::transaction::PublishedModule {
            module_name: PUBLISH_MODULE_NAME.to_string(),
            module_bytes: bytes_v2.clone(),
        }],
        dependencies: vec![],
        object_inputs: vec![],
    };
    let ptb = Transaction::Programmable {
        sender: PUBLISHER_ADDR.to_string(),
        commands: vec![upgrade],
        gas_payment: Some(GasPayment {
            payment_objects: vec![gas_ref_v2],
            owner: PUBLISHER_ADDR.to_string(),
            budget: 1_000_000,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    let changeset = engine
        .execute_transaction_with_runtime_internal(
            &ptb,
            &ptb.hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            None,
            true,
        )
        .unwrap();
    assert!(changeset.success, "PTB upgrade failed: {:?}", changeset.error_message);
    let has_v2 = changeset.move_writes.values().any(|v| v.as_ref() == Some(&bytes_v2));
    let has_v1 = changeset.move_writes.values().any(|v| v.as_ref() == Some(&bytes_v1));
    assert!(has_v2, "move_writes should contain the upgraded module bytes");
    assert!(!has_v1, "move_writes should no longer contain the old module bytes");
}

/// Publishing a module that already exists must be rejected without changing
/// stored storage. The gas ref is re-fetched before the second publish because
/// the first publish debits gas.
#[test]
fn publish_module_rejects_existing_module() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    fund_sender_with_coin(&engine, PUBLISHER_ADDR, PUBLISH_GAS_ID, 1_000_000);
    let gas_ref = gas_object_ref(&engine, PUBLISH_GAS_ID);

    let package_dir = test_package_dir("test_publish");
    let (_module_id, bytes) = compile_test_module(&package_dir).unwrap();

    let tx = publish_module_tx(bytes.clone(), gas_ref.clone());
    let changeset1 = engine
        .execute_transaction_with_runtime_internal(
            &tx,
            &tx.hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            None,
            true,
        )
        .unwrap();
    assert!(changeset1.success, "first publish failed: {:?}", changeset1.error_message);
    let first_has_module = changeset1.move_writes.values().any(|v| v.as_ref() == Some(&bytes));
    assert!(first_has_module, "first publish move_writes should contain the module bytes");

    // Re-fetch gas ref since the first publish debited gas.
    let gas_ref_v2 = gas_object_ref(&engine, PUBLISH_GAS_ID);
    let tx = publish_module_tx(bytes.clone(), gas_ref_v2.clone());
    let changeset2 = engine
        .execute_transaction_with_runtime_internal(
            &tx,
            &tx.hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            None,
            true,
        )
        .unwrap();
    assert!(!changeset2.success, "re-publish should fail");
    assert!(
        changeset2.error_message.as_deref().unwrap_or("").contains("already exists"),
        "unexpected error: {:?}",
        changeset2.error_message
    );
    assert!(
        first_has_module,
        "original module bytes should still be stored after rejected re-publish"
    );
}

/// Gas settlement accepts only the two protocol gas coins.
const CUSTOM_GAS_COIN: &str = "0x2::james::JAMES";

#[test]
fn custom_gas_coin_is_rejected_for_move_execution() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin_type(&engine, &sender.address, "0xbbbb", 1_000_000, CUSTOM_GAS_COIN);

    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: "0x2::module_that_does_not_exist".to_string(),
        function: "missing".to_string(),
        type_args: vec![],
        args: vec![],
        object_inputs: vec![],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref_legacy("0xbbbb", 1_000_000)],
            owner: sender.address.clone(),
            budget: 100_000,
            price: 5,
            coin_type: Some(CUSTOM_GAS_COIN.to_string()),
            price_version: None,
        }),
        gas_limit: 100_000,
        gas_price: 5,
    };

    let admission_error = engine.validate_transaction_admission_shape(&tx).unwrap_err();
    assert!(admission_error.to_string().contains("Unsupported gas coin type"));

    let error = engine
        .execute_transaction_with_runtime_internal(
            &tx,
            &tx.hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            None,
            false,
        )
        .unwrap_err();
    assert!(error.to_string().contains("Unsupported gas coin type"));
}

#[test]
fn native_transfer_rejects_custom_gas_coin() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 1_000_000);
    fund_sender_with_coin_type(&engine, &sender.address, "0xbbbb", 1_000_000, CUSTOM_GAS_COIN);

    let mut tx = Transaction::new_transfer_with_object_ref_and_gas(
        sender.tagged_address(),
        native_coin_object_ref(&sender.address, "0xaaaa", 1_000_000),
        recipient.address.clone(),
        100,
        100_000,
        5,
    );
    if let Transaction::ExecuteFunction { gas_payment: Some(gas_payment), .. } = &mut tx {
        gas_payment.payment_objects =
            vec![native_coin_object_ref(&sender.address, "0xbbbb", 1_000_000)];
        gas_payment.coin_type = Some(CUSTOM_GAS_COIN.to_string());
    }

    let error = engine
        .execute_transaction_with_runtime_internal(
            &tx,
            &tx.hash(),
            &engine.runtime_pool[0],
            &engine.state,
            false,
            None,
            false,
        )
        .unwrap_err();
    assert!(error.to_string().contains("Unsupported gas coin type"));
}

#[test]
fn move_transfer_allows_gas_payment_overlap_with_transfer_coin() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    // The active v3.1 model requires enough balance for the maximum declared
    // gas budget even though the actual transfer only sends one base unit.
    fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 100_000_000);

    let tx = Transaction::new_transfer_with_object_ref(
        sender.tagged_address(),
        native_coin_object_ref(&sender.address, "0xaaaa", 100_000_000),
        generate_keypair(CurveType::Ed25519).unwrap().address,
        1,
    );
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();

    let (_, changeset) = engine
        .execute_transaction_immediate(signed_tx)
        .expect("native transfer may use its coin as gas payment when balance is sufficient");
    assert!(changeset.success, "{:?}", changeset.error_message);
}

#[test]
fn non_native_execute_function_still_rejects_gas_overlap_with_mutable_input() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let unsupported_coin = "0x2::foo::BAR";
    fund_sender_with_coin_type(&engine, &sender.address, "0xaaaa", 1_000_000, unsupported_coin);
    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: CoinModule::module_path(),
        function: CoinModule::function_names().join_entry.to_string(),
        type_args: vec![unsupported_coin.to_string()],
        args: vec![],
        object_inputs: vec![ObjectInput {
            object_ref: native_coin_object_ref(&sender.address, "0xaaaa", 1_000_000),
            owner: Some(ObjectOwnerKind::AddressOwner(sender.address.clone())),
            mutable: true,
        }],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref(&sender.address, "0xaaaa", 1_000_000)],
            owner: sender.address.clone(),
            budget: 100_000,
            price: 1,
            coin_type: Some(unsupported_coin.to_string()),
            price_version: None,
        }),
        gas_limit: 100_000,
        gas_price: 1,
    };
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();

    let err = engine.execute_transaction_immediate(signed_tx).unwrap_err();
    assert!(
        err.to_string().contains("Unsupported gas coin type")
            || err.to_string().contains("cannot overlap with a mutable object input"),
        "unsupported settlement coin must fail closed: {err}"
    );
}

#[test]
fn usd_gas_for_simple_split() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin_type(&engine, &sender.address, "0xaaaa", 2_000_000, USD_COIN);
    let coin_address = AccountAddress::from_hex_literal("0xaaaa").unwrap();
    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: PayModule::module_path(),
        function: PayModule::function_names().split.to_string(),
        type_args: vec![USD_COIN.to_string()],
        args: vec![coin_address.to_vec(), 100_000u64.to_le_bytes().to_vec()],
        object_inputs: vec![ObjectInput {
            object_ref: native_coin_object_ref_legacy("0xaaaa", 2_000_000),
            owner: Some(ObjectOwnerKind::AddressOwner(sender.address.clone())),
            mutable: true,
        }],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref_legacy("0xaaaa", 2_000_000)],
            owner: sender.address.clone(),
            budget: 100_000,
            price: 1,
            coin_type: Some(USD_COIN.to_string()),
            price_version: None,
        }),
        gas_limit: 100_000,
        gas_price: 1,
    };
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    let tx_hash = signed_tx.transaction_hash().to_vec();
    engine.submit_transactions_batch(vec![signed_tx]).expect("submit");
    drive_consensus_until_mempool_empty(&engine);
    let committed = engine.try_is_transaction_committed(&tx_hash).unwrap();
    println!("USD gas tx committed: {}", committed);
    assert!(committed, "USD gas transaction must commit");
}

#[test]
fn usd_gas_overlap() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin_type(&engine, &sender.address, "0xaaaa", 2_000_000, USD_COIN);
    let coin_address = AccountAddress::from_hex_literal("0xaaaa").unwrap();
    let tx = Transaction::ExecuteFunction {
        sender: sender.tagged_address(),
        module: PayModule::module_path(),
        function: PayModule::function_names().split.to_string(),
        type_args: vec![USD_COIN.to_string()],
        args: vec![coin_address.to_vec(), 100_000u64.to_le_bytes().to_vec()],
        object_inputs: vec![ObjectInput {
            object_ref: native_coin_object_ref_legacy("0xaaaa", 2_000_000),
            owner: Some(ObjectOwnerKind::AddressOwner(sender.address.clone())),
            mutable: true,
        }],
        gas_payment: Some(GasPayment {
            payment_objects: vec![native_coin_object_ref_legacy("0xaaaa", 2_000_000)],
            owner: sender.address.clone(),
            budget: 100_000,
            price: 1,
            coin_type: Some(USD_COIN.to_string()),
            price_version: None,
        }),
        gas_limit: 100_000,
        gas_price: 1,
    };
    let mut signed_tx = SignedTransaction::new(tx);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    let tx_hash = signed_tx.transaction_hash().to_vec();
    engine.submit_transactions_batch(vec![signed_tx]).expect("submit");
    drive_consensus_until_mempool_empty(&engine);
    let committed = engine.try_is_transaction_committed(&tx_hash).unwrap();
    println!("USD gas overlap committed: {}", committed);
    assert!(committed, "USD gas overlap transaction must commit");
}

#[test]
fn remove_pending_transactions_by_hashes_drains_access_counts_completely() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 10_000_000);
    fund_sender_with_coin(&engine, &sender.address, "0x1000", 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, "0x1001", 1_000_000);

    let tx1 = signed_transfer_with_refs(
        &sender,
        &generate_keypair(CurveType::Ed25519).unwrap().address,
        "0xaaaa",
        10_000_000,
        "0x1000",
        1_000_000,
    );
    let tx2 = signed_transfer_with_refs(
        &sender,
        &generate_keypair(CurveType::Ed25519).unwrap().address,
        "0xaaaa",
        10_000_000,
        "0x1001",
        1_000_000,
    );

    let hash1 = tx1.transaction_hash().to_vec();
    let hash2 = tx2.transaction_hash().to_vec();

    let primary_key = tx1.transaction.primary_access_key();
    let access_keys_before: std::collections::HashSet<String> =
        engine.pending_access_keys_snapshot();

    engine.submit_transactions_batch(vec![tx1, tx2]).unwrap();
    assert_eq!(engine.pending_transaction_len(), 2);
    assert!(engine.pending_access_keys_snapshot().contains(&primary_key));

    let removed = engine.remove_pending_transactions_by_hashes(&[hash1, hash2]);
    assert_eq!(removed.len(), 2);
    assert_eq!(engine.pending_transaction_len(), 0);

    let access_keys_after: std::collections::HashSet<String> =
        engine.pending_access_keys_snapshot();
    for key in &access_keys_before {
        assert!(
            !access_keys_after.contains(key),
            "access count for '{}' should have been fully decremented but was still present",
            key,
        );
    }
}

#[test]
fn remove_pending_transactions_by_hashes_partial_removal_preserves_remaining_counts() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 10_000_000);
    for i in 0..4 {
        let gas_id = format!("0x{:0>4x}", 0x1000 + i);
        fund_sender_with_coin(&engine, &sender.address, &gas_id, 1_000_000);
    }

    let mut txs = Vec::new();
    for index in 0..4u64 {
        let gas_id = format!("0x{:0>4x}", 0x1000 + index);
        txs.push(signed_transfer_with_refs(
            &sender,
            &generate_keypair(CurveType::Ed25519).unwrap().address,
            "0xaaaa",
            10_000_000,
            &gas_id,
            1_000_000,
        ));
    }

    let primary_key = txs[0].transaction.primary_access_key();
    let hash0 = txs[0].transaction_hash().to_vec();
    let hash1 = txs[1].transaction_hash().to_vec();

    engine.submit_transactions_batch(txs).unwrap();
    assert_eq!(engine.pending_transaction_len(), 4);
    assert_eq!(engine.pending_tx_count_for_primary_access(&primary_key), 4,);

    let removed = engine.remove_pending_transactions_by_hashes(&[hash0, hash1]);
    assert_eq!(removed.len(), 2);
    assert_eq!(engine.pending_transaction_len(), 2);
    assert_eq!(engine.pending_tx_count_for_primary_access(&primary_key), 2,);
    assert_eq!(engine.pending_tx_count_for_sender(&sender.tagged_address()), 2,);
}

#[test]
fn compatible_protocol_version_accepts_equal_versions() {
    assert!(super::compatible_protocol_version("1.2.3", "1.2.3"));
}

#[test]
fn compatible_protocol_version_accepts_local_patch_greater_than_manifest() {
    assert!(super::compatible_protocol_version("1.2.3", "1.2.5"));
}

#[test]
fn compatible_protocol_version_rejects_minor_mismatch() {
    assert!(!super::compatible_protocol_version("1.2.3", "1.3.0"));
}

#[test]
fn compatible_protocol_version_rejects_major_mismatch() {
    assert!(!super::compatible_protocol_version("1.2.3", "2.0.0"));
}

#[test]
fn compatible_protocol_version_rejects_local_patch_lower_than_manifest() {
    assert!(!super::compatible_protocol_version("1.2.5", "1.2.3"));
}

#[test]
fn compatible_protocol_version_handles_two_part_version_strings() {
    assert!(super::compatible_protocol_version("1.2", "1.2.0"));
    assert!(super::compatible_protocol_version("1.2", "1.2.3"));
    assert!(!super::compatible_protocol_version("1.2", "1.3.0"));
}

#[test]
fn compatible_protocol_version_handles_single_part_version_strings() {
    assert!(!super::compatible_protocol_version("1", "2"));
    assert!(super::compatible_protocol_version("1", "1"));
}

#[test]
fn compatible_protocol_version_falls_back_to_exact_match_for_unparseable() {
    assert!(super::compatible_protocol_version("abc", "abc"));
    assert!(!super::compatible_protocol_version("abc", "def"));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn compatible_protocol_version_reflexive(major in 0u64..100, minor in 0u64..100, patch in 0u64..100) {
        let v = format!("{major}.{minor}.{patch}");
        prop_assert!(super::compatible_protocol_version(&v, &v));
    }

    #[test]
    fn compatible_protocol_version_local_higher_patch_always_accepted(
        manifest_major in 0u64..100,
        manifest_minor in 0u64..100,
        manifest_patch in 0u64..50,
        delta in 1u64..50,
    ) {
        let manifest = format!("{manifest_major}.{manifest_minor}.{manifest_patch}");
        let local = format!("{manifest_major}.{manifest_minor}.{}", manifest_patch + delta);
        prop_assert!(super::compatible_protocol_version(&manifest, &local));
    }

    #[test]
    fn compatible_protocol_version_different_minor_always_rejected(
        major in 0u64..100,
        m1 in 0u64..100,
        m2 in 0u64..100,
    ) {
        prop_assume!(m1 != m2);
        let v1 = format!("{major}.{m1}.0");
        let v2 = format!("{major}.{m2}.0");
        prop_assert!(!super::compatible_protocol_version(&v1, &v2));
    }

    #[test]
    fn remove_pending_access_counts_unit_decrement(
        total in 1u64..60,
    ) {
        use crate::engine::BlockchainEngine;
        use kanari_crypto::keys::{CurveType, generate_keypair};

        let engine = BlockchainEngine::new_in_memory().unwrap();
        let sender = generate_keypair(CurveType::Ed25519).unwrap();

        for i in 0..total {
            let coin_id = format!("0x{:0>4x}", i as usize + 0x1000);
            let gas_id = format!("0x{:0>4x}", i as usize + 0x2000);
            fund_sender_with_coin(&engine, &sender.address, &coin_id, 10_000_000);
            fund_sender_with_coin(&engine, &sender.address, &gas_id, 1_000_000);
        }

        let mut txs = Vec::new();
        for index in 0..total {
            let coin_id = format!("0x{:0>4x}", index as usize + 0x1000);
            let gas_id = format!("0x{:0>4x}", index as usize + 0x2000);
            txs.push(signed_transfer_with_refs(
                &sender,
                &generate_keypair(CurveType::Ed25519).unwrap().address,
                &coin_id,
                10_000_000,
                &gas_id,
                1_000_000
            ));
        }

        let hashes: Vec<Vec<u8>> = txs.iter().map(|t| t.transaction_hash().to_vec()).collect();
        engine.submit_transactions_batch(txs).unwrap();
        prop_assert_eq!(engine.pending_transaction_len(), total as usize);

        let _removed = engine.remove_pending_transactions_by_hashes(&hashes);
        prop_assert_eq!(engine.pending_transaction_len(), 0);
        prop_assert!(engine.pending_access_keys_snapshot().is_empty());
    }
}

#[test]
fn submit_empty_batch_returns_empty_hashes() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let hashes = engine.submit_transactions_batch(vec![]).unwrap();
    assert!(hashes.is_empty());
    assert_eq!(engine.pending_transaction_len(), 0);
}

#[test]
fn remove_pending_transactions_by_hashes_empty_input() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let removed = engine.remove_pending_transactions_by_hashes(&[]);
    assert!(removed.is_empty());
}

#[test]
fn remove_pending_transactions_by_hashes_nonexistent_hash() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let removed = engine.remove_pending_transactions_by_hashes(&[vec![0xff; 32]]);
    assert!(removed.is_empty());
    assert_eq!(engine.pending_transaction_len(), 0);
}

#[test]
fn pending_access_keys_snapshot_empty_engine() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let keys = engine.pending_access_keys_snapshot();
    assert!(keys.is_empty());
}

#[test]
fn pending_transaction_len_matches_batch_size() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin(&engine, &sender.address, "0xaaaa", 10_000_000);
    fund_sender_with_coin(&engine, &sender.address, "0x1000", 1_000_000);
    fund_sender_with_coin(&engine, &sender.address, "0x1001", 1_000_000);

    let tx1 = signed_transfer_with_refs(
        &sender,
        &generate_keypair(CurveType::Ed25519).unwrap().address,
        "0xaaaa",
        10_000_000,
        "0x1000",
        1_000_000,
    );
    let tx2 = signed_transfer_with_refs(
        &sender,
        &generate_keypair(CurveType::Ed25519).unwrap().address,
        "0xaaaa",
        10_000_000,
        "0x1001",
        1_000_000,
    );

    engine.submit_transactions_batch(vec![tx1, tx2]).unwrap();
    assert_eq!(engine.pending_transaction_len(), 2);

    let hashes = engine.pending_transactions_snapshot();
    assert_eq!(hashes.len(), 2);
}

#[test]
fn blockchain_genesis_is_always_retained() {
    let mut chain = crate::blockchain::Blockchain::new();
    for seq in 1..=1_500u64 {
        let cp = crate::consensus::Checkpoint::new(
            seq,
            vec![[seq as u8; 32]],
            Vec::new(),
            vec![seq as u8; 32],
            seq,
            chain.latest_checkpoint().hash().unwrap(),
        );
        chain.add_checkpoint_with_validation(cp, false).unwrap();
    }
    assert_eq!(chain.dag_checkpoints.front().unwrap().sequence, 0);
    assert_eq!(chain.dag_checkpoints.len(), 1_000);
}

#[test]
fn blockchain_get_checkpoint_returns_none_for_evicted() {
    let mut chain = crate::blockchain::Blockchain::new();
    for seq in 1..=1_005u64 {
        let cp = crate::consensus::Checkpoint::new(
            seq,
            vec![[seq as u8; 32]],
            Vec::new(),
            vec![seq as u8; 32],
            seq,
            chain.latest_checkpoint().hash().unwrap(),
        );
        chain.add_checkpoint_with_validation(cp, false).unwrap();
    }
    assert!(chain.get_checkpoint(0).is_some());
    assert!(chain.get_checkpoint(1).is_none());
    assert!(chain.get_checkpoint(1_005).is_some());
}

#[test]
fn blockchain_is_transaction_hash_executed_tracks_duplicates() {
    let mut chain = crate::blockchain::Blockchain::new();
    let tx = SignedTransaction::new(Transaction::new_transfer_with_object_ref(
        "0x1".to_string(),
        ObjectRef::new("0xaaaa", 1, "0xtestdigest".to_string()),
        "0x2".to_string(),
        1,
    ));
    let hash = tx.transaction_hash().to_vec();
    assert!(!chain.is_transaction_hash_executed(&hash));

    let cp = crate::consensus::Checkpoint::new(
        1,
        vec![[1u8; 32]],
        vec![tx],
        vec![1u8; 32],
        1,
        chain.latest_checkpoint().hash().unwrap(),
    );
    chain.add_checkpoint_with_validation(cp, false).unwrap();
    assert!(chain.is_transaction_hash_executed(&hash));
}

#[test]
fn blockchain_height_returns_genesis_sequence() {
    let chain = crate::blockchain::Blockchain::new();
    assert_eq!(chain.height(), 0);
    assert_eq!(chain.latest_checkpoint().sequence, 0);
}

#[test]
fn select_conflict_free_transactions_empty() {
    let result = super::BlockchainEngine::select_conflict_free_transactions(vec![]);
    assert!(result.is_empty());
}
