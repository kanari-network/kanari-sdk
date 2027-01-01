use kanari_adapter::changeset::StateAccessSet;
use std::collections::BTreeSet;

#[test]
fn disjoint_shared_object_access_sets_do_not_conflict() {
    let a = StateAccessSet {
        reads: BTreeSet::from([b"object:shared_a".to_vec()]),
        writes: BTreeSet::from([b"object:shared_a".to_vec(), b"gas:a".to_vec()]),
    };
    let b = StateAccessSet {
        reads: BTreeSet::from([b"object:shared_b".to_vec()]),
        writes: BTreeSet::from([b"object:shared_b".to_vec(), b"gas:b".to_vec()]),
    };
    assert!(!super::super::BlockchainEngine::access_sets_conflict(&[a, b]));
}

#[test]
fn overlapping_shared_object_access_sets_conflict() {
    let a = StateAccessSet {
        reads: BTreeSet::from([b"object:shared_a".to_vec()]),
        writes: BTreeSet::from([b"object:shared_a".to_vec()]),
    };
    let b = StateAccessSet {
        reads: BTreeSet::from([b"object:shared_a".to_vec()]),
        writes: BTreeSet::from([b"object:other".to_vec()]),
    };
    assert!(super::super::BlockchainEngine::access_sets_conflict(&[a, b]));
}
