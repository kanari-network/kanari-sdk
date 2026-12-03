#[allow(unused_field)]
module tester::escrow_like_object_input {

    use std::string::String;
    use kanari_system::coin::{Self, Coin};
    use kanari_system::object::UID;
    use kanari_system::transfer;
    use kanari_system::tx_context::{Self, TxContext};

    const E_NOT_ENOUGH_BALANCE: u64 = 7;

    struct Marker has key, store {
        id: UID
    }

    public entry fun create_deal<CoinType>(
        deal_id: String,
        seller: address,
        amount: u64,
        description: String,
        buyer_coin: &mut Coin<CoinType>,
        ctx: &mut TxContext
    ) {
        let buyer = tx_context::sender(ctx);
        let _deal_id = deal_id;
        let _seller = seller;
        let _description = description;
        assert!(coin::value(buyer_coin) >= amount, E_NOT_ENOUGH_BALANCE);
        let locked = coin::split(buyer_coin, amount, ctx);
        transfer::public_transfer(locked, buyer);
    }

    public entry fun touch_marker(marker: &mut Marker, ctx: &mut TxContext) {
        let _sender = tx_context::sender(ctx);
        let _ = marker;
    }

}