use super::*;
use crate::common::keys::owned_objects_key;
use crate::state::StateManager;
use crate::storage::object_storage::StoredObject;
use crate::test_support::{created_coin, stored_coin, test_addr, test_object_id};
use kanari_types::coin::CoinModule;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::transaction::{
    GasPayment, ObjectChange, ObjectChangeKind, ObjectInput, ObjectOwnerKind, ObjectRef,
};
use move_core_types::account_address::AccountAddress;
use std::collections::BTreeSet;

#[allow(clippy::too_many_arguments)]
fn make_changeset(
    sender: AccountAddress,
    source_id: &str,
    gas_id: &str,
    recipient_id: &str,
    fee_id: &str,
    _source_before: u64,
    source_after: u64,
    recipient_amount: u64,
    _gas_before: u64,
    fee_amount: u64,
    source_version: u64,
    gas_version: u64,
) -> ChangeSet {
    let dao = AccountAddress::from_hex_literal(KanariAddress::DAO_ADDRESS).unwrap();
    let source_created = created_coin(source_id, sender, source_after, source_version + 1);
    let recipient_created =
        created_coin(recipient_id, sender, recipient_amount, NEW_OBJECT_VERSION_PLACEHOLDER);
    let fee_created = created_coin(fee_id, dao, fee_amount, NEW_OBJECT_VERSION_PLACEHOLDER);

    let recipient_ref = ObjectRef::new(
        recipient_id.to_string(),
        INITIAL_OBJECT_VERSION,
        recipient_created.digest(recipient_id),
    );
    let fee_ref =
        ObjectRef::new(fee_id.to_string(), INITIAL_OBJECT_VERSION, fee_created.digest(fee_id));

    let mk_change = |object_ref: ObjectRef, owner: AccountAddress| ObjectChange {
        change_type: ObjectChangeKind::Created,
        object_ref,
        previous_object_ref: None,
        type_name: Some(CoinModule::coin_type(GAS_COIN)),
        owner: Some(ObjectOwnerKind::address_owner(&owner)),
        previous_owner: None,
        previous_version: None,
        amount: None,
    };
    ChangeSet {
        success: true,
        gas_fee_coins: vec![fee_id.to_string()],
        input_objects: vec![ObjectInput {
            object_ref: ObjectRef::new(
                source_id.to_string(),
                source_version,
                "digest-source".to_string(),
            ),
            owner: Some(ObjectOwnerKind::address_owner(&sender)),
            mutable: true,
        }],
        gas_payment: Some(GasPayment {
            payment_objects: vec![ObjectRef::new(
                gas_id.to_string(),
                gas_version,
                "digest-gas".to_string(),
            )],
            owner: sender.to_hex_literal(),
            budget: fee_amount,
            price: 1,
            coin_type: Some(GAS_COIN.to_string()),
            price_version: None,
        }),
        gas_object_refs: vec![ObjectRef::new(
            gas_id.to_string(),
            gas_version,
            "digest-gas".to_string(),
        )],
        created_objects: vec![
            (source_id.to_string(), source_created.clone()),
            (recipient_id.to_string(), recipient_created.clone()),
            (fee_id.to_string(), fee_created.clone()),
        ],
        explicit_object_changes: vec![
            mk_change(source_created.object_ref(source_id), sender),
            mk_change(recipient_ref, sender),
            mk_change(fee_ref, dao),
        ],
        ..Default::default()
    }
}

fn read_index_list(sm: &StateManager, key: &[u8]) -> Vec<String> {
    sm.load_index_list(key).unwrap_or_default()
}

#[test]
fn pay_split_batch_fast_path_dedupes_many_duplicate_owners() {
    let mut sm = StateManager::new_in_memory();
    let sender = test_addr(0xAA);
    let dao = AccountAddress::from_hex_literal(KanariAddress::DAO_ADDRESS).unwrap();

    let mut changesets = Vec::new();
    let mut expected_fee_ids = Vec::new();
    for i in 0..40u8 {
        let source_id = test_object_id(0x10 + i);
        let gas_id = test_object_id(0x50 + i);
        let recipient_id = test_object_id(0x90 + i);
        let fee_id = test_object_id(0xD0 + i);
        let source = stored_coin(&source_id, sender, 1_000, 1);
        let gas = stored_coin(&gas_id, sender, 500, 1);
        sm.store
            .save(&crate::common::keys::object_versioned_key(&source_id, source.version), &source)
            .unwrap();
        sm.store
            .save(&crate::common::keys::object_latest_key(&source_id), &source.version)
            .unwrap();
        sm.store
            .save(&crate::common::keys::object_versioned_key(&gas_id, gas.version), &gas)
            .unwrap();
        sm.store.save(&crate::common::keys::object_latest_key(&gas_id), &gas.version).unwrap();
        let owner_kind = ObjectOwnerKind::address_owner(&sender);
        sm.add_owned_object_index(sender, &owner_kind, &source_id).unwrap();
        sm.add_owned_object_index(sender, &owner_kind, &gas_id).unwrap();

        changesets.push(make_changeset(
            sender,
            &source_id,
            &gas_id,
            &recipient_id,
            &fee_id,
            1_000,
            900,
            100,
            500,
            10,
            1,
            1,
        ));
        expected_fee_ids.push(fee_id);
    }

    let applied = sm
        .try_apply_owned_pay_split_batch_without_supply_validation(&changesets)
        .expect("batch apply should not error");
    assert!(applied, "synthetic pay-split batch should take fast path");

    let sender_key = owned_objects_key(&sender);
    let sender_owned = read_index_list(&sm, &sender_key);
    let sender_set: BTreeSet<_> = sender_owned.iter().cloned().collect();
    assert_eq!(
        sender_set.len(),
        sender_owned.len(),
        "sender owner index must not contain duplicates"
    );
    for i in 0..40u8 {
        assert!(sender_set.contains(&test_object_id(0x10 + i)), "source id missing");
        assert!(sender_set.contains(&test_object_id(0x50 + i)), "gas id missing");
        assert!(sender_set.contains(&test_object_id(0x90 + i)), "recipient id missing");
    }

    let dao_key = owned_objects_key(&dao);
    let dao_owned = read_index_list(&sm, &dao_key);
    let dao_set: BTreeSet<_> = dao_owned.iter().cloned().collect();
    assert_eq!(dao_set.len(), dao_owned.len(), "DAO owner index must not contain duplicates");
    for id in &expected_fee_ids {
        assert!(dao_set.contains(id), "fee object missing from DAO owner index: {id}");
    }

    let object_index = read_index_list(&sm, b"object_index");
    let object_set: BTreeSet<_> = object_index.iter().cloned().collect();
    assert_eq!(object_set.len(), object_index.len(), "object index must not contain duplicates");

    let read_obj = |sm: &StateManager, id: &str| -> StoredObject {
        sm.read_stored_object(id).unwrap().expect("sample object must exist")
    };
    let sample_source = read_obj(&sm, &test_object_id(0x10));
    let sample_gas = read_obj(&sm, &test_object_id(0x50));
    let sample_recipient = read_obj(&sm, &test_object_id(0x90));
    let sample_fee = read_obj(&sm, &test_object_id(0xD0));
    assert_eq!(u64::from_le_bytes(sample_source.data[MOVE_UID_BYTES..].try_into().unwrap()), 900);
    assert_eq!(u64::from_le_bytes(sample_gas.data[MOVE_UID_BYTES..].try_into().unwrap()), 490);
    assert_eq!(
        u64::from_le_bytes(sample_recipient.data[MOVE_UID_BYTES..].try_into().unwrap()),
        100
    );
    assert_eq!(u64::from_le_bytes(sample_fee.data[MOVE_UID_BYTES..].try_into().unwrap()), 10);
}

#[test]
fn pay_split_fast_path_rejects_tampered_batch_without_partial_writes() {
    // Regression: the caller falls back to the generic apply when the
    // fast path returns Ok(false). If validation of a later entry
    // failed after earlier entries were already written to the
    // overlay, the fallback would double-apply the prefix (inflated
    // versions, second gas debit). Validation must complete before
    // any write, so a rejected batch leaves the state untouched.
    let mut sm = StateManager::new_in_memory();
    let sender = test_addr(0xBB);

    let setup_coin = |sm: &mut StateManager, id: &str, balance: u64| {
        let coin = stored_coin(id, sender, balance, 1);
        sm.store.save(&crate::common::keys::object_versioned_key(id, coin.version), &coin).unwrap();
        sm.store.save(&crate::common::keys::object_latest_key(id), &coin.version).unwrap();
        let owner_kind = ObjectOwnerKind::address_owner(&sender);
        sm.add_owned_object_index(sender, &owner_kind, id).unwrap();
    };
    setup_coin(&mut sm, &test_object_id(0x21), 1_000);
    setup_coin(&mut sm, &test_object_id(0x51), 500);
    setup_coin(&mut sm, &test_object_id(0x22), 1_000);
    setup_coin(&mut sm, &test_object_id(0x52), 500);

    let valid = make_changeset(
        sender,
        &test_object_id(0x21),
        &test_object_id(0x51),
        &test_object_id(0x91),
        &test_object_id(0xD1),
        1_000,
        900,
        100,
        500,
        10,
        1,
        1,
    );
    // Second changeset breaks pay-split conservation (recipient gets
    // 999 while the source only decreases by 100), so preparation
    // rejects it.
    let tampered = make_changeset(
        sender,
        &test_object_id(0x22),
        &test_object_id(0x52),
        &test_object_id(0x92),
        &test_object_id(0xD2),
        1_000,
        900,
        999,
        500,
        10,
        1,
        1,
    );

    let applied = sm
        .try_apply_owned_pay_split_batch_without_supply_validation(&[valid, tampered])
        .expect("batch apply should not error");
    assert!(!applied, "tampered batch must fall back to the generic apply");

    // No partial writes: the valid first changeset must not be in the
    // overlay, and both source coins keep their original balances.
    for id in [
        test_object_id(0x21),
        test_object_id(0x51),
        test_object_id(0x91),
        test_object_id(0xD1),
        test_object_id(0x22),
        test_object_id(0x52),
        test_object_id(0x92),
        test_object_id(0xD2),
    ] {
        assert!(
            !sm.overlay.contains_key(&crate::common::keys::object_latest_key(&id)),
            "rejected batch must not write object {id} to the overlay"
        );
    }
    let source = sm.load_stored_object_by_any_id(&test_object_id(0x21)).unwrap().unwrap().1;
    assert_eq!(
        u64::from_le_bytes(source.data[MOVE_UID_BYTES..].try_into().unwrap()),
        1_000,
        "first source coin balance must be untouched"
    );
    assert_eq!(source.version, 1, "first source coin version must be untouched");
}

#[test]
fn native_burn_fast_path_keeps_cached_issued_supply_consistent() {
    // Regression: the burn fast path decremented the cached visible
    // supply but not the cached issued supply, so the next
    // validate_no_lost_tokens_cached at the checkpoint boundary
    // reported lost tokens and stalled owned-fastpath production.
    let mut sm = StateManager::new_in_memory();
    let sender = test_addr(0xAB);
    let coin_id = test_object_id(0x33);

    let coin = stored_coin(&coin_id, sender, 1_000, 1);
    sm.store
        .save(&crate::common::keys::object_versioned_key(&coin_id, coin.version), &coin)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&coin_id), &coin.version).unwrap();
    sm.add_to_index_list(b"object_index", coin_id.clone()).unwrap();
    let owner_kind = ObjectOwnerKind::address_owner(&sender);
    sm.add_owned_object_index(sender, &owner_kind, &coin_id).unwrap();
    let issued_before = sm.issued_supply_for_token(GAS_COIN).unwrap();
    sm.save_native_total_supply(issued_before + 1_000).unwrap();
    // Prime the validated-cache that the fast path carries forward.
    sm.validate_no_lost_tokens_and_cache().unwrap();

    let burned = created_coin(&coin_id, sender, 900, 2);
    let changeset = ChangeSet {
        success: true,
        gas_payment: Some(GasPayment {
            payment_objects: vec![ObjectRef::new(coin_id.clone(), 1, "digest".to_string())],
            owner: sender.to_hex_literal(),
            budget: 0,
            price: 1,
            coin_type: Some(GAS_COIN.to_string()),
            price_version: None,
        }),
        gas_object_refs: vec![ObjectRef::new(coin_id.clone(), 1, "digest".to_string())],
        created_objects: vec![(coin_id.clone(), burned)],
        ..Default::default()
    };

    let applied = sm
        .try_apply_owned_native_burn_batch_without_supply_validation(&[changeset])
        .expect("burn batch apply should not error");
    assert!(applied, "synthetic burn batch should take the fast path");

    // Cached validation must still pass and issued supply must have
    // dropped by the burned amount, in cache and in the cap object.
    sm.validate_no_lost_tokens_cached().expect("cached supply must stay consistent");
    assert_eq!(sm.issued_supply_for_token(GAS_COIN).unwrap(), issued_before + 900);

    // The stored coin must carry exactly the post-state version (existing + 1)
    // that effects report - the fast path previously wrote existing + 2.
    let stored = sm.load_stored_object_by_any_id(&coin_id).unwrap().expect("coin exists").1;
    assert_eq!(stored.version, 2, "fast path must not skip a version");
}

#[test]
fn settled_gas_coin_is_not_debited_after_native_burn() {
    // The native burn path can consume the whole gas coin (burn + fee): apply
    // must skip the gas debit instead of aborting the checkpoint.
    let mut sm = StateManager::new_in_memory();
    let sender = test_addr(0xAC);
    let gas_id = test_object_id(0x44);
    let fee_id = test_object_id(0x45);
    let coin = stored_coin(&gas_id, sender, 1_000, 1);
    sm.store
        .save(&crate::common::keys::object_versioned_key(&gas_id, coin.version), &coin)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&gas_id), &coin.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, gas_id.clone()).unwrap();

    let mut changeset = ChangeSet {
        gas_object_refs: vec![ObjectRef::new(gas_id.clone(), 1, "digest".to_string())],
        ..Default::default()
    };
    changeset.deleted_objects.push(gas_id.clone());
    changeset.settled_gas_objects.insert(gas_id.clone());
    changeset.gas_fee_coins.push(fee_id.clone());
    changeset
        .created_objects
        .push((fee_id.clone(), created_coin(&fee_id, test_addr(0xDA), 1_000, 1)));

    sm.apply_changeset_without_supply_validation(&changeset)
        .expect("a fully consumed gas coin must not be debited again");
    assert!(sm.load_stored_object_by_any_id(&gas_id).unwrap().is_none());
    assert!(sm.load_stored_object_by_any_id(&fee_id).unwrap().is_some());
}

#[test]
fn native_burn_fast_path_validates_cache_before_mutating_state() {
    // Regression: the fast path lowered the TreasuryCap before adjusting the
    // cached inventory, so a stale cache left the cap mutated on error and the
    // caller's retry burned the same amount twice.
    let mut sm = StateManager::new_in_memory();
    let sender = test_addr(0xAC);
    let coin_id = test_object_id(0x34);

    let coin = stored_coin(&coin_id, sender, 1_000, 1);
    sm.store
        .save(&crate::common::keys::object_versioned_key(&coin_id, coin.version), &coin)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&coin_id), &coin.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, coin_id.clone()).unwrap();
    let owner_kind = ObjectOwnerKind::address_owner(&sender);
    sm.add_owned_object_index(sender, &owner_kind, &coin_id).unwrap();
    let issued_before = sm.issued_supply_for_token(GAS_COIN).unwrap();
    sm.save_native_total_supply(issued_before + 1_000).unwrap();
    // A cache that is missing the GAS_COIN entries (stale/corrupt).
    sm.set_object_supply_inventory_cache(crate::state::ObjectSupplyInventory::default());

    let burned = created_coin(&coin_id, sender, 900, 2);
    let changeset = ChangeSet {
        success: true,
        gas_payment: Some(GasPayment {
            payment_objects: vec![ObjectRef::new(coin_id.clone(), 1, "digest".to_string())],
            owner: sender.to_hex_literal(),
            budget: 0,
            price: 1,
            coin_type: Some(GAS_COIN.to_string()),
            price_version: None,
        }),
        gas_object_refs: vec![ObjectRef::new(coin_id.clone(), 1, "digest".to_string())],
        created_objects: vec![(coin_id.clone(), burned)],
        ..Default::default()
    };

    let err = sm
        .try_apply_owned_native_burn_batch_without_supply_validation(&[changeset])
        .expect_err("inconsistent cache must fail closed");
    assert!(format!("{err:#}").contains("cached"), "{err:#}");
    // The cap must not have been lowered by a partially applied batch.
    assert_eq!(sm.issued_supply_for_token(GAS_COIN).unwrap(), issued_before + 1_000);
}

#[test]
fn dof_remove_deletes_materialized_child_object() {
    let mut sm = StateManager::new_in_memory();
    let parent_addr = test_addr(0xAA);
    let parent_id = crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();
    let parent_obj = stored_coin(&parent_id, parent_addr, 1_000, 1);
    sm.store
        .save(
            &crate::common::keys::object_versioned_key(&parent_id, parent_obj.version),
            &parent_obj,
        )
        .unwrap();
    sm.store
        .save(&crate::common::keys::object_latest_key(&parent_id), &parent_obj.version)
        .unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let name_type = "0x2::dynamic_object_field::Wrapper<u64>".to_string();
    let name_bytes = bcs::to_bytes(&7u64).unwrap();
    let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &parent_id,
        &name_type,
        &name_bytes,
    );
    let field_addr = AccountAddress::from_hex_literal(&field_id).unwrap();

    let child_addr = test_addr(0xCC);
    let child_id = crate::common::ids::canonical_object_id(&child_addr.to_hex_literal()).unwrap();
    let mut value_bytes = child_addr.as_ref().to_vec();
    value_bytes.extend_from_slice(&bcs::to_bytes(&99u64).unwrap());

    let mut field_data = field_addr.as_ref().to_vec();
    field_data.extend_from_slice(&name_bytes);
    field_data.extend_from_slice(&value_bytes);
    let field_type = kanari_system_natives::dynamic_field::dynamic_field_type_name(
        &name_type,
        "0x2::coin::Coin<u64>",
    );

    let field_obj = StoredObject {
        id: field_id.clone(),
        owner: AccountAddress::from_hex_literal(&parent_id).unwrap(),
        owner_kind: ObjectOwnerKind::object_owner(parent_id.clone()),
        type_name: field_type,
        data: field_data,
        version: 1,
    };
    let child_obj = StoredObject {
        id: child_id.clone(),
        owner: field_addr,
        owner_kind: ObjectOwnerKind::object_owner(field_id.clone()),
        type_name: "0x2::coin::Coin<u64>".to_string(),
        data: value_bytes.clone(),
        version: 1,
    };

    sm.store
        .save(&crate::common::keys::object_versioned_key(&field_id, field_obj.version), &field_obj)
        .unwrap();

    sm.store.save(&crate::common::keys::object_latest_key(&field_id), &field_obj.version).unwrap();
    sm.store
        .save(&crate::common::keys::object_versioned_key(&child_id, child_obj.version), &child_obj)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&child_id), &child_obj.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, field_id.clone()).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, child_id.clone()).unwrap();
    sm.add_to_index_list(&object_owned_objects_key(&parent_addr), field_id.clone()).unwrap();
    sm.add_to_index_list(&object_owned_objects_key(&field_addr), child_id.clone()).unwrap();

    let mut changeset = ChangeSet::default();
    changeset.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
        parent_id: parent_id.clone(),
        name_bytes,
        name_type,
        value_type: Some("0x2::coin::Coin<u64>".to_string()),
        value_bytes: Some(value_bytes),
        field_object_version: None,
    });

    sm.apply_changeset_without_supply_validation(&changeset).unwrap();

    assert!(
        sm.load_stored_object_by_any_id(&field_id).unwrap().is_none(),
        "field object must be deleted"
    );
    assert!(
        sm.load_stored_object_by_any_id(&child_id).unwrap().is_none(),
        "DOF child object must be deleted"
    );
}

#[test]
fn package_upgrade_can_mutate_immutable_package_object() {
    let mut sm = StateManager::new_in_memory();
    let owner = test_addr(0x45);
    let obj_id = test_object_id(0xB5);
    let package_type = kanari_types::package::PackageModule::type_tag();
    let package_addr = AccountAddress::from_hex_literal(&obj_id).unwrap();
    let package_data = bcs::to_bytes(&kanari_types::package::Package::new(
        package_addr,
        owner,
        std::collections::BTreeSet::from(["test_module".to_string()]),
    ))
    .unwrap();
    let mut package = stored_coin(&obj_id, owner, 0, 1);
    package.owner_kind = ObjectOwnerKind::Immutable;
    package.type_name = package_type.clone();
    package.data = package_data.clone();
    sm.store
        .save(&crate::common::keys::object_versioned_key(&obj_id, package.version), &package)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&obj_id), &package.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, obj_id.clone()).unwrap();

    let mut created = created_coin(&obj_id, owner, 0, 2);
    created.owner_kind = ObjectOwnerKind::Immutable;
    created.type_name = package_type;
    created.data = package_data;
    let mut changeset = ChangeSet::default();
    changeset.created_objects.push((obj_id.clone(), created));

    sm.apply_changeset_without_supply_validation(&changeset)
        .expect("package upgrade must be allowed to version the package object");
    let stored =
        sm.load_stored_object_by_any_id(&obj_id).unwrap().expect("package object exists").1;
    assert_eq!(stored.version, 2);
}

#[test]
fn object_cannot_be_owned_by_itself() {
    let mut sm = StateManager::new_in_memory();
    let obj_id = test_object_id(0xD1);
    let owner = test_addr(0x40);
    let mut created = created_coin(&obj_id, owner, 10, 1);
    created.owner = AccountAddress::from_hex_literal(&obj_id).unwrap();
    created.owner_kind = ObjectOwnerKind::object_owner(obj_id.clone());

    let mut changeset = ChangeSet::default();
    changeset.created_objects.push((obj_id, created));

    let err = sm
        .apply_changeset_without_supply_validation(&changeset)
        .expect_err("self-owned object must be rejected");
    assert!(format!("{err:#}").contains("cannot be owned by itself"), "{err:#}");
}

#[test]
fn shared_update_preserves_initial_shared_version() {
    let mut sm = StateManager::new_in_memory();
    let owner = test_addr(0x41);
    let obj_id = test_object_id(0xB2);
    let mut obj = stored_coin(&obj_id, owner, 10, 1);
    obj.owner_kind = ObjectOwnerKind::Shared { initial_shared_version: 5 };
    sm.store.save(&crate::common::keys::object_versioned_key(&obj_id, obj.version), &obj).unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&obj_id), &obj.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, obj_id.clone()).unwrap();

    let mut created = created_coin(&obj_id, owner, 11, 2);
    created.owner_kind = ObjectOwnerKind::Shared { initial_shared_version: 0 };
    let mut changeset = ChangeSet::default();
    changeset.created_objects.push((obj_id.clone(), created));

    sm.apply_changeset_without_supply_validation(&changeset).unwrap();
    let stored = sm.load_stored_object_by_any_id(&obj_id).unwrap().expect("object exists").1;
    assert_eq!(
        stored.owner_kind,
        ObjectOwnerKind::Shared { initial_shared_version: 5 },
        "initial shared version is canonical and must not be rewritten"
    );
}

#[test]
fn owned_object_can_become_shared() {
    // Sui-compatible transition: sharing an owned object is allowed
    // (the reverse is rejected; see shared_object_cannot_change_owner_kind).
    let mut sm = StateManager::new_in_memory();
    let owner = test_addr(0x42);
    let obj_id = test_object_id(0xB3);
    let obj = stored_coin(&obj_id, owner, 10, 1);
    sm.store.save(&crate::common::keys::object_versioned_key(&obj_id, obj.version), &obj).unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&obj_id), &obj.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, obj_id.clone()).unwrap();
    sm.add_owned_object_index(owner, &ObjectOwnerKind::address_owner(&owner), &obj_id).unwrap();

    let mut created = created_coin(&obj_id, owner, 11, 2);
    created.owner_kind = ObjectOwnerKind::Shared { initial_shared_version: 1 };
    let mut changeset = ChangeSet::default();
    changeset.created_objects.push((obj_id.clone(), created));

    sm.apply_changeset_without_supply_validation(&changeset).unwrap();
    let stored = sm.load_stored_object_by_any_id(&obj_id).unwrap().expect("object exists").1;
    assert_eq!(stored.owner_kind, ObjectOwnerKind::Shared { initial_shared_version: 1 });
}

#[test]
fn object_owned_by_missing_parent_is_rejected() {
    let mut sm = StateManager::new_in_memory();
    let obj_id = test_object_id(0xD2);
    let owner = test_addr(0x50);
    let missing_parent = test_object_id(0xD3);
    let mut created = created_coin(&obj_id, owner, 10, 1);
    created.owner = AccountAddress::from_hex_literal(&missing_parent).unwrap();
    created.owner_kind = ObjectOwnerKind::object_owner(missing_parent);

    let mut changeset = ChangeSet::default();
    changeset.created_objects.push((obj_id, created));

    let err = sm
        .apply_changeset_without_supply_validation(&changeset)
        .expect_err("object owned by a missing parent must be rejected");
    assert!(format!("{err:#}").contains("owned by missing parent object"), "{err:#}");
}

#[test]
fn object_owned_by_parent_created_in_same_changeset_is_allowed() {
    let mut sm = StateManager::new_in_memory();
    let parent_id = test_object_id(0xD4);
    let child_id = test_object_id(0xD5);
    let owner = test_addr(0x51);
    let parent_addr = AccountAddress::from_hex_literal(&parent_id).unwrap();
    let child = {
        let mut child = created_coin(&child_id, owner, 10, 1);
        child.owner = parent_addr;
        child.owner_kind = ObjectOwnerKind::object_owner(parent_id.clone());
        child
    };
    let mut changeset = ChangeSet::default();
    // Parent listed after the child on purpose: the check must consider the
    // whole changeset, not only already-applied objects.
    changeset.created_objects.push((child_id, child));
    changeset.created_objects.push((parent_id, created_coin(&test_object_id(0xD4), owner, 100, 1)));

    sm.apply_changeset_without_supply_validation(&changeset)
        .expect("parent created in the same changeset must satisfy the invariant");
}

#[test]
fn owned_index_entry_is_removed_when_object_becomes_shared() {
    let mut sm = StateManager::new_in_memory();
    let owner = test_addr(0x43);
    let obj_id = test_object_id(0xB4);
    let obj = stored_coin(&obj_id, owner, 10, 1);
    sm.store.save(&crate::common::keys::object_versioned_key(&obj_id, obj.version), &obj).unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&obj_id), &obj.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, obj_id.clone()).unwrap();
    sm.add_owned_object_index(owner, &ObjectOwnerKind::address_owner(&owner), &obj_id).unwrap();

    let mut created = created_coin(&obj_id, owner, 11, 2);
    created.owner_kind = ObjectOwnerKind::Shared { initial_shared_version: 1 };
    let mut changeset = ChangeSet::default();
    changeset.created_objects.push((obj_id.clone(), created));
    sm.apply_changeset_without_supply_validation(&changeset).unwrap();

    let owned = sm.load_index_list(&owned_objects_key(&owner)).unwrap_or_default();
    assert!(!owned.contains(&obj_id), "shared object must not stay in the address-owned index");
}

#[test]
fn dynamic_field_cannot_be_added_to_immutable_parent() {
    let mut sm = StateManager::new_in_memory();
    let owner = test_addr(0x46);
    let parent_id = test_object_id(0xD9);
    let mut parent = stored_coin(&parent_id, owner, 100, 1);
    parent.owner_kind = ObjectOwnerKind::Immutable;
    sm.store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let mut changeset = ChangeSet::default();
    changeset.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
        parent_id,
        name_bytes: 1u64.to_le_bytes().to_vec(),
        name_type: "u64".to_string(),
        value_type: "u64".to_string(),
        value_bytes: 2u64.to_le_bytes().to_vec(),
        field_object_version: None,
    });

    let err = sm
        .apply_changeset_without_supply_validation(&changeset)
        .expect_err("immutable parent must reject new dynamic fields");
    assert!(format!("{err:#}").contains("immutable parent"), "{err:#}");
}

#[test]
fn dynamic_field_cannot_be_removed_from_immutable_parent() {
    let mut sm = StateManager::new_in_memory();
    let owner = test_addr(0x47);
    let parent_id = test_object_id(0xDA);
    let mut parent = stored_coin(&parent_id, owner, 100, 1);
    parent.owner_kind = ObjectOwnerKind::Immutable;
    sm.store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let mut changeset = ChangeSet::default();
    changeset.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
        parent_id,
        name_bytes: 1u64.to_le_bytes().to_vec(),
        name_type: "u64".to_string(),
        value_type: None,
        value_bytes: None,
        field_object_version: None,
    });

    let err = sm
        .apply_changeset_without_supply_validation(&changeset)
        .expect_err("immutable parent must reject dynamic field removal");
    assert!(format!("{err:#}").contains("immutable parent"), "{err:#}");
}

#[test]
fn child_of_parent_deleted_in_same_changeset_is_rejected() {
    let mut sm = StateManager::new_in_memory();
    let owner = test_addr(0x52);
    let parent_id = test_object_id(0xD7);
    let child_id = test_object_id(0xD8);
    let parent = stored_coin(&parent_id, owner, 100, 1);
    sm.store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let mut child = created_coin(&child_id, owner, 10, 1);
    child.owner = AccountAddress::from_hex_literal(&parent_id).unwrap();
    child.owner_kind = ObjectOwnerKind::object_owner(parent_id.clone());

    let mut changeset = ChangeSet::default();
    changeset.deleted_objects.push(parent_id);
    changeset.created_objects.push((child_id, child));

    let err = sm
        .apply_changeset_without_supply_validation(&changeset)
        .expect_err("child of a parent deleted in the same changeset must be rejected");
    assert!(format!("{err:#}").contains("owned by missing parent object"), "{err:#}");
}

/// Incrementally maintained indexes (object/owner/owned/object-owned) must
/// always match what a full rebuild from canonical objects would produce,
/// across mixed create/transfer/delete/dynamic-field operations.
#[test]
fn incremental_indexes_match_canonical_objects_after_random_ops() {
    let mut sm = StateManager::new_in_memory();
    let parent_addr = test_addr(0x92);
    let parent_id = crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();
    let parent = stored_coin(&parent_id, parent_addr, 1_000_000, 1);
    sm.store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let alice = test_addr(0x93);
    let bob = test_addr(0x94);
    let unique_id =
        |n: u64| crate::common::ids::canonical_object_id(&format!("0x{:064x}", n)).unwrap();
    let mut owned: Vec<String> = Vec::new();
    let mut rng: u64 = 0xFEED_FACE_CAFE_BEEF;
    let mut next_id = 1u64;

    for step in 0..40 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let mut changeset = ChangeSet::default();
        match rng % 5 {
            0 => {
                let id = unique_id(0x4000 + next_id);
                next_id += 1;
                changeset.created_objects.push((
                    id.clone(),
                    created_coin(&id, alice, 10, NEW_OBJECT_VERSION_PLACEHOLDER),
                ));
                owned.push(id);
            }
            1 => {
                let id = unique_id(0x4000 + next_id);
                next_id += 1;
                let mut created =
                    created_coin(&id, parent_addr, 10, NEW_OBJECT_VERSION_PLACEHOLDER);
                created.owner = parent_addr;
                created.owner_kind = ObjectOwnerKind::object_owner(parent_id.clone());
                changeset.created_objects.push((id.clone(), created));
            }
            2 => {
                let key = rng >> 8;
                if (rng >> 20).is_multiple_of(2) {
                    changeset.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
                        parent_id: parent_id.clone(),
                        name_bytes: key.to_le_bytes().to_vec(),
                        name_type: "u64".to_string(),
                        value_type: "u64".to_string(),
                        value_bytes: 1u64.to_le_bytes().to_vec(),
                        field_object_version: None,
                    });
                } else {
                    changeset.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
                        parent_id: parent_id.clone(),
                        name_bytes: key.to_le_bytes().to_vec(),
                        name_type: "u64".to_string(),
                        value_type: Some("u64".to_string()),
                        value_bytes: None,
                        field_object_version: None,
                    });
                }
            }
            3 if !owned.is_empty() => {
                let idx = (rng as usize) % owned.len();
                let id = owned[idx].clone();
                let mut updated = sm.get_object(&id).unwrap().expect("owned object exists");
                updated.owner = bob;
                updated.owner_kind = ObjectOwnerKind::address_owner(&bob);
                changeset.created_objects.push((id, updated));
            }
            4 if !owned.is_empty() => {
                let idx = (rng as usize) % owned.len();
                let id = owned.swap_remove(idx);
                changeset.deleted_objects.push(id);
            }
            _ => {}
        }
        sm.apply_changeset_without_supply_validation(&changeset)
            .unwrap_or_else(|error| panic!("step {step}: {error:#}"));
        sm.verify_indexes().unwrap_or_else(|error| panic!("step {step}: index drift: {error:#}"));
    }
}

/// Exhaustive enumeration (not random sampling) of every length-4 sequence
/// over a 5-op dynamic-field alphabet, checked against a shadow map after
/// each apply.
#[test]
fn dynamic_field_exhaustive_short_sequences() {
    #[derive(Clone, Copy, Debug)]
    enum Op {
        Add(u64, u64),
        Remove(u64),
    }
    let alphabet = [Op::Add(0, 10), Op::Add(1, 20), Op::Remove(0), Op::Remove(1), Op::Add(0, 30)];
    const LEN: usize = 5;
    let parent_addr = test_addr(0x7A);
    let parent_id = crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();

    // One state for every sequence: creating a StateManager is thousands of
    // times more expensive than applying these tiny changesets, so reset by
    // removing all fields between runs instead.
    let mut sm = StateManager::new_in_memory();
    let parent = stored_coin(&parent_id, parent_addr, 1_000_000, 1);
    sm.store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let removal = |key: u64| crate::changeset::DynamicFieldRemoval {
        parent_id: parent_id.clone(),
        name_bytes: key.to_le_bytes().to_vec(),
        name_type: "u64".to_string(),
        value_type: Some("u64".to_string()),
        value_bytes: None,
        field_object_version: None,
    };

    let mut sequence = vec![0usize; LEN];
    loop {
        // Reset to the empty model.
        let mut reset = ChangeSet::default();
        for key in 0..2u64 {
            reset.removed_dynamic_fields.push(removal(key));
        }
        sm.apply_changeset_without_supply_validation(&reset).unwrap();
        let mut model: BTreeMap<u64, u64> = BTreeMap::new();

        for &choice in &sequence {
            let op = alphabet[choice];
            let mut changeset = ChangeSet::default();
            match op {
                Op::Add(key, value) => {
                    changeset.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
                        parent_id: parent_id.clone(),
                        name_bytes: key.to_le_bytes().to_vec(),
                        name_type: "u64".to_string(),
                        value_type: "u64".to_string(),
                        value_bytes: value.to_le_bytes().to_vec(),
                        field_object_version: None,
                    });
                    model.insert(key, value);
                }
                Op::Remove(key) => {
                    changeset.removed_dynamic_fields.push(removal(key));
                    model.remove(&key);
                }
            }
            sm.apply_changeset_without_supply_validation(&changeset).unwrap_or_else(|error| {
                panic!("sequence {sequence:?} op {op:?} failed: {error:#}")
            });
            for key in 0..2u64 {
                let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
                    &parent_id,
                    "u64",
                    &key.to_le_bytes(),
                );
                assert_eq!(
                    sm.load_stored_object_by_any_id(&field_id).unwrap().is_some(),
                    model.contains_key(&key),
                    "sequence {sequence:?}: field {key} diverged from model"
                );
            }
        }

        // Odometer increment; stop after the last sequence.
        let mut i = LEN;
        loop {
            if i == 0 {
                return;
            }
            i -= 1;
            sequence[i] += 1;
            if sequence[i] < alphabet.len() {
                break;
            }
            sequence[i] = 0;
        }
    }
}

/// Exhaustive enumeration of every length-4 sequence over a 4-op DOF
/// alphabet, with the materialized child object tracked by a shadow model.
#[test]
fn dof_exhaustive_short_sequences() {
    #[derive(Clone, Copy, Debug)]
    enum Op {
        Add(u64, u64),
        Remove(u64),
    }
    let alphabet = [Op::Add(0, 10), Op::Add(1, 20), Op::Remove(0), Op::Remove(1)];
    const LEN: usize = 5;
    let parent_addr = test_addr(0x7B);
    let parent_id = crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();
    let name_type = "0x2::dynamic_object_field::Wrapper<u64>".to_string();
    let child_type = "0x2::coin::Coin<u64>".to_string();

    // One state for every sequence (StateManager creation dominates otherwise).
    let mut sm = StateManager::new_in_memory();
    let parent = stored_coin(&parent_id, parent_addr, 1_000_000, 1);
    sm.store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let field_id = |key: u64| {
        kanari_system_natives::dynamic_field::dynamic_field_object_id(
            &parent_id,
            &name_type,
            &key.to_le_bytes(),
        )
    };
    let removal = |key: u64, value_bytes: Vec<u8>| crate::changeset::DynamicFieldRemoval {
        parent_id: parent_id.clone(),
        name_bytes: key.to_le_bytes().to_vec(),
        name_type: name_type.clone(),
        value_type: Some(child_type.clone()),
        value_bytes: Some(value_bytes),
        field_object_version: None,
    };

    let mut live: BTreeMap<u64, (String, Vec<u8>)> = BTreeMap::new();
    let mut child_counter: u64 = 1;
    let mut sequence = vec![0usize; LEN];
    loop {
        // Reset to the empty model (children are deleted by the removals).
        let mut reset = ChangeSet::default();
        for (key, (_, value_bytes)) in &live {
            reset.removed_dynamic_fields.push(removal(*key, value_bytes.clone()));
        }
        sm.apply_changeset_without_supply_validation(&reset).unwrap();
        live.clear();

        for &choice in &sequence {
            let op = alphabet[choice];
            let mut changeset = ChangeSet::default();
            let mut just_removed: Option<String> = None;
            match op {
                Op::Add(key, value) if !live.contains_key(&key) => {
                    let child_addr = AccountAddress::from_hex_literal(&format!(
                        "0x{:064x}",
                        0x1000 + child_counter
                    ))
                    .unwrap();
                    child_counter += 1;
                    let child_id =
                        crate::common::ids::canonical_object_id(&child_addr.to_hex_literal())
                            .unwrap();
                    let mut value_bytes = child_addr.as_ref().to_vec();
                    value_bytes.extend_from_slice(&value.to_le_bytes());
                    let fid = field_id(key);
                    let field_addr = AccountAddress::from_hex_literal(&fid).unwrap();
                    changeset.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
                        parent_id: parent_id.clone(),
                        name_bytes: key.to_le_bytes().to_vec(),
                        name_type: name_type.clone(),
                        value_type: child_type.clone(),
                        value_bytes: value_bytes.clone(),
                        field_object_version: None,
                    });
                    let mut child =
                        created_coin(&child_id, field_addr, 5, NEW_OBJECT_VERSION_PLACEHOLDER);
                    child.owner_kind = ObjectOwnerKind::object_owner(fid);
                    changeset.created_objects.push((child_id.clone(), child));
                    live.insert(key, (child_id, value_bytes));
                }
                Op::Add(..) => {} // duplicate key: real `add` aborts, keep model
                Op::Remove(key) => {
                    if let Some((child_id, value_bytes)) = live.remove(&key) {
                        changeset.removed_dynamic_fields.push(removal(key, value_bytes));
                        just_removed = Some(child_id);
                    }
                }
            }
            sm.apply_changeset_without_supply_validation(&changeset).unwrap_or_else(|error| {
                panic!("sequence {sequence:?} op {op:?} failed: {error:#}")
            });
            for key in 0..2u64 {
                let field_exists =
                    sm.load_stored_object_by_any_id(&field_id(key)).unwrap().is_some();
                assert_eq!(
                    field_exists,
                    live.contains_key(&key),
                    "sequence {sequence:?}: field {key} diverged from model"
                );
                if let Some((child_id, _)) = live.get(&key) {
                    assert!(
                        sm.load_stored_object_by_any_id(child_id).unwrap().is_some(),
                        "sequence {sequence:?}: live child {child_id} missing"
                    );
                }
            }
            if let Some(child_id) = just_removed {
                assert!(
                    sm.load_stored_object_by_any_id(&child_id).unwrap().is_none(),
                    "sequence {sequence:?}: removed child {child_id} must be gone"
                );
            }
        }

        let mut i = LEN;
        loop {
            if i == 0 {
                return;
            }
            i -= 1;
            sequence[i] += 1;
            if sequence[i] < alphabet.len() {
                break;
            }
            sequence[i] = 0;
        }
    }
}

/// Exhaustive enumeration over two name TYPES whose payloads can collide:
/// the same bytes must address different field objects under `u64` and
/// `vector<u8>`, across every length-5 sequence of a 5-op alphabet.
#[test]
fn dynamic_field_name_type_exhaustive_sequences() {
    #[derive(Clone, Copy, Debug)]
    enum Op {
        AddU64(u64),
        RemoveU64(u64),
        AddBytes,
        RemoveBytes,
    }
    // BCS of this 7-byte vector is exactly the LE encoding of `COLLIDING_U64`.
    let payload = vec![7u8, 6, 5, 4, 3, 2, 1];
    let colliding_u64 = u64::from_le_bytes([7, 7, 6, 5, 4, 3, 2, 1]);
    let payload_bcs = bcs::to_bytes(&payload).unwrap();
    assert_eq!(payload_bcs, colliding_u64.to_le_bytes());

    let alphabet =
        [Op::AddU64(0), Op::AddU64(colliding_u64), Op::RemoveU64(0), Op::AddBytes, Op::RemoveBytes];
    const LEN: usize = 5;

    let parent_addr = test_addr(0x7C);
    let parent_id = crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();
    let mut sm = StateManager::new_in_memory();
    let parent = stored_coin(&parent_id, parent_addr, 1_000_000, 1);
    sm.store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let u64_field = |key: u64| {
        kanari_system_natives::dynamic_field::dynamic_field_object_id(
            &parent_id,
            "u64",
            &key.to_le_bytes(),
        )
    };
    let bytes_field = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &parent_id,
        "vector<u8>",
        &payload_bcs,
    );
    // Same payload bytes, different name type: identities must differ.
    assert_ne!(u64_field(colliding_u64), bytes_field);
    let tracked = [u64_field(0), u64_field(colliding_u64), bytes_field.clone()];

    let mut live: BTreeSet<String> = BTreeSet::new();
    let mut sequence = vec![0usize; LEN];
    loop {
        // Reset all tracked fields.
        let mut reset = ChangeSet::default();
        for (key, name_type, name_bytes) in [
            (0u64, "u64", 0u64.to_le_bytes().to_vec()),
            (colliding_u64, "u64", colliding_u64.to_le_bytes().to_vec()),
            (0u64, "vector<u8>", payload_bcs.clone()),
        ] {
            let _ = key;
            reset.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
                parent_id: parent_id.clone(),
                name_bytes,
                name_type: name_type.to_string(),
                value_type: Some("u64".to_string()),
                value_bytes: None,
                field_object_version: None,
            });
        }
        sm.apply_changeset_without_supply_validation(&reset).unwrap();
        live.clear();

        for &choice in &sequence {
            let op = alphabet[choice];
            let mut changeset = ChangeSet::default();
            let (name_type, name_bytes, is_add) = match op {
                Op::AddU64(key) => ("u64", key.to_le_bytes().to_vec(), true),
                Op::RemoveU64(key) => ("u64", key.to_le_bytes().to_vec(), false),
                Op::AddBytes => ("vector<u8>", payload_bcs.clone(), true),
                Op::RemoveBytes => ("vector<u8>", payload_bcs.clone(), false),
            };
            let identity = format!("{}:{}", name_type, hex::encode(&name_bytes));
            if is_add {
                changeset.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
                    parent_id: parent_id.clone(),
                    name_bytes,
                    name_type: name_type.to_string(),
                    value_type: "u64".to_string(),
                    value_bytes: 1u64.to_le_bytes().to_vec(),
                    field_object_version: None,
                });
                live.insert(identity);
            } else {
                changeset.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
                    parent_id: parent_id.clone(),
                    name_bytes,
                    name_type: name_type.to_string(),
                    value_type: Some("u64".to_string()),
                    value_bytes: None,
                    field_object_version: None,
                });
                live.remove(&identity);
            }
            sm.apply_changeset_without_supply_validation(&changeset).unwrap_or_else(|error| {
                panic!("sequence {sequence:?} op {op:?} failed: {error:#}")
            });

            assert_eq!(
                sm.load_stored_object_by_any_id(&tracked[0]).unwrap().is_some(),
                live.contains(&format!("u64:{}", hex::encode(0u64.to_le_bytes()))),
                "sequence {sequence:?}: u64(0) diverged"
            );
            assert_eq!(
                sm.load_stored_object_by_any_id(&tracked[1]).unwrap().is_some(),
                live.contains(&format!("u64:{}", hex::encode(colliding_u64.to_le_bytes()))),
                "sequence {sequence:?}: u64(colliding) diverged"
            );
            assert_eq!(
                sm.load_stored_object_by_any_id(&tracked[2]).unwrap().is_some(),
                live.contains(&format!("vector<u8>:{}", hex::encode(&payload_bcs))),
                "sequence {sequence:?}: vector<u8> diverged"
            );
        }

        let mut i = LEN;
        loop {
            if i == 0 {
                return;
            }
            i -= 1;
            sequence[i] += 1;
            if sequence[i] < alphabet.len() {
                break;
            }
            sequence[i] = 0;
        }
    }
}

/// Exhaustive enumeration across TWO parent objects: field identity is
/// parent-scoped, so operations on one parent must never leak into the other.
#[test]
fn dynamic_field_multi_parent_exhaustive_sequences() {
    #[derive(Clone, Copy, Debug)]
    enum Op {
        Add(u8),
        Remove(u8),
    }
    let alphabet = [Op::Add(0), Op::Add(1), Op::Remove(0), Op::Remove(1)];
    const LEN: usize = 5;

    let addrs = [test_addr(0x7D), test_addr(0x7E)];
    let ids =
        addrs.map(|addr| crate::common::ids::canonical_object_id(&addr.to_hex_literal()).unwrap());
    let mut sm = StateManager::new_in_memory();
    for (addr, id) in addrs.iter().zip(ids.iter()) {
        let parent = stored_coin(id, *addr, 1_000_000, 1);
        sm.store
            .save(&crate::common::keys::object_versioned_key(id, parent.version), &parent)
            .unwrap();
        sm.store.save(&crate::common::keys::object_latest_key(id), &parent.version).unwrap();
        sm.add_to_index_list(OBJECT_INDEX_KEY, id.clone()).unwrap();
    }
    let field_id = |parent: u8, key: u64| {
        kanari_system_natives::dynamic_field::dynamic_field_object_id(
            &ids[parent as usize],
            "u64",
            &key.to_le_bytes(),
        )
    };

    let mut live: BTreeSet<(u8, u64)> = BTreeSet::new();
    let mut sequence = vec![0usize; LEN];
    loop {
        let mut reset = ChangeSet::default();
        for parent in 0..2u8 {
            reset.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
                parent_id: ids[parent as usize].clone(),
                name_bytes: 0u64.to_le_bytes().to_vec(),
                name_type: "u64".to_string(),
                value_type: Some("u64".to_string()),
                value_bytes: None,
                field_object_version: None,
            });
        }
        sm.apply_changeset_without_supply_validation(&reset).unwrap();
        live.clear();

        for &choice in &sequence {
            let op = alphabet[choice];
            let (parent, is_add) = match op {
                Op::Add(parent) => (parent, true),
                Op::Remove(parent) => (parent, false),
            };
            let mut changeset = ChangeSet::default();
            if is_add {
                changeset.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
                    parent_id: ids[parent as usize].clone(),
                    name_bytes: 0u64.to_le_bytes().to_vec(),
                    name_type: "u64".to_string(),
                    value_type: "u64".to_string(),
                    value_bytes: 1u64.to_le_bytes().to_vec(),
                    field_object_version: None,
                });
                live.insert((parent, 0));
            } else {
                changeset.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
                    parent_id: ids[parent as usize].clone(),
                    name_bytes: 0u64.to_le_bytes().to_vec(),
                    name_type: "u64".to_string(),
                    value_type: Some("u64".to_string()),
                    value_bytes: None,
                    field_object_version: None,
                });
                live.remove(&(parent, 0));
            }
            sm.apply_changeset_without_supply_validation(&changeset).unwrap_or_else(|error| {
                panic!("sequence {sequence:?} op {op:?} failed: {error:#}")
            });
            for parent in 0..2u8 {
                assert_eq!(
                    sm.load_stored_object_by_any_id(&field_id(parent, 0)).unwrap().is_some(),
                    live.contains(&(parent, 0)),
                    "sequence {sequence:?}: parent {parent} diverged"
                );
            }
        }

        let mut i = LEN;
        loop {
            if i == 0 {
                return;
            }
            i -= 1;
            sequence[i] += 1;
            if sequence[i] < alphabet.len() {
                break;
            }
            sequence[i] = 0;
        }
    }
}

/// Exhaustive enumeration mixing dynamic-field operations with parent
/// ownership transitions (transfer / freeze / share). Each sequence gets a
/// fresh parent object so transitions never leak across sequences.
#[test]
fn dynamic_field_ownership_transition_exhaustive_sequences() {
    #[derive(Clone, Copy, Debug)]
    enum Op {
        Add,
        Remove,
        Transfer,
        Freeze,
        Share,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ParentState {
        Owned,
        Shared,
        Frozen,
    }
    let alphabet = [Op::Add, Op::Remove, Op::Transfer, Op::Freeze, Op::Share];
    const LEN: usize = 4;

    let mut sm = StateManager::new_in_memory();
    let mut seed_addr: u16 = 0x80;
    let mut sequence = vec![0usize; LEN];
    loop {
        seed_addr += 1;
        let parent_addr = AccountAddress::new({
            let mut bytes = [0u8; 32];
            bytes[30..].copy_from_slice(&seed_addr.to_be_bytes());
            bytes
        });
        let parent_id =
            crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();
        let parent = stored_coin(&parent_id, parent_addr, 1_000_000, 1);
        sm.store
            .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
            .unwrap();
        sm.store
            .save(&crate::common::keys::object_latest_key(&parent_id), &parent.version)
            .unwrap();
        sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

        let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
            &parent_id,
            "u64",
            &0u64.to_le_bytes(),
        );
        let mut live = false;
        let mut parent_state = ParentState::Owned;
        let new_owner = test_addr(0x91);

        for &choice in &sequence {
            let op = alphabet[choice];
            let expect_ok = match op {
                Op::Add | Op::Remove => parent_state != ParentState::Frozen,
                // Re-sharing an already shared object is an allowed update;
                // shared objects can never become owned or immutable.
                Op::Share => parent_state != ParentState::Frozen,
                Op::Transfer | Op::Freeze => parent_state == ParentState::Owned,
            };
            let mut changeset = ChangeSet::default();
            match op {
                Op::Add => {
                    changeset.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
                        parent_id: parent_id.clone(),
                        name_bytes: 0u64.to_le_bytes().to_vec(),
                        name_type: "u64".to_string(),
                        value_type: "u64".to_string(),
                        value_bytes: 1u64.to_le_bytes().to_vec(),
                        field_object_version: None,
                    })
                }
                Op::Remove => {
                    changeset.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
                        parent_id: parent_id.clone(),
                        name_bytes: 0u64.to_le_bytes().to_vec(),
                        name_type: "u64".to_string(),
                        value_type: Some("u64".to_string()),
                        value_bytes: None,
                        field_object_version: None,
                    })
                }
                Op::Transfer | Op::Freeze | Op::Share => {
                    let mut updated = sm.get_object(&parent_id).unwrap().unwrap();
                    match op {
                        Op::Transfer => {
                            updated.owner = new_owner;
                            updated.owner_kind = ObjectOwnerKind::address_owner(&new_owner);
                        }
                        Op::Freeze => updated.owner_kind = ObjectOwnerKind::Immutable,
                        Op::Share => {
                            updated.owner_kind =
                                ObjectOwnerKind::Shared { initial_shared_version: 1 }
                        }
                        _ => unreachable!(),
                    }
                    changeset.created_objects.push((parent_id.clone(), updated));
                }
            }
            let result = sm.apply_changeset_without_supply_validation(&changeset);
            assert_eq!(
                result.is_ok(),
                expect_ok,
                "sequence {sequence:?} op {op:?} state {parent_state:?}: {result:?}"
            );
            if !expect_ok {
                continue;
            }
            match op {
                Op::Add => live = true,
                Op::Remove => live = false,
                Op::Transfer => {}
                Op::Freeze => parent_state = ParentState::Frozen,
                Op::Share => parent_state = ParentState::Shared,
            }
            assert_eq!(
                sm.load_stored_object_by_any_id(&field_id).unwrap().is_some(),
                live,
                "sequence {sequence:?} op {op:?}: field diverged"
            );
            let stored = sm.get_object(&parent_id).unwrap().unwrap();
            match parent_state {
                ParentState::Owned => {
                    assert!(matches!(stored.owner_kind, ObjectOwnerKind::AddressOwner(_)))
                }
                ParentState::Shared => {
                    assert!(matches!(stored.owner_kind, ObjectOwnerKind::Shared { .. }))
                }
                ParentState::Frozen => {
                    assert_eq!(stored.owner_kind, ObjectOwnerKind::Immutable)
                }
            }
        }

        let mut i = LEN;
        loop {
            if i == 0 {
                return;
            }
            i -= 1;
            sequence[i] += 1;
            if sequence[i] < alphabet.len() {
                break;
            }
            sequence[i] = 0;
        }
    }
}

/// Exhaustive enumeration over one address-owned and one shared parent:
/// field operations on shared objects must behave exactly like owned ones,
/// and sharing must never be reverted by field writes.
#[test]
fn dynamic_field_shared_parent_exhaustive_sequences() {
    #[derive(Clone, Copy, Debug)]
    enum Op {
        Add(u8),
        Remove(u8),
    }
    let alphabet = [Op::Add(0), Op::Add(1), Op::Remove(0), Op::Remove(1)];
    const LEN: usize = 5;

    let addrs = [test_addr(0x82), test_addr(0x83)];
    let ids =
        addrs.map(|addr| crate::common::ids::canonical_object_id(&addr.to_hex_literal()).unwrap());
    let mut sm = StateManager::new_in_memory();
    for (position, (addr, id)) in addrs.iter().zip(ids.iter()).enumerate() {
        let mut parent = stored_coin(id, *addr, 1_000_000, 1);
        if position == 1 {
            parent.owner_kind = ObjectOwnerKind::Shared { initial_shared_version: 1 };
        }
        sm.store
            .save(&crate::common::keys::object_versioned_key(id, parent.version), &parent)
            .unwrap();
        sm.store.save(&crate::common::keys::object_latest_key(id), &parent.version).unwrap();
        sm.add_to_index_list(OBJECT_INDEX_KEY, id.clone()).unwrap();
    }
    let field_id = |parent: u8, key: u64| {
        kanari_system_natives::dynamic_field::dynamic_field_object_id(
            &ids[parent as usize],
            "u64",
            &key.to_le_bytes(),
        )
    };

    let mut live: BTreeSet<(u8, u64)> = BTreeSet::new();
    let mut sequence = vec![0usize; LEN];
    loop {
        let mut reset = ChangeSet::default();
        for parent in 0..2u8 {
            reset.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
                parent_id: ids[parent as usize].clone(),
                name_bytes: 0u64.to_le_bytes().to_vec(),
                name_type: "u64".to_string(),
                value_type: Some("u64".to_string()),
                value_bytes: None,
                field_object_version: None,
            });
        }
        sm.apply_changeset_without_supply_validation(&reset).unwrap();
        live.clear();

        for &choice in &sequence {
            let op = alphabet[choice];
            let (parent, is_add) = match op {
                Op::Add(parent) => (parent, true),
                Op::Remove(parent) => (parent, false),
            };
            let mut changeset = ChangeSet::default();
            if is_add {
                changeset.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
                    parent_id: ids[parent as usize].clone(),
                    name_bytes: 0u64.to_le_bytes().to_vec(),
                    name_type: "u64".to_string(),
                    value_type: "u64".to_string(),
                    value_bytes: 1u64.to_le_bytes().to_vec(),
                    field_object_version: None,
                });
                live.insert((parent, 0));
            } else {
                changeset.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
                    parent_id: ids[parent as usize].clone(),
                    name_bytes: 0u64.to_le_bytes().to_vec(),
                    name_type: "u64".to_string(),
                    value_type: Some("u64".to_string()),
                    value_bytes: None,
                    field_object_version: None,
                });
                live.remove(&(parent, 0));
            }
            sm.apply_changeset_without_supply_validation(&changeset).unwrap_or_else(|error| {
                panic!("sequence {sequence:?} op {op:?} failed: {error:#}")
            });
            for parent in 0..2u8 {
                assert_eq!(
                    sm.load_stored_object_by_any_id(&field_id(parent, 0)).unwrap().is_some(),
                    live.contains(&(parent, 0)),
                    "sequence {sequence:?}: parent {parent} diverged"
                );
            }
            // Field writes never change the shared parent's ownership.
            let shared = sm.get_object(&ids[1]).unwrap().unwrap();
            assert!(matches!(shared.owner_kind, ObjectOwnerKind::Shared { .. }));
        }

        let mut i = LEN;
        loop {
            if i == 0 {
                return;
            }
            i -= 1;
            sequence[i] += 1;
            if sequence[i] < alphabet.len() {
                break;
            }
            sequence[i] = 0;
        }
    }
}

/// Deterministic pseudo-random sequence of add/remove/add+remove operations on
/// one parent: after every apply the store must match the model and the object
/// graph must stay closed (no orphans, no duplicate index entries).
#[test]
fn dynamic_field_apply_invariants_hold_under_random_sequences() {
    let mut sm = StateManager::new_in_memory();
    let parent_addr = test_addr(0x60);
    let parent_id = crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();
    let parent = stored_coin(&parent_id, parent_addr, 1_000_000, 1);
    sm.store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let name_type = "u64".to_string();
    let mut live: BTreeSet<u64> = BTreeSet::new();
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;

    for step in 0..120 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let key = rng % 8;
        let name_bytes = key.to_le_bytes().to_vec();
        let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
            &parent_id,
            &name_type,
            &name_bytes,
        );
        let op = (rng >> 32) % 3;
        let write = || crate::changeset::DynamicFieldWrite {
            parent_id: parent_id.clone(),
            name_bytes: name_bytes.clone(),
            name_type: name_type.clone(),
            value_type: "u64".to_string(),
            value_bytes: (rng as u32 as u64).to_le_bytes().to_vec(),
            field_object_version: None,
        };
        let removal = || crate::changeset::DynamicFieldRemoval {
            parent_id: parent_id.clone(),
            name_bytes: name_bytes.clone(),
            name_type: name_type.clone(),
            value_type: None,
            value_bytes: None,
            field_object_version: None,
        };

        let mut changeset = ChangeSet::default();
        match op {
            0 => {
                changeset.added_dynamic_fields.push(write());
                live.insert(key);
            }
            1 => {
                changeset.removed_dynamic_fields.push(removal());
                live.remove(&key);
            }
            _ => {
                // add then remove in the same changeset: net removal for the key.
                changeset.added_dynamic_fields.push(write());
                changeset.removed_dynamic_fields.push(removal());
                live.remove(&key);
            }
        }
        sm.apply_changeset_without_supply_validation(&changeset)
            .unwrap_or_else(|error| panic!("step {step} op {op} failed: {error:#}"));

        assert_eq!(
            sm.load_stored_object_by_any_id(&field_id).unwrap().is_some(),
            live.contains(&key),
            "step {step}: field {key} existence diverged from model"
        );

        // Closed object graph: every object-owned object has a live parent.
        for id in sm.load_index_list(OBJECT_INDEX_KEY).unwrap_or_default() {
            if let Some((_, obj)) = sm.load_stored_object_by_any_id(&id).unwrap()
                && let ObjectOwnerKind::ObjectOwner(parent) = &obj.owner_kind
            {
                assert!(
                    sm.load_stored_object_by_any_id(parent).unwrap().is_some(),
                    "step {step}: orphan object {id} owned by missing {parent}"
                );
            }
        }
    }

    let ids = sm.load_index_list(OBJECT_INDEX_KEY).unwrap_or_default();
    let unique: BTreeSet<&String> = ids.iter().collect();
    assert_eq!(ids.len(), unique.len(), "object index must not contain duplicates");
}

/// Same idea for dynamic object fields: every add materializes a child object
/// owned by the field object; every remove must delete it again.
#[test]
fn dof_apply_invariants_hold_under_random_sequences() {
    let mut sm = StateManager::new_in_memory();
    let parent_addr = test_addr(0x61);
    let parent_id = crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();
    let parent = stored_coin(&parent_id, parent_addr, 1_000_000, 1);
    sm.store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let name_type = "0x2::dynamic_object_field::Wrapper<u64>".to_string();
    let child_type = "0x2::coin::Coin<u64>".to_string();
    let mut live: std::collections::BTreeMap<u64, (String, Vec<u8>)> =
        std::collections::BTreeMap::new();
    let mut rng: u64 = 0xD1B5_4A32_D192_ED03;

    for step in 0..80 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let key = rng % 4;
        let name_bytes = key.to_le_bytes().to_vec();
        let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
            &parent_id,
            &name_type,
            &name_bytes,
        );
        let field_addr = AccountAddress::from_hex_literal(&field_id).unwrap();
        let op = (rng >> 32) % 2;
        let mut changeset = ChangeSet::default();
        let mut touched_child: Option<String> = None;

        if op == 0 {
            if live.contains_key(&key) {
                continue; // real `add` aborts on duplicates; keep the model realistic
            }
            let child_addr = test_addr(0x80 + (step % 64) as u8);
            let child_id =
                crate::common::ids::canonical_object_id(&child_addr.to_hex_literal()).unwrap();
            let mut value_bytes = child_addr.as_ref().to_vec();
            value_bytes.extend_from_slice(&bcs::to_bytes(&(rng as u32 as u64)).unwrap());
            changeset.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
                parent_id: parent_id.clone(),
                name_bytes,
                name_type: name_type.clone(),
                value_type: child_type.clone(),
                value_bytes: value_bytes.clone(),
                field_object_version: None,
            });
            let mut child = created_coin(&child_id, field_addr, 5, 1);
            child.owner_kind = ObjectOwnerKind::object_owner(field_id.clone());
            changeset.created_objects.push((child_id.clone(), child));
            live.insert(key, (child_id.clone(), value_bytes));
            touched_child = Some(child_id);
        } else if let Some((child_id, value_bytes)) = live.remove(&key) {
            changeset.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
                parent_id: parent_id.clone(),
                name_bytes,
                name_type: name_type.clone(),
                value_type: Some(child_type.clone()),
                value_bytes: Some(value_bytes),
                field_object_version: None,
            });
            touched_child = Some(child_id);
        }

        sm.apply_changeset_without_supply_validation(&changeset)
            .unwrap_or_else(|error| panic!("step {step} op {op} failed: {error:#}"));

        assert_eq!(
            sm.load_stored_object_by_any_id(&field_id).unwrap().is_some(),
            live.contains_key(&key),
            "step {step}: field {key} existence diverged from model"
        );
        if let Some(child_id) = touched_child {
            assert_eq!(
                sm.load_stored_object_by_any_id(&child_id).unwrap().is_some(),
                op == 0,
                "step {step}: child {child_id} lifecycle diverged from model"
            );
        }
        for id in sm.load_index_list(OBJECT_INDEX_KEY).unwrap_or_default() {
            if let Some((_, obj)) = sm.load_stored_object_by_any_id(&id).unwrap()
                && let ObjectOwnerKind::ObjectOwner(parent) = &obj.owner_kind
            {
                assert!(
                    sm.load_stored_object_by_any_id(parent).unwrap().is_some(),
                    "step {step}: orphan object {id} owned by missing {parent}"
                );
            }
        }
    }
}

/// Build a parent + dynamic-field object + child object tree in `sm`.
fn seed_dof_tree(
    sm: &mut StateManager,
) -> (String, AccountAddress, String, AccountAddress, String, AccountAddress) {
    let parent_addr = test_addr(0x71);
    let parent_id = crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();
    let parent = stored_coin(&parent_id, parent_addr, 1_000, 1);
    sm.store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let name_bytes = bcs::to_bytes(&1u64).unwrap();
    let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &parent_id,
        "0x2::dynamic_object_field::Wrapper<u64>",
        &name_bytes,
    );
    let field_addr = AccountAddress::from_hex_literal(&field_id).unwrap();
    let mut field_data = field_addr.as_ref().to_vec();
    field_data.extend_from_slice(&name_bytes);
    let child_addr = test_addr(0xC1);
    field_data.extend_from_slice(child_addr.as_ref());
    field_data.extend_from_slice(&bcs::to_bytes(&5u64).unwrap());
    let field = StoredObject {
        id: field_id.clone(),
        owner: AccountAddress::from_hex_literal(&parent_id).unwrap(),
        owner_kind: ObjectOwnerKind::object_owner(parent_id.clone()),
        type_name: "0x2::dynamic_field::Field<0x2::dynamic_object_field::Wrapper<u64>, 0x2::coin::Coin<u64>>".to_string(),
        data: field_data,
        version: 1,
    };
    sm.store
        .save(&crate::common::keys::object_versioned_key(&field_id, field.version), &field)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&field_id), &field.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, field_id.clone()).unwrap();
    sm.add_to_index_list(&object_owned_objects_key(&parent_addr), field_id.clone()).unwrap();

    let child_id = crate::common::ids::canonical_object_id(&child_addr.to_hex_literal()).unwrap();
    let mut child_data = child_addr.as_ref().to_vec();
    child_data.extend_from_slice(&bcs::to_bytes(&5u64).unwrap());
    let child = StoredObject {
        id: child_id.clone(),
        owner: field_addr,
        owner_kind: ObjectOwnerKind::object_owner(field_id.clone()),
        type_name: "0x2::coin::Coin<u64>".to_string(),
        data: child_data,
        version: 1,
    };
    sm.store
        .save(&crate::common::keys::object_versioned_key(&child_id, child.version), &child)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&child_id), &child.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, child_id.clone()).unwrap();
    sm.add_to_index_list(&object_owned_objects_key(&field_addr), child_id.clone()).unwrap();
    (parent_id, parent_addr, field_id, field_addr, child_id, child_addr)
}

fn as_created(obj: StoredObject) -> crate::changeset::CreatedObject {
    crate::changeset::CreatedObject {
        owner: obj.owner,
        owner_kind: obj.owner_kind,
        uid: None,
        id: None,
        type_name: obj.type_name,
        data: obj.data,
        version: obj.version,
    }
}

#[test]
fn object_owned_child_can_be_unwrapped_to_address_owner() {
    let mut sm = StateManager::new_in_memory();
    let (_parent_id, _parent_addr, _field_id, field_addr, child_id, _child_addr) =
        seed_dof_tree(&mut sm);
    let alice = test_addr(0x72);

    let mut child = sm.load_stored_object_by_any_id(&child_id).unwrap().expect("child exists").1;
    child.owner = alice;
    child.owner_kind = ObjectOwnerKind::address_owner(&alice);
    child.version += 1;
    let mut changeset = ChangeSet::default();
    changeset.created_objects.push((child_id.clone(), as_created(child)));

    sm.apply_changeset_without_supply_validation(&changeset).unwrap();

    let stored = sm.load_stored_object_by_any_id(&child_id).unwrap().expect("child still exists").1;
    assert_eq!(stored.owner_kind, ObjectOwnerKind::address_owner(&alice));
    let field_owned =
        sm.load_index_list(&object_owned_objects_key(&field_addr)).unwrap_or_default();
    assert!(!field_owned.contains(&child_id), "unwrapped child must leave the field's owned index");
    let alice_owned = sm.load_index_list(&owned_objects_key(&alice)).unwrap_or_default();
    assert!(alice_owned.contains(&child_id), "unwrapped child must enter the new owner's index");
}

#[test]
fn object_owned_child_can_move_between_parents() {
    let mut sm = StateManager::new_in_memory();
    let (_parent_id, _parent_addr, _field_id, field_addr, child_id, _child_addr) =
        seed_dof_tree(&mut sm);
    let other_parent_addr = test_addr(0x73);
    let other_parent_id =
        crate::common::ids::canonical_object_id(&other_parent_addr.to_hex_literal()).unwrap();
    let other_parent = stored_coin(&other_parent_id, other_parent_addr, 1_000, 1);
    sm.store
        .save(
            &crate::common::keys::object_versioned_key(&other_parent_id, other_parent.version),
            &other_parent,
        )
        .unwrap();
    sm.store
        .save(&crate::common::keys::object_latest_key(&other_parent_id), &other_parent.version)
        .unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, other_parent_id.clone()).unwrap();

    let mut child = sm.load_stored_object_by_any_id(&child_id).unwrap().expect("child exists").1;
    child.owner = AccountAddress::from_hex_literal(&other_parent_id).unwrap();
    child.owner_kind = ObjectOwnerKind::object_owner(other_parent_id.clone());
    child.version += 1;
    let mut changeset = ChangeSet::default();
    changeset.created_objects.push((child_id.clone(), as_created(child)));

    sm.apply_changeset_without_supply_validation(&changeset).unwrap();

    let old_parent_owned =
        sm.load_index_list(&object_owned_objects_key(&field_addr)).unwrap_or_default();
    assert!(!old_parent_owned.contains(&child_id));
    let new_parent_owned =
        sm.load_index_list(&object_owned_objects_key(&other_parent_addr)).unwrap_or_default();
    assert!(new_parent_owned.contains(&child_id));
}

#[test]
fn deleting_parent_cascades_field_and_child() {
    let mut sm = StateManager::new_in_memory();
    let (parent_id, _parent_addr, field_id, _field_addr, child_id, _child_addr) =
        seed_dof_tree(&mut sm);

    let mut changeset = ChangeSet::default();
    changeset.deleted_objects.push(parent_id.clone());
    // The audit variant applies the caller's changeset in place, so cascaded
    // deletes are visible in the effects below.
    sm.apply_changeset_without_supply_validation_with_audit(&mut changeset).unwrap();

    assert!(sm.load_stored_object_by_any_id(&parent_id).unwrap().is_none());
    assert!(sm.load_stored_object_by_any_id(&field_id).unwrap().is_none());
    assert!(sm.load_stored_object_by_any_id(&child_id).unwrap().is_none());
    // Effects report the whole subtree, not just the explicit delete.
    assert!(changeset.deleted_objects.contains(&field_id));
    assert!(changeset.deleted_objects.contains(&child_id));
}

/// Multi-seed randomized version of the speculative-vs-real consistency check:
/// random changesets mix object creates/deletes with dynamic-field adds/removes.
#[test]
fn speculative_delta_matches_real_apply_under_random_changesets() {
    fn unique_id(n: u64) -> String {
        crate::common::ids::canonical_object_id(&format!("0x{:064x}", n)).unwrap()
    }

    for seed in 0..10u64 {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(0x1234_5678);
        let mut state = StateManager::new_in_memory();
        let parent_addr = test_addr(0x74);
        let parent_id =
            crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();
        let parent = stored_coin(&parent_id, parent_addr, 1_000_000, 1);
        state
            .store
            .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
            .unwrap();
        state
            .store
            .save(&crate::common::keys::object_latest_key(&parent_id), &parent.version)
            .unwrap();
        state.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

        let mut owned: Vec<String> = Vec::new();
        let mut live_fields: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let mut next_id = 1u64;

        for step in 0..8 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let mut changeset = ChangeSet::default();
            match (rng >> 33) % 3 {
                0 => {
                    let id = unique_id(seed * 1000 + next_id);
                    next_id += 1;
                    let mut created =
                        created_coin(&id, parent_addr, 10, NEW_OBJECT_VERSION_PLACEHOLDER);
                    created.owner = parent_addr;
                    created.owner_kind = ObjectOwnerKind::object_owner(parent_id.clone());
                    let deletable = created.owner_kind.is_owned();
                    changeset.created_objects.push((id.clone(), created));
                    if deletable {
                        owned.push(id);
                    }
                }
                1 if !owned.is_empty() => {
                    let idx = (rng as usize) % owned.len();
                    let id = owned.swap_remove(idx);
                    changeset.deleted_objects.push(id);
                }
                2 => {
                    let key = rng % 4;
                    if live_fields.contains_key(&key) && (rng >> 20) % 2 == 0 {
                        let value_bytes = live_fields.remove(&key).unwrap();
                        changeset.removed_dynamic_fields.push(
                            crate::changeset::DynamicFieldRemoval {
                                parent_id: parent_id.clone(),
                                name_bytes: key.to_le_bytes().to_vec(),
                                name_type: "u64".to_string(),
                                value_type: Some("u64".to_string()),
                                value_bytes: Some(value_bytes),
                                field_object_version: None,
                            },
                        );
                    } else {
                        let value_bytes = (rng >> 8).to_le_bytes().to_vec();
                        changeset.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
                            parent_id: parent_id.clone(),
                            name_bytes: key.to_le_bytes().to_vec(),
                            name_type: "u64".to_string(),
                            value_type: "u64".to_string(),
                            value_bytes: value_bytes.clone(),
                            field_object_version: None,
                        });
                        live_fields.insert(key, value_bytes);
                    }
                }
                _ => {}
            }
            let delta = changeset.speculative_version_delta();
            state
                .apply_changeset_without_supply_validation(&changeset)
                .unwrap_or_else(|e| panic!("seed {seed} step {step}: {e:#}"));
            for (key, entry) in &delta {
                let id: String = if let Some(pid) = key.strip_prefix(b"object_latest:".as_slice()) {
                    let pid = String::from_utf8(pid.to_vec()).unwrap();
                    let pstored = state.load_stored_object_by_any_id(&pid).unwrap();
                    match entry {
                        Some(None) => assert!(
                            pstored.is_none(),
                            "delta tombstones pointer {pid} but apply kept it"
                        ),
                        Some(Some(bytes)) => {
                            let version: u64 = bcs::from_bytes(bytes).unwrap();
                            let actual = pstored
                                .unwrap_or_else(|| {
                                    panic!("delta writes pointer {pid} but apply has nothing")
                                })
                                .1;
                            assert!(
                                actual.version >= version,
                                "pointer {pid}: applied {} < speculative {version}",
                                actual.version
                            );
                        }
                        None => unreachable!(),
                    }
                    continue;
                } else if let Some(rest) = key.strip_prefix(b"objectv:".as_slice()) {
                    let id_bytes = &rest[..rest.len() - 9];
                    String::from_utf8(id_bytes.to_vec()).unwrap()
                } else if let Some(rest) = key.strip_prefix(b"object:".as_slice()) {
                    String::from_utf8(rest.to_vec()).unwrap()
                } else {
                    continue;
                };
                let stored = state.load_stored_object_by_any_id(&id).unwrap();
                match entry {
                    Some(None) => assert!(
                        stored.is_none(),
                        "seed {seed} step {step}: delta tombstones {id} but apply kept it"
                    ),
                    Some(Some(bytes)) => {
                        let expected: StoredObject = bcs::from_bytes(bytes).unwrap();
                        let actual = stored
                            .unwrap_or_else(|| {
                                panic!("seed {seed} step {step}: delta writes {id} but apply has nothing")
                            })
                            .1;
                        assert_eq!(actual.owner, expected.owner, "seed {seed} step {step} {id}");
                        assert_eq!(
                            actual.owner_kind, expected.owner_kind,
                            "seed {seed} step {step} {id}"
                        );
                        assert_eq!(
                            actual.type_name, expected.type_name,
                            "seed {seed} step {step} {id}"
                        );
                        assert_eq!(actual.data, expected.data, "seed {seed} step {step} {id}");
                    }
                    None => unreachable!("delta entries are always Some"),
                }
            }
        }
    }
}

/// Same randomized consistency check for DOF: every add materializes a child
/// object, every remove deletes it, and created objects take every owner kind
/// (address / object / shared / immutable).
#[test]
fn dof_speculative_delta_matches_real_apply_under_random_changesets() {
    fn unique_id(n: u64) -> String {
        crate::common::ids::canonical_object_id(&format!("0x{:064x}", n)).unwrap()
    }

    for seed in 0..6u64 {
        let mut rng = seed.wrapping_mul(0xD1B5_4A32_D192_ED03).wrapping_add(0x2468_ACE0);
        let mut state = StateManager::new_in_memory();
        let parent_addr = test_addr(0x75);
        let parent_id =
            crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();
        let parent = stored_coin(&parent_id, parent_addr, 1_000_000, 1);
        state
            .store
            .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
            .unwrap();
        state
            .store
            .save(&crate::common::keys::object_latest_key(&parent_id), &parent.version)
            .unwrap();
        state.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

        let name_type = "0x2::dynamic_object_field::Wrapper<u64>".to_string();
        let mut live_dof: BTreeMap<u64, (String, Vec<u8>)> = BTreeMap::new();
        let mut owned: Vec<String> = Vec::new();
        let mut next_id = 1u64;

        for step in 0..6 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let mut changeset = ChangeSet::default();
            match (rng >> 33) % 4 {
                0 => {
                    let id = unique_id(seed * 1000 + next_id);
                    next_id += 1;
                    let mut created =
                        created_coin(&id, parent_addr, 10, NEW_OBJECT_VERSION_PLACEHOLDER);
                    match (rng >> 12) % 4 {
                        0 => {
                            created.owner = parent_addr;
                            created.owner_kind = ObjectOwnerKind::object_owner(parent_id.clone());
                        }
                        1 => {
                            created.owner_kind =
                                ObjectOwnerKind::Shared { initial_shared_version: 1 };
                        }
                        2 => created.owner_kind = ObjectOwnerKind::Immutable,
                        _ => {} // AddressOwner(parent_addr) by default
                    }
                    let deletable = created.owner_kind.is_owned();
                    changeset.created_objects.push((id.clone(), created));
                    if deletable {
                        owned.push(id);
                    }
                }
                1 if !owned.is_empty() => {
                    let idx = (rng as usize) % owned.len();
                    let id = owned.swap_remove(idx);
                    changeset.deleted_objects.push(id);
                }
                2 => {
                    let key = rng % 3;
                    if let std::collections::btree_map::Entry::Vacant(slot) = live_dof.entry(key) {
                        let child_id = unique_id(seed * 5000 + next_id);
                        next_id += 1;
                        let child_addr = AccountAddress::from_hex_literal(&child_id).unwrap();
                        let mut value_bytes = child_addr.as_ref().to_vec();
                        value_bytes.extend_from_slice(&(rng >> 8).to_le_bytes());
                        let field_id =
                            kanari_system_natives::dynamic_field::dynamic_field_object_id(
                                &parent_id,
                                &name_type,
                                &key.to_le_bytes(),
                            );
                        let field_addr = AccountAddress::from_hex_literal(&field_id).unwrap();
                        changeset.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
                            parent_id: parent_id.clone(),
                            name_bytes: key.to_le_bytes().to_vec(),
                            name_type: name_type.clone(),
                            value_type: "0x2::coin::Coin<u64>".to_string(),
                            value_bytes: value_bytes.clone(),
                            field_object_version: None,
                        });
                        let mut child =
                            created_coin(&child_id, field_addr, 5, NEW_OBJECT_VERSION_PLACEHOLDER);
                        child.owner_kind = ObjectOwnerKind::object_owner(field_id.clone());
                        changeset.created_objects.push((child_id.clone(), child));
                        slot.insert((child_id, value_bytes));
                    }
                }
                3 => {
                    let key = rng % 3;
                    if let Some((_, value_bytes)) = live_dof.remove(&key) {
                        changeset.removed_dynamic_fields.push(
                            crate::changeset::DynamicFieldRemoval {
                                parent_id: parent_id.clone(),
                                name_bytes: key.to_le_bytes().to_vec(),
                                name_type: name_type.clone(),
                                value_type: Some("0x2::coin::Coin<u64>".to_string()),
                                value_bytes: Some(value_bytes),
                                field_object_version: None,
                            },
                        );
                    }
                }
                _ => {}
            }
            let delta = changeset.speculative_version_delta();
            state
                .apply_changeset_without_supply_validation(&changeset)
                .unwrap_or_else(|e| panic!("seed {seed} step {step}: {e:#}"));
            for (key, entry) in &delta {
                let id: String = if let Some(pid) = key.strip_prefix(b"object_latest:".as_slice()) {
                    let pid = String::from_utf8(pid.to_vec()).unwrap();
                    let pstored = state.load_stored_object_by_any_id(&pid).unwrap();
                    match entry {
                        Some(None) => assert!(
                            pstored.is_none(),
                            "delta tombstones pointer {pid} but apply kept it"
                        ),
                        Some(Some(bytes)) => {
                            let version: u64 = bcs::from_bytes(bytes).unwrap();
                            let actual = pstored
                                .unwrap_or_else(|| {
                                    panic!("delta writes pointer {pid} but apply has nothing")
                                })
                                .1;
                            assert!(
                                actual.version >= version,
                                "pointer {pid}: applied {} < speculative {version}",
                                actual.version
                            );
                        }
                        None => unreachable!(),
                    }
                    continue;
                } else if let Some(rest) = key.strip_prefix(b"objectv:".as_slice()) {
                    let id_bytes = &rest[..rest.len() - 9];
                    String::from_utf8(id_bytes.to_vec()).unwrap()
                } else if let Some(rest) = key.strip_prefix(b"object:".as_slice()) {
                    String::from_utf8(rest.to_vec()).unwrap()
                } else {
                    continue;
                };
                let stored = state.load_stored_object_by_any_id(&id).unwrap();
                match entry {
                    Some(None) => assert!(
                        stored.is_none(),
                        "seed {seed} step {step}: delta tombstones {id} but apply kept it"
                    ),
                    Some(Some(bytes)) => {
                        let expected: StoredObject = bcs::from_bytes(bytes).unwrap();
                        let actual = stored
                            .unwrap_or_else(|| {
                                panic!("seed {seed} step {step}: delta writes {id} but apply has nothing")
                            })
                            .1;
                        assert_eq!(actual.owner, expected.owner, "seed {seed} step {step} {id}");
                        assert_eq!(
                            actual.owner_kind, expected.owner_kind,
                            "seed {seed} step {step} {id}"
                        );
                        assert_eq!(
                            actual.type_name, expected.type_name,
                            "seed {seed} step {step} {id}"
                        );
                        assert_eq!(actual.data, expected.data, "seed {seed} step {step} {id}");
                    }
                    None => unreachable!("delta entries are always Some"),
                }
            }
        }
    }
}

/// The speculative MV delta (used for concurrent execution) must agree with
/// the real apply: every key it writes must be present with the same payload,
/// every key it tombstones must be gone.
#[test]
fn speculative_delta_agrees_with_real_apply() {
    fn check(state: &StateManager, delta: &crate::VersionDelta) {
        for (key, entry) in delta {
            let id: String = if let Some(pid) = key.strip_prefix(b"object_latest:".as_slice()) {
                let pid = String::from_utf8(pid.to_vec()).unwrap();
                let pstored = state.load_stored_object_by_any_id(&pid).unwrap();
                match entry {
                    Some(None) => assert!(
                        pstored.is_none(),
                        "delta tombstones pointer {pid} but apply kept it"
                    ),
                    Some(Some(bytes)) => {
                        let version: u64 = bcs::from_bytes(bytes).unwrap();
                        let actual = pstored
                            .unwrap_or_else(|| {
                                panic!("delta writes pointer {pid} but apply has nothing")
                            })
                            .1;
                        assert!(
                            actual.version >= version,
                            "pointer {pid}: applied {} < speculative {version}",
                            actual.version
                        );
                    }
                    None => unreachable!(),
                }
                continue;
            } else if let Some(rest) = key.strip_prefix(b"objectv:".as_slice()) {
                let id_bytes = &rest[..rest.len() - 9];
                String::from_utf8(id_bytes.to_vec()).unwrap()
            } else if let Some(rest) = key.strip_prefix(b"object:".as_slice()) {
                String::from_utf8(rest.to_vec()).unwrap()
            } else {
                continue;
            };
            let stored = state.load_stored_object_by_any_id(&id).unwrap();
            match entry {
                Some(None) => assert!(stored.is_none(), "delta tombstones {id} but apply kept it"),
                Some(Some(bytes)) => {
                    let expected: StoredObject = bcs::from_bytes(bytes).unwrap();
                    let actual = stored
                        .unwrap_or_else(|| panic!("delta writes {id} but apply has nothing"))
                        .1;
                    assert_eq!(actual.id, expected.id);
                    assert_eq!(actual.owner, expected.owner);
                    assert_eq!(actual.owner_kind, expected.owner_kind);
                    assert_eq!(actual.type_name, expected.type_name);
                    assert_eq!(actual.data, expected.data);
                }
                None => unreachable!("delta entries are always Some"),
            }
        }
    }

    let mut state = StateManager::new_in_memory();
    let parent_addr = test_addr(0x70);
    let parent_id = crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();
    let parent = stored_coin(&parent_id, parent_addr, 1_000_000, 1);
    state
        .store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    state.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    state.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let name_type = "0x2::dynamic_object_field::Wrapper<u64>".to_string();
    let name_bytes = bcs::to_bytes(&1u64).unwrap();
    let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &parent_id,
        &name_type,
        &name_bytes,
    );
    let field_addr = AccountAddress::from_hex_literal(&field_id).unwrap();
    let child_addr = test_addr(0xC0);
    let child_id = crate::common::ids::canonical_object_id(&child_addr.to_hex_literal()).unwrap();
    let mut value_bytes = child_addr.as_ref().to_vec();
    value_bytes.extend_from_slice(&bcs::to_bytes(&7u64).unwrap());

    // DOF add: field object + child object in one changeset.
    let mut add = ChangeSet::default();
    add.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
        parent_id: parent_id.clone(),
        name_bytes: name_bytes.clone(),
        name_type: name_type.clone(),
        value_type: "0x2::coin::Coin<u64>".to_string(),
        value_bytes: value_bytes.clone(),
        field_object_version: None,
    });
    let mut child = created_coin(&child_id, field_addr, 5, 1);
    child.owner_kind = ObjectOwnerKind::object_owner(field_id.clone());
    add.created_objects.push((child_id.clone(), child));
    let add_delta = add.speculative_version_delta();
    state.apply_changeset_without_supply_validation(&add).unwrap();
    check(&state, &add_delta);

    // DOF remove: both the field and the materialized child must be tombstoned.
    let mut remove = ChangeSet::default();
    remove.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
        parent_id: parent_id.clone(),
        name_bytes,
        name_type,
        value_type: Some("0x2::coin::Coin<u64>".to_string()),
        value_bytes: Some(value_bytes),
        field_object_version: None,
    });
    let remove_delta = remove.speculative_version_delta();
    state.apply_changeset_without_supply_validation(&remove).unwrap();
    check(&state, &remove_delta);
    assert!(state.load_stored_object_by_any_id(&field_id).unwrap().is_none());
    assert!(state.load_stored_object_by_any_id(&child_id).unwrap().is_none());
}

#[test]
fn dynamic_field_readded_with_new_value_type_replaces_object() {
    // A Move call that removes a field and re-adds it under the same name
    // with a different value type collapses into a single Add op (the
    // in-transaction cache keeps one entry per field). The value type is not
    // part of the field object identity, so apply must update the object
    // instead of rejecting it as corrupt.
    let mut sm = StateManager::new_in_memory();
    let owner = test_addr(0x53);
    let parent_id = test_object_id(0xDB);
    let parent = stored_coin(&parent_id, owner, 100, 1);
    sm.store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let name_bytes = bcs::to_bytes(&7u64).unwrap();
    let mut first = ChangeSet::default();
    first.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
        parent_id: parent_id.clone(),
        name_bytes: name_bytes.clone(),
        name_type: "u64".to_string(),
        value_type: "u64".to_string(),
        value_bytes: bcs::to_bytes(&2u64).unwrap(),
        field_object_version: None,
    });
    sm.apply_changeset_without_supply_validation(&first).unwrap();

    let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &parent_id,
        "u64",
        &name_bytes,
    );
    let new_value = vec![1u8, 2, 3, 4];
    let mut second = ChangeSet::default();
    second.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
        parent_id: parent_id.clone(),
        name_bytes: name_bytes.clone(),
        name_type: "u64".to_string(),
        value_type: "vector<u8>".to_string(),
        value_bytes: new_value.clone(),
        field_object_version: None,
    });
    sm.apply_changeset_without_supply_validation(&second)
        .expect("re-adding a field with a new value type must replace it, not abort");

    let stored = sm.load_stored_object_by_any_id(&field_id).unwrap().expect("field exists").1;
    assert_eq!(stored.version, 2, "replacement bumps the version");
    assert_eq!(stored.type_name, "0x2::dynamic_field::Field<u64, vector<u8>>");
    let field_addr = AccountAddress::from_hex_literal(&field_id).unwrap();
    let mut expected_data = field_addr.as_ref().to_vec();
    expected_data.extend_from_slice(&name_bytes);
    expected_data.extend_from_slice(&new_value);
    assert_eq!(stored.data, expected_data);
    let owned = sm
        .load_index_list(&object_owned_objects_key(
            &AccountAddress::from_hex_literal(&parent_id).unwrap(),
        ))
        .unwrap();
    assert_eq!(owned, vec![field_id], "the parent index must not gain duplicates");
}

#[test]
fn dynamic_field_parent_may_be_a_nested_uid() {
    // Framework code parents fields on nested UIDs (Bag inside DenyList):
    // the parent address is not a top-level object and that is valid.
    let mut sm = StateManager::new_in_memory();
    let nested_parent = test_object_id(0xD6);
    let mut changeset = ChangeSet::default();
    changeset.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
        parent_id: nested_parent,
        name_bytes: 7u64.to_le_bytes().to_vec(),
        name_type: "u64".to_string(),
        value_type: "u64".to_string(),
        value_bytes: 1u64.to_le_bytes().to_vec(),
        field_object_version: None,
    });

    sm.apply_changeset_without_supply_validation(&changeset)
        .expect("a nested UID parent is legitimate");
}

#[test]
fn dynamic_field_cannot_be_added_to_parent_deleted_in_same_changeset() {
    let mut sm = StateManager::new_in_memory();
    let parent_id = test_object_id(0xD6);
    let parent = stored_coin(&parent_id, test_addr(0x77), 100, 1);
    sm.store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let mut changeset = ChangeSet::default();
    changeset.deleted_objects.push(parent_id.clone());
    changeset.added_dynamic_fields.push(crate::changeset::DynamicFieldWrite {
        parent_id,
        name_bytes: 7u64.to_le_bytes().to_vec(),
        name_type: "u64".to_string(),
        value_type: "u64".to_string(),
        value_bytes: 1u64.to_le_bytes().to_vec(),
        field_object_version: None,
    });

    let err = sm
        .apply_changeset_without_supply_validation(&changeset)
        .expect_err("a field under a parent deleted in the same changeset must be rejected");
    assert!(format!("{err:#}").contains("deleted in this changeset"), "{err:#}");
}

#[test]
fn dof_remove_with_missing_child_object_is_tolerated() {
    let mut sm = StateManager::new_in_memory();
    let parent_addr = test_addr(0xAB);
    let parent_id = crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();
    let parent_obj = stored_coin(&parent_id, parent_addr, 1_000, 1);
    sm.store
        .save(
            &crate::common::keys::object_versioned_key(&parent_id, parent_obj.version),
            &parent_obj,
        )
        .unwrap();
    sm.store
        .save(&crate::common::keys::object_latest_key(&parent_id), &parent_obj.version)
        .unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let name_type = "0x2::dynamic_object_field::Wrapper<u64>".to_string();
    let name_bytes = bcs::to_bytes(&9u64).unwrap();
    let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &parent_id,
        &name_type,
        &name_bytes,
    );
    let field_addr = AccountAddress::from_hex_literal(&field_id).unwrap();

    let child_addr = test_addr(0xDD);
    let child_id = crate::common::ids::canonical_object_id(&child_addr.to_hex_literal()).unwrap();
    let mut value_bytes = child_addr.as_ref().to_vec();
    value_bytes.extend_from_slice(&bcs::to_bytes(&5u64).unwrap());

    let mut field_data = field_addr.as_ref().to_vec();
    field_data.extend_from_slice(&name_bytes);
    field_data.extend_from_slice(&value_bytes);
    let field_type = kanari_system_natives::dynamic_field::dynamic_field_type_name(
        &name_type,
        "0x2::coin::Coin<u64>",
    );

    let field_obj = StoredObject {
        id: field_id.clone(),
        owner: AccountAddress::from_hex_literal(&parent_id).unwrap(),
        owner_kind: ObjectOwnerKind::object_owner(parent_id.clone()),
        type_name: field_type,
        data: field_data,
        version: 1,
    };
    // The child object record is deliberately absent (lost/corrupt state).
    sm.store
        .save(&crate::common::keys::object_versioned_key(&field_id, field_obj.version), &field_obj)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&field_id), &field_obj.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, field_id.clone()).unwrap();
    sm.add_to_index_list(&object_owned_objects_key(&parent_addr), field_id.clone()).unwrap();

    let mut changeset = ChangeSet::default();
    changeset.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
        parent_id: parent_id.clone(),
        name_bytes,
        name_type,
        value_type: Some("0x2::coin::Coin<u64>".to_string()),
        value_bytes: Some(value_bytes),
        field_object_version: None,
    });

    sm.apply_changeset_without_supply_validation(&changeset)
        .expect("removing a DOF whose child record is already gone must not fail");

    assert!(
        sm.load_stored_object_by_any_id(&field_id).unwrap().is_none(),
        "field object must be deleted even when the child is missing"
    );
    assert!(
        sm.load_stored_object_by_any_id(&child_id).unwrap().is_none(),
        "missing child stays absent"
    );
}

#[test]
fn dof_remove_rejects_child_owned_by_other_parent() {
    let mut sm = StateManager::new_in_memory();
    let parent_addr = test_addr(0xAC);
    let parent_id = crate::common::ids::canonical_object_id(&parent_addr.to_hex_literal()).unwrap();
    let parent_obj = stored_coin(&parent_id, parent_addr, 1_000, 1);
    sm.store
        .save(
            &crate::common::keys::object_versioned_key(&parent_id, parent_obj.version),
            &parent_obj,
        )
        .unwrap();
    sm.store
        .save(&crate::common::keys::object_latest_key(&parent_id), &parent_obj.version)
        .unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();

    let name_type = "0x2::dynamic_object_field::Wrapper<u64>".to_string();
    let name_bytes = bcs::to_bytes(&11u64).unwrap();
    let field_id = kanari_system_natives::dynamic_field::dynamic_field_object_id(
        &parent_id,
        &name_type,
        &name_bytes,
    );
    let field_addr = AccountAddress::from_hex_literal(&field_id).unwrap();

    let child_addr = test_addr(0xEE);
    let child_id = crate::common::ids::canonical_object_id(&child_addr.to_hex_literal()).unwrap();
    let mut value_bytes = child_addr.as_ref().to_vec();
    value_bytes.extend_from_slice(&bcs::to_bytes(&6u64).unwrap());

    let mut field_data = field_addr.as_ref().to_vec();
    field_data.extend_from_slice(&name_bytes);
    field_data.extend_from_slice(&value_bytes);
    let field_type = kanari_system_natives::dynamic_field::dynamic_field_type_name(
        &name_type,
        "0x2::coin::Coin<u64>",
    );

    let field_obj = StoredObject {
        id: field_id.clone(),
        owner: AccountAddress::from_hex_literal(&parent_id).unwrap(),
        owner_kind: ObjectOwnerKind::object_owner(parent_id.clone()),
        type_name: field_type,
        data: field_data,
        version: 1,
    };
    // Child claims a different parent: corrupt ownership graph.
    let other_parent_id =
        crate::common::ids::canonical_object_id(&test_addr(0xAD).to_hex_literal()).unwrap();
    let child_obj = StoredObject {
        id: child_id.clone(),
        owner: field_addr,
        owner_kind: ObjectOwnerKind::object_owner(other_parent_id),
        type_name: "0x2::coin::Coin<u64>".to_string(),
        data: value_bytes.clone(),
        version: 1,
    };

    sm.store
        .save(&crate::common::keys::object_versioned_key(&field_id, field_obj.version), &field_obj)
        .unwrap();

    sm.store.save(&crate::common::keys::object_latest_key(&field_id), &field_obj.version).unwrap();
    sm.store
        .save(&crate::common::keys::object_versioned_key(&child_id, child_obj.version), &child_obj)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&child_id), &child_obj.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, field_id.clone()).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, child_id.clone()).unwrap();
    sm.add_to_index_list(&object_owned_objects_key(&parent_addr), field_id.clone()).unwrap();
    sm.add_to_index_list(&object_owned_objects_key(&field_addr), child_id.clone()).unwrap();

    let mut changeset = ChangeSet::default();
    changeset.removed_dynamic_fields.push(crate::changeset::DynamicFieldRemoval {
        parent_id: parent_id.clone(),
        name_bytes,
        name_type,
        value_type: Some("0x2::coin::Coin<u64>".to_string()),
        value_bytes: Some(value_bytes),
        field_object_version: None,
    });

    let err = sm
        .apply_changeset_without_supply_validation(&changeset)
        .expect_err("child owned by a different parent must be rejected");
    assert!(format!("{err:#}").contains("is not owned by field"), "{err:#}");
}

#[test]
fn delete_parent_does_not_delete_recreated_descendant_in_same_changeset() {
    let mut sm = StateManager::new_in_memory();
    let owner = test_addr(0x10);
    let parent_id = test_object_id(0xA1);
    let child_id = test_object_id(0xA2);
    let parent_addr = AccountAddress::from_hex_literal(&parent_id).unwrap();

    let parent = stored_coin(&parent_id, owner, 100, 1);
    let child = StoredObject {
        id: child_id.clone(),
        owner: parent_addr,
        owner_kind: ObjectOwnerKind::object_owner(parent_id.clone()),
        type_name: parent.type_name.clone(),
        data: parent.data.clone(),
        version: 1,
    };
    sm.store
        .save(&crate::common::keys::object_versioned_key(&parent_id, parent.version), &parent)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&parent_id), &parent.version).unwrap();
    sm.store
        .save(&crate::common::keys::object_versioned_key(&child_id, child.version), &child)
        .unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&child_id), &child.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, parent_id.clone()).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, child_id.clone()).unwrap();
    sm.add_owned_object_index(owner, &ObjectOwnerKind::address_owner(&owner), &parent_id).unwrap();
    sm.add_to_index_list(&object_owned_objects_key(&parent_addr), child_id.clone()).unwrap();

    let mut changeset = ChangeSet::default();
    changeset.deleted_objects.push(parent_id.clone());
    // Recreate the child in the same changeset under a normal address owner.
    changeset.created_objects.push((
        child_id.clone(),
        created_coin(&child_id, owner, 55, NEW_OBJECT_VERSION_PLACEHOLDER),
    ));

    sm.apply_changeset_without_supply_validation(&changeset).unwrap();

    assert!(
        sm.load_stored_object_by_any_id(&parent_id).unwrap().is_none(),
        "parent must be deleted"
    );
    let recreated =
        sm.load_stored_object_by_any_id(&child_id).unwrap().expect("recreated child must exist");
    assert_eq!(recreated.1.owner, owner);
    assert!(matches!(recreated.1.owner_kind, ObjectOwnerKind::AddressOwner(_)));
}

#[test]
fn shared_object_cannot_change_owner_kind() {
    let mut sm = StateManager::new_in_memory();
    let owner = test_addr(0x20);
    let obj_id = test_object_id(0xB1);
    let mut obj = stored_coin(&obj_id, owner, 10, 1);
    obj.owner_kind = ObjectOwnerKind::Shared { initial_shared_version: 1 };
    sm.store.save(&crate::common::keys::object_versioned_key(&obj_id, obj.version), &obj).unwrap();
    sm.store.save(&crate::common::keys::object_latest_key(&obj_id), &obj.version).unwrap();
    sm.add_to_index_list(OBJECT_INDEX_KEY, obj_id.clone()).unwrap();

    let mut changeset = ChangeSet::default();
    changeset.created_objects.push((obj_id.clone(), created_coin(&obj_id, owner, 11, 2)));

    let err = sm
        .apply_changeset_without_supply_validation(&changeset)
        .expect_err("shared object must not change owner kind");
    assert!(format!("{err:#}").contains("cannot change owner kind"));
}

#[test]
fn object_owner_mismatch_is_rejected() {
    let mut sm = StateManager::new_in_memory();
    let owner = test_addr(0x30);
    let obj_id = test_object_id(0xC1);
    let wrong_parent = test_addr(0x31);

    let mut created = created_coin(&obj_id, owner, 10, 1);
    created.owner = wrong_parent; // does not match owner_kind parent
    created.owner_kind = ObjectOwnerKind::object_owner(test_object_id(0xC2));

    let mut changeset = ChangeSet::default();
    changeset.created_objects.push((obj_id, created));

    let err = sm
        .apply_changeset_without_supply_validation(&changeset)
        .expect_err("mismatched object owner must be rejected");
    assert!(format!("{err:#}").contains("owner address does not match ObjectOwner parent"));
}
