use anyhow::Result;
use kanari_move_runtime_v2::changeset::{ChangeSet, CreatedObject};
use kanari_move_runtime_v2::state::StateManager;
use kanari_types::transaction::ObjectOwnerKind;
use move_core_types::account_address::AccountAddress;

#[test]
fn create_then_delete_same_changeset_does_not_resurrect() -> Result<()> {
    let mut state = StateManager::new_in_memory();
    let id = "0x0000000000000000000000000000000000000000000000000000000000001111".to_string();
    let obj = CreatedObject {
        owner: AccountAddress::from_hex_literal("0x1")?,
        owner_kind: ObjectOwnerKind::AddressOwner(
            "0x0000000000000000000000000000000000000000000000000000000000000001".to_string(),
        ),
        uid: None,
        id: None,
        type_name: "0x2::coin::Coin<0x2::kanari::KANARI>".to_string(),
        data: vec![0u8; 40],
        version: 1,
    };
    let mut cs = ChangeSet::default();
    cs.created_objects.push((id.clone(), obj));
    cs.deleted_objects.push(id.clone());
    state.apply_changeset(&cs)?;
    state.commit()?;
    assert!(state.get_object(&id)?.is_none(), "create-then-delete must not leave object live");
    Ok(())
}
