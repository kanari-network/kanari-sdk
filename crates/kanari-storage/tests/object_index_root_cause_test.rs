//! Root-cause regression tests for the observed
//! "object index references missing object" incident.
//!
//! Resolution: object records are the single authority. `ObjectStorage`
//! neither reads nor writes persisted derived indexes, so a second writer
//! (e.g. the v2 move runtime changeset commit) can never leave a dangling
//! index that this backend trusts.

use kanari_storage::keys::object_key;
use kanari_storage::object_storage::{ObjectStorage, ObjectStore, StoredObject};
use kanari_storage::persistent_store::PersistentStore;
use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;
use std::sync::Arc;

fn stored(id: &str, owner: AccountAddress, tag: u8) -> StoredObject {
    StoredObject {
        id: id.to_string(),
        owner,
        owner_kind: ObjectOwnerKind::address_owner(&owner),
        type_name: "0x2::coin::Coin<0x2::kanari::KANARI>".to_string(),
        data: vec![tag],
        version: 1,
    }
}

#[test]
fn raw_store_delete_does_not_poison_startup() {
    let store = Arc::new(PersistentStore::open_in_memory().expect("memory store"));
    let owner = AccountAddress::from_hex_literal("0x1").expect("address");
    let id = "0x0000000000000000000000000000000000000000000000000000000000009999".to_string();

    let storage = ObjectStorage::new_with_store(store.clone()).expect("empty storage");
    ObjectStore::store_object(&storage, stored(&id, owner, 7)).expect("store object");

    // Second writer deletes the object payload directly (raw changeset commit).
    store.apply_raw_changes(&[], &[object_key(&id)]).expect("raw delete");

    // Objects are authority: startup succeeds and the deleted object is simply
    // absent - no persisted index can reference it.
    let storage = ObjectStorage::new_with_store(store.clone()).expect("startup");
    assert_eq!(storage.count(), 0);
    assert!(store.load::<Vec<String>>(b"object_index").expect("load").is_none());
}

#[test]
fn direct_object_write_is_visible_after_restart() {
    let store = Arc::new(PersistentStore::open_in_memory().expect("memory store"));
    let owner = AccountAddress::from_hex_literal("0x1").expect("address");
    let id = "0x0000000000000000000000000000000000000000000000000000000000008888".to_string();

    // Writer bypasses ObjectStorage entirely.
    store.save(&object_key(&id), &stored(&id, owner, 3)).expect("direct save");

    let storage = ObjectStorage::new_with_store(store).expect("startup");
    let loaded = ObjectStore::get_object(&storage, &id).expect("get").expect("present");
    assert_eq!(loaded.id, id);
}

#[test]
fn malformed_object_record_still_fails_closed() {
    let store = Arc::new(PersistentStore::open_in_memory().expect("memory store"));
    store.apply_raw_changes(&[(object_key("0xbad"), vec![0x80])], &[]).expect("write malformed");

    let err = ObjectStorage::new_with_store(store).err().expect("must fail closed");
    assert!(err.to_string().contains("failed to decode object"), "unexpected error: {err}");
}
