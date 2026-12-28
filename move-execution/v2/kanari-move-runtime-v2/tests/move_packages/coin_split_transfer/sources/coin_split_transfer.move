module tester::coin_split_transfer {

    use kanari_system::balance::{Self, Supply};
    use kanari_system::coin::{Self, Coin};
    use kanari_system::object::{Self, UID};
    use std::option;
    use kanari_system::transfer;
    use kanari_system::tx_context::{Self, TxContext};
    use kanari_system::url;

    /// Test-only marker asset; this package exists solely for runtime tests
    /// and is never deployed.
    struct COIN_SPLIT_TRANSFER has drop {}

    /// Faucet holding the mint authority for `COIN_SPLIT_TRANSFER`. Production-shaped:
    /// the `Supply` handle is created witness-gated by `balance::new_supply`,
    /// so no value is ever conjured without a registered supply source.
    struct Faucet has key, store {
        id: UID,
        supply: Supply<COIN_SPLIT_TRANSFER>
    }

    struct SharedFixture has key, store {
        id: UID,
        value: u64
    }

    /// Bootstrap the faucet: transfers it to the transaction sender.
    public entry fun create_faucet(ctx: &mut TxContext) {
        let faucet = Faucet {
            id: object::new(ctx),
            supply: balance::new_supply(COIN_SPLIT_TRANSFER {})
        };
        transfer::public_transfer(faucet, tx_context::sender(ctx));
    }

    /// Faucet: mint `amount` of `COIN_SPLIT_TRANSFER` to the transaction sender. Value is
    /// backed by the faucet's owned supply handle.
    public entry fun mint(faucet: &mut Faucet, amount: u64, ctx: &mut TxContext) {
        let balance = balance::increase_supply(&mut faucet.supply, amount);
        let coin = coin::from_balance(balance, ctx);
        transfer::public_transfer(coin, tx_context::sender(ctx));
    }

    /// Mirrors `kanari_system::pay::split_and_transfer`: split `amount` off
    /// `coin` and send the split part to `recipient`; the remainder stays.
    public entry fun split_and_transfer(
        coin: &mut Coin<COIN_SPLIT_TRANSFER>,
        amount: u64,
        recipient: address,
        ctx: &mut TxContext
    ) {
        let part = coin::split(coin, amount, ctx);
        transfer::public_transfer(part, recipient);
    }

    public entry fun join(
        primary: &mut Coin<COIN_SPLIT_TRANSFER>,
        other: Coin<COIN_SPLIT_TRANSFER>
    ) {
        coin::join(primary, other);
    }

    public entry fun create_treasury(ctx: &mut TxContext) {
        let (cap, metadata) = coin::create_currency(
            COIN_SPLIT_TRANSFER {},
            0,
            b"MOCK",
            b"Mock coin",
            b"",
            option::none<url::Url>(),
            ctx
        );
        transfer::public_freeze_object(metadata);
        transfer::public_transfer(cap, tx_context::sender(ctx));
    }

    public entry fun create_shared_fixture(ctx: &mut TxContext) {
        transfer::share_object(
            SharedFixture {
                id: object::new(ctx),
                value: 7
            }
        );
    }

    public entry fun treasury_mint(
        cap: &mut coin::TreasuryCap<COIN_SPLIT_TRANSFER>,
        amount: u64,
        ctx: &mut TxContext
    ) {
        let minted = coin::mint(cap, amount, ctx);
        transfer::public_transfer(minted, tx_context::sender(ctx));
    }

    public entry fun treasury_burn(
        cap: &mut coin::TreasuryCap<COIN_SPLIT_TRANSFER>,
        minted: Coin<COIN_SPLIT_TRANSFER>
    ) {
        coin::burn(cap, minted);
    }

    public fun treasury_supply(cap: &coin::TreasuryCap<COIN_SPLIT_TRANSFER>): u64 {
        coin::total_supply(cap)
    }

    /// Read a coin object's balance (view used to observe persisted state).
    public fun value_of(coin: &Coin<COIN_SPLIT_TRANSFER>): u64 {
        coin::value(coin)
    }

}