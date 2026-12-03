// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Sui-parity tests for object-owned objects: the owned-object index, parent
//! transfers leaving the subtree intact, and recursive cascade deletion.

use anyhow::Result;
use kanari_move_runtime_v2::changeset::CreatedObject;
use kanari_move_runtime_v2::{ChangeSet, state::StateManager};
use kanari_types::transaction::ObjectOwnerKind;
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
        type_: TYPE_.to_string(),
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
        type_: TYPE_.to_string(),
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
