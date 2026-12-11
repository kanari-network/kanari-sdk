#[allow(unused_field, unused_type_parameter)]
module tester::locked_holder {

    use std::option::Option;
    use kanari_system::balance::Balance;
    use kanari_system::coin::Coin;
    use kanari_system::object::UID;

    struct Vault<phantom CoinType> has key, store {
        id: UID,
        funds: Option<Coin<CoinType>>
    }

    struct BalanceVault<phantom CoinType> has key, store {
        id: UID,
        funds: Balance<CoinType>
    }

    struct Scalar<phantom CoinType> has key, store {
        id: UID,
        amount: u64
    }

    struct Mixed<phantom CoinType> has key, store {
        id: UID,
        flag: bool,
        small: u8,
        medium: u16,
        large: u32,
        funds: Coin<CoinType>
    }

}