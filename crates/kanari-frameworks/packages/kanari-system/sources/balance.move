// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0
module kanari_system::balance {

    // Minting/destroying entry points are friend-gated to `coin` (or
    // witness-gated for `new_supply`): an ungated public mint would let any
    // package forge `Balance<T>` of any coin and wrap it via
    // `coin::from_balance`, bypassing `TreasuryCap`; an ungated public
    // destroy would let value leave the supply ledger without the paired
    // burn bookkeeping that `coin::burn`/`balance::burn` perform.
    friend kanari_system::coin;

    /// Error codes
    const ERR_INSUFFICIENT_BALANCE: u64 = 1;
    const ERR_OVERFLOW: u64 = 2;
    const ERR_ZERO_AMOUNT: u64 = 3;
    const ERR_INSUFFICIENT_SUPPLY: u64 = 4; // New: Distinguish supply vs balance errors
    const ERR_INVALID_WITNESS: u64 = 5;

    /// Balance resource - Stores the balance value (generic per token type)
    /// REMOVED `drop` ability to enforce explicit destruction via `destroy()`
    struct Balance<phantom T> has store {
        value: u64
    }

    /// Supply: mutable minting handle consumed to create balances
    /// REMOVED `drop` ability to prevent accidental loss of minting authority
    struct Supply<phantom T> has store {
        total: u64
    }

    /// Create a new zero-value Balance
    public fun zero<T>(): Balance<T> {
        Balance<T> {
            value: 0
        }
    }

    /// Create a new Balance with an initial value.
    /// Friend-only: arbitrary public minting would forge value. `coin::mint`
    /// is the production path (backed by `TreasuryCap`).
    public(friend) fun create<T>(value: u64): Balance<T> {
        Balance<T> {
            value
        }
    }

    /// Get the current balance value
    public fun value<T>(balance: &Balance<T>): u64 {
        balance.value
    }

    /// Friend-only for the same reason as `create`: only the `coin` module
    /// may conjure value. Value-conserving callers use `merge`.
    public(friend) fun increase<T>(balance: &mut Balance<T>, amount: u64) {
        assert!(amount > 0, ERR_ZERO_AMOUNT); // FIXED: Added zero check
        // Pre-check: `+` traps as an arithmetic error before the assert below runs.
        assert!(
            amount <= 18446744073709551615 - balance.value, ERR_OVERFLOW
        );
        let new_value = balance.value + amount;
        assert!(new_value >= balance.value, ERR_OVERFLOW);
        balance.value = new_value;
    }

    /// Friend-only: an unpaired public `decrease` would let callers shave
    /// value out of the ledger without the paired supply bookkeeping. The
    /// paired burn path is `burn` (below).
    public(friend) fun decrease<T>(balance: &mut Balance<T>, amount: u64) {
        assert!(amount > 0, ERR_ZERO_AMOUNT);
        assert!(balance.value >= amount, ERR_INSUFFICIENT_BALANCE);
        balance.value = balance.value - amount;
    }

    /// Transfer value from one Balance to another
    public fun transfer<T>(
        from: &mut Balance<T>,
        to: &mut Balance<T>,
        amount: u64
    ) {
        assert!(amount > 0, ERR_ZERO_AMOUNT);
        decrease<T>(from, amount);
        increase<T>(to, amount);
    }

    /// Check if the balance is sufficient for a given amount
    public fun has_sufficient<T>(balance: &Balance<T>, amount: u64): bool {
        balance.value >= amount
    }

    /// Destroy the Balance and return its value.
    /// Friend-only: a public destroy of a non-zero balance removes value
    /// with no paired supply decrement — supply accounting drifts. The
    /// paired production path is `burn` (below); frameworks' `coin::burn`
    /// pairs it with its own `TreasuryCap` total. Use `destroy_zero` for
    /// valueless balances.
    public(friend) fun destroy<T>(balance: Balance<T>): u64 {
        let Balance { value } = balance;
        value
    }

    /// Destroy a valueless `Balance<T>`. Public and safe: nothing leaves
    /// the ledger.
    public fun destroy_zero<T>(balance: Balance<T>) {
        assert!(value<T>(&balance) == 0, ERR_INSUFFICIENT_BALANCE);
        destroy<T>(balance);
    }

    /// The only public way to destroy a non-zero balance: the destroyed
    /// value is paired with a supply decrement on the `Supply<T>` handle,
    /// so the ledger stays conserved. The handle is the caller's burn
    /// authority — only whoever owns it may burn this coin type.
    public fun burn<T>(supply: &mut Supply<T>, balance: Balance<T>): u64 {
        let value = destroy<T>(balance);
        if (value > 0) {
            decrease_supply<T>(supply, value);
        };
        value
    }

    /// Create a new (empty) supply handle. Requires a `witness: T`: only the
    /// module defining `T` can construct one (structs pack module-locally),
    /// so a supply for a foreign coin type cannot be forged. The witness
    /// type is additionally claimed once chain-wide (same registry as
    /// `coin::create_currency`): one canonical supply per coin type, so
    /// per-pool LP patterns should track shares with plain counters (see
    /// the `uniswap_amm` test package) instead of one `Supply` per pool.
    public fun new_supply<T: drop>(witness: T): Supply<T> {
        // One-time-witness convention (same rule as `package::new`): only a
        // module's canonical OTW may create supply authority for its type.
        assert!(kanari_system::types::is_one_time_witness<T>(&witness), ERR_INVALID_WITNESS);
        kanari_system::types::claim_witness(&witness);
        let _ = witness;
        Supply<T> {
            total: 0
        }
    }

    /// Increase supply: add `amount` to `s` and return a `Balance` for the newly minted amount.
    public fun increase_supply<T>(s: &mut Supply<T>, amount: u64): Balance<T> {
        assert!(amount > 0, ERR_ZERO_AMOUNT);
        // Pre-check: `+` traps as an arithmetic error before the assert below runs.
        assert!(
            amount <= 18446744073709551615 - s.total, ERR_OVERFLOW
        );
        let new_total = s.total + amount;
        assert!(new_total >= s.total, ERR_OVERFLOW);
        s.total = new_total;
        create<T>(amount)
    }

    // REMOVED: destroy_supply<T>(s: Supply<T>)
    // Reason: Dangerous function allowing destruction of Supply cap with non-zero total.
    // Supply destruction should only happen at module initialization cleanup (if ever)
    // and must be handled explicitly, not via a public helper.

    // Test-only supply cleanup: unpacks the handle explicitly.
    #[test_only]
    /// Canonical one-time witness for this module (`BALANCE` in `balance`),
    /// accepted by `new_supply`.
    struct BALANCE has drop {}

    #[test_only]
    /// Destroy supply for testing (burns remaining supply).
    public fun destroy_supply_for_testing<T>(s: Supply<T>) {
        let Supply { total: _ } = s;
    }

    #[test_only]
    /// Test-only unpaired destroy: a friend-gated `destroy` cannot be
    /// called from other modules' `#[test_only]` blocks even under test
    /// compilation, so tests get a self-describing faucet for the same
    /// escape hatch.
    public fun destroy_for_testing<T>(balance: Balance<T>): u64 {
        destroy<T>(balance)
    }

    /// Decrease supply by `amount`. Useful for burning coins.
    /// Made internal logic tighter. Consider making this `public(friend)`
    /// if only `coin` module should call it.
    public fun decrease_supply<T>(s: &mut Supply<T>, amount: u64) {
        assert!(amount > 0, ERR_ZERO_AMOUNT);
        assert!(s.total >= amount, ERR_INSUFFICIENT_SUPPLY); // FIXED: Specific error code
        s.total = s.total - amount;
    }

    /// Read the current total supply value from a supply handle.
    public fun supply_total<T>(s: &Supply<T>): u64 {
        s.total
    }

    /// Merge two Balances together
    public fun merge<T>(dst: &mut Balance<T>, src: Balance<T>) {
        let value = destroy<T>(src);
        // Zero-amount merge is a no-op: `increase` rejects 0, but joining
        // empty coins (e.g. `coin::join` of zero coins) must stay legal.
        if (value > 0) {
            increase<T>(dst, value);
        };
    }

    /// Split the Balance into two
    public fun split<T>(balance: &mut Balance<T>, amount: u64): Balance<T> {
        decrease<T>(balance, amount);
        create<T>(amount)
    }

    // ==========================================
    // Tests
    // ==========================================
    #[test]
    fun test_balance_operations() {
        let balance = create<u8>(1000); // no `mut` needed on the binding
        assert!(value(&balance) == 1000, 0);

        increase<u8>(&mut balance, 500); // `&mut` borrows work as usual
        assert!(value(&balance) == 1500, 1);

        decrease<u8>(&mut balance, 300);
        assert!(value(&balance) == 1200, 2);

        let final_value = destroy<u8>(balance);
        assert!(final_value == 1200, 3);
    }

    #[test]
    fun test_transfer() {
        let balance1 = create<u8>(1000);
        let balance2 = create<u8>(500);

        transfer<u8>(&mut balance1, &mut balance2, 300);

        assert!(value(&balance1) == 700, 0);
        assert!(value(&balance2) == 800, 1);

        destroy<u8>(balance1);
        destroy<u8>(balance2);
    }

    #[test]
    #[expected_failure(abort_code = ERR_ZERO_AMOUNT)]
    fun test_zero_amount_increase() {
        let balance = create<u8>(100);
        increase<u8>(&mut balance, 0);
        destroy<u8>(balance);
    }

    #[test]
    fun test_supply_operations() {
        let s = new_supply<BALANCE>(BALANCE {});
        // Always take ownership of the minted `Balance`: it has no `drop` ability
        let b1 = increase_supply<BALANCE>(&mut s, 1000);
        assert!(supply_total(&s) == 1000, 0);

        let b2 = increase_supply<BALANCE>(&mut s, 500);
        assert!(value(&b2) == 500, 1);
        assert!(supply_total(&s) == 1500, 2);

        decrease_supply<BALANCE>(&mut s, 800);
        assert!(supply_total(&s) == 700, 3);

        destroy<BALANCE>(b1); // destroy it properly
        destroy<BALANCE>(b2);
        destroy_supply_for_testing(s);
    }

    #[test]
    #[expected_failure(abort_code = ERR_OVERFLOW)]
    fun test_supply_overflow() {
        let s = new_supply<BALANCE>(BALANCE {});
        // use the max `u64` value instead of `u64::MAX`
        let b1 = increase_supply<BALANCE>(&mut s, 18446744073709551615);
        let b2 = increase_supply<BALANCE>(&mut s, 1);
        destroy<BALANCE>(b1);
        destroy<BALANCE>(b2);
        // Unreachable at runtime (aborts above), but satisfies the borrow checker.
        destroy_supply_for_testing(s);
    }

    #[test]
    #[expected_failure(abort_code = ERR_INVALID_WITNESS)]
    fun test_new_supply_rejects_non_one_time_witness() {
        // A plain `drop` value is not a one-time witness: it must not create
        // supply authority for a type.
        let s = new_supply<u8>(0);
        destroy_supply_for_testing(s);
    }

}
