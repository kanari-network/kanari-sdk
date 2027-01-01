use super::*;
use crate::changeset::{ChangeSet, DynamicFieldRemoval};

#[test]
fn speculative_delta_tombstones_dof_child_on_removal() {
    let parent_id =
        "0x0000000000000000000000000000000000000000000000000000000000000002".to_string();
    let name_type = "0x2::dynamic_object_field::Wrapper<u64>".to_string();
    let name_bytes = vec![7u8];
    let mut child_uid = [0u8; 32];
    child_uid[31] = 0x44;
    let child_addr = AccountAddress::new(child_uid);
    let child_id = kanari_types::object::canonical_object_id(&child_addr.to_hex_literal()).unwrap();
    let mut value_bytes = child_addr.as_ref().to_vec();
    value_bytes.extend_from_slice(&[1, 2, 3]);

    let mut cs = ChangeSet::default();
    cs.removed_dynamic_fields.push(DynamicFieldRemoval {
        parent_id: parent_id.clone(),
        name_bytes: name_bytes.clone(),
        name_type: name_type.clone(),
        value_type: Some("0x2::coin::Coin<u64>".to_string()),
        value_bytes: Some(value_bytes),
        field_object_version: None,
    });

    let delta = cs.speculative_version_delta();
    let field_id = dynamic_field_object_id(&parent_id, &name_type, &name_bytes);
    let field_key = crate::common::keys::object_latest_key(&field_id);
    let child_key = crate::common::keys::object_latest_key(&child_id);
    assert_eq!(delta.get(&field_key), Some(&Some(None)));
    assert_eq!(delta.get(&child_key), Some(&Some(None)));
}

#[test]
fn speculative_delta_keeps_dof_child_transferred_out() {
    use kanari_types::transaction::ObjectOwnerKind;

    let parent_id =
        "0x0000000000000000000000000000000000000000000000000000000000000002".to_string();
    let name_type = "0x2::dynamic_object_field::Wrapper<u64>".to_string();
    let name_bytes = vec![7u8];
    let child_addr = AccountAddress::new([0x44; 32]);
    let child_id = kanari_types::object::canonical_object_id(&child_addr.to_hex_literal()).unwrap();
    let mut value_bytes = child_addr.as_ref().to_vec();
    value_bytes.extend_from_slice(&[1, 2, 3]);

    let mut cs = ChangeSet::default();
    cs.removed_dynamic_fields.push(DynamicFieldRemoval {
        parent_id: parent_id.clone(),
        name_bytes: name_bytes.clone(),
        name_type: name_type.clone(),
        value_type: Some("0x2::coin::Coin<u64>".to_string()),
        value_bytes: Some(value_bytes.clone()),
        field_object_version: None,
    });
    // The returned child is transferred out in the same changeset.
    let recipient = AccountAddress::new([0x55; 32]);
    cs.created_objects.push((
        child_id.clone(),
        crate::changeset::CreatedObject {
            owner: recipient,
            owner_kind: ObjectOwnerKind::address_owner(&recipient),
            uid: None,
            id: None,
            type_name: "0x2::coin::Coin<u64>".to_string(),
            data: value_bytes,
            version: 2,
        },
    ));

    let delta = cs.speculative_version_delta();
    let field_id = dynamic_field_object_id(&parent_id, &name_type, &name_bytes);
    let field_key = crate::common::keys::object_latest_key(&field_id);
    // The transferred child is written at its created version (2): the
    // versioned entry carries bytes and the pointer names version 2.
    let child_key = crate::common::keys::object_versioned_key(&child_id, 2);
    assert_eq!(delta.get(&field_key), Some(&Some(None)));
    assert!(
        matches!(delta.get(&child_key), Some(Some(Some(_)))),
        "transferred child must stay written, not tombstoned: {:?}",
        delta.get(&child_key)
    );
}
