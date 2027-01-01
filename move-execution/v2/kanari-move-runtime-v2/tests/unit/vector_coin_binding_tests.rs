// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::test_support::{coin_balance, coin_data, coin_object_input, store_coin};
use std::collections::{BTreeSet, HashSet};
use std::str::FromStr;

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
        &mut std::collections::BTreeSet::new(),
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
            deterministic_reads.contains(&crate::common::keys::object_latest_key(&canonical)),
            "each bound coin must record its latest-pointer read"
        );
        assert!(
            deterministic_reads.contains(&crate::common::keys::object_versioned_key(&canonical, 1)),
            "each bound coin must record its versioned-entry read"
        );
    }
    Ok(())
}

#[test]
fn coin_vector_binding_accepts_zero_uid_stored_data() -> Result<()> {
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
    let sender = kanari_types::address::Address::dev_account_address();
    let coin_id = "0x65fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    let stored_balance = 222u64;

    // Host-created coins may be stored with a zeroed UID prefix; only the
    // balance half carries information.
    let mut zero_uid_data = vec![0u8; 32];
    zero_uid_data.extend_from_slice(&stored_balance.to_le_bytes());
    runtime.seed_stored_object(StoredObject {
        id: coin_id.to_string(),
        owner: sender,
        owner_kind: ObjectOwnerKind::address_owner(&sender),
        type_name: format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN),
        data: zero_uid_data,
        version: 1,
    })?;

    let object_inputs = vec![coin_object_input(coin_id, sender)];
    // Element carries the real UID and a forged balance; binding must
    // rebuild it from the declared UID plus the authoritative balance.
    let mut raw_arg = vec![1u8];
    raw_arg.extend(coin_data(coin_id, 2)?);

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
        &mut std::collections::BTreeSet::new(),
    )?;

    let mut expected = vec![1u8];
    expected.extend(coin_data(coin_id, stored_balance)?);
    assert_eq!(bound, expected);
    Ok(())
}

#[test]
fn divide_into_n_return_materializes_coin_and_splits_elements() -> Result<()> {
    // A by-value Coin return is not part of VM storage effects; the
    // runtime must re-create it in the changeset (owned by the sender) and
    // split the vector return into exact per-element bytes.
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
    let sender = kanari_types::address::Address::dev_account_address();
    let coin_id = "0xb5fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    store_coin(&runtime, coin_id, 1_000, sender)?;

    let coin_module_id = move_core_types::language_storage::ModuleId::new(
        AccountAddress::from_hex_literal("0x2")?,
        move_core_types::identifier::Identifier::new("coin")?,
    );
    let (changes, returns) = runtime.execute_function_with_object_context_returns(
        &coin_module_id,
        "divide_into_n",
        vec![TypeTag::Struct(Box::new(StructTag::from_str(kanari_types::gas_coin::GAS_COIN)?))],
        vec![AccountAddress::from_hex_literal(coin_id)?.to_vec(), bcs::to_bytes(&2u64)?],
        EntryFunctionObjectContext {
            epoch: 0,
            object_inputs: vec![coin_object_input(coin_id, sender)],
            sender: Some(sender),
            gas_info: None,
            timestamp: None,
            tx_hash: Some(vec![7; 32]),
            persist_runtime_state: false,
            state_view: None,
            ids_created: 0,
        },
    )?;

    assert!(changes.success);
    assert_eq!(returns.len(), 1);
    assert_eq!(changes.return_value_elements.len(), 1);
    assert_eq!(changes.return_value_elements[0].len(), 1);
    let element = &changes.return_value_elements[0][0];
    assert_eq!(coin_balance(element), 500);
    assert!(
        changes.created_objects.iter().any(|(_, object)| &object.data == element),
        "returned coin must be materialized into the changeset: {:?}",
        changes.created_objects.iter().map(|(id, _)| id).collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn multi_version_view_feeds_predecessor_coin_balance_to_vm() -> Result<()> {
    // The MV resolver surface must shadow the base object store: with a
    // version-0 delta installing a 300-balance coin, a reader at index 1
    // executing divide_into_n sees 300 (returns 150), while reader 0 sees
    // the base 1000 (returns 500). No snapshot/state clone is involved.
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
    let sender = kanari_types::address::Address::dev_account_address();
    let coin_id = kanari_types::object::object_id_for_address(&AccountAddress::from_hex_literal(
        "0xb5fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a",
    )?);
    store_coin(&runtime, &coin_id, 1_000, sender)?;

    let predecessor_coin = StoredObject {
        id: coin_id.clone(),
        owner: sender,
        owner_kind: ObjectOwnerKind::address_owner(&sender),
        type_name: format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN),
        data: coin_data(&coin_id, 300)?,
        version: 2,
    };
    let mv_state = crate::MultiVersionState::new(None);
    mv_state.install(
        0,
        std::collections::BTreeMap::from([
            (
                crate::common::keys::object_versioned_key(&coin_id, predecessor_coin.version),
                Some(Some(bcs::to_bytes(&predecessor_coin)?)),
            ),
            (
                crate::common::keys::object_latest_key(&coin_id),
                Some(Some(bcs::to_bytes(&predecessor_coin.version)?)),
            ),
        ]),
    );

    let coin_module_id = move_core_types::language_storage::ModuleId::new(
        AccountAddress::from_hex_literal("0x2")?,
        move_core_types::identifier::Identifier::new("coin")?,
    );
    let run_reader = |reader: u64| -> Result<u64> {
        let (changes, _) = runtime.execute_function_with_object_context_returns(
            &coin_module_id,
            "divide_into_n",
            vec![TypeTag::Struct(Box::new(StructTag::from_str(kanari_types::gas_coin::GAS_COIN)?))],
            vec![AccountAddress::from_hex_literal(&coin_id)?.to_vec(), bcs::to_bytes(&2u64)?],
            EntryFunctionObjectContext {
                epoch: 0,
                object_inputs: vec![coin_object_input(&coin_id, sender)],
                sender: Some(sender),
                gas_info: None,
                timestamp: None,
                tx_hash: Some(vec![7; 32]),
                persist_runtime_state: false,
                state_view: Some(mv_state.view_at(reader)),
                ids_created: 0,
            },
        )?;
        assert!(changes.success, "divide_into_n failed: {:?}", changes.error_message);
        Ok(coin_balance(&changes.return_value_elements[0][0]))
    };

    assert_eq!(run_reader(1)?, 150, "reader 1 must observe the predecessor version");
    assert_eq!(run_reader(0)?, 500, "reader 0 must observe only the base state");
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
            &mut std::collections::BTreeSet::new(),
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
            epoch: 0,
            object_inputs: vec![
                coin_object_input(first_id, sender),
                coin_object_input(second_id, sender),
            ],
            sender: Some(sender),
            gas_info: None,
            timestamp: None,
            tx_hash: Some(vec![7; 32]),
            persist_runtime_state: false,
            state_view: None,
            ids_created: 0,
        },
    )?;

    assert!(changes.success);
    let output_balances: Vec<u64> = changes
        .created_objects
        .iter()
        .filter(|(_, object)| object.type_name.contains("coin::Coin"))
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

#[test]
fn join_vec_accepts_zero_uid_stored_coin_data_end_to_end() -> Result<()> {
    // Same flow as join_vec_and_pay_uses_authoritative_coin_balances_end_to_end,
    // but the second coin is stored with a zeroed UID prefix (the shape
    // host-created coins land in storage with). Binding must rebuild its
    // element from the declared UID + stored balance.
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
    let sender = kanari_types::address::Address::dev_account_address();
    let receiver = AccountAddress::from_hex_literal(
        "0x3141a487d7a5382bb435c0ad39a6060067765e60e45b50953a0050bcf24b03a3",
    )?;
    let first_id = "0x75fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    let second_id = "0x85fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    let first_balance = 700u64;
    let second_balance = 500u64;
    let amount = 300u64;

    store_coin(&runtime, first_id, first_balance, sender)?;
    let mut zero_uid_data = vec![0u8; 32];
    zero_uid_data.extend_from_slice(&second_balance.to_le_bytes());
    runtime.seed_stored_object(StoredObject {
        id: second_id.to_string(),
        owner: sender,
        owner_kind: ObjectOwnerKind::address_owner(&sender),
        type_name: format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN),
        data: zero_uid_data,
        version: 1,
    })?;

    let mut raw_vector = vec![2u8];
    raw_vector.extend(coin_data(first_id, 1)?);
    raw_vector.extend(coin_data(second_id, 2)?);

    let changes = runtime.execute_entry_function_with_object_context_and_persistence(
        &kanari_types::pay::PayModule::get_module_id()?,
        kanari_types::pay::PayModule::function_names().join_vec_and_pay,
        vec![TypeTag::Struct(Box::new(StructTag::from_str(kanari_types::gas_coin::GAS_COIN)?))],
        vec![raw_vector, bcs::to_bytes(&amount)?, bcs::to_bytes(&receiver)?],
        EntryFunctionObjectContext {
            epoch: 0,
            object_inputs: vec![
                coin_object_input(first_id, sender),
                coin_object_input(second_id, sender),
            ],
            sender: Some(sender),
            gas_info: None,
            timestamp: None,
            tx_hash: Some(vec![7; 32]),
            persist_runtime_state: false,
            state_view: None,
            ids_created: 0,
        },
    )?;

    assert!(changes.success);
    let output_balances: Vec<u64> = changes
        .created_objects
        .iter()
        .filter(|(_, object)| object.type_name.contains("coin::Coin"))
        .map(|(_, object)| coin_balance(&object.data))
        .collect();
    assert!(output_balances.contains(&amount), "payment coin: {output_balances:?}");
    assert!(
        output_balances.contains(&(first_balance + second_balance - amount)),
        "primary must keep the joined remainder: {output_balances:?}"
    );
    Ok(())
}

#[test]
fn zero_owned_coin_is_readable_but_not_mutably_borrowable() -> Result<()> {
    // Objects owned by the zero address (e.g. coins transferred to 0x0)
    // stay readable by anyone for system-singleton compatibility, but a
    // mutable borrow must not be granted to an unrelated sender.
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
    let sender = kanari_types::address::Address::dev_account_address();
    let receiver = AccountAddress::from_hex_literal(
        "0x3141a487d7a5382bb435c0ad39a6060067765e60e45b50953a0050bcf24b03a3",
    )?;
    let coin_id = "0x95fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    let balance = 500u64;

    runtime.seed_stored_object(StoredObject {
        id: coin_id.to_string(),
        owner: AccountAddress::ZERO,
        owner_kind: ObjectOwnerKind::address_owner(&AccountAddress::ZERO),
        type_name: format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN),
        data: coin_data(coin_id, balance)?,
        version: 1,
    })?;

    let coin_type =
        TypeTag::Struct(Box::new(StructTag::from_str(kanari_types::gas_coin::GAS_COIN)?));

    // Read-only (&Coin) borrow succeeds for any sender.
    let read_input = ObjectInput {
        object_ref: ObjectRef::new(coin_id.to_string(), 1, "0xdigest".to_string()),
        owner: Some(ObjectOwnerKind::address_owner(&AccountAddress::ZERO)),
        mutable: false,
    };
    let coin_module_id = move_core_types::language_storage::ModuleId::new(
        AccountAddress::from_hex_literal("0x2")?,
        move_core_types::identifier::Identifier::new("coin")?,
    );
    let (changes, returns) = runtime.execute_function_with_object_context_returns(
        &coin_module_id,
        "value",
        vec![coin_type.clone()],
        vec![AccountAddress::from_hex_literal(coin_id)?.to_vec()],
        EntryFunctionObjectContext {
            epoch: 0,
            object_inputs: vec![read_input],
            sender: Some(sender),
            gas_info: None,
            timestamp: None,
            tx_hash: Some(vec![7; 32]),
            persist_runtime_state: false,
            state_view: None,
            ids_created: 0,
        },
    )?;
    assert!(changes.success);
    assert_eq!(returns, vec![bcs::to_bytes(&balance)?]);
    assert!(
        changes.created_objects.is_empty(),
        "scalar u64 returns must never be materialized as objects"
    );
    assert!(
        changes.return_value_elements.len() == 1 && changes.return_value_elements[0].is_empty(),
        "scalar u64 returns must not produce object elements"
    );

    // Mutable (&mut Coin) borrow by an unrelated sender is rejected at
    // binding time, before any Move code runs.
    let mutable_input = ObjectInput {
        object_ref: ObjectRef::new(coin_id.to_string(), 1, "0xdigest".to_string()),
        owner: Some(ObjectOwnerKind::address_owner(&AccountAddress::ZERO)),
        mutable: true,
    };
    let err = runtime
        .execute_entry_function_with_object_context_and_persistence(
            &kanari_types::pay::PayModule::get_module_id()?,
            kanari_types::pay::PayModule::function_names().split_and_transfer,
            vec![coin_type],
            vec![
                AccountAddress::from_hex_literal(coin_id)?.to_vec(),
                bcs::to_bytes(&100u64)?,
                bcs::to_bytes(&receiver)?,
            ],
            EntryFunctionObjectContext {
                epoch: 0,
                object_inputs: vec![mutable_input],
                sender: Some(sender),
                gas_info: None,
                timestamp: None,
                tx_hash: Some(vec![7; 32]),
                persist_runtime_state: false,
                state_view: None,
                ids_created: 0,
            },
        )
        .expect_err("mutable borrow of a zero-owned coin must be rejected");
    assert!(
        format!("{err:?}").contains("not transaction sender"),
        "expected ownership rejection, got {err:?}"
    );
    Ok(())
}

#[test]
fn compound_vector_return_is_not_materialized_as_an_object() -> Result<()> {
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
    let vector_module = move_core_types::language_storage::ModuleId::new(
        AccountAddress::from_hex_literal("0x1")?,
        move_core_types::identifier::Identifier::new("vector")?,
    );

    let (changes, returns) = runtime.execute_function_with_object_context_returns(
        &vector_module,
        "index_of",
        vec![TypeTag::U64],
        vec![bcs::to_bytes(&vec![11u64, 22u64])?, bcs::to_bytes(&22u64)?],
        EntryFunctionObjectContext {
            epoch: 0,
            object_inputs: vec![],
            sender: Some(kanari_types::address::Address::dev_account_address()),
            gas_info: None,
            timestamp: None,
            tx_hash: Some(vec![8; 32]),
            persist_runtime_state: false,
            state_view: None,
            ids_created: 0,
        },
    )?;

    assert!(changes.success, "vector::index_of failed: {:?}", changes.error_message);
    assert_eq!(returns.len(), 2, "Move exposes tuple members as return values");
    assert!(
        changes.created_objects.is_empty(),
        "(bool, u64) returns must never be materialized as an object"
    );
    assert!(
        changes.return_value_elements.len() == 2
            && changes.return_value_elements.iter().all(Vec::is_empty),
        "(bool, u64) returns must not produce object elements"
    );
    Ok(())
}

#[test]
fn system_owned_coin_is_readable_but_not_mutably_borrowable() -> Result<()> {
    // Same rule as zero-owned objects: system-address-owned coins stay
    // readable by any sender (framework singletons), but a mutable
    // borrow by an unrelated sender is rejected at binding time.
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
    let sender = kanari_types::address::Address::dev_account_address();
    let sys_addr = kanari_types::address::Address::kanari_system_account_address();
    let receiver = AccountAddress::from_hex_literal(
        "0x3141a487d7a5382bb435c0ad39a6060067765e60e45b50953a0050bcf24b03a3",
    )?;
    let coin_id = "0xa5fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    let balance = 500u64;

    runtime.seed_stored_object(StoredObject {
        id: coin_id.to_string(),
        owner: sys_addr,
        owner_kind: ObjectOwnerKind::address_owner(&sys_addr),
        type_name: format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN),
        data: coin_data(coin_id, balance)?,
        version: 1,
    })?;

    let coin_type =
        TypeTag::Struct(Box::new(StructTag::from_str(kanari_types::gas_coin::GAS_COIN)?));
    let coin_module_id = move_core_types::language_storage::ModuleId::new(
        AccountAddress::from_hex_literal("0x2")?,
        move_core_types::identifier::Identifier::new("coin")?,
    );

    let read_input = ObjectInput {
        object_ref: ObjectRef::new(coin_id.to_string(), 1, "0xdigest".to_string()),
        owner: Some(ObjectOwnerKind::address_owner(&sys_addr)),
        mutable: false,
    };
    let (changes, returns) = runtime.execute_function_with_object_context_returns(
        &coin_module_id,
        "value",
        vec![coin_type.clone()],
        vec![AccountAddress::from_hex_literal(coin_id)?.to_vec()],
        EntryFunctionObjectContext {
            epoch: 0,
            object_inputs: vec![read_input],
            sender: Some(sender),
            gas_info: None,
            timestamp: None,
            tx_hash: Some(vec![7; 32]),
            persist_runtime_state: false,
            state_view: None,
            ids_created: 0,
        },
    )?;
    assert!(changes.success);
    assert_eq!(returns, vec![bcs::to_bytes(&balance)?]);

    let mutable_input = ObjectInput {
        object_ref: ObjectRef::new(coin_id.to_string(), 1, "0xdigest".to_string()),
        owner: Some(ObjectOwnerKind::address_owner(&sys_addr)),
        mutable: true,
    };
    let err = runtime
        .execute_entry_function_with_object_context_and_persistence(
            &kanari_types::pay::PayModule::get_module_id()?,
            kanari_types::pay::PayModule::function_names().split_and_transfer,
            vec![coin_type],
            vec![
                AccountAddress::from_hex_literal(coin_id)?.to_vec(),
                bcs::to_bytes(&100u64)?,
                bcs::to_bytes(&receiver)?,
            ],
            EntryFunctionObjectContext {
                epoch: 0,
                object_inputs: vec![mutable_input],
                sender: Some(sender),
                gas_info: None,
                timestamp: None,
                tx_hash: Some(vec![7; 32]),
                persist_runtime_state: false,
                state_view: None,
                ids_created: 0,
            },
        )
        .expect_err("mutable borrow of a system-owned coin must be rejected");
    assert!(
        format!("{err:?}").contains("not transaction sender"),
        "expected ownership rejection, got {err:?}"
    );
    Ok(())
}
