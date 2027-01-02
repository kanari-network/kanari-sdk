use super::*;
use crate::common::keys::object_key;
use crate::test_support::{
    coin_object_data, coin_object_data_with_leading_byte, set_native_supply_for_test,
    test_move_package_dir,
};
use kanari_types::error::KanariUnwrapExt;
use kanari_types::layout::{MOVE_U64_BYTES as U64_SIZE, MOVE_UID_BYTES as UID_SIZE};
use kanari_types::transaction::{ObjectOwnerKind, ObjectRef};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Barrier};

fn address_owner(owner: AccountAddress) -> ObjectOwnerKind {
    ObjectOwnerKind::address_owner(&owner)
}

/// An address-owned object with no UID/ID record.
///
/// Every state test builds its objects this way, so the literals collapse into
/// one call: the ownership metadata is derived, not re-stated per test.
fn address_owned_object(
    owner: AccountAddress,
    type_name: String,
    data: Vec<u8>,
    version: u64,
) -> CreatedObject {
    CreatedObject {
        owner,
        owner_kind: address_owner(owner),
        uid: None,
        id: None,
        type_name,
        data,
        version,
    }
}

/// Changeset carrying an immutable `Package` object for one published module.
fn package_object_changeset(publisher: AccountAddress, module_name: &str) -> ChangeSet {
    let mut cs = ChangeSet::new();
    let object_id = format!(
        "0x{}",
        hex::encode(kanari_types::hash::blake3(format!("test-package:{module_name}").as_bytes()))
    );
    let object_address = AccountAddress::from_hex_literal(&object_id)
        .invariant("derived package object id must be valid");
    let data = bcs::to_bytes(&kanari_types::package::Package::new(
        object_address,
        publisher,
        [module_name.to_string()].into_iter().collect(),
    ))
    .invariant("package object must serialize");
    cs.created_objects.push((
        object_id,
        CreatedObject {
            owner: publisher,
            owner_kind: ObjectOwnerKind::Immutable,
            uid: None,
            id: Some(kanari_types::object::IDRecord::new(object_address)),
            type_name: kanari_types::package::PackageModule::type_tag(),
            data,
            version: 0,
        },
    ));
    cs
}

/// Publish a Move test package's root module directly into state.
/// Returns the canonical module address, so object types can be constructed
/// with the exact address embedded in the compiled module.
fn publish_test_module(state: &mut StateManager, package_name: &str) -> Result<String> {
    use crate::move_runtime::move_runtime_tests::compile_test_module;

    let package_dir = test_move_package_dir(package_name)?;
    let (module_id, module_bytes) = compile_test_module(&package_dir)?;
    let module_key =
        crate::common::keys::module_key(module_id.address(), module_id.name().as_str());
    state.store.save(module_key.as_bytes(), &module_bytes)?;
    state.add_to_index_list(b"module_index", module_key)?;
    Ok(module_id.address().to_hex_literal())
}

/// Publish the holder layout used by object-derived locked-supply tests.
fn publish_locked_holder_module(state: &mut StateManager) -> Result<String> {
    publish_test_module(state, "locked_holder")
}

/// BCS payload of `Vault<T> { id, funds: Option<Coin<T>> }`.
fn locked_vault_data(uid: [u8; UID_SIZE], coin_data: &[u8]) -> Vec<u8> {
    let mut data = uid.to_vec();
    data.push(1u8); // Option::some is a one-element vector
    data.extend_from_slice(coin_data);
    data
}

/// BCS payload of `Mixed<T>` with primitive fields before `Coin<T>`.
fn locked_mixed_data(uid: [u8; UID_SIZE], coin_data: &[u8]) -> Vec<u8> {
    let mut data = uid.to_vec();
    data.push(1u8);
    data.push(7u8);
    data.extend_from_slice(&0x1234u16.to_le_bytes());
    data.extend_from_slice(&0x89abcdefu32.to_le_bytes());
    data.extend_from_slice(coin_data);
    data
}

#[test]
fn new_state_stamps_schema_version_and_refuses_legacy_stores() -> Result<()> {
    use kanari_types::address::GenesisAddresses;

    // A fresh store is stamped with the current (v2) schema version.
    let state = StateManager::new_in_memory();
    assert_eq!(state.load_internal::<u32>(RUNTIME_STATE_SCHEMA_KEY)?, Some(2));

    // Unknown schema versions refuse to boot.
    state.store.save(RUNTIME_STATE_SCHEMA_KEY, &999u32)?;
    let refused = StateManager::try_new_with_genesis_addresses(
        state.store.clone(),
        GenesisAddresses::canonical(),
    );
    assert!(refused.is_err());

    // Legacy v1 stores are refused too (no migration/fallback: rebuild DB).
    state.store.save(RUNTIME_STATE_SCHEMA_KEY, &1u32)?;
    let refused_v1 = StateManager::try_new_with_genesis_addresses(
        state.store.clone(),
        GenesisAddresses::canonical(),
    );
    assert!(refused_v1.is_err());
    Ok(())
}

#[test]
fn move_resource_writes_are_rejected_before_state_mutation() {
    let mut state = StateManager::new_in_memory();
    let mut changeset = ChangeSet::new();
    changeset.record_move_write(b"resource:0x1:0x1::audit::Resource".to_vec(), Some(vec![1, 2, 3]));

    let error = state.apply_changeset_without_supply_validation(&changeset).unwrap_err();
    assert!(error.to_string().contains("object-only state"));
    assert_eq!(state.store.load::<Vec<u8>>(b"resource:0x1:0x1::audit::Resource").unwrap(), None);
}

#[test]
fn concurrent_rocksdb_state_initialization_runs_genesis_once() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let db_path = temp_dir.path().join("state");
    let Ok(first_store) = PersistentStore::open_with_path(Some(db_path.clone())) else {
        return Ok(());
    };
    let second_store = PersistentStore::open_with_path(Some(db_path))?;
    let first_store = Arc::new(first_store);
    let second_store = Arc::new(second_store);
    assert!(
        Arc::ptr_eq(
            &first_store.get_db().expect("RocksDB store must expose DB"),
            &second_store.get_db().expect("RocksDB store must expose DB"),
        ),
        "test requires two PersistentStore wrappers for the same RocksDB handle"
    );
    let barrier = Arc::new(Barrier::new(2));
    let mut initializers = Vec::new();

    for store in [first_store.clone(), second_store] {
        let barrier = barrier.clone();
        initializers.push(std::thread::spawn(move || -> Result<u64> {
            barrier.wait();
            StateManager::try_new(store)?.issued_supply_for_token(GAS_COIN)
        }));
    }

    let supplies = initializers
        .into_iter()
        .map(|initializer| initializer.join().expect("initializer thread panicked"))
        .collect::<Result<Vec<_>>>()?;
    assert!(supplies.iter().all(|supply| *supply > 0));
    assert_eq!(supplies[0], supplies[1]);
    assert_eq!(
        first_store.load::<bool>(GENESIS_INITIALIZED_KEY)?,
        None,
        "genesis identity derives from canonical objects/modules evidence, not a persisted marker"
    );

    let reopened = StateManager::try_new(first_store)?;
    assert_eq!(reopened.issued_supply_for_token(GAS_COIN)?, supplies[0]);
    Ok(())
}

#[test]
fn access_versions_reject_stale_snapshot_and_survive_commit() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    let mut changeset = ChangeSet::new();
    let key = b"system:0x1::test::R".to_vec();
    changeset.record_move_write(key.clone(), Some(vec![1, 2, 3]));
    let access = changeset.deterministic_access_set();
    let before = state.access_version_snapshot();

    state.apply_changeset_without_supply_validation(&changeset)?;
    assert!(!state.validate_access_snapshot(&before, &access));
    let after = state.capture_access_versions(&access);
    assert_eq!(after.get(&key), Some(&1));

    // The counter survives commit in-process (commit does not reset it);
    // it is simply never persisted for the next process.
    state.commit()?;
    assert_eq!(state.capture_access_versions(&access).get(&key), Some(&1));
    Ok(())
}

#[test]
fn advance_access_versions_for_keys_dedupes_and_increments_once_per_epoch() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let store = Arc::new(PersistentStore::open_with_path(Some(temp_dir.path().join("state")))?);
    let mut state = StateManager::try_new(store.clone())?;
    let key = b"object:0xabc".to_vec();

    state.advance_access_versions_for_keys(vec![key.clone(), key.clone(), key.clone()])?;
    assert_eq!(state.access_version_snapshot().get(&key), Some(&1));

    // Repeating the same key in a later batch should increment once more.
    state.advance_access_versions_for_keys(vec![key.clone(), key.clone()])?;
    assert_eq!(state.access_version_snapshot().get(&key), Some(&2));

    // Counters are execution-local: commit persists nothing and a reopen
    // starts from an empty map at epoch 0.
    state.commit()?;
    assert!(store.load::<u64>(b"runtime:state_access_epoch")?.is_none());
    let reopened = StateManager::try_new(store)?;
    assert_eq!(reopened.access_version_snapshot().get(&key), None);
    Ok(())
}

#[test]
fn object_access_versions_reset_on_reopen() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    let key = b"object:0xabc".to_vec();
    let mut access = StateAccessSet::default();
    access.writes.insert(key.clone());

    state.advance_access_versions(&access)?;
    assert_eq!(state.capture_access_versions(&access).get(&key), Some(&1));

    let store = state.store();
    state.commit()?;
    let reopened = StateManager::try_new(store)?;
    assert_eq!(reopened.capture_access_versions(&access).get(&key), Some(&0));
    Ok(())
}

#[test]
fn access_versions_only_invalidate_keys_that_changed() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    let snapshot = state.access_version_snapshot();
    let mut write_a = ChangeSet::new();
    write_a.record_move_write(b"system:a".to_vec(), Some(vec![1]));
    let mut read_a = ChangeSet::new();
    read_a.record_resolver_reads([b"system:a".to_vec()]);
    let mut read_b = ChangeSet::new();
    read_b.record_resolver_reads([b"system:b".to_vec()]);

    state.apply_changeset_without_supply_validation(&write_a)?;

    assert!(!state.validate_access_snapshot(&snapshot, &read_a.deterministic_access_set()));
    assert!(state.validate_access_snapshot(&snapshot, &read_b.deterministic_access_set()));
    Ok(())
}

#[test]
fn access_versions_are_execution_local_and_not_persisted() -> Result<()> {
    // Access-version counters are snapshot bookkeeping for in-process
    // speculative execution only: nothing is persisted, a restart starts
    // at epoch 0, and legacy batch keys in old stores are ignored rather
    // than replayed (or failing startup).
    let mut state = StateManager::new_in_memory();
    let mut cs = ChangeSet::new();
    cs.record_move_write(b"system:a".to_vec(), Some(vec![1]));
    state.apply_changeset_without_supply_validation(&cs)?;
    assert!(state.access_epoch() > 0);

    let store = state.store();
    let mut key = b"runtime:state_access_version_batch:".to_vec();
    key.extend_from_slice(&99u64.to_be_bytes());
    store.apply_raw_changes(&[(key, vec![0x80])], &[])?;

    let reopened = StateManager::try_new(store)?;
    assert_eq!(reopened.access_epoch(), 0);
    Ok(())
}

#[test]
fn owner_addresses_ignores_malformed_derived_index_entries() -> Result<()> {
    // Derived indexes are recomputed from live objects and never read
    // from persisted/overlay lists, so a malformed stored entry cannot
    // poison owner resolution.
    let mut state = StateManager::new_in_memory();
    state.save_internal(OWNER_INDEX_KEY, &vec!["not-an-address".to_string()])?;

    let owners = state.owner_addresses()?;
    assert!(!owners.is_empty(), "genesis owners must still resolve");
    Ok(())
}

#[test]
fn query_objects_ignores_stale_object_index_entries() -> Result<()> {
    // A stale persisted/overlay object_index entry naming a nonexistent
    // object is ignored: query results derive from live objects only.
    let mut state = StateManager::new_in_memory();
    state.save_internal(b"object_index", &vec!["0xdead".to_string()])?;

    let objects = state.query_objects(None, None, None, None, None)?;
    assert!(!objects.is_empty(), "genesis objects must be queryable");
    let dead = crate::common::ids::canonical_object_id("0xdead").expect("valid address");
    assert!(
        objects.iter().all(|(id, _)| *id != dead),
        "stale index entry must not surface in query results"
    );
    Ok(())
}

#[test]
fn query_objects_paged_caps_the_scan_and_walks_by_cursor() -> Result<()> {
    let state = StateManager::new_in_memory();
    let all = state.query_objects(None, None, None, None, None)?;
    assert!(all.len() > 2, "need at least three genesis objects to page");

    // A limit stops the scan early.
    let ids = |objects: &[(String, crate::changeset::CreatedObject)]| {
        objects.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>()
    };
    let first_page = state.query_objects_paged(None, None, None, None, None, Some(2), None)?;
    assert_eq!(first_page.len(), 2);
    assert_eq!(ids(&first_page), ids(&all[..2]));

    // The cursor (last id of the page) resumes exactly after it.
    let cursor = first_page.last().map(|(id, _)| id.clone()).unwrap();
    let second_page =
        state.query_objects_paged(None, None, None, None, None, Some(2), Some(&cursor))?;
    assert_eq!(ids(&second_page), ids(&all[2..all.len().min(4)]));
    assert!(
        second_page.iter().all(|(id, _)| *id != cursor),
        "the cursor entry must not be repeated"
    );

    // A limit of 1 never materializes more than one object.
    let single = state.query_objects_paged(None, None, None, None, None, Some(1), None)?;
    assert_eq!(single.len(), 1);
    Ok(())
}

#[test]
fn collection_indexes_derive_from_live_objects_without_persisting() -> Result<()> {
    // Collection membership derives from the `collection` address embedded
    // in each KRC-721 `Nft` object (BCS offset 32..64, after the UID) —
    // the same value `MintLog` events carried. Nothing is persisted.
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let collection_id = format!("0x{}", "ab".repeat(32));
    let nft_id = format!("0x{}", "cd".repeat(32));
    let standalone_nft_id = format!("0x{}", "ef".repeat(32));
    let collection_addr = AccountAddress::from_hex_literal(&collection_id)?;

    // Well-formed BCS payloads (supply validation decodes holders strictly):
    // Collection = UID, name, description, banner_url, website_url, creator,
    // max_supply. Nft = UID, collection, number, name, description,
    // image_url, attributes.
    let mut collection_data = vec![0x33u8; 32];
    collection_data.extend_from_slice(&bcs::to_bytes("Test Collection").unwrap());
    collection_data.extend_from_slice(&bcs::to_bytes("").unwrap());
    collection_data.extend_from_slice(&bcs::to_bytes("").unwrap());
    collection_data.extend_from_slice(&bcs::to_bytes("").unwrap());
    collection_data.extend_from_slice(owner.as_ref());
    collection_data.extend_from_slice(&bcs::to_bytes(&1000u64).unwrap());

    let make_nft_data = |uid_byte: u8, collection: &AccountAddress, number: u64| {
        let mut data = vec![uid_byte; 32];
        data.extend_from_slice(collection.as_ref());
        data.extend_from_slice(&bcs::to_bytes(&number).unwrap());
        data.extend_from_slice(&bcs::to_bytes("Test NFT").unwrap());
        data.push(0); // description: None
        data.push(0); // image_url: None
        data.push(0); // attributes: empty VecMap
        data
    };
    let nft_data = make_nft_data(0x11, &collection_addr, 7);
    let standalone_data = make_nft_data(0x22, &AccountAddress::ZERO, 0);

    let mut state = StateManager::new_in_memory();
    // Simulate a boot-time index populate (supply scan) before the
    // collection exists: the collection keys must not freeze into the
    // cache at their pre-publish (empty) snapshot.
    let _ = state.load_index_set_cached(OBJECT_INDEX_KEY)?;
    let mut changeset = ChangeSet::new();
    changeset.created_objects.push((
        collection_id.clone(),
        address_owned_object(owner, "0x2::collection::Collection".to_string(), collection_data, 0),
    ));
    changeset.created_objects.push((
        nft_id.clone(),
        address_owned_object(owner, "0x2::krc_721::Nft".to_string(), nft_data, 0),
    ));
    changeset.created_objects.push((
        standalone_nft_id,
        address_owned_object(owner, "0x2::krc_721::Nft".to_string(), standalone_data, 0),
    ));
    state.apply_changeset(&changeset)?;

    assert!(state.try_get_all_collection_ids()?.contains(&collection_id));
    assert_eq!(state.try_get_collection_nft_ids(&collection_id)?, vec![nft_id.clone()]);
    assert!(state.try_get_collection_nft_ids(&format!("0x{}", "00".repeat(32)))?.is_empty());

    state.commit()?;
    assert!(state.store.load_raw(b"nft_collection_index")?.is_none());
    assert!(
        state
            .store
            .load_raw(&format!("collection_members:{collection_id}").into_bytes())?
            .is_none()
    );
    assert!(state.try_get_all_collection_ids()?.contains(&collection_id));
    assert_eq!(state.try_get_collection_nft_ids(&collection_id)?, vec![nft_id]);
    Ok(())
}

#[test]
fn collection_derivation_fails_closed_on_truncated_nft() -> Result<()> {
    // A truncated KRC-721 `Nft` payload is corruption: derivation must error
    // rather than silently omit the object from collection membership.
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let nft_id = format!("0x{}", "cd".repeat(32));

    let mut state = StateManager::new_in_memory();
    let mut changeset = ChangeSet::new();
    changeset.created_objects.push((
        nft_id,
        address_owned_object(owner, "0x2::krc_721::Nft".to_string(), vec![0u8; 10], 0),
    ));
    // Bypass supply validation (which would reject the holder decode first)
    // so the derivation path itself is what must fail closed; it runs during
    // apply's index verification.
    let error =
        state.apply_changeset_without_supply_validation_with_audit(&mut changeset).unwrap_err();
    assert!(error.to_string().contains("Malformed KRC-721 Nft object"), "{error:#}");
    Ok(())
}

#[test]
fn speculative_state_clone_shares_overlay_until_first_write() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    state.save_internal(b"shared:key", &vec![1u8, 2, 3])?;

    let mut candidate = state.clone();
    assert!(Arc::ptr_eq(&state.overlay, &candidate.overlay));

    candidate.save_internal(b"candidate:key", &vec![9u8])?;
    assert!(!Arc::ptr_eq(&state.overlay, &candidate.overlay));
    assert_eq!(state.overlay.len(), 1);
    assert_eq!(candidate.overlay.len(), 2);
    assert_eq!(state.load_internal::<Vec<u8>>(b"candidate:key")?, None);
    assert_eq!(candidate.load_internal::<Vec<u8>>(b"shared:key")?, Some(vec![1u8, 2, 3]));
    Ok(())
}

#[test]
fn access_version_overflow_rejects_changeset_without_partial_state() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    let key = b"system:overflow".to_vec();
    Arc::make_mut(&mut state.access_versions).insert(key.clone(), u64::MAX);
    let root_before = state.try_compute_state_root()?;
    let overlay_before = state.overlay.clone();
    let mut changeset = ChangeSet::new();
    changeset.record_move_write(key.clone(), Some(vec![7, 8, 9]));

    let error = state.apply_changeset(&changeset).unwrap_err();

    assert!(error.to_string().contains("State access version overflow"));
    assert_eq!(state.try_compute_state_root()?, root_before);
    assert_eq!(state.overlay, overlay_before);
    assert_eq!(state.access_versions.get(&key), Some(&u64::MAX));
    Ok(())
}

#[test]
fn state_root_fails_closed_when_canonical_index_is_corrupt() -> Result<()> {
    let state = StateManager::new_in_memory();
    state.store.apply_raw_changes(&[(b"module_index".to_vec(), vec![0x80])], &[])?;

    assert!(state.try_compute_state_root().is_err());
    assert!(state.try_canonical_state_snapshot().is_err());
    Ok(())
}

#[test]
fn supply_validation_fails_closed_when_native_treasury_is_corrupt() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    let cap_type = CoinModule::treasury_cap_type(GAS_COIN);
    let caps = state.query_objects(None, None, Some(&cap_type), None, None)?;
    let (object_id, cap) = caps.into_iter().next().require("native TreasuryCap object")?;
    // Corrupt the versioned object entry (versioned-only layout).
    let corrupt = StoredObject {
        id: object_id.clone(),
        owner: cap.owner,
        owner_kind: cap.owner_kind,
        type_name: cap.type_name,
        data: vec![0x80],
        version: cap.version,
    };
    state.save_internal(
        &crate::common::keys::object_versioned_key(&object_id, cap.version),
        &corrupt,
    )?;

    assert!(state.validate_supply_invariants().is_err());
    Ok(())
}

#[test]
fn commit_with_raw_update_persists_checkpoint_marker_with_state_overlay() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    state.save_internal(b"test:state", &7u64)?;
    state.commit_with_raw_update(b"test:marker".to_vec(), bcs::to_bytes(&vec![9u8, 9])?)?;

    assert_eq!(state.store.load::<u64>(b"test:state")?, Some(7));
    assert_eq!(state.store.load::<Vec<u8>>(b"test:marker")?, Some(vec![9, 9]));
    Ok(())
}

#[test]
fn move_writes_commit_with_canonical_state_and_update_module_index() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    let module_key = b"module:0x42:test".to_vec();
    let module_bytes = vec![1, 2, 3, 4];
    let mut changeset = ChangeSet::new();
    changeset.record_move_write(module_key.clone(), Some(module_bytes.clone()));

    state.apply_changeset(&changeset)?;
    assert_eq!(state.load_internal::<Vec<u8>>(&module_key)?, Some(module_bytes));
    assert!(state.load_index_list(b"module_index")?.contains(&"module:0x42:test".to_string()));

    changeset = ChangeSet::new();
    changeset.record_move_write(module_key.clone(), None);
    state.apply_changeset(&changeset)?;
    assert_eq!(state.load_internal::<Vec<u8>>(&module_key)?, None);
    assert!(!state.load_index_list(b"module_index")?.contains(&"module:0x42:test".to_string()));
    Ok(())
}

#[test]
fn expected_object_indexes_for_keys_matches_full_for_requested_keys() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    let owner_a = AccountAddress::from_hex_literal(
        "0x00000000000000000000000000000000000000000000000000000000000000aa",
    )
    .invariant("test owner A must parse");
    let owner_b = AccountAddress::from_hex_literal(
        "0x00000000000000000000000000000000000000000000000000000000000000bb",
    )
    .invariant("test owner B must parse");
    let owner_empty = AccountAddress::from_hex_literal(
        "0x00000000000000000000000000000000000000000000000000000000000000cc",
    )
    .invariant("test owner C must parse");

    // A published Package object (PACKAGE/MODULE index contributions) plus a
    // plain object for a second owner, on top of the genesis objects.
    state.apply_changeset(&package_object_changeset(owner_a, "mymod"))?;
    let b_id = format!("0x{}", hex::encode([0xbb_u8; 32]));
    state.save_internal(
        &object_key(&b_id),
        &StoredObject {
            id: b_id,
            owner: owner_b,
            owner_kind: address_owner(owner_b),
            type_name: "0x42::test::Thing".to_string(),
            data: vec![1, 2, 3],
            version: 1,
        },
    )?;

    // Overlay update over a store object plus an overlay tombstone over
    // another, so the merge paths (not just pure inserts) are exercised.
    let genesis_ids: Vec<String> =
        state.query_objects(None, None, None, None, None)?.into_iter().map(|(id, _)| id).collect();
    assert!(genesis_ids.len() >= 2, "genesis state must provide update/tombstone targets");
    let updated_id = genesis_ids[0].clone();
    let mut updated =
        state.read_stored_object(&updated_id)?.expect("genesis object must be readable");
    updated.version = updated.version.saturating_add(1);
    state.save_internal(&object_key(&updated_id), &updated)?;
    Arc::make_mut(&mut state.overlay).insert(object_key(&genesis_ids[1]), None);

    let full = state.expected_object_indexes_for_keys(None)?;
    let wanted: ahash::AHashSet<Vec<u8>> = [
        b"object_index".to_vec(),
        b"owner_index".to_vec(),
        b"package_index".to_vec(),
        b"module_index".to_vec(),
        crate::common::keys::owned_objects_key(&owner_a),
        crate::common::keys::owned_objects_key(&owner_empty),
    ]
    .into_iter()
    .collect();
    let filtered = state.expected_object_indexes_for_keys(Some(&wanted))?;
    for key in &wanted {
        assert_eq!(filtered.get(key), full.get(key), "filtered/full mismatch for key");
    }
    assert!(filtered.keys().all(|key| wanted.contains(key)));

    // Every key the full scan produces (including genesis-derived ones) must
    // be reproduced exactly by a single-key filtered scan.
    for key in full.keys() {
        let single: ahash::AHashSet<Vec<u8>> = [key.clone()].into_iter().collect();
        let one = state.expected_object_indexes_for_keys(Some(&single))?;
        assert_eq!(one.get(key), full.get(key));
    }

    // The vector collector behind the expected indexes must enumerate
    // exactly the same live objects as the shared storage enumeration
    // (genesis store objects plus this test's overlay writes).
    let view: crate::StateViewRef =
        std::sync::Arc::new(crate::OverlayStateView::new(state.overlay.clone()));
    let live = crate::storage::state_view::live_objects(&state.store, Some(&view))?;
    let collected: BTreeMap<_, _> = state.collect_live_objects_vec()?.into_iter().collect();
    assert_eq!(collected.len(), live.len());
    for (id, object) in &collected {
        let live_object = live.get(id).expect("collected id must exist in live objects");
        assert_eq!(object.id, live_object.id);
        assert_eq!(object.owner, live_object.owner);
        assert_eq!(object.owner_kind, live_object.owner_kind);
        assert_eq!(object.type_name, live_object.type_name);
        assert_eq!(object.data, live_object.data);
        assert_eq!(object.version, live_object.version);
    }
    Ok(())
}

#[test]
fn expected_indexes_for_keys_covers_object_owned_and_collection_members() -> Result<()> {
    // The filtering optimization must not lose the `ObjectOwner` child
    // index or `collection_members:` derivations: those branches build
    // their wanted-set from owner addresses / collection keys rather than
    // the global keys the original test exercised.
    let parent = AccountAddress::from_hex_literal(
        "0x00000000000000000000000000000000000000000000000000000000000000a1",
    )
    .invariant("parent must parse");
    let collection_id = format!("0x{}", "ab".repeat(32));
    let collection_addr = AccountAddress::from_hex_literal(&collection_id)?;
    let parent_id = crate::common::ids::object_id_for_address(&parent);

    let mut state = StateManager::new_in_memory();

    // Child object owned by another object.
    let child_id = format!("0x{}", "12".repeat(32));
    state.save_object_record(&StoredObject {
        id: child_id.clone(),
        owner: parent,
        owner_kind: ObjectOwnerKind::ObjectOwner(parent_id.clone()),
        type_name: "0x42::test::Child".to_string(),
        data: vec![9],
        version: 1,
    })?;

    // Shared object: must appear in object_index but in no owner list.
    let shared_id = format!("0x{}", "34".repeat(32));
    state.save_object_record(&StoredObject {
        id: shared_id.clone(),
        owner: parent,
        owner_kind: ObjectOwnerKind::Shared { initial_shared_version: 1 },
        type_name: "0x42::test::SharedThing".to_string(),
        data: vec![9],
        version: 1,
    })?;

    // KRC-721 Nft in a non-zero collection: contributes a
    // `collection_members:<id>` entry derived from the embedded address.
    let owner = parent;
    let nft_id = format!("0x{}", "cd".repeat(32));
    let mut nft_data = vec![0x11u8; 32];
    nft_data.extend_from_slice(collection_addr.as_ref());
    nft_data.extend_from_slice(&bcs::to_bytes(&7u64)?);
    nft_data.extend_from_slice(&bcs::to_bytes("Test NFT")?);
    nft_data.push(0);
    nft_data.push(0);
    nft_data.push(0);
    state.save_object_record(&StoredObject {
        id: nft_id.clone(),
        owner,
        owner_kind: address_owner(owner),
        type_name: "0x2::krc_721::Nft".to_string(),
        data: nft_data,
        version: 1,
    })?;

    let full = state.expected_object_indexes_for_keys(None)?;
    let child_key = crate::common::keys::object_owned_objects_key(&parent);
    let members_key = crate::common::keys::collection_members_key(&collection_id);
    assert_eq!(
        full.get(&child_key).expect("full scan must contain object-owned child index"),
        &BTreeSet::from([child_id.clone()]),
    );
    assert_eq!(
        full.get(&members_key).expect("full scan must contain collection members"),
        &BTreeSet::from([nft_id.clone()]),
    );
    assert!(
        full.get(b"object_index".as_slice()).expect("object index").contains(&shared_id),
        "shared object must be in object_index"
    );

    // Single-key filtered scans for the two derived keys, plus an
    // address-owner key that must NOT capture the child/shared objects.
    for key in [&child_key, &members_key] {
        let single: ahash::AHashSet<Vec<u8>> = [key.clone()].into_iter().collect();
        let one = state.expected_object_indexes_for_keys(Some(&single))?;
        assert_eq!(
            one.get(key.as_slice()),
            full.get(key.as_slice()),
            "filtered/full mismatch for key"
        );
        assert!(one.keys().all(|k| *k == **key), "filtered scan leaked other keys");
    }
    let parent_owned: ahash::AHashSet<Vec<u8>> =
        [crate::common::keys::owned_objects_key(&parent)].into_iter().collect();
    let filtered = state.expected_object_indexes_for_keys(Some(&parent_owned))?;
    let parent_owned_set = filtered
        .get(&crate::common::keys::owned_objects_key(&parent))
        .expect("filtered scan must contain the requested owner key");
    assert!(parent_owned_set.contains(&nft_id), "address-owned Nft must be listed for its owner");
    assert!(
        !parent_owned_set.contains(&child_id),
        "object-owned child must not leak into the address-owner list"
    );
    assert!(
        !parent_owned_set.contains(&shared_id),
        "shared object must not leak into the address-owner list"
    );
    Ok(())
}

#[test]
fn collect_live_objects_vec_selects_pointer_version() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    let owner = AccountAddress::from_hex_literal(
        "0x00000000000000000000000000000000000000000000000000000000000000dd",
    )
    .invariant("test owner must parse");
    let canonical_id = format!("0x{}abc", "0".repeat(61));
    let short_id = "0xabc";
    assert_eq!(
        kanari_types::object::canonical_object_id(short_id).as_deref(),
        Some(canonical_id.as_str())
    );

    let object = |version: u64, data: Vec<u8>| StoredObject {
        id: canonical_id.clone(),
        owner,
        owner_kind: address_owner(owner),
        type_name: "0x42::test::Thing".to_string(),
        data,
        version,
    };
    // Versioned layout: two historical versions exist in the overlay and
    // the latest pointer names v2, which must be the collected live object
    // (the short spelling only proves both ids canonicalize identically).
    let _ = short_id;
    let overlay = std::sync::Arc::make_mut(&mut state.overlay);
    overlay.insert(
        crate::common::keys::object_versioned_key(&canonical_id, 1),
        Some(bcs::to_bytes(&object(1, vec![1]))?),
    );
    overlay.insert(
        crate::common::keys::object_versioned_key(&canonical_id, 2),
        Some(bcs::to_bytes(&object(2, vec![2]))?),
    );
    overlay
        .insert(crate::common::keys::object_latest_key(&canonical_id), Some(bcs::to_bytes(&2u64)?));

    let collected = state.collect_live_objects_vec()?;
    assert_eq!(collected.iter().filter(|(id, _)| id == &canonical_id).count(), 1);
    let found = collected
        .iter()
        .find(|(id, _)| id == &canonical_id)
        .expect("canonical id must be collected");
    assert_eq!(found.1.version, 2);
    assert_eq!(found.1.data, vec![2]);

    let view: crate::StateViewRef =
        std::sync::Arc::new(crate::OverlayStateView::new(state.overlay.clone()));
    let live = crate::storage::state_view::live_objects(&state.store, Some(&view))?;
    assert_eq!(live.get(&canonical_id).expect("live map must contain canonical id").version, 2);
    Ok(())
}

#[test]
fn smt_diagnostics_are_read_only_and_full_audit_is_explicit() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let store = Arc::new(PersistentStore::open_with_path(Some(temp_dir.path().join("state")))?);
    let state = StateManager::try_new(store)?;

    let status = state.smt_diagnostics(false)?;
    assert!(!status.enabled);
    assert!(!status.audit_requested);
    assert!(!status.audit_performed);
    assert!(status.persisted_root.is_none());
    assert!(status.persisted_leaf_count.is_none());
    assert!(status.consistent.is_none());
    assert_eq!(status.overlay_updates + status.overlay_deletes, status.overlay_entries);
    assert_eq!(status.effective_root, hex::encode(state.compute_state_root()));

    let audited = state.smt_diagnostics(true)?;
    assert!(audited.audit_requested);
    assert!(!audited.audit_performed);
    assert_eq!(audited.consistent, None);
    assert!(audited.consistency_error.is_none());
    assert!(audited.persisted_leaf_count.is_none());
    assert_eq!(audited.persisted_root, None);

    Ok(())
}

#[test]
fn native_object_supply_overflow_is_rejected_without_mutating_state() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0xdead")?;
    let mut state = StateManager::new_in_memory();
    let base_visible = state.token_supply_summary(GAS_COIN)?.wallet_visible_supply;
    let remaining = u64::MAX.checked_sub(base_visible).invariant("genesis supply must fit u64");
    set_native_supply_for_test(&mut state, u64::MAX)?;
    // Seed up to u64::MAX without overflowing the object-derived supply index.
    state.create_coin_object(owner, GAS_COIN, remaining)?;
    let root_before = state.compute_state_root();
    let balance_before = state.resolve_owner_native_balance(owner)?;

    // One more Mist would overflow the canonical object total. The validator
    // must reject it atomically without touching live state.
    let mut changeset = ChangeSet::new();
    changeset.created_objects.push((
        "0x0000000000000000000000000000000000000000000000000000000000000001".to_string(),
        address_owned_object(
            owner,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0x01; UID_SIZE], 1),
            1,
        ),
    ));
    let error = state.apply_changeset(&changeset).unwrap_err();

    assert!(error.to_string().contains("overflow"), "unexpected error: {}", error);
    assert_eq!(state.compute_state_root(), root_before);
    assert_eq!(state.resolve_owner_native_balance(owner)?, balance_before);
    Ok(())
}

#[test]
fn identical_system_clock_replay_does_not_increment_object_version() -> Result<()> {
    let clock_addr = crate::common::ids::derive_genesis_object_id(
        kanari_types::genesis::GenesisModule::CLOCK_TX_HASH_SEED,
    )?;
    let clock_id = crate::common::ids::object_id_for_address(&clock_addr);
    let clock_data = coin_object_data([0xAA; UID_SIZE], 7u64);

    let mut prologue = ChangeSet::new();
    prologue.created_objects.push((
        clock_id.to_string(),
        CreatedObject {
            owner: AccountAddress::ZERO,
            owner_kind: ObjectOwnerKind::Shared { initial_shared_version: 1 },
            uid: None,
            id: None,
            type_name: "0x2::clock::Clock".to_string(),
            data: clock_data,
            version: 1,
        },
    ));

    let mut state = StateManager::new_in_memory();
    state.apply_changeset(&prologue)?;
    let root_after_first_apply = state.compute_state_root();
    let version_after_first_apply =
        state.get_object(&clock_id)?.invariant("clock must exist after first prologue").version;

    state.apply_changeset(&prologue)?;

    assert_eq!(state.compute_state_root(), root_after_first_apply);
    assert_eq!(
        state.get_object(&clock_id)?.invariant("clock must exist after replay").version,
        version_after_first_apply,
        "replaying the same clock timestamp must not change its version"
    );

    let mut next_prologue = prologue.clone();
    next_prologue.created_objects[0].1.data[UID_SIZE..].copy_from_slice(&8u64.to_le_bytes());
    state.apply_changeset(&next_prologue)?;
    assert_eq!(
        state.get_object(&clock_id)?.invariant("clock must exist after the next timestamp").version,
        version_after_first_apply + 1,
        "a new clock timestamp must advance the object version exactly once"
    );
    Ok(())
}

#[test]
fn genesis_seeds_dev_wallet_with_single_native_gas_coin() -> Result<()> {
    let state = StateManager::new_in_memory();
    let dev = AccountAddress::from_hex_literal(kanari_types::address::Address::DEV_ADDRESS)?;
    let native_coin_type = kanari_types::coin::CoinModule::coin_type(GAS_COIN);

    let native_coin_ids: Vec<_> = state
        .get_owned_objects(&dev)?
        .into_iter()
        .filter_map(|object_id| {
            let object = state.get_object(&object_id).ok().flatten()?;
            (object.type_name == native_coin_type).then_some(object_id)
        })
        .collect();

    assert_eq!(
        native_coin_ids.len(),
        1,
        "genesis dev wallet must have a single native coin object, found {:?}",
        native_coin_ids
    );
    Ok(())
}

#[test]
fn native_treasury_cap_object_is_the_supply_authority() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    let updated_supply = state.issued_supply_for_token(GAS_COIN)? + 777;

    set_native_supply_for_test(&mut state, updated_supply)?;

    assert_eq!(state.issued_supply_for_token(GAS_COIN)?, updated_supply);
    Ok(())
}

#[test]
fn seeded_object_rejects_pointer_regression() -> Result<()> {
    let runtime = crate::move_runtime::MoveRuntime::new_with_kanari_natives_in_memory()?;
    let owner = AccountAddress::from_hex_literal("0x1234")?;
    let id = "0x0000000000000000000000000000000000000000000000000000000000000aa1";
    let make = |version: u64| crate::storage::object_storage::StoredObject {
        id: id.to_string(),
        owner,
        owner_kind: address_owner(owner),
        type_name: format!("0x2::coin::Coin<{}>", GAS_COIN),
        data: coin_object_data([0xaa; UID_SIZE], 7),
        version,
    };

    runtime.seed_stored_object(make(3))?;
    let err =
        runtime.seed_stored_object(make(2)).expect_err("seeding an older version must be rejected");
    assert!(
        err.to_string().contains("Refusing to seed older object version"),
        "unexpected error: {err:#}"
    );

    let loaded = runtime
        .object_storage
        .get_object(id)?
        .expect("seeded object must remain readable after rejected regression");
    assert_eq!(loaded.version, 3, "latest pointer must stay at the seeded version");
    Ok(())
}

#[test]
fn validate_supply_invariants_detects_native_supply_overcount() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;

    // Fund the object first, then corrupt the treasury downwards so the
    // canonical object inventory exceeds total supply.
    set_native_supply_for_test(&mut state, base.total_supply + 500)?;
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            alice,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0xaa; UID_SIZE], 500),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;
    set_native_supply_for_test(&mut state, base.total_supply + 400)?;

    let err = state.validate_supply_invariants().expect_err("validation should detect overcount");
    assert!(
        err.to_string()
            .contains(&format!("wallet_visible_supply={}", base.wallet_visible_supply + 500))
    );

    Ok(())
}

#[test]
fn embedded_supply_authority_backs_minted_coins() -> Result<()> {
    // A coin minted through `balance::Supply` (no TreasuryCap for that token)
    // must be backed by the Supply's total instead of looking unbacked and
    // halting the checkpoint.
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;

    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            alice,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0xaa; UID_SIZE], 500),
            1,
        ),
    ));
    seed.created_objects.push((
        "0xbbbb".to_string(),
        address_owned_object(
            alice,
            format!("0x2::balance::Supply<{}>", GAS_COIN),
            500u64.to_le_bytes().to_vec(),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(
        summary.total_supply,
        base.total_supply + 500,
        "the Supply authority must be counted as issued supply"
    );
    state.validate_supply_invariants()?;
    Ok(())
}

#[test]
fn nested_treasury_cap_authority_backs_minted_coins() -> Result<()> {
    // A `TreasuryCap<T>` embedded inside another object (here as a dynamic
    // field value) is still mint authority. It used to contribute no issued
    // supply, so a coin minted through it looked unbacked and halted the
    // checkpoint.
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    let minted = 500u64;

    // `Field<u64, TreasuryCap<T>>`: field UID, u64 name, cap value.
    let mut field_data = [0xddu8; UID_SIZE].to_vec();
    field_data.extend_from_slice(&7u64.to_le_bytes());
    field_data.extend_from_slice(&coin_object_data([0xde; UID_SIZE], minted));

    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xdddd".to_string(),
        address_owned_object(
            alice,
            format!("0x2::dynamic_field::Field<u64, 0x2::coin::TreasuryCap<{}>>", GAS_COIN),
            field_data,
            1,
        ),
    ));
    // The coin minted through the nested cap is wallet-visible.
    seed.created_objects.push((
        "0xeeee".to_string(),
        address_owned_object(
            alice,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0xee; UID_SIZE], minted),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(
        summary.total_supply,
        base.total_supply + minted,
        "the nested TreasuryCap must be counted as issued supply"
    );
    assert_eq!(summary.wallet_visible_supply, base.wallet_visible_supply + minted);
    assert_eq!(summary.accounted_supply, summary.total_supply);
    state.validate_no_lost_tokens()?;
    Ok(())
}

#[test]
fn large_vector_field_in_holder_decodes() -> Result<()> {
    // Regression: the vector element cap rejected ordinary large holders
    // such as a `vector<u8>` field over one million bytes, halting supply
    // validation on valid object data. The bound is byte-oriented now.
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let module_address = publish_test_module(&mut state, "gas_meter_save_object_e2e")?;

    let payload = vec![0x5au8; 1_000_001];
    let mut data = [0xab; UID_SIZE].to_vec();
    kanari_types::bcs_codec::write_uleb128(&mut data, payload.len() as u64);
    data.extend_from_slice(&payload);

    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            alice,
            format!("{}::gas_meter_save_object_e2e::Blob", module_address),
            data,
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    // The full payload must decode, not stop at an element cap.
    state.validate_no_lost_tokens()?;
    Ok(())
}

#[test]
fn deeply_nested_holder_layout_decodes_within_move_type_limit() -> Result<()> {
    // Move allows up to 128 type-instantiation nodes, so the decode depth
    // bound must not reject a type Move itself accepts. 70 nested vectors
    // used to exceed the old depth-64 limit.
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();

    let mut name_type = "u8".to_string();
    let mut name_data = vec![0xaau8];
    for _ in 0..70 {
        name_type = format!("vector<{name_type}>");
        let mut wrapped = Vec::new();
        kanari_types::bcs_codec::write_uleb128(&mut wrapped, 1);
        wrapped.extend_from_slice(&name_data);
        name_data = wrapped;
    }

    let mut field_data = [0xabu8; UID_SIZE].to_vec();
    field_data.extend_from_slice(&name_data);
    field_data.extend_from_slice(&9u64.to_le_bytes());

    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xbbbb".to_string(),
        address_owned_object(
            alice,
            format!("0x2::dynamic_field::Field<{name_type}, u64>"),
            field_data,
            1,
        ),
    ));
    state.apply_changeset(&seed)?;
    state.validate_no_lost_tokens()?;
    Ok(())
}

#[test]
fn validate_supply_invariants_allows_native_supply_locked_in_objects() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let module_address = publish_locked_holder_module(&mut state)?;
    let base = state.token_supply_summary(GAS_COIN)?;

    set_native_supply_for_test(&mut state, base.total_supply + 600)?;
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            alice,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0xaa; UID_SIZE], 500),
            1,
        ),
    ));
    seed.created_objects.push((
        "0xbbbb".to_string(),
        address_owned_object(
            alice,
            format!("{}::locked_holder::Vault<{}>", module_address, GAS_COIN),
            locked_vault_data([0xbb; UID_SIZE], &coin_object_data([0xcc; UID_SIZE], 100)),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.total_supply, base.total_supply + 600);
    assert_eq!(summary.wallet_visible_supply, base.wallet_visible_supply + 500);
    assert_eq!(summary.object_locked_supply, 100);
    assert_eq!(summary.accounted_supply, summary.total_supply);

    state.validate_no_lost_tokens()?;

    Ok(())
}

#[test]
fn lookalike_coin_module_objects_do_not_count_as_canonical_supply() -> Result<()> {
    // Regression: supply classification was address-blind (module+name
    // only), so an attacker publishing their own `coin` module defining
    // `Coin<KANARI>`/`TreasuryCap<KANARI>` look-alikes could inflate the
    // counted supply and permanently halt checkpoint validation. Only
    // the canonical 0x2 system coin/balance/cap types may count.
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();

    // Publish the look-alike module at the attacker's address, exactly as
    // an attacker's publish transaction would (module address == sender).
    let (module_id, module_bytes) = crate::move_runtime::move_runtime_tests::compile_test_module(
        &crate::test_support::test_move_package_dir("fake_coin")?,
    )?;
    let module_key =
        crate::common::keys::module_key(module_id.address(), module_id.name().as_str());
    state.store.save(module_key.as_bytes(), &module_bytes)?;
    state.add_to_index_list(b"module_index", module_key)?;
    let fake_addr = module_id.address().to_hex_literal();

    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        address_owned_object(
            alice,
            format!("{fake_addr}::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0xcc; UID_SIZE], 777_000_000),
            1,
        ),
    ));
    seed.created_objects.push((
        "0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".to_string(),
        address_owned_object(
            alice,
            format!("{fake_addr}::coin::TreasuryCap<{}>", GAS_COIN),
            coin_object_data([0xdd; UID_SIZE], 999_000_000),
            1,
        ),
    ));
    // The objects themselves are ordinary state entries and apply fine;
    // they simply must not enter canonical supply accounting.
    state.apply_changeset(&seed)?;
    state.validate_no_lost_tokens()?;

    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.accounted_supply, summary.total_supply);
    Ok(())
}

#[test]
fn unindexed_coin_objects_still_count_in_supply_inventory() -> Result<()> {
    // Regression: inventory enumeration trusted the derived object_index
    // alone, so an object missing from the index (desync) was invisible
    // to supply validation while remaining spendable by id. Enumeration
    // now unions the index with a direct store key scan.
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;

    set_native_supply_for_test(&mut state, base.total_supply + 500)?;
    let coin = StoredObject {
        id: "0xdddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd".to_string(),
        owner: alice,
        owner_kind: ObjectOwnerKind::address_owner(&alice),
        type_name: CoinModule::coin_type(GAS_COIN),
        data: coin_object_data([0xdd; UID_SIZE], 500),
        version: 1,
    };
    // Save directly to the store WITHOUT indexing it (versioned entry +
    // latest pointer, the only canonical layout).
    state.store.save(&crate::common::keys::object_versioned_key(&coin.id, coin.version), &coin)?;
    state.store.save(&crate::common::keys::object_latest_key(&coin.id), &coin.version)?;

    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.wallet_visible_supply, base.wallet_visible_supply + 500);
    state.validate_no_lost_tokens()?;
    Ok(())
}

#[test]
fn apply_rejects_object_type_change() -> Result<()> {
    // Defense in depth: an existing object's type is part of its
    // identity â€” a changeset may never transmute it into another type.
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let coin_id = "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        coin_id.to_string(),
        address_owned_object(
            alice,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0xee; UID_SIZE], 500),
            1,
        ),
    ));
    state.apply_changeset_without_supply_validation(&seed)?;

    let mut transmute = ChangeSet::new();
    transmute.created_objects.push((
        coin_id.to_string(),
        address_owned_object(
            alice,
            format!("0x2::balance::Balance<{}>", GAS_COIN),
            coin_object_data([0xee; UID_SIZE], 500),
            2,
        ),
    ));
    let error = state.apply_changeset_without_supply_validation(&transmute).unwrap_err();
    assert!(
        error.to_string().contains("type changed"),
        "expected type-change rejection, got: {error}"
    );
    Ok(())
}

#[test]
fn unpublished_holder_module_fails_closed_in_supply_inventory() -> Result<()> {
    // Regression: a holder whose module is not published (and whose type
    // has no type parameters, with an embedded Balance amount matching no
    // standalone balance) used to be silently ignored by the inventory,
    // undercounting locked supply. It must now fail closed immediately.
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    set_native_supply_for_test(&mut state, base.total_supply + 100)?;

    let mut seed = ChangeSet::new();
    let mut data = [0xabu8; UID_SIZE].to_vec();
    data.extend_from_slice(&100u64.to_le_bytes());
    seed.created_objects.push((
        "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".to_string(),
        address_owned_object(
            alice,
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa::scalar::Scalar"
                .to_string(),
            data,
            1,
        ),
    ));
    state.apply_changeset_without_supply_validation(&seed)?;

    let error = state.validate_no_lost_tokens().unwrap_err();
    assert!(
        error.to_string().contains("module") && error.to_string().contains("missing"),
        "expected fail-closed unpublished-module error, got: {error}"
    );
    Ok(())
}

#[test]
fn apply_rejects_malformed_object_id_without_panicking() -> Result<()> {
    // Regression: canonicalization used to panic (invariant expect) on
    // malformed ids reaching apply from store/changeset data. It must
    // surface as a normal error instead.
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let mut cs = ChangeSet::new();
    cs.created_objects.push((
        "not-hex!!".to_string(),
        address_owned_object(
            alice,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0xee; UID_SIZE], 1),
            1,
        ),
    ));
    let error = state.apply_changeset_without_supply_validation(&cs).unwrap_err();
    assert!(
        error.to_string().contains("invalid object id"),
        "expected invalid-object-id error, got: {error}"
    );
    Ok(())
}

#[test]
fn malformed_store_object_key_fails_inventory_without_panicking() -> Result<()> {
    let state = StateManager::new_in_memory();
    // A malformed (non-canonical) latest-pointer id reaches supply
    // enumeration and fails at canonicalization.
    state.store.save(b"object_latest:zz", &1u64)?;

    let error = state.validate_no_lost_tokens().unwrap_err();
    assert!(
        error.to_string().contains("invalid object"),
        "expected invalid-object error, got: {error}"
    );
    Ok(())
}

#[test]
fn equal_amount_embedded_balances_each_count_locked() -> Result<()> {
    // Regression: embedded Balance identities were the raw amount bytes,
    // so two distinct holders each locking Balance(100) deduped to a
    // single 100 and strict validation failed forever (checkpoint halt).
    // Equal-amount balances are distinct physical values and must each
    // count, including alongside a standalone Balance of the same amount.
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let module_address = publish_locked_holder_module(&mut state)?;
    let base = state.token_supply_summary(GAS_COIN)?;

    set_native_supply_for_test(&mut state, base.total_supply + 300)?;
    let balance_data = |amount: u64| amount.to_le_bytes().to_vec();
    let mut seed = ChangeSet::new();
    // Standalone Balance object of 100 (visible supply).
    seed.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            alice,
            format!("0x2::balance::Balance<{}>", GAS_COIN),
            balance_data(100),
            1,
        ),
    ));
    // Two vaults each embedding Balance(100) (locked supply).
    for (vault_id, uid_byte) in [("0xbbbb", 0xbb_u8), ("0xcccc", 0xcc_u8)] {
        let mut data = [uid_byte; UID_SIZE].to_vec();
        data.extend_from_slice(&balance_data(100));
        seed.created_objects.push((
            vault_id.to_string(),
            address_owned_object(
                alice,
                format!("{}::locked_holder::BalanceVault<{}>", module_address, GAS_COIN),
                data,
                1,
            ),
        ));
    }
    state.apply_changeset(&seed)?;

    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.object_locked_supply, 200);
    assert_eq!(summary.wallet_visible_supply, base.wallet_visible_supply + 100);
    assert_eq!(summary.accounted_supply, summary.total_supply);
    state.validate_no_lost_tokens()?;
    Ok(())
}

#[test]
fn moving_native_coin_into_holder_preserves_treasury_cap() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let module_address = publish_locked_holder_module(&mut state)?;
    let base = state.token_supply_summary(GAS_COIN)?;
    let escrowed = 500u64;

    // `coin::into_balance` deletes the `Coin` object and embeds its `Balance`
    // in a holder object. That transfer must not look like a burn: the cap stays
    // unchanged while wallet-visible balance becomes object-locked balance.
    set_native_supply_for_test(&mut state, base.total_supply + escrowed)?;
    let coin_id = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        coin_id.clone(),
        address_owned_object(
            alice,
            CoinModule::coin_type(GAS_COIN),
            coin_object_data([0xaa; UID_SIZE], escrowed),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    let mut escrow = ChangeSet::new();
    escrow.deleted_objects.push(coin_id);
    escrow.created_objects.push((
        "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        address_owned_object(
            alice,
            format!("{}::locked_holder::Vault<{}>", module_address, GAS_COIN),
            locked_vault_data([0xbb; UID_SIZE], &coin_object_data([0xcc; UID_SIZE], escrowed)),
            1,
        ),
    ));
    state.apply_changeset(&escrow)?;

    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.total_supply, base.total_supply + escrowed);
    assert_eq!(summary.wallet_visible_supply, base.wallet_visible_supply);
    assert_eq!(summary.object_locked_supply, escrowed);
    assert_eq!(summary.accounted_supply, summary.total_supply);
    state.validate_no_lost_tokens()?;

    Ok(())
}

#[test]
fn explicit_native_cap_burn_is_not_derived_twice() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    let minted = 500u64;
    let burned = minted;

    set_native_supply_for_test(&mut state, base.total_supply + minted)?;
    let coin_id = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        coin_id.clone(),
        address_owned_object(
            alice,
            CoinModule::coin_type(GAS_COIN),
            coin_object_data([0xaa; UID_SIZE], minted),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    // `coin::burn` writes the already-decremented `TreasuryCap` as an ordinary
    // Move object. Apply must honour that authority instead of deriving a
    // second burn from the deleted coin inventory.
    let cap_type = CoinModule::treasury_cap_type(GAS_COIN);
    let caps = state.query_objects(None, None, Some(&cap_type), None, None)?;
    let (cap_id, cap) = caps.into_iter().next().require("native TreasuryCap object")?;
    let expected_supply = base.total_supply + minted - burned;
    let mut cap_data = cap.data.clone();
    cap_data[UID_SIZE..UID_SIZE + U64_SIZE].copy_from_slice(&expected_supply.to_le_bytes());

    let mut burn = ChangeSet::new();
    burn.deleted_objects.push(coin_id);
    burn.created_objects.push((
        cap_id,
        CreatedObject {
            owner: cap.owner,
            owner_kind: cap.owner_kind,
            uid: cap.uid,
            id: cap.id,
            type_name: cap.type_name,
            data: cap_data,
            version: cap.version.saturating_add(1),
        },
    ));
    state.apply_changeset(&burn)?;

    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.total_supply, expected_supply);
    assert_eq!(summary.wallet_visible_supply, base.wallet_visible_supply + minted - burned);
    assert_eq!(summary.accounted_supply, summary.total_supply);
    state.validate_no_lost_tokens()?;

    Ok(())
}

#[test]
fn explicit_native_burn_amount_decrements_cap_once() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    let minted = 500u64;
    let burned = 200u64;

    set_native_supply_for_test(&mut state, base.total_supply + minted)?;
    let coin_id = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        coin_id.clone(),
        address_owned_object(
            alice,
            CoinModule::coin_type(GAS_COIN),
            coin_object_data([0xaa; UID_SIZE], minted),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    // The native burn path proved `burned` against the coin object and records
    // it explicitly. Apply must lower the cap by that amount only.
    let mut burn = ChangeSet::new();
    burn.created_objects.push((
        coin_id,
        address_owned_object(
            alice,
            CoinModule::coin_type(GAS_COIN),
            coin_object_data([0xaa; UID_SIZE], minted - burned),
            2,
        ),
    ));
    burn.record_native_burn(burned);
    state.apply_changeset(&burn)?;

    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.total_supply, base.total_supply + minted - burned);
    assert_eq!(summary.wallet_visible_supply, base.wallet_visible_supply + minted - burned);
    assert_eq!(summary.accounted_supply, summary.total_supply);
    state.validate_no_lost_tokens()?;

    Ok(())
}

#[test]
fn explicit_native_burn_rejects_a_second_cap_authority() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    let minted = 500u64;
    let burned = 200u64;

    set_native_supply_for_test(&mut state, base.total_supply + minted)?;
    let coin_id = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        coin_id.clone(),
        address_owned_object(
            alice,
            CoinModule::coin_type(GAS_COIN),
            coin_object_data([0xaa; UID_SIZE], minted),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;
    let root_before = state.compute_state_root();

    let cap_type = CoinModule::treasury_cap_type(GAS_COIN);
    let caps = state.query_objects(None, None, Some(&cap_type), None, None)?;
    let (cap_id, cap) = caps.into_iter().next().require("native TreasuryCap object")?;
    let mut cap_data = cap.data.clone();
    cap_data[UID_SIZE..UID_SIZE + U64_SIZE]
        .copy_from_slice(&(base.total_supply + minted - burned).to_le_bytes());

    let mut burn = ChangeSet::new();
    burn.created_objects.push((
        coin_id,
        address_owned_object(
            alice,
            CoinModule::coin_type(GAS_COIN),
            coin_object_data([0xaa; UID_SIZE], minted - burned),
            2,
        ),
    ));
    burn.created_objects.push((
        cap_id,
        CreatedObject {
            owner: cap.owner,
            owner_kind: cap.owner_kind,
            uid: cap.uid,
            id: cap.id,
            type_name: cap.type_name,
            data: cap_data,
            version: cap.version.saturating_add(1),
        },
    ));
    burn.record_native_burn(burned);

    let error = state.apply_changeset(&burn).unwrap_err();
    assert!(
        error.to_string().contains("conflicts with a TreasuryCap"),
        "unexpected error: {}",
        error
    );
    assert_eq!(state.compute_state_root(), root_before);

    Ok(())
}

#[test]
fn native_supply_summary_counts_objects_when_owner_index_is_stale() -> Result<()> {
    let dao = AccountAddress::from_hex_literal("0x2222")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;

    set_native_supply_for_test(&mut state, base.total_supply + 210)?;
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xdddd".to_string(),
        address_owned_object(
            dao,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0xdd; UID_SIZE], 210),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    state.store.save(b"owner_index", &Vec::<String>::new())?;

    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.wallet_visible_supply, base.wallet_visible_supply + 210);
    assert_eq!(summary.object_locked_supply, 0);
    assert_eq!(summary.accounted_supply, summary.total_supply);

    Ok(())
}

#[test]
fn native_supply_summary_counts_object_fanout_when_owner_ledger_is_stale_low() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;

    let coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    for index in 0u8..51 {
        let mut changeset = ChangeSet::new();
        // Strict post-apply validation requires each minted coin to be backed
        // by the canonical native treasury cap object.
        set_native_supply_for_test(&mut state, base.total_supply + u64::from(index) + 1)?;
        let coin_data = coin_object_data([index; UID_SIZE], 1u64);
        changeset.created_objects.push((
            format!("0x{}", hex::encode([index; UID_SIZE])),
            address_owned_object(owner, coin_type.clone(), coin_data, 1),
        ));
        state.apply_changeset(&changeset)?;
    }

    assert_eq!(state.resolve_owner_native_balance(owner)?, 51);
    assert_eq!(state.indexed_wallet_supply(GAS_COIN)?, base.wallet_visible_supply + 51);
    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.wallet_visible_supply, base.wallet_visible_supply + 51);
    assert_eq!(summary.accounted_supply, summary.total_supply);

    Ok(())
}

#[test]
fn native_fanout_with_stale_low_ledger_does_not_lose_supply() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let dao = AccountAddress::from_hex_literal(kanari_types::address::Address::DAO_ADDRESS)?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    set_native_supply_for_test(&mut state, base.total_supply + 6_800)?;

    let coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    let mut seed = ChangeSet::new();
    for index in 1u8..=68 {
        let uid = [index; UID_SIZE];
        seed.created_objects.push((
            format!("0x{}", hex::encode(uid)),
            address_owned_object(owner, coin_type.clone(), coin_object_data(uid, 100), 1),
        ));
    }
    state.apply_changeset(&seed)?;
    assert_eq!(state.resolve_owner_native_balance(owner)?, 6_800);

    let source_uid = [1u8; UID_SIZE];
    let source_id = format!("0x{}", hex::encode(source_uid));
    let mut fanout = ChangeSet::new();
    fanout.collect_gas(dao, 10);
    fanout.gas_object_refs.push(ObjectRef::new(source_id.clone(), 1, "0xdigest".to_string()));
    // The 20-unit remainder is debited 10 for gas. Twenty 4-unit outputs are
    // added, so the owner's object-backed balance becomes 6,790.
    fanout.created_objects.push((
        source_id,
        address_owned_object(owner, coin_type.clone(), coin_object_data(source_uid, 20), 2),
    ));
    for index in 1u8..=20 {
        let uid = {
            let mut uid = [0u8; UID_SIZE];
            uid[0] = 0x80 + index;
            uid
        };
        fanout.created_objects.push((
            format!("0x{}", hex::encode(uid)),
            address_owned_object(owner, coin_type.clone(), coin_object_data(uid, 4), 1),
        ));
    }

    state.apply_changeset(&fanout)?;

    assert_eq!(state.resolve_owner_native_balance(owner)?, 6_790);
    assert_eq!(state.resolve_owner_native_balance(dao)?, 10);
    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.wallet_visible_supply, base.wallet_visible_supply + 6_800);
    assert_eq!(summary.object_locked_supply, 0);
    assert_eq!(summary.accounted_supply, summary.total_supply);
    state.validate_no_lost_tokens()?;

    Ok(())
}

#[test]
fn startup_fails_closed_on_native_supply_undercount() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;

    let coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    set_native_supply_for_test(&mut state, base.total_supply + 20)?;
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(owner, coin_type, coin_object_data([0u8; UID_SIZE], 20), 1),
    ));
    state.apply_changeset(&seed)?;

    // Missing coins: only 20 units are discoverable in objects while the
    // treasury still records 100 newly issued units. A bounds-only check would
    // accept this as untracked supply; startup must reject it as lost tokens.
    set_native_supply_for_test(&mut state, base.total_supply + 100)?;

    let store = state.store();
    state.commit()?;

    let error =
        StateManager::try_new(store).expect_err("startup must reject a native supply undercount");
    assert!(
        error.to_string().contains("Lost tokens detected"),
        "unexpected startup error: {error:#}"
    );

    Ok(())
}

#[test]
fn state_root_ignores_noncanonical_indexes_and_caches() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();

    state.create_coin_object(owner, GAS_COIN, 1_000)?;
    let canonical_root = state.compute_state_root();

    state.save_internal(b"owner_index", &vec![owner.to_hex_literal()])?;

    let indexed_root = state.compute_state_root();
    assert_eq!(canonical_root, indexed_root);

    Ok(())
}

#[test]
fn token_supply_summary_uses_treasury_supply_for_custom_tokens() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let token_type = "0x2::test::TEST";
    let coin_type = format!("0x2::coin::Coin<{}>", token_type);
    let mut state = StateManager::new_in_memory();

    let coin_data = coin_object_data([0u8; UID_SIZE], 250u64);

    let mut cs = ChangeSet::new();
    cs.add_treasury(owner, token_type.to_string(), 1_000);
    cs.created_objects
        .push(("0xaaaa".to_string(), address_owned_object(owner, coin_type, coin_data, 1)));
    // This case intentionally leaves part of issuance unaccounted. The
    // diagnostic summary reports canonical objects only, and strict no-lost
    // validation is what rejects the remainder.
    state.apply_changeset_without_supply_validation(&cs)?;

    let summary = state.token_supply_summary(token_type)?;
    assert_eq!(summary.total_supply, 1_000);
    assert_eq!(summary.wallet_visible_supply, 250);
    assert_eq!(summary.object_locked_supply, 0);
    assert_eq!(summary.accounted_supply, 250);
    assert!(state.validate_no_lost_tokens().is_err());

    Ok(())
}

#[test]
fn batched_token_supply_summaries_match_per_token_summaries() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let other = AccountAddress::from_hex_literal("0x2222")?;
    let custom_token = "0x2::usdc::USDC";
    let unused_token = "0x2::test::TEST";
    let mut state = StateManager::new_in_memory();
    let module_address = publish_locked_holder_module(&mut state)?;
    let base = state.token_supply_summary(GAS_COIN)?;
    let native_visible = base.wallet_visible_supply + 10;

    // Native: object fanout coin. Both summary APIs derive wallet supply from
    // objects, never from a cache or owner record.
    set_native_supply_for_test(&mut state, base.total_supply + 1_000)?;

    let mut native = ChangeSet::new();
    native.created_objects.push((
        "0xaaa1".to_string(),
        address_owned_object(
            owner,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data_with_leading_byte(1, 40),
            1,
        ),
    ));
    state.apply_changeset_without_supply_validation(&native)?;

    // Fungible token: wallet supply is derived from canonical objects, and a
    // locked record contributes separately.
    let cap_type = format!("0x2::coin::TreasuryCap<{}>", custom_token);
    let coin_type = format!("0x2::coin::Coin<{}>", custom_token);
    let mut setup = ChangeSet::new();
    setup.created_objects.push((
        "0xbbb1".to_string(),
        address_owned_object(owner, cap_type, coin_object_data([1u8; UID_SIZE], 400), 1),
    ));
    setup.created_objects.push((
        "0xbbb2".to_string(),
        address_owned_object(owner, coin_type.clone(), coin_object_data([2u8; UID_SIZE], 250), 1),
    ));
    setup.created_objects.push((
        "0xbbb3".to_string(),
        address_owned_object(other, coin_type, coin_object_data([3u8; UID_SIZE], 90), 1),
    ));
    setup.created_objects.push((
        "0xbbb4".to_string(),
        address_owned_object(
            owner,
            format!("{}::locked_holder::Vault<{}>", module_address, custom_token),
            locked_vault_data([0xb4; UID_SIZE], &coin_object_data([0xb5; UID_SIZE], 10)),
            1,
        ),
    ));
    state.apply_changeset_without_supply_validation(&setup)?;

    let token_types =
        vec![GAS_COIN.to_string(), custom_token.to_string(), unused_token.to_string()];
    let per_token = token_types
        .iter()
        .map(|token| state.token_supply_summary(token))
        .collect::<Result<Vec<_>>>()?;
    let batched = state.token_supply_summaries(&token_types)?;

    assert_eq!(per_token, batched);
    assert!(batched[0].wallet_visible_supply >= native_visible);
    assert_eq!(batched[1].wallet_visible_supply, 340);
    assert_eq!(batched[1].object_locked_supply, 10);
    assert_eq!(batched[2].total_supply, 0);

    Ok(())
}

#[test]
fn resolve_owner_token_balances_requires_object_backed_non_native_assets() -> Result<()> {
    let object_owner = AccountAddress::from_hex_literal("0x1111")?;
    let token_type = "0x2::test::TEST";
    let coin_type = format!("0x2::coin::Coin<{}>", token_type);
    let mut state = StateManager::new_in_memory();

    let coin_data = coin_object_data([0u8; UID_SIZE], 250u64);

    let mut changeset = ChangeSet::new();
    changeset.add_treasury(object_owner, token_type.to_string(), 250);
    changeset
        .created_objects
        .push(("0xaaaa".to_string(), address_owned_object(object_owner, coin_type, coin_data, 1)));
    state.apply_changeset(&changeset)?;

    let object_balances = state.resolve_owner_token_balances(object_owner)?;
    assert_eq!(object_balances.get(token_type).copied(), Some(250));

    Ok(())
}

#[test]
fn object_locked_coin_ledger_tracks_defi_lock_and_release() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let token_type = "0x2::test::TEST";
    let coin_type = format!("0x2::coin::Coin<{}>", token_type);
    let mut state = StateManager::new_in_memory();
    let module_address = publish_locked_holder_module(&mut state)?;
    let vault_type = format!("{}::locked_holder::Vault<{}>", module_address, token_type);

    let full_coin_data = coin_object_data([0u8; UID_SIZE], 1_000u64);
    let mut init = ChangeSet::new();
    init.add_treasury(owner, token_type.to_string(), 1_000);
    init.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(owner, coin_type.clone(), full_coin_data, 1),
    ));
    state.apply_changeset(&init)?;

    let remaining_coin_data = coin_object_data([0u8; UID_SIZE], 900u64);
    let mut lock = ChangeSet::new();
    lock.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(owner, coin_type.clone(), remaining_coin_data, 2),
    ));
    lock.created_objects.push((
        "0xbbbb".to_string(),
        address_owned_object(
            owner,
            vault_type.clone(),
            locked_vault_data([0xbb; UID_SIZE], &coin_object_data([0xcc; UID_SIZE], 100)),
            1,
        ),
    ));
    state.apply_changeset_with_audit(&mut lock)?;

    let summary = state.token_supply_summary(token_type)?;
    assert_eq!(summary.total_supply, 1_000);
    assert_eq!(summary.wallet_visible_supply, 900);
    assert_eq!(summary.object_locked_supply, 100);
    assert_eq!(summary.accounted_supply, 1_000);

    let released_coin_data = coin_object_data([0u8; UID_SIZE], 100u64);
    let mut release = ChangeSet::new();
    release.deleted_objects.push("0xbbbb".to_string());
    release.created_objects.push((
        "0xcccc".to_string(),
        address_owned_object(owner, coin_type, released_coin_data, 1),
    ));
    state.apply_changeset_with_audit(&mut release)?;

    let summary = state.token_supply_summary(token_type)?;
    assert_eq!(summary.wallet_visible_supply, 1_000);
    assert_eq!(summary.object_locked_supply, 0);
    assert_eq!(summary.accounted_supply, 1_000);

    Ok(())
}

#[test]
fn owned_object_index_canonicalizes_object_ids_across_alias_updates() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    // The canonical spelling is the full 64-hex form; the short alias must
    // converge onto it in the owned-object index.
    let short_id = "0xabcd".to_string();
    let canonical_id =
        kanari_types::object::object_id_for_address(&AccountAddress::from_hex_literal(&short_id)?);
    assert_eq!(canonical_id, format!("0x{:0>64}", "abcd"));
    assert_ne!(short_id, canonical_id);

    let mut state = StateManager::new_in_memory();
    let mut init = ChangeSet::new();
    init.created_objects.push((
        short_id.clone(),
        address_owned_object(owner, format!("0x2::coin::Coin<{}>", GAS_COIN), vec![1, 2, 3], 1),
    ));
    state.apply_changeset(&init)?;

    assert_eq!(state.get_owned_objects(&owner)?, vec![canonical_id.clone()]);

    let mut update = ChangeSet::new();
    update.created_objects.push((
        canonical_id.clone(),
        address_owned_object(owner, format!("0x2::coin::Coin<{}>", GAS_COIN), vec![4, 5, 6], 2),
    ));
    state.apply_changeset(&update)?;

    assert_eq!(state.get_owned_objects(&owner)?, vec![canonical_id]);

    Ok(())
}

/// Removal resolves the requested id to its single canonical spelling, so a
/// removal keyed by any valid-hex input spelling still removes the canonical
/// index entry â€” and unrelated entries survive.
#[test]
fn remove_owned_object_index_variants_clears_all_input_spellings() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x2222")?;
    let short_id = "0x0abc";
    let canonical_id =
        kanari_types::object::canonical_object_id(short_id).invariant("0x0abc is valid hex");
    assert_ne!(short_id, canonical_id);
    let owner_key = crate::common::keys::owned_objects_key(&owner);

    let mut state = StateManager::new_in_memory();
    state.add_to_index_list(&owner_key, canonical_id.clone())?;
    state.add_to_index_list(&owner_key, "0x9999".to_string())?;
    assert_eq!(state.get_owned_objects(&owner)?.len(), 2);

    // Removal is keyed by the canonical form regardless of input spelling.
    state.remove_owned_object_index_variants(
        owner,
        &address_owner(owner),
        short_id,
        Some(canonical_id.as_str()),
    )?;

    assert_eq!(state.get_owned_objects(&owner)?, vec!["0x9999".to_string()]);
    Ok(())
}

#[test]
fn compute_state_root_reflects_overlay_before_commit() -> Result<()> {
    let publisher = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let root_before = state.compute_state_root();

    let cs = package_object_changeset(publisher, "example");
    state.apply_changeset(&cs)?;

    let root_after = state.compute_state_root();
    assert_ne!(
        root_before, root_after,
        "pending overlay writes should affect speculative state roots"
    );

    Ok(())
}

#[test]
fn compute_state_root_no_overlay_path_matches_canonical_entries() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    state.save_internal(b"system:test_a", &vec![1u8])?;
    state.save_internal(b"system:test_b", &vec![2u8])?;
    state.commit()?;
    assert!(state.overlay.is_empty());

    let root = state.try_compute_state_root()?;
    // The canonical snapshot materializes store+overlay and selects the
    // latest version per object; hashing it must match the no-overlay
    // compute path exactly.
    let entries = state.try_canonical_state_snapshot()?;
    let expected = smt::compute_sparse_root(&entries.into_iter().collect::<Vec<_>>()).to_vec();
    assert_eq!(root, expected);
    Ok(())
}

#[test]
fn compute_state_root_overlay_delete_and_insert_merge_matches_committed_view() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    state.save_internal(b"system:test_keep", &vec![1u8])?;
    state.save_internal(b"system:test_delete", &vec![2u8])?;
    state.commit()?;
    let root_before = state.compute_state_root();

    // Delete one existing key and add a new one in the same overlay.
    std::sync::Arc::make_mut(&mut state.overlay).insert(b"system:test_delete".to_vec(), None);
    state.save_internal(b"system:test_new", &vec![3u8])?;
    let pending_root = state.compute_state_root();

    let mut expected = StateManager::new_in_memory();
    expected.save_internal(b"system:test_keep", &vec![1u8])?;
    expected.save_internal(b"system:test_new", &vec![3u8])?;
    let expected_root = expected.compute_state_root();

    assert_ne!(pending_root, root_before);
    assert_eq!(pending_root, expected_root);

    state.commit()?;
    assert_eq!(state.compute_state_root(), expected_root);
    Ok(())
}

#[test]
fn state_root_overlay_merge_matches_committed_view_under_random_ops() -> Result<()> {
    // Deterministic pseudo-random churn (LCG, fixed seeds): whatever the
    // overlay merge produces must equal the root of the same logical state
    // committed into a fresh store. This is the property the borrowed
    // store+overlay merge in `try_compute_state_root` must preserve.
    for seed in [0x1234_5678_9abc_def0u64, 0xdead_beef_cafe_f00d, 42] {
        let mut state = StateManager::new_in_memory();
        for seq in 0..24u64 {
            state.save_internal(
                format!("system:seed:{seed}:{seq}").as_bytes(),
                &vec![(seq & 0xff) as u8, 0xAB],
            )?;
        }
        state.commit()?;

        let mut rng = seed;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let mut live: std::collections::BTreeMap<Vec<u8>, Vec<u8>> = state
            .store
            .logical_entries_filtered(|key| {
                key.starts_with(b"object:")
                    || key.starts_with(b"system:")
                    || key.starts_with(b"module:")
                    || key == b"module_index"
            })?
            .into_iter()
            .collect();

        for _ in 0..160 {
            let key = format!("system:churn:{}", next() % 48).into_bytes();
            if next() % 3 == 0 {
                Arc::make_mut(&mut state.overlay).insert(key.clone(), None);
                live.remove(&key);
            } else {
                let val = vec![(next() & 0xff) as u8, (next() & 0xff) as u8, 7];
                Arc::make_mut(&mut state.overlay).insert(key.clone(), Some(val.clone()));
                live.insert(key, val);
            }
        }
        // One fresh object write through the normal save path (valid BCS
        // StoredObject bytes), so the merge also covers an object insert.
        let fresh_id = format!("0x{}", hex::encode([0x42u8; 32]));
        let fresh = StoredObject {
            id: fresh_id.clone(),
            owner: AccountAddress::from_hex_literal(
                "0x00000000000000000000000000000000000000000000000000000000000000e1",
            )?,
            owner_kind: address_owner(AccountAddress::from_hex_literal(
                "0x00000000000000000000000000000000000000000000000000000000000000e1",
            )?),
            type_name: "0x42::test::Thing".to_string(),
            data: vec![1, 2, 3],
            version: 1,
        };
        let fresh_bytes = bcs::to_bytes(&fresh)?;
        Arc::make_mut(&mut state.overlay).insert(object_key(&fresh_id), Some(fresh_bytes.clone()));
        live.insert(object_key(&fresh_id), fresh_bytes);

        let pending_root = state.try_compute_state_root()?;

        let mut expected_state = StateManager::new_in_memory();
        for (key, val) in &live {
            // Raw bytes go straight into the overlay; `save_internal`
            // would BCS-encode the Vec<u8> again and corrupt object records.
            Arc::make_mut(&mut expected_state.overlay).insert(key.clone(), Some(val.clone()));
        }
        expected_state.commit()?;
        let expected_root = expected_state.try_compute_state_root()?;
        assert_eq!(pending_root, expected_root, "seed {seed:#x}: overlay root diverged");

        state.commit()?;
        assert_eq!(
            state.try_compute_state_root()?,
            expected_root,
            "seed {seed:#x}: committed root diverged"
        );
    }
    Ok(())
}

#[test]
fn compute_state_root_is_stable_across_in_memory_commit() -> Result<()> {
    let publisher = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();

    let cs = package_object_changeset(publisher, "example");
    state.apply_changeset(&cs)?;

    let pending_root = state.compute_state_root();
    state.commit()?;
    let committed_root = state.compute_state_root();

    assert_eq!(
        pending_root, committed_root,
        "logical state root must not change when overlay is flushed"
    );
    assert_eq!(state.owner_modules(publisher)?, vec!["example".to_string()]);

    Ok(())
}

#[test]
fn compute_state_root_ignores_runtime_local_store_keys() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();

    state.create_coin_object(owner, GAS_COIN, 100)?;
    state.commit()?;
    let root_before = state.compute_state_root();

    // An orphan module that is absent from the canonical module index is runtime-local.
    state.store.save(b"module:0x1:Local", &vec![1u8, 2, 3])?;
    state.store.save(b"framework_hash:stdlib", &"node-local-hash")?;
    state.store.save(b"framework_manifest:stdlib", &vec!["Local"])?;
    state.store.save(b"object_index", &vec!["0xdead".to_string()])?;
    state.store.save(b"owner_index:\x00", &vec!["0xdead".to_string()])?;
    state.store.save(b"df:0xdead:legacy", &vec![9u8])?;

    assert_eq!(
        root_before,
        state.compute_state_root(),
        "runtime metadata and legacy dynamic-field keys must not affect canonical state root"
    );

    Ok(())
}

#[test]
fn compute_state_root_tracks_indexed_canonical_objects() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();

    let mut create = ChangeSet::new();
    create.created_objects.push((
        "0xcafe".to_string(),
        address_owned_object(
            owner,
            "0x2::coin::Coin<0x2::kanari::KANARI>".to_string(),
            vec![1, 2, 3],
            1,
        ),
    ));
    state.apply_changeset(&create)?;
    let first_root = state.compute_state_root();

    let mut update = ChangeSet::new();
    update.created_objects.push((
        "0xcafe".to_string(),
        address_owned_object(
            owner,
            "0x2::coin::Coin<0x2::kanari::KANARI>".to_string(),
            vec![4, 5, 6],
            2,
        ),
    ));
    state.apply_changeset(&update)?;

    assert_ne!(
        first_root,
        state.compute_state_root(),
        "indexed canonical object changes must remain part of state root"
    );

    Ok(())
}

#[test]
fn compute_state_root_is_stable_across_rocksdb_commit() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let Ok(store) = PersistentStore::open_with_path(Some(temp_dir.path().join("state"))) else {
        return Ok(());
    };
    let store = Arc::new(store);
    let publisher = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new(store);

    let cs = package_object_changeset(publisher, "example");
    state.apply_changeset(&cs)?;

    let pending_root = state.compute_state_root();
    state.commit()?;
    let committed_root = state.compute_state_root();

    assert_eq!(
        pending_root, committed_root,
        "logical state root must not change when RocksDB overlay is flushed"
    );

    Ok(())
}

fn materialized_sparse_root_for_test(state: &StateManager) -> Result<Vec<u8>> {
    // The canonical snapshot already materializes store+overlay and selects
    // the latest version per object through its pointer; hashing it with
    // the plain sparse-root function cross-checks the incremental
    // merge/retain path inside `try_compute_state_root`.
    let entries = state.try_canonical_state_snapshot()?;
    Ok(smt::compute_sparse_root(&entries.into_iter().collect::<Vec<_>>()).to_vec())
}

#[test]
fn compute_state_root_matches_materialized_sparse_root_for_rocksdb() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let Ok(store) = PersistentStore::open_with_path(Some(temp_dir.path().join("state"))) else {
        return Ok(());
    };
    let publisher = AccountAddress::from_hex_literal("0x1111")?;
    let owner = AccountAddress::from_hex_literal("0x2222")?;

    let mut state = StateManager::new(Arc::new(store));

    let mut cs = package_object_changeset(publisher, "example");
    cs.created_objects.push((
        "0xcafe".to_string(),
        address_owned_object(
            owner,
            "0x2::coin::Coin<0x2::kanari::KANARI>".to_string(),
            vec![1, 2, 3],
            1,
        ),
    ));

    state.apply_changeset(&cs)?;

    assert_eq!(
        state.compute_state_root(),
        materialized_sparse_root_for_test(&state)?,
        "incremental SMT root must match a fully materialized sparse root before commit"
    );

    state.commit()?;

    assert_eq!(
        state.compute_state_root(),
        materialized_sparse_root_for_test(&state)?,
        "committed SMT root must match a fully materialized sparse root"
    );
    Ok(())
}

#[test]
fn apply_changeset_rejects_insufficient_debit_without_partial_writes() -> Result<()> {
    let sender = AccountAddress::from_hex_literal("0x1111")?;
    let recipient = AccountAddress::from_hex_literal("0x2222")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    set_native_supply_for_test(&mut state, base.total_supply + 5)?;
    let coin_id = state.create_coin_object(sender, GAS_COIN, 5)?;
    let root_before = state.compute_state_root();

    let mut changeset = ChangeSet::new();
    changeset.collect_gas(recipient, 10);
    changeset.gas_object_refs.push(ObjectRef::new(coin_id, 1, "0xdigest".to_string()));

    let error = state.apply_changeset(&changeset).unwrap_err();
    assert!(
        error.to_string().contains("Insufficient gas coin balance"),
        "unexpected error: {}",
        error
    );
    assert_eq!(state.compute_state_root(), root_before);
    assert!(state.owner_modules(recipient)?.is_empty());
    assert_eq!(state.resolve_owner_native_balance(sender)?, 5);

    Ok(())
}

#[test]
fn apply_changeset_debits_object_backed_native_balance_without_panicking() -> Result<()> {
    let sender = AccountAddress::from_hex_literal("0x1111")?;
    let recipient = AccountAddress::from_hex_literal("0x2222")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    set_native_supply_for_test(&mut state, base.total_supply + 10)?;

    let coin_data = coin_object_data([0xA5; UID_SIZE], 10u64);
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xa5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5".to_string(),
        address_owned_object(sender, format!("0x2::coin::Coin<{}>", GAS_COIN), coin_data, 1),
    ));
    state.apply_changeset(&seed)?;

    assert_eq!(state.resolve_owner_native_balance(sender)?, 10);
    let root_before = state.compute_state_root();

    let mut transfer = ChangeSet::new();
    let remaining_coin_data = coin_object_data([0xA5; UID_SIZE], 2u64);
    transfer.created_objects.push((
        "0xa5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5".to_string(),
        address_owned_object(
            sender,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            remaining_coin_data,
            2,
        ),
    ));
    transfer.created_objects.push((
        "0xb5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5".to_string(),
        address_owned_object(
            recipient,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0xB5; UID_SIZE], 8),
            1,
        ),
    ));

    state.apply_changeset(&transfer)?;
    assert_ne!(state.compute_state_root(), root_before);
    assert_eq!(state.resolve_owner_native_balance(sender)?, 2);
    assert_eq!(state.resolve_owner_native_balance(recipient)?, 8);

    Ok(())
}

#[test]
fn apply_changeset_rejects_supply_invariant_violation_without_mutating_live_state() -> Result<()> {
    let sender = AccountAddress::from_hex_literal("0x1111")?;
    let recipient = AccountAddress::from_hex_literal("0x2222")?;
    let mut state = StateManager::new_in_memory();

    state.create_coin_object(sender, GAS_COIN, 500)?;
    set_native_supply_for_test(&mut state, 400)?;

    let root_before = state.compute_state_root();
    let sender_balance_before = state.resolve_owner_native_balance(sender)?;

    let mut changeset = ChangeSet::new();
    changeset.created_objects.push((
        "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        address_owned_object(
            recipient,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0xBB; UID_SIZE], 10),
            1,
        ),
    ));

    let error = state.apply_changeset(&changeset).unwrap_err();
    assert!(error.to_string().contains("native supply overcount"));
    assert_eq!(state.compute_state_root(), root_before);
    assert!(state.owner_modules(recipient)?.is_empty());
    assert_eq!(state.resolve_owner_native_balance(sender)?, sender_balance_before);

    Ok(())
}

#[test]
fn batched_index_updates_are_visible_after_flush() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x4242")?;
    let object_id =
        "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef".to_string();
    let canonical_id = crate::common::ids::canonical_object_id(&object_id).expect("valid address");
    let mut state = StateManager::new_in_memory();

    let mut changeset = ChangeSet::new();
    changeset
        .created_objects
        .push((object_id, address_owned_object(owner, "0x2::test::Thing".to_string(), vec![1], 1)));

    state.begin_index_batch();
    state.apply_changeset_without_supply_validation_with_audit(&mut changeset)?;
    state.finish_index_batch()?;
    // Derived indexes are memory-resident (never persisted): after the
    // batch flush they are visible through the cache-backed read path.
    assert!(state.load_index_list(b"object_index")?.contains(&canonical_id));
    assert!(state.get_owned_objects(&owner)?.contains(&canonical_id));
    Ok(())
}

#[test]
fn batched_owned_changesets_still_fail_closed_on_unbacked_mint() -> Result<()> {
    let sender = AccountAddress::from_hex_literal("0x1111")?;
    let recipient = AccountAddress::from_hex_literal("0x2222")?;
    let mut state = StateManager::new_in_memory();

    state.create_coin_object(sender, GAS_COIN, 500)?;
    set_native_supply_for_test(&mut state, 400)?;

    let mut changeset = ChangeSet::new();
    changeset.created_objects.push((
        "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        address_owned_object(
            recipient,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0xBB; UID_SIZE], 10),
            1,
        ),
    ));

    state.begin_index_batch();
    state.apply_changeset_without_supply_validation_with_audit(&mut changeset)?;
    state.finish_index_batch()?;

    let error = state.validate_no_lost_tokens().unwrap_err();
    assert!(error.to_string().contains("native supply overcount"));
    Ok(())
}

#[test]
fn unrelated_object_creation_preserves_native_balance_cache() -> Result<()> {
    let owner = kanari_types::address::Address::dev_account_address();
    let mut state = StateManager::new_in_memory();
    let before_balance = state.resolve_owner_native_balance(owner)?;
    let before_visible = state.indexed_wallet_supply(GAS_COIN)?;

    let mut changeset = ChangeSet::new();
    changeset.created_objects.push((
        "0xcafe".to_string(),
        address_owned_object(
            owner,
            "0x2::coin::CoinMetadata<0x2::test::TEST>".to_string(),
            vec![1, 2, 3],
            1,
        ),
    ));
    state.apply_changeset(&changeset)?;

    assert_eq!(state.resolve_owner_native_balance(owner)?, before_balance);
    assert_eq!(state.indexed_wallet_supply(GAS_COIN)?, before_visible);

    Ok(())
}

#[test]
fn recompute_owner_balances_tracks_coin_objects_after_gas() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let dao = AccountAddress::from_hex_literal("0x2222")?;
    let token_type = "0x2::test::TEST";
    let coin_type = format!("0x2::coin::Coin<{}>", token_type);
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    set_native_supply_for_test(&mut state, base.total_supply + 500)?;

    let native_coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            owner,
            native_coin_type.clone(),
            coin_object_data([0xaa; UID_SIZE], 500),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;
    assert_eq!(state.resolve_owner_native_balance(owner)?, 500);

    let mut gas_only = ChangeSet::new();
    gas_only.collect_gas(dao, 210);
    gas_only.gas_object_refs.push(ObjectRef::new("0xaaaa", 1, "0xdigest".to_string()));
    gas_only.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(owner, native_coin_type, coin_object_data([0xaa; UID_SIZE], 500), 2),
    ));
    state.apply_changeset(&gas_only)?;
    assert_eq!(state.resolve_owner_native_balance(owner)?, 290);
    assert_eq!(state.resolve_owner_native_balance(dao)?, 210);

    let mut mint = ChangeSet::new();
    mint.add_treasury(owner, token_type.to_string(), 1_000);
    mint.created_objects.push((
        "0xcafe".to_string(),
        address_owned_object(owner, coin_type, coin_object_data([0u8; UID_SIZE], 1_000), 1),
    ));
    state.apply_changeset(&mint)?;

    assert_eq!(state.resolve_owner_native_balance(owner)?, 290);
    assert_eq!(state.resolve_owner_token_balance(owner, token_type)?, 1_000);
    state.validate_supply_invariants()?;

    Ok(())
}

#[test]
fn native_coin_object_transfer_applies_gas_delta_without_supply_overcount() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let bob = AccountAddress::from_hex_literal("0x2222")?;
    let gas_collector = AccountAddress::from_hex_literal("0x3333")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    set_native_supply_for_test(&mut state, base.total_supply + 1_000)?;

    let coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    let alice_coin_data = coin_object_data([0u8; UID_SIZE], 1_000u64);
    let mut init = ChangeSet::new();
    init.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(alice, coin_type.clone(), alice_coin_data, 1),
    ));
    state.apply_changeset(&init)?;

    let alice_remaining_data = coin_object_data([0u8; UID_SIZE], 900u64);
    let bob_coin_data = coin_object_data_with_leading_byte(0xbb, 100u64);

    let mut transfer = ChangeSet::new();
    transfer.collect_gas(gas_collector, 10);
    transfer.gas_object_refs.push(ObjectRef::new("0xaaaa", 1, "0xdigest".to_string()));
    transfer.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(alice, coin_type.clone(), alice_remaining_data, 2),
    ));
    transfer
        .created_objects
        .push(("0xbbbb".to_string(), address_owned_object(bob, coin_type, bob_coin_data, 1)));

    state.apply_changeset(&transfer)?;

    assert_eq!(state.resolve_owner_native_balance(alice)?, 890);
    assert_eq!(state.resolve_owner_native_balance(bob)?, 100);
    assert_eq!(state.resolve_owner_native_balance(gas_collector)?, 10);
    assert_eq!(
        state.token_supply_summary(GAS_COIN)?.wallet_visible_supply,
        base.wallet_visible_supply + 1_000
    );
    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.accounted_supply, summary.total_supply);
    state.validate_supply_invariants()?;

    Ok(())
}

#[test]
fn native_coin_incoming_transfer_updates_recipient_ledger_with_prior_coins() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let bob = AccountAddress::from_hex_literal("0x2222")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    let alice_amount = 100_000_000_000u64;
    let bob_amount = 1_100_000_000u64;
    set_native_supply_for_test(&mut state, base.total_supply + alice_amount + bob_amount)?;

    let coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    let mut setup = ChangeSet::new();
    setup.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            alice,
            coin_type.clone(),
            coin_object_data([0xaau8; UID_SIZE], alice_amount),
            1,
        ),
    ));
    setup.created_objects.push((
        "0xbbbb".to_string(),
        address_owned_object(
            bob,
            coin_type.clone(),
            coin_object_data([0xbbu8; UID_SIZE], bob_amount),
            1,
        ),
    ));
    state.apply_changeset(&setup)?;

    let mut transfer = ChangeSet::new();
    transfer.add_deleted_object("0xaaaa".to_string());
    transfer.created_objects.push((
        "0xcccc".to_string(),
        address_owned_object(bob, coin_type, coin_object_data([0xccu8; UID_SIZE], alice_amount), 1),
    ));
    state.apply_changeset(&transfer)?;

    assert_eq!(state.resolve_owner_native_balance(bob)?, bob_amount + alice_amount);
    assert_eq!(state.resolve_owner_native_balance(alice)?, 0);
    state.validate_supply_invariants()?;
    Ok(())
}

#[test]
fn native_token_balance_hints_do_not_double_count_transfers() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let bob = AccountAddress::from_hex_literal("0x2222")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    set_native_supply_for_test(&mut state, base.total_supply + 1_000)?;

    let coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            alice,
            coin_type.clone(),
            coin_object_data([0xaa; UID_SIZE], 1_000),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;
    let before_summary = state.token_supply_summary(GAS_COIN)?;

    let mut transfer = ChangeSet::new();
    transfer.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(alice, coin_type.clone(), coin_object_data([0xaa; UID_SIZE], 900), 2),
    ));
    transfer.created_objects.push((
        "0xbbbb".to_string(),
        address_owned_object(bob, coin_type, coin_object_data([0xbb; UID_SIZE], 100), 1),
    ));

    state.apply_changeset(&transfer)?;

    assert_eq!(state.resolve_owner_native_balance(alice)?, 900);
    assert_eq!(state.resolve_owner_native_balance(bob)?, 100);
    assert_eq!(
        state.token_supply_summary(GAS_COIN)?.wallet_visible_supply,
        before_summary.wallet_visible_supply
    );
    state.validate_supply_invariants()?;

    Ok(())
}

#[test]
fn empty_changeset_preserves_native_balance() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;

    set_native_supply_for_test(&mut state, base.total_supply + 1_000)?;
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            alice,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0xaa; UID_SIZE], 1_000),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    let transfer = ChangeSet::new();
    state.apply_changeset(&transfer)?;

    assert_eq!(
        state.resolve_owner_native_balance(alice)?,
        1_000,
        "an empty changeset must not mint or burn native balance"
    );
    assert_eq!(
        state.token_supply_summary(GAS_COIN)?.wallet_visible_supply,
        base.wallet_visible_supply + 1_000
    );
    state.validate_supply_invariants()?;

    Ok(())
}

#[test]
fn owner_modules_are_empty_without_package_objects() -> Result<()> {
    let state = StateManager::new_in_memory();
    let missing = AccountAddress::from_hex_literal("0x4242")?;

    assert!(state.owner_modules(missing)?.is_empty());

    Ok(())
}

#[test]
fn native_coin_object_full_transfer_subtracts_gas_from_moved_coin() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let bob = AccountAddress::from_hex_literal("0x2222")?;
    let gas_collector = AccountAddress::from_hex_literal("0x3333")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    set_native_supply_for_test(&mut state, base.total_supply + 1_000)?;

    let coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    let alice_coin_data = coin_object_data([0u8; UID_SIZE], 1_000u64);
    let mut init = ChangeSet::new();
    init.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(alice, coin_type.clone(), alice_coin_data, 1),
    ));
    state.apply_changeset(&init)?;

    let moved_coin_data = coin_object_data([0u8; UID_SIZE], 1_000u64);

    let mut transfer = ChangeSet::new();
    transfer.collect_gas(gas_collector, 10);
    transfer.gas_object_refs.push(ObjectRef::new("0xaaaa", 1, "0xdigest".to_string()));
    transfer
        .created_objects
        .push(("0xaaaa".to_string(), address_owned_object(bob, coin_type, moved_coin_data, 2)));

    state.apply_changeset(&transfer)?;

    assert_eq!(state.resolve_owner_native_balance(alice)?, 0);
    assert_eq!(state.resolve_owner_native_balance(bob)?, 990);
    assert_eq!(state.resolve_owner_native_balance(gas_collector)?, 10);
    assert_eq!(
        state.token_supply_summary(GAS_COIN)?.wallet_visible_supply,
        base.wallet_visible_supply + 1_000
    );
    state.validate_supply_invariants()?;

    Ok(())
}

#[test]
fn object_backed_gas_recompute_tracks_coin_objects() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let gas_collector = AccountAddress::from_hex_literal("0x3333")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    set_native_supply_for_test(&mut state, base.total_supply + 1_000)?;

    let coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    let coin_data = coin_object_data([0u8; UID_SIZE], 1_000u64);

    let mut init = ChangeSet::new();
    init.created_objects
        .push(("0xaaaa".to_string(), address_owned_object(alice, coin_type.clone(), coin_data, 1)));
    state.apply_changeset(&init)?;
    assert_eq!(state.resolve_owner_native_balance(alice)?, 1_000);

    // First object-backed gas call: Move writes the reduced coin and the state
    // layer materializes the DAO fee coin.
    let mut first_call = ChangeSet::new();
    first_call.collect_gas(gas_collector, 7);
    first_call.gas_object_refs.push(ObjectRef::new("0xaaaa", 1, "0xdigest".to_string()));
    first_call.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(alice, coin_type.clone(), coin_object_data([0u8; UID_SIZE], 1_000), 2),
    ));
    state.apply_changeset(&first_call)?;
    assert_eq!(state.resolve_owner_native_balance(alice)?, 993);
    assert_eq!(state.resolve_owner_native_balance(gas_collector)?, 7);

    // A later object-backed call must derive from the current coin object.
    let mut second_call = ChangeSet::new();
    second_call.collect_gas(gas_collector, 3);
    second_call.gas_object_refs.push(ObjectRef::new("0xaaaa", 2, "0xdigest".to_string()));
    second_call.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(alice, coin_type, coin_object_data([0u8; UID_SIZE], 993), 3),
    ));
    state.apply_changeset(&second_call)?;

    assert_eq!(state.resolve_owner_native_balance(alice)?, 990);
    assert_eq!(state.resolve_owner_native_balance(gas_collector)?, 10);
    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.accounted_supply, summary.total_supply);

    Ok(())
}

#[test]
fn declared_gas_object_debits_only_its_owner_when_other_coins_are_mutated() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let bob = AccountAddress::from_hex_literal("0x2222")?;
    let gas_collector = AccountAddress::from_hex_literal("0x3333")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    set_native_supply_for_test(&mut state, base.total_supply + 2_000)?;

    let coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    let alice_coin_data = coin_object_data([0u8; UID_SIZE], 1_000u64);
    let bob_coin_data = coin_object_data_with_leading_byte(0xbb, 1_000u64);
    let mut init = ChangeSet::new();
    init.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(alice, coin_type.clone(), alice_coin_data, 1),
    ));
    init.created_objects.push((
        "0xbbbb".to_string(),
        address_owned_object(bob, coin_type.clone(), bob_coin_data, 1),
    ));
    state.apply_changeset(&init)?;

    // Move writes the pre-gas coin; the state layer applies the fee.
    let alice_touched = coin_object_data([0u8; UID_SIZE], 1_000u64);
    let bob_touched = coin_object_data_with_leading_byte(0xbb, 1_000u64);
    let mut changeset = ChangeSet::new();
    changeset.collect_gas(gas_collector, 7);
    changeset.gas_object_refs.push(ObjectRef::new("0xaaaa", 1, "0xdigest".to_string()));
    changeset.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(alice, coin_type.clone(), alice_touched, 2),
    ));
    changeset
        .created_objects
        .push(("0xbbbb".to_string(), address_owned_object(bob, coin_type, bob_touched, 2)));

    state.apply_changeset(&changeset)?;

    assert_eq!(state.resolve_owner_native_balance(alice)?, 993);
    assert_eq!(state.resolve_owner_native_balance(bob)?, 1_000);
    assert_eq!(state.resolve_owner_native_balance(gas_collector)?, 7);
    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.accounted_supply, summary.total_supply);

    Ok(())
}

#[test]
fn explicit_gas_object_debits_only_the_declared_gas_owner() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let bob = AccountAddress::from_hex_literal("0x2222")?;
    let gas_collector = AccountAddress::from_hex_literal("0x3333")?;
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;
    set_native_supply_for_test(&mut state, base.total_supply + 2_000)?;

    let coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    let alice_coin_data = coin_object_data([0u8; UID_SIZE], 1_000u64);
    let bob_coin_data = coin_object_data_with_leading_byte(0xbb, 1_000u64);
    let mut init = ChangeSet::new();
    init.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(alice, coin_type.clone(), alice_coin_data, 1),
    ));
    init.created_objects.push((
        "0xbbbb".to_string(),
        address_owned_object(bob, coin_type.clone(), bob_coin_data, 1),
    ));
    state.apply_changeset(&init)?;

    // Only the declared gas object is debited. A coin merely written by Move
    // stays intact, otherwise the fee would be burned twice.
    let bob_touched = coin_object_data_with_leading_byte(0xbb, 1_000u64);
    let mut changeset = ChangeSet::new();
    changeset.collect_gas(gas_collector, 7);
    changeset.gas_object_refs.push(ObjectRef::new("0xaaaa".to_string(), 1, "0xdigest".to_string()));
    changeset
        .created_objects
        .push(("0xbbbb".to_string(), address_owned_object(bob, coin_type, bob_touched, 2)));

    state.apply_changeset(&changeset)?;

    assert_eq!(state.resolve_owner_native_balance(alice)?, 993);
    assert_eq!(state.resolve_owner_native_balance(bob)?, 1_000);
    assert_eq!(state.resolve_owner_native_balance(gas_collector)?, 7);
    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.accounted_supply, summary.total_supply);

    Ok(())
}

#[test]
fn custom_token_mint_keeps_native_supply_object_only() -> Result<()> {
    let sender = AccountAddress::from_hex_literal("0x1111")?;
    let gas_collector = AccountAddress::from_hex_literal("0x3333")?;
    let custom_token = "0x2::usdc::USDC";
    let custom_coin_type = format!("0x2::coin::Coin<{}>", custom_token);
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;

    let native_coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    set_native_supply_for_test(&mut state, base.total_supply + 10_000)?;
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            sender,
            native_coin_type.clone(),
            coin_object_data([0xaa; UID_SIZE], 10_000),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    let mut mint = ChangeSet::new();
    mint.collect_gas(gas_collector, 210);
    mint.gas_object_refs.push(ObjectRef::new("0xaaaa", 1, "0xdigest".to_string()));
    mint.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            sender,
            native_coin_type,
            coin_object_data([0xaa; UID_SIZE], 10_000),
            2,
        ),
    ));
    mint.add_treasury(sender, custom_token.to_string(), 1_000);
    let custom_coin_data = coin_object_data([0u8; UID_SIZE], 1_000u64);
    mint.created_objects.push((
        "0xc001".to_string(),
        address_owned_object(sender, custom_coin_type, custom_coin_data, 1),
    ));

    state.apply_changeset(&mint)?;

    assert_eq!(
        state.token_supply_summary(GAS_COIN)?.wallet_visible_supply,
        base.wallet_visible_supply + 10_000
    );
    assert_eq!(state.resolve_owner_native_balance(sender)?, 9_790);
    assert_eq!(state.resolve_owner_native_balance(gas_collector)?, 210);
    assert_eq!(state.token_supply_summary(custom_token)?.wallet_visible_supply, 1_000);
    state.validate_supply_invariants()?;

    Ok(())
}

#[test]
fn native_transfer_to_dao_accounts_object_balance_and_gas_credit() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let bob = AccountAddress::from_hex_literal(kanari_types::address::Address::DAO_ADDRESS)?;
    let gas_collector = bob;
    let coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;

    set_native_supply_for_test(&mut state, base.total_supply + 1_000)?;

    let sender_coin_before = coin_object_data([0xAA; UID_SIZE], 1_000u64);
    let mut initial = ChangeSet::new();
    initial.created_objects.push((
        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        address_owned_object(alice, coin_type.clone(), sender_coin_before, 1),
    ));
    state.apply_changeset(&initial)?;

    let sender_coin_after = coin_object_data([0xAA; UID_SIZE], 800u64);

    let recipient_coin = coin_object_data([0xBB; UID_SIZE], 200u64);

    let mut transfer = ChangeSet::new();
    transfer.collect_gas(gas_collector, 10);
    transfer.gas_object_refs.push(ObjectRef::new(
        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        1,
        "0xdigest".to_string(),
    ));
    transfer.created_objects.push((
        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        address_owned_object(alice, coin_type.clone(), sender_coin_after, 2),
    ));
    transfer.created_objects.push((
        "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        address_owned_object(bob, coin_type.clone(), recipient_coin, 1),
    ));
    state.apply_changeset(&transfer)?;

    assert_eq!(
        state.resolve_owner_native_balance(alice)?,
        790,
        "sender must lose transfer amount plus gas based on canonical coin objects"
    );
    assert_eq!(
        state.resolve_owner_native_balance(bob)?,
        210,
        "recipient must receive the transferred native coin amount plus gas credit"
    );
    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.accounted_supply, summary.total_supply);

    let sender_coin_second = coin_object_data([0xAA; UID_SIZE], 690u64);
    let recipient_coin_second = coin_object_data([0xCC; UID_SIZE], 100u64);

    let mut second_transfer = ChangeSet::new();
    second_transfer.collect_gas(bob, 10);
    second_transfer.gas_object_refs.push(ObjectRef::new(
        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        2,
        "0xdigest".to_string(),
    ));
    second_transfer.created_objects.push((
        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        address_owned_object(alice, coin_type.clone(), sender_coin_second, 3),
    ));
    second_transfer.created_objects.push((
        "0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".to_string(),
        address_owned_object(bob, coin_type.clone(), recipient_coin_second, 1),
    ));
    state.apply_changeset(&second_transfer)?;

    assert_eq!(state.resolve_owner_native_balance(alice)?, 680);
    assert_eq!(
        state.resolve_owner_native_balance(bob)?,
        320,
        "DAO must preserve prior gas credits while receiving another object and gas credit"
    );
    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.accounted_supply, summary.total_supply);

    Ok(())
}

#[test]
fn deleting_coin_discards_its_prior_mutable_writeback() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let mut changeset = ChangeSet::new();
    changeset.created_objects.push((
        "0xc001".to_string(),
        address_owned_object(
            owner,
            "0x2::coin::Coin<0x2::usd::USD>".to_string(),
            coin_object_data([1u8; UID_SIZE], 10),
            2,
        ),
    ));

    changeset.add_deleted_object("0xc001".to_string());

    assert!(changeset.created_objects.is_empty());
    assert_eq!(changeset.deleted_objects.len(), 1);
    Ok(())
}

#[test]
fn apply_changeset_rejects_non_native_token_supply_overcount_atomically() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let token_type = "0x2::testusd::TUSD";
    let cap_type = format!("0x2::coin::TreasuryCap<{}>", token_type);
    let coin_type = format!("0x2::coin::Coin<{}>", token_type);
    let mut state = StateManager::new_in_memory();

    let mut setup = ChangeSet::new();
    setup.created_objects.push((
        "0xcafe".to_string(),
        address_owned_object(owner, cap_type, coin_object_data([0u8; UID_SIZE], 100), 1),
    ));
    setup.created_objects.push((
        "0xbeef".to_string(),
        address_owned_object(owner, coin_type.clone(), coin_object_data([1u8; UID_SIZE], 100), 1),
    ));
    state.apply_changeset(&setup)?;

    let mut over_mint = ChangeSet::new();
    over_mint.created_objects.push((
        "0xbad1".to_string(),
        address_owned_object(owner, coin_type, coin_object_data([2u8; UID_SIZE], 1), 1),
    ));
    let error = state
        .apply_changeset(&over_mint)
        .expect_err("non-native supply overcount must be rejected");

    assert!(error.to_string().contains("fungible token supply overcount"));
    assert!(state.get_object("0xbad1")?.is_none());
    assert_eq!(state.resolve_owner_token_balance(owner, token_type)?, 100);
    Ok(())
}

#[test]
fn generic_supply_validation_counts_locked_token_from_holder_object() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let token_type = "0x2::usdc::USDC";
    let cap_type = format!("0x2::coin::TreasuryCap<{}>", token_type);
    let coin_type = format!("0x2::coin::Coin<{}>", token_type);
    let mut state = StateManager::new_in_memory();
    let module_address = publish_locked_holder_module(&mut state)?;

    let mut setup = ChangeSet::new();
    setup.created_objects.push((
        "0xcafe".to_string(),
        address_owned_object(owner, cap_type, coin_object_data([0u8; UID_SIZE], 100), 1),
    ));
    setup.created_objects.push((
        "0xbeef".to_string(),
        address_owned_object(owner, coin_type, coin_object_data([1u8; UID_SIZE], 90), 1),
    ));
    setup.created_objects.push((
        "0xcbba".to_string(),
        address_owned_object(
            owner,
            format!("{}::locked_holder::Vault<{}>", module_address, token_type),
            locked_vault_data([0xcb; UID_SIZE], &coin_object_data([0xba; UID_SIZE], 10)),
            1,
        ),
    ));
    state.apply_changeset(&setup)?;

    let summary = state.token_supply_summary(token_type)?;
    assert_eq!(summary.wallet_visible_supply, 90);
    assert_eq!(summary.object_locked_supply, 10);
    assert_eq!(summary.accounted_supply, 100);
    state.validate_supply_invariants()?;
    state.validate_no_lost_tokens()?;
    Ok(())
}

#[test]
fn custom_token_mint_updates_supply_from_treasury_cap_object() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let token_type = "0x2::usdc::USDC";
    let cap_type = format!("0x2::coin::TreasuryCap<{}>", token_type);
    let coin_type = format!("0x2::coin::Coin<{}>", token_type);
    let mut state = StateManager::new_in_memory();

    let setup_cap_data = coin_object_data([0u8; UID_SIZE], 0u64);
    let mut setup = ChangeSet::new();
    setup.created_objects.push((
        "0xcafe".to_string(),
        address_owned_object(owner, cap_type.clone(), setup_cap_data, 1),
    ));
    state.apply_changeset(&setup)?;
    assert_eq!(state.token_supply_summary(token_type)?.total_supply, 0);

    let mint_cap_data = coin_object_data([0u8; UID_SIZE], 1_000_000u64);
    let mut mint = ChangeSet::new();
    mint.created_objects
        .push(("0xcafe".to_string(), address_owned_object(owner, cap_type, mint_cap_data, 2)));
    let minted_coin_data = coin_object_data([0u8; UID_SIZE], 1_000_000u64);
    mint.created_objects
        .push(("0xbeef".to_string(), address_owned_object(owner, coin_type, minted_coin_data, 1)));

    state.apply_changeset(&mint)?;

    let summary = state.token_supply_summary(token_type)?;
    assert_eq!(summary.total_supply, 1_000_000);
    assert_eq!(summary.wallet_visible_supply, 1_000_000);
    assert_eq!(summary.object_locked_supply, 0);
    state.validate_supply_invariants()?;

    Ok(())
}

#[test]
fn custom_token_incoming_coin_adds_to_existing_wallet_balance() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let token_type = "0x2::usdc::USDC";
    let cap_type = format!("0x2::coin::TreasuryCap<{}>", token_type);
    let coin_type = format!("0x2::coin::Coin<{}>", token_type);
    let mut state = StateManager::new_in_memory();

    let cap_data = coin_object_data([0u8; UID_SIZE], 200u64);
    let first_coin_data = coin_object_data([0u8; UID_SIZE], 100u64);

    let mut setup = ChangeSet::new();
    setup
        .created_objects
        .push(("0xcafe".to_string(), address_owned_object(owner, cap_type, cap_data, 1)));
    setup.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(owner, coin_type.clone(), first_coin_data, 1),
    ));
    // This test intentionally leaves part of issuance unaccounted while
    // exercising object-derived wallet aggregation. Strict no-lost validation
    // must reject the remainder; bounds-only validation still accepts it.
    state.apply_changeset_without_supply_validation(&setup)?;
    assert_eq!(state.resolve_owner_token_balance(owner, token_type)?, 100);

    let incoming_coin_data = coin_object_data([0u8; UID_SIZE], 50u64);
    let mut incoming = ChangeSet::new();
    incoming.created_objects.push((
        "0xbbbb".to_string(),
        address_owned_object(owner, coin_type, incoming_coin_data, 1),
    ));
    state.apply_changeset_without_supply_validation(&incoming)?;

    assert_eq!(
        state.resolve_owner_token_balance(owner, token_type)?,
        150,
        "incoming token coin must add to existing wallet balance"
    );
    let summary = state.token_supply_summary(token_type)?;
    assert_eq!(summary.total_supply, 200);
    assert_eq!(summary.wallet_visible_supply, 150);
    assert_eq!(summary.object_locked_supply, 0);
    assert_eq!(summary.accounted_supply, 150);
    assert!(state.validate_no_lost_tokens().is_err());
    state.validate_supply_invariants()?;

    Ok(())
}

#[test]
fn custom_token_mint_updates_native_supply_from_coin_objects() -> Result<()> {
    let sender = AccountAddress::from_hex_literal("0x1111")?;
    let gas_collector = AccountAddress::from_hex_literal("0x3333")?;
    let custom_token = "0x2::usdc::USDC";
    let custom_coin_type = format!("0x2::coin::Coin<{}>", custom_token);
    let mut state = StateManager::new_in_memory();
    let base = state.token_supply_summary(GAS_COIN)?;

    let native_coin_type = format!("0x2::coin::Coin<{}>", GAS_COIN);
    set_native_supply_for_test(&mut state, base.total_supply + 10_000)?;
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            sender,
            native_coin_type.clone(),
            coin_object_data([0xaa; UID_SIZE], 10_000),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    let mut mint = ChangeSet::new();
    mint.collect_gas(gas_collector, 210);
    mint.gas_object_refs.push(ObjectRef::new("0xaaaa", 1, "0xdigest".to_string()));
    mint.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            sender,
            native_coin_type,
            coin_object_data([0xaa; UID_SIZE], 10_000),
            2,
        ),
    ));
    mint.add_treasury(sender, custom_token.to_string(), 1_000);
    let custom_coin_data = coin_object_data([0u8; UID_SIZE], 1_000u64);
    mint.created_objects.push((
        "0xc002".to_string(),
        address_owned_object(sender, custom_coin_type, custom_coin_data, 1),
    ));

    state.apply_changeset(&mint)?;

    assert_eq!(state.resolve_owner_native_balance(sender)?, 9_790);
    assert_eq!(state.resolve_owner_native_balance(gas_collector)?, 210);
    assert_eq!(
        state.token_supply_summary(GAS_COIN)?.wallet_visible_supply,
        base.wallet_visible_supply + 10_000
    );
    assert_eq!(state.token_supply_summary(custom_token)?.total_supply, 1_000);
    assert_eq!(state.token_supply_summary(custom_token)?.wallet_visible_supply, 1_000);
    state.validate_supply_invariants()?;

    Ok(())
}

#[test]
fn object_locked_native_supply_is_read_from_holder_object_bytes() -> Result<()> {
    let sender = AccountAddress::from_hex_literal("0x1111")?;
    let holder_owner = AccountAddress::from_hex_literal("0x2222")?;
    let mut state = StateManager::new_in_memory();
    let module_address = publish_locked_holder_module(&mut state)?;
    let base = state.token_supply_summary(GAS_COIN)?;

    set_native_supply_for_test(&mut state, base.total_supply + 10_000)?;
    let mut seed = ChangeSet::new();
    seed.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            sender,
            format!("0x2::coin::Coin<{}>", GAS_COIN),
            coin_object_data([0xaa; UID_SIZE], 9_000),
            1,
        ),
    ));
    seed.created_objects.push((
        "0xbbbb".to_string(),
        address_owned_object(
            holder_owner,
            format!("{}::locked_holder::Vault<{}>", module_address, GAS_COIN),
            locked_vault_data([0xbb; UID_SIZE], &coin_object_data([0xcc; UID_SIZE], 1_000)),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    assert_eq!(state.resolve_owner_native_balance(sender)?, 9_000);
    assert_eq!(state.resolve_owner_native_balance(holder_owner)?, 0);

    let summary = state.token_supply_summary(GAS_COIN)?;
    assert_eq!(summary.total_supply, base.total_supply + 10_000);
    assert_eq!(summary.wallet_visible_supply, base.wallet_visible_supply + 9_000);
    assert_eq!(summary.object_locked_supply, 1_000);
    assert_eq!(summary.accounted_supply, summary.total_supply);
    state.validate_no_lost_tokens()?;

    Ok(())
}

#[test]
fn object_locked_supply_decodes_primitive_fields_before_coin() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let token_type = "0x2::test::TEST";
    let mut state = StateManager::new_in_memory();
    let module_address = publish_locked_holder_module(&mut state)?;

    let mut seed = ChangeSet::new();
    seed.add_treasury(owner, token_type.to_string(), 42);
    seed.created_objects.push((
        "0xcccc".to_string(),
        address_owned_object(
            owner,
            format!("{}::locked_holder::Mixed<{}>", module_address, token_type),
            locked_mixed_data([0xcc; UID_SIZE], &coin_object_data([0xdd; UID_SIZE], 42)),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    let summary = state.token_supply_summary(token_type)?;
    assert_eq!(summary.wallet_visible_supply, 0);
    assert_eq!(summary.object_locked_supply, 42);
    assert_eq!(summary.accounted_supply, summary.total_supply);
    state.validate_no_lost_tokens()?;

    Ok(())
}

#[test]
fn embedded_coin_matching_a_standalone_object_is_counted_once() -> Result<()> {
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let token_type = "0x2::test::TEST";
    let mut state = StateManager::new_in_memory();
    let module_address = publish_locked_holder_module(&mut state)?;
    let coin_data = coin_object_data([0xaa; UID_SIZE], 100u64);

    let mut seed = ChangeSet::new();
    seed.add_treasury(owner, token_type.to_string(), 100);
    seed.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            owner,
            format!("0x2::coin::Coin<{}>", token_type),
            coin_data.clone(),
            1,
        ),
    ));
    seed.created_objects.push((
        "0xbbbb".to_string(),
        address_owned_object(
            owner,
            format!("{}::locked_holder::Vault<{}>", module_address, token_type),
            locked_vault_data([0xbb; UID_SIZE], &coin_data),
            1,
        ),
    ));
    state.apply_changeset(&seed)?;

    let summary = state.token_supply_summary(token_type)?;
    assert_eq!(summary.wallet_visible_supply, 0);
    assert_eq!(summary.object_locked_supply, 100);
    assert_eq!(summary.accounted_supply, 100);
    state.validate_no_lost_tokens()?;

    Ok(())
}

/// E2E for the THB decimals incident: the canonical `CoinMetadata<THB>`
/// object must be read directly as decimals 6 (not a default), with name/symbol
/// in Move declaration order and resolvable under both `0x2` and `0x02`
/// spellings, so raw `100_000_000` displays as `100` THB.
#[test]
fn thb_metadata_decimals_six_end_to_end() -> Result<()> {
    #[derive(serde::Serialize)]
    struct TestMoveString {
        bytes: Vec<u8>,
    }
    #[derive(serde::Serialize)]
    struct TestMoveUrl {
        url: TestMoveString,
    }
    #[derive(serde::Serialize)]
    struct TestMoveOption {
        vec: Vec<TestMoveUrl>,
    }
    // Field order mirrors kanari_system::coin::CoinMetadata:
    // id, decimals, name, symbol, description, icon_url.
    #[derive(serde::Serialize)]
    struct TestCoinMetadata {
        id: AccountAddress,
        decimals: u8,
        name: TestMoveString,
        symbol: TestMoveString,
        description: TestMoveString,
        icon_url: TestMoveOption,
    }

    fn coin_metadata_changeset(token_type: &str, id: AccountAddress, data: Vec<u8>) -> ChangeSet {
        let owner = AccountAddress::from_hex_literal("0x1111")
            .invariant("metadata test owner must be valid");
        let mut changeset = ChangeSet::new();
        changeset.created_objects.push((
            id.to_hex_literal(),
            CreatedObject {
                owner,
                owner_kind: ObjectOwnerKind::Immutable,
                uid: Some(kanari_types::object::UIDRecord::new(id)),
                id: None,
                type_name: CoinModule::coin_metadata_type(token_type),
                data,
                version: 1,
            },
        ));
        changeset
    }

    let token_type = "0xabc::thb::THB";
    let meta_id = AccountAddress::from_hex_literal("0xdead")?;
    let data = bcs::to_bytes(&TestCoinMetadata {
        id: meta_id,
        decimals: 6,
        name: TestMoveString { bytes: b"THB Token".to_vec() },
        symbol: TestMoveString { bytes: b"THB".to_vec() },
        description: TestMoveString { bytes: vec![] },
        icon_url: TestMoveOption { vec: vec![] },
    })?;

    let mut state = StateManager::new_in_memory();
    state.apply_changeset(&coin_metadata_changeset(token_type, meta_id, data))?;

    // Decimals must be exactly 6 â€” no silent 9 default.
    assert_eq!(state.get_token_decimals(token_type)?, Some(6));
    // Name/symbol must not be swapped (parser order matches Move).
    assert_eq!(state.get_token_name(token_type)?.as_deref(), Some("THB Token"));
    assert_eq!(state.get_token_symbol(token_type)?.as_deref(), Some("THB"));
    // Raw-spelling lookup hits the canonical object through type normalization.
    assert_eq!(state.get_token_decimals("0x000abc::thb::THB")?, Some(6));

    // Display math: 100 THB in base units renders as 100, not 100,000,000.
    let raw: u64 = 100_000_000;
    let decimals = state
        .get_token_decimals(token_type)?
        .unwrap_or_else(|| panic!("THB decimals must come from the metadata object"));
    assert_eq!(decimals, 6);
    let scale = 10u64.checked_pow(decimals as u32).expect("decimals overflow");
    assert_eq!(raw / scale, 100);
    assert_eq!(raw % scale, 0);

    // Corrupt object bytes never yield bogus decimals.
    let corrupt_id = AccountAddress::from_hex_literal("0xbeef")?;
    let mut corrupt = vec![0u8; 33];
    corrupt[32] = 255;
    state.apply_changeset(&coin_metadata_changeset("0xabc::corrupt::C", corrupt_id, corrupt))?;
    assert_eq!(state.get_token_decimals("0xabc::corrupt::C")?, None);

    Ok(())
}

#[test]
fn coin_metadata_is_read_from_object_not_scalar_cache() -> Result<()> {
    let token_type = "0xabc::object::OBJ";
    let meta_id = AccountAddress::from_hex_literal("0xc0ffee")?;
    #[derive(serde::Serialize)]
    struct TestCoinMetadata {
        id: AccountAddress,
        decimals: u8,
        name: Vec<u8>,
        symbol: Vec<u8>,
        description: Vec<u8>,
        icon_url: Vec<Vec<u8>>,
    }

    let data = bcs::to_bytes(&TestCoinMetadata {
        id: meta_id,
        decimals: 6,
        name: b"Object Token".to_vec(),
        symbol: b"OBJ".to_vec(),
        description: vec![],
        icon_url: vec![],
    })?;
    let owner = AccountAddress::from_hex_literal("0x1111")?;
    let mut changeset = ChangeSet::new();
    changeset.created_objects.push((
        meta_id.to_hex_literal(),
        CreatedObject {
            owner,
            owner_kind: ObjectOwnerKind::Immutable,
            uid: Some(kanari_types::object::UIDRecord::new(meta_id)),
            id: None,
            type_name: CoinModule::coin_metadata_type(token_type),
            data,
            version: 1,
        },
    ));

    let mut state = StateManager::new_in_memory();
    state.apply_changeset(&changeset)?;

    assert_eq!(state.get_token_decimals(token_type)?, Some(6));
    assert_eq!(state.get_token_symbol(token_type)?.as_deref(), Some("OBJ"));
    Ok(())
}

/// Holder membership is derived directly from canonical coin objects on every
/// read, so it follows object creation and deletion without an index rebuild.
#[test]
fn token_holders_are_derived_from_coin_objects() -> Result<()> {
    let token = "0xabc::thb::THB";
    let coin_type = format!("0x2::coin::Coin<{}>", token);
    let alice = AccountAddress::from_hex_literal("0xa11ce")?;
    let bob = AccountAddress::from_hex_literal("0xb0b")?;

    let mut state = StateManager::new_in_memory();
    assert!(state.token_holder_set(token)?.is_empty());

    let mut mint = ChangeSet::new();
    mint.add_treasury(alice, token.to_string(), 100_000_000);
    mint.created_objects.push((
        "0xaaaa".to_string(),
        address_owned_object(
            alice,
            coin_type.clone(),
            coin_object_data([0xaa; UID_SIZE], 100_000_000),
            1,
        ),
    ));
    state.apply_changeset(&mint)?;
    assert!(state.token_holder_set(token)?.contains(&alice));
    assert!(!state.token_holder_set(token)?.contains(&bob));

    // Draining the coin object removes membership immediately. Burn the
    // matching treasury supply too, otherwise fail-closed validation correctly
    // reports lost tokens.
    let mut drain = ChangeSet::new();
    drain.deleted_objects.push("0xaaaa".to_string());
    drain.add_treasury(alice, token.to_string(), 0);
    state.apply_changeset(&drain)?;
    assert!(!state.token_holder_set(token)?.contains(&alice));
    assert!(state.token_holder_set(token)?.is_empty());

    Ok(())
}

#[test]
fn genesis_seeds_gas_market_price_table_and_usd_treasury_objects() -> Result<()> {
    #[derive(serde::Deserialize)]
    struct MoveGasCoinConfig {
        coin_type: String,
        decimals: u8,
        active: bool,
    }

    let state = StateManager::new_in_memory();

    let treasury_type =
        kanari_types::coin::CoinModule::treasury_cap_type(kanari_types::usd_coin::USD_COIN);
    assert_eq!(state.get_objects_by_type(&treasury_type)?.len(), 1);
    let metadata_type = format!(
        "{}::CoinMetadata<{}>",
        kanari_types::coin::CoinModule::module_path(),
        kanari_types::usd_coin::USD_COIN
    );
    assert_eq!(state.get_objects_by_type(&metadata_type)?.len(), 1);

    let price_table_type =
        format!("{}::PriceTable", kanari_types::gas_market::GasMarketModule::module_path());
    let tables = state.get_objects_by_type(&price_table_type)?;
    assert_eq!(tables.len(), 1, "genesis must publish exactly one gas market PriceTable");
    let (_, table) = tables.into_iter().next().invariant("PriceTable exists");
    assert!(matches!(table.owner_kind, ObjectOwnerKind::Shared { .. }));

    let mut deserializer =
        bcs::Deserializer::new(&table.data[UID_SIZE + 2 * U64_SIZE..], bcs::MAX_CONTAINER_DEPTH);
    let configs = <Vec<MoveGasCoinConfig> as serde::Deserialize>::deserialize(&mut deserializer)
        .invariant("PriceTable configs must decode");
    let native = configs
        .iter()
        .find(|entry| entry.coin_type == kanari_types::gas_coin::GAS_COIN)
        .invariant("PriceTable must contain KANARI");
    assert_eq!(native.decimals, 9);
    assert!(native.active);
    let usd = configs
        .iter()
        .find(|entry| entry.coin_type == kanari_types::usd_coin::USD_COIN)
        .invariant("PriceTable must contain USD");
    assert_eq!(usd.decimals, 6);
    assert!(usd.active);

    Ok(())
}

/// Incremental SMT updates must reproduce the canonical root exactly, and are
/// far cheaper than recomputing the whole tree. This is the audit-first step
/// for making the persisted SMT authoritative again.
#[test]
fn incremental_smt_root_matches_full_recompute() -> Result<()> {
    use kanari_types::error::KanariUnwrapExt;
    use kanari_types::hash::bytes32_exact;
    use std::time::Instant;

    const N: u64 = 2_000;
    let mut state = StateManager::new_in_memory();
    let owner = AccountAddress::new([0x11u8; 32]);
    let object_key = |i: u64| crate::common::keys::object_key(&format!("0x{i:064x}"));
    for i in 1..=N {
        let id = format!("0x{i:064x}");
        let addr = AccountAddress::from_hex_literal(&id).invariant("hex address");
        let object = kanari_storage::object_storage::StoredObject {
            id: id.clone(),
            owner,
            owner_kind: ObjectOwnerKind::address_owner(&owner),
            type_name: "0x2::coin::Coin<0x2::kanari::KANARI>".to_string(),
            data: coin_object_data(addr.into_bytes(), i),
            version: 1,
        };
        state
            .store
            .save(&crate::common::keys::object_versioned_key(&id, object.version), &object)
            .invariant("save object versioned entry");
        state
            .store
            .save(&crate::common::keys::object_latest_key(&id), &object.version)
            .invariant("save object pointer");
        state
            .add_to_index_list(crate::common::keys::OBJECT_INDEX_KEY, id)
            .invariant("index object");
    }

    let full_root = state.try_compute_state_root()?;
    let dir = tempfile::tempdir()?;
    let tree = smt::SparseMerkleTree::open(Some(dir.path().join("smt")))?;
    let entries = state.try_canonical_state_snapshot()?.into_iter().collect::<Vec<_>>();
    tree.rebuild(&entries)?;
    assert_eq!(tree.root_hash()?.to_vec(), full_root, "rebuilt SMT root");

    // Delta: 1500 updates + 100 deletes (>1024, so the parallel SMT path runs).
    let mut updates = Vec::new();
    for i in 1..=1_500u64 {
        let id = format!("0x{i:064x}");
        let addr = AccountAddress::from_hex_literal(&id).invariant("hex address");
        let object = kanari_storage::object_storage::StoredObject {
            id: id.clone(),
            owner,
            owner_kind: ObjectOwnerKind::address_owner(&owner),
            type_name: "0x2::coin::Coin<0x2::kanari::KANARI>".to_string(),
            data: coin_object_data(addr.into_bytes(), 1_000_000 + i),
            version: 2,
        };
        state
            .store
            .save(&crate::common::keys::object_versioned_key(&id, object.version), &object)
            .invariant("save object versioned entry");
        state
            .store
            .save(&crate::common::keys::object_latest_key(&id), &object.version)
            .invariant("save object pointer");
        updates.push((object_key(i), bcs::to_bytes(&object).invariant("bcs object")));
    }
    let mut deletes = Vec::new();
    for i in 1_501..=1_600u64 {
        let id = format!("0x{i:064x}");
        // Deleting the latest pointer removes the object from the live set
        // (its versioned history entry remains, unreachable).
        state
            .store
            .delete(&crate::common::keys::object_latest_key(&id))
            .invariant("delete object pointer");
        state
            .remove_from_index_list(crate::common::keys::OBJECT_INDEX_KEY, &id)
            .invariant("unindex object");
        deletes.push(object_key(i));
    }

    let full_after = state.try_compute_state_root()?;
    let expected_root: [u8; 32] = bytes32_exact(&full_after, "root").invariant("32-byte root");
    let incremental_started = Instant::now();
    tree.apply_changes_with_root(&updates, &deletes, expected_root)?;
    let incremental_secs = incremental_started.elapsed().as_secs_f64();
    assert_eq!(tree.root_hash()?.to_vec(), full_after, "incremental SMT root");

    let full_started = Instant::now();
    let recomputed = state.try_compute_state_root()?;
    let full_secs = full_started.elapsed().as_secs_f64();
    assert_eq!(recomputed, full_after);
    eprintln!(
        "smt audit: entries={} incremental={:.6}s full_recompute={:.6}s",
        entries.len(),
        incremental_secs,
        full_secs
    );
    Ok(())
}
