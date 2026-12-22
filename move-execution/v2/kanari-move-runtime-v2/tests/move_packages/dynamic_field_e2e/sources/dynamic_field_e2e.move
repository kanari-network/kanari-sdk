module tester::dynamic_field_e2e {

    use kanari_system::dynamic_field;
    use kanari_system::object::{Self, UID};
    use kanari_system::transfer;
    use kanari_system::tx_context::{Self, TxContext};

    struct Host has key, store {
        id: UID
    }

    public entry fun create_host(ctx: &mut TxContext) {
        let host = Host {
            id: object::new(ctx)
        };
        transfer::public_transfer(host, tx_context::sender(ctx));
    }

    public entry fun add_value(host: &mut Host, key: u64, value: u64) {
        dynamic_field::add<u64, u64>(&mut host.id, key, value);
    }

    public entry fun write_value(host: &mut Host, key: u64, value: u64) {
        *dynamic_field::borrow_mut<u64, u64>(&mut host.id, key) = value;
    }

    public entry fun remove_value(host: &mut Host, key: u64) {
        let _ = dynamic_field::remove<u64, u64>(&mut host.id, key);
    }

    public entry fun borrow_missing(host: &Host, key: u64) {
        let _ = dynamic_field::borrow<u64, u64>(&host.id, key);
    }

    public entry fun borrow_mut_missing(host: &mut Host, key: u64) {
        let _ = dynamic_field::borrow_mut<u64, u64>(&mut host.id, key);
    }

    public entry fun remove_missing(host: &mut Host, key: u64) {
        let _ = dynamic_field::remove<u64, u64>(&mut host.id, key);
    }

    public entry fun borrow_wrong_type(host: &Host, key: u64) {
        let _ = dynamic_field::borrow<u64, bool>(&host.id, key);
    }

    public entry fun borrow_mut_wrong_type(host: &mut Host, key: u64) {
        let _ = dynamic_field::borrow_mut<u64, bool>(&mut host.id, key);
    }

    public entry fun remove_wrong_type(host: &mut Host, key: u64) {
        let _ = dynamic_field::remove<u64, bool>(&mut host.id, key);
    }

    public entry fun add_remove_add_same_tx(host: &mut Host, key: u64, v1: u64, v2: u64) {
        dynamic_field::add<u64, u64>(&mut host.id, key, v1);
        let v = dynamic_field::remove<u64, u64>(&mut host.id, key);
        assert!(v == v1, 100);
        dynamic_field::add<u64, u64>(&mut host.id, key, v2);
    }

    public entry fun remove_then_add_same_tx(host: &mut Host, key: u64, v2: u64) {
        let _ = dynamic_field::remove<u64, u64>(&mut host.id, key);
        dynamic_field::add<u64, u64>(&mut host.id, key, v2);
    }

    public entry fun borrow_mut_after_remove_same_tx(host: &mut Host, key: u64) {
        let _ = dynamic_field::remove<u64, u64>(&mut host.id, key);
        let _ = dynamic_field::borrow_mut<u64, u64>(&mut host.id, key);
    }

    /// Add a `u64`-named field, then probe the same raw payload bytes under a
    /// `vector<u8>` name type: field ids commit to the name type, so the probe
    /// must miss even though the BCS payload is identical.
    public entry fun add_u64_then_probe_bytes(host: &mut Host, key: u64, probe: vector<u8>) {
        dynamic_field::add<u64, u64>(&mut host.id, key, 1);
        assert!(!dynamic_field::exists_<vector<u8>>(&host.id, probe), 200);
    }

    public entry fun remove_then_exists_same_tx(host: &mut Host, key: u64) {
        let _ = dynamic_field::remove<u64, u64>(&mut host.id, key);
        assert!(!dynamic_field::exists_<u64>(&host.id, key), 201);
        assert!(!dynamic_field::exists_with_type<u64, u64>(&host.id, key), 202);
    }

    public entry fun borrow_mut_then_remove_same_tx(host: &mut Host, key: u64) {
        *dynamic_field::borrow_mut<u64, u64>(&mut host.id, key) = 42;
        let v = dynamic_field::remove<u64, u64>(&mut host.id, key);
        assert!(v == 42, 203);
    }

    /// Borrow/mutate a field added earlier in the same tx (dirty cache path).
    public entry fun add_then_borrow_same_tx(host: &mut Host, key: u64, value: u64) {
        dynamic_field::add<u64, u64>(&mut host.id, key, value);
        let v = *dynamic_field::borrow<u64, u64>(&host.id, key);
        assert!(v == value, 206);
        *dynamic_field::borrow_mut<u64, u64>(&mut host.id, key) = value + 1;
        let w = *dynamic_field::borrow<u64, u64>(&host.id, key);
        assert!(w == value + 1, 207);
    }

    /// Several distinct fields on one object stay isolated in the cache.
    public entry fun add_many_then_read(host: &mut Host, k1: u64, k2: u64) {
        dynamic_field::add<u64, u64>(&mut host.id, k1, 10);
        dynamic_field::add<u64, u64>(&mut host.id, k2, 20);
        assert!(*dynamic_field::borrow<u64, u64>(&host.id, k1) == 10, 208);
        assert!(*dynamic_field::borrow<u64, u64>(&host.id, k2) == 20, 209);
    }

    /// Add then remove in one tx: the field never existed before the tx, so no
    /// net dynamic-field op should be emitted.
    public entry fun add_then_remove_same_tx(host: &mut Host, key: u64, value: u64) {
        dynamic_field::add<u64, u64>(&mut host.id, key, value);
        let v = dynamic_field::remove<u64, u64>(&mut host.id, key);
        assert!(v == value, 204);
    }

    /// A wrong-type borrow against an already cached (correctly typed) entry
    /// must abort with the type-mismatch code, not does-not-exist.
    public entry fun cached_wrong_type_abort(host: &Host, key: u64) {
        let _ = dynamic_field::borrow<u64, u64>(&host.id, key);
        let _ = dynamic_field::borrow<u64, bool>(&host.id, key);
    }

    public fun read_value(host: &Host, key: u64): u64 {
        *dynamic_field::borrow<u64, u64>(&host.id, key)
    }

    public fun has_value(host: &Host, key: u64): bool {
        dynamic_field::exists_<u64>(&host.id, key)
    }

    public fun has_value_with_type(host: &Host, key: u64): bool {
        dynamic_field::exists_with_type<u64, u64>(&host.id, key)
    }

    public fun has_value_with_wrong_type(host: &Host, key: u64): bool {
        dynamic_field::exists_with_type<u64, bool>(&host.id, key)
    }

    /// Probe the same payload bytes under a `vector<u8>` name type.
    public fun has_bytes_name(host: &Host, probe: vector<u8>): bool {
        dynamic_field::exists_<vector<u8>>(&host.id, probe)
    }

    public entry fun borrow_bytes_name(host: &Host, probe: vector<u8>) {
        let _ = dynamic_field::borrow<vector<u8>, u64>(&host.id, probe);
    }

}
