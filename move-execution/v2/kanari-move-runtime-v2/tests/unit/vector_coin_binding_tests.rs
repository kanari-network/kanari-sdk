// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use std::collections::{BTreeSet, HashSet};
use std::str::FromStr;

fn coin_data(object_id: &str, balance: u64) -> Result<Vec<u8>> {
    let mut data = AccountAddress::from_hex_literal(object_id)?.to_vec();
    data.extend_from_slice(&balance.to_le_bytes());
    Ok(data)
}

fn coin_object_input(object_id: &str, owner: AccountAddress) -> ObjectInput {
    ObjectInput {
        object_ref: ObjectRef::new(object_id.to_string(), 1, "0xdigest".to_string()),
        owner: Some(ObjectOwnerKind::address_owner(&owner)),
        mutable: true,
    }
}

fn coin_balance(data: &[u8]) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&data[32..40]);
    u64::from_le_bytes(bytes)
}

fn store_coin(
    runtime: &MoveRuntime,
    object_id: &str,
    balance: u64,
    owner: AccountAddress,
) -> Result<()> {
    runtime.object_storage.store_object(StoredObject {
        id: object_id.to_string(),
        owner,
        owner_kind: ObjectOwnerKind::address_owner(&owner),
        type_name: format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN),
        data: coin_data(object_id, balance)?,
        version: 1,
    })?;
    Ok(())
}

#[test]
fn coin_vector_binding_substitutes_stored_balance_and_marks_inputs_used() -> Result<()> {
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
    let sender = kanari_types::address::Address::dev_account_address();
    let first_id = "0x15fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    let second_id = "0x25fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    let first_balance = 111u64;
    let second_balance = 222u64;

    store_coin(&runtime, first_id, first_balance, sender)?;
    store_coin(&runtime, second_id, second_balance, sender)?;

    let object_inputs =
        vec![coin_object_input(first_id, sender), coin_object_input(second_id, sender)];

    // BCS length prefix + two elements carrying forged balances.
    let mut raw_arg = vec![2u8];
    raw_arg.extend(coin_data(first_id, 1)?);
    raw_arg.extend(coin_data(second_id, 2)?);

    let expected_type: TypeTag =
        format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN).parse()?;
    let mut used_inputs = HashSet::new();
    let mut deterministic_reads = BTreeSet::new();

    let bound = runtime.bind_coin_vector_arg(
        &expected_type,
        &raw_arg,
        &object_inputs,
        &mut used_inputs,
        Some(sender),
        None,
        &mut deterministic_reads,
    )?;

    let mut expected = vec![2u8];
    expected.extend(coin_data(first_id, first_balance)?);
    expected.extend(coin_data(second_id, second_balance)?);
    assert_eq!(bound, expected, "stored balances must replace the forged balances");
    assert!(used_inputs.contains(&0), "first declared input must be marked used");
    assert!(used_inputs.contains(&1), "second declared input must be marked used");

    for object_id in [first_id, second_id] {
        let canonical = kanari_types::object::object_id_for_address(
            &AccountAddress::from_hex_literal(object_id)?,
        );
        assert!(
            deterministic_reads.contains(&format!("object:{canonical}").into_bytes()),
            "each bound coin must record an object read"
        );
    }
    Ok(())
}

#[test]
fn coin_vector_binding_rejects_undeclared_coin_id() -> Result<()> {
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
    let sender = kanari_types::address::Address::dev_account_address();
    let declared_id = "0x35fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    let forged_id = "0x45fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";

    // Even a well-formed stored object is unusable when it was not declared.
    store_coin(&runtime, declared_id, 500, sender)?;
    store_coin(&runtime, forged_id, 999, sender)?;

    let object_inputs = vec![coin_object_input(declared_id, sender)];
    let mut raw_arg = vec![1u8];
    raw_arg.extend(coin_data(forged_id, 999)?);

    let expected_type: TypeTag =
        format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN).parse()?;
    let mut used_inputs = HashSet::new();
    let mut deterministic_reads = BTreeSet::new();

    let err = runtime
        .bind_coin_vector_arg(
            &expected_type,
            &raw_arg,
            &object_inputs,
            &mut used_inputs,
            Some(sender),
            None,
            &mut deterministic_reads,
        )
        .expect_err("undeclared coin id must be rejected");

    assert!(
        format!("{err:?}").contains("not a declared object input"),
        "expected undeclared-input rejection, got {err:?}"
    );
    assert!(used_inputs.is_empty(), "a rejected vector must not consume inputs");
    assert!(deterministic_reads.is_empty(), "a rejected vector must not record reads");
    Ok(())
}

#[test]
fn join_vec_and_pay_uses_authoritative_coin_balances_end_to_end() -> Result<()> {
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
    let sender = kanari_types::address::Address::dev_account_address();
    let receiver = AccountAddress::from_hex_literal(
        "0x3141a487d7a5382bb435c0ad39a6060067765e60e45b50953a0050bcf24b03a3",
    )?;
    let first_id = "0x55fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    let second_id = "0x65fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    let first_balance = 700u64;
    let second_balance = 500u64;
    let amount = 300u64;

    store_coin(&runtime, first_id, first_balance, sender)?;
    store_coin(&runtime, second_id, second_balance, sender)?;

    // The two elements carry forged balances; the runtime must substitute the
    // stored ones before Move joins and splits them.
    let mut raw_vector = vec![2u8];
    raw_vector.extend(coin_data(first_id, 1)?);
    raw_vector.extend(coin_data(second_id, 2)?);

    let changes = runtime.execute_entry_function_with_object_context_and_persistence(
        &kanari_types::pay::PayModule::get_module_id()?,
        kanari_types::pay::PayModule::function_names().join_vec_and_pay,
        vec![TypeTag::Struct(Box::new(StructTag::from_str(kanari_types::gas_coin::GAS_COIN)?))],
        vec![raw_vector, bcs::to_bytes(&amount)?, bcs::to_bytes(&receiver)?],
        EntryFunctionObjectContext {
            object_inputs: vec![
                coin_object_input(first_id, sender),
                coin_object_input(second_id, sender),
            ],
            sender: Some(sender),
            gas_info: None,
            timestamp: None,
            tx_hash: Some(vec![7; 32]),
            persist_runtime_state: false,
            state_overlay: None,
        },
    )?;

    assert!(changes.success);
    let output_balances: Vec<u64> = changes
        .created_objects
        .iter()
        .filter(|(_, object)| object.type_.contains("coin::Coin"))
        .map(|(_, object)| coin_balance(&object.data))
        .collect();
    assert!(
        output_balances.contains(&amount),
        "payment coin must carry {amount}: {output_balances:?}"
    );
    assert!(
        output_balances.contains(&(first_balance + second_balance - amount)),
        "primary must keep the joined remainder: {output_balances:?}"
    );
    Ok(())
}
