// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

#![no_main]

use arbitrary::{Arbitrary, Unstructured};
use kanari_move_runtime_v2::changeset::{
    ChangeSet, CreatedObject, DynamicFieldRemoval, DynamicFieldWrite, StateAccessSet,
};
use kanari_move_runtime_v2::state::StateManager;
use kanari_types::transaction::ObjectOwnerKind;
use libfuzzer_sys::fuzz_target;
use move_core_types::account_address::AccountAddress;

fn default_owner_address() -> AccountAddress {
    AccountAddress::from_hex_literal("0x11111111111111111111111111111111")
        .unwrap_or_else(|_| AccountAddress::new([0x11u8; 32]))
}

fn object_id_for(data: &[u8]) -> String {
    let hash = kanari_crypto::hash_data_blake3(data);
    let mut object_id = String::from("0x");
    for byte in hash.iter().take(8) {
        object_id.push_str(&format!("{:02x}", byte));
    }
    object_id
}

/// Arbitrary ObjectOwnerKind generator (AddressOwner | Shared | Immutable).
#[derive(Debug, Arbitrary)]
enum ArbitraryObjectOwnerKind {
    AddressOwner,
    Shared,
    Immutable,
}

impl From<ArbitraryObjectOwnerKind> for ObjectOwnerKind {
    fn from(arb: ArbitraryObjectOwnerKind) -> Self {
        match arb {
            ArbitraryObjectOwnerKind::AddressOwner => {
                ObjectOwnerKind::AddressOwner(kanari_types::object::object_id_for_address(
                    &default_owner_address(),
                ))
            }
            ArbitraryObjectOwnerKind::Shared => {
                ObjectOwnerKind::Shared { initial_shared_version: 1 }
            }
            ArbitraryObjectOwnerKind::Immutable => ObjectOwnerKind::Immutable,
        }
    }
}

/// Arbitrary CreatedObject generator.
#[derive(Debug, Arbitrary)]
struct ArbitraryCreatedObject {
    owner_bytes: [u8; 32],
    owner_kind: ArbitraryObjectOwnerKind,
    type_str: String,
    data: Vec<u8>,
    version: u64,
}

impl From<ArbitraryCreatedObject> for CreatedObject {
    fn from(arb: ArbitraryCreatedObject) -> Self {
        Self {
            owner: AccountAddress::new(arb.owner_bytes),
            owner_kind: arb.owner_kind.into(),
            uid: None,
            id: None,
            type_name: arb.type_str,
            data: arb.data,
            version: arb.version,
        }
    }
}

/// Arbitrary dynamic-field effect generator.
#[derive(Debug, Arbitrary)]
struct ArbitraryDynamicField {
    parent_bytes: [u8; 32],
    name_bytes: Vec<u8>,
    name_type: String,
    value_type: String,
    value_bytes: Vec<u8>,
}

/// Arbitrary ChangeSet generator.
#[derive(Debug, Arbitrary)]
struct ArbitraryChangeSet {
    objects: Vec<ArbitraryCreatedObject>,
    added_fields: Vec<ArbitraryDynamicField>,
    removed_fields: Vec<ArbitraryDynamicField>,
    access_reads: Vec<Vec<u8>>,
    access_writes: Vec<Vec<u8>>,
}

fuzz_target!(|data: &[u8]| {
    let mut unstructured = Unstructured::new(data);

    // Sequence of fuzzed changesets applied to one state: later changesets
    // observe earlier ones (versions, tombstones, owner indexes).
    let mut state = StateManager::new_in_memory();
    for _step in 0..3 {
        let Ok(arb) = ArbitraryChangeSet::arbitrary(&mut unstructured) else {
            return;
        };

        let mut cs = ChangeSet::new();
        for obj in arb.objects {
            let created: CreatedObject = obj.into();
            let object_id = object_id_for(&created.data);
            cs.created_objects.push((object_id, created));
        }
        // Dynamic-field effects: apply must reject/accept them without
        // panicking, and merge netting must keep the last op per identity.
        for field in arb.added_fields {
            if field.name_bytes.len() > 64 || field.value_bytes.len() > 64 {
                continue;
            }
            cs.added_dynamic_fields.push(DynamicFieldWrite {
                parent_id: AccountAddress::new(field.parent_bytes).to_hex_literal(),
                name_bytes: field.name_bytes,
                name_type: field.name_type,
                value_type: field.value_type,
                value_bytes: field.value_bytes,
            });
        }
        for field in arb.removed_fields {
            if field.name_bytes.len() > 64 {
                continue;
            }
            cs.removed_dynamic_fields.push(DynamicFieldRemoval {
                parent_id: AccountAddress::new(field.parent_bytes).to_hex_literal(),
                name_bytes: field.name_bytes,
                name_type: field.name_type,
                value_type: None,
                value_bytes: None,
            });
        }
        // Access manifests are built through the public reads/writes sets.
        let mut access = StateAccessSet::default();
        for key in arb.access_reads {
            access.reads.insert(key);
        }
        for key in arb.access_writes {
            access.writes.insert(key);
        }

        // Applying a fuzzed changeset must never panic.
        let _ = state.apply_changeset(&cs);

        // merge() and merge_from() must agree (netting keeps the last op per
        // identity), and applying the self-merged changeset must not panic.
        let mut by_move = cs.clone();
        by_move.merge(cs.clone());
        let mut by_ref = cs.clone();
        by_ref.merge_from(&cs);
        if let (Ok(a), Ok(b)) = (bcs::to_bytes(&by_move), bcs::to_bytes(&by_ref)) {
            assert_eq!(a, b, "merge and merge_from must produce identical changesets");
        }
        let mut merged_state = StateManager::new_in_memory();
        let _ = merged_state.apply_changeset(&by_move);

        // Object invariants: digest and object_ref stay consistent with the payload.
        for (object_id, created) in &cs.created_objects {
            let digest = created.digest(object_id);
            assert!(!digest.is_empty(), "digest must never be empty");
            let object_ref = created.object_ref(object_id);
            assert_eq!(object_ref.object_id, *object_id);
            assert_eq!(object_ref.version, created.initial_version());
            assert_eq!(object_ref.digest, digest);
        }

        // Conflict detection is symmetric, and an empty manifest never conflicts.
        let derived = cs.deterministic_access_set();
        assert_eq!(
            access.conflicts_with(&derived),
            derived.conflicts_with(&access),
            "conflicts_with must be symmetric"
        );
        assert!(
            !StateAccessSet::default().conflicts_with(&access),
            "an empty access set never conflicts"
        );

        // State invariants after every applied step: the object index holds
        // each id once and object-owned objects always have a live parent.
        let visible = state
            .query_objects(None, None, None, None, None)
            .unwrap_or_default();
        let mut seen = std::collections::BTreeSet::new();
        for (id, obj) in &visible {
            assert!(seen.insert(id.clone()), "duplicate object index entry {id}");
            if let ObjectOwnerKind::ObjectOwner(parent) = &obj.owner_kind {
                assert!(
                    state.get_object(parent).unwrap_or(None).is_some(),
                    "orphan object {id} owned by missing parent {parent}"
                );
                // Owner-index consistency (DOF lifecycle invariant): a child
                // owned by a field object must be reachable from that field's
                // owned-object index.
                if let Ok(parent_addr) = AccountAddress::from_hex_literal(parent) {
                    let siblings = state
                        .query_objects(
                            Some(parent_addr),
                            Some(&ObjectOwnerKind::object_owner(parent.clone())),
                            None,
                            None,
                            None,
                        )
                        .unwrap_or_default();
                    assert!(
                        siblings.iter().any(|(child_id, _)| child_id == id),
                        "child {id} missing from owner index of {parent}"
                    );
                }
            }
        }
    }
});
