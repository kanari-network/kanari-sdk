use super::*;
use move_core_types::account_address::AccountAddress;

#[test]
fn timestamp_less_syntheses_stamp_the_construction_epoch() -> Result<()> {
    // A runtime constructed at a later checkpoint timestamp (engine
    // startup after a restart) stamps that epoch when no explicit
    // checkpoint timestamp is supplied, instead of genesis 0.
    let day = TxContextModule::EPOCH_DURATION_MS;
    let runtime =
        MoveRuntime::new_internal(vec![], MoveVMState::new_in_memory()?, None, 41 * day, 41)?;

    let bytes = runtime.build_tx_context_bytes(
        None,
        None,
        Some(&[7u8; 32]),
        0,
        runtime.construction_epoch,
    )?;
    let (_sender, _hash, epoch, epoch_timestamp_ms, _ids): (
        AccountAddress,
        Vec<u8>,
        u64,
        u64,
        u64,
    ) = bcs::from_bytes(&bytes)?;
    assert_eq!(epoch_timestamp_ms, 41 * day);
    assert_eq!(epoch, 41);

    // Workers inherit the same construction stamp.
    let worker = runtime.spawn_worker()?;
    assert_eq!(worker.construction_timestamp_ms, 41 * day);
    assert_eq!(worker.construction_epoch, 41);

    Ok(())
}
