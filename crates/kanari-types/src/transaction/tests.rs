// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::gas_coin::GasModule;
use kanari_crypto::keys::CurveType;
use move_core_types::account_address::AccountAddress;

#[test]
fn transfer_helper_builds_native_execute_function() {
    let coin_object_id = format!("0x{:064x}", 0xaaaau64);
    let canonical_coin_object_id = crate::object::object_id_for_address(
        &AccountAddress::from_hex_literal(&coin_object_id).unwrap(),
    );
    let tx = Transaction::new_transfer_with_object_ref(
        "0x1".to_string(),
        ObjectRef::new(coin_object_id.clone(), 1, "0xtestdigest".to_string()),
        "0x2".to_string(),
        42,
    );

    match &tx {
        Transaction::ExecuteFunction { module, function, .. } => {
            assert_eq!(module, &GasModule::module_path());
            assert_eq!(function, GasModule::function_names().transfer);
        }
        Transaction::PublishModule { .. }
        | Transaction::PublishPackage { .. }
        | Transaction::UpgradeModule { .. }
        | Transaction::UpgradePackage { .. }
        | Transaction::Programmable { .. } => {
            panic!("transfer helper must build a call")
        }
    }

    assert_eq!(
        tx.native_call(),
        Some(NativeCall::Transfer {
            coin_object_id: canonical_coin_object_id,
            recipient: AccountAddress::from_hex_literal("0x2").unwrap().to_hex_literal(),
            amount: 42,
        })
    );
    assert_eq!(tx.tx_type_label(), "transfer");
}

#[test]
fn transfer_helper_builds_execute_function_with_coin_input() {
    let coin_object_id = format!("0x{:064x}", 0xaaaau64);
    let canonical_coin_object_id = crate::object::object_id_for_address(
        &AccountAddress::from_hex_literal(&coin_object_id).unwrap(),
    );
    let tx = Transaction::new_transfer_with_object_ref(
        "0x1".to_string(),
        ObjectRef::new(coin_object_id.clone(), 1, "0xtestdigest".to_string()),
        "0x2".to_string(),
        42,
    );

    match &tx {
        Transaction::ExecuteFunction { module, function, args, .. } => {
            assert_eq!(module, &GasModule::module_path());
            assert_eq!(function, GasModule::function_names().transfer);
            assert_eq!(args.len(), 3);
        }
        Transaction::PublishModule { .. }
        | Transaction::PublishPackage { .. }
        | Transaction::UpgradeModule { .. }
        | Transaction::UpgradePackage { .. }
        | Transaction::Programmable { .. } => {
            panic!("object transfer helper must build a call")
        }
    }

    assert_eq!(
        tx.native_call(),
        Some(NativeCall::Transfer {
            coin_object_id: canonical_coin_object_id,
            recipient: AccountAddress::from_hex_literal("0x2").unwrap().to_hex_literal(),
            amount: 42,
        })
    );
}

#[test]
fn native_transfer_uses_abi_coin_id_not_object_input_order() {
    let coin_object_id = format!("0x{:064x}", 0xaaaau64);
    let canonical_coin_object_id = crate::object::object_id_for_address(
        &AccountAddress::from_hex_literal(&coin_object_id).unwrap(),
    );
    let mut tx = Transaction::new_transfer_with_object_ref(
        "0x1".to_string(),
        ObjectRef::new(coin_object_id.clone(), 1, "0xtestdigest".to_string()),
        "0x2".to_string(),
        42,
    );
    let Transaction::ExecuteFunction { object_inputs, .. } = &mut tx else {
        panic!("transfer helper must build a call");
    };
    object_inputs.insert(
        0,
        ObjectInput {
            object_ref: ObjectRef::new(
                format!("0x{:064x}", 0xbbbbu64),
                1,
                "0xotherdigest".to_string(),
            ),
            owner: None,
            mutable: false,
        },
    );

    assert_eq!(
        tx.native_call(),
        Some(NativeCall::Transfer {
            coin_object_id: canonical_coin_object_id,
            recipient: AccountAddress::from_hex_literal("0x2").unwrap().to_hex_literal(),
            amount: 42,
        })
    );
}

#[test]
fn transfer_helper_preserves_full_object_ref_metadata() {
    let object_ref = ObjectRef::new("0xaaaa".to_string(), 7, "0xdigest".to_string());
    let tx = Transaction::new_transfer_with_object_ref(
        "0x1".to_string(),
        object_ref.clone(),
        "0x2".to_string(),
        42,
    );

    let object_inputs = tx.object_inputs();
    assert_eq!(object_inputs.len(), 1);
    assert_eq!(object_inputs[0].object_ref, object_ref);

    let gas_payment = tx.gas_payment().expect("transfer should carry gas payment");
    assert_eq!(gas_payment.payment_objects, vec![object_ref]);
}

#[test]
fn non_native_execute_function_does_not_infer_conflicts_from_args_only() {
    let tx = Transaction::ExecuteFunction {
        sender: "0x1".to_string(),
        module: "0x99::demo".to_string(),
        function: "touch".to_string(),
        type_args: vec![],
        args: vec![AccountAddress::from_hex_literal("0xaaaa").unwrap().to_vec()],
        object_inputs: Vec::new(),
        gas_payment: None,
        gas_limit: 100_000,
        gas_price: 1,
    };

    let keys = tx.get_conflict_keys();
    // Sui-style: no coarse sender fallback; no declared object inputs means
    // no object-level conflict key. Real conflicts are caught by
    // Block-STM read/write validation at execution time.
    assert!(keys.is_empty());
}

#[test]
fn burn_helper_builds_native_execute_function() {
    let tx = Transaction::new_burn("0x1".to_string(), 9);

    assert_eq!(tx.native_call(), Some(NativeCall::Burn { amount: 9 }));
    assert_eq!(tx.tx_type_label(), "burn");
}

#[test]
fn upgrade_transactions_have_upgrade_type_labels() {
    let gas_payment = GasPayment {
        payment_objects: vec![ObjectRef::new("0xgas", 7, "0xdigest".to_string())],
        owner: "0x1".to_string(),
        budget: 100_000,
        price: 1,
        coin_type: None,
        price_version: None,
    };
    let module_tx = Transaction::UpgradeModule {
        sender: "0x1".to_string(),
        module_bytes: vec![1, 2, 3],
        module_name: "demo".to_string(),
        gas_payment: Some(gas_payment.clone()),
        gas_limit: 100_000,
        gas_price: 1,
    };
    let package_tx = Transaction::UpgradePackage {
        sender: "0x1".to_string(),
        modules: vec![PublishedModule {
            module_name: "demo".to_string(),
            module_bytes: vec![1, 2, 3],
        }],
        gas_payment: Some(gas_payment.clone()),
        gas_limit: 100_000,
        gas_price: 1,
    };

    assert_eq!(module_tx.tx_type_label(), "upgrade_module");
    assert_eq!(package_tx.tx_type_label(), "upgrade_package");
    assert!(module_tx.requires_strict_object_metadata());
    assert!(package_tx.requires_strict_object_metadata());
    assert!(module_tx.object_inputs().is_empty());
    assert!(package_tx.object_inputs().is_empty());
    assert_eq!(module_tx.gas_payment(), Some(gas_payment.clone()));
    assert_eq!(package_tx.gas_payment(), Some(gas_payment));
    assert_eq!(
        module_tx.get_conflict_keys(),
        vec!["module:demo".to_string(), "object:0xgas:7".to_string()]
    );
    assert_eq!(
        package_tx.get_conflict_keys(),
        vec!["module:demo".to_string(), "object:0xgas:7".to_string()]
    );
}

#[test]
fn upgrade_package_conflict_keys_are_deterministic_and_deduplicated() {
    let tx = Transaction::UpgradePackage {
        sender: "0x1".to_string(),
        modules: vec![
            PublishedModule { module_name: "zeta".to_string(), module_bytes: vec![] },
            PublishedModule { module_name: "alpha".to_string(), module_bytes: vec![] },
            PublishedModule { module_name: "alpha".to_string(), module_bytes: vec![] },
        ],
        gas_payment: None,
        gas_limit: 100_000,
        gas_price: 1,
    };

    assert_eq!(tx.get_conflict_keys(), vec!["module:alpha".to_string(), "module:zeta".to_string()]);
}

#[test]
fn upgrade_transactions_without_gas_fall_back_to_owner_conflict_key() {
    let tx = Transaction::UpgradeModule {
        sender: "0x1".to_string(),
        module_bytes: vec![1, 2, 3],
        module_name: "demo".to_string(),
        gas_payment: None,
        gas_limit: 100_000,
        gas_price: 1,
    };

    // Sui-style: no coarse sender fallback. Conflict is the module key only;
    // real state conflicts are validated by Block-STM.
    assert_eq!(tx.get_conflict_keys(), vec!["module:demo".to_string()]);
}

#[test]
fn tampering_transaction_after_signing_invalidates_signature_cache() {
    let keypair = kanari_crypto::keys::generate_keypair(CurveType::Ed25519).unwrap();
    let mut signed_tx = SignedTransaction::new(Transaction::new_burn_with_gas(
        keypair.tagged_address(),
        0,
        100_000,
        0,
    ));
    signed_tx.sign(&keypair.private_key, keypair.curve_type).unwrap();

    assert!(signed_tx.verify_signature().unwrap());

    match &mut signed_tx.transaction {
        Transaction::ExecuteFunction { gas_limit, .. } => *gas_limit += 1,
        Transaction::PublishModule { .. }
        | Transaction::PublishPackage { .. }
        | Transaction::UpgradeModule { .. }
        | Transaction::UpgradePackage { .. }
        | Transaction::Programmable { .. } => {
            unreachable!()
        }
    }

    assert!(!signed_tx.verify_signature().unwrap());
}

#[test]
fn deserialized_transaction_verifies_without_in_memory_signature_cache() {
    let keypair = kanari_crypto::keys::generate_keypair(CurveType::Ed25519).unwrap();
    let mut signed_tx = SignedTransaction::new(Transaction::new_burn_with_gas(
        keypair.tagged_address(),
        0,
        100_000,
        0,
    ));
    signed_tx.sign(&keypair.private_key, keypair.curve_type).unwrap();

    let bytes = bcs::to_bytes(&signed_tx).unwrap();
    let decoded: SignedTransaction = bcs::from_bytes(&bytes).unwrap();

    assert!(decoded.verify_signature().unwrap());
}

#[test]
fn verified_transaction_rejects_tampered_signed_payload() {
    let keypair = kanari_crypto::keys::generate_keypair(CurveType::Ed25519).unwrap();
    let mut signed_tx = SignedTransaction::new(Transaction::new_burn_with_gas(
        keypair.tagged_address(),
        0,
        100_000,
        0,
    ));
    signed_tx.sign(&keypair.private_key, keypair.curve_type).unwrap();

    let verified = signed_tx.clone().into_verified().unwrap();
    assert_eq!(verified.hash(), signed_tx.transaction_hash());

    match &mut signed_tx.transaction {
        Transaction::ExecuteFunction { gas_limit, .. } => *gas_limit += 1,
        Transaction::PublishModule { .. }
        | Transaction::PublishPackage { .. }
        | Transaction::UpgradeModule { .. }
        | Transaction::UpgradePackage { .. }
        | Transaction::Programmable { .. } => {
            unreachable!()
        }
    }

    assert!(signed_tx.into_verified().is_err());
}

#[test]
fn object_access_identity_unifies_read_write_and_gas_roles() {
    let object_ref = ObjectRef::new("0x42", 1, "digest".to_string());
    let tx = Transaction::ExecuteFunction {
        sender: "0x1".to_string(),
        module: "example".to_string(),
        function: "call".to_string(),
        type_args: Vec::new(),
        args: Vec::new(),
        object_inputs: vec![ObjectInput {
            object_ref: object_ref.clone(),
            owner: Some(ObjectOwnerKind::AddressOwner("0x1".to_string())),
            mutable: false,
        }],
        gas_payment: Some(GasPayment {
            payment_objects: vec![object_ref],
            owner: "0x1".to_string(),
            budget: 100,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 100,
        gas_price: 1,
    };

    assert_eq!(tx.object_access_keys(), vec!["object:0x42:1".to_string()]);
    assert_eq!(tx.primary_access_key(), "ro:object:0x42:1");
    assert_eq!(tx.congestion_access_key(), "object:0x42:1");
}

#[test]
fn access_key_helpers_prefer_mutable_object_then_gas() {
    let object_ref = ObjectRef::new("0x42", 1, "digest".to_string());
    let gas_ref = ObjectRef::new("0x99", 1, "gasdigest".to_string());
    let tx = Transaction::ExecuteFunction {
        sender: "0x1".to_string(),
        module: "example".to_string(),
        function: "call".to_string(),
        type_args: Vec::new(),
        args: Vec::new(),
        object_inputs: vec![ObjectInput {
            object_ref: object_ref.clone(),
            owner: Some(ObjectOwnerKind::AddressOwner("0x1".to_string())),
            mutable: true,
        }],
        gas_payment: Some(GasPayment {
            payment_objects: vec![gas_ref],
            owner: "0x1".to_string(),
            budget: 100,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
        gas_limit: 100,
        gas_price: 1,
    };

    assert_eq!(tx.primary_access_key(), "mut:object:0x42:1");
    assert_eq!(tx.congestion_access_key(), "object:0x42:1");
    assert_eq!(
        tx.object_access_keys(),
        vec!["object:0x42:1".to_string(), "object:0x99:1".to_string()]
    );
}

#[test]
fn bcs_round_trips_required_object_metadata() {
    let object_ref = ObjectRef::new("0x42", 1, "digest".to_string());
    let bytes = bcs::to_bytes(&object_ref).unwrap();
    assert_eq!(bcs::from_bytes::<ObjectRef>(&bytes).unwrap(), object_ref);
}

#[test]
fn object_owner_kind_supports_object_owned_objects() {
    let parent = format!("0x{:064x}", 0x1234u64);
    let owner = ObjectOwnerKind::object_owner(parent.clone());

    assert!(owner.is_object_owned());
    assert!(!owner.is_address_owned());
    assert!(owner.is_owned());
    assert_eq!(owner.owner_object_id(), Some(parent.as_str()));
    assert_eq!(owner.owner_address(), Some(AccountAddress::from_hex_literal(&parent).unwrap()));
    // Object owners are not address accounts and must never pass sender checks.
    assert_eq!(owner.address_account_strict(), None);
    assert_eq!(owner.address_account_parsed().unwrap(), None);
}

#[test]
fn object_owner_kind_bcs_discriminants_are_stable() {
    // Appending the new variant must not shift existing persisted variants.
    let address = bcs::to_bytes(&ObjectOwnerKind::AddressOwner("0x1".to_string())).unwrap();
    assert_eq!(address[0], 0);
    let shared = bcs::to_bytes(&ObjectOwnerKind::Shared { initial_shared_version: 7 }).unwrap();
    assert_eq!(shared[0], 1);
    assert_eq!(
        bcs::from_bytes::<ObjectOwnerKind>(&shared).unwrap(),
        ObjectOwnerKind::Shared { initial_shared_version: 7 }
    );
    assert_eq!(bcs::to_bytes(&ObjectOwnerKind::Immutable).unwrap(), vec![2]);
    let object = bcs::to_bytes(&ObjectOwnerKind::ObjectOwner("0x1".to_string())).unwrap();
    assert_eq!(object[0], 3);
}

#[test]
fn bcs_round_trips_sparse_transaction_effects() {
    let effects = TransactionEffects {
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
    };
    let bytes = bcs::to_bytes(&effects).unwrap();
    assert_eq!(bcs::from_bytes::<TransactionEffects>(&bytes).unwrap(), effects);
}

fn ptb_test_input(object_id: &str) -> ObjectInput {
    ObjectInput {
        object_ref: ObjectRef::new(object_id.to_string(), 1, "digest".to_string()),
        owner: Some(ObjectOwnerKind::AddressOwner("0x1".to_string())),
        mutable: true,
    }
}

fn ptb_test_tx() -> Transaction {
    Transaction::Programmable {
        sender: "0x1".to_string(),
        commands: vec![
            PtbCommand::MoveCall(PtbMoveCall {
                package: "0x2".to_string(),
                module: "pay".to_string(),
                function: "split_and_transfer".to_string(),
                type_args: vec!["0x2::kanari::KANARI".to_string()],
                args: vec![
                    PtbArg::Pure(vec![9u8; 32]),
                    PtbArg::Result { command: 0, index: 0 },
                    PtbArg::CreatedObject { command: 0, index: 1 },
                    PtbArg::NestedResult { command: 0, result: 0, index: 2 },
                ],
                object_inputs: vec![ptb_test_input("0x1")],
            }),
            PtbCommand::TransferObjects {
                objects: vec![PtbArg::CreatedObject { command: 0, index: 0 }],
                address: PtbArg::Pure(vec![4u8; 32]),
                object_inputs: vec![],
            },
            PtbCommand::SplitCoins {
                coin: PtbArg::Pure(vec![2u8; 32]),
                amounts: vec![PtbArg::Pure(vec![1, 0, 0, 0, 0, 0, 0, 0])],
                object_inputs: vec![ptb_test_input("0x2")],
            },
            PtbCommand::MergeCoins {
                destination: PtbArg::Pure(vec![3u8; 32]),
                sources: vec![PtbArg::Result { command: 2, index: 0 }],
                object_inputs: vec![ptb_test_input("0x3"), ptb_test_input("0x4")],
            },
            PtbCommand::MakeMoveVec {
                elements: vec![
                    PtbArg::Pure(vec![7u8; 8]),
                    PtbArg::NestedResult { command: 2, result: 0, index: 0 },
                ],
                object_inputs: vec![],
            },
            PtbCommand::Publish {
                modules: vec![PublishedModule {
                    module_name: "m".to_string(),
                    module_bytes: vec![1, 2, 3],
                }],
                dependencies: vec!["0x2".to_string()],
                object_inputs: vec![],
            },
            PtbCommand::Upgrade {
                modules: vec![PublishedModule {
                    module_name: "m".to_string(),
                    module_bytes: vec![4, 5],
                }],
                dependencies: vec![],
                object_inputs: vec![],
            },
        ],
        gas_payment: Some(GasPayment {
            payment_objects: vec![ObjectRef::new("0x9", 1, "gas-digest".to_string())],
            owner: "0x1".to_string(),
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
fn has_shared_object_input_gates_fast_path_eligibility() {
    // Owned-only blocks stay fast-path eligible.
    let owned = ptb_test_tx();
    assert!(!owned.has_shared_object_input());

    // A shared object declared by any command routes the block through the
    // shared-object (consensus) path instead.
    let shared_input = ObjectInput {
        object_ref: ObjectRef::new("0x5", 1, "digest".to_string()),
        owner: Some(ObjectOwnerKind::Shared { initial_shared_version: 1 }),
        mutable: true,
    };
    let shared = Transaction::Programmable {
        sender: "0x1".to_string(),
        commands: vec![PtbCommand::SplitCoins {
            coin: PtbArg::Pure(vec![5u8; 32]),
            amounts: vec![PtbArg::Pure(vec![1, 0, 0, 0, 0, 0, 0, 0])],
            object_inputs: vec![shared_input],
        }],
        gas_payment: None,
        gas_limit: 1_000_000,
        gas_price: 1,
    };
    assert!(shared.has_shared_object_input());
}

#[test]
fn ptb_bcs_round_trips_all_command_and_arg_kinds() {
    let tx = ptb_test_tx();
    let bytes = bcs::to_bytes(&tx).unwrap();
    let decoded: Transaction = bcs::from_bytes(&bytes).unwrap();
    assert_eq!(bcs::to_bytes(&decoded).unwrap(), bytes);
    assert_eq!(decoded.hash(), tx.hash());
    assert!(matches!(decoded, Transaction::Programmable { .. }));
}

#[test]
fn ptb_object_inputs_union_includes_native_commands() {
    let tx = ptb_test_tx();
    let ids: Vec<String> =
        tx.object_inputs().iter().map(|input| input.object_ref.object_id.clone()).collect();
    assert_eq!(ids, vec!["0x1", "0x2", "0x3", "0x4"]);

    let keys = tx.object_access_keys();
    for expected in ["object:0x1:1", "object:0x2:1", "object:0x3:1", "object:0x4:1", "object:0x9:1"]
    {
        assert!(
            keys.iter().any(|key| key == expected),
            "missing access key {expected} in {keys:?}"
        );
    }
}

#[test]
fn ptb_pure_helpers_encode_expected_bcs() {
    assert_eq!(PtbArg::pure_u64(42), PtbArg::Pure(vec![42, 0, 0, 0, 0, 0, 0, 0]));
    assert_eq!(PtbArg::pure_u64(100_000), PtbArg::Pure(vec![160, 134, 1, 0, 0, 0, 0, 0]));
    assert_eq!(PtbArg::pure_bool(true), PtbArg::Pure(vec![1]));
    assert_eq!(
        PtbArg::pure_u128(1),
        PtbArg::Pure(vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
    );
    assert_eq!(PtbArg::pure_string("hi"), PtbArg::Pure(vec![2, b'h', b'i']));
    let addr = AccountAddress::from_hex_literal("0x2").unwrap();
    assert_eq!(PtbArg::pure_address(&addr), PtbArg::Pure(addr.to_vec()));
    assert_eq!(PtbArg::pure_bytes(vec![9, 8, 7]), PtbArg::Pure(vec![9, 8, 7]));
    // Round-trip through BCS like the others.
    let bytes = bcs::to_bytes(&PtbArg::pure_u64(7)).unwrap();
    assert_eq!(bcs::from_bytes::<PtbArg>(&bytes).unwrap(), PtbArg::pure_u64(7));
}

#[test]
fn ptb_builder_threads_split_handles_into_transfer() {
    let mut builder = PtbBuilder::new("0x1");
    let coins =
        builder.split_coins(PtbBuilderArg::object(ptb_test_input("0x1")).unwrap(), vec![100, 200]);
    builder.transfer_objects(vec![coins[1].clone()], PtbBuilderArg::pure_u64(7));
    let Transaction::Programmable { commands, .. } = builder.build() else {
        panic!("builder always builds a Programmable transaction");
    };
    assert_eq!(commands.len(), 2);
    match &commands[0] {
        PtbCommand::SplitCoins { amounts, object_inputs, .. } => {
            assert_eq!(amounts[0], PtbArg::pure_u64(100));
            assert_eq!(amounts[1], PtbArg::pure_u64(200));
            assert_eq!(object_inputs.len(), 1, "coin input registered by object() arg");
            assert_eq!(object_inputs[0].object_ref.object_id, "0x1");
        }
        other => panic!("expected SplitCoins, got {other:?}"),
    }
    match &commands[1] {
        PtbCommand::TransferObjects { objects, address, object_inputs } => {
            assert_eq!(objects[0], PtbArg::NestedResult { command: 0, result: 0, index: 1 });
            assert_eq!(*address, PtbArg::pure_u64(7));
            assert!(object_inputs.is_empty(), "created coins need no declaration");
        }
        other => panic!("expected TransferObjects, got {other:?}"),
    }
}

#[test]
fn ptb_builder_move_call_handles_and_input_dedup() {
    let mut builder = PtbBuilder::new("0x1");
    // Same object arg twice in one call: registered once, both args resolve
    // to its address bytes.
    let coin_arg = PtbBuilderArg::object(ptb_test_input("0x2")).unwrap();
    let call = builder.move_call(
        "0x2",
        "coin",
        "value",
        vec!["0x2::kanari::KANARI".to_string()],
        vec![coin_arg.clone(), coin_arg],
    );
    assert_eq!(call.command(), 0);
    builder.move_call(
        "0x2",
        "pay",
        "split_and_transfer",
        vec![],
        vec![call.result(0), call.nested(0, 1), call.created(2)],
    );
    let Transaction::Programmable { commands, gas_limit, gas_price, .. } = builder.build() else {
        panic!("builder always builds a Programmable transaction");
    };
    assert_eq!((gas_limit, gas_price), (1_000_000, 1));
    match &commands[0] {
        PtbCommand::MoveCall(call) => {
            assert_eq!(call.object_inputs.len(), 1, "duplicate object args register once");
            assert_eq!(call.args[0], call.args[1]);
        }
        other => panic!("expected MoveCall, got {other:?}"),
    }
    match &commands[1] {
        PtbCommand::MoveCall(call) => {
            assert_eq!(call.args[0], PtbArg::Result { command: 0, index: 0 });
            assert_eq!(call.args[1], PtbArg::NestedResult { command: 0, result: 0, index: 1 });
            assert_eq!(call.args[2], PtbArg::CreatedObject { command: 0, index: 2 });
        }
        other => panic!("expected MoveCall, got {other:?}"),
    }
}

#[test]
fn ptb_builder_tx_level_input_attaches_once_and_gas_coin_arg() {
    let mut builder = PtbBuilder::new("0x1");
    let coin_arg = builder.object_input(ptb_test_input("0x7")).unwrap();
    // Re-registering the same object returns the same tx-level handle.
    let coin_arg_again = builder.object_input(ptb_test_input("0x7")).unwrap();
    assert_eq!(coin_arg, coin_arg_again);

    builder.move_call("0x2", "coin", "value", vec![], vec![coin_arg.clone()]);
    builder.move_call("0x2", "coin", "value", vec![], vec![coin_arg, builder.gas_coin()]);

    let Transaction::Programmable { commands, .. } = builder.build() else {
        panic!("builder always builds a Programmable transaction");
    };
    match &commands[0] {
        PtbCommand::MoveCall(call) => {
            assert_eq!(call.object_inputs.len(), 1, "tx input attaches on first use");
            assert_eq!(call.args[0], PtbArg::Input(0));
        }
        other => panic!("expected MoveCall, got {other:?}"),
    }
    match &commands[1] {
        PtbCommand::MoveCall(call) => {
            assert!(call.object_inputs.is_empty(), "already attached on command 0");
            assert_eq!(call.args[0], PtbArg::Input(0));
            assert_eq!(call.args[1], PtbArg::GasCoin);
        }
        other => panic!("expected MoveCall, got {other:?}"),
    }
}

#[test]
fn ptb_builder_remaps_input_indices_to_first_reference_order() {
    // Executor convention: `Input(i)` is a position in the flattened
    // per-command input union (first-reference order), while
    // `object_input` hands out registration-order handles. Referencing
    // the second registered input first must not swap them.
    let mut builder = PtbBuilder::new("0x1");
    let first = builder.object_input(ptb_test_input("0xA")).unwrap();
    let second = builder.object_input(ptb_test_input("0xB")).unwrap();
    builder.move_call("0x2", "m", "use_second_first", vec![], vec![second.clone(), first.clone()]);
    builder.move_call("0x2", "m", "use_first", vec![], vec![first.clone()]);

    let Transaction::Programmable { commands, .. } = builder.build() else {
        panic!("builder always builds a Programmable transaction");
    };
    let union: Vec<String> = commands
        .iter()
        .flat_map(|command| command.object_inputs().iter())
        .map(|input| input.object_ref.object_id.clone())
        .collect();
    assert_eq!(union, vec!["0xB".to_string(), "0xA".to_string()]);

    let first_command = commands[0].all_args();
    let second_command = commands[1].all_args();
    // Each Input index must resolve (positionally in the union) to the
    // object the caller named.
    let resolve = |arg: &PtbArg| match arg {
        PtbArg::Input(index) => union[*index as usize].clone(),
        other => panic!("expected Input, got {other:?}"),
    };
    assert_eq!(resolve(first_command[0]), "0xB");
    assert_eq!(resolve(first_command[1]), "0xA");
    assert_eq!(resolve(second_command[0]), "0xA");
}

#[test]
fn ptb_all_args_covers_every_command_kind() {
    let tx = ptb_test_tx();
    let Transaction::Programmable { commands, .. } = &tx else {
        panic!("expected programmable transaction");
    };
    let arg_counts: Vec<usize> = commands.iter().map(|command| command.all_args().len()).collect();
    assert_eq!(arg_counts, vec![4, 2, 2, 2, 2, 0, 0]);
    assert!(matches!(commands[0].all_args()[1], PtbArg::Result { .. }));
    assert!(matches!(commands[0].all_args()[3], PtbArg::NestedResult { .. }));
    assert!(matches!(commands[4].all_args()[1], PtbArg::NestedResult { .. }));
}
