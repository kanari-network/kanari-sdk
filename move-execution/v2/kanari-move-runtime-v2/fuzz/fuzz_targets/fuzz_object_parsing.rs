// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

#![no_main]

use arbitrary::Unstructured;
use kanari_move_runtime_v2::changeset::CreatedObject;
use kanari_types::object::{IDRecord, UIDRecord};
use kanari_types::package::Package;
use kanari_types::transaction::ObjectOwnerKind;
use libfuzzer_sys::fuzz_target;
use move_core_types::account_address::AccountAddress;

fn sample_owner_address() -> AccountAddress {
    AccountAddress::from_hex_literal("0x11111111111111111111111111111111")
        .unwrap_or_else(|_| AccountAddress::new([0x11u8; 32]))
}

fuzz_target!(|data: &[u8]| {
    let mut unstructured = Unstructured::new(data);

    // CreatedObject serialization / deserialization roundtrip.
    if let Ok(type_str) = unstructured.arbitrary::<String>()
        && let Ok(payload) = unstructured.arbitrary::<Vec<u8>>()
        && let Ok(version) = unstructured.arbitrary::<u64>()
    {
        let owner = sample_owner_address();
        let owner_kind =
            ObjectOwnerKind::AddressOwner(kanari_types::object::object_id_for_address(&owner));

        let created = CreatedObject {
            owner,
            owner_kind: owner_kind.clone(),
            uid: Some(UIDRecord::new(AccountAddress::new([1u8; 32]))),
            id: Some(IDRecord::new(AccountAddress::new([2u8; 32]))),
            type_: type_str.clone(),
            data: payload.clone(),
            version,
        };

        if let Ok(serialized) = bcs::to_bytes(&created) {
            let deserialized: Result<CreatedObject, _> = bcs::from_bytes(&serialized);
            if let Ok(roundtripped) = deserialized {
                assert_eq!(roundtripped.data, created.data);
                assert_eq!(roundtripped.version, created.version);
                assert_eq!(roundtripped.type_, created.type_);
            }
        }

        if let Ok(json) = serde_json::to_string(&created) {
            let deserialized: Result<CreatedObject, _> = serde_json::from_str(&json);
            if let Ok(roundtripped) = deserialized {
                assert_eq!(roundtripped.data, created.data);
                assert_eq!(roundtripped.version, created.version);
            }
        }

        // Digest and object_ref must match the stored payload.
        let digest = created.digest();
        assert!(!digest.is_empty(), "digest must never be empty");
        let object_ref = created.object_ref(
            "0x000000000000000000000000000000000000000000000000000000000000007e",
        );
        assert_eq!(
            object_ref.object_id,
            "0x000000000000000000000000000000000000000000000000000000000000007e"
        );
        assert_eq!(object_ref.version, Some(created.version));
        assert_eq!(object_ref.digest.as_ref(), Some(&digest));

        // The same payload without UID/ID must produce the same digest.
        let created_no_uid = CreatedObject {
            owner,
            owner_kind,
            uid: None,
            id: None,
            type_: type_str,
            data: payload,
            version,
        };
        assert_eq!(created_no_uid.digest(), digest);
        let _ = created_no_uid.object_ref(
            "0x000000000000000000000000000000000000000000000000000000000000007f",
        );
    }

    // Immutable Package objects carry published module names.
    if let Ok(address_bytes) = unstructured.arbitrary::<[u8; 32]>() {
        let publisher = AccountAddress::new(address_bytes);
        let mut package = Package::new(publisher, publisher, Default::default());

        if let Ok(module_count) = unstructured.int_in_range(0..=10u32) {
            for i in 0..module_count {
                package.modules.insert(format!("module_{i}"));
            }
        }

        if let Ok(serialized) = bcs::to_bytes(&package) {
            let deserialized: Result<Package, _> = bcs::from_bytes(&serialized);
            if let Ok(roundtripped) = deserialized {
                assert_eq!(roundtripped.publisher, package.publisher);
                assert_eq!(roundtripped.modules, package.modules);
            }
        }

        if let Ok(json) = serde_json::to_string(&package) {
            let _: Result<Package, _> = serde_json::from_str(&json);
        }

        let cloned = package.clone();
        assert_eq!(cloned.publisher, package.publisher);
        assert_eq!(cloned.modules, package.modules);
    }

    // Every ObjectOwnerKind variant must survive a serde roundtrip.
    let owner_hex = kanari_types::object::object_id_for_address(&sample_owner_address());
    for kind in [
        ObjectOwnerKind::AddressOwner(owner_hex.clone()),
        ObjectOwnerKind::Shared,
        ObjectOwnerKind::Immutable,
    ] {
        if let Ok(json) = serde_json::to_string(&kind) {
            let parsed: Result<ObjectOwnerKind, _> = serde_json::from_str(&json);
            assert_eq!(
                parsed.ok().as_ref(),
                Some(&kind),
                "owner kind serde roundtrip must preserve the value"
            );
        }
    }
});
