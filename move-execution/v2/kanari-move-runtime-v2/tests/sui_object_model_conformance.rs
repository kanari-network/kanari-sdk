use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;

const OBJECT_ID: &str = "0x00000000000000000000000000000000000000000000000000000000000000a1";

#[test]
fn owner_is_exactly_one_supported_object_owner_variant() {
    let variants = [
        ObjectOwnerKind::AddressOwner("0x1".to_string()),
        ObjectOwnerKind::ObjectOwner(OBJECT_ID.to_string()),
        ObjectOwnerKind::Shared { initial_shared_version: 1 },
        ObjectOwnerKind::Immutable,
    ];

    let kinds: Vec<&str> = variants
        .iter()
        .map(|owner| match owner {
            ObjectOwnerKind::AddressOwner(_) => "address",
            ObjectOwnerKind::ObjectOwner(_) => "object",
            ObjectOwnerKind::Shared { .. } => "shared",
            ObjectOwnerKind::Immutable => "immutable",
        })
        .collect();

    assert_eq!(kinds, ["address", "object", "shared", "immutable"]);
}

#[test]
fn shared_owner_ref_version_is_stable_at_initial_shared_version() {
    let owner = ObjectOwnerKind::Shared { initial_shared_version: 7 };

    assert_eq!(owner.ref_version(7), 7);
    assert_eq!(owner.ref_version(12), 7);
    assert_eq!(owner.initial_shared_version(), Some(7));
}

#[test]
fn non_shared_owner_ref_version_is_the_current_object_version() {
    let address =
        ObjectOwnerKind::AddressOwner("0x0000000000000000000000000000000000000001".to_string());
    let object =
        ObjectOwnerKind::ObjectOwner("0x00000000000000000000000000000000000000a1".to_string());

    assert_eq!(address.ref_version(12), 12);
    assert_eq!(object.ref_version(12), 12);
    assert_eq!(object.owner_object_id(), Some("0x00000000000000000000000000000000000000a1"));
}

#[test]
fn address_owner_indexes_do_not_include_shared_or_immutable_objects() {
    use kanari_move_runtime_v2::changeset::CreatedObject;
    use kanari_move_runtime_v2::{ChangeSet, state::StateManager};

    let owner = AccountAddress::from_hex_literal(
        "0x0000000000000000000000000000000000000000000000000000000000000011",
    )
    .expect("valid owner");
    let mut state = StateManager::new_in_memory();
    let mut changeset = ChangeSet::new();

    changeset.created_objects.push((
        "0x00000000000000000000000000000000000000000000000000000000000000a1".to_string(),
        CreatedObject {
            owner,
            owner_kind: ObjectOwnerKind::address_owner(&owner),
            uid: None,
            id: None,
            type_name: "0x2::test::AddressOwned".to_string(),
            data: vec![1],
            version: 1,
        },
    ));
    changeset.created_objects.push((
        "0x00000000000000000000000000000000000000000000000000000000000000a2".to_string(),
        CreatedObject {
            owner: AccountAddress::ZERO,
            owner_kind: ObjectOwnerKind::Shared { initial_shared_version: 1 },
            uid: None,
            id: None,
            type_name: "0x2::test::Shared".to_string(),
            data: vec![1],
            version: 1,
        },
    ));
    changeset.created_objects.push((
        "0x00000000000000000000000000000000000000000000000000000000000000a3".to_string(),
        CreatedObject {
            owner: AccountAddress::ZERO,
            owner_kind: ObjectOwnerKind::Immutable,
            uid: None,
            id: None,
            type_name: "0x2::test::Immutable".to_string(),
            data: vec![1],
            version: 1,
        },
    ));

    state.apply_changeset_without_supply_validation(&changeset).expect("apply objects");
    assert_eq!(
        state.get_owned_objects(&owner).expect("owned objects"),
        vec!["0x00000000000000000000000000000000000000000000000000000000000000a1"]
    );
}
