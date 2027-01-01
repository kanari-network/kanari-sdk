use super::*;
use crate::engine::test_support::{fund_sender_with_coin, signed_transfer_with_refs};
use kanari_crypto::keys::{CurveType, generate_keypair};
use std::sync::Barrier;
use std::sync::atomic::Ordering;

/// Next checkpoint on the current chain with the given transactions and no
/// DAG vertices (the metadata path only needs sequence/prev-hash linkage).
fn next_checkpoint(engine: &BlockchainEngine, transactions: Vec<SignedTransaction>) -> Checkpoint {
    let chain = engine.blockchain_read();
    Checkpoint::new(
        chain.latest_checkpoint().sequence.saturating_add(1),
        Vec::new(),
        transactions,
        Vec::new(),
        1,
        chain.latest_checkpoint().hash().unwrap(),
    )
}

fn funded_transfer(
    engine: &BlockchainEngine,
) -> (SignedTransaction, Checkpoint, PreparedCheckpointState) {
    let sender = generate_keypair(CurveType::Ed25519).unwrap();
    let recipient = generate_keypair(CurveType::Ed25519).unwrap();
    fund_sender_with_coin(engine, &sender.address, "0xaaaa", 3_000_000);
    fund_sender_with_coin(engine, &sender.address, "0x1001", 1_000_000);
    engine.state_write().commit().unwrap();

    let tx = signed_transfer_with_refs(
        &sender,
        &recipient.address,
        "0xaaaa",
        3_000_000,
        "0x1001",
        1_000_000,
    );
    let mut checkpoint = next_checkpoint(engine, vec![tx.clone()]);
    let prepared = engine.prepare_checkpoint_state(&checkpoint).unwrap();
    checkpoint.state_root = prepared.state_root.clone();
    (tx, checkpoint, prepared)
}

#[test]
fn staged_framework_upgrade_commits_with_the_next_checkpoint() {
    let temp = tempfile::tempdir().unwrap();
    let engine = BlockchainEngine::new_dir(temp.path().to_str().unwrap()).unwrap();
    let store = engine.persistent_store.as_ref().unwrap().clone();
    let vm_state = kanari_adapter::storage::move_vm_state::MoveVMState::new(store);
    let module_id = vm_state
        .get_all_module_ids()
        .unwrap()
        .into_iter()
        .find(|id| *id.address() == kanari_types::address::Address::kanari_system_account_address())
        .expect("genesis has system framework modules");
    let old = vm_state.try_get_canonical_module(&module_id).unwrap().unwrap();
    let mut new = old.clone();
    new.push(0); // any different payload; apply does not re-verify module bytes
    vm_state.stage_framework_module(&module_id, &new).unwrap();
    assert_eq!(vm_state.try_get_module(&module_id).unwrap(), Some(new.clone()));

    let mut checkpoint = next_checkpoint(&engine, Vec::new());
    let prepared = engine.prepare_checkpoint_state(&checkpoint).unwrap();
    checkpoint.state_root = prepared.state_root.clone();
    engine.apply_prepared_checkpoint(checkpoint, prepared.state, false, true).unwrap();

    assert!(vm_state.pending_framework_updates().unwrap().is_empty());
    assert_eq!(vm_state.try_get_canonical_module(&module_id).unwrap(), Some(new));
}

#[test]
fn post_commit_finalize_failure_halts_the_engine() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let (_tx, checkpoint, prepared) = funded_transfer(&engine);
    let committed_root = prepared.state_root.clone();
    let gate = engine.finalization_gate();

    // A second, fully prepared checkpoint that must never commit after the
    // first finalize fails post-commit.
    let mut retry = next_checkpoint(&engine, Vec::new());
    let retry_prepared = engine.prepare_checkpoint_state(&retry).unwrap();
    retry.state_root = retry_prepared.state_root.clone();

    gate.fail_next_metadata.store(true, Ordering::SeqCst);
    let error = engine
        .apply_prepared_checkpoint(checkpoint, prepared.state, false, true)
        .expect_err("post-commit metadata failure must surface");
    let error_chain = format!("{error:#}");
    assert!(error_chain.contains("halted"), "unexpected error: {error_chain}");
    assert!(error_chain.contains("injected post-commit"), "{error_chain}");

    // The state commit happened (it is the point of no return) but the
    // checkpoint metadata did not.
    assert_eq!(gate.commits.load(Ordering::SeqCst), 1);
    assert_eq!(engine.blockchain_read().height(), 0);
    assert_eq!(engine.state_read().try_compute_state_root().unwrap(), committed_root);

    // The engine is latched: neither a new prepare nor the already
    // prepared checkpoint may execute or commit again.
    let error = match engine.prepare_checkpoint_state(&next_checkpoint(&engine, Vec::new())) {
        Ok(_) => panic!("halted engine must refuse to prepare"),
        Err(error) => error,
    };
    assert!(format!("{error:#}").contains("halted"), "{error:#}");
    let error = engine
        .apply_prepared_checkpoint(retry, retry_prepared.state, false, true)
        .expect_err("halted engine must refuse to finalize");
    assert!(format!("{error:#}").contains("halted"), "{error:#}");
    assert_eq!(gate.commits.load(Ordering::SeqCst), 1);
    assert_eq!(engine.blockchain_read().height(), 0);
}

#[test]
fn restart_recovers_metadata_after_post_commit_finalize_failure() {
    let temp_dir = tempfile::tempdir().unwrap();
    let data_dir = temp_dir.path().to_str().unwrap();
    let committed_root;
    {
        let engine = BlockchainEngine::new_dir(data_dir).unwrap();
        let (_tx, checkpoint, prepared) = funded_transfer(&engine);
        committed_root = prepared.state_root.clone();
        engine.finalization_gate().fail_next_metadata.store(true, Ordering::SeqCst);
        let error = engine
            .apply_prepared_checkpoint(checkpoint, prepared.state, false, true)
            .expect_err("post-commit metadata failure must surface");
        assert!(format!("{error:#}").contains("halted"), "{error:#}");
        assert!(
            engine
                .persistent_store
                .as_ref()
                .unwrap()
                .load::<Checkpoint>(BlockchainEngine::pending_checkpoint_commit_key())
                .unwrap()
                .is_some(),
            "the durable commit marker must survive the fatal finalize"
        );
    }

    // Operator restart: startup recovery finishes the metadata from the
    // durable marker instead of re-executing against advanced state.
    let restarted = BlockchainEngine::new_dir(data_dir).unwrap();
    assert_eq!(restarted.blockchain_read().height(), 1);
    assert_eq!(restarted.state_read().try_compute_state_root().unwrap(), committed_root);
    assert!(
        restarted
            .persistent_store
            .as_ref()
            .unwrap()
            .load::<Checkpoint>(BlockchainEngine::pending_checkpoint_commit_key())
            .unwrap()
            .is_none(),
        "startup recovery must clear the durable commit marker"
    );
}

#[test]
fn finalization_gate_is_shared_by_engine_clones_but_not_engines() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let clone = engine.clone_for_dag();
    let gate = engine.finalization_gate();
    let clone_gate = clone.finalization_gate();
    assert!(
        Arc::ptr_eq(&gate, &clone_gate),
        "the DAG clone must share the engine's gate even though it has its own DAG cache"
    );
    let other = BlockchainEngine::new_in_memory().unwrap();
    assert!(!Arc::ptr_eq(&gate, &other.finalization_gate()));

    let held = gate.state.lock().unwrap();
    assert!(clone_gate.state.try_lock().is_err(), "the gate must serialize clones");
    drop(held);
    assert!(clone_gate.state.try_lock().is_ok());
}

#[test]
fn concurrent_finalizes_commit_exactly_once() {
    let engine = BlockchainEngine::new_in_memory().unwrap();
    let gate = engine.finalization_gate();
    let rounds = 4u64;
    for round in 0..rounds {
        let mut left = next_checkpoint(&engine, Vec::new());
        let mut right = next_checkpoint(&engine, Vec::new());
        let left_prepared = engine.prepare_checkpoint_state(&left).unwrap();
        let right_prepared = engine.prepare_checkpoint_state(&right).unwrap();
        left.state_root = left_prepared.state_root;
        right.state_root = right_prepared.state_root;

        let barrier = Arc::new(Barrier::new(3));
        let left_engine = engine.clone_for_dag();
        let right_engine = engine.clone_for_dag();
        let left_barrier = barrier.clone();
        let right_barrier = barrier.clone();
        let left_handle = std::thread::spawn(move || {
            left_barrier.wait();
            left_engine.apply_prepared_checkpoint(left, left_prepared.state, false, true)
        });
        let right_handle = std::thread::spawn(move || {
            right_barrier.wait();
            right_engine.apply_prepared_checkpoint(right, right_prepared.state, false, true)
        });
        barrier.wait();
        let left_result = left_handle.join().unwrap();
        let right_result = right_handle.join().unwrap();
        assert!(
            left_result.is_ok() ^ right_result.is_ok(),
            "exactly one concurrent finalize must commit: left={left_result:?} right={right_result:?}"
        );
        assert_eq!(
            gate.commits.load(Ordering::SeqCst) as u64,
            round + 1,
            "exactly one state commit per round"
        );
    }
    assert_eq!(engine.blockchain_read().height(), rounds);
}
