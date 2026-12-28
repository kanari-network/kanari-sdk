module tester::dynamic_object_field_e2e {

    use std::option;
    use std::vector;
    use kanari_system::dynamic_field;
    use kanari_system::dynamic_object_field;
    use kanari_system::object::{Self, UID};
    use kanari_system::transfer;
    use kanari_system::tx_context::{Self, TxContext};

    struct Host has key, store {
        id: UID
    }

    struct Child has key, store {
        id: UID,
        value: u64
    }

    #[allow(unused_field)]
    /// Same abilities as Child but a different layout, used only to probe
    /// exists_with_type with a mismatched value type (must be key to
    /// satisfy the object-field bound).
    struct OtherChild has key, store {
        id: UID
    }

    fun new_child(ctx: &mut TxContext, value: u64): Child {
        Child {
            id: object::new(ctx),
            value
        }
    }

    public entry fun create_host(ctx: &mut TxContext) {
        let host = Host {
            id: object::new(ctx)
        };
        transfer::public_transfer(host, tx_context::sender(ctx));
    }

    public entry fun add_child(
        host: &mut Host,
        key: u64,
        value: u64,
        ctx: &mut TxContext
    ) {
        let child = new_child(ctx, value);
        dynamic_object_field::add<u64, Child>(&mut host.id, key, child);
    }

    public entry fun write_child_value(host: &mut Host, key: u64, value: u64) {
        dynamic_object_field::borrow_mut<u64, Child>(&mut host.id, key).value = value;
    }

    public entry fun remove_child(host: &mut Host, key: u64) {
        let child = dynamic_object_field::remove<u64, Child>(&mut host.id, key);
        let Child { id, value: _ } = child;
        object::delete(id);
    }

    public entry fun borrow_missing(host: &Host, key: u64) {
        let _ = dynamic_object_field::borrow<u64, Child>(&host.id, key);
    }

    public entry fun borrow_mut_missing(host: &mut Host, key: u64) {
        let _ = dynamic_object_field::borrow_mut<u64, Child>(&mut host.id, key);
    }

    public entry fun remove_missing(host: &mut Host, key: u64) {
        let Child { id, value: _ } = dynamic_object_field::remove<u64, Child>(&mut host.id, key);
        object::delete(id);
    }

    public entry fun borrow_wrong_type(host: &Host, key: u64) {
        let _ = dynamic_object_field::borrow<u64, OtherChild>(&host.id, key);
    }

    public entry fun remove_wrong_type(host: &mut Host, key: u64) {
        let OtherChild { id } = dynamic_object_field::remove<u64, OtherChild>(&mut host.id, key);
        object::delete(id);
    }

    public fun read_child_value(host: &Host, key: u64): u64 {
        dynamic_object_field::borrow<u64, Child>(&host.id, key).value
    }

    public fun has_child(host: &Host, key: u64): bool {
        dynamic_object_field::exists_<u64>(&host.id, key)
    }

    public fun child_count(host: &Host, key: u64): u64 {
        let _ = key;
        vector::length(&dynamic_object_field::children(&host.id))
    }

    public fun has_child_with_type(host: &Host, key: u64): bool {
        dynamic_object_field::exists_with_type<u64, Child>(&host.id, key)
    }

    public fun has_child_with_wrong_type(host: &Host, key: u64): bool {
        dynamic_object_field::exists_with_type<u64, OtherChild>(&host.id, key)
    }

    /// Child object id; aborts with EInvalidChildId (3) if the stored value
    /// is too short to hold a UID.
    public fun child_id(host: &Host, key: u64): address {
        let id = dynamic_object_field::id(&host.id, key);
        object::id_to_address(option::borrow(&id))
    }

    /// Remove a DOF child and re-add a new child under the same key within one
    /// transaction: the derived field object id is reused, so this exercises
    /// delete+recreate of the same object id in a single changeset.
    public entry fun remove_then_add_same_tx(
        host: &mut Host,
        key: u64,
        value: u64,
        ctx: &mut TxContext
    ) {
        let child = dynamic_object_field::remove<u64, Child>(&mut host.id, key);
        let Child { id, value: _ } = child;
        object::delete(id);
        let fresh = new_child(ctx, value);
        dynamic_object_field::add<u64, Child>(&mut host.id, key, fresh);
    }

    /// Add a DOF child, then a plain dynamic field on the child itself.
    /// Removing the child must cascade to the nested field object.
    public entry fun add_child_with_nested_field(
        host: &mut Host,
        key: u64,
        value: u64,
        ctx: &mut TxContext
    ) {
        let child = new_child(ctx, value);
        dynamic_object_field::add<u64, Child>(&mut host.id, key, child);
        let child_ref = dynamic_object_field::borrow_mut<u64, Child>(&mut host.id, key);
        dynamic_field::add<u64, u64>(&mut child_ref.id, 1, 2);
    }

    /// Two levels of DOF nesting: Host -> child1 -> child2 (each field
    /// materializes its child object). Deleting child1 must cascade both the
    /// nested field object and the grandchild.
    public entry fun add_nested_child(
        host: &mut Host,
        k1: u64,
        k2: u64,
        value: u64,
        ctx: &mut TxContext
    ) {
        let child1 = new_child(ctx, value);
        dynamic_object_field::add<u64, Child>(&mut host.id, k1, child1);
        let c1 = dynamic_object_field::borrow_mut<u64, Child>(&mut host.id, k1);
        let child2 = new_child(ctx, value + 1);
        dynamic_object_field::add<u64, Child>(&mut c1.id, k2, child2);
    }

    /// Remove a DOF and transfer the returned child out in the same tx:
    /// the child must survive under its new owner (not be orphan-cleaned).
    public entry fun remove_child_and_transfer(host: &mut Host, key: u64, recipient: address) {
        let child = dynamic_object_field::remove<u64, Child>(&mut host.id, key);
        transfer::public_transfer(child, recipient);
    }

    /// Remove a DOF and freeze the returned child in the same tx.
    public entry fun remove_child_and_freeze(host: &mut Host, key: u64) {
        let child = dynamic_object_field::remove<u64, Child>(&mut host.id, key);
        transfer::public_freeze_object(child);
    }

    /// Remove a DOF and share the returned child in the same tx.
    public entry fun remove_child_and_share(host: &mut Host, key: u64) {
        let child = dynamic_object_field::remove<u64, Child>(&mut host.id, key);
        transfer::public_share_object(child);
    }

    /// After a same-tx remove, borrowing the DOF must abort with the
    /// dynamic-field does-not-exist code.
    public entry fun remove_then_borrow_same_tx(host: &mut Host, key: u64) {
        let child = dynamic_object_field::remove<u64, Child>(&mut host.id, key);
        let Child { id, value: _ } = child;
        object::delete(id);
        let _ = dynamic_object_field::borrow<u64, Child>(&host.id, key);
    }

    /// A child added in this session is visible to `children` immediately, and
    /// hidden again after a same-tx remove.
    public entry fun add_children_remove_same_tx(
        host: &mut Host,
        key: u64,
        value: u64,
        ctx: &mut TxContext
    ) {
        let before = vector::length(&dynamic_object_field::children(&host.id));
        let child = new_child(ctx, value);
        dynamic_object_field::add<u64, Child>(&mut host.id, key, child);
        assert!(vector::length(&dynamic_object_field::children(&host.id)) == before + 1, 210);
        let removed = dynamic_object_field::remove<u64, Child>(&mut host.id, key);
        let Child { id, value: _ } = removed;
        object::delete(id);
        assert!(vector::length(&dynamic_object_field::children(&host.id)) == before, 211);
        assert!(!dynamic_object_field::exists_<u64>(&host.id, key), 212);
        assert!(!dynamic_object_field::exists_with_type<u64, Child>(&host.id, key), 213);
    }

}
