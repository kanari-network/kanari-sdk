use super::*;

#[test]
fn memory_meta_keys_are_not_logical_state() {
    let store = PersistentStore::open_in_memory().unwrap();
    store.write_raw(b"meta:framework_root_schema", vec![1]).unwrap();
    assert!(!store.has_any_logical_entry().unwrap());
    store.write_raw(b"object:real", vec![1]).unwrap();
    assert!(store.has_any_logical_entry().unwrap());
}

#[test]
fn memory_logical_entries_are_sorted_and_exclude_internal_keys() {
    let store = PersistentStore::open_in_memory().expect("in-memory store");
    store.save(b"b:key", &b"2".to_vec()).unwrap();
    store.save(b"a:key", &b"1".to_vec()).unwrap();
    // internal SMT/db-layout keys should be filtered by logical_entries
    store.save(b"n:node:00", &b"x".to_vec()).unwrap();

    let entries = store.logical_entries().unwrap();
    let keys: Vec<Vec<u8>> = entries.iter().map(|(k, _)| k.clone()).collect();
    assert_eq!(keys, vec![b"a:key".to_vec(), b"b:key".to_vec()]);
}

#[test]
fn load_many_preserves_order_and_missing_slots() {
    let store = PersistentStore::open_in_memory().unwrap();
    let keys = vec![b"k0".to_vec(), b"k1".to_vec(), b"k2".to_vec()];
    store.save(&keys[0], &10u64).unwrap();
    store.save(&keys[2], &30u64).unwrap();

    let loaded = store.load_many::<u64>(&keys);
    assert_eq!(loaded.len(), keys.len());
    assert_eq!(loaded[0].as_ref().unwrap(), &Some(10));
    assert!(loaded[1].as_ref().unwrap().is_none());
    assert_eq!(loaded[2].as_ref().unwrap(), &Some(30));
}

#[test]
fn load_many_keeps_error_on_matching_slot() {
    let store = PersistentStore::open_in_memory().unwrap();
    let good = b"good".to_vec();
    let bad = b"bad".to_vec();
    store.save(&good, &7u64).unwrap();
    // A single byte cannot decode as BCS u64 (needs eight bytes).
    store.write_raw(&bad, vec![0xff]).unwrap();

    let loaded = store.load_many::<u64>(&[good, bad]);
    assert_eq!(loaded[0].as_ref().unwrap(), &Some(7));
    assert!(loaded[1].is_err());
}

#[test]
fn load_many_empty_input_is_empty() {
    let store = PersistentStore::open_in_memory().unwrap();
    assert!(store.load_many::<u64>(&[]).is_empty());
}

#[test]
fn rocksdb_state_keys_are_routed_to_column_families() {
    let nanos =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("kanari-cf-store-{}-{nanos}", std::process::id()));
    let store = PersistentStore::open_with_path(Some(dir.clone())).unwrap();
    let key = b"object:cf-routing-test".to_vec();
    store.save(&key, &123u64).unwrap();
    store.write_raw(b"n:diagnostic", vec![1, 2, 3]).unwrap();
    store.write_raw(b"meta:node_index_version", b"1".to_vec()).unwrap();

    let db = store.get_db().unwrap();
    let index = crate::movedb::shard_index_for_key(&key, store.state_cf_names.len());
    let cf_name = &store.state_cf_names[index];
    let cf = db.cf_handle(cf_name).unwrap();
    assert!(db.get_cf(&cf, &key).unwrap().is_some());
    assert!(db.get(&key).unwrap().is_none());
    assert!(db.get(b"n:diagnostic").unwrap().is_some());
    assert!(db.get(b"meta:node_index_version").unwrap().is_some());

    let entries = store.logical_entries().unwrap();
    assert_eq!(entries, vec![(key.clone(), bcs::to_bytes(&123u64).unwrap())]);
    assert!(store.has_any_logical_entry().unwrap());

    drop(cf);
    drop(db);
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn default_cf_state_keys_route_to_shards_without_touching_smt_internals() {
    let nanos =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("kanari-cf-route-{}-{nanos}", std::process::id()));

    // Simulate a database written before state keys were sharded.
    {
        let mut opts = rocksdb::Options::default();
        opts.create_if_missing(true);
        let db = rocksdb::DB::open(&opts, &dir).unwrap();
        db.put(b"object:stale", vec![9, 8, 7]).unwrap();
        db.put(b"n:stale-node", vec![6]).unwrap();
        db.put(b"meta:node_index_version", b"1").unwrap();
    }

    let store = PersistentStore::open_with_path(Some(dir.clone())).unwrap();
    let db = store.get_db().unwrap();
    assert!(db.get(b"object:stale").unwrap().is_none());
    assert_eq!(db.get(b"n:stale-node").unwrap(), Some(vec![6]));
    assert_eq!(db.get(b"meta:node_index_version").unwrap(), Some(b"1".to_vec()));
    assert!(db.get(crate::movedb::STATE_CF_SHARD_COUNT_KEY).unwrap().is_some());

    let cf = store.cf_for_key(db.as_ref(), b"object:stale").unwrap();
    assert_eq!(db.get_cf(&cf, b"object:stale").unwrap(), Some(vec![9, 8, 7]));
    assert_eq!(store.logical_entries().unwrap(), vec![(b"object:stale".to_vec(), vec![9, 8, 7])]);

    drop(cf);
    drop(db);
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
