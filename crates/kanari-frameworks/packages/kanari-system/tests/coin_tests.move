// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0
#[test_only]
module kanari_system::coin_tests {

    use std::option;
    use kanari_system::coin::{Self, Coin, TreasuryCap, CoinMetadata, DenyCapV2};
    use kanari_system::deny_list;
    use kanari_system::transfer;
    use kanari_system::tx_context;
    use std::string;
    use kanari_system::coin_tests_witness;
    use kanari_system::coin_tests_witness_v2;
    use kanari_system::coin_tests_witness_nopause;

    fun setup(
        ctx: &mut tx_context::TxContext
    ): (TreasuryCap<coin_tests_witness::COIN_TESTS_WITNESS>, CoinMetadata<coin_tests_witness::COIN_TESTS_WITNESS>) {
        coin::create_currency(
            coin_tests_witness::new(),
            6,
            b"TEST",
            b"Test Coin",
            b"coin tests",
            option::none(),
            ctx
        )
    }

    fun cleanup(
        cap: TreasuryCap<coin_tests_witness::COIN_TESTS_WITNESS>,
        meta: CoinMetadata<coin_tests_witness::COIN_TESTS_WITNESS>
    ) {
        transfer::public_freeze_object(cap);
        transfer::public_freeze_object(meta);
    }

    #[test]
    fun test_mint_burn_supply() {
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let c = coin::mint(&mut cap, 1000, &mut ctx);
        assert!(coin::total_supply(&cap) == 1000, 0);
        assert!(coin::value(&c) == 1000, 1);

        // Burn half: returns burned value, supply drops, object deleted.
        let half = coin::split(&mut c, 400, &mut ctx);
        let burned = coin::burn(&mut cap, half);
        assert!(burned == 400, 2);
        assert!(coin::total_supply(&cap) == 600, 3);
        assert!(coin::value(&c) == 600, 4);

        transfer::public_transfer(c, @0x1);
        cleanup(cap, meta);
    }

    #[test]
    fun test_split_join_roundtrip() {
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let a = coin::mint(&mut cap, 1000, &mut ctx);
        let b = coin::split(&mut a, 300, &mut ctx);
        assert!(coin::value(&a) == 700, 0);
        assert!(coin::value(&b) == 300, 1);
        // Join deletes `b`'s object and merges value.
        coin::join(&mut a, b);
        assert!(coin::value(&a) == 1000, 2);
        transfer::public_transfer(a, @0x1);
        cleanup(cap, meta);
    }

    #[test]
    fun test_zero_and_destroy_zero() {
        let ctx = tx_context::dummy();
        let z: Coin<coin_tests_witness::COIN_TESTS_WITNESS> = coin::zero(&mut ctx);
        assert!(coin::value(&z) == 0, 0);
        coin::destroy_zero(z);
        let (cap, meta) = setup(&mut ctx);
        cleanup(cap, meta);
    }

    #[test]
    #[expected_failure(location = kanari_system::coin, abort_code = 1)]
    fun test_destroy_zero_nonzero_fails() {
        // EInvalidArg in coin module.
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let c = coin::mint(&mut cap, 100, &mut ctx);
        coin::destroy_zero(c);
        cleanup(cap, meta);
    }

    #[test]
    fun test_into_from_balance() {
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let c = coin::mint(&mut cap, 250, &mut ctx);
        let bal = coin::into_balance(c);
        assert!(kanari_system::balance::value(&bal) == 250, 0);
        let c2 = coin::from_balance(bal, &mut ctx);
        assert!(coin::value(&c2) == 250, 1);
        transfer::public_transfer(c2, @0x1);
        cleanup(cap, meta);
    }

    #[test]
    fun test_divide_into_n_and_metadata() {
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let c = coin::mint(&mut cap, 1000, &mut ctx);
        let parts = coin::divide_into_n(&mut c, 4, &mut ctx);
        assert!(std::vector::length(&parts) == 3, 0);
        assert!(coin::value(&c) == 250, 1); // remainder stays
        let i = 0;
        while (i < 3) {
            let part = std::vector::pop_back(&mut parts);
            assert!(coin::value(&part) == 250, 2);
            transfer::public_transfer(part, @0x1);
            i = i + 1;
        };
        std::vector::destroy_empty(parts);
        transfer::public_transfer(c, @0x1);

        coin::update_name(&cap, &mut meta, string::utf8(b"Renamed"));
        coin::update_symbol(&cap, &mut meta, std::ascii::string(b"RNM"));
        coin::update_description(&cap, &mut meta, string::utf8(b"desc"));
        coin::update_icon_url(&cap, &mut meta, option::none());
        cleanup(cap, meta);
    }

    #[test]
    #[expected_failure(location = kanari_system::coin, abort_code = 3)]
    fun test_mint_zero_fails() {
        // EZERO_AMOUNT in coin module.
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let c = coin::mint(&mut cap, 0, &mut ctx);
        transfer::public_transfer(c, @0x1);
        cleanup(cap, meta);
    }

    // --- Decimals bound (THB incident: metadata decimals must be <= 9) ---
    #[test]
    #[expected_failure(location = kanari_system::coin, abort_code = 6)]
    fun test_create_currency_rejects_decimals_ten() {
        // EINVALID_DECIMALS in coin module.
        let ctx = tx_context::dummy();
        let (cap, meta) = coin::create_currency(
            coin_tests_witness::new(),
            10,
            b"T",
            b"T",
            b"",
            option::none(),
            &mut ctx
        );
        cleanup(cap, meta);
    }

    #[test]
    #[expected_failure(location = kanari_system::coin, abort_code = 6)]
    fun test_create_currency_rejects_decimals_255() {
        // Upper u8 bound must also abort, never persist as metadata.
        let ctx = tx_context::dummy();
        let (cap, meta) = coin::create_currency(
            coin_tests_witness::new(),
            255,
            b"T",
            b"T",
            b"",
            option::none(),
            &mut ctx
        );
        cleanup(cap, meta);
    }

    #[test]
    fun test_create_currency_accepts_decimals_nine() {
        // Boundary: 9 is legal (native KANARI itself uses 9).
        let ctx = tx_context::dummy();
        let (cap, meta) = coin::create_currency(
            coin_tests_witness::new(),
            9,
            b"T",
            b"T",
            b"",
            option::none(),
            &mut ctx
        );
        cleanup(cap, meta);
    }

    // --- Supply edges ---
    #[test]
    #[expected_failure]
    fun test_mint_past_u64_max_traps() {
        // Minting past u64::MAX cannot succeed: the `+` traps before any
        // state changes, so no assertion code applies (bare expected_failure).
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let full = coin::mint(&mut cap, 18446744073709551615, &mut ctx);
        let extra = coin::mint(&mut cap, 1, &mut ctx);
        transfer::public_transfer(full, @0x1);
        transfer::public_transfer(extra, @0x1);
        cleanup(cap, meta);
    }

    #[test]
    fun test_mint_burn_full_conservation() {
        // Mint then burn everything: supply returns to exactly zero.
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let c = coin::mint(&mut cap, 12345, &mut ctx);
        let burned = coin::burn(&mut cap, c);
        assert!(burned == 12345, 0);
        assert!(coin::total_supply(&cap) == 0, 1);
        cleanup(cap, meta);
    }

    #[test]
    #[expected_failure(location = kanari_system::coin, abort_code = 3)]
    fun test_burn_zero_fails() {
        // Burning an empty coin must abort, never touch supply.
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let z = coin::zero(&mut ctx);
        let burned = coin::burn(&mut cap, z);
        assert!(burned == 0, 0);
        cleanup(cap, meta);
    }

    #[test]
    #[expected_failure(location = kanari_system::coin, abort_code = 2)]
    fun test_split_more_than_balance_fails() {
        // ENotEnough in coin module.
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let c = coin::mint(&mut cap, 100, &mut ctx);
        let over = coin::split(&mut c, 101, &mut ctx);
        transfer::public_transfer(c, @0x1);
        transfer::public_transfer(over, @0x1);
        cleanup(cap, meta);
    }

    #[test]
    #[expected_failure(location = kanari_system::coin, abort_code = 3)]
    fun test_split_zero_fails() {
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let c = coin::mint(&mut cap, 100, &mut ctx);
        let part = coin::split(&mut c, 0, &mut ctx);
        transfer::public_transfer(c, @0x1);
        transfer::public_transfer(part, @0x1);
        cleanup(cap, meta);
    }

    // ================= Regulated currency v2 =================
    fun setup_v2(
        ctx: &mut tx_context::TxContext
    ): (TreasuryCap<coin_tests_witness_v2::COIN_TESTS_WITNESS_V2>, DenyCapV2<coin_tests_witness_v2::COIN_TESTS_WITNESS_V2>, CoinMetadata<coin_tests_witness_v2::COIN_TESTS_WITNESS_V2>) {
        coin::create_regulated_currency_v2(
            coin_tests_witness_v2::new(),
            6,
            b"coin_tests_witness_v2::COIN_TESTS_WITNESS_V2",
            b"Test Coin V2",
            b"coin v2 tests",
            option::none(),
            true,
            ctx
        )
    }

    fun cleanup_v2(
        cap: TreasuryCap<coin_tests_witness_v2::COIN_TESTS_WITNESS_V2>,
        deny_cap: DenyCapV2<coin_tests_witness_v2::COIN_TESTS_WITNESS_V2>,
        meta: CoinMetadata<coin_tests_witness_v2::COIN_TESTS_WITNESS_V2>
    ) {
        transfer::public_freeze_object(cap);
        transfer::public_freeze_object(deny_cap);
        transfer::public_freeze_object(meta);
    }

    #[test]
    fun test_regulated_v2_add_contains_remove() {
        let ctx = tx_context::dummy();
        let (cap, deny_cap, meta) = setup_v2(&mut ctx);
        let deny_list = deny_list::new_for_testing(&mut ctx);

        assert!(!coin::deny_list_v2_contains<coin_tests_witness_v2::COIN_TESTS_WITNESS_V2>(&deny_list, @0x100), 0);
        coin::deny_list_v2_add(&mut deny_list, &deny_cap, @0x100, &mut ctx);
        assert!(coin::deny_list_v2_contains<coin_tests_witness_v2::COIN_TESTS_WITNESS_V2>(&deny_list, @0x100), 1);
        assert!(!coin::deny_list_v2_contains<coin_tests_witness_v2::COIN_TESTS_WITNESS_V2>(&deny_list, @0x200), 2);
        coin::deny_list_v2_remove(&mut deny_list, &deny_cap, @0x100, &mut ctx);
        assert!(!coin::deny_list_v2_contains<coin_tests_witness_v2::COIN_TESTS_WITNESS_V2>(&deny_list, @0x100), 3);

        transfer::public_freeze_object(deny_list);
        cleanup_v2(cap, deny_cap, meta);
    }

    #[test]
    fun test_regulated_v2_pause_toggle_when_allowed() {
        let ctx = tx_context::dummy();
        let (cap, deny_cap, meta) = setup_v2(&mut ctx);
        let deny_list = deny_list::new_for_testing(&mut ctx);

        assert!(coin::deny_cap_v2_allows_global_pause(&deny_cap), 0);
        assert!(!coin::deny_list_v2_is_global_pause_enabled<coin_tests_witness_v2::COIN_TESTS_WITNESS_V2>(&deny_list), 1);
        coin::deny_list_v2_enable_global_pause(&mut deny_list, &deny_cap, &mut ctx);
        assert!(coin::deny_list_v2_is_global_pause_enabled<coin_tests_witness_v2::COIN_TESTS_WITNESS_V2>(&deny_list), 2);
        coin::deny_list_v2_disable_global_pause(&mut deny_list, &deny_cap, &mut ctx);
        assert!(!coin::deny_list_v2_is_global_pause_enabled<coin_tests_witness_v2::COIN_TESTS_WITNESS_V2>(&deny_list), 3);

        transfer::public_freeze_object(deny_list);
        cleanup_v2(cap, deny_cap, meta);
    }

    #[test]
    #[expected_failure(location = kanari_system::coin, abort_code = 8)]
    fun test_regulated_v2_pause_forbidden_aborts() {
        // EGlobalPauseNotAllowed: the cap opted out of the kill switch.
        let ctx = tx_context::dummy();
        let (cap, deny_cap, meta) = coin::create_regulated_currency_v2(
            coin_tests_witness_nopause::new(),
            6,
            b"NOPAUSE",
            b"No Pause Coin",
            b"coin v2 no-pause tests",
            option::none(),
            false,
            &mut ctx
        );
        let deny_list = deny_list::new_for_testing(&mut ctx);

        assert!(!coin::deny_cap_v2_allows_global_pause(&deny_cap), 0);
        coin::deny_list_v2_enable_global_pause(&mut deny_list, &deny_cap, &mut ctx);

        transfer::public_freeze_object(deny_list);
        transfer::public_freeze_object(cap);
        transfer::public_freeze_object(deny_cap);
        transfer::public_freeze_object(meta);
    }

}

#[test_only]
module kanari_system::coin_tests_witness {

    struct COIN_TESTS_WITNESS has drop {}

    /// Test-only witness constructor.
    public fun new(): COIN_TESTS_WITNESS {
        COIN_TESTS_WITNESS {}
    }

}

#[test_only]
module kanari_system::coin_tests_witness_v2 {

    struct COIN_TESTS_WITNESS_V2 has drop {}

    /// Test-only witness constructor.
    public fun new(): COIN_TESTS_WITNESS_V2 {
        COIN_TESTS_WITNESS_V2 {}
    }

}

#[test_only]
module kanari_system::coin_tests_witness_nopause {

    struct COIN_TESTS_WITNESS_NOPAUSE has drop {}

    /// Test-only witness constructor.
    public fun new(): COIN_TESTS_WITNESS_NOPAUSE {
        COIN_TESTS_WITNESS_NOPAUSE {}
    }

}
