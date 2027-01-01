use anyhow::Result;
use kanari_move_runtime_v2::state::StateManager;
use kanari_move_runtime_v2::storage::keys;

#[test]
fn commit_rejects_latest_pointer_without_versioned_blob() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    let id = "0x000000000000000000000000000000000000000000000000000000000000dead";
    let pointer_key = keys::object_latest_key(id);
    let pointer_value = bcs::to_bytes(&58u64)?;

    let err = state
        .commit_with_raw_changes(vec![(pointer_key, pointer_value)], Vec::new())
        .expect_err("pointer without versioned blob must be rejected");
    let msg = format!("{err:#}");
    assert!(msg.contains("Refusing to commit"), "{msg}");
    assert!(msg.contains("missing version 58"), "{msg}");
    Ok(())
}

#[test]
fn commit_accepts_latest_pointer_when_versioned_blob_exists() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    let id = "0x000000000000000000000000000000000000000000000000000000000000beef";
    let pointer_key = keys::object_latest_key(id);
    let versioned_key = keys::object_versioned_key(id, 1);
    let pointer_value = bcs::to_bytes(&1u64)?;

    // Minimal blob bytes are enough for the commit guard; this is not a
    // semantic object read test.
    state.commit_with_raw_changes(
        vec![(pointer_key, pointer_value), (versioned_key, vec![1, 2, 3])],
        Vec::new(),
    )?;
    Ok(())
}

#[test]
fn commit_rejects_latest_pointer_to_deleted_version_blob() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    let id = "0x000000000000000000000000000000000000000000000000000000000000cafe";
    let pointer_key = keys::object_latest_key(id);
    let versioned_key = keys::object_versioned_key(id, 2);
    let pointer_value = bcs::to_bytes(&2u64)?;

    let err = state
        .commit_with_raw_changes(vec![(pointer_key, pointer_value)], vec![versioned_key])
        .expect_err("pointer to deleted version blob must be rejected");
    let msg = format!("{err:#}");
    assert!(msg.contains("Refusing to commit"), "{msg}");
    assert!(msg.contains("being deleted"), "{msg}");
    Ok(())
}
