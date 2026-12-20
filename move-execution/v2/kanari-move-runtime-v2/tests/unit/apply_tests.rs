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
        type_: Some(CoinModule::coin_type(GAS_COIN)),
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
        sm.store.save(&object_key(&source_id), &source).unwrap();
        sm.store.save(&object_key(&gas_id), &gas).unwrap();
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
        let key = object_key(id);
        if let Some(v) = sm.overlay.get(&key) {
            return bcs::from_bytes(v.as_ref().unwrap()).unwrap();
        }
        bcs::from_bytes(&sm.store.load_raw(&key).unwrap().unwrap()).unwrap()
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
        sm.store.save(&object_key(id), &coin).unwrap();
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
            !sm.overlay.contains_key(&object_key(&id)),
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
    sm.store.save(&object_key(&coin_id), &coin).unwrap();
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
}
