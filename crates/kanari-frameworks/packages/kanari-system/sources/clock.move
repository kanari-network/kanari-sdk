// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

/// APIs for accessing time from move calls, via the `Clock`: a unique
/// system object that is created during genesis.
///
/// Custody model:
/// - The Clock is a **shared** object (see `create`), matching the runtime's
///   genesis singleton. Anyone can read it or pass it as an input.
/// - Writes go only through `consensus_commit_prologue`, which requires
///   `sender == @0x0` as defense in depth: the runtime routes validator
///   system transactions from `@0x0`.
module kanari_system::clock {

    use kanari_system::object::{Self, UID};
    use kanari_system::tx_context::{Self, TxContext};
    use kanari_system::transfer;

    /// Sender is not @0x0 the system address.
    const E_NOT_SYSTEM_ADDRESS: u64 = 0;

    /// Timestamp is not monotonic (not greater than or equal to current time)
    const E_TIMESTAMP_NOT_MONOTONIC: u64 = 1;

    /// Singleton shared object that exposes time to Move calls.
    struct Clock has key, store {
        id: UID,
        timestamp_ms: u64
    }

    /// The `clock`'s current timestamp as a running total of
    /// milliseconds since an arbitrary point in the past.
    public fun timestamp_ms(clock: &Clock): u64 {
        clock.timestamp_ms
    }

    /// Create and share the singleton Clock during genesis.
    /// Sharing makes it readable by everyone; only `consensus_commit_prologue`
    /// (sender `@0x0`) can mutate it.
    public fun create(ctx: &mut TxContext) {
        assert!(tx_context::sender(ctx) == @0x0, E_NOT_SYSTEM_ADDRESS);

        // Sui-style: the Clock is a shared object, not an address-owned one.
        // Move linearity guarantees this function cannot retain a copy.
        transfer::share_object(
            Clock {
                id: object::new(ctx),
                timestamp_ms: 0
            }
        );
    }

    /// System call: the validator calls this at every block boundary with the
    /// block timestamp. Only a transaction sent from `@0x0` may call it, and
    /// time must never move backwards.
    public fun consensus_commit_prologue(
        clock: &mut Clock,
        timestamp_ms: u64,
        ctx: &TxContext
    ) {
        // Requires that the call be made only through the System Validator.
        assert!(tx_context::sender(ctx) == @0x0, E_NOT_SYSTEM_ADDRESS);
        // Ensure that the new timestamp is greater than or equal to the current one
        // to maintain monotonicity of time on the blockchain
        assert!(timestamp_ms >= clock.timestamp_ms, E_TIMESTAMP_NOT_MONOTONIC);
        clock.timestamp_ms = timestamp_ms;
    }

    // =================================================================
    // Functions for Testing
    // =================================================================
    #[test_only]
    /// Create a `Clock` for testing (bypasses genesis gate).
    public fun create_for_testing(ctx: &mut TxContext): Clock {
        Clock {
            id: object::new(ctx),
            timestamp_ms: 0
        }
    }

    #[test_only]
    /// Advance clock time by `tick` for testing.
    public fun increment_for_testing(clock: &mut Clock, tick: u64) {
        clock.timestamp_ms = clock.timestamp_ms + tick;
    }

    #[test_only]
    /// Set clock timestamp for testing.
    public fun set_for_testing(clock: &mut Clock, timestamp_ms: u64) {
        assert!(timestamp_ms >= clock.timestamp_ms, 1);
        clock.timestamp_ms = timestamp_ms;
    }

    #[test_only]
    /// Destroy a `Clock` for testing.
    public fun destroy_for_testing(clock: Clock) {
        let Clock { id, timestamp_ms: _ } = clock;
        object::delete(id);
    }

}
