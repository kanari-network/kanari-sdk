// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

/// Stored epoch state: the singleton system object mirroring the chain's
/// stored epoch (like Sui's system state epoch fields). The engine
/// advances it at checkpoint commit when the checkpoint timestamp
/// crosses a scheduled epoch boundary; contracts read it directly,
/// exactly like the system `Clock`.
///
/// Custody model mirrors `clock`:
/// - The EpochState is owned by the system address `@0x0`.
/// - Reads are public, but transactions must pass it as an object input.
/// - Writes go only through `consensus_commit_prologue`, which requires
///   `sender == @0x0` as defense in depth.
module kanari_system::epoch_state {

    use kanari_system::object::{Self, UID};
    use kanari_system::tx_context::{Self, TxContext};
    use kanari_system::transfer;

    /// Sender is not @0x0 the system address.
    const E_NOT_SYSTEM_ADDRESS: u64 = 0;

    /// Epoch must never move backwards.
    const E_EPOCH_NOT_MONOTONIC: u64 = 1;

    /// Singleton shared object exposing the stored epoch state.
    struct EpochState has key, store {
        id: UID,
        epoch: u64,
        epoch_start_timestamp_ms: u64,
        epoch_duration_ms: u64
    }

    /// Current epoch number.
    public fun epoch(state: &EpochState): u64 {
        state.epoch
    }

    /// Start timestamp (ms) of the current epoch.
    public fun epoch_start_timestamp_ms(state: &EpochState): u64 {
        state.epoch_start_timestamp_ms
    }

    /// Length of one epoch in milliseconds (protocol parameter snapshot).
    public fun epoch_duration_ms(state: &EpochState): u64 {
        state.epoch_duration_ms
    }

    /// Create the system-owned singleton EpochState. The runtime creates
    /// it lazily at the first checkpoint prologue (never at genesis, so
    /// genesis state roots are unchanged); this entry exists for parity
    /// with `clock::create` and test harnesses.
    public fun create(ctx: &mut TxContext) {
        assert!(tx_context::sender(ctx) == @0x0, E_NOT_SYSTEM_ADDRESS);

        let state = EpochState {
            id: object::new(ctx),
            epoch: 0,
            epoch_start_timestamp_ms: tx_context::epoch_timestamp_ms(ctx),
            epoch_duration_ms: 86_400_000
        };

        transfer::public_transfer(state, @0x0);
    }

    /// System call: the validator advances the stored epoch at checkpoint
    /// commit. Only a transaction sent from `@0x0` may call it, and the
    /// epoch must never move backwards.
    public fun consensus_commit_prologue(
        state: &mut EpochState,
        epoch: u64,
        epoch_start_timestamp_ms: u64,
        epoch_duration_ms: u64,
        ctx: &TxContext
    ) {
        assert!(tx_context::sender(ctx) == @0x0, E_NOT_SYSTEM_ADDRESS);
        assert!(epoch >= state.epoch, E_EPOCH_NOT_MONOTONIC);
        state.epoch = epoch;
        state.epoch_start_timestamp_ms = epoch_start_timestamp_ms;
        state.epoch_duration_ms = epoch_duration_ms;
    }

    // =================================================================
    // Functions for Testing
    // =================================================================
    #[test_only]
    /// Create an `EpochState` for testing (bypasses genesis gate).
    public fun create_for_testing(ctx: &mut TxContext): EpochState {
        EpochState {
            id: object::new(ctx),
            epoch: 0,
            epoch_start_timestamp_ms: 0,
            epoch_duration_ms: 86_400_000
        }
    }

    #[test_only]
    /// Set epoch fields for testing.
    public fun set_for_testing(
        state: &mut EpochState,
        epoch: u64,
        epoch_start_timestamp_ms: u64,
        epoch_duration_ms: u64
    ) {
        state.epoch = epoch;
        state.epoch_start_timestamp_ms = epoch_start_timestamp_ms;
        state.epoch_duration_ms = epoch_duration_ms;
    }

    #[test_only]
    /// Destroy an `EpochState` for testing.
    public fun destroy_for_testing(state: EpochState) {
        let EpochState { id, epoch: _, epoch_start_timestamp_ms: _, epoch_duration_ms: _ } = state;
        object::delete(id);
    }

}
