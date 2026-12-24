// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

/// USD stablecoin for the Kanari network (`0x2::usd::USD`).
///
/// - 6 decimals (USDC-style); the smallest unit is 10^-6 USD.
/// - Whitelisted for gas settlement (see `kanari_system::gas_market` and the
///   `GasPriceTable` client default of $1.00).
/// - Mint authority is the owned `TreasuryCap<USD>`, held by the genesis
///   dev wallet (same pattern as `kanari::init`): only the cap owner's own
///   transactions can mint or burn, so issuance is issuer-gated, never
///   permissionless.
module kanari_system::usd {

    use std::option;
    use kanari_system::coin;
    use kanari_system::coin::{Coin, TreasuryCap};
    use kanari_system::tx_context::{Self, TxContext};
    use kanari_system::transfer;
    use kanari_system::url;

    /// Base units per whole USD (6 decimals).
    const UNITS_PER_USD: u64 = 1_000_000;

    /// Name of the coin
    struct USD has drop {}

    #[allow(unused_function)]
    // Register the `USD` coin and hand the mint authority to the genesis
    // sender, mirroring `kanari::init`. Runs once at genesis (see
    // `usd::init` dispatch in genesis); the Rust genesis driver retargets
    // the cap to the deployment's genesis dev wallet before committing, so
    // no wallet address is baked into this bytecode.
    fun init(witness: USD, ctx: &mut TxContext) {
        let (treasury, metadata) = coin::create_currency(
            witness,
            6,
            b"USD",
            b"Kanari USD Stablecoin",
            b"Issuer-minted USD: only the TreasuryCap owner (genesis dev wallet) can mint via usd::mint",
            option::some(
                url::new_unsafe_from_bytes(
                    b"https://avatars.githubusercontent.com/u/127471673?s=200&v=4"
                )
            ),
            ctx
        );
        transfer::public_freeze_object(metadata);

        // Owned by the genesis sender placeholder (`0x2` during genesis
        // init); Rust genesis retargets it to the dev wallet (issuer/admin)
        // so minting authority lives with a real account that holds a
        // private key, exactly like `TreasuryCap<KANARI>`.
        let dev_address: address = tx_context::sender(ctx);
        transfer::public_transfer(treasury, dev_address);
    }

    /// Mint new USD to `recipient`. Requires the owner's `TreasuryCap<USD>`.
    public entry fun mint(
        cap: &mut TreasuryCap<USD>,
        amount: u64,
        recipient: address,
        ctx: &mut TxContext
    ) {
        let minted = coin::mint(cap, amount, ctx);
        transfer::public_transfer(minted, recipient);
    }

    /// Transfer a specific `amount` of USD from a mutable Coin held by the caller.
    public entry fun transfer_amount(
        c: &mut coin::Coin<USD>,
        amount: u64,
        recipient: address,
        ctx: &mut TxContext
    ) {
        let sender = tx_context::sender(ctx);
        if (sender == recipient) {
            return
        };
        let split_coin = coin::split(c, amount, ctx);
        transfer::public_transfer(split_coin, recipient);
    }

    /// Burn a specific `amount` of USD from a mutable Coin held by the caller.
    public entry fun burn_amount(
        cap: &mut TreasuryCap<USD>,
        c: &mut Coin<USD>,
        amount: u64,
        ctx: &mut TxContext
    ) {
        let to_burn = coin::split(c, amount, ctx);
        let _burned = coin::burn(cap, to_burn);
    }

    /// Returns the number of units per USD.
    public fun units_per_usd(): u64 {
        UNITS_PER_USD
    }

    #[test_only]
    /// Mint `amount` USD (6-decimal base units) for a test in another package.
    ///
    /// The real `USD` witness is module-private — that is what makes USD's
    /// currency identity unforgeable — so a package outside this one cannot call
    /// `create_currency` itself. This is the same `#[test_only]` escape hatch
    /// `package.move` and `kanari_pet` use, and it disappears from the release
    /// build entirely.
    public fun mint_for_test(amount: u64, ctx: &mut TxContext): Coin<USD> {
        let (treasury, metadata) = coin::create_currency(
            USD {},
            6,
            b"USD",
            b"Kanari USD Stablecoin",
            b"minted for tests",
            option::none(),
            ctx
        );
        let minted = coin::mint<USD>(&mut treasury, amount, ctx);
        transfer::public_freeze_object(treasury);
        transfer::public_freeze_object(metadata);
        minted
    }

}
