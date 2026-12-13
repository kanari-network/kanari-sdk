// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

/// On-chain zkLogin authenticator state: the canonical registry of
/// Groth16 ceremony verifying-key fingerprints (mirrors the role of
/// Sui's authenticator state).
///
/// The single shared `AuthenticatorState` object is created at genesis
/// with `admin` = the governance/DAO address (genesis retargets it from
/// the framework placeholder) and an empty pin list. Only `admin` may
/// rotate pins (`add_vk_pin` / `remove_vk_pin`); nodes read the pin list
/// from this object at startup and enforce it at zkLogin admission, so
/// rotation is a governance transaction, not a node restart config edit.
/// An empty list means proof-mode bundles are rejected fail-closed.
module kanari_system::authenticator_state {

    use std::vector;
    use kanari_system::tx_context::{Self, TxContext};
    use kanari_system::object::{Self, UID};
    use kanari_system::transfer;

    const E_NOT_ADMIN: u64 = 1;
    const E_DUPLICATE_PIN: u64 = 2;
    const E_PIN_NOT_FOUND: u64 = 3;
    const E_INVALID_PIN: u64 = 4;
    const PIN_LENGTH: u64 = 32;

    /// Canonical zkLogin authenticator state (shared object).
    struct AuthenticatorState has key, store {
        id: UID,
        admin: address,
        vk_pins: vector<vector<u8>>
    }
    
    #[allow(unused_function)]
    fun init(ctx: &mut TxContext) {
        let state = AuthenticatorState {
            id: object::new(ctx),
            admin: tx_context::sender(ctx),
            vk_pins: vector[]
        };
        transfer::share_object(state);
    }

    /// Admin address that may rotate pins.
    public fun admin(state: &AuthenticatorState): address {
        state.admin
    }

    /// All currently pinned VK fingerprints (rotation allow-list).
    public fun vk_pins(state: &AuthenticatorState): &vector<vector<u8>> {
        &state.vk_pins
    }

    /// Number of pinned fingerprints.
    public fun vk_pin_count(state: &AuthenticatorState): u64 {
        vector::length(&state.vk_pins)
    }

    /// True iff `pin` is in the rotation allow-list.
    public fun contains_pin(state: &AuthenticatorState, pin: &vector<u8>): bool {
        let i = 0;
        while (i < vector::length(&state.vk_pins)) {
            if (vector::borrow(&state.vk_pins, i) == pin) return true;
            i = i + 1;
        };
        false
    }

    /// Pin a ceremony VK fingerprint (admin only).
    public fun add_vk_pin(
        state: &mut AuthenticatorState,
        pin: vector<u8>,
        ctx: &TxContext
    ) {
        assert!(tx_context::sender(ctx) == state.admin, E_NOT_ADMIN);
        assert!(vector::length(&pin) == PIN_LENGTH, E_INVALID_PIN);
        assert!(!contains_pin(state, &pin), E_DUPLICATE_PIN);
        vector::push_back(&mut state.vk_pins, pin);
    }

    /// Remove a previously pinned VK fingerprint (admin only).
    public fun remove_vk_pin(
        state: &mut AuthenticatorState,
        pin: &vector<u8>,
        ctx: &TxContext
    ) {
        assert!(tx_context::sender(ctx) == state.admin, E_NOT_ADMIN);
        let i = 0;
        let n = vector::length(&state.vk_pins);
        while (i < n) {
            if (vector::borrow(&state.vk_pins, i) == pin) {
                vector::swap_remove(&mut state.vk_pins, i);
                return
            };
            i = i + 1;
        };
        abort E_PIN_NOT_FOUND
    }

    #[test]
    fun test_add_remove_pin_by_admin() {
        let ctx = tx_context::dummy();
        let admin = tx_context::sender(&ctx);
        let pin = x"abababababababababababababababababababababababababababababababab";
        let state = AuthenticatorState {
            id: object::new(&mut ctx),
            admin,
            vk_pins: vector[]
        };
        assert!(vk_pin_count(&state) == 0, 0);
        add_vk_pin(&mut state, pin, &ctx);
        assert!(vk_pin_count(&state) == 1, 1);
        assert!(contains_pin(&state, &pin), 2);
        remove_vk_pin(&mut state, &pin, &ctx);
        assert!(vk_pin_count(&state) == 0, 3);
        transfer::share_object(state);
    }

    #[test]
    #[expected_failure(abort_code = E_NOT_ADMIN)]
    fun test_add_pin_rejects_non_admin() {
        let ctx = tx_context::dummy();
        let state = AuthenticatorState {
            id: object::new(&mut ctx),
            admin: @0xdead,
            vk_pins: vector[]
        };
        add_vk_pin(
            &mut state,
            x"abababababababababababababababababababababababababababababababab",
            &ctx
        );
        transfer::share_object(state);
    }

    #[test]
    #[expected_failure(abort_code = E_INVALID_PIN)]
    fun test_add_pin_rejects_wrong_length() {
        let ctx = tx_context::dummy();
        let admin = tx_context::sender(&ctx);
        let state = AuthenticatorState {
            id: object::new(&mut ctx),
            admin,
            vk_pins: vector[]
        };
        add_vk_pin(&mut state, x"abcd", &ctx);
        transfer::share_object(state);
    }

}
