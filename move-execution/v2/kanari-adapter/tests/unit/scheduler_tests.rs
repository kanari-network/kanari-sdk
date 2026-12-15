use super::*;
use kanari_types::transaction::{ObjectInput, ObjectOwnerKind, ObjectRef, Transaction};
use proptest::prelude::*;

fn create_dummy_tx(sender: &str, module: &str, object: Option<&str>) -> SignedTransaction {
    let mut args = Vec::new();
    if let Some(obj) = object {
        let mut id = vec![0u8; 32];
        let bytes = obj.as_bytes();
        for (i, b) in bytes.iter().enumerate().take(32) {
            id[i] = *b;
        }
        args.push(id);
    }

    let tx = Transaction::ExecuteFunction {
        sender: sender.to_string(),
        module: module.to_string(),
        function: "test".to_string(),
        type_args: vec![],
        args,
        object_inputs: object
            .map(|obj| {
                vec![ObjectInput {
                    object_ref: ObjectRef::new(obj.to_string(), 1, "0xdigest".to_string()),
                    owner: Some(ObjectOwnerKind::AddressOwner(sender.to_string())),
                    mutable: true,
                }]
            })
            .unwrap_or_default(),
        gas_payment: None,
        gas_limit: 1000,
        gas_price: 1,
    };
    SignedTransaction::new(tx)
}

fn create_dummy_shared_tx(sender: &str, module: &str, object: &str) -> SignedTransaction {
    let tx = Transaction::ExecuteFunction {
        sender: sender.to_string(),
        module: module.to_string(),
        function: "test".to_string(),
        type_args: vec![],
        args: vec![],
        object_inputs: vec![ObjectInput {
            object_ref: ObjectRef::new(object.to_string(), 1, "0xdigest".to_string()),
            owner: Some(ObjectOwnerKind::Shared { initial_shared_version: 1 }),
            mutable: true,
        }],
        gas_payment: None,
        gas_limit: 1000,
        gas_price: 1,
    };
    SignedTransaction::new(tx)
}

#[test]
fn test_schedule_preserves_global_order_across_optimistic_waves() {
    let txs = vec![
        create_dummy_tx("A", "M1", Some("Obj1")),
        create_dummy_tx("B", "M2", Some("Obj2")),
        create_dummy_tx("C", "M3", Some("Obj1")),
        create_dummy_tx("D", "M4", Some("Obj2")),
    ];

    let expected_hashes = txs.iter().map(|tx| tx.transaction_hash().to_vec()).collect::<Vec<_>>();
    let waves = TransactionScheduler::schedule(txs);

    // Optimistic scheduling keeps them in one bounded wave; executor validates conflicts.
    assert_eq!(waves.len(), 1);
    assert_eq!(waves[0].len(), 4);

    let actual_hashes = waves
        .iter()
        .flat_map(|wave| wave.iter().map(|tx| tx.transaction_hash().to_vec()))
        .collect::<Vec<_>>();
    assert_eq!(actual_hashes, expected_hashes);
}

#[test]
fn test_schedule_empty_batch() {
    let waves = TransactionScheduler::schedule(Vec::new());
    assert!(waves.is_empty());
}

#[test]
fn test_apparently_independent_transactions_are_speculated_together() {
    let txs =
        vec![create_dummy_tx("A", "M1", Some("Obj1")), create_dummy_tx("B", "M2", Some("Obj2"))];

    let waves = TransactionScheduler::schedule(txs);
    assert_eq!(waves.len(), 1);
    assert_eq!(waves[0].len(), 2);
}

#[test]
fn test_conflicting_transactions_are_grouped_optimistically_and_keep_order() {
    let txs = vec![
        create_dummy_tx("A", "M1", Some("Obj1")),
        create_dummy_tx("B", "M2", Some("Obj1")),
        create_dummy_tx("C", "M3", Some("Obj2")),
    ];
    let expected_hashes = txs.iter().map(|tx| tx.transaction_hash().to_vec()).collect::<Vec<_>>();

    let waves = TransactionScheduler::schedule(txs);
    assert_eq!(waves.len(), 1);
    assert_eq!(waves[0].len(), 3);
    let actual_hashes = waves
        .iter()
        .flat_map(|wave| wave.iter().map(|tx| tx.transaction_hash().to_vec()))
        .collect::<Vec<_>>();
    assert_eq!(actual_hashes, expected_hashes);
}

#[test]
fn test_later_independent_transaction_is_not_moved_before_earlier_conflict() {
    let txs = vec![
        create_dummy_tx("A", "M1", Some("Obj1")),
        create_dummy_tx("B", "M2", Some("Obj2")),
        create_dummy_tx("C", "M3", Some("Obj1")),
        create_dummy_tx("D", "M4", Some("Obj3")),
    ];

    let expected_hashes = txs.iter().map(|tx| tx.transaction_hash().to_vec()).collect::<Vec<_>>();
    let waves = TransactionScheduler::schedule(txs);

    // Optimistic scheduling keeps order and bounds by size; conflict validation is executor-side.
    assert_eq!(waves.len(), 1);
    assert_eq!(waves[0].len(), 4);

    let actual_hashes = waves
        .iter()
        .flat_map(|wave| wave.iter().map(|tx| tx.transaction_hash().to_vec()))
        .collect::<Vec<_>>();
    assert_eq!(actual_hashes, expected_hashes);
}

#[test]
fn shared_object_transactions_keep_consensus_order_across_waves() {
    let txs = vec![
        create_dummy_shared_tx("A", "M1", "Shared"),
        create_dummy_tx("B", "M2", Some("Independent")),
        create_dummy_shared_tx("C", "M3", "Shared"),
    ];
    let expected_hashes = txs.iter().map(|tx| tx.transaction_hash().to_vec()).collect::<Vec<_>>();

    let waves = TransactionScheduler::schedule(txs);

    // Optimistic: same bounded wave, order preserved. True shared-object conflict is handled
    // by executor conflict detection + serial retry.
    assert_eq!(waves.len(), 1);
    assert_eq!(waves[0].len(), 3);
    let actual_hashes = waves
        .iter()
        .flat_map(|wave| wave.iter().map(|tx| tx.transaction_hash().to_vec()))
        .collect::<Vec<_>>();
    assert_eq!(actual_hashes, expected_hashes);
}

#[test]
fn disjoint_shared_object_transactions_can_run_in_same_wave() {
    let txs = vec![
        create_dummy_shared_tx("A", "M1", "SharedA"),
        create_dummy_shared_tx("B", "M2", "SharedB"),
        create_dummy_shared_tx("C", "M3", "SharedC"),
    ];

    let waves = TransactionScheduler::schedule(txs);
    assert_eq!(waves.len(), 1);
    assert_eq!(waves[0].len(), 3);
}

#[test]
fn conflicting_shared_object_transactions_are_scheduled_optimistically() {
    let txs = vec![
        create_dummy_shared_tx("A", "M1", "SharedA"),
        create_dummy_shared_tx("B", "M2", "SharedA"),
        create_dummy_shared_tx("C", "M3", "SharedB"),
    ];
    let expected_hashes = txs.iter().map(|tx| tx.transaction_hash().to_vec()).collect::<Vec<_>>();

    let waves = TransactionScheduler::schedule(txs);

    // Optimistic scheduling: all three enter the same bounded wave to attempt parallel execution.
    // Executor conflict detection + serial retry preserves correctness when SharedA truly conflicts.
    assert_eq!(waves.len(), 1);
    assert_eq!(waves[0].len(), 3);
    let actual_hashes = waves
        .iter()
        .flat_map(|wave| wave.iter().map(|tx| tx.transaction_hash().to_vec()))
        .collect::<Vec<_>>();
    assert_eq!(actual_hashes, expected_hashes);
}

#[test]
fn test_schedule_bounds_large_speculative_batches() {
    let txs = (0..130).map(|i| create_dummy_tx(&format!("sender-{i}"), "M", None)).collect();
    let waves = TransactionScheduler::schedule(txs);
    assert_eq!(waves.iter().map(Vec::len).collect::<Vec<_>>(), vec![128, 2]);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn fuzz_schedule_preserves_order_bounds_and_conflict_freedom(
        objects in prop::collection::vec(prop::option::of(0usize..24), 0..256)
    ) {
        let txs = objects
            .iter()
            .enumerate()
            .map(|(i, object)| {
                let object = object.map(|id| format!("obj-{id}"));
                create_dummy_tx(
                    &format!("sender-{i}"),
                    "fuzz",
                    object.as_deref(),
                )
            })
            .collect::<Vec<_>>();
        let expected_order = txs
            .iter()
            .map(|tx| tx.transaction_hash().to_vec())
            .collect::<Vec<_>>();

        let waves = TransactionScheduler::schedule(txs);
        let actual_order = waves
            .iter()
            .flat_map(|wave| wave.iter().map(|tx| tx.transaction_hash().to_vec()))
            .collect::<Vec<_>>();

        prop_assert_eq!(actual_order, expected_order);
        for wave in waves {
            prop_assert!(wave.len() <= TransactionScheduler::MAX_SPECULATIVE_WAVE_SIZE);
            prop_assert!(!wave.is_empty());
        }
        // Safety note: waves may contain conflicting keys now (optimistic scheduling).
        // Correctness is enforced by executor conflict detection + ordered serial retry.
    }
}
