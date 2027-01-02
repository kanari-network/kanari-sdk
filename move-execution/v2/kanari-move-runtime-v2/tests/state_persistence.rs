use anyhow::Result;
use kanari_move_runtime_v2::changeset::CreatedObject;
use kanari_move_runtime_v2::storage::persistent_store::PersistentStore;
use kanari_move_runtime_v2::{ChangeSet, state::StateManager};
use kanari_types::error::KanariUnwrapExt;
use kanari_types::gas_coin::GAS_COIN;
use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::tempdir;

#[path = "support/common.rs"]
mod common;
use common::apply_and_commit;

/// Test fixture: replace the canonical native `TreasuryCap<KANARI>` object.
fn set_total_supply_for_test(state: &mut StateManager, total_supply: u64) -> Result<()> {
    let cap_type = format!("0x2::coin::TreasuryCap<{}>", GAS_COIN);
    let existing_caps = state.get_objects_by_type(&cap_type)?;
    let mut changeset = ChangeSet::new();
    for (object_id, _) in existing_caps {
        changeset.add_deleted_object(object_id);
    }
    changeset.add_treasury(
        AccountAddress::from_hex_literal("0x1")?,
        GAS_COIN.to_string(),
        total_supply,
    );
    state.apply_changeset_without_supply_validation(&changeset)
}

fn coin_data(amount: u64) -> Vec<u8> {
    let mut data = vec![0u8; 32];
    data.extend_from_slice(&amount.to_le_bytes());
    data
}

fn open_state(db_path: &Path) -> Result<StateManager> {
    let store = Arc::new(PersistentStore::open_with_path(Some(db_path.to_path_buf()))?);
    Ok(StateManager::new(store))
}

#[test]
fn restart_recovery_preserves_native_supply_invariants() -> Result<()> {
    let temp_dir = tempdir()?;
    let db_path: PathBuf = temp_dir.path().join("state-db");
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let bob = AccountAddress::from_hex_literal("0x2222")?;
    let seeded_amount = 1_000u64;
    let transfer_amount = 400u64;

    let mut initial_state = open_state(&db_path)?;
    let base_supply = initial_state.issued_supply_for_token(GAS_COIN)?;
    let expected_total =
        base_supply.checked_add(seeded_amount).invariant("supply must not overflow");
    set_total_supply_for_test(&mut initial_state, expected_total)?;

    let funded_coin = initial_state.create_coin_object(alice, GAS_COIN, seeded_amount)?;
    initial_state.commit()?;
    initial_state.validate_no_lost_tokens()?;
    drop(initial_state);

    let mut reopened_state = open_state(&db_path)?;
    assert_eq!(reopened_state.issued_supply_for_token(GAS_COIN)?, expected_total);
    assert_eq!(reopened_state.resolve_owner_native_balance(alice)?, seeded_amount);
    reopened_state.validate_no_lost_tokens()?;

    // A transfer is an object mutation: spend the funded coin and create two
    // new coins whose amounts sum to the original object balance.
    let mut transfer = ChangeSet::new();
    transfer.deleted_objects.push(funded_coin);
    transfer.created_objects.push((
        "0xaaa1".to_string(),
        CreatedObject {
            owner: alice,
            owner_kind: ObjectOwnerKind::address_owner(&alice),
            uid: None,
            id: None,
            type_name: format!("0x2::coin::Coin<{}>", GAS_COIN),
            data: coin_data(seeded_amount - transfer_amount),
            version: 1,
        },
    ));
    transfer.created_objects.push((
        "0xbbb2".to_string(),
        CreatedObject {
            owner: bob,
            owner_kind: ObjectOwnerKind::address_owner(&bob),
            uid: None,
            id: None,
            type_name: format!("0x2::coin::Coin<{}>", GAS_COIN),
            data: coin_data(transfer_amount),
            version: 1,
        },
    ));
    apply_and_commit(&mut reopened_state, &transfer)?;
    reopened_state.validate_no_lost_tokens()?;
    assert_eq!(reopened_state.issued_supply_for_token(GAS_COIN)?, expected_total);
    assert_eq!(
        reopened_state.resolve_owner_native_balance(alice)?,
        seeded_amount - transfer_amount
    );
    assert_eq!(reopened_state.resolve_owner_native_balance(bob)?, transfer_amount);
    drop(reopened_state);

    let final_state = open_state(&db_path)?;
    assert_eq!(final_state.issued_supply_for_token(GAS_COIN)?, expected_total);
    let alice_balance = final_state.resolve_owner_native_balance(alice)?;
    let bob_balance = final_state.resolve_owner_native_balance(bob)?;
    assert_eq!(
        alice_balance.checked_add(bob_balance).invariant("balance sum must not overflow"),
        seeded_amount
    );
    final_state.validate_no_lost_tokens()?;

    Ok(())
}

#[test]
fn stale_derived_index_rows_do_not_change_object_state() -> Result<()> {
    let temp_dir = tempdir()?;
    let db_path: PathBuf = temp_dir.path().join("state-db");
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let bob = AccountAddress::from_hex_literal("0x2222")?;

    let mut state = open_state(&db_path)?;
    let base_supply = state.issued_supply_for_token(GAS_COIN)?;
    set_total_supply_for_test(&mut state, base_supply + 1_200)?;

    let mut changeset = ChangeSet::new();
    changeset.created_objects.push((
        "0xaaa1".to_string(),
        CreatedObject {
            owner: alice,
            owner_kind: ObjectOwnerKind::address_owner(&alice),
            uid: None,
            id: None,
            type_name: format!("0x2::coin::Coin<{}>", GAS_COIN),
            data: coin_data(500),
            version: 1,
        },
    ));
    changeset.created_objects.push((
        "0xbbb2".to_string(),
        CreatedObject {
            owner: bob,
            owner_kind: ObjectOwnerKind::address_owner(&bob),
            uid: None,
            id: None,
            type_name: format!("0x2::coin::Coin<{}>", GAS_COIN),
            data: coin_data(700),
            version: 1,
        },
    ));
    apply_and_commit(&mut state, &changeset)?;
    state.validate_no_lost_tokens()?;
    let canonical_root_before = state.compute_state_root();
    drop(state);

    let store = PersistentStore::open_with_path(Some(db_path.clone()))?;
    store.save(b"owner_index", &vec!["0xdead".to_string()])?;

    let reopened = open_state(&db_path)?;
    assert_eq!(reopened.issued_supply_for_token(GAS_COIN)?, base_supply + 1_200);
    assert_eq!(reopened.resolve_owner_native_balance(alice)?, 500);
    assert_eq!(reopened.resolve_owner_native_balance(bob)?, 700);
    reopened.validate_no_lost_tokens()?;
    assert_eq!(
        reopened.get_owned_objects(&alice)?,
        vec![kanari_types::object::canonical_object_id("0xaaa1").invariant("valid hex")]
    );
    assert_eq!(
        reopened.get_owned_objects(&bob)?,
        vec![kanari_types::object::canonical_object_id("0xbbb2").invariant("valid hex")]
    );
    assert_eq!(reopened.compute_state_root(), canonical_root_before);

    Ok(())
}
