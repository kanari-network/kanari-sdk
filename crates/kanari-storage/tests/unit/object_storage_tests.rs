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

#[test]
fn startup_rebuilds_cache_from_object_records() -> Result<()> {
    let store = Arc::new(PersistentStore::open_in_memory()?);
    let owner = AccountAddress::from_hex_literal("0x1")?;
    let a = "0x000000000000000000000000000000000000000000000000000000000000aaaa".to_string();
    let b = "0x000000000000000000000000000000000000000000000000000000000000bbbb".to_string();

    // Objects written directly (no index maintained by the writer).
    store.save(format!("object:{a}").as_bytes(), &stored(&a, owner, 1))?;
    store.save(format!("object:{b}").as_bytes(), &stored(&b, owner, 2))?;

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
    store.apply_raw_changes(
        &[(
            b"object:0x000000000000000000000000000000000000000000000000000000000000feed".to_vec(),
            vec![0x80],
        )],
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
    let storage = ObjectStorage::new_with_store(store.clone())?;

    storage.store_object(stored(&object_id, owner, 4))?;
    assert!(store.load::<StoredObject>(&crate::keys::object_key(&object_id))?.is_some());

    storage.delete_object(&object_id)?;
    assert!(store.load::<StoredObject>(&crate::keys::object_key(&object_id))?.is_none());
    assert!(store.load::<Vec<String>>(b"object_index")?.is_none());
    assert!(store.load::<Vec<String>>(&owned_objects_key(&owner))?.is_none());
    Ok(())
}
