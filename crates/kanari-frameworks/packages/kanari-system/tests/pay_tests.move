// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0
#[test_only]
module kanari_system::pay_tests {

    use std::vector;
    use kanari_system::coin::Coin;
    use kanari_system::coin::{Self, TreasuryCap, CoinMetadata};
    use kanari_system::pay;
    use kanari_system::pay_tests_witness;
    use kanari_system::transfer;
    use kanari_system::tx_context;
    use kanari_system::kanari::KANARI;


    fun setup(
        ctx: &mut tx_context::TxContext
    ): (TreasuryCap<pay_tests_witness::PAY_TESTS_WITNESS>, CoinMetadata<pay_tests_witness::PAY_TESTS_WITNESS>) {
        coin::create_currency(
            pay_tests_witness::new(),
            6,
            b"TEST",
            b"Test Coin",
            b"pay tests",
            std::option::none(),
            ctx
        )
    }

    fun cleanup(
        cap: TreasuryCap<pay_tests_witness::PAY_TESTS_WITNESS>,
        meta: CoinMetadata<pay_tests_witness::PAY_TESTS_WITNESS>
    ) {
        transfer::public_freeze_object(cap);
        transfer::public_freeze_object(meta);
    }

    #[test]
    fun test_split_and_transfer() {
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let coin_val = coin::mint(&mut cap, 1000, &mut ctx);
        let c = &mut coin_val;
        pay::split_and_transfer(c, 300, @0xA, &mut ctx);
        assert!(coin::value(c) == 700, 0);
        transfer::public_transfer(coin_val, @0x1);
        cleanup(cap, meta);
    }

    #[test]
    fun test_split_vec() {
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let coin_val = coin::mint(&mut cap, 1000, &mut ctx);
        let c = &mut coin_val;
        let amounts = std::vector::empty<u64>();
        std::vector::push_back(&mut amounts, 100);
        std::vector::push_back(&mut amounts, 200);
        pay::split_vec(c, amounts, &mut ctx);
        // 100 + 200 left the coin, remainder stays.
        assert!(coin::value(c) == 700, 0);
        transfer::public_transfer(coin_val, @0x1);
        cleanup(cap, meta);
    }

    #[test]
    fun test_join_vec_and_transfer() {
        let ctx = tx_context::dummy(); // create a Context for testing

        let coin1 = coin::zero<KANARI>(&mut ctx);
        let coin2 = coin::zero<KANARI>(&mut ctx);

        // specify the type explicitly
        let v: vector<Coin<KANARI>> = vector::empty();
        vector::push_back(&mut v, coin1);
        vector::push_back(&mut v, coin2);

        // pass all 3 arguments (`ctx` is `&mut TxContext`)
        pay::join_vec_and_transfer(v, @0xB, &mut ctx);
    }

    #[test]
    fun test_join_vec_and_pay() {
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let supply_before = coin::total_supply(&cap);

        let coins = vector::empty<Coin<pay_tests_witness::PAY_TESTS_WITNESS>>();
        vector::push_back(&mut coins, coin::mint(&mut cap, 600, &mut ctx));
        vector::push_back(&mut coins, coin::mint(&mut cap, 400, &mut ctx));
        let supply_after_mint = coin::total_supply(&cap);
        assert!(supply_after_mint == supply_before + 1000, 0);

        // Joins both coins, splits exactly 300 into the payment coin, saves the
        // primary once, and transfers the payment to a different receiver.
        pay::join_vec_and_pay(coins, 300, @0xB, &mut ctx);

        // Consolidation/payment must not mint or burn supply.
        assert!(coin::total_supply(&cap) == supply_after_mint, 0);
        cleanup(cap, meta);
    }

    #[test]
    fun test_divide_and_keep() {
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let coin_val = coin::mint(&mut cap, 1000, &mut ctx);
        let c = &mut coin_val;
        pay::divide_and_keep(c, 4, &mut ctx);
        // 3 x 250 left; 250 remainder stays (transferred to sender).
        assert!(coin::value(c) == 250, 0);
        transfer::public_transfer(coin_val, @0x1);
        cleanup(cap, meta);
    }

    #[test]
    #[expected_failure(location = kanari_system::coin, abort_code = 7)]
    fun test_divide_into_n_over_cap_fails() {
        // ETOO_MANY_PARTS in coin module.
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let coin_val = coin::mint(&mut cap, 2000, &mut ctx);
        let c = &mut coin_val;
        let parts = coin::divide_into_n(c, 1025, &mut ctx);
        let i = 0;
        while (i < std::vector::length(&parts)) {
            transfer::public_transfer(std::vector::pop_back(&mut parts), @0x1);
            i = i + 1;
        };
        std::vector::destroy_empty(parts);
        transfer::public_transfer(coin_val, @0x1);
        cleanup(cap, meta);
    }

    // =================================================================
    // Self-transfer and self-join hardening
    // =================================================================

    // Sending to the transaction sender is rejected (pay's ESELF_PAY = 3) — use
    // `pay::keep`/`split` to keep the coin instead.
    #[test]
    #[expected_failure(location = kanari_system::pay, abort_code = 3)]
    fun test_split_and_transfer_self_rejected() {
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let coin_val = coin::mint(&mut cap, 1000, &mut ctx);
        let sender = tx_context::sender(&ctx);
        pay::split_and_transfer(&mut coin_val, 300, sender, &mut ctx);
        transfer::public_transfer(coin_val, @0x1);
        cleanup(cap, meta);
    }

    // The regulated path inherits the self-pay rejection before the deny check.
    #[test]
    #[expected_failure(location = kanari_system::pay, abort_code = 3)]
    fun test_split_and_transfer_checked_self_rejected() {
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let coin_val = coin::mint(&mut cap, 1000, &mut ctx);
        let sender = tx_context::sender(&ctx);
        let denylist = kanari_system::deny_list::new_for_testing(&mut ctx);
        pay::split_and_transfer_checked(&mut coin_val, 300, sender, &denylist, &mut ctx);
        transfer::public_transfer(coin_val, @0x100);
        cleanup(cap, meta);
        transfer::public_freeze_object(denylist);
    }

    // Splitting then re-joining the same coin is deliberately allowed: it is a
    // balance-neutral no-op used by aggregators. A literal self-join of one
    // object into itself is structurally impossible — Move cannot hold both
    // `&mut Coin` and by-value `Coin` for the same global object.
    #[test]
    fun test_rejoin_split_coin_still_allowed() {
        let ctx = tx_context::dummy();
        let (cap, meta) = setup(&mut ctx);
        let coin_val = coin::mint(&mut cap, 1000, &mut ctx);
        let part = coin::split(&mut coin_val, 300, &mut ctx);
        assert!(coin::value(&coin_val) == 700, 0);
        coin::join(&mut coin_val, part);
        assert!(coin::value(&coin_val) == 1000, 1);
        transfer::public_transfer(coin_val, @0x1);
        cleanup(cap, meta);
    }

}

#[test_only]
module kanari_system::pay_tests_witness {

    struct PAY_TESTS_WITNESS has drop {}

    /// Test-only witness constructor.
    public fun new(): PAY_TESTS_WITNESS {
        PAY_TESTS_WITNESS {}
    }

}
