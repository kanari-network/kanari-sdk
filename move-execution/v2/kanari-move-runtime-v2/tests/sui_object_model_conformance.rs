use kanari_types::transaction::ObjectOwnerKind;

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
