// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{
    apply_committed_effect, base_transaction_details, canonical_object_id,
    classify_transaction_error_data, derive_transaction_state_flags, details_involve_owner,
    enrich_transfer_from_effect, lookup_token_decimals, parse_call_sender, push_transfer_entry,
    select_krc1155_balances, select_native_transfer_and_gas_payment, transaction_error_with_reason,
    transfers_from_effect, tx_matches_owner, validate_object_inputs_and_gas,
    validate_object_inputs_match_state, validate_view_object_inputs,
};
use crate::RpcServerState;
use crate::transaction::gas_selection::{
    select_gas_payment_with_table, select_token_transfer_gas_payment,
};
use kanari_adapter::changeset::{ChangeSet, CreatedObject};
use kanari_rpc_api::TransactionErrorReason;
use kanari_types::coin::CoinModule;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::transaction::{
    ObjectInput, ObjectOwnerKind, ObjectRef, Transaction, TransactionEffects,
};
use kanari_types::usd_coin::USD_COIN;
use proptest::prelude::*;
use std::collections::HashSet;

#[test]
fn call_sender_accepts_zklogin_address_tag() {
    assert!(parse_call_sender(1, "0x1").is_ok());
    assert!(
        parse_call_sender(
            1,
            "ZkLogin:0x0000000000000000000000000000000000000000000000000000000000000001"
        )
        .is_ok()
    );
    assert!(parse_call_sender(1, "ZkLogin:not-an-address").is_err());
}

fn test_object_input(
    object_id: impl Into<String>,
    mutable: bool,
) -> kanari_types::transaction::ObjectInput {
    kanari_types::transaction::ObjectInput {
        object_ref: kanari_types::transaction::ObjectRef::new(object_id, 1, "digest".to_string()),
        owner: Some(kanari_types::transaction::ObjectOwnerKind::AddressOwner("0xa".to_string())),
        mutable,
    }
}

fn overlap_gas_payment(
    object_id: impl Into<String>,
    coin_type: &str,
) -> kanari_types::transaction::GasPayment {
    kanari_types::transaction::GasPayment {
        payment_objects: vec![kanari_types::transaction::ObjectRef::new(
            object_id,
            1,
            "digest".to_string(),
        )],
        owner: "0xa".to_string(),
        budget: 1,
        price: 1,
        coin_type: Some(coin_type.to_string()),
        price_version: None,
    }
}

#[test]
fn transaction_state_flags_match_pending_status() {
    let (success, previewed, submitted, committed) = derive_transaction_state_flags("pending");
    assert!(success);
    assert!(!previewed);
    assert!(submitted);
    assert!(!committed);
}

#[test]
fn transaction_state_flags_match_committed_status() {
    let (success, previewed, submitted, committed) = derive_transaction_state_flags("committed");
    assert!(success);
    assert!(!previewed);
    assert!(submitted);
    assert!(committed);
}

#[test]
fn committed_failed_effect_is_not_reported_as_success() {
    let mut changeset = ChangeSet::new();
    changeset.mark_failed("Move execution failed".to_string());
    changeset.set_gas_used(210);
    let effect = changeset.effects(None);
    let mut details = base_transaction_details(
        "hash".to_string(),
        "committed".to_string(),
        Some(1),
        "transfer",
        "sender".to_string(),
        "0x1".to_string(),
        100_000,
        1,
    );

    apply_committed_effect(None, &mut details, Some(&effect));

    assert_eq!(details.status, "failed");
    assert!(!details.success);
    assert!(details.submitted);
    assert!(details.committed);
    assert_eq!(details.gas_used, Some(210));
    assert_eq!(details.effects.unwrap().error_message.as_deref(), Some("Move execution failed"));
}

#[test]
fn committed_effect_resolves_declared_shared_input_refs() {
    // Declared shared refs pin initial_shared_version (1) by contract,
    // while effects carry the version actually read at execution (2).
    // The descriptor's top-level object_inputs must show the resolved
    // ref so it agrees with effects.input_objects on the same tx.
    let mut details = base_transaction_details(
        "hash".to_string(),
        "committed".to_string(),
        Some(252),
        "programmable",
        "sender".to_string(),
        "0x1".to_string(),
        1_000_000,
        1,
    );
    details.object_inputs = Some(vec![ObjectInput {
        object_ref: ObjectRef::new("0xabc", 1, "0xdeclared".to_string()),
        owner: Some(ObjectOwnerKind::Shared { initial_shared_version: 1 }),
        mutable: true,
    }]);
    let resolved = ObjectRef::new("0xabc", 2, "0xresolved".to_string());
    let effect = TransactionEffects {
        status: "success".to_string(),
        gas_used: 33_887,
        gas_payment: None,
        input_objects: vec![resolved.clone()],
        shared_inputs: vec![resolved],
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

    apply_committed_effect(None, &mut details, Some(&effect));

    let inputs = details.object_inputs.expect("declared inputs retained");
    assert_eq!(inputs[0].object_ref.version, 2);
    assert_eq!(inputs[0].object_ref.digest, "0xresolved");
    assert_eq!(inputs[0].owner, Some(ObjectOwnerKind::Shared { initial_shared_version: 1 }));
    assert!(inputs[0].mutable);
}

#[test]
fn transaction_state_flags_match_simulated_pending_status() {
    let (success, previewed, submitted, committed) =
        derive_transaction_state_flags("simulated_pending");
    assert!(success);
    assert!(previewed);
    assert!(submitted);
    assert!(!committed);
}

#[test]
fn classifies_invalid_gas_payment_type_error() {
    let data = classify_transaction_error_data(
        "Immediate execution failed: Gas payment object 0xabc must be Coin<0x2::kanari::KANARI>, found 0x2::coin::Coin<0x2::foo::BAR>",
    )
    .expect("classification should exist");
    assert_eq!(data.reason, TransactionErrorReason::InvalidGasPaymentType);
}

#[test]
fn classifies_gas_payment_overlap_error() {
    let data = classify_transaction_error_data(
        "Submission failed: Gas payment object 0xabc cannot overlap with a mutable object input",
    )
    .expect("classification should exist");
    assert_eq!(data.reason, TransactionErrorReason::GasPaymentObjectOverlap);
}

#[test]
fn structured_transaction_error_sets_reason_data() {
    let error = transaction_error_with_reason(
        "Immediate execution failed: Gas payment object 0xabc cannot overlap with a mutable object input",
    );
    assert_eq!(error.code, -32002);
    assert_eq!(
        error.transaction_error_reason(),
        Some(TransactionErrorReason::GasPaymentObjectOverlap)
    );
}

#[test]
fn structured_transaction_error_attaches_native_transfer_policy() {
    let error = transaction_error_with_reason(
        "Transaction error: Native transfer needs one Coin<0x2::kanari::KANARI> with enough balance for transfer plus gas, or two distinct coins with enough balance for each",
    );
    let details =
        error.transaction_error_details().expect("structured transaction details should exist");
    assert_eq!(details.reason, TransactionErrorReason::NativeTransferPolicyNotSatisfied);
    assert!(details.native_transfer_policy.is_some());
}

#[test]
fn object_input_ref_metadata_must_be_complete() {
    let input = kanari_types::transaction::ObjectInput {
        object_ref: kanari_types::transaction::ObjectRef::new("0x1", 1, "".to_string()),
        owner: Some(kanari_types::transaction::ObjectOwnerKind::AddressOwner("0xa".to_string())),
        mutable: true,
    };

    let err = validate_object_inputs_and_gas(42, &[input], None)
        .expect_err("partial object ref metadata must fail");

    assert_eq!(err.error.as_ref().expect("rpc error").code, -32602);
    assert!(
        err.error
            .as_ref()
            .expect("rpc error")
            .message
            .contains("must include both version and digest")
    );
}

#[test]
fn gas_payment_ref_metadata_must_be_complete() {
    let gas_payment = kanari_types::transaction::GasPayment {
        payment_objects: vec![kanari_types::transaction::ObjectRef::new("0x1", 1, "".to_string())],
        owner: "0xa".to_string(),
        budget: 1,
        price: 1,
        coin_type: None,
        price_version: None,
    };

    let err = validate_object_inputs_and_gas(43, &[], Some(&gas_payment))
        .expect_err("partial gas object ref metadata must fail");

    assert_eq!(err.error.as_ref().expect("rpc error").code, -32602);
    assert!(
        err.error
            .as_ref()
            .expect("rpc error")
            .message
            .contains("must include both version and digest")
    );
}

#[test]
fn object_ref_without_metadata_is_rejected_at_rpc_boundary() {
    let input = kanari_types::transaction::ObjectInput {
        object_ref: kanari_types::transaction::ObjectRef::new("0x1", 1, "".to_string()),
        owner: Some(kanari_types::transaction::ObjectOwnerKind::AddressOwner("0xa".to_string())),
        mutable: true,
    };

    let err = validate_object_inputs_and_gas(44, &[input], None)
        .expect_err("object refs without version and digest must fail");

    assert_eq!(err.error.as_ref().expect("rpc error").code, -32602);
    assert!(
        err.error
            .as_ref()
            .expect("rpc error")
            .message
            .contains("must include both version and digest")
    );
}

#[test]
fn shared_transaction_input_uses_initial_version_without_digest() {
    let input = kanari_types::transaction::ObjectInput {
        object_ref: kanari_types::transaction::ObjectRef::new("0x1", 7, "0xdigest".to_string()),
        owner: Some(kanari_types::transaction::ObjectOwnerKind::Shared {
            initial_shared_version: 7,
        }),
        mutable: true,
    };

    assert!(validate_object_inputs_and_gas(44, &[input], None).is_ok());
}

#[test]
fn shared_transaction_input_rejects_non_initial_version() {
    let input = kanari_types::transaction::ObjectInput {
        object_ref: kanari_types::transaction::ObjectRef::new("0x1", 8, "".to_string()),
        owner: Some(kanari_types::transaction::ObjectOwnerKind::Shared {
            initial_shared_version: 7,
        }),
        mutable: true,
    };

    let err = validate_object_inputs_and_gas(44, &[input], None)
        .expect_err("shared transaction refs must use the initial shared version");
    assert!(
        err.error
            .as_ref()
            .expect("rpc error")
            .message
            .contains("must use shared initial version 7")
    );
}

#[test]
fn shared_view_input_requires_a_full_current_ref() {
    let input = kanari_types::transaction::ObjectInput {
        object_ref: kanari_types::transaction::ObjectRef::new("0x1", 8, "".to_string()),
        owner: Some(kanari_types::transaction::ObjectOwnerKind::Shared {
            initial_shared_version: 7,
        }),
        mutable: false,
    };

    let err = validate_view_object_inputs(44, &[input])
        .expect_err("view calls must use complete current object refs");
    assert!(
        err.error
            .as_ref()
            .expect("rpc error")
            .message
            .contains("must include both version and digest")
    );
}

#[test]
fn shared_transaction_input_rejects_empty_digest_at_shape() {
    let input = kanari_types::transaction::ObjectInput {
        object_ref: kanari_types::transaction::ObjectRef::new("0x1", 7, "".to_string()),
        owner: Some(kanari_types::transaction::ObjectOwnerKind::Shared {
            initial_shared_version: 7,
        }),
        mutable: true,
    };

    let err = validate_object_inputs_and_gas(44, &[input], None)
        .expect_err("shared transaction refs must include a digest");
    assert_eq!(err.error.as_ref().expect("rpc error").code, -32602);
    assert!(err.error.as_ref().expect("rpc error").message.contains("must include a digest"));
}

#[test]
fn gas_payment_rejects_stale_state_ref() {
    use kanari_types::transaction::{GasPayment, ObjectRef};

    let engine = kanari_core::BlockchainEngine::new_in_memory().expect("in-memory engine");
    let (cap_id, initial_version, stale_digest) = {
        let state = engine.state_read();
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
        (
            caps[0].0.clone(),
            stored.owner_kind.initial_shared_version().unwrap(),
            stored.digest(&caps[0].0),
        )
    };

    {
        let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
        let stored = state.get_object(&cap_id).unwrap().unwrap();
        let mut next = stored;
        next.version += 1;
        let mut cs = ChangeSet::new();
        cs.created_objects.push((
            cap_id.clone(),
            CreatedObject {
                owner: next.owner,
                owner_kind: next.owner_kind,
                uid: next.uid,
                id: next.id,
                type_name: next.type_name,
                data: next.data,
                version: next.version,
            },
        ));
        state.apply_changeset_without_supply_validation(&cs).unwrap();
    }

    let (current_version, current_digest) = {
        let state = engine.state_read();
        let stored = state.get_object(&cap_id).unwrap().unwrap();
        (stored.version, stored.digest(&cap_id))
    };
    assert!(current_version > initial_version);

    let rpc_state = RpcServerState::new(std::sync::Arc::new(engine));
    let stale = GasPayment {
        payment_objects: vec![ObjectRef::new(cap_id.clone(), current_version, stale_digest)],
        owner: "0x1".to_string(),
        budget: 1,
        price: 1,
        coin_type: None,
        price_version: None,
    };
    let err = super::validate_gas_payment_match_state(&rpc_state, 44, Some(&stale))
        .expect_err("stale gas payment ref must be rejected");
    assert_eq!(err.error.as_ref().expect("rpc error").code, -32602);
    assert!(
        err.error.as_ref().expect("rpc error").message.contains("does not match current state ref")
    );

    let current = GasPayment {
        payment_objects: vec![ObjectRef::new(cap_id, current_version, current_digest)],
        owner: "0x1".to_string(),
        budget: 1,
        price: 1,
        coin_type: None,
        price_version: None,
    };
    super::validate_gas_payment_match_state(&rpc_state, 44, Some(&current))
        .expect("current gas payment ref must be accepted");
}

#[test]
fn ref_version_contract_property_sweep() {
    for initial in [0u64, 1, 2, 7, 42, u64::MAX - 1] {
        for stored in [0u64, 1, 2, 7, 42, 999, u64::MAX - 1] {
            let shared = kanari_types::transaction::ObjectOwnerKind::Shared {
                initial_shared_version: initial,
            };
            assert_eq!(shared.ref_version(stored), initial, "shared ref must pin initial version");

            let address =
                kanari_types::transaction::ObjectOwnerKind::AddressOwner("0x1".to_string());
            assert_eq!(address.ref_version(stored), stored);

            let immutable = kanari_types::transaction::ObjectOwnerKind::Immutable;
            assert_eq!(immutable.ref_version(stored), stored);

            let object = kanari_types::transaction::ObjectOwnerKind::ObjectOwner("0x2".to_string());
            assert_eq!(object.ref_version(stored), stored);
        }
    }
}

#[test]
fn shared_object_input_rejects_stale_digest_after_mutation() {
    use kanari_types::transaction::{ObjectInput, ObjectOwnerKind, ObjectRef};

    let engine = kanari_core::BlockchainEngine::new_in_memory().expect("in-memory engine");
    let (cap_id, initial_version, stale_digest) = {
        let state = engine.state_read();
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
        (
            caps[0].0.clone(),
            stored.owner_kind.initial_shared_version().unwrap(),
            stored.digest(&caps[0].0),
        )
    };

    // Advance the shared object so the captured digest becomes stale.
    {
        let mut state = engine.state.write().unwrap_or_else(|e| e.into_inner());
        let stored = state.get_object(&cap_id).unwrap().unwrap();
        let mut next = stored;
        next.version += 1;
        let mut cs = ChangeSet::new();
        cs.created_objects.push((
            cap_id.clone(),
            CreatedObject {
                owner: next.owner,
                owner_kind: next.owner_kind,
                uid: next.uid,
                id: next.id,
                type_name: next.type_name,
                data: next.data,
                version: next.version,
            },
        ));
        state.apply_changeset_without_supply_validation(&cs).unwrap();
    }

    let (current_version, current_digest) = {
        let state = engine.state_read();
        let stored = state.get_object(&cap_id).unwrap().unwrap();
        (stored.version, stored.digest(&cap_id))
    };
    assert!(current_version > initial_version, "shared object version must advance");

    let rpc_state = RpcServerState::new(std::sync::Arc::new(engine));

    let stale = ObjectInput {
        object_ref: ObjectRef::new(cap_id.clone(), initial_version, stale_digest),
        owner: Some(ObjectOwnerKind::Shared { initial_shared_version: initial_version }),
        mutable: true,
    };
    let err = validate_object_inputs_match_state(&rpc_state, 44, &[stale])
        .expect_err("stale shared digest must be rejected");
    assert_eq!(err.error.as_ref().expect("rpc error").code, -32602);
    assert!(err.error.as_ref().expect("rpc error").message.contains("digest does not match state"));

    let current = ObjectInput {
        object_ref: ObjectRef::new(cap_id.clone(), initial_version, current_digest.clone()),
        owner: Some(ObjectOwnerKind::Shared { initial_shared_version: initial_version }),
        mutable: true,
    };
    validate_object_inputs_match_state(&rpc_state, 44, &[current])
        .expect("current shared digest must be accepted");

    let non_initial = ObjectInput {
        object_ref: ObjectRef::new(cap_id, initial_version + 1, current_digest),
        owner: Some(ObjectOwnerKind::Shared { initial_shared_version: initial_version }),
        mutable: true,
    };
    let err = validate_object_inputs_match_state(&rpc_state, 44, &[non_initial])
        .expect_err("shared refs must name the initial shared version");
    assert!(
        err.error
            .as_ref()
            .expect("rpc error")
            .message
            .contains("must use its initial shared version")
    );
}

#[test]
fn object_input_must_match_current_state_ref() {
    let engine = kanari_core::BlockchainEngine::new_in_memory().expect("in-memory engine");
    let state = RpcServerState::new(std::sync::Arc::new(engine));
    let input = kanari_types::transaction::ObjectInput {
        object_ref: kanari_types::transaction::ObjectRef::new("0xdead", 1, "missing".to_string()),
        owner: Some(kanari_types::transaction::ObjectOwnerKind::AddressOwner("0xa".to_string())),
        mutable: true,
    };

    let err = validate_object_inputs_match_state(&state, 44, &[input])
        .expect_err("missing object input ref must fail");

    assert_eq!(err.error.as_ref().expect("rpc error").code, -32602);
    assert!(
        err.error.as_ref().expect("rpc error").message.contains("does not match current state ref")
    );
}

#[test]
fn duplicate_mutable_object_inputs_are_rejected_at_rpc_boundary() {
    let input = kanari_types::transaction::ObjectInput {
        object_ref: kanari_types::transaction::ObjectRef::new("0x1", 1, "digest".to_string()),
        owner: Some(kanari_types::transaction::ObjectOwnerKind::AddressOwner("0xa".to_string())),
        mutable: true,
    };

    let err = validate_object_inputs_and_gas(45, &[input.clone(), input], None)
        .expect_err("duplicate mutable inputs must fail");

    assert_eq!(err.error.as_ref().expect("rpc error").code, -32602);
    assert!(
        err.error.as_ref().expect("rpc error").message.contains("Duplicate mutable object input")
    );
}

#[test]
fn equivalent_hex_mutable_object_inputs_are_rejected_at_rpc_boundary() {
    let owner = Some(kanari_types::transaction::ObjectOwnerKind::AddressOwner("0xa".to_string()));
    let short = kanari_types::transaction::ObjectInput {
        object_ref: kanari_types::transaction::ObjectRef::new("0x1", 1, "digest".to_string()),
        owner: owner.clone(),
        mutable: true,
    };
    let padded = kanari_types::transaction::ObjectInput {
        object_ref: kanari_types::transaction::ObjectRef::new(
            "0x0000000000000000000000000000000000000000000000000000000000000001",
            1,
            "digest".to_string(),
        ),
        owner,
        mutable: true,
    };

    let err = validate_object_inputs_and_gas(48, &[short, padded], None)
        .expect_err("equivalent object ids must fail duplicate check");

    assert_eq!(err.error.as_ref().expect("rpc error").code, -32602);
    assert!(
        err.error.as_ref().expect("rpc error").message.contains("Duplicate mutable object input")
    );
}

#[test]
fn unsupported_gas_payment_cannot_overlap_mutable_object_input_at_rpc_boundary() {
    let input = test_object_input("0x1", true);
    let gas_payment = overlap_gas_payment("0x1", "0x2::unlisted::UNLISTED");

    let err = validate_object_inputs_and_gas(46, &[input], Some(&gas_payment))
        .expect_err("unsupported gas coin must not overlap mutable input");

    assert_eq!(err.error.as_ref().expect("rpc error").code, -32602);
    assert!(
        err.error
            .as_ref()
            .expect("rpc error")
            .message
            .contains("cannot overlap with a mutable object input")
    );
}

#[test]
fn supported_gas_payment_may_overlap_mutable_object_input_at_rpc_boundary() {
    let input = test_object_input("0x1", true);
    let gas_payment = overlap_gas_payment("0x1", USD_COIN);

    assert!(validate_object_inputs_and_gas(56, &[input], Some(&gas_payment)).is_ok());
}

#[test]
fn equivalent_hex_unsupported_gas_overlap_is_rejected_at_rpc_boundary() {
    let input = test_object_input("0x1", true);
    let gas_payment = overlap_gas_payment(
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "0x2::unlisted::UNLISTED",
    );

    let err = validate_object_inputs_and_gas(49, &[input], Some(&gas_payment))
        .expect_err("equivalent unsupported gas/mutable input ids must fail overlap check");

    assert_eq!(err.error.as_ref().expect("rpc error").code, -32602);
    assert!(
        err.error
            .as_ref()
            .expect("rpc error")
            .message
            .contains("cannot overlap with a mutable object input")
    );
}

#[test]
fn duplicate_gas_payment_objects_are_rejected_at_rpc_boundary() {
    let gas_ref = kanari_types::transaction::ObjectRef::new("0x1", 1, "digest".to_string());
    let gas_payment = kanari_types::transaction::GasPayment {
        payment_objects: vec![gas_ref.clone(), gas_ref],
        owner: "0xa".to_string(),
        budget: 1,
        price: 1,
        coin_type: None,
        price_version: None,
    };

    let err = validate_object_inputs_and_gas(47, &[], Some(&gas_payment))
        .expect_err("duplicate gas refs must fail");

    assert_eq!(err.error.as_ref().expect("rpc error").code, -32602);
    assert!(
        err.error.as_ref().expect("rpc error").message.contains("Duplicate gas payment object")
    );
}

#[test]
fn multiple_gas_payment_objects_are_rejected_at_rpc_boundary() {
    let gas_payment = kanari_types::transaction::GasPayment {
        payment_objects: vec![
            kanari_types::transaction::ObjectRef::new("0x1", 1, "digest-one".to_string()),
            kanari_types::transaction::ObjectRef::new("0x2", 1, "digest-two".to_string()),
        ],
        owner: "0xa".to_string(),
        budget: 1,
        price: 1,
        coin_type: Some(USD_COIN.to_string()),
        price_version: None,
    };

    let err = validate_object_inputs_and_gas(55, &[], Some(&gas_payment))
        .expect_err("multiple gas objects are unsupported");

    assert!(err.error.as_ref().expect("rpc error").message.contains("exactly one object"));
}

#[test]
fn invalid_object_input_id_is_rejected_at_rpc_boundary() {
    let input = kanari_types::transaction::ObjectInput {
        object_ref: kanari_types::transaction::ObjectRef::new(
            "not-an-object-id",
            1,
            "digest".to_string(),
        ),
        owner: Some(kanari_types::transaction::ObjectOwnerKind::AddressOwner("0xa".to_string())),
        mutable: true,
    };

    let err = validate_object_inputs_and_gas(50, &[input], None)
        .expect_err("invalid object id must fail");

    assert_eq!(err.error.as_ref().expect("rpc error").code, -32602);
    assert!(err.error.as_ref().expect("rpc error").message.contains("must be a valid object id"));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Hex encodings of the same object must remain the same conflict domain
    /// when the declared gas coin does not support input overlap.
    #[test]
    fn canonical_object_id_overlap_cannot_bypass_rpc_validation(
        object_id in 1u64..u64::MAX,
        leading_zeroes in 0usize..48,
        uppercase in any::<bool>(),
    ) {
        let compact = format!("0x{object_id:x}");
        let digits = if uppercase {
            format!("{object_id:X}")
        } else {
            format!("{object_id:x}")
        };
        let padded = format!("0x{}{}", "0".repeat(leading_zeroes), digits);
        let input = test_object_input(compact, true);
        let gas_payment = overlap_gas_payment(padded, "0x2::unlisted::UNLISTED");

        let error = validate_object_inputs_and_gas(51, &[input], Some(&gas_payment))
            .expect_err("canonical-equivalent unsupported gas and mutable input must conflict");
        prop_assert!(error
            .error
            .as_ref()
            .expect("rpc error")
            .message
            .contains("cannot overlap with a mutable object input"));
    }

    /// Unsupported gas cannot overlap a mutable input regardless of object-id
    /// spelling. The same reference is valid as a read-only input.
    #[test]
    fn overlap_policy_is_invariant_under_object_id_encodings(
        object_id in 1u64..u64::MAX,
        leading_zeroes in 0usize..48,
        uppercase in any::<bool>(),
        mutable in any::<bool>(),
    ) {
        let compact = format!("0x{object_id:x}");
        let digits = if uppercase {
            format!("{object_id:X}")
        } else {
            format!("{object_id:x}")
        };
        let padded = format!("0x{}{}", "0".repeat(leading_zeroes), digits);
        let input = test_object_input(compact, mutable);
        let gas_payment = overlap_gas_payment(padded, "0x2::unlisted::UNLISTED");

        let result = validate_object_inputs_and_gas(52, &[input], Some(&gas_payment));
        if mutable {
            let error = result.expect_err("mutable input must not overlap gas");
            prop_assert!(error
                .error
                .as_ref()
                .expect("rpc error")
                .message
                .contains("cannot overlap with a mutable object input"));
        } else {
            prop_assert!(result.is_ok());
        }
    }

    /// Adversarial object-input metadata must be handled as a normal RPC
    /// validation result, never as a panic.  This covers malformed IDs,
    /// owner declarations, versions, and digests before they reach Move.
    #[test]
    fn malformed_object_input_metadata_is_bounded_at_rpc_validation(
        object_id in ".{0,256}",
        owner in ".{0,256}",
        digest in ".{0,256}",
        version in any::<u64>(),
        mutable in any::<bool>(),
        owner_kind in 0u8..3,
    ) {
        let owner = match owner_kind {
            0 => kanari_types::transaction::ObjectOwnerKind::AddressOwner(owner),
            1 => kanari_types::transaction::ObjectOwnerKind::Shared { initial_shared_version: 1 },
            _ => kanari_types::transaction::ObjectOwnerKind::Immutable,
        };
        let input = kanari_types::transaction::ObjectInput {
            object_ref: kanari_types::transaction::ObjectRef::new(
                object_id,
                version,
                digest,
            ),
            owner: Some(owner),
            mutable,
        };

        let _ = validate_object_inputs_and_gas(51, &[input], None);
    }

    /// RPC clients may submit transaction bytes that are truncated, noncanonical,
    /// or deliberately shaped like a large BCS container.  Decoding must remain
    /// an ordinary fallible operation at this boundary; malformed bytes must not
    /// unwind the RPC worker.
    #[test]
    fn malformed_signed_transaction_bcs_is_fallible(
        payload in prop::collection::vec(any::<u8>(), 0..4096),
    ) {
        let _ = bcs::from_bytes::<kanari_types::transaction::SignedTransaction>(&payload);
    }

    /// Larger adversarial BCS payloads must stay within the normal error path
    /// too.  This guards the RPC decoder against panics when a request mixes
    /// arbitrary bytes with container-sized prefixes.
    #[test]
    fn large_malformed_signed_transaction_bcs_is_fallible(
        payload in prop::collection::vec(any::<u8>(), 4096..16384),
    ) {
        let _ = bcs::from_bytes::<kanari_types::transaction::SignedTransaction>(&payload);
    }
}

#[test]
fn selects_distinct_native_transfer_and_gas_objects_when_one_coin_is_insufficient() {
    use kanari_rpc_api::ObjectInfo;
    use kanari_types::transaction::ObjectOwnerKind;

    let owned_objects = vec![
        ObjectInfo {
            id: "0x1".to_string(),
            owner: "0xa".to_string(),
            owner_kind: ObjectOwnerKind::AddressOwner("0xa".to_string()),
            type_: CoinModule::coin_type(GAS_COIN),
            data: {
                let mut bytes = vec![0u8; 40];
                bytes[32..40].copy_from_slice(&100u64.to_le_bytes());
                bytes
            },
            version: 1,
            digest: Some("d1".to_string()),
        },
        ObjectInfo {
            id: "0x2".to_string(),
            owner: "0xa".to_string(),
            owner_kind: ObjectOwnerKind::AddressOwner("0xa".to_string()),
            type_: CoinModule::coin_type(GAS_COIN),
            data: {
                let mut bytes = vec![0u8; 40];
                bytes[32..40].copy_from_slice(&50u64.to_le_bytes());
                bytes
            },
            version: 1,
            digest: Some("d2".to_string()),
        },
    ];

    let pending_access_keys = HashSet::new();
    let (coin, gas) = select_native_transfer_and_gas_payment(
        &owned_objects,
        "0xa",
        60,
        50,
        1,
        &pending_access_keys,
        &HashSet::new(),
    )
    .unwrap();
    assert_eq!(coin.object_id, "0x1");
    assert_ne!(coin.object_id, gas.payment_objects[0].object_id);
    assert_eq!(gas.payment_objects[0].object_id, "0x2");
}

#[test]
fn native_transfer_prefers_one_coin_for_transfer_and_gas() {
    use kanari_rpc_api::ObjectInfo;
    use kanari_types::transaction::ObjectOwnerKind;

    let coin = |id: &str, balance: u64| ObjectInfo {
        id: id.to_string(),
        owner: "0xa".to_string(),
        owner_kind: ObjectOwnerKind::AddressOwner("0xa".to_string()),
        type_: CoinModule::coin_type(GAS_COIN),
        data: {
            let mut bytes = vec![0u8; 40];
            bytes[32..40].copy_from_slice(&balance.to_le_bytes());
            bytes
        },
        version: 1,
        digest: Some(format!("{id}:digest")),
    };
    let owned_objects = vec![coin("0xsmall", 1_000_000_000), coin("0xlarge", 11_000_000_000)];

    let (transfer, gas) = select_native_transfer_and_gas_payment(
        &owned_objects,
        "0xa",
        1_000_000_000,
        100_000,
        1,
        &HashSet::new(),
        &HashSet::new(),
    )
    .unwrap();

    assert_eq!(transfer.object_id, "0xlarge");
    assert_eq!(gas.payment_objects[0].object_id, transfer.object_id);
}

#[test]
fn native_transfer_selection_skips_pending_object_refs() {
    use kanari_rpc_api::ObjectInfo;
    use kanari_types::transaction::ObjectOwnerKind;

    let owned_objects = ["0x1", "0x2", "0x3", "0x4"]
        .into_iter()
        .map(|id| ObjectInfo {
            id: id.to_string(),
            owner: "0xa".to_string(),
            owner_kind: ObjectOwnerKind::AddressOwner("0xa".to_string()),
            type_: CoinModule::coin_type(GAS_COIN),
            data: {
                let mut bytes = vec![0u8; 40];
                bytes[32..40].copy_from_slice(&100u64.to_le_bytes());
                bytes
            },
            version: 1,
            digest: Some(format!("{id}:digest")),
        })
        .collect::<Vec<_>>();

    let pending_access_keys =
        HashSet::from(["mut:object:0x1".to_string(), "mut:gas:0x2".to_string()]);
    let (coin, gas) = select_native_transfer_and_gas_payment(
        &owned_objects,
        "0xa",
        60,
        10,
        1,
        &pending_access_keys,
        &HashSet::new(),
    )
    .unwrap();

    assert_ne!(coin.object_id, "0x1");
    assert_ne!(gas.payment_objects[0].object_id, "0x2");
    assert_eq!(coin.object_id, gas.payment_objects[0].object_id);
}

#[test]
fn allows_native_transfer_when_one_coin_covers_transfer_and_gas() {
    use kanari_rpc_api::ObjectInfo;
    use kanari_types::transaction::ObjectOwnerKind;

    let owned_objects = vec![ObjectInfo {
        id: "0x1".to_string(),
        owner: "0xa".to_string(),
        owner_kind: ObjectOwnerKind::AddressOwner("0xa".to_string()),
        type_: CoinModule::coin_type(GAS_COIN),
        data: {
            let mut bytes = vec![0u8; 40];
            bytes[32..40].copy_from_slice(&100u64.to_le_bytes());
            bytes
        },
        version: 1,
        digest: Some("d1".to_string()),
    }];

    let pending_access_keys = HashSet::new();
    let (transfer, gas) = select_native_transfer_and_gas_payment(
        &owned_objects,
        "0xa",
        60,
        10,
        1,
        &pending_access_keys,
        &HashSet::new(),
    )
    .unwrap();
    assert_eq!(transfer.object_id, "0x1");
    assert_eq!(gas.payment_objects[0].object_id, transfer.object_id);
}

#[test]
fn native_transfer_uses_one_coin_when_pair_refs_are_locked() {
    use kanari_rpc_api::ObjectInfo;
    use kanari_types::transaction::ObjectOwnerKind;

    let owned_objects = [("0x1", 1_000u64), ("0x2", 100u64), ("0x3", 50u64)]
        .into_iter()
        .map(|(id, balance)| ObjectInfo {
            id: id.to_string(),
            owner: "0xa".to_string(),
            owner_kind: ObjectOwnerKind::AddressOwner("0xa".to_string()),
            type_: CoinModule::coin_type(GAS_COIN),
            data: {
                let mut bytes = vec![0u8; 40];
                bytes[32..40].copy_from_slice(&balance.to_le_bytes());
                bytes
            },
            version: 1,
            digest: Some(format!("{id}:digest")),
        })
        .collect::<Vec<_>>();

    let pending_access_keys =
        HashSet::from(["mut:object:0x1".to_string(), "mut:gas:0x2".to_string()]);
    let (pending_transfer, pending_gas) = select_native_transfer_and_gas_payment(
        &owned_objects,
        "0xa",
        10,
        1,
        1,
        &pending_access_keys,
        &HashSet::new(),
    )
    .unwrap();
    assert_eq!(pending_transfer.object_id, "0x3");
    assert_eq!(pending_gas.payment_objects[0].object_id, pending_transfer.object_id);

    let (transfer, gas) = select_native_transfer_and_gas_payment(
        &owned_objects,
        "0xa",
        10,
        1,
        1,
        &HashSet::new(),
        &HashSet::new(),
    )
    .unwrap();
    assert_eq!(transfer.object_id, gas.payment_objects[0].object_id);
}

#[test]
fn native_transfer_selection_skips_client_excluded_object_refs() {
    use kanari_rpc_api::ObjectInfo;
    use kanari_types::transaction::ObjectOwnerKind;

    let owned_objects = ["0x1", "0x2", "0x3", "0x4"]
        .into_iter()
        .map(|id| ObjectInfo {
            id: id.to_string(),
            owner: "0xa".to_string(),
            owner_kind: ObjectOwnerKind::AddressOwner("0xa".to_string()),
            type_: CoinModule::coin_type(GAS_COIN),
            data: {
                let mut bytes = vec![0u8; 40];
                bytes[32..40].copy_from_slice(&100u64.to_le_bytes());
                bytes
            },
            version: 1,
            digest: Some(format!("{id}:digest")),
        })
        .collect::<Vec<_>>();

    let excluded_object_ids = HashSet::from(["0x1".to_string(), "0x2".to_string()]);
    let (coin, gas) = select_native_transfer_and_gas_payment(
        &owned_objects,
        "0xa",
        60,
        10,
        1,
        &HashSet::new(),
        &excluded_object_ids,
    )
    .unwrap();

    assert_ne!(coin.object_id, "0x1");
    assert_ne!(coin.object_id, "0x2");
    assert_ne!(gas.payment_objects[0].object_id, "0x1");
    assert_ne!(gas.payment_objects[0].object_id, "0x2");
    assert_eq!(coin.object_id, gas.payment_objects[0].object_id);
}

fn coin_change(
    object_id: &str,
    owner: &str,
    token_type: &str,
) -> kanari_types::transaction::ObjectChange {
    kanari_types::transaction::ObjectChange {
        change_type: kanari_types::transaction::ObjectChangeKind::Transferred,
        object_ref: kanari_types::transaction::ObjectRef::new(
            object_id.to_string(),
            2,
            "0xdigest".to_string(),
        ),
        previous_object_ref: None,
        type_: Some(format!("0x2::coin::Coin<{token_type}>")),
        owner: Some(kanari_types::transaction::ObjectOwnerKind::AddressOwner(owner.to_string())),
        previous_owner: None,
        previous_version: Some(1),
        amount: None,
    }
}

fn empty_success_effect() -> kanari_types::transaction::TransactionEffects {
    kanari_types::transaction::TransactionEffects {
        status: "success".to_string(),
        gas_used: 10,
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
    }
}

#[test]
fn transfers_from_effect_collects_every_coin_movement() {
    let mut effect = empty_success_effect();
    effect.transferred = vec![
        coin_change("0xaaa", "0xbbb", "0x1::james::JAMES"),
        coin_change("0xccc", "0xddd", "0x2::kanari::KANARI"),
    ];
    // Same coin repeated in another bucket must not duplicate.
    effect.object_changes = vec![coin_change("0xaaa", "0xbbb", "0x1::james::JAMES")];

    let transfers = transfers_from_effect(None, &effect);
    assert_eq!(transfers.len(), 2);
    assert_eq!(transfers[0].transfer_token_type.as_deref(), Some("0x1::james::JAMES"));
    assert_eq!(transfers[1].transfer_token_type.as_deref(), Some("0x2::kanari::KANARI"));
}

#[test]
fn effect_carried_amount_flows_into_transfer() {
    let mut effect = empty_success_effect();
    let mut change = coin_change("0xaaa", "0xbbb", "0x1::james::JAMES");
    // 100 THB in base units at decimals 6, recorded post-move on the coin.
    change.amount = Some(100_000_000);
    effect.transferred = vec![change];
    let transfers = transfers_from_effect(None, &effect);
    assert_eq!(transfers.len(), 1);
    assert_eq!(transfers[0].transfer_amount, Some(100_000_000));
    assert_eq!(transfers[0].transfer_token_type.as_deref(), Some("0x1::james::JAMES"));
}

#[test]
fn enrich_merges_split_coin_effect_into_arg_entry() {
    // Arg entry keys on the source coin (0xaaa); the split result is a
    // fresh coin (0xccc) in effects with previous_owner=None. They are
    // one economic transfer and must merge into a single entry that
    // adopts the created coin id.
    let mut details = base_transaction_details(
        "0xhash".to_string(),
        "pending".to_string(),
        None,
        "transfer",
        "0xsender".to_string(),
        "0xsender".to_string(),
        100_000,
        1,
    );
    push_transfer_entry(
        &mut details,
        kanari_rpc_api::TransferEntry {
            recipient: Some("0xbbb".to_string()),
            transfer_amount: Some(77),
            transfer_token_type: Some("0x1::james::JAMES".to_string()),
            transfer_decimals: None,
            previous_owner: None,
            coin_object_id: Some("0xaaa".to_string()),
        },
    );

    let mut effect = empty_success_effect();
    let mut created = coin_change("0xccc", "0xbbb", "0x1::james::JAMES");
    created.change_type = kanari_types::transaction::ObjectChangeKind::Created;
    created.amount = Some(77);
    effect.created = vec![created];
    enrich_transfer_from_effect(None, &mut details, &effect);

    let transfers = details.transfers.as_ref().unwrap();
    assert_eq!(transfers.len(), 1, "split-coin effect must merge into the arg entry");
    assert_eq!(transfers[0].coin_object_id.as_deref(), Some("0xccc"));
    assert_eq!(transfers[0].previous_owner.as_deref(), Some("0xsender"));
    assert_eq!(transfers[0].transfer_token_type.as_deref(), Some("0x1::james::JAMES"));
}

#[test]
fn enrich_merges_arg_amount_with_effect_owner_by_coin_id() {
    let mut details = base_transaction_details(
        "0xhash".to_string(),
        "pending".to_string(),
        None,
        "transfer",
        "0x1".to_string(),
        "0x1".to_string(),
        100_000,
        1,
    );
    push_transfer_entry(
        &mut details,
        kanari_rpc_api::TransferEntry {
            recipient: Some("0xbbb".to_string()),
            transfer_amount: Some(77),
            transfer_token_type: None,
            transfer_decimals: None,
            previous_owner: None,
            coin_object_id: Some("0xaaa".to_string()),
        },
    );

    let mut effect = empty_success_effect();
    effect.transferred = vec![coin_change("0xaaa", "0xbbb", "0x1::james::JAMES")];
    enrich_transfer_from_effect(None, &mut details, &effect);

    // Merged into one entry, not appended as a second.
    let transfers = details.transfers.as_ref().unwrap();
    assert_eq!(transfers.len(), 1);
    assert_eq!(transfers[0].recipient.as_deref(), Some("0xbbb"));
    assert_eq!(transfers[0].transfer_amount, Some(77));
    assert_eq!(transfers[0].transfer_token_type.as_deref(), Some("0x1::james::JAMES"));
}

#[test]
fn effect_only_sender_change_back_is_filtered_as_noise() {
    let mut details = base_transaction_details(
        "0xhash".to_string(),
        "pending".to_string(),
        None,
        "transfer",
        "0xsender".to_string(),
        "0xsender".to_string(),
        100_000,
        1,
    );
    let mut effect = empty_success_effect();
    let mut noise = coin_change("0xaaa", "0xsender", "0x1::james::JAMES");
    noise.previous_owner =
        Some(kanari_types::transaction::ObjectOwnerKind::AddressOwner("0xsender".to_string()));
    effect.mutated = vec![noise];
    enrich_transfer_from_effect(None, &mut details, &effect);
    assert!(
        details.transfers.is_none() || details.transfers.as_ref().unwrap().is_empty(),
        "sender change-back without amount must not appear as a transfer"
    );
}

#[test]
fn arg_backed_self_transfer_survives_noise_filter() {
    let mut details = base_transaction_details(
        "0xhash".to_string(),
        "pending".to_string(),
        None,
        "transfer",
        "0xsender".to_string(),
        "0xsender".to_string(),
        100_000,
        1,
    );
    push_transfer_entry(
        &mut details,
        kanari_rpc_api::TransferEntry {
            recipient: Some("0xsender".to_string()),
            transfer_amount: Some(77),
            transfer_token_type: Some("0x1::james::JAMES".to_string()),
            transfer_decimals: None,
            previous_owner: None,
            coin_object_id: Some("0xaaa".to_string()),
        },
    );
    let mut effect = empty_success_effect();
    let mut noise = coin_change("0xaaa", "0xsender", "0x1::james::JAMES");
    noise.previous_owner =
        Some(kanari_types::transaction::ObjectOwnerKind::AddressOwner("0xsender".to_string()));
    effect.mutated = vec![noise];
    enrich_transfer_from_effect(None, &mut details, &effect);
    let transfers = details.transfers.as_ref().unwrap();
    assert_eq!(transfers.len(), 1);
    assert_eq!(transfers[0].transfer_amount, Some(77));
}

/// Protocol-constant contract: without state, only the KANARI and USD
/// settlement constants resolve; every other token is unknown (None), never
/// an invented decimal.
#[test]
fn lookup_token_decimals_uses_protocol_constants_only() {
    assert_eq!(lookup_token_decimals(None, Some(GAS_COIN)), Some(9));
    assert_eq!(lookup_token_decimals(None, Some(USD_COIN)), Some(6));
    assert_eq!(lookup_token_decimals(None, Some("0xabc::thb::THB")), None);
    assert_eq!(lookup_token_decimals(None, None), None);
}

#[test]
fn typeless_arg_entry_backfills_from_matching_effect_entry() {
    // Committed entry-function calls (e.g. token::transfer_amount) carry the
    // coin in object inputs: the source object is consumed, so the arg entry
    // has (recipient, amount) but no token type, while the split coin in
    // effects has the type under a different object id.
    let mut details = base_transaction_details(
        "0xhash".to_string(),
        "pending".to_string(),
        None,
        "transfer",
        "0xsender".to_string(),
        "0xsender".to_string(),
        100_000,
        1,
    );
    push_transfer_entry(
        &mut details,
        kanari_rpc_api::TransferEntry {
            recipient: Some("0xbbb".to_string()),
            transfer_amount: Some(500_000),
            transfer_token_type: None,
            transfer_decimals: None,
            previous_owner: None,
            coin_object_id: Some("0xsource".to_string()),
        },
    );
    let mut effect = empty_success_effect();
    let mut split = coin_change("0xsplit", "0xbbb", "0xabc::thb::THB");
    split.amount = Some(500_000);
    effect.created = vec![split];
    enrich_transfer_from_effect(None, &mut details, &effect);

    let transfers = details.transfers.as_ref().unwrap();
    let arg_entry = transfers
        .iter()
        .find(|t| t.coin_object_id.as_deref() == Some("0xsource"))
        .expect("arg entry survives");
    assert_eq!(arg_entry.transfer_token_type.as_deref(), Some("0xabc::thb::THB"));
}

#[test]
fn ambiguous_backfill_never_mislabels_funds() {
    let mut details = base_transaction_details(
        "0xhash".to_string(),
        "pending".to_string(),
        None,
        "transfer",
        "0xsender".to_string(),
        "0xsender".to_string(),
        100_000,
        1,
    );
    push_transfer_entry(
        &mut details,
        kanari_rpc_api::TransferEntry {
            recipient: Some("0xbbb".to_string()),
            transfer_amount: Some(500_000),
            transfer_token_type: None,
            transfer_decimals: None,
            previous_owner: None,
            coin_object_id: Some("0xsource".to_string()),
        },
    );
    let mut effect = empty_success_effect();
    let mut first = coin_change("0xsplit1", "0xbbb", "0xabc::thb::THB");
    first.amount = Some(500_000);
    let mut second = coin_change("0xsplit2", "0xbbb", "0xabc::other::OTH");
    second.amount = Some(500_000);
    effect.created = vec![first, second];
    enrich_transfer_from_effect(None, &mut details, &effect);

    let transfers = details.transfers.as_ref().unwrap();
    let arg_entry = transfers
        .iter()
        .find(|t| t.coin_object_id.as_deref() == Some("0xsource"))
        .expect("arg entry survives");
    assert_eq!(arg_entry.transfer_token_type, None);
}

#[test]
fn recipient_sees_incoming_token_transfer_in_activity() {
    // Regression: entry-function token transfers carry the coin in object
    // inputs, so tx_matches_owner (sender-only) misses the recipient. The
    // enriched details must still match the recipient's activity filter.
    // Full-length addresses: normalize_addr pads/validates like production.
    let sender = "0x1111111111111111111111111111111111111111111111111111111111111111";
    let recipient = "0x2222222222222222222222222222222222222222222222222222222222222222";
    let stranger = "0x3333333333333333333333333333333333333333333333333333333333333333";
    let mut details = base_transaction_details(
        "0xhash".to_string(),
        "committed".to_string(),
        None,
        "transfer",
        sender.to_string(),
        sender.to_string(),
        100_000,
        1,
    );
    push_transfer_entry(
        &mut details,
        kanari_rpc_api::TransferEntry {
            recipient: Some(recipient.to_string()),
            transfer_amount: Some(500_000),
            transfer_token_type: Some("0xabc::thb::THB".to_string()),
            transfer_decimals: Some(6),
            previous_owner: Some(sender.to_string()),
            coin_object_id: Some("0xsplit".to_string()),
        },
    );
    let owner_norm = recipient.trim_start_matches("0x");
    // Entry-function token call (not a native transfer): sender-only filter misses.
    let entry_tx = Transaction::ExecuteFunction {
        sender: sender.to_string(),
        module: "0xabc::thb".to_string(),
        function: "transfer_amount".to_string(),
        type_args: vec![],
        args: vec![],
        object_inputs: vec![],
        gas_payment: None,
        gas_limit: 100_000,
        gas_price: 1,
    };
    assert!(!tx_matches_owner(&entry_tx, Some(owner_norm)));
    assert!(details_involve_owner(&details, Some(owner_norm)));
    assert!(details_involve_owner(&details, Some(sender.trim_start_matches("0x"))));
    assert!(!details_involve_owner(&details, Some(stranger.trim_start_matches("0x"))));
    assert!(details_involve_owner(&details, None));
}

#[test]
fn multiple_transfers_are_all_preserved() {
    let mut details = base_transaction_details(
        "0xhash".to_string(),
        "pending".to_string(),
        None,
        "transfer",
        "0x1".to_string(),
        "0x1".to_string(),
        100_000,
        1,
    );
    push_transfer_entry(
        &mut details,
        kanari_rpc_api::TransferEntry {
            recipient: Some("0xbbb".to_string()),
            transfer_amount: Some(5),
            transfer_token_type: Some("0x1::james::JAMES".to_string()),
            transfer_decimals: None,
            previous_owner: None,
            coin_object_id: None,
        },
    );
    push_transfer_entry(
        &mut details,
        kanari_rpc_api::TransferEntry {
            recipient: Some("0xddd".to_string()),
            transfer_amount: Some(6),
            transfer_token_type: Some("0x2::kanari::KANARI".to_string()),
            transfer_decimals: Some(9),
            previous_owner: None,
            coin_object_id: None,
        },
    );
    let transfers = details.transfers.as_ref().unwrap();
    assert_eq!(transfers.len(), 2);
    assert_eq!(transfers[0].recipient.as_deref(), Some("0xbbb"));
    assert_eq!(transfers[0].transfer_amount, Some(5));
    assert_eq!(transfers[1].recipient.as_deref(), Some("0xddd"));
    assert_eq!(transfers[1].transfer_amount, Some(6));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn transfers_preserve_every_entry_in_order(
        n in 1usize..5,
        amount in 1u64..1_000_000,
    ) {
        let mut details = base_transaction_details(
            "0xhash".to_string(),
            "pending".to_string(),
            None,
            "transfer",
            "0x1".to_string(),
            "0x1".to_string(),
            100_000,
            1,
        );
        for i in 0..n {
            push_transfer_entry(
                &mut details,
                kanari_rpc_api::TransferEntry {
                    recipient: Some(format!("0x{i}")),
                    transfer_amount: Some(amount + i as u64),
                    transfer_token_type: Some("0x1::james::JAMES".to_string()),
                    transfer_decimals: None,
                    previous_owner: None,
                    coin_object_id: Some(format!("0xcoin{i}")),
                },
            );
        }
        let transfers = details.transfers.as_ref().unwrap();
        prop_assert_eq!(transfers.len(), n);
        prop_assert_eq!(transfers[0].recipient.as_deref(), Some("0x0"));
        prop_assert_eq!(transfers[0].transfer_amount, Some(amount));
    }
}

fn coin_object_info(object_id: &str, token_type: &str, balance: u64) -> kanari_rpc_api::ObjectInfo {
    let mut data = vec![0u8; 40];
    if let Ok(addr) = move_core_types::account_address::AccountAddress::from_hex_literal(object_id)
    {
        data[..32].copy_from_slice(addr.as_ref());
    }
    data[32..40].copy_from_slice(&balance.to_le_bytes());
    kanari_rpc_api::ObjectInfo {
        id: object_id.to_string(),
        owner: "0xa".to_string(),
        owner_kind: kanari_types::transaction::ObjectOwnerKind::AddressOwner("0xa".to_string()),
        type_: kanari_types::coin::CoinModule::coin_type(token_type),
        data,
        version: 1,
        digest: Some("digest".to_string()),
    }
}

/// Build an owned KRC-1155 `Balance` record: `Balance { id: UID, token_type,
/// amount }` BCS (32-byte UID + 32-byte token type + u64 amount).
fn krc1155_balance_object_info(
    object_id: &str,
    token_type: &str,
    amount: u64,
) -> kanari_rpc_api::ObjectInfo {
    use move_core_types::account_address::AccountAddress;

    let mut data = vec![0u8; 72];
    if let Ok(object_addr) = AccountAddress::from_hex_literal(object_id) {
        data[..32].copy_from_slice(object_addr.as_ref());
    }
    if let Ok(token_addr) = AccountAddress::from_hex_literal(token_type) {
        data[32..64].copy_from_slice(token_addr.as_ref());
    }
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    kanari_rpc_api::ObjectInfo {
        id: object_id.to_string(),
        owner: "0xa".to_string(),
        owner_kind: kanari_types::transaction::ObjectOwnerKind::AddressOwner("0xa".to_string()),
        type_: "0x2::krc_1155::Balance".to_string(),
        data,
        version: 1,
        digest: Some(format!("{object_id}:digest")),
    }
}

const KRC1155_TEST_TOKEN_A: &str = "0xa11ce";
const KRC1155_TEST_TOKEN_B: &str = "0xb0b";

#[test]
fn krc1155_selection_prefers_single_object_when_it_covers_amount() {
    let owned = vec![
        krc1155_balance_object_info("0x1", KRC1155_TEST_TOKEN_A, 40),
        krc1155_balance_object_info("0x2", KRC1155_TEST_TOKEN_A, 500),
    ];

    let selected = select_krc1155_balances(&owned, KRC1155_TEST_TOKEN_A, 100).unwrap();

    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].id, "0x2");
}

#[test]
fn krc1155_selection_spans_multiple_objects_largest_first_and_ignores_other_tokens() {
    let owned = vec![
        krc1155_balance_object_info("0x1", KRC1155_TEST_TOKEN_A, 40),
        krc1155_balance_object_info("0x2", KRC1155_TEST_TOKEN_A, 100),
        krc1155_balance_object_info("0x3", KRC1155_TEST_TOKEN_A, 60),
        // Another token type must never be considered.
        krc1155_balance_object_info("0x4", KRC1155_TEST_TOKEN_B, 900),
    ];

    let selected = select_krc1155_balances(&owned, KRC1155_TEST_TOKEN_A, 150).unwrap();
    let ids: Vec<&str> = selected.iter().map(|object| object.id.as_str()).collect();

    // 100 + 60 covers 150; the 40-unit and foreign-token objects stay out.
    assert_eq!(ids, vec!["0x2", "0x3"]);
}

#[test]
fn krc1155_selection_selects_only_the_requested_token_type() {
    let owned = vec![
        krc1155_balance_object_info("0x1", KRC1155_TEST_TOKEN_A, 500),
        krc1155_balance_object_info("0x2", KRC1155_TEST_TOKEN_B, 70),
        krc1155_balance_object_info("0x3", KRC1155_TEST_TOKEN_B, 30),
    ];

    let selected = select_krc1155_balances(&owned, KRC1155_TEST_TOKEN_B, 60).unwrap();
    let ids: Vec<&str> = selected.iter().map(|object| object.id.as_str()).collect();

    assert_eq!(ids, vec!["0x2"]);
}

#[test]
fn krc1155_selection_errors_when_no_balance_of_that_token_exists() {
    let owned = vec![krc1155_balance_object_info("0x1", KRC1155_TEST_TOKEN_A, 500)];

    let error = select_krc1155_balances(&owned, KRC1155_TEST_TOKEN_B, 1).unwrap_err();

    assert!(
        error.to_string().contains("No KRC-1155 balance object found"),
        "unexpected error: {error}"
    );
}

#[test]
fn krc1155_selection_errors_when_total_is_insufficient() {
    let owned = vec![
        krc1155_balance_object_info("0x1", KRC1155_TEST_TOKEN_A, 60),
        krc1155_balance_object_info("0x2", KRC1155_TEST_TOKEN_A, 40),
    ];

    let error = select_krc1155_balances(&owned, KRC1155_TEST_TOKEN_A, 101).unwrap_err();

    assert!(
        error.to_string().contains("Insufficient KRC-1155 balance"),
        "unexpected error: {error}"
    );
    assert!(error.to_string().contains("available 100"));
    assert!(error.to_string().contains("required 101"));
}

#[test]
fn krc1155_selection_errors_when_more_than_three_objects_would_be_needed() {
    let owned = [0x1, 0x2, 0x3, 0x4]
        .iter()
        .map(|id| krc1155_balance_object_info(&format!("0x{id}"), KRC1155_TEST_TOKEN_A, 10))
        .collect::<Vec<_>>();

    let error = select_krc1155_balances(&owned, KRC1155_TEST_TOKEN_A, 35).unwrap_err();

    assert!(error.to_string().contains("at most 3 can be spent"), "unexpected error: {error}");
}

fn usd_price_table() -> kanari_types::gas_market::GasPriceTable {
    kanari_types::gas_market::GasPriceTable {
        version: 7,
        usd_per_gas_unit_micros: 1,
        max_staleness_versions: 600,
        entries: vec![
            kanari_types::gas_market::GasCoinEntry {
                coin_type: kanari_types::gas_coin::GAS_COIN.to_string(),
                decimals: 9,
                active: true,
                price_usd_micros: 2_000_000,
                price_version: 7,
            },
            kanari_types::gas_market::GasCoinEntry {
                coin_type: kanari_types::usd_coin::USD_COIN.to_string(),
                decimals: 6,
                active: true,
                price_usd_micros: 1_000_000,
                price_version: 7,
            },
        ],
    }
}

#[test]
fn auto_gas_prefers_usd_when_available() {
    let owned = vec![
        coin_object_info("0x1", kanari_types::gas_coin::GAS_COIN, 1_000_000_000),
        coin_object_info("0x3", kanari_types::usd_coin::USD_COIN, 5_000_000),
        coin_object_info("0x2", "0x2::usdc::USDC", 50_000_000),
    ];
    let (payment, price) = select_gas_payment_with_table(
        &owned,
        "0xa",
        100_000,
        1000,
        &[],
        &std::collections::HashSet::new(),
        &std::collections::BTreeMap::new(),
        &usd_price_table(),
    )
    .unwrap();
    assert_eq!(payment.gas_coin_type(), kanari_types::usd_coin::USD_COIN);
    assert_eq!(price, 1);
}

#[test]
fn token_transfer_uses_separate_usd_coin_for_gas_only() {
    let owned = vec![
        coin_object_info("0x1", USD_COIN, 500_000),
        coin_object_info("0x2", USD_COIN, 100_000),
        coin_object_info("0x3", GAS_COIN, 1_000_000_000),
    ];
    let (payment, price) =
        select_token_transfer_gas_payment(&owned, "0xa", 100_000, 1000, "0x1", &HashSet::new())
            .unwrap();

    assert_eq!(payment.gas_coin_type(), USD_COIN);
    assert_eq!(payment.payment_objects[0].object_id, "0x2");
    assert_eq!(price, 1);
}

#[test]
fn auto_gas_falls_back_to_kanari_when_usd_is_unavailable() {
    let owned = vec![coin_object_info("0x2", kanari_types::gas_coin::GAS_COIN, 1_000_000_000)];
    let (payment, price) = select_gas_payment_with_table(
        &owned,
        "0xa",
        100_000,
        1000,
        &[],
        &std::collections::HashSet::new(),
        &std::collections::BTreeMap::new(),
        &usd_price_table(),
    )
    .unwrap();
    assert!(payment.is_native_payment());
    assert_eq!(payment.budget, 100_000);
    assert_eq!(price, 1000);
}

#[test]
fn native_gas_uses_protocol_price_not_usd_market_quote() {
    // At the default USD table price, a 100k-unit quote is 0.05 KANARI.
    // Native gas actually settles at gas_limit * effective_gas_price = 100k
    // Mist (0.0001 KANARI), so an object covering the real max cost is enough.
    let owned = vec![coin_object_info("0x2", GAS_COIN, 100_000)];
    let (payment, price) = select_gas_payment_with_table(
        &owned,
        "0xa",
        100_000,
        1,
        &[],
        &std::collections::HashSet::new(),
        &std::collections::BTreeMap::new(),
        &usd_price_table(),
    )
    .unwrap();

    assert!(payment.is_native_payment());
    assert_eq!(payment.payment_objects[0].object_id, "0x2");
    assert_eq!(price, 1);
}

#[test]
fn one_native_coin_used_as_mutable_input_still_requires_separate_gas_coin() {
    // Sui-style object separation: the only KANARI coin is a mutable Move
    // input, so it must be excluded from gas selection. The RPC must fail
    // instead of silently assigning the same object to both roles.
    let owned = vec![coin_object_info("0x2", GAS_COIN, 100_000)];
    let err = select_gas_payment_with_table(
        &owned,
        "0xa",
        100_000,
        1,
        &["0x2".to_string()],
        &std::collections::HashSet::new(),
        &std::collections::BTreeMap::new(),
        &usd_price_table(),
    )
    .expect_err("the mutable input must not be reused as the gas object");

    assert!(err.to_string().contains("No spendable gas coin object found"));
}

#[test]
fn auto_gas_fails_when_no_coin_covers_max_cost() {
    let owned = vec![coin_object_info("0x2", kanari_types::usd_coin::USD_COIN, 1)];
    let err = select_gas_payment_with_table(
        &owned,
        "0xa",
        100_000,
        1000,
        &[],
        &std::collections::HashSet::new(),
        &std::collections::BTreeMap::new(),
        &usd_price_table(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("No spendable gas coin"));
}

/// Regression: a coin whose stored object id carries a shortened spelling
/// (`0x1abc…`, missing leading zero) broke native transfers. The build
/// handler hashed the short string, the wallet padded the id to the
/// canonical 64-hex form before submitting, and the reconstructed
/// transaction no longer matched the signed hash, so the engine rejected a
/// perfectly valid signature with "Invalid transaction signature".
#[test]
fn canonical_object_id_pads_short_spellings() {
    assert_eq!(
        canonical_object_id("0x139b412b277799f0fb3e20dbd435bdaefd009535f2b1f1d44ddefd2e41c8c9d")
            .unwrap(),
        "0x0139b412b277799f0fb3e20dbd435bdaefd009535f2b1f1d44ddefd2e41c8c9d"
    );
    let canonical = "0x9460dce8d1feeb593d1593b8b28246cd4bb1a7d24c8108faeff5c51fe4f4e127";
    assert_eq!(canonical_object_id(canonical).unwrap(), canonical);
    // Strict: an id that is not a valid address names nothing.
    assert!(canonical_object_id("not-hex").is_none());
}

#[test]
fn transfer_hash_agrees_across_id_spellings_once_canonicalized() {
    let short = "0x139b412b277799f0fb3e20dbd435bdaefd009535f2b1f1d44ddefd2e41c8c9d";
    let canonical = canonical_object_id(short).unwrap();
    let make = |id: &str| {
        Transaction::new_transfer_with_object_ref_and_gas(
            "0x1".to_string(),
            kanari_types::transaction::ObjectRef::new(id.to_string(), 1, "0xaa".to_string()),
            "0x2".to_string(),
            10_000_000_000,
            100_000,
            1,
        )
    };
    // The verbatim spelling really does change the hash (why the build side
    // hands out canonical ids), and canonicalization is idempotent.
    assert_ne!(make(short).hash(), make(&canonical).hash());
    assert_eq!(make(&canonical).hash(), make(&canonical_object_id(&canonical).unwrap()).hash());
}

/// Regression: an NFT moved with the framework entry
/// `0x2::transfer::transfer<T>(obj, recipient)` never appeared in the
/// recipient's history because the owner match only understood native KANARI
/// recipients and coin transfers. The recipient now resolves from args[1].
#[test]
fn framework_object_transfer_is_visible_to_the_recipient() {
    let recipient = move_core_types::account_address::AccountAddress::from_hex_literal(
        "0x0139b412b277799f0fb3e20dbd435bdaefd009535f2b1f1d44ddefd2e41c8c9d",
    )
    .unwrap();
    let tx = Transaction::ExecuteFunction {
        sender: "0x1".to_string(),
        module: kanari_types::transfer::TransferModule::module_path(),
        function: kanari_types::transfer::TransferModule::ENTRY_TRANSFER.to_string(),
        type_args: vec!["0x2::krc_721::Nft".to_string()],
        // args[0] is the empty object slot; the recipient is the second arg.
        args: vec![vec![], recipient.to_vec()],
        object_inputs: vec![],
        gas_payment: None,
        gas_limit: 100_000,
        gas_price: 1,
    };
    let owner_norm = hex::encode(recipient.as_ref());
    assert!(
        tx_matches_owner(&tx, Some(&owner_norm)),
        "recipient must match framework object transfers"
    );
    let unrelated = format!("0{}", "0".repeat(62) + "2");
    assert!(
        !tx_matches_owner(&tx, Some(&unrelated)),
        "unrelated owners must not match the transfer"
    );
}

proptest! {
    #[test]
    fn shared_shape_requires_initial_version_and_digest(
        initial in 1u64..100_000u64,
        wrong_version in 0u64..100_000u64,
        digest in "[a-f0-9]{0,64}",
    ) {
        prop_assume!(wrong_version != initial);
        let wrong_version_input = kanari_types::transaction::ObjectInput {
            object_ref: kanari_types::transaction::ObjectRef::new("0x1", wrong_version, "0xdigest".to_string()),
            owner: Some(kanari_types::transaction::ObjectOwnerKind::Shared {
                initial_shared_version: initial,
            }),
            mutable: true,
        };
        let err = validate_object_inputs_and_gas(44, &[wrong_version_input], None)
            .expect_err("shared tx input with wrong version must be rejected");
        prop_assert!(err.error.as_ref().expect("rpc error").message.contains("must use shared initial version"));

        let digest_input = kanari_types::transaction::ObjectInput {
            object_ref: kanari_types::transaction::ObjectRef::new("0x1", initial, digest.clone()),
            owner: Some(kanari_types::transaction::ObjectOwnerKind::Shared {
                initial_shared_version: initial,
            }),
            mutable: true,
        };
        let res = validate_object_inputs_and_gas(44, &[digest_input], None);
        if digest.is_empty() {
            let err = res.expect_err("empty digest must be rejected");
            prop_assert!(err.error.as_ref().expect("rpc error").message.contains("must include a digest"));
        } else {
            prop_assert!(res.is_ok());
        }
    }
}

proptest! {
    #[test]
    fn view_shared_shape_requires_full_ref(
        initial in 1u64..100_000u64,
        version in 0u64..100_000u64,
        digest in "[a-f0-9]{0,32}",
    ) {
        let input = kanari_types::transaction::ObjectInput {
            object_ref: kanari_types::transaction::ObjectRef::new("0x2", version, digest.clone()),
            owner: Some(kanari_types::transaction::ObjectOwnerKind::Shared {
                initial_shared_version: initial,
            }),
            mutable: false,
        };
        let res = validate_view_object_inputs(44, &[input]);
        if version == 0 || digest.is_empty() {
            prop_assert!(res.is_err());
        } else {
            prop_assert!(res.is_ok());
        }
    }
}

fn ptb_rpc_request(method: &str, params: serde_json::Value) -> kanari_rpc_api::RpcRequest {
    kanari_rpc_api::RpcRequest {
        jsonrpc: "2.0".to_string(),
        method: method.to_string(),
        params,
        id: 44,
    }
}

fn ptb_fund_coin(
    engine: &kanari_core::BlockchainEngine,
    owner_address: &str,
    coin_id: &str,
    balance: u64,
) -> kanari_types::transaction::ObjectRef {
    ptb_fund_coin_inner(engine, owner_address, coin_id, balance, false)
}

/// Like `ptb_fund_coin`, but the stored coin data carries a zeroed UID
/// prefix (the shape host-created coins land in storage with).
fn ptb_fund_coin_zero_uid(
    engine: &kanari_core::BlockchainEngine,
    owner_address: &str,
    coin_id: &str,
    balance: u64,
) -> kanari_types::transaction::ObjectRef {
    ptb_fund_coin_inner(engine, owner_address, coin_id, balance, true)
}

fn ptb_fund_coin_inner(
    engine: &kanari_core::BlockchainEngine,
    owner_address: &str,
    coin_id: &str,
    balance: u64,
    zero_uid: bool,
) -> kanari_types::transaction::ObjectRef {
    use kanari_types::transaction::{ObjectOwnerKind, ObjectRef, object_digest_v1};
    use move_core_types::account_address::AccountAddress;

    let owner = AccountAddress::from_hex_literal(owner_address).unwrap();
    let owner_kind = ObjectOwnerKind::AddressOwner(owner.to_hex_literal());
    let mut coin_data = vec![0u8; 40];
    if !zero_uid {
        coin_data[..32]
            .copy_from_slice(AccountAddress::from_hex_literal(coin_id).unwrap().as_ref());
    }
    coin_data[32..40].copy_from_slice(&balance.to_le_bytes());
    let digest =
        object_digest_v1(coin_id, 1, &owner_kind, &CoinModule::coin_type(GAS_COIN), &coin_data);

    let mut cs = ChangeSet::new();
    cs.created_objects.push((
        coin_id.to_string(),
        CreatedObject {
            owner,
            owner_kind: owner_kind.clone(),
            uid: None,
            id: None,
            type_name: CoinModule::coin_type(GAS_COIN),
            data: coin_data,
            version: 1,
        },
    ));
    // Keep the TreasuryCap total supply in step with the funded balance, or
    // the supply invariant rejects the funded coins during execution.
    {
        let state = engine.state.write().unwrap_or_else(|e| e.into_inner());
        let cap_type =
            format!("0x2::coin::TreasuryCap<{}>", CoinModule::normalize_token_type(GAS_COIN));
        if let Ok(caps) = state.query_objects(None, None, Some(&cap_type), None, None)
            && let Some((cap_id, _)) = caps.into_iter().next()
            && let Ok(Some(stored)) = state.get_object(&cap_id)
            && stored.data.len() >= 40
        {
            let current = u64::from_le_bytes(stored.data[32..40].try_into().unwrap());
            let mut updated = stored;
            updated.data[32..40].copy_from_slice(&current.saturating_add(balance).to_le_bytes());
            updated.version = updated.version.saturating_add(1);
            cs.created_objects.push((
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
    }
    engine
        .state
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .apply_changeset_without_supply_validation(&cs)
        .unwrap();
    ObjectRef::new(coin_id.to_string(), 1, digest)
}

#[tokio::test]
async fn build_and_submit_programmable_transaction_round_trip() {
    use kanari_crypto::keys::{CurveType, generate_keypair};
    use kanari_types::transaction::{
        ObjectInput, ObjectOwnerKind, PtbArg, PtbMoveCall, SignedTransaction,
    };
    use move_core_types::account_address::AccountAddress;

    let engine = kanari_core::BlockchainEngine::new_in_memory().expect("in-memory engine");
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let source_coin = "0x0000000000000000000000000000000000000000000000000000000000000c01";
    let gas_coin = "0x0000000000000000000000000000000000000000000000000000000000000c11";
    let source_ref = ptb_fund_coin(&engine, &sender.address, source_coin, 1_000_000);
    ptb_fund_coin(&engine, &sender.address, gas_coin, 1_000_000);

    let rpc_state = RpcServerState::new(std::sync::Arc::new(engine));

    let command = PtbMoveCall {
        package: "0x2".to_string(),
        module: "pay".to_string(),
        function: "split_and_transfer".to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![
            PtbArg::Pure(AccountAddress::from_hex_literal(source_coin).unwrap().to_vec()),
            PtbArg::Pure(bcs::to_bytes(&100_000u64).unwrap()),
            PtbArg::Pure(AccountAddress::from_hex_literal(&recipient.address).unwrap().to_vec()),
        ],
        object_inputs: vec![ObjectInput {
            object_ref: source_ref,
            owner: Some(ObjectOwnerKind::AddressOwner(
                AccountAddress::from_hex_literal(&sender.address).unwrap().to_hex_literal(),
            )),
            mutable: true,
        }],
    };
    let build_request = kanari_rpc_api::BuildProgrammableTransactionRequest {
        sender: sender.tagged_address(),
        commands: vec![kanari_types::transaction::PtbCommand::MoveCall(command)],
        gas_limit: 100_000,
        gas_price: 1,
        execute_immediate: Some(true),
    };
    let request = ptb_rpc_request(
        kanari_rpc_api::methods::BUILD_PROGRAMMABLE_TRANSACTION,
        serde_json::to_value(build_request).unwrap(),
    );
    let response = super::handle_build_programmable_transaction(&rpc_state, &request).await;
    assert!(response.error.is_none(), "build failed: {:?}", response.error);
    let prepared: kanari_rpc_api::ProgrammableTransactionData =
        serde_json::from_value(response.result.expect("build result")).unwrap();
    assert!(prepared.gas_payment.is_some(), "builder must select a gas payment");
    assert_eq!(prepared.commands.len(), 1);

    // The BCS payload must decode to the canonical PTB with the selected gas.
    let bcs_hex = prepared.transaction_bcs_hex.trim_start_matches("0x");
    let tx_bytes = hex::decode(bcs_hex).unwrap();
    let decoded: Transaction = bcs::from_bytes(&tx_bytes).unwrap();
    match &decoded {
        Transaction::Programmable { sender, commands, gas_payment, .. } => {
            assert_eq!(sender, &prepared.sender);
            assert_eq!(commands.len(), 1);
            assert_eq!(gas_payment, &prepared.gas_payment);
        }
        other => panic!("expected Programmable tx, got {other:?}"),
    }
    let expected_hash = format!("0x{}", hex::encode(decoded.hash()));
    assert_eq!(prepared.transaction_hash.as_deref(), Some(expected_hash.as_str()));

    // Sign exactly what the builder produced and submit for immediate execution.
    let mut signed_tx = SignedTransaction::new(decoded);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    let submit_request = kanari_rpc_api::SubmitProgrammableTransactionRequest {
        signed_transaction_bcs_hex: format!(
            "0x{}",
            hex::encode(bcs::to_bytes(&signed_tx).unwrap())
        ),
        execute_immediate: Some(true),
    };
    let submit_rpc = ptb_rpc_request(
        kanari_rpc_api::methods::SUBMIT_PROGRAMMABLE_TRANSACTION,
        serde_json::to_value(submit_request).unwrap(),
    );
    let submit_response =
        super::handle_submit_programmable_transaction(&rpc_state, &submit_rpc).await;
    assert!(submit_response.error.is_none(), "submit failed: {:?}", submit_response.error);
    let result = submit_response.result.expect("submit result");
    assert_eq!(result["success"].as_bool(), Some(true), "result: {result}");
    assert_eq!(result["submitted"].as_bool(), Some(true), "result: {result}");
}

#[tokio::test]
async fn build_programmable_transaction_rejects_empty_and_self_ref() {
    use kanari_types::transaction::{PtbArg, PtbMoveCall};

    let engine = kanari_core::BlockchainEngine::new_in_memory().expect("in-memory engine");
    let rpc_state = RpcServerState::new(std::sync::Arc::new(engine));
    let sender = "0x0000000000000000000000000000000000000000000000000000000000000a01".to_string();

    let empty = kanari_rpc_api::BuildProgrammableTransactionRequest {
        sender: sender.clone(),
        commands: vec![],
        gas_limit: 100_000,
        gas_price: 1,
        execute_immediate: None,
    };
    let request = ptb_rpc_request(
        kanari_rpc_api::methods::BUILD_PROGRAMMABLE_TRANSACTION,
        serde_json::to_value(empty).unwrap(),
    );
    let response = super::handle_build_programmable_transaction(&rpc_state, &request).await;
    let error = response.error.expect("empty PTB must be rejected");
    assert_eq!(error.code, -32602);
    assert!(error.message.contains("between 1 and"), "message: {}", error.message);

    let self_ref = kanari_rpc_api::BuildProgrammableTransactionRequest {
        sender,
        commands: vec![kanari_types::transaction::PtbCommand::MoveCall(PtbMoveCall {
            package: "0x2".to_string(),
            module: "pay".to_string(),
            function: "split_and_transfer".to_string(),
            type_args: vec![],
            args: vec![PtbArg::CreatedObject { command: 0, index: 0 }],
            object_inputs: vec![],
        })],
        gas_limit: 100_000,
        gas_price: 1,
        execute_immediate: None,
    };
    let request = ptb_rpc_request(
        kanari_rpc_api::methods::BUILD_PROGRAMMABLE_TRANSACTION,
        serde_json::to_value(self_ref).unwrap(),
    );
    let response = super::handle_build_programmable_transaction(&rpc_state, &request).await;
    let error = response.error.expect("self CreatedObject ref must be rejected");
    assert_eq!(error.code, -32602);
    assert!(error.message.contains("earlier command"), "message: {}", error.message);
}

#[tokio::test]
async fn submit_programmable_transaction_rejects_non_ptb_bcs() {
    use kanari_types::transaction::SignedTransaction;

    let engine = kanari_core::BlockchainEngine::new_in_memory().expect("in-memory engine");
    let rpc_state = RpcServerState::new(std::sync::Arc::new(engine));

    let non_ptb = Transaction::ExecuteFunction {
        sender: "0x1".to_string(),
        module: "0x2::pay".to_string(),
        function: "split_and_transfer".to_string(),
        type_args: vec![GAS_COIN.to_string()],
        args: vec![],
        object_inputs: vec![],
        gas_payment: None,
        gas_limit: 1,
        gas_price: 1,
    };
    let signed = SignedTransaction::new(non_ptb);
    let request = ptb_rpc_request(
        kanari_rpc_api::methods::SUBMIT_PROGRAMMABLE_TRANSACTION,
        serde_json::to_value(kanari_rpc_api::SubmitProgrammableTransactionRequest {
            signed_transaction_bcs_hex: format!(
                "0x{}",
                hex::encode(bcs::to_bytes(&signed).unwrap())
            ),
            execute_immediate: Some(true),
        })
        .unwrap(),
    );
    let response = super::handle_submit_programmable_transaction(&rpc_state, &request).await;
    let error = response.error.expect("non-PTB BCS must be rejected");
    assert_eq!(error.code, -32602);
    assert!(error.message.contains("not a programmable transaction"), "message: {}", error.message);
}

#[tokio::test]
async fn build_programmable_transaction_rejects_empty_native_commands() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = kanari_core::BlockchainEngine::new_in_memory().expect("in-memory engine");
    let rpc_state = RpcServerState::new(std::sync::Arc::new(engine));
    let sender = "0x0000000000000000000000000000000000000000000000000000000000000a01".to_string();

    let empty_split = kanari_rpc_api::BuildProgrammableTransactionRequest {
        sender: sender.clone(),
        commands: vec![PtbCommand::SplitCoins {
            coin: PtbArg::Pure(vec![1u8; 32]),
            amounts: vec![],
            object_inputs: vec![],
        }],
        gas_limit: 100_000,
        gas_price: 1,
        execute_immediate: None,
    };
    let request = ptb_rpc_request(
        kanari_rpc_api::methods::BUILD_PROGRAMMABLE_TRANSACTION,
        serde_json::to_value(empty_split).unwrap(),
    );
    let response = super::handle_build_programmable_transaction(&rpc_state, &request).await;
    let error = response.error.expect("empty SplitCoins amounts must be rejected");
    assert_eq!(error.code, -32602);
    assert!(error.message.contains("at least one amount"), "message: {}", error.message);

    let empty_merge = kanari_rpc_api::BuildProgrammableTransactionRequest {
        sender: sender.clone(),
        commands: vec![PtbCommand::MergeCoins {
            destination: PtbArg::Pure(vec![1u8; 32]),
            sources: vec![],
            object_inputs: vec![],
        }],
        gas_limit: 100_000,
        gas_price: 1,
        execute_immediate: None,
    };
    let request = ptb_rpc_request(
        kanari_rpc_api::methods::BUILD_PROGRAMMABLE_TRANSACTION,
        serde_json::to_value(empty_merge).unwrap(),
    );
    let response = super::handle_build_programmable_transaction(&rpc_state, &request).await;
    let error = response.error.expect("empty MergeCoins sources must be rejected");
    assert_eq!(error.code, -32602);
    assert!(error.message.contains("at least one source"), "message: {}", error.message);

    let empty_transfer = kanari_rpc_api::BuildProgrammableTransactionRequest {
        sender,
        commands: vec![PtbCommand::TransferObjects {
            objects: vec![],
            address: PtbArg::Pure(vec![2u8; 32]),
            object_inputs: vec![],
        }],
        gas_limit: 100_000,
        gas_price: 1,
        execute_immediate: None,
    };
    let request = ptb_rpc_request(
        kanari_rpc_api::methods::BUILD_PROGRAMMABLE_TRANSACTION,
        serde_json::to_value(empty_transfer).unwrap(),
    );
    let response = super::handle_build_programmable_transaction(&rpc_state, &request).await;
    let error = response.error.expect("empty TransferObjects must be rejected");
    assert_eq!(error.code, -32602);
    assert!(error.message.contains("at least one object"), "message: {}", error.message);
}

#[tokio::test]
async fn build_programmable_transaction_rejects_self_result_ref() {
    use kanari_types::transaction::{PtbArg, PtbCommand};

    let engine = kanari_core::BlockchainEngine::new_in_memory().expect("in-memory engine");
    let rpc_state = RpcServerState::new(std::sync::Arc::new(engine));

    let self_result = kanari_rpc_api::BuildProgrammableTransactionRequest {
        sender: "0x0000000000000000000000000000000000000000000000000000000000000a01".to_string(),
        commands: vec![PtbCommand::MoveCall(kanari_types::transaction::PtbMoveCall {
            package: "0x2".to_string(),
            module: "pay".to_string(),
            function: "split_and_transfer".to_string(),
            type_args: vec![],
            args: vec![PtbArg::Result { command: 0, index: 0 }],
            object_inputs: vec![],
        })],
        gas_limit: 100_000,
        gas_price: 1,
        execute_immediate: None,
    };
    let request = ptb_rpc_request(
        kanari_rpc_api::methods::BUILD_PROGRAMMABLE_TRANSACTION,
        serde_json::to_value(self_result).unwrap(),
    );
    let response = super::handle_build_programmable_transaction(&rpc_state, &request).await;
    let error = response.error.expect("self Result ref must be rejected");
    assert_eq!(error.code, -32602);
    assert!(error.message.contains("Result ref"), "message: {}", error.message);
}

#[tokio::test]
async fn build_and_submit_native_programmable_round_trip() {
    use kanari_crypto::keys::{CurveType, generate_keypair};
    use kanari_types::transaction::{
        ObjectInput, ObjectOwnerKind, PtbArg, PtbCommand, SignedTransaction,
    };
    use move_core_types::account_address::AccountAddress;

    let engine = kanari_core::BlockchainEngine::new_in_memory().expect("in-memory engine");
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let source_coin = "0x0000000000000000000000000000000000000000000000000000000000000d01";
    let gas_coin = "0x0000000000000000000000000000000000000000000000000000000000000d11";
    let source_ref = ptb_fund_coin(&engine, &sender.address, source_coin, 1_000_000);
    ptb_fund_coin(&engine, &sender.address, gas_coin, 1_000_000);
    let rpc_state = RpcServerState::new(std::sync::Arc::new(engine));

    let commands = vec![
        PtbCommand::SplitCoins {
            coin: PtbArg::Pure(AccountAddress::from_hex_literal(source_coin).unwrap().to_vec()),
            amounts: vec![PtbArg::Pure(bcs::to_bytes(&100_000u64).unwrap())],
            object_inputs: vec![ObjectInput {
                object_ref: source_ref,
                owner: Some(ObjectOwnerKind::AddressOwner(
                    AccountAddress::from_hex_literal(&sender.address).unwrap().to_hex_literal(),
                )),
                mutable: true,
            }],
        },
        PtbCommand::TransferObjects {
            objects: vec![PtbArg::CreatedObject { command: 0, index: 0 }],
            address: PtbArg::Pure(
                AccountAddress::from_hex_literal(&recipient.address).unwrap().to_vec(),
            ),
            object_inputs: vec![],
        },
    ];
    let build_request = kanari_rpc_api::BuildProgrammableTransactionRequest {
        sender: sender.tagged_address(),
        commands,
        gas_limit: 100_000,
        gas_price: 1,
        execute_immediate: Some(true),
    };
    let request = ptb_rpc_request(
        kanari_rpc_api::methods::BUILD_PROGRAMMABLE_TRANSACTION,
        serde_json::to_value(build_request).unwrap(),
    );
    let response = super::handle_build_programmable_transaction(&rpc_state, &request).await;
    assert!(response.error.is_none(), "build failed: {:?}", response.error);
    let prepared: kanari_rpc_api::ProgrammableTransactionData =
        serde_json::from_value(response.result.expect("build result")).unwrap();
    assert_eq!(prepared.commands.len(), 2);
    assert!(matches!(prepared.commands[0], PtbCommand::SplitCoins { .. }));

    let tx_bytes = hex::decode(prepared.transaction_bcs_hex.trim_start_matches("0x")).unwrap();
    let decoded: Transaction = bcs::from_bytes(&tx_bytes).unwrap();
    let mut signed_tx = SignedTransaction::new(decoded);
    signed_tx.sign(&sender.private_key, sender.curve_type).unwrap();
    let submit_request = kanari_rpc_api::SubmitProgrammableTransactionRequest {
        signed_transaction_bcs_hex: format!(
            "0x{}",
            hex::encode(bcs::to_bytes(&signed_tx).unwrap())
        ),
        execute_immediate: Some(true),
    };
    let submit_rpc = ptb_rpc_request(
        kanari_rpc_api::methods::SUBMIT_PROGRAMMABLE_TRANSACTION,
        serde_json::to_value(submit_request).unwrap(),
    );
    let submit_response =
        super::handle_submit_programmable_transaction(&rpc_state, &submit_rpc).await;
    assert!(submit_response.error.is_none(), "submit failed: {:?}", submit_response.error);
    let result = submit_response.result.expect("submit result");
    assert_eq!(result["success"].as_bool(), Some(true), "result: {result}");
    assert_eq!(result["submitted"].as_bool(), Some(true), "result: {result}");
}

#[tokio::test]
async fn submit_programmable_transaction_rejects_garbage_hex() {
    let engine = kanari_core::BlockchainEngine::new_in_memory().expect("in-memory engine");
    let rpc_state = RpcServerState::new(std::sync::Arc::new(engine));

    for bad_hex in ["0xnot-hex", "0x123", ""] {
        let request = ptb_rpc_request(
            kanari_rpc_api::methods::SUBMIT_PROGRAMMABLE_TRANSACTION,
            serde_json::to_value(kanari_rpc_api::SubmitProgrammableTransactionRequest {
                signed_transaction_bcs_hex: bad_hex.to_string(),
                execute_immediate: Some(true),
            })
            .unwrap(),
        );
        let response = super::handle_submit_programmable_transaction(&rpc_state, &request).await;
        let error = response.error.expect("garbage hex must be rejected");
        assert_eq!(error.code, -32602, "hex {bad_hex:?} must be invalid params");
    }
}

#[tokio::test]
async fn dry_run_programmable_transaction_previews_without_committing() {
    use kanari_crypto::keys::{CurveType, generate_keypair};
    use kanari_types::transaction::{
        GasPayment, ObjectInput, ObjectOwnerKind, PtbArg, PtbCommand, PtbMoveCall,
        SignedTransaction,
    };
    use move_core_types::account_address::AccountAddress;

    let engine = kanari_core::BlockchainEngine::new_in_memory().expect("in-memory engine");
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();

    let source_coin = "0x0000000000000000000000000000000000000000000000000000000000000f01";
    let gas_coin = "0x0000000000000000000000000000000000000000000000000000000000000f11";
    let source_ref = ptb_fund_coin(&engine, &sender.address, source_coin, 1_000_000);
    let gas_ref = ptb_fund_coin(&engine, &sender.address, gas_coin, 1_000_000);
    let engine = std::sync::Arc::new(engine);
    let rpc_state = RpcServerState::new(engine.clone());

    let make_signed = |module: &str| {
        let tx = Transaction::Programmable {
            sender: sender.tagged_address(),
            commands: vec![PtbCommand::MoveCall(PtbMoveCall {
                package: "0x2".to_string(),
                module: module.to_string(),
                function: "split_and_transfer".to_string(),
                type_args: vec![GAS_COIN.to_string()],
                args: vec![
                    PtbArg::Pure(AccountAddress::from_hex_literal(source_coin).unwrap().to_vec()),
                    PtbArg::Pure(bcs::to_bytes(&100_000u64).unwrap()),
                    PtbArg::Pure(
                        AccountAddress::from_hex_literal(&recipient.address).unwrap().to_vec(),
                    ),
                ],
                object_inputs: vec![ObjectInput {
                    object_ref: source_ref.clone(),
                    owner: Some(ObjectOwnerKind::AddressOwner(
                        AccountAddress::from_hex_literal(&sender.address).unwrap().to_hex_literal(),
                    )),
                    mutable: true,
                }],
            })],
            gas_payment: Some(GasPayment {
                payment_objects: vec![gas_ref.clone()],
                owner: sender.address.clone(),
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
        format!("0x{}", hex::encode(bcs::to_bytes(&signed).unwrap()))
    };

    let dry_run = |rpc_state: &RpcServerState, hex: String| {
        let request = ptb_rpc_request(
            kanari_rpc_api::methods::DRY_RUN_PROGRAMMABLE_TRANSACTION,
            serde_json::to_value(kanari_rpc_api::DryRunProgrammableTransactionRequest {
                signed_transaction_bcs_hex: hex,
            })
            .unwrap(),
        );
        let rpc_state = rpc_state.clone();
        async move { super::handle_dry_run_programmable_transaction(&rpc_state, &request).await }
    };

    // Successful preview: success reported, nothing submitted or committed.
    let response = dry_run(&rpc_state, make_signed("pay")).await;
    assert!(response.error.is_none(), "dry run failed: {:?}", response.error);
    let result = response.result.expect("dry run result");
    assert_eq!(result["success"].as_bool(), Some(true), "result: {result}");
    assert_eq!(result["previewed"].as_bool(), Some(true));
    assert_eq!(result["submitted"].as_bool(), Some(false));
    assert_eq!(result["committed"].as_bool(), Some(false));
    assert!(result["gas_used"].as_u64().is_some_and(|used| used > 0));

    let recipient_balance = {
        let state = engine.state_read();
        state
            .resolve_owner_token_balance(
                AccountAddress::from_hex_literal(&recipient.address).unwrap(),
                GAS_COIN,
            )
            .unwrap()
    };
    assert_eq!(recipient_balance, 0, "dry run must not commit any balance change");

    // Execution failure surfaces as success=false in-band, not an RPC error.
    let response = dry_run(&rpc_state, make_signed("module_that_does_not_exist")).await;
    assert!(response.error.is_none(), "dry run must not RPC-error: {:?}", response.error);
    let result = response.result.expect("dry run result");
    assert_eq!(result["success"].as_bool(), Some(false), "result: {result}");
    assert!(
        result["error_message"].as_str().is_some_and(|msg| !msg.is_empty()),
        "failed dry run must carry the execution error: {result}"
    );
}

#[tokio::test]
async fn build_consolidation_encodes_uid_from_object_id_for_zero_prefix_coins() {
    use kanari_crypto::keys::{CurveType, generate_keypair};
    use move_core_types::account_address::AccountAddress;

    let engine = kanari_core::BlockchainEngine::new_in_memory().expect("in-memory engine");
    let sender = generate_keypair(CurveType::Ed25519).unwrap();

    // A is the join primary (largest), B is stored with a zeroed UID
    // prefix and lands in the vector argument, G is the smallest coin
    // covering the gas budget so the selector reserves it for gas.
    let coin_a = "0x0000000000000000000000000000000000000000000000000000000000000e01";
    let coin_b = "0x0000000000000000000000000000000000000000000000000000000000000e02";
    let gas_g = "0x0000000000000000000000000000000000000000000000000000000000000e11";
    ptb_fund_coin(&engine, &sender.address, coin_a, 2_000_000);
    ptb_fund_coin_zero_uid(&engine, &sender.address, coin_b, 500_000);
    ptb_fund_coin(&engine, &sender.address, gas_g, 200_000);
    let rpc_state = RpcServerState::new(std::sync::Arc::new(engine));

    let request = ptb_rpc_request(
        kanari_rpc_api::methods::BUILD_NATIVE_COIN_CONSOLIDATION,
        serde_json::to_value(kanari_rpc_api::BuildNativeCoinConsolidationRequest {
            sender: sender.tagged_address(),
            required_amount: 2_500_000,
            token_type: Some(GAS_COIN.to_string()),
            recipient: None,
            amount: None,
            excluded_object_ids: Vec::new(),
            gas_limit: 100_000,
            gas_price: 1,
            execute_immediate: None,
        })
        .unwrap(),
    );
    let response = super::handle_build_native_coin_consolidation(&rpc_state, &request).await;
    assert!(response.error.is_none(), "build failed: {:?}", response.error);
    let prepared: kanari_rpc_api::CallFunctionRequest =
        serde_json::from_value(response.result.expect("build result")).unwrap();
    assert_eq!(prepared.function, "join_vec");

    // args[1] is the BCS vector<Coin> of remaining coins: ULEB count (1)
    // followed by B's blob — UID must be B's real id (not the zero prefix
    // stored in its data) and balance must be B's stored balance.
    let vector_arg = &prepared.args[1];
    assert_eq!(vector_arg[0], 1, "exactly one remaining coin in the vector");
    let blob = &vector_arg[1..];
    assert_eq!(blob.len(), 40);
    assert_eq!(
        &blob[..32],
        AccountAddress::from_hex_literal(coin_b).unwrap().as_ref(),
        "builder must encode the UID from the object id"
    );
    assert_eq!(u64::from_le_bytes(blob[32..40].try_into().unwrap()), 500_000);
}
