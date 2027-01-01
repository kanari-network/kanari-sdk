use super::*;
use crate::storage::object_storage::StoredObject;
use crate::test_support::{coin_data, coin_object_input, store_coin};
use std::collections::{BTreeSet, HashSet};

#[test]
fn return_materialization_rejects_compound_address_value() {
    let tag: TypeTag = "0x2::coin::Coin<0x2::kanari::KANARI>".parse().unwrap();
    let bytes = vec![0u8; MOVE_UID_BYTES + 8];
    assert!(!return_can_materialize_object(false, Some(&tag), &bytes));
}

#[test]
fn return_materialization_rejects_scalar_address_even_with_object_bytes() {
    let tag: TypeTag = "0x2::coin::Coin<0x2::kanari::KANARI>".parse().unwrap();
    let bytes = vec![0u8; MOVE_UID_BYTES + 8];
    assert!(!return_can_materialize_object(false, Some(&tag), &bytes));
}

#[test]
fn return_materialization_rejects_missing_type_tag() {
    let bytes = vec![0u8; MOVE_UID_BYTES + 8];
    assert!(!return_can_materialize_object(true, None, &bytes));
}

#[test]
fn return_materialization_accepts_resolved_key_object() {
    let tag: TypeTag = "0x2::coin::Coin<0x2::kanari::KANARI>".parse().unwrap();
    let bytes = vec![0u8; MOVE_UID_BYTES + 8];
    assert!(return_can_materialize_object(true, Some(&tag), &bytes));
}

#[test]
fn return_materialization_rejects_truncated_uid_bytes() {
    let tag: TypeTag = "0x2::coin::Coin<0x2::kanari::KANARI>".parse().unwrap();
    let bytes = vec![0u8; MOVE_UID_BYTES - 1];
    assert!(!return_can_materialize_object(true, Some(&tag), &bytes));
}

#[test]
fn coin_vector_binding_rejects_shared_and_immutable_owner_kinds() -> Result<()> {
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
    let sender = kanari_types::address::Address::dev_account_address();
    let shared_id = "0xc5fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    let immutable_id = "0xd5fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";

    runtime.seed_stored_object(StoredObject {
        id: shared_id.to_string(),
        owner: AccountAddress::ZERO,
        owner_kind: ObjectOwnerKind::Shared { initial_shared_version: 1 },
        type_name: format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN),
        data: coin_data(shared_id, 11)?,
        version: 1,
    })?;
    runtime.seed_stored_object(StoredObject {
        id: immutable_id.to_string(),
        owner: AccountAddress::ZERO,
        owner_kind: ObjectOwnerKind::Immutable,
        type_name: format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN),
        data: coin_data(immutable_id, 22)?,
        version: 1,
    })?;

    let object_inputs =
        vec![coin_object_input(shared_id, sender), coin_object_input(immutable_id, sender)];
    let mut raw_arg = vec![2u8];
    raw_arg.extend(coin_data(shared_id, 1)?);
    raw_arg.extend(coin_data(immutable_id, 2)?);
    let expected_type: TypeTag =
        format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN).parse()?;
    let mut used_inputs = HashSet::new();
    let mut deterministic_reads = BTreeSet::new();
    let mut consumed_objects = BTreeSet::new();

    let error = runtime
        .bind_coin_vector_arg(
            &expected_type,
            &raw_arg,
            &object_inputs,
            &mut used_inputs,
            Some(sender),
            None,
            &mut deterministic_reads,
            &mut consumed_objects,
        )
        .expect_err("shared/immutable coins must not be passed by value");
    assert!(format!("{error:#}").contains("shared/immutable"), "unexpected error: {error:#}");
    Ok(())
}

#[test]
fn option_wrapped_coin_argument_is_rejected_before_execution() -> Result<()> {
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
    let sender = kanari_types::address::Address::dev_account_address();
    let option_module_id = ModuleId::new(
        AccountAddress::from_hex_literal("0x1")?,
        move_core_types::identifier::Identifier::new("option")?,
    );
    let coin_type: TypeTag =
        format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN).parse()?;
    let forged_id = "0xf5fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    let mut arg = vec![1u8];
    arg.extend(coin_data(forged_id, 999)?);

    let err = runtime
        .execute_function_with_object_context_returns(
            &option_module_id,
            "destroy_some",
            vec![coin_type],
            vec![arg],
            EntryFunctionObjectContext {
                epoch: 0,
                object_inputs: vec![],
                sender: Some(sender),
                gas_info: None,
                timestamp: None,
                tx_hash: Some(vec![7; 32]),
                persist_runtime_state: false,
                state_view: None,
                ids_created: 0,
            },
        )
        .expect_err("Option<Coin<T>> must be rejected");
    assert!(
        format!("{err:?}").contains("Unsupported object parameter"),
        "expected nested-object rejection, got {err:?}"
    );
    Ok(())
}

#[test]
fn coin_vector_binding_allows_senderless_context() -> Result<()> {
    let runtime = MoveRuntime::new_with_kanari_natives_in_memory()?;
    let owner = kanari_types::address::Address::dev_account_address();
    let coin_id = "0xe5fd69ee1ac3b3e43b0348b5c59202059404f529a23d4c054d56841193fdb45a";
    store_coin(&runtime, coin_id, 77, owner)?;

    let object_inputs = vec![coin_object_input(coin_id, owner)];
    let mut raw_arg = vec![1u8];
    raw_arg.extend(coin_data(coin_id, 1)?);
    let expected_type: TypeTag =
        format!("0x2::coin::Coin<{}>", kanari_types::gas_coin::GAS_COIN).parse()?;
    let mut used_inputs = HashSet::new();
    let mut deterministic_reads = BTreeSet::new();
    let mut consumed_objects = BTreeSet::new();

    let bound = runtime.bind_coin_vector_arg(
        &expected_type,
        &raw_arg,
        &object_inputs,
        &mut used_inputs,
        None,
        None,
        &mut deterministic_reads,
        &mut consumed_objects,
    )?;

    let mut expected = vec![1u8];
    expected.extend(coin_data(coin_id, 77)?);
    assert_eq!(bound, expected);
    assert_eq!(used_inputs, HashSet::from([0usize]));
    Ok(())
}
