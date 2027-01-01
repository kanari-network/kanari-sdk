use super::*;
use crate::keys::owned_objects_key;
use kanari_types::transaction::ObjectOwnerKind;

fn address_owner(owner: AccountAddress) -> ObjectOwnerKind {
    ObjectOwnerKind::address_owner(&owner)
}

fn stored(id: &str, owner: AccountAddress, tag: u8) -> StoredObject {
    StoredObject {
        id: id.to_string(),
        owner,
        owner_kind: address_owner(owner),
        type_name: "0x2::coin::Coin<0x2::kanari::KANARI>".to_string(),
        data: vec![tag],
        version: 1,
    }
}

fn store_test_object(store: &PersistentStore, obj: &StoredObject) -> Result<()> {
    let id = crate::ids::canonical_object_id(&obj.id).expect("canonical id");
    store.save(&crate::keys::object_versioned_key(&id, obj.version), obj)?;
    store.save(&crate::keys::object_latest_key(&id), &obj.version)?;
    Ok(())
}

fn delete_test_object(store: &PersistentStore, id: &str) -> Result<()> {
    let id = crate::ids::canonical_object_id(id).expect("canonical id");
    store.delete(&crate::keys::object_latest_key(&id))?;
    Ok(())
}

#[test]
fn startup_rebuilds_cache_from_object_records() -> Result<()> {
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let owner = AccountAddress::from_hex_literal("0x1")?;
    let a = "0x000000000000000000000000000000000000000000000000000000000000aaaa".to_string();
    let b = "0x000000000000000000000000000000000000000000000000000000000000bbbb".to_string();

    // Objects written directly (no index maintained by the writer), in
    // versioned layout: immutable entry + latest pointer.
    for (id, tag) in [(&a, 1u8), (&b, 2u8)] {
        store.save(&crate::keys::object_versioned_key(id, 1), &stored(id, owner, tag))?;
        store.save(&crate::keys::object_latest_key(id), &1u64)?;
    }

    let storage = ObjectStorage::new_with_store(store.clone())?;
    let objects = storage.get_objects_by_owner(&owner);
    assert_eq!(objects.len(), 2);
    assert_eq!(objects[0].id, a);
    assert_eq!(objects[1].id, b);

    // No persisted derived index may be (re)created by this backend.
    assert!(store.load::<Vec<String>>(b"object_index")?.is_none());
    assert!(store.load::<Vec<String>>(&owned_objects_key(&owner))?.is_none());
    Ok(())
}

#[test]
fn startup_ignores_legacy_object_index_keys() -> Result<()> {
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let owner = AccountAddress::from_hex_literal("0x1")?;
    let phantom = "0x000000000000000000000000000000000000000000000000000000000000deed".to_string();
    store.save(b"object_index", &vec![phantom.clone()])?;
    store.save(&owned_objects_key(&owner), &vec![phantom.clone()])?;
    store.save(&crate::keys::object_owned_objects_key(&owner), &vec![phantom.clone()])?;

    // New databases never create these keys; if an old one has them they are
    // ignored (never trusted) and the phantom id never enters the cache.
    let storage = ObjectStorage::new_with_store(store.clone())?;
    assert_eq!(storage.count(), 0);
    assert!(store.load::<Vec<String>>(b"object_index")?.is_some());
    Ok(())
}

#[test]
fn startup_rejects_malformed_object_record() -> Result<()> {
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let feed_id = "0x000000000000000000000000000000000000000000000000000000000000feed";
    store.apply_raw_changes(
        &[
            (crate::keys::object_versioned_key(feed_id, 1), vec![0x80]),
            (crate::keys::object_latest_key(feed_id), bcs::to_bytes(&1u64)?),
        ],
        &[],
    )?;

    let err = ObjectStorage::new_with_store(store)
        .err()
        .expect("malformed object record must fail startup");
    assert!(err.to_string().contains("failed to decode object"), "unexpected error: {err}");
    Ok(())
}

#[test]
fn delete_removes_object_record_and_leaves_no_index() -> Result<()> {
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let owner = AccountAddress::from_hex_literal("0x11")?;
    let object_id =
        "0x000000000000000000000000000000000000000000000000000000000000dddd".to_string();

    store_test_object(&store, &stored(&object_id, owner, 4))?;
    // Versioned layout: the immutable v1 entry plus its latest pointer are
    // the only records written (no legacy `object:<id>` key).
    assert!(
        store.load::<StoredObject>(&crate::keys::object_versioned_key(&object_id, 1))?.is_some()
    );
    assert_eq!(store.load::<u64>(&crate::keys::object_latest_key(&object_id))?, Some(1));
    assert!(store.load::<StoredObject>(&crate::keys::object_key(&object_id))?.is_none());

    delete_test_object(&store, &object_id)?;
    let storage = ObjectStorage::new_with_store(store.clone())?;
    assert!(store.load::<u64>(&crate::keys::object_latest_key(&object_id))?.is_none());
    // History is retained after delete; only the pointer is removed.
    assert!(
        store.load::<StoredObject>(&crate::keys::object_versioned_key(&object_id, 1))?.is_some()
    );
    assert!(storage.get_object(&object_id)?.is_none());
    assert!(store.load::<Vec<String>>(b"object_index")?.is_none());
    assert!(store.load::<Vec<String>>(&owned_objects_key(&owner))?.is_none());
    Ok(())
}

#[test]
fn prune_object_versions_keeps_latest_and_history() -> Result<()> {
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let owner = AccountAddress::from_hex_literal("0x1")?;
    let id = "0x000000000000000000000000000000000000000000000000000000000000aaaa";
    for version in 1..=3u64 {
        let mut object = stored(id, owner, version as u8);
        object.version = version;
        store.save(&crate::keys::object_versioned_key(id, version), &object)?;
    }
    store.save(&crate::keys::object_latest_key(id), &3u64)?;

    // keep_history = 1: latest (v3) + one older (v2) survive, v1 is pruned.
    assert_eq!(store.prune_object_versions(id, 1)?, 1);
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(id, 1))?.is_none());
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(id, 2))?.is_some());
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(id, 3))?.is_some());
    assert_eq!(store.load::<u64>(&crate::keys::object_latest_key(id))?, Some(3));

    // keep_history = 0 still never deletes the latest version/pointer.
    assert_eq!(store.prune_object_versions(id, 0)?, 1);
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(id, 2))?.is_none());
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(id, 3))?.is_some());
    Ok(())
}

#[test]
fn prune_skips_when_latest_pointer_names_missing_version() -> Result<()> {
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let owner = AccountAddress::from_hex_literal("0x1")?;
    let id = "0x000000000000000000000000000000000000000000000000000000000000dddd";
    let mut v57 = stored(id, owner, 7);
    v57.version = 57;
    store.save(&crate::keys::object_versioned_key(id, 57), &v57)?;
    // Corrupt/inconsistent state: pointer names v58 but blob v58 is absent.
    store.save(&crate::keys::object_latest_key(id), &58u64)?;

    // Fail-safe: do not delete anything.
    assert_eq!(store.prune_object_versions(id, 1)?, 0);
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(id, 57))?.is_some());
    assert_eq!(store.load::<u64>(&crate::keys::object_latest_key(id))?, Some(58));

    // Whole-store GC must also skip this object.
    assert_eq!(store.prune_all_object_versions(1)?, 0);
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(id, 57))?.is_some());
    Ok(())
}

#[test]
fn prune_all_removes_deleted_object_history() -> Result<()> {
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let owner = AccountAddress::from_hex_literal("0x1")?;
    let live_id = "0x000000000000000000000000000000000000000000000000000000000000bbbb";
    let dead_id = "0x000000000000000000000000000000000000000000000000000000000000cccc";
    for version in 1..=2u64 {
        let mut live = stored(live_id, owner, 1);
        live.version = version;
        store.save(&crate::keys::object_versioned_key(live_id, version), &live)?;
        let mut dead = stored(dead_id, owner, 1);
        dead.version = version;
        store.save(&crate::keys::object_versioned_key(dead_id, version), &dead)?;
    }
    store.save(&crate::keys::object_latest_key(live_id), &2u64)?;
    // dead_id has no latest pointer (deleted): older history is pruned, but
    // its final version is retained for audit.

    let pruned = store.prune_all_object_versions(0)?;
    assert_eq!(pruned, 2, "live v1 + dead v1");
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(live_id, 2))?.is_some());
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(dead_id, 1))?.is_none());
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(dead_id, 2))?.is_some());
    Ok(())
}

#[test]
fn prune_invariants_hold_across_randomized_histories() -> Result<()> {
    fn lcg(state: &mut u64) -> u64 {
        *state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        *state
    }

    let store = Arc::new(PersistentStore::open_in_memory()?);
    let owner = AccountAddress::from_hex_literal("0x1")?;
    let mut seed = 0xC0FFEE_u64;
    for case in 0..40u64 {
        let live_id = format!("0x{:064x}", case * 2 + 1);
        let dead_id = format!("0x{:064x}", case * 2 + 2);
        let live_versions = ((lcg(&mut seed) % 6) + 1) as u64;
        let dead_versions = ((lcg(&mut seed) % 6) + 1) as u64;
        let keep_history = (lcg(&mut seed) % 3) as usize; // 0..=2

        for version in 1..=live_versions {
            let mut live = stored(&live_id, owner, 1);
            live.version = version;
            store.save(&crate::keys::object_versioned_key(&live_id, version), &live)?;
        }
        store.save(&crate::keys::object_latest_key(&live_id), &live_versions)?;

        for version in 1..=dead_versions {
            let mut dead = stored(&dead_id, owner, 2);
            dead.version = version;
            store.save(&crate::keys::object_versioned_key(&dead_id, version), &dead)?;
        }
        // no latest pointer for dead_id

        store.prune_all_object_versions(keep_history)?;

        // Live: latest pointer and latest version always remain.
        assert_eq!(
            store.load::<u64>(&crate::keys::object_latest_key(&live_id))?,
            Some(live_versions)
        );
        assert!(
            store
                .load::<StoredObject>(&crate::keys::object_versioned_key(&live_id, live_versions))?
                .is_some(),
            "latest live version must never be pruned"
        );
        // Live: versions older than kept window are gone.
        let min_kept_live = live_versions.saturating_sub(keep_history as u64).max(1);
        for version in 1..=live_versions {
            let exists = store
                .load::<StoredObject>(&crate::keys::object_versioned_key(&live_id, version))?
                .is_some();
            if version == live_versions || version >= min_kept_live {
                // may or may not be kept depending on boundary, but latest must exist
                if version == live_versions {
                    assert!(exists);
                }
            } else {
                assert!(!exists, "old live version {version} should be pruned");
            }
        }

        // Dead: no latest pointer, newest version retained for audit, older pruned.
        assert_eq!(store.load::<u64>(&crate::keys::object_latest_key(&dead_id))?, None);
        assert!(
            store
                .load::<StoredObject>(&crate::keys::object_versioned_key(&dead_id, dead_versions))?
                .is_some(),
            "newest deleted version must remain for audit"
        );
        let min_kept_dead = dead_versions.saturating_sub(keep_history.max(1) as u64 - 1).max(1);
        for version in 1..dead_versions {
            let exists = store
                .load::<StoredObject>(&crate::keys::object_versioned_key(&dead_id, version))?
                .is_some();
            if version < min_kept_dead {
                assert!(!exists, "old deleted version {version} should be pruned");
            }
        }
    }
    Ok(())
}

#[test]
fn prune_is_stable_when_repeated() -> Result<()> {
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let owner = AccountAddress::from_hex_literal("0x1")?;
    let live_id = "0x000000000000000000000000000000000000000000000000000000000000dddd";
    let dead_id = "0x000000000000000000000000000000000000000000000000000000000000eeee";
    for version in 1..=5u64 {
        let mut live = stored(live_id, owner, 1);
        live.version = version;
        store.save(&crate::keys::object_versioned_key(live_id, version), &live)?;
        let mut dead = stored(dead_id, owner, 2);
        dead.version = version;
        store.save(&crate::keys::object_versioned_key(dead_id, version), &dead)?;
    }
    store.save(&crate::keys::object_latest_key(live_id), &5u64)?;

    let first = store.prune_all_object_versions(1)?;
    let second = store.prune_all_object_versions(1)?;
    assert!(first > 0);
    assert_eq!(second, 0, "second prune should be a no-op");

    assert_eq!(store.load::<u64>(&crate::keys::object_latest_key(live_id))?, Some(5));
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(live_id, 5))?.is_some());
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(live_id, 4))?.is_some());
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(live_id, 3))?.is_none());
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(dead_id, 5))?.is_some());
    assert!(store.load::<StoredObject>(&crate::keys::object_versioned_key(dead_id, 4))?.is_none());
    Ok(())
}

#[test]
fn prune_randomized_pointer_invariant() -> Result<()> {
    // Deterministic pseudo-random sequence (xorshift64*).
    let mut rng: u64 = 0xA11C_E55E_D00D_1234;
    let mut next_u64 = || {
        rng ^= rng >> 12;
        rng ^= rng << 25;
        rng ^= rng >> 27;
        rng = rng.wrapping_mul(2685821657736338717);
        rng
    };

    let store = Arc::new(PersistentStore::open_in_memory()?);
    let owner = AccountAddress::from_hex_literal("0x1")?;
    for obj in 0..12u64 {
        let id = format!("0x{:064x}", 0x9000 + obj);
        let mut latest: Option<u64> = None;
        let mut versions: Vec<u64> = Vec::new();
        let steps = 40 + (next_u64() % 30) as usize;
        for _ in 0..steps {
            let op = next_u64() % 4;
            match op {
                0 | 1 => {
                    // create/mutate next version (monotonic even after delete)
                    let base = latest.or_else(|| versions.iter().copied().max()).unwrap_or(0);
                    let v = base + 1;
                    let mut o = stored(&id, owner, (v % 250) as u8);
                    o.version = v;
                    store.save(&crate::keys::object_versioned_key(&id, v), &o)?;
                    store.save(&crate::keys::object_latest_key(&id), &v)?;
                    versions.push(v);
                    latest = Some(v);
                }
                2 => {
                    // delete object (tombstone pointer, keep blobs)
                    store.delete(&crate::keys::object_latest_key(&id))?;
                    latest = None;
                }
                _ => {
                    // prune
                    let keep = (next_u64() % 3) as usize;
                    store.prune_object_versions(&id, keep)?;
                }
            }

            // Invariants after every step.
            let stored_latest = store.load::<u64>(&crate::keys::object_latest_key(&id))?;
            if let Some(v) = stored_latest {
                assert!(
                    store
                        .load::<StoredObject>(&crate::keys::object_versioned_key(&id, v))?
                        .is_some(),
                    "latest pointer must always name an existing versioned blob (obj={id}, v={v})"
                );
            }
            // newest blob must remain for deleted objects
            if stored_latest.is_none() && !versions.is_empty() {
                let max_v = *versions.iter().max().unwrap();
                assert!(
                    store
                        .load::<StoredObject>(&crate::keys::object_versioned_key(&id, max_v))?
                        .is_some(),
                    "deleted object must retain newest version (obj={id}, max_v={max_v})"
                );
            }
            // no pointer => reads must be None
            let storage = ObjectStorage::new_with_store(store.clone())?;
            if stored_latest.is_none() {
                assert!(storage.get_object(&id)?.is_none(), "deleted object must not be readable");
            }
        }
    }

    // whole-store GC must preserve invariants too
    store.prune_all_object_versions(1)?;
    Ok(())
}

#[test]
#[ignore = "long-running fuzz campaign; run with --ignored"]
fn fuzz_campaign_prune_pointer_invariants_long() -> Result<()> {
    // Deterministic pseudo-random sequence (xorshift64*).
    let mut rng: u64 = 0xF00D_F00D_CAFE_1234;
    let mut next_u64 = || {
        rng ^= rng >> 12;
        rng ^= rng << 25;
        rng ^= rng >> 27;
        rng = rng.wrapping_mul(2685821657736338717);
        rng
    };

    let store = Arc::new(PersistentStore::open_in_memory()?);
    let owner = AccountAddress::from_hex_literal("0x1")?;
    for obj in 0..128u64 {
        let id = format!("0x{:064x}", 0xA000 + obj);
        let mut latest: Option<u64> = None;
        let mut versions: Vec<u64> = Vec::new();
        for _ in 0..500usize {
            let op = next_u64() % 5;
            match op {
                0 | 1 | 2 => {
                    let base = latest.or_else(|| versions.iter().copied().max()).unwrap_or(0);
                    let v = base + 1;
                    let mut o = stored(&id, owner, (v % 250) as u8);
                    o.version = v;
                    store.save(&crate::keys::object_versioned_key(&id, v), &o)?;
                    store.save(&crate::keys::object_latest_key(&id), &v)?;
                    versions.push(v);
                    latest = Some(v);
                }
                3 => {
                    store.delete(&crate::keys::object_latest_key(&id))?;
                    latest = None;
                }
                _ => {
                    let keep = (next_u64() % 4) as usize;
                    store.prune_object_versions(&id, keep)?;
                    if (next_u64() % 20) == 0 {
                        store.prune_all_object_versions(keep)?;
                    }
                }
            }
            let stored_latest = store.load::<u64>(&crate::keys::object_latest_key(&id))?;
            if let Some(v) = stored_latest {
                assert!(
                    store
                        .load::<StoredObject>(&crate::keys::object_versioned_key(&id, v))?
                        .is_some(),
                    "latest pointer must name existing blob (obj={id}, v={v})"
                );
            } else if !versions.is_empty() {
                let max_v = *versions.iter().max().unwrap();
                assert!(
                    store
                        .load::<StoredObject>(&crate::keys::object_versioned_key(&id, max_v))?
                        .is_some(),
                    "deleted object must retain newest version (obj={id}, max_v={max_v})"
                );
            }
        }
    }
    Ok(())
}
