use super::*;
use std::collections::BTreeMap;

fn access(reads: &[&[u8]], writes: &[&[u8]]) -> StateAccessSet {
    StateAccessSet {
        reads: reads.iter().map(|key| key.to_vec()).collect(),
        writes: writes.iter().map(|key| key.to_vec()).collect(),
    }
}

#[test]
fn validator_rejects_read_write_and_write_write_conflicts() {
    let mut validator = IncarnationValidator::new();
    assert!(validator.validate(&access(&[b"k1"], &[])));
    validator.commit(0, access(&[b"k1"], &[]));
    // predecessor read k1; a later writer of k1 invalidates successor read
    assert!(!validator.validate(&access(&[], &[b"k1"])));
    assert!(validator.validate(&access(&[], &[b"k2"])));
    validator.commit(1, access(&[], &[b"k2"]));
    assert!(!validator.validate(&access(&[b"k2"], &[])));
    assert!(validator.validate(&access(&[b"k3"], &[b"k4"])));
}

type ReadLogEntry<'a> = (&'a [u8], Option<(u64, u64)>);

fn read_log(entries: Vec<ReadLogEntry<'_>>) -> ReadVersionLog {
    Arc::new(RwLock::new(
        entries.into_iter().map(|(key, version)| (key.to_vec(), version)).collect(),
    ))
}

#[test]
fn read_version_validation_allows_write_built_on_predecessor() {
    // Predecessor published a speculative version of k and committed;
    // successor read k from that version and writes k based on it.
    let mv_state = MultiVersionState::new(None);
    let mut delta = kanari_adapter::VersionDelta::new();
    delta.insert(b"k".to_vec(), Some(Some(vec![1u8])));
    mv_state.install(0, delta);
    let mut validator = IncarnationValidator::new();
    validator.commit(0, access(&[], &[b"k"]));

    let built_on = read_log(vec![(b"k", Some((0, 0)))]);
    assert!(incarnation_valid(
        &validator,
        &access(&[b"k"], &[b"k"]),
        Some(&built_on),
        &mv_state,
        1
    ));

    // Blind write over the committed version (never read k): invalid.
    let blind = read_log(vec![]);
    assert!(!incarnation_valid(&validator, &access(&[], &[b"k"]), Some(&blind), &mv_state, 1));

    // Stale generation: successor read an older incarnation of writer 0.
    let stale = read_log(vec![(b"k", Some((0, 7)))]);
    assert!(!incarnation_valid(&validator, &access(&[b"k"], &[b"k"]), Some(&stale), &mv_state, 1));

    // No log: coarse access-conflict fallback still applies.
    assert!(!incarnation_valid(&validator, &access(&[b"k"], &[b"k"]), None, &mv_state, 1));
    assert!(incarnation_valid(&validator, &access(&[b"other"], &[]), None, &mv_state, 1));
}

#[test]
fn invalidate_dependents_clears_only_stale_downstream_incarnations() {
    let mv_state = MultiVersionState::new(None);
    let mut delta = kanari_adapter::VersionDelta::new();
    delta.insert(b"k".to_vec(), Some(Some(vec![1u8])));
    mv_state.install(1, delta);

    // Reader 2 observed k at writer 1; reader 3 only read an unrelated key.
    let stale = MultiVersionState::new_read_log();
    assert_eq!(mv_state.view_at_tracked(2, stale.clone()).get(b"k"), Some(Some(vec![1])));
    let unrelated = MultiVersionState::new_read_log();
    assert_eq!(mv_state.view_at_tracked(3, unrelated.clone()).get(b"other"), None);

    let mut incarnations =
        vec![None, Some(ChangeSet::new()), Some(ChangeSet::new()), Some(ChangeSet::new())];
    let read_logs = vec![None, None, Some(stale), Some(unrelated)];

    // A re-execution of writer 1 publishes a different version of k.
    let mut delta = kanari_adapter::VersionDelta::new();
    delta.insert(b"k".to_vec(), Some(Some(vec![2u8])));
    let (_, changed) = mv_state.install_with_change(1, delta);
    assert!(changed);
    let changed_keys = std::collections::BTreeSet::from([b"k".to_vec()]);
    invalidate_dependents(&mv_state, 1, Some(&changed_keys), &mut incarnations, &read_logs);

    assert!(incarnations[2].is_none(), "stale downstream incarnation must be cleared");
    assert!(incarnations[3].is_some(), "unrelated downstream incarnation must survive");
}

#[test]
fn committed_version_install_excludes_runtime_bookkeeping() {
    let mv_state = MultiVersionState::new(None);
    let before: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
    let after: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::from([
        (b"object:0x1".to_vec(), Some(vec![1])),
        (b"runtime:state_access_epoch".to_vec(), Some(vec![2])),
        (b"runtime:state_access_version_batch:1".to_vec(), Some(vec![3])),
    ]);
    let before = Arc::new(before);
    let after = Arc::new(after);
    install_committed_version(&mv_state, 0, &before, &after);
    let view = mv_state.view_at(1);
    assert_eq!(view.get(b"object:0x1"), Some(Some(vec![1])));
    assert_eq!(view.get(b"runtime:state_access_epoch"), None);
    assert_eq!(mv_state.latest_writer(1, b"object:0x1"), Some(0));
    assert_eq!(mv_state.latest_writer(1, b"runtime:state_access_epoch"), None);
}

#[test]
fn frontier_changeset_refs_accepts_empty_changeset() {
    let state = StateManager::new_in_memory();
    let cs = ChangeSet::default();
    frontier_changeset_refs_race(&state, &cs).expect("no deleted refs means no frontier race");
}

#[test]
fn frontier_changeset_refs_fail_closed_on_missing_object() {
    let state = StateManager::new_in_memory();
    let mut cs = ChangeSet::default();
    cs.deleted_object_refs.push(kanari_types::transaction::ObjectRef::new(
        "0x00000000000000000000000000000000000000000000000000000000000000ab".to_string(),
        3,
        "digest".to_string(),
    ));
    let error = frontier_changeset_refs_race(&state, &cs)
        .expect_err("a deleted ref absent from committed state must race");
    assert!(
        error.downcast_ref::<kanari_adapter::object_access::ObjectRaceError>().is_some(),
        "expected typed object race, got {error:?}"
    );
}

#[test]
fn frontier_changeset_refs_skip_object_created_and_deleted_in_same_tx() {
    use move_core_types::account_address::AccountAddress;
    let state = StateManager::new_in_memory();
    let id = "0x00000000000000000000000000000000000000000000000000000000000000cd".to_string();
    let owner = AccountAddress::from_hex_literal("0x1").unwrap();
    let mut cs = ChangeSet::default();
    cs.created_objects.push((
        id.clone(),
        kanari_adapter::changeset::CreatedObject {
            owner,
            owner_kind: kanari_types::transaction::ObjectOwnerKind::AddressOwner(
                owner.to_hex_literal(),
            ),
            uid: None,
            id: None,
            type_name: "0x2::test::Obj".to_string(),
            data: vec![],
            version: 1,
        },
    ));
    cs.deleted_object_refs.push(kanari_types::transaction::ObjectRef::new(id, 1, String::new()));
    frontier_changeset_refs_race(&state, &cs)
        .expect("create-then-delete in one tx has no committed predecessor");
}
