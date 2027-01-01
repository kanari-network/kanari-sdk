// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Sui-parity tests for object-owned objects: the owned-object index, parent
//! transfers leaving the subtree intact, and recursive cascade deletion.

use anyhow::Result;
use kanari_move_runtime_v2::changeset::{CreatedObject, DynamicFieldRemoval, DynamicFieldWrite};
use kanari_move_runtime_v2::{ChangeSet, state::StateManager};
use kanari_types::transaction::{ObjectChangeKind, ObjectOwnerKind};
use move_core_types::account_address::AccountAddress;

const PARENT_ID: &str = "0x00000000000000000000000000000000000000000000000000000000000000a1";
const CHILD_ID: &str = "0x00000000000000000000000000000000000000000000000000000000000000a2";
const GRANDCHILD_ID: &str = "0x00000000000000000000000000000000000000000000000000000000000000a3";
const TYPE_: &str = "0x2::test::Thing";

fn object_owned(parent_id: &str) -> CreatedObject {
    let parent = AccountAddress::from_hex_literal(parent_id).expect("valid parent id");
    CreatedObject {
        owner: parent,
        owner_kind: ObjectOwnerKind::object_owner(parent_id),
        uid: None,
        id: None,
        type_name: TYPE_.to_string(),
        data: vec![1],
        version: 1,
    }
}

fn address_owned(owner: AccountAddress) -> CreatedObject {
    CreatedObject {
        owner,
        owner_kind: ObjectOwnerKind::address_owner(&owner),
        uid: None,
        id: None,
        type_name: TYPE_.to_string(),
        data: vec![1],
        version: 1,
    }
}

fn seed_tree(state: &mut StateManager, alice: AccountAddress) -> Result<()> {
    let mut changeset = ChangeSet::new();
    changeset.created_objects.push((PARENT_ID.to_string(), address_owned(alice)));
    changeset.created_objects.push((CHILD_ID.to_string(), object_owned(PARENT_ID)));
    changeset.created_objects.push((GRANDCHILD_ID.to_string(), object_owned(CHILD_ID)));
    state.apply_changeset_without_supply_validation(&changeset)
}

#[test]
fn object_owned_objects_are_indexed_under_their_parent() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    seed_tree(&mut state, alice)?;

    let parent_address = AccountAddress::from_hex_literal(PARENT_ID)?;
    let child_address = AccountAddress::from_hex_literal(CHILD_ID)?;

    assert_eq!(state.get_owned_objects(&alice)?, vec![PARENT_ID.to_string()]);
    assert!(state.get_owned_objects(&parent_address)?.is_empty());
    assert_eq!(state.get_owned_objects_by_object(&parent_address)?, vec![CHILD_ID.to_string()]);
    assert_eq!(state.get_owned_objects_by_object(&child_address)?, vec![GRANDCHILD_ID.to_string()]);

    Ok(())
}

#[test]
fn owned_index_refs_resolve_to_current_versioned_object_refs() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let bob = AccountAddress::from_hex_literal("0x2222")?;
    let mut state = StateManager::new_in_memory();
    seed_tree(&mut state, alice)?;

    // Address-owned index resolves the bare index id to a full versioned ref.
    let alice_refs = state.get_owned_object_refs(&alice)?;
    assert_eq!(alice_refs.len(), 1);
    assert_eq!(alice_refs[0].object_id, PARENT_ID);
    assert_eq!(alice_refs[0].version, 1);
    assert!(!alice_refs[0].digest.is_empty());

    // Object-owned-child index likewise resolves to the child's ref.
    let parent_address = AccountAddress::from_hex_literal(PARENT_ID)?;
    let child_refs = state.get_owned_objects_by_object_refs(&parent_address)?;
    assert_eq!(child_refs.len(), 1);
    assert_eq!(child_refs[0].object_id, CHILD_ID);
    assert_eq!(child_refs[0].version, 1);
    assert!(!child_refs[0].digest.is_empty());

    // A transfer mutates the parent (version bump + owner move); the ref
    // reader must report the new version under the new owner without any
    // index-schema migration, because the index stays id-only and the version
    // is sourced from the canonical object store.
    let mut transfer = ChangeSet::new();
    transfer.created_objects.push((PARENT_ID.to_string(), address_owned(bob)));
    state.apply_changeset_without_supply_validation(&transfer)?;

    let bob_refs = state.get_owned_object_refs(&bob)?;
    assert_eq!(bob_refs.len(), 1);
    assert_eq!(bob_refs[0].object_id, PARENT_ID);
    assert_eq!(bob_refs[0].version, 2);
    assert_ne!(bob_refs[0].digest, alice_refs[0].digest);
    assert!(state.get_owned_object_refs(&alice)?.is_empty());

    Ok(())
}

#[test]
fn committed_object_versions_remain_readable_after_mutation_and_delete() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let bob = AccountAddress::from_hex_literal("0x2222")?;
    let mut state = StateManager::new_in_memory();
    seed_tree(&mut state, alice)?;
    state.commit()?;

    assert_eq!(state.read_latest_object_version(PARENT_ID)?, Some(1));
    assert_eq!(state.read_object_at_version(PARENT_ID, 1)?.expect("v1").owner, alice);

    // Mutate (transfer) the parent: canonical record advances to v2 while the
    // immutable v1 history entry stays readable.
    let mut transfer = ChangeSet::new();
    transfer.created_objects.push((PARENT_ID.to_string(), address_owned(bob)));
    state.apply_changeset_without_supply_validation(&transfer)?;
    state.commit()?;

    assert_eq!(state.read_latest_object_version(PARENT_ID)?, Some(2));
    assert_eq!(state.read_stored_object(PARENT_ID)?.expect("current").version, 2);
    assert_eq!(state.read_object_at_version(PARENT_ID, 1)?.expect("v1 history").owner, alice);
    assert_eq!(state.read_object_at_version(PARENT_ID, 2)?.expect("v2 history").owner, bob);
    assert!(state.read_object_at_version(PARENT_ID, 3)?.is_none());

    // Delete: canonical record and latest pointer disappear, history remains.
    let mut delete = ChangeSet::new();
    delete.deleted_objects.push(PARENT_ID.to_string());
    state.apply_changeset_without_supply_validation_with_audit(&mut delete)?;
    state.commit()?;

    assert!(state.read_stored_object(PARENT_ID)?.is_none());
    assert_eq!(state.read_latest_object_version(PARENT_ID)?, None);
    assert_eq!(state.read_object_at_version(PARENT_ID, 2)?.expect("v2 history").owner, bob);

    Ok(())
}

#[test]
fn transferring_parent_object_leaves_owned_subtree_attached() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let bob = AccountAddress::from_hex_literal("0x2222")?;
    let mut state = StateManager::new_in_memory();
    seed_tree(&mut state, alice)?;

    // Transfer the parent (same payload, new address owner).
    let mut transfer = ChangeSet::new();
    transfer.created_objects.push((PARENT_ID.to_string(), address_owned(bob)));
    state.apply_changeset_without_supply_validation(&transfer)?;

    assert!(state.get_owned_objects(&alice)?.is_empty());
    assert_eq!(state.get_owned_objects(&bob)?, vec![PARENT_ID.to_string()]);
    // `owner_index` is derived from live objects: alice owns nothing now.
    let owners = state.owner_addresses()?;
    assert!(!owners.contains(&alice));
    assert!(owners.contains(&bob));
    state.verify_indexes()?;

    // The child is owned by the parent object, not by alice, so the transfer
    // must not move or orphan it.
    let parent_address = AccountAddress::from_hex_literal(PARENT_ID)?;
    assert_eq!(state.get_owned_objects_by_object(&parent_address)?, vec![CHILD_ID.to_string()]);
    assert!(state.get_object(CHILD_ID)?.is_some());

    Ok(())
}

#[test]
fn deleting_parent_cascades_to_all_owned_descendants() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    seed_tree(&mut state, alice)?;

    let mut delete = ChangeSet::new();
    delete.deleted_objects.push(PARENT_ID.to_string());
    // The audit variant applies in place, so cascaded ids land back on `delete`
    // exactly as transaction effects would observe them.
    state.apply_changeset_without_supply_validation_with_audit(&mut delete)?;

    // Internal state: the whole subtree is gone.
    assert!(state.get_object(PARENT_ID)?.is_none());
    assert!(state.get_object(CHILD_ID)?.is_none());
    assert!(state.get_object(GRANDCHILD_ID)?.is_none());

    // Effects: cascaded ids are reported, sorted and duplicate-free.
    let mut reported = delete.deleted_objects.clone();
    reported.sort();
    reported.dedup();
    assert_eq!(
        reported,
        vec![PARENT_ID.to_string(), CHILD_ID.to_string(), GRANDCHILD_ID.to_string()]
    );

    // Indexes: no dangling ownership entries remain.
    assert!(state.get_owned_objects(&alice)?.is_empty());
    state.verify_indexes()?;
    assert!(!state.owner_addresses()?.contains(&alice));
    let parent_address = AccountAddress::from_hex_literal(PARENT_ID)?;
    let child_address = AccountAddress::from_hex_literal(CHILD_ID)?;
    assert!(state.get_owned_objects_by_object(&parent_address)?.is_empty());
    assert!(state.get_owned_objects_by_object(&child_address)?.is_empty());

    Ok(())
}

#[test]
fn deleting_child_does_not_touch_parent_or_siblings() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    seed_tree(&mut state, alice)?;

    let mut delete = ChangeSet::new();
    delete.deleted_objects.push(CHILD_ID.to_string());
    state.apply_changeset_without_supply_validation(&delete)?;

    assert!(state.get_object(PARENT_ID)?.is_some());
    assert!(state.get_object(CHILD_ID)?.is_none());
    assert!(state.get_object(GRANDCHILD_ID)?.is_none());

    let parent_address = AccountAddress::from_hex_literal(PARENT_ID)?;
    assert!(state.get_owned_objects_by_object(&parent_address)?.is_empty());
    assert_eq!(state.get_owned_objects(&alice)?, vec![PARENT_ID.to_string()]);

    Ok(())
}

#[test]
fn deleted_object_id_cannot_be_recreated() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    seed_tree(&mut state, alice)?;

    let mut delete = ChangeSet::new();
    delete.deleted_objects.push(CHILD_ID.to_string());
    state.apply_changeset_without_supply_validation(&delete)?;

    let tombstone = state
        .deleted_object_record(CHILD_ID)?
        .expect("deleting an object must leave a durable tombstone");
    assert_eq!(tombstone.object_id, CHILD_ID);

    let mut recreate = ChangeSet::new();
    recreate.created_objects.push((CHILD_ID.to_string(), object_owned(PARENT_ID)));
    let error = state
        .apply_changeset_without_supply_validation(&recreate)
        .expect_err("recreating a deleted id must be rejected");
    assert!(error.to_string().contains("cannot be recreated"), "unexpected error: {error}");
    assert!(state.get_object(CHILD_ID)?.is_none());

    Ok(())
}

#[test]
fn incremental_indexes_match_a_rebuild() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    seed_tree(&mut state, alice)?;
    state.verify_indexes()?;

    let parent_address = AccountAddress::from_hex_literal(PARENT_ID)?;
    let alice_owned = state.get_owned_objects(&alice)?;
    let parent_owned = state.get_owned_objects_by_object(&parent_address)?;

    state.rebuild_indexes_from_objects()?;
    state.verify_indexes()?;

    assert_eq!(state.get_owned_objects(&alice)?, alice_owned);
    assert_eq!(state.get_owned_objects_by_object(&parent_address)?, parent_owned);

    // Incremental maintenance must match a rebuild after lifecycle changes too,
    // including removing an owner whose last address-owned object is gone.
    let mut delete = ChangeSet::new();
    delete.deleted_objects.push(PARENT_ID.to_string());
    state.apply_changeset_without_supply_validation(&delete)?;
    state.verify_indexes()?;
    assert!(!state.owner_addresses()?.contains(&alice));
    assert!(state.get_owned_objects_by_object(&parent_address)?.is_empty());

    state.rebuild_indexes_from_objects()?;
    state.verify_indexes()?;
    Ok(())
}

#[test]
fn index_ref_lists_match_rebuild_and_carry_versions() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    seed_tree(&mut state, alice)?;
    state.verify_indexes()?;

    // Per-address owned-object list: members are object ids with real versions.
    let owner_key = kanari_storage::keys::owned_objects_key(&alice);
    let before_owner = state.load_index_ref_list(&owner_key)?;
    assert!(!before_owner.is_empty(), "seed_tree must create alice-owned objects");
    let before_object = state.load_index_ref_list(b"object_index")?;
    assert!(!before_object.is_empty());
    // Global owner index: members are owner addresses, so versions are 0 by
    // definition (not object refs).
    let before_owner_index = state.load_index_ref_list(b"owner_index")?;
    assert!(!before_owner_index.is_empty());

    state.rebuild_indexes_from_objects()?;
    state.verify_indexes()?;

    let after_owner = state.load_index_ref_list(&owner_key)?;
    let after_object = state.load_index_ref_list(b"object_index")?;
    let after_owner_index = state.load_index_ref_list(b"owner_index")?;

    assert_eq!(before_owner, after_owner);
    assert_eq!(before_object, after_object);
    assert_eq!(before_owner_index, after_owner_index);
    assert!(
        after_owner.iter().all(|(_, v)| *v > 0),
        "per-owner object list refs must carry real object versions"
    );
    assert!(
        after_object.iter().all(|(_, v)| *v > 0),
        "object index refs must carry real object versions"
    );
    assert!(
        after_owner_index.iter().all(|(_, v)| *v == 0),
        "global owner_index members are addresses; version must be 0"
    );
    Ok(())
}

#[test]
fn producer_supplied_version_is_ignored_for_new_objects() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();

    let mut create = ChangeSet::new();
    let mut object = address_owned(alice);
    // A producer must not be able to seed a brand-new object at an arbitrary
    // (here overflow-adjacent) version.
    object.version = u64::MAX;
    create.created_objects.push((PARENT_ID.to_string(), object));
    state.apply_changeset_without_supply_validation(&create)?;
    assert_eq!(
        state.get_object(PARENT_ID)?.expect("object").version,
        kanari_types::object::INITIAL_OBJECT_VERSION
    );

    let mut mutate = ChangeSet::new();
    mutate.created_objects.push((PARENT_ID.to_string(), address_owned(alice)));
    state.apply_changeset_without_supply_validation(&mutate)?;
    assert_eq!(
        state.get_object(PARENT_ID)?.expect("object").version,
        kanari_types::object::INITIAL_OBJECT_VERSION + 1
    );
    Ok(())
}

#[test]
fn immutable_object_cannot_be_changed() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    seed_tree(&mut state, alice)?;

    // Freeze the parent: ownership transitions to `Immutable`.
    let mut freeze = ChangeSet::new();
    let mut frozen = address_owned(alice);
    frozen.owner_kind = ObjectOwnerKind::Immutable;
    freeze.created_objects.push((PARENT_ID.to_string(), frozen));
    state.apply_changeset_without_supply_validation(&freeze)?;
    assert_eq!(
        state.get_object(PARENT_ID)?.expect("frozen object").owner_kind,
        ObjectOwnerKind::Immutable
    );

    // Any later write is rejected instead of silently un-freezing the object.
    let mut thaw = ChangeSet::new();
    thaw.created_objects.push((PARENT_ID.to_string(), address_owned(alice)));
    let error = state
        .apply_changeset_without_supply_validation(&thaw)
        .expect_err("immutable objects must reject later writes");
    assert!(error.to_string().contains("immutable"), "unexpected error: {error}");
    assert_eq!(
        state.get_object(PARENT_ID)?.expect("object still present").owner_kind,
        ObjectOwnerKind::Immutable
    );
    Ok(())
}

fn dynamic_field(value: u64) -> DynamicFieldWrite {
    DynamicFieldWrite {
        parent_id: PARENT_ID.to_string(),
        name_bytes: 7u64.to_le_bytes().to_vec(),
        name_type: "u64".to_string(),
        value_type: "u64".to_string(),
        value_bytes: value.to_le_bytes().to_vec(),
        field_object_version: None,
    }
}

#[test]
fn dynamic_field_objects_are_reported_as_object_changes() -> Result<()> {
    let alice = AccountAddress::from_hex_literal("0x1111")?;
    let mut state = StateManager::new_in_memory();
    seed_tree(&mut state, alice)?;

    let add_field = dynamic_field(41);
    let field_id = add_field.field_object_id().expect("derivable field id");

    let mut add = ChangeSet::new();
    add.added_dynamic_fields.push(add_field);
    state.apply_changeset_without_supply_validation_with_audit(&mut add)?;

    let created = add
        .object_changes()
        .into_iter()
        .find(|change| change.object_ref.object_id == field_id)
        .expect("a new dynamic field must appear in object changes");
    assert_eq!(created.change_type, ObjectChangeKind::Created);
    let stored = state.get_object(&field_id)?.expect("field object exists");
    assert_eq!(stored.owner_kind, ObjectOwnerKind::object_owner(PARENT_ID.to_string()));

    // The value type is NOT part of the field object identity (the derived id
    // hashes parent + name type + name bytes): a re-add under the same name
    // with a different value type - the collapsed remove+add of one
    // transaction - replaces the object instead of being rejected.
    let mut new_type = ChangeSet::new();
    new_type.added_dynamic_fields.push(DynamicFieldWrite {
        parent_id: PARENT_ID.to_string(),
        name_bytes: 7u64.to_le_bytes().to_vec(),
        name_type: "u64".to_string(),
        value_type: "bool".to_string(),
        value_bytes: vec![1],
        field_object_version: None,
    });
    state.apply_changeset_without_supply_validation_with_audit(&mut new_type)?;
    let replaced = new_type
        .object_changes()
        .into_iter()
        .find(|change| change.object_ref.object_id == field_id)
        .expect("a retyped dynamic field must appear in object changes");
    assert_eq!(replaced.change_type, ObjectChangeKind::Mutated);
    let stored = state.get_object(&field_id)?.expect("field object exists");
    assert!(
        stored.type_name.contains("bool"),
        "the value type must be replaced, got {}",
        stored.type_name
    );

    let mut update = ChangeSet::new();
    update.added_dynamic_fields.push(dynamic_field(42));
    state.apply_changeset_without_supply_validation_with_audit(&mut update)?;
    let mutated = update
        .object_changes()
        .into_iter()
        .find(|change| change.object_ref.object_id == field_id)
        .expect("a rewritten dynamic field must appear in object changes");
    assert_eq!(mutated.change_type, ObjectChangeKind::Mutated);

    let mut remove = ChangeSet::new();
    remove.removed_dynamic_fields.push(DynamicFieldRemoval {
        parent_id: PARENT_ID.to_string(),
        name_bytes: 7u64.to_le_bytes().to_vec(),
        name_type: "u64".to_string(),
        value_type: None,
        value_bytes: None,
        field_object_version: None,
    });
    state.apply_changeset_without_supply_validation_with_audit(&mut remove)?;
    let deleted = remove
        .object_changes()
        .into_iter()
        .find(|change| change.object_ref.object_id == field_id)
        .expect("a removed dynamic field must appear in object changes");
    assert_eq!(deleted.change_type, ObjectChangeKind::Deleted);
    assert!(state.get_object(&field_id)?.is_none());

    Ok(())
}
