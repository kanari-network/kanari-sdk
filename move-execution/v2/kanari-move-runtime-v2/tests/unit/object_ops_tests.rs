use kanari_types::error::KanariUnwrapExt;
use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;
use std::{collections::BTreeMap, sync::Arc};

use super::*;
use crate::move_runtime::MoveRuntime;
use crate::storage::object_storage::StoredObject;

#[test]
fn transferred_objects_only_record_changeset_and_never_mutate_object_storage() {
    let runtime = MoveRuntime::new_with_natives_in_memory(vec![]).invariant("runtime init");
    let owner = AccountAddress::from_hex_literal("0x1234").invariant("valid owner address");
    let object_id = "0xabcd".to_string();
    let object_type = "0x2::test::Object".to_string();
    let object = TransferredObject {
        object_id: object_id.clone(),
        object_type: object_type.clone(),
        recipient: owner,
        data: vec![1, 2, 3],
        should_persist: true,
        is_frozen: false,
        is_shared: false,
    };

    let baseline_count = runtime.object_storage.count();

    // The changeset builder never writes objects directly: persistence is the
    // StateManager overlay + commit path's job, so both speculative and
    // canonical calls leave object storage untouched.
    let mut speculative = ChangeSet::new();
    runtime
        .add_transferred_objects_to_changeset(&mut speculative, vec![object.clone()], None)
        .unwrap();

    assert_eq!(runtime.object_storage.count(), baseline_count);
    assert_eq!(speculative.created_objects.len(), 1);

    let mut canonical = ChangeSet::new();
    runtime.add_transferred_objects_to_changeset(&mut canonical, vec![object], None).unwrap();

    assert_eq!(runtime.object_storage.count(), baseline_count);
    assert_eq!(canonical.created_objects.len(), 1);
    let canonical_id = canonical_object_id(&object_id).invariant("canonical object id");
    assert!(runtime.object_storage.get_object(&canonical_id).unwrap().is_none());
}

#[test]
fn transferred_object_version_uses_speculative_overlay_and_transfer_updates_owner_kind() {
    let runtime = MoveRuntime::new_with_natives_in_memory(vec![]).invariant("runtime init");
    let old_owner = AccountAddress::from_hex_literal("0x1111").invariant("old owner");
    let new_owner = AccountAddress::from_hex_literal("0x2222").invariant("new owner");
    let object_id = canonical_object_id("0xabcd").invariant("canonical object id");
    let existing = StoredObject {
        id: object_id.clone(),
        owner: old_owner,
        owner_kind: ObjectOwnerKind::Shared { initial_shared_version: 1 },
        type_name: "0x2::test::Object".to_string(),
        data: vec![1],
        version: 9,
    };
    let mut overlay = BTreeMap::new();
    overlay.insert(
        crate::common::keys::object_versioned_key(&object_id, existing.version),
        Some(bcs::to_bytes(&existing).invariant("serialize overlay object")),
    );
    overlay.insert(
        crate::common::keys::object_latest_key(&object_id),
        Some(bcs::to_bytes(&existing.version).invariant("serialize overlay pointer")),
    );
    let overlay = Arc::new(overlay);
    let view = crate::overlay_view(Some(overlay.clone()));
    let transferred = TransferredObject {
        object_id: object_id.clone(),
        object_type: existing.type_name,
        recipient: new_owner,
        data: vec![2],
        should_persist: true,
        is_frozen: false,
        is_shared: false,
    };

    let mut changeset = ChangeSet::new();
    runtime
        .add_transferred_objects_to_changeset(&mut changeset, vec![transferred], view.as_ref())
        .unwrap();

    let (_, created) = changeset.created_objects.first().invariant("created object");
    assert_eq!(created.version, 10);
    assert_eq!(created.owner_kind, ObjectOwnerKind::address_owner(&new_owner));
    assert_eq!(created.owner, new_owner);
}

#[test]
fn shared_initial_version_is_assigned_on_share_and_preserved_afterward() {
    let runtime = MoveRuntime::new_with_natives_in_memory(vec![]).invariant("runtime init");
    let owner = AccountAddress::from_hex_literal("0x1111").invariant("owner");
    let recipient = AccountAddress::from_hex_literal("0x2222").invariant("recipient");
    let object_type = "0x2::test::Object".to_string();

    for (object_id, existing_owner_kind, expected_initial_version) in [
        ("0x10", ObjectOwnerKind::address_owner(&owner), 10),
        ("0x11", ObjectOwnerKind::Shared { initial_shared_version: 4 }, 4),
    ] {
        let object_id = canonical_object_id(object_id).invariant("canonical object id");
        let existing = StoredObject {
            id: object_id.clone(),
            owner,
            owner_kind: existing_owner_kind,
            type_name: object_type.clone(),
            data: vec![1],
            version: 9,
        };
        let mut overlay = BTreeMap::new();
        overlay.insert(
            crate::common::keys::object_versioned_key(&object_id, existing.version),
            Some(bcs::to_bytes(&existing).invariant("serialize overlay object")),
        );
        overlay.insert(
            crate::common::keys::object_latest_key(&object_id),
            Some(bcs::to_bytes(&existing.version).invariant("serialize overlay pointer")),
        );
        let overlay = Arc::new(overlay);
        let view = crate::overlay_view(Some(overlay.clone()));
        let transferred = TransferredObject {
            object_id: object_id.clone(),
            object_type: object_type.clone(),
            recipient,
            data: vec![2],
            should_persist: true,
            is_frozen: false,
            is_shared: true,
        };

        let mut changeset = ChangeSet::new();
        runtime
            .add_transferred_objects_to_changeset(&mut changeset, vec![transferred], view.as_ref())
            .unwrap();

        let (_, created) = changeset.created_objects.first().invariant("shared object change");
        assert_eq!(created.version, 10);
        assert_eq!(
            created.owner_kind,
            ObjectOwnerKind::Shared { initial_shared_version: expected_initial_version }
        );
    }
}

#[test]
fn preload_resolves_zero_stripped_object_ids() {
    let runtime = MoveRuntime::new_with_natives_in_memory(vec![]).invariant("runtime init");
    let owner = AccountAddress::from_hex_literal("0x1234").invariant("valid owner address");
    // Canonical id with leading zero bytes; its display form strips them.
    let canonical_id = "0x0070b2e77c3117590f6c18cc58a31bead3f3990742a5007f4c63cd4ae8ca90ed";
    runtime
        .preload_object_snapshot(canonical_id, owner, "0x2::test::Object", vec![0u8; 40], 1)
        .invariant("snapshot stored");

    // The stripped display form decodes to 31 bytes, not 32.
    let stripped = hex::decode("70b2e77c3117590f6c18cc58a31bead3f3990742a5007f4c63cd4ae8ca90ed")
        .invariant("decode stripped id");
    assert_eq!(stripped.len(), 31);

    let snapshots =
        runtime.preload_object_ids_from_args(&[stripped], &[], None).invariant("preload succeeds");
    assert_eq!(snapshots.len(), 1, "stripped id must resolve to the stored object");
    assert_eq!(snapshots[0].type_name, "0x2::test::Object");
    assert_eq!(snapshots[0].data, vec![0u8; 40]);
}
