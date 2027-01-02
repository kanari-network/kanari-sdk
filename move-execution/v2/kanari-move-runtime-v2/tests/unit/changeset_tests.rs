use kanari_types::address::Address as KanariAddress;
use kanari_types::error::KanariUnwrapExt;
use kanari_types::transaction::{
    GasPayment, ObjectChangeKind, ObjectGraphEdgeKind, ObjectInput, ObjectOwnerKind, ObjectRef,
};

use super::*;

#[test]
fn test_changeset_transfer() {
    let mut cs = ChangeSet::new();
    let from = AccountAddress::from_hex_literal(KanariAddress::STD_ADDRESS)
        .invariant("valid standard address");
    let to = AccountAddress::from_hex_literal(KanariAddress::KANARI_SYSTEM_ADDRESS)
        .invariant("valid system address");

    cs.transfer(from, to, 100);

    assert!(cs.created_objects.is_empty(), "a bare transfer marker creates no object by itself");
    assert!(cs.gas_fee_total() == 0, "no fee coin means no fee");
}

#[test]
fn test_changeset_supply_comes_from_coin_objects() {
    let mut cs = ChangeSet::new();
    let to = AccountAddress::from_hex_literal(KanariAddress::STD_ADDRESS)
        .invariant("valid standard address");
    let mut data = vec![0u8; kanari_types::layout::MOVE_UID_BYTES];
    data.extend_from_slice(&1_000u64.to_le_bytes());

    cs.add_created_object(
        to,
        "0x2::coin::Coin<0x2::kanari::KANARI>".to_string(),
        data,
        1,
        None,
        None,
        Some("0x1000".to_string()),
    );

    assert_eq!(cs.created_objects.len(), 1, "supply is represented by a real object");
    assert_eq!(
        kanari_types::coin::CoinModule::read_balance(&cs.created_objects[0].1.data),
        Some(1_000)
    );
}

#[test]
fn nft_cap_is_a_canonical_owned_object_not_a_scalar_record() {
    let owner = AccountAddress::from_hex_literal(KanariAddress::STD_ADDRESS)
        .invariant("valid standard address");
    let cap_uid = AccountAddress::from_hex_literal("0x77").invariant("valid cap uid");
    let collection_id = AccountAddress::from_hex_literal("0x88").invariant("valid collection id");
    let cap = kanari_types::collection::NftCapRecord::new(
        kanari_types::object::UIDRecord::new(cap_uid),
        25,
        3,
        collection_id,
    );
    let expected_id = cap.object_id();

    let mut cs = ChangeSet::new();
    cs.add_nft_cap(owner, cap);

    assert_eq!(cs.created_objects.len(), 1, "the cap is a real Move object");
    let (object_id, object) = &cs.created_objects[0];
    assert_eq!(object_id, &expected_id);
    assert_eq!(object.type_name, kanari_types::collection::CollectionModule::nft_cap_type());
    assert_eq!(object.owner, owner);
    assert_eq!(
        object.uid.as_ref().invariant("cap has a UID").address(),
        cap_uid,
        "the UID address is the object identity"
    );

    let access = cs.deterministic_access_set();
    assert!(
        access.writes.contains(&format!("object:{expected_id}:1").into_bytes()),
        "the cap is fenced under its versioned object key"
    );
}

#[test]
fn test_changeset_burn_deletes_coin_object() {
    let mut cs = ChangeSet::new();

    cs.add_deleted_object("0x2000".to_string());

    assert!(!cs.deleted_objects.is_empty(), "burn is represented by an object deletion");
}

#[test]
fn test_changeset_module_publish_uses_canonical_writes() {
    let mut cs = ChangeSet::new();
    cs.record_move_write(b"module:0x2:kanari".to_vec(), Some(vec![1, 2, 3]));

    let access = cs.deterministic_access_set();
    assert!(access.writes.contains(b"module:0x2:kanari".as_slice()));
    // No per-publisher fence: disjoint module writes by one publisher may
    // run in parallel; the canonical module key above is the exact conflict.
    assert!(!access.writes.contains(&crate::common::keys::owner_access_key("0x2")));
}

#[test]
fn effects_bucket_object_changes_and_preserve_input_refs() {
    let owner = AccountAddress::from_hex_literal(KanariAddress::STD_ADDRESS)
        .invariant("valid standard address");
    let mut cs = ChangeSet::new();
    cs.set_transaction_context(
        vec![
            ObjectInput {
                object_ref: ObjectRef::new("0x1", 7, "0xaaa".to_string()),
                owner: Some(ObjectOwnerKind::address_owner(&owner)),
                mutable: true,
            },
            ObjectInput {
                object_ref: ObjectRef::new("0x2", 3, "0xbbb".to_string()),
                owner: Some(ObjectOwnerKind::Shared { initial_shared_version: 1 }),
                mutable: false,
            },
            ObjectInput {
                object_ref: ObjectRef::new("0x3", 9, "0xccc".to_string()),
                owner: Some(ObjectOwnerKind::Immutable),
                mutable: false,
            },
        ],
        Some(GasPayment {
            payment_objects: vec![ObjectRef::new(
                "0x00000000000000000000000000000000000000000000000000000000000000ab",
                1,
                "0xddd".to_string(),
            )],
            owner: owner.to_hex_literal(),
            budget: 100,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
    );
    cs.set_explicit_object_changes(vec![
        ObjectChange {
            change_type: ObjectChangeKind::Created,
            object_ref: ObjectRef::new("0xc", 1, "0x1".to_string()),
            previous_object_ref: None,
            type_name: Some("0x2::test::Created".to_string()),
            owner: Some(ObjectOwnerKind::address_owner(&owner)),
            previous_owner: None,
            previous_version: None,
            amount: None,
        },
        ObjectChange {
            change_type: ObjectChangeKind::Transferred,
            object_ref: ObjectRef::new(
                "0x0000000000000000000000000000000000000000000000000000000000000074",
                2,
                "0x2".to_string(),
            ),
            previous_object_ref: Some(ObjectRef::new(
                "0x0000000000000000000000000000000000000000000000000000000000000074",
                1,
                "0xold".to_string(),
            )),
            type_name: Some("0x2::test::Transferred".to_string()),
            owner: Some(ObjectOwnerKind::address_owner(&owner)),
            previous_owner: Some(ObjectOwnerKind::Shared { initial_shared_version: 1 }),
            previous_version: Some(1),
            amount: None,
        },
    ]);

    let effects = cs.effects(None);
    assert_eq!(effects.input_objects.len(), 3);
    assert_eq!(effects.shared_inputs.len(), 1);
    assert_eq!(effects.immutable_inputs.len(), 1);
    assert_eq!(effects.gas_object_refs.len(), 1);
    assert_eq!(effects.created.len(), 1);
    assert_eq!(effects.transferred.len(), 1);
    assert!(
        effects
            .causal_edges
            .iter()
            .any(|edge| matches!(edge.relation, ObjectGraphEdgeKind::VersionSuccessor))
    );
    assert!(
        effects
            .causal_edges
            .iter()
            .any(|edge| matches!(edge.relation, ObjectGraphEdgeKind::GasCreate))
    );
    assert!(
        effects
            .causal_edges
            .iter()
            .any(|edge| matches!(edge.relation, ObjectGraphEdgeKind::OwnershipTransfer))
    );
    assert_eq!(
        effects.transferred[0]
            .previous_object_ref
            .as_ref()
            .invariant("previous ref should exist")
            .version,
        1
    );
}

#[test]
fn deterministic_access_sets_detect_read_write_but_allow_read_read() {
    let key = b"system:0x2::test::Shared".to_vec();
    let mut reader_a = ChangeSet::new();
    reader_a.record_resolver_reads([key.clone()]);
    let mut reader_b = ChangeSet::new();
    reader_b.record_resolver_reads([key.clone()]);
    let mut writer = ChangeSet::new();
    writer.record_move_write(key, Some(vec![1]));

    let reader_a = reader_a.deterministic_access_set();
    let reader_b = reader_b.deterministic_access_set();
    let writer = writer.deterministic_access_set();
    assert!(!reader_a.conflicts_with(&reader_b));
    assert!(reader_a.conflicts_with(&writer));
    assert!(writer.conflicts_with(&reader_b));
}

#[test]
fn merge_preserves_resolver_reads_for_conflict_validation() {
    let key = b"module:0x2:test".to_vec();
    let mut outer = ChangeSet::new();
    let mut inner = ChangeSet::new();
    inner.record_resolver_reads([key.clone()]);
    outer.merge(inner);

    assert!(outer.resolver_reads.contains(&key));
    assert!(outer.deterministic_access_set().reads.contains(&key));
}

#[test]
fn merge_and_merge_from_produce_identical_changesets() {
    let owner = AccountAddress::from_hex_literal(KanariAddress::STD_ADDRESS)
        .invariant("valid standard address");

    let mut left = ChangeSet::new();
    left.transfer(owner, owner, 7);
    left.gas_used = 11;

    let mut right = ChangeSet::new();
    right.transfer(owner, owner, 3);
    right.record_move_write(b"module:0x1:kanari".to_vec(), Some(vec![1]));
    right.add_event(Event {
        key: b"k".to_vec(),
        sequence_number: 1,
        type_tag: "0x2::e::E".to_string(),
        event_data: b"v".to_vec(),
    });
    right.add_deleted_object("0x9".to_string());
    right.record_move_write(b"system:0x2::t::S".to_vec(), Some(vec![1]));
    right.record_move_write(b"system:0x2::t::D".to_vec(), None);
    right.record_resolver_reads([b"module:0x2:t".to_vec()]);
    right.gas_used = 5;
    right.success = false;
    right.error_message = Some("boom".to_string());

    let mut by_move = left.clone();
    by_move.merge(right.clone());
    let mut by_ref = left;
    by_ref.merge_from(&right);

    assert_eq!(
        bcs::to_bytes(&by_move).invariant("serialize merge() result"),
        bcs::to_bytes(&by_ref).invariant("serialize merge_from() result")
    );
}

#[test]
fn merge_keeps_last_dynamic_field_op_per_identity() {
    let removal = || crate::changeset::DynamicFieldRemoval {
        parent_id: "0x1".to_string(),
        name_bytes: vec![7],
        name_type: "u64".to_string(),
        value_type: Some("u64".to_string()),
        value_bytes: Some(vec![1]),
        field_object_version: None,
    };
    let write = || crate::changeset::DynamicFieldWrite {
        parent_id: "0x1".to_string(),
        name_bytes: vec![7],
        name_type: "u64".to_string(),
        value_type: "u64".to_string(),
        value_bytes: vec![2],
        field_object_version: None,
    };

    // remove then add: the add is the final effect.
    let mut merged = ChangeSet::new();
    merged.removed_dynamic_fields.push(removal());
    let mut later = ChangeSet::new();
    later.added_dynamic_fields.push(write());
    merged.merge(later);
    assert!(merged.removed_dynamic_fields.is_empty());
    assert_eq!(merged.added_dynamic_fields.len(), 1);

    // add then remove: the remove is the final effect.
    let mut merged = ChangeSet::new();
    merged.added_dynamic_fields.push(write());
    let mut later = ChangeSet::new();
    later.removed_dynamic_fields.push(removal());
    merged.merge(later);
    assert!(merged.added_dynamic_fields.is_empty());
    assert_eq!(merged.removed_dynamic_fields.len(), 1);

    // unrelated fields are untouched.
    let mut merged = ChangeSet::new();
    merged.added_dynamic_fields.push(write());
    let mut later = ChangeSet::new();
    let mut other = removal();
    other.name_bytes = vec![8];
    later.removed_dynamic_fields.push(other);
    merged.merge(later);
    assert_eq!(merged.added_dynamic_fields.len(), 1);
    assert_eq!(merged.removed_dynamic_fields.len(), 1);
}

#[test]
fn merge_keeps_last_object_op_per_identity() {
    let id = "0x9".to_string();
    let created = |id: &str| {
        (
            id.to_string(),
            crate::changeset::CreatedObject {
                owner: AccountAddress::ZERO,
                owner_kind: ObjectOwnerKind::address_owner(&AccountAddress::ZERO),
                uid: None,
                id: None,
                type_name: "0x2::coin::Coin<0x2::gas_coin::GasCoin>".to_string(),
                data: vec![1],
                version: 1,
            },
        )
    };

    // create then delete: the delete is the final effect.
    let mut merged = ChangeSet::new();
    merged.created_objects.push(created(&id));
    let mut later = ChangeSet::new();
    later.add_deleted_object(id.clone());
    merged.merge(later);
    assert!(merged.created_objects.is_empty());
    assert_eq!(merged.deleted_objects, vec![ChangeSet::canonicalize_object_id(&id)]);

    // delete then create: the create is the final effect.
    let mut merged = ChangeSet::new();
    merged.add_deleted_object(id.clone());
    let mut later = ChangeSet::new();
    later.created_objects.push(created(&id));
    merged.merge(later);
    assert!(merged.deleted_objects.is_empty());
    assert_eq!(merged.created_objects.len(), 1);
}

#[test]
fn dynamic_field_write_conflicts_with_conservative_read_fence() {
    let reader = ChangeSet::new().deterministic_access_set();
    let mut writer = ChangeSet::new();
    writer.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
        parent_id: "0x1".to_string(),
        name_bytes: vec![7],
        name_type: "u8".to_string(),
        value_type: "u8".to_string(),
        value_bytes: vec![9],
        field_object_version: None,
    });

    assert!(reader.conflicts_with(&writer.deterministic_access_set()));
}

#[test]
fn traced_dynamic_field_reads_conflict_only_with_the_same_field() {
    let mut reader = ChangeSet::new();
    reader.dynamic_field_reads_traced = true;
    let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        "0x1",
        "vector<u8>",
        b"alpha",
    );
    // Traced dynamic-field readers record the store keys they probe.
    let read_key = crate::common::keys::object_latest_key(&field_id);
    reader.record_resolver_reads([read_key]);

    let mut unrelated_writer = ChangeSet::new();
    unrelated_writer.dynamic_field_reads_traced = true;
    unrelated_writer.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
        parent_id: "0x1".to_string(),
        name_bytes: b"beta".to_vec(),
        name_type: "vector<u8>".to_string(),
        value_type: "u8".to_string(),
        value_bytes: vec![9],
        field_object_version: None,
    });

    let mut same_field_writer = ChangeSet::new();
    same_field_writer.dynamic_field_reads_traced = true;
    same_field_writer.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
        parent_id: "0x1".to_string(),
        name_bytes: b"alpha".to_vec(),
        name_type: "vector<u8>".to_string(),
        value_type: "u8".to_string(),
        value_bytes: vec![9],
        field_object_version: None,
    });

    let disjoint = deterministic_access_sets([&reader, &unrelated_writer]);
    assert!(!disjoint[0].conflicts_with(&disjoint[1]));

    let overlapping = deterministic_access_sets([&reader, &same_field_writer]);
    assert!(overlapping[0].conflicts_with(&overlapping[1]));
}

#[test]
fn covered_deletion_skips_coarse_owner_fences() {
    let parent = AccountAddress::from_hex_literal("0x99").unwrap();
    let other_parent = AccountAddress::from_hex_literal("0x88").unwrap();
    let child_id = kanari_types::object::canonical_object_id("0xabcd").unwrap();
    let parent_key = crate::common::keys::object_owned_objects_key(&parent);

    let mut deleter = ChangeSet::new();
    deleter.add_deleted_object_ref(ObjectRef::new(child_id.clone(), 3, "digest".to_string()));
    deleter.record_deleted_object_index_key(&child_id, Some(parent_key.clone()));
    let deleter_set = deleter.deterministic_access_set();
    assert!(deleter_set.writes.contains(&parent_key));
    assert!(!deleter_set.writes.contains(&crate::changeset::object_owned_children_fence()));
    assert!(!deleter_set.writes.contains(b"owner_index".as_slice()));

    // A reader enumerating this parent's children conflicts with the delete;
    // a reader of an unrelated parent does not.
    let mut same_parent_reader = ChangeSet::new();
    same_parent_reader.record_resolver_reads([parent_key.clone()]);
    assert!(same_parent_reader.deterministic_access_set().conflicts_with(&deleter_set));

    let other_key = crate::common::keys::object_owned_objects_key(&other_parent);
    let mut other_reader = ChangeSet::new();
    other_reader.dynamic_field_reads_traced = true;
    other_reader.record_resolver_reads([other_key]);
    assert!(!other_reader.deterministic_access_set().conflicts_with(&deleter_set));

    // Without capture, the coarse fences are still emitted (fail-closed).
    let mut uncovered = ChangeSet::new();
    uncovered.add_deleted_object(child_id.clone());
    let uncovered_set = uncovered.deterministic_access_set();
    assert!(uncovered_set.writes.contains(&crate::changeset::object_owned_children_fence()));
    assert!(uncovered_set.writes.contains(b"owner_index".as_slice()));
}

#[test]
fn untraced_reader_still_conflicts_with_traced_writer_in_a_batch() {
    let reader = ChangeSet::new(); // untraced: blanket `df:*` reader
    let mut writer = ChangeSet::new();
    writer.dynamic_field_reads_traced = true;
    writer.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
        parent_id: "0x1".to_string(),
        name_bytes: b"alpha".to_vec(),
        name_type: "vector<u8>".to_string(),
        value_type: "u8".to_string(),
        value_bytes: vec![9],
        field_object_version: None,
    });

    let sets = deterministic_access_sets([&reader, &writer]);
    assert!(sets[0].conflicts_with(&sets[1]));
}

#[test]
fn df_trace_flag_is_execution_metadata_only() {
    let mut traced = ChangeSet::new();
    traced.dynamic_field_reads_traced = true;
    traced.record_resolver_reads([b"object:probe".to_vec()]);
    let mut plain = ChangeSet::new();
    plain.record_resolver_reads([b"object:probe".to_vec()]);

    let traced_bytes = bcs::to_bytes(&traced).invariant("serialize traced changeset");
    assert_eq!(
        traced_bytes,
        bcs::to_bytes(&plain).invariant("serialize plain changeset"),
        "the trace flag must not enter the BCS layout"
    );
    assert!(
        !bcs::from_bytes::<ChangeSet>(&traced_bytes)
            .invariant("deserialize traced changeset")
            .dynamic_field_reads_traced,
        "deserialized changesets must keep the conservative untraced fence"
    );
}

#[test]
fn object_backed_native_gas_debits_do_not_lock_entire_owner() {
    let owner = AccountAddress::from_hex_literal("0x42").unwrap();
    let mut left = ChangeSet::new();
    left.gas_payment = Some(GasPayment {
        payment_objects: vec![ObjectRef::new("0x100".to_string(), 1, "0xdigest".to_string())],
        owner: owner.to_hex_literal(),
        budget: 10,
        price: 1,
        coin_type: None,
        price_version: None,
    });
    left.gas_object_refs.push(ObjectRef::new("0x100".to_string(), 1, "0xdigest".to_string()));

    let mut right = ChangeSet::new();
    right.gas_payment = Some(GasPayment {
        payment_objects: vec![ObjectRef::new("0x101".to_string(), 1, "0xdigest".to_string())],
        owner: owner.to_hex_literal(),
        budget: 10,
        price: 1,
        coin_type: None,
        price_version: None,
    });
    right.gas_object_refs.push(ObjectRef::new("0x101".to_string(), 1, "0xdigest".to_string()));

    let left_access = left.deterministic_access_set();
    let right_access = right.deterministic_access_set();
    assert!(
        !left_access
            .writes
            .contains(&crate::common::keys::owner_access_key(&owner.to_hex_literal()))
    );
    assert!(!left_access.conflicts_with(&right_access));
}

#[test]
fn same_publisher_different_module_writes_do_not_conflict() {
    let mut left = ChangeSet::new();
    left.record_move_write(b"module:0x42:m1".to_vec(), Some(vec![1]));
    let mut right = ChangeSet::new();
    right.record_move_write(b"module:0x42:m2".to_vec(), Some(vec![2]));

    // Disjoint module keys (and disjoint Package objects in real publishes):
    // no per-publisher fence serializes them.
    assert!(!left.deterministic_access_set().conflicts_with(&right.deterministic_access_set()));

    // The same module from the same publisher still conflicts on its key.
    let mut same_module = ChangeSet::new();
    same_module.record_move_write(b"module:0x42:m1".to_vec(), Some(vec![3]));
    assert!(
        left.deterministic_access_set().conflicts_with(&same_module.deterministic_access_set())
    );
}

#[test]
fn access_conflict_detection_matches_reference_model_for_generated_sets() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        seed
    };

    for _ in 0..512 {
        let mut left = StateAccessSet::default();
        let mut right = StateAccessSet::default();
        for key_index in 0..16u8 {
            let key = vec![key_index];
            let mask = next();
            if mask & 1 != 0 {
                left.reads.insert(key.clone());
            }
            if mask & 2 != 0 {
                left.writes.insert(key.clone());
            }
            if mask & 4 != 0 {
                right.reads.insert(key.clone());
            }
            if mask & 8 != 0 {
                right.writes.insert(key);
            }
        }

        let expected =
            left.writes.iter().any(|key| right.reads.contains(key) || right.writes.contains(key))
                || right.writes.iter().any(|key| left.reads.contains(key));
        assert_eq!(left.conflicts_with(&right), expected);
        assert_eq!(left.conflicts_with(&right), right.conflicts_with(&left));
    }
}

#[test]
fn generated_conflict_harness_covers_fence_keys_and_is_symmetric() {
    let mut seed = 0xD1FF_u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        seed
    };
    let fence = crate::changeset::untraced_dynamic_field_fence();
    for _ in 0..1024 {
        let mut left = StateAccessSet::default();
        let mut right = StateAccessSet::default();
        for key_index in 0..24u8 {
            let key = if key_index == 23 {
                fence.clone()
            } else {
                format!("object:0x{:02x}:{}", key_index, (next() % 3) + 1).into_bytes()
            };
            let mask = next();
            if mask & 1 != 0 {
                left.reads.insert(key.clone());
            }
            if mask & 2 != 0 {
                left.writes.insert(key.clone());
            }
            if mask & 4 != 0 {
                right.reads.insert(key.clone());
            }
            if mask & 8 != 0 {
                right.writes.insert(key.clone());
            }
        }
        let expected =
            left.writes.iter().any(|k| right.reads.contains(k) || right.writes.contains(k))
                || right.writes.iter().any(|k| left.reads.contains(k));
        assert_eq!(left.conflicts_with(&right), expected);
        assert_eq!(right.conflicts_with(&left), expected);
        // Differential safety property: no conflict means disjoint write/read overlap.
        if !left.conflicts_with(&right) {
            assert!(left.writes.is_disjoint(&right.reads));
            assert!(left.writes.is_disjoint(&right.writes));
            assert!(right.writes.is_disjoint(&left.reads));
        }
    }
}

#[test]
fn failed_effects_use_canonical_failed_status() {
    let mut changeset = ChangeSet::new();
    changeset.mark_failed("expected test failure".to_string());

    let effects = changeset.effects(None);
    assert_eq!(effects.status, "failed");
    assert_eq!(effects.error_message.as_deref(), Some("expected test failure"));
}

#[test]
fn effects_causal_edges_have_no_duplicates_for_shared_mutations() {
    let owner = AccountAddress::from_hex_literal("0x1").unwrap();
    let shared_a = ObjectRef::new(
        "0x00000000000000000000000000000000000000000000000000000000000000a1",
        1,
        "0xaaa1".to_string(),
    );
    let shared_b = ObjectRef::new(
        "0x00000000000000000000000000000000000000000000000000000000000000b2",
        1,
        "0xbbb1".to_string(),
    );
    let gas = ObjectRef::new(
        "0x00000000000000000000000000000000000000000000000000000000000000c3",
        1,
        "0xccc1".to_string(),
    );

    let mut cs = ChangeSet::new();
    cs.set_transaction_context(
        vec![
            ObjectInput {
                object_ref: shared_a.clone(),
                owner: Some(ObjectOwnerKind::Shared { initial_shared_version: 1 }),
                mutable: true,
            },
            ObjectInput {
                object_ref: shared_b.clone(),
                owner: Some(ObjectOwnerKind::Shared { initial_shared_version: 1 }),
                mutable: true,
            },
        ],
        Some(GasPayment {
            payment_objects: vec![gas.clone()],
            owner: "0x1".to_string(),
            budget: 100,
            price: 1,
            coin_type: None,
            price_version: None,
        }),
    );

    cs.created_objects.push((
        "0x00000000000000000000000000000000000000000000000000000000000000d4".to_string(),
        CreatedObject {
            owner,
            owner_kind: ObjectOwnerKind::AddressOwner("0x1".to_string()),
            uid: None,
            id: None,
            type_name: "0x2::coin::Coin<0x2::kanari::KANARI>".to_string(),
            data: vec![0u8; 40],
            version: 1,
        },
    ));
    cs.created_objects.push((
        "0x00000000000000000000000000000000000000000000000000000000000000a1".to_string(),
        CreatedObject {
            owner,
            owner_kind: ObjectOwnerKind::Shared { initial_shared_version: 1 },
            uid: None,
            id: None,
            type_name: "0x2::escrow::EscrowDeal<0x2::james::JAMES>".to_string(),
            data: vec![1u8; 8],
            version: 2,
        },
    ));
    cs.created_objects.push((
        "0x00000000000000000000000000000000000000000000000000000000000000b2".to_string(),
        CreatedObject {
            owner,
            owner_kind: ObjectOwnerKind::Shared { initial_shared_version: 1 },
            uid: None,
            id: None,
            type_name: "0x2::escrow::EscrowProof".to_string(),
            data: vec![2u8; 8],
            version: 2,
        },
    ));
    cs.previous_object_refs.insert(
        "0x00000000000000000000000000000000000000000000000000000000000000a1".to_string(),
        shared_a.clone(),
    );
    cs.previous_object_refs.insert(
        "0x00000000000000000000000000000000000000000000000000000000000000b2".to_string(),
        shared_b.clone(),
    );

    let effects = cs.effects(Some(GasPayment {
        payment_objects: vec![gas.clone()],
        owner: "0x1".to_string(),
        budget: 100,
        price: 1,
        coin_type: None,
        price_version: None,
    }));

    let mut seen = std::collections::HashSet::new();
    for edge in &effects.causal_edges {
        let key = format!(
            "{:?}|{}:{}:{}|{}:{}:{}",
            edge.relation,
            edge.source_object_ref.object_id,
            edge.source_object_ref.version,
            edge.source_object_ref.digest,
            edge.target_object_ref.object_id,
            edge.target_object_ref.version,
            edge.target_object_ref.digest,
        );
        assert!(seen.insert(key.clone()), "duplicate causal edge: {key}");
    }
    assert!(!effects.causal_edges.is_empty());
}

#[test]
fn dynamic_field_access_uses_versioned_keys_when_version_known() {
    let parent_id =
        "0x0000000000000000000000000000000000000000000000000000000000000002".to_string();
    let name_type = "0x2::dynamic_field::Field<u64,u64>".to_string();
    let name_bytes = vec![7u8];
    let mut cs = ChangeSet { dynamic_field_reads_traced: true, ..Default::default() };
    cs.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
        parent_id: parent_id.clone(),
        name_bytes: name_bytes.clone(),
        name_type: name_type.clone(),
        value_type: Some("u64".to_string()),
        value_bytes: Some(vec![1]),
        field_object_version: Some(9),
    });

    let access = cs.deterministic_access_set();
    let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &parent_id,
        &name_type,
        &name_bytes,
    );
    assert!(access.writes.contains(&crate::common::keys::object_latest_key(&field_id)));
    assert!(
        access.writes.contains(ChangeSet::object_access_key_versioned(&field_id, 9).as_bytes())
    );
    assert!(access.writes.contains(&crate::common::keys::object_versioned_key(&field_id, 9)));
    assert!(!access.writes.contains(crate::common::keys::DYNAMIC_FIELD_MISSING_VERSION_FENCE));
}

#[test]
fn object_access_keys_are_versioned_never_bare_id() {
    let mut cs = ChangeSet { dynamic_field_reads_traced: true, ..Default::default() };
    cs.input_objects.push(kanari_types::transaction::ObjectInput {
        object_ref: ObjectRef::new(
            "0x0000000000000000000000000000000000000000000000000000000000000002".to_string(),
            7,
            "d".to_string(),
        ),
        owner: None,
        mutable: true,
    });
    cs.shared_inputs.push(ObjectRef::new(
        "0x0000000000000000000000000000000000000000000000000000000000000003".to_string(),
        1,
        "s".to_string(),
    ));
    cs.immutable_inputs.push(ObjectRef::new(
        "0x0000000000000000000000000000000000000000000000000000000000000006".to_string(),
        3,
        "i".to_string(),
    ));
    cs.gas_object_refs.push(ObjectRef::new(
        "0x0000000000000000000000000000000000000000000000000000000000000004".to_string(),
        2,
        "g".to_string(),
    ));
    cs.gas_payment = Some(kanari_types::transaction::GasPayment {
        payment_objects: vec![ObjectRef::new(
            "0x0000000000000000000000000000000000000000000000000000000000000005".to_string(),
            4,
            "p".to_string(),
        )],
        owner: "0x1".to_string(),
        budget: 1,
        price: 1,
        coin_type: None,
        price_version: None,
    });

    let access = cs.deterministic_access_set();
    for key in access.reads.iter().chain(access.writes.iter()) {
        let Ok(text) = std::str::from_utf8(key) else { continue };
        if let Some(rest) = text.strip_prefix("object:") {
            let parts: Vec<&str> = rest.rsplitn(2, ':').collect();
            assert_eq!(parts.len(), 2, "object access key must be versioned: {text}");
            assert!(!parts[0].is_empty(), "version missing in {text}");
            assert!(parts[0].chars().all(|c| c.is_ascii_digit()), "non-numeric version in {text}");
            assert!(!parts[1].is_empty(), "object id missing in {text}");
        }
    }
}

#[test]
fn dynamic_field_access_falls_back_to_coarse_fence_when_version_unresolvable() {
    let parent_id =
        "0x0000000000000000000000000000000000000000000000000000000000000002".to_string();
    let mut cs = ChangeSet { dynamic_field_reads_traced: true, ..Default::default() };
    cs.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
        parent_id: parent_id.clone(),
        name_bytes: vec![7u8],
        name_type: "0x2::dynamic_field::Field<u64,u64>".to_string(),
        value_type: Some("u64".to_string()),
        value_bytes: Some(vec![1]),
        field_object_version: None,
    });

    let access = cs.deterministic_access_set();
    assert!(access.writes.contains(crate::common::keys::DYNAMIC_FIELD_MISSING_VERSION_FENCE));
}

#[test]
fn generated_access_manifests_never_emit_bare_object_keys() {
    let mut seed = 0xA11CE_u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        seed
    };
    for _ in 0..128 {
        let mut cs = ChangeSet::default();
        let id = format!("0x{:064x}", next() & 0xfff);
        let version = (next() % 8) + 1;
        match next() % 4 {
            0 => cs.input_objects.push(kanari_types::transaction::ObjectInput {
                object_ref: ObjectRef::new(id, version, "d".to_string()),
                owner: None,
                mutable: true,
            }),
            1 => cs.shared_inputs.push(ObjectRef::new(id, version, "d".to_string())),
            2 => cs.immutable_inputs.push(ObjectRef::new(id, version, "d".to_string())),
            _ => cs.gas_object_refs.push(ObjectRef::new(id, version, "d".to_string())),
        }
        let field_parent =
            "0x0000000000000000000000000000000000000000000000000000000000000002".to_string();
        let name_bytes = vec![(next() & 0xff) as u8];
        let name_type = "0x2::dynamic_field::Field<u64,u64>".to_string();
        let field_version = if next() % 2 == 0 { Some((next() % 4) + 1) } else { None };
        cs.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
            parent_id: field_parent.clone(),
            name_bytes: name_bytes.clone(),
            name_type: name_type.clone(),
            value_type: Some("u64".to_string()),
            value_bytes: Some(vec![1]),
            field_object_version: field_version,
        });

        let access = cs.deterministic_access_set();
        let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
            &field_parent,
            &name_type,
            &name_bytes,
        );
        let has_fence =
            access.writes.contains(crate::common::keys::DYNAMIC_FIELD_MISSING_VERSION_FENCE);
        match field_version {
            Some(v) => {
                assert!(
                    access
                        .writes
                        .contains(ChangeSet::object_access_key_versioned(&field_id, v).as_bytes())
                );
                assert!(!has_fence);
            }
            None => assert!(has_fence),
        }
        for key in access.reads.iter().chain(access.writes.iter()) {
            let Ok(text) = std::str::from_utf8(key) else { continue };
            if let Some(rest) = text.strip_prefix("object:") {
                let mut parts = rest.rsplitn(2, ':');
                let ver = parts.next().unwrap_or("");
                let oid = parts.next().unwrap_or("");
                assert!(
                    !oid.is_empty() && ver.chars().all(|c| c.is_ascii_digit()) && !ver.is_empty(),
                    "bare/malformed object key: {text}"
                );
            }
        }
    }
}
