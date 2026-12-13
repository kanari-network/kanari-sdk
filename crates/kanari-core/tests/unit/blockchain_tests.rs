// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use kanari_types::error::KanariUnwrapExt;
use kanari_types::transaction::{ObjectRef, Transaction};

#[test]
fn stored_epoch_advances_on_scheduled_boundaries() {
    use kanari_types::tx_context::TxContextModule;
    let day = TxContextModule::EPOCH_DURATION_MS;
    let mut chain = Blockchain::new();
    let anchor = chain.genesis_timestamp();

    // Genesis epoch 0 anchored at the genesis checkpoint timestamp.
    assert_eq!(chain.epoch(), 0);
    assert_eq!(chain.epoch_start_timestamp_ms(), anchor);

    // First-checkpoint rebase: before any checkpoint commits, the
    // candidate anchors epoch 0's start to the supplied timestamp
    // instead of jumping by the whole span since the genesis anchor.
    assert_eq!(chain.epoch_state_after(anchor + 1_000), (0, anchor + 1_000, day));
    assert_eq!(chain.advance_epoch_to_timestamp(anchor + 1_000), 0);
    assert_eq!(chain.epoch(), 0);
    assert_eq!(chain.epoch_start_timestamp_ms(), anchor + 1_000);

    // Commit checkpoint 1 (height 1); rebase stays idempotent.
    let checkpoint = Checkpoint::new(
        1,
        vec![[1u8; 32]],
        vec![test_tx("0xaaaa")],
        vec![2u8; 32],
        anchor + 1_000,
        chain.latest_checkpoint().hash().invariant("checkpoint hash"),
    );
    chain.add_checkpoint_with_validation(checkpoint, false).invariant("test operation");
    assert_eq!(chain.advance_epoch_to_timestamp(anchor + 1_000), 0);
    assert_eq!(chain.epoch_start_timestamp_ms(), anchor + 1_000);

    // Crossing two boundaries advances by two, start stays scheduled.
    assert_eq!(chain.advance_epoch_to_timestamp(anchor + 1_000 + 2 * day + 5), 2);
    assert_eq!(chain.epoch(), 2);
    assert_eq!(chain.epoch_start_timestamp_ms(), anchor + 1_000 + 2 * day);

    // Idempotent for the same commit timestamp.
    assert_eq!(chain.advance_epoch_to_timestamp(anchor + 1_000 + 2 * day + 5), 0);
    assert_eq!(chain.epoch(), 2);

    // Earlier timestamps never move the stored epoch backwards.
    assert_eq!(chain.advance_epoch_to_timestamp(anchor), 0);
    assert_eq!(chain.epoch(), 2);

    // A stored duration snapshot governs future boundaries only.
    let start = chain.epoch_start_timestamp_ms();
    chain.set_epoch_state(2, start, 1_000);
    assert_eq!(chain.advance_epoch_to_timestamp(start + 2_500), 2);
    assert_eq!(chain.epoch(), 4);
    assert_eq!(chain.epoch_start_timestamp_ms(), start + 2_000);
    assert_eq!(chain.epoch_duration_ms(), 1_000);
}

fn test_tx(coin_object_id: &str) -> SignedTransaction {
    SignedTransaction::new(Transaction::new_transfer_with_object_ref(
        "0x1".to_string(),
        ObjectRef::new(coin_object_id, 1, "0xtestdigest".to_string()),
        "0x2".to_string(),
        1,
    ))
}

#[test]
fn transaction_count_uses_monotonic_lifetime_counter() {
    let mut chain = Blockchain::new();
    let checkpoint = Checkpoint::new(
        1,
        vec![[1u8; 32]],
        vec![test_tx("0xaaaa"), test_tx("0xbbbb")],
        vec![2u8; 32],
        1,
        chain.latest_checkpoint().hash().invariant("checkpoint hash"),
    );
    chain.add_checkpoint_with_validation(checkpoint, false).invariant("test operation");
    chain.total_transaction_count = 99;

    assert_eq!(chain.get_transaction_count(), 99);
}

#[test]
fn transaction_count_survives_checkpoint_retention_and_index_rebuild() {
    let mut chain = Blockchain::new();
    for sequence in 1..=1_005 {
        let transactions = match sequence {
            1 => vec![test_tx("0xbbbb")],
            2 => vec![test_tx("0xcccc")],
            _ => Vec::new(),
        };
        let checkpoint = Checkpoint::new(
            sequence,
            vec![[sequence as u8; 32]],
            transactions,
            vec![sequence as u8; 32],
            sequence,
            chain.latest_checkpoint().hash().invariant("checkpoint hash"),
        );
        chain.add_checkpoint_with_validation(checkpoint, false).invariant("test operation");
    }

    assert_eq!(chain.dag_checkpoints.len(), 1_000);
    assert_eq!(chain.dag_checkpoints.front().unwrap().sequence, 0);
    assert_eq!(chain.retained_transaction_count(), 0);
    assert_eq!(chain.get_transaction_count(), 2);

    let encoded = serde_json::to_vec(&chain).invariant("serialize blockchain");
    let mut restarted: Blockchain =
        serde_json::from_slice(&encoded).invariant("deserialize blockchain");
    restarted.rebuild_tx_hash_index();

    assert_eq!(restarted.get_transaction_count(), 2);
}

#[test]
fn snapshot_missing_genesis_is_restored_without_growing_retention_window() {
    let mut chain = Blockchain::new();
    for sequence in 1..=1_000 {
        let checkpoint = Checkpoint::new(
            sequence,
            vec![[sequence as u8; 32]],
            Vec::new(),
            vec![sequence as u8; 32],
            sequence,
            chain.latest_checkpoint().hash().invariant("checkpoint hash"),
        );
        chain.add_checkpoint_with_validation(checkpoint, false).invariant("test operation");
    }

    chain.dag_checkpoints.pop_front();
    let checkpoint = Checkpoint::new(
        1_001,
        vec![[233u8; 32]],
        Vec::new(),
        vec![233u8; 32],
        1_001,
        chain.latest_checkpoint().hash().invariant("checkpoint hash"),
    );
    chain.add_checkpoint_with_validation(checkpoint, false).invariant("test operation");
    assert_eq!(chain.dag_checkpoints.len(), 1_000);
    assert_ne!(chain.dag_checkpoints.front().unwrap().sequence, 0);

    assert!(chain.ensure_genesis_retained());
    assert_eq!(chain.dag_checkpoints.len(), 1_000);
    assert_eq!(chain.dag_checkpoints.front().unwrap().sequence, 0);
    assert!(!chain.ensure_genesis_retained());
}

#[test]
fn checkpoint_validation_rejects_non_consecutive_sequence() {
    let mut chain = Blockchain::new();
    let checkpoint = Checkpoint::new(
        2,
        vec![[1u8; 32]],
        vec![test_tx("0xaaaa")],
        vec![2u8; 32],
        1,
        chain.latest_checkpoint().hash().invariant("checkpoint hash"),
    );

    let err = chain.add_checkpoint_with_validation(checkpoint, true).unwrap_err();

    assert!(err.to_string().contains("Invalid checkpoint sequence"), "unexpected error: {err}");
}

#[test]
fn checkpoint_validation_rejects_wrong_previous_hash() {
    let mut chain = Blockchain::new();
    let checkpoint = Checkpoint::new(
        1,
        vec![[1u8; 32]],
        vec![test_tx("0xaaaa")],
        vec![2u8; 32],
        1,
        vec![9u8; 32],
    );

    let err = chain.add_checkpoint_with_validation(checkpoint, true).unwrap_err();

    assert!(
        err.to_string().contains("Invalid previous checkpoint hash"),
        "unexpected error: {err}"
    );
}

#[test]
fn checkpoint_validation_rejects_duplicate_transactions_within_checkpoint() {
    let mut chain = Blockchain::new();
    let tx = test_tx("0xaaaa");
    let checkpoint = Checkpoint::new(
        1,
        vec![[1u8; 32]],
        vec![tx.clone(), tx],
        vec![2u8; 32],
        1,
        chain.latest_checkpoint().hash().invariant("checkpoint hash"),
    );

    let err = chain.add_checkpoint_with_validation(checkpoint, true).unwrap_err();

    assert!(
        err.to_string().contains("Duplicate transaction found within checkpoint"),
        "unexpected error: {err}"
    );
}

#[test]
fn checkpoint_validation_rejects_replayed_transaction_from_prior_checkpoint() {
    let mut chain = Blockchain::new();
    let tx = test_tx("0xaaaa");
    let checkpoint = Checkpoint::new(
        1,
        vec![[1u8; 32]],
        vec![tx.clone()],
        vec![2u8; 32],
        1,
        chain.latest_checkpoint().hash().invariant("checkpoint hash"),
    );
    chain.add_checkpoint_with_validation(checkpoint, true).invariant("test checkpoint must commit");

    let replay_checkpoint = Checkpoint::new(
        2,
        vec![[3u8; 32]],
        vec![tx],
        vec![4u8; 32],
        2,
        chain.latest_checkpoint().hash().invariant("checkpoint hash"),
    );

    let err = chain.add_checkpoint_with_validation(replay_checkpoint, true).unwrap_err();

    assert!(
        err.to_string().contains("Replay attack detected: Transaction already executed"),
        "unexpected error: {err}"
    );
}
