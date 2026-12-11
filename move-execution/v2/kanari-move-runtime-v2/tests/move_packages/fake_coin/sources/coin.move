module fake::coin {

    use kanari_system::object::UID;

    #[allow(unused_field)]
    // Look-alike canonical coin types published at a non-system address.
    // Supply accounting must never classify these as canonical
    // `0x2::coin::Coin` / `0x2::coin::TreasuryCap` authority.
    struct Coin<phantom T> has key, store {
        id: UID,
        value: u64
    }

    #[allow(unused_field)]
    struct TreasuryCap<phantom T> has key, store {
        id: UID,
        total_supply: u64
    }

}