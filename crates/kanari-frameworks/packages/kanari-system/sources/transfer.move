// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

/// Production-Ready Transfer Module
/// Uses proper address types with validation
module kanari_system::transfer {

    use std::vector;
    use kanari_system::math;
    use kanari_system::object::UID;
    use kanari_system::tx_context::TxContext;

    /// Error codes
    const ERR_INVALID_AMOUNT: u64 = 1;
    const ERR_SAME_ADDRESS: u64 = 2;
    const ERR_OVERFLOW: u64 = 3;

    /// Transfer record
    struct Transfer has copy, drop {
        from: address,
        to: address,
        amount: u64
    }

    // ObjectStore: Global registry for transferred objects
    // Stores objects by owner address for later retrieval
    #[allow(unused_field)]
    struct ObjectStore<T: key + store> has key {
        id: UID,
        inner: T,
        owner: address
    }

    /// Create a transfer record with full validation
    /// Validates: amount > 0 AND from != to
    public fun create_transfer(from: address, to: address, amount: u64): Transfer {
        assert!(amount > 0, ERR_INVALID_AMOUNT);
        assert!(from != to, ERR_SAME_ADDRESS);
        Transfer {
            from,
            to,
            amount
        }
    }

    /// Get transfer details
    public fun get_amount(transfer: &Transfer): u64 {
        transfer.amount
    }

    /// Get transfer sender address
    public fun get_from(transfer: &Transfer): address {
        transfer.from
    }

    /// Get transfer recipient address
    public fun get_to(transfer: &Transfer): address {
        transfer.to
    }

    /// Calculate total from multiple transfers.
    /// Aborts `ERR_OVERFLOW` instead of a generic arithmetic error.
    public fun total_amount(transfers: &vector<Transfer>): u64 {
        let total = 0u64;
        let len = vector::length(transfers);
        let i = 0u64;

        while (i < len) {
            let transfer = vector::borrow(transfers, i);
            assert!(
                transfer.amount <= math::max_u64_value() - total, ERR_OVERFLOW
            );
            total = total + transfer.amount;
            i = i + 1;
        };

        total
    }

    /// Check if amount is valid (non-zero)
    public fun is_valid_amount(amount: u64): bool {
        amount > 0
    }

    #[test]
    fun test_create_transfer() {
        let addr1 = @0x100;
        let addr2 = @0x200;
        let t = create_transfer(addr1, addr2, 500);
        assert!(get_from(&t) == addr1, 0);
        assert!(get_to(&t) == addr2, 1);
        assert!(get_amount(&t) == 500, 2);
    }

    /// Freeze an object (make it immutable).
    /// The object must have `key` and `store`.
    ///
    /// Kept with its original constraint: changing a published native
    /// signature is a framework-upgrade incompatibility. Key-only objects use
    /// [`freeze_object_key`] instead.
    public native fun freeze_object<T: key + store>(obj: T);

    /// Freeze a key-only object. Added as a new native name so existing
    /// callers and object layouts stay valid across the upgrade.
    public native fun freeze_object_key<T: key>(obj: T);

    /// Helper to 'freeze' a metadata object returned by currency creation.
    /// Redirects to `freeze_object` native.
    public fun public_freeze_object<T: key + store>(obj: T) {
        freeze_object(obj)
    }

    /// Transfer an owned object to another address.
    public fun public_transfer<T: key + store>(obj: T, recipient: address) {
        transfer_with_uid(obj, recipient);
    }

    /// Transfer an object that only has `key` (Sui `transfer<T: key>`):
    /// objects without `store` cannot be wrapped, but they can still move
    /// between addresses.
    public fun transfer_object<T: key>(obj: T, recipient: address) {
        transfer_with_uid_key(obj, recipient);
    }

    /// Entry wrapper for `public_transfer`.
    ///
    /// Transactions may only execute `entry` functions, while the primitive
    /// above is a plain `public fun`. Clients that build a direct asset
    /// transfer (wallet `Send NFT`, explorers) must target this wrapper so the
    /// call passes the entry gate. Ownership is still enforced by the runtime:
    /// `obj` must arrive as a mutable owned input whose stored owner is the
    /// sender. No royalty/`TransferPolicy` gate runs here — this is the
    /// direct-transfer path, the on-chain escape hatch equivalent of Sui
    /// `public_transfer` in a PTB.
    public entry fun transfer<T: key + store>(
        obj: T,
        recipient: address,
        ctx: &mut TxContext
    ) {
        let sender = kanari_system::tx_context::sender(ctx);
        public_transfer(obj, recipient);
        let _ = sender;
    }

    /// Internal transfer that extracts UID for tracking
    native fun transfer_with_uid<T: key + store>(obj: T, recipient: address);

    /// Key-only transfer primitive (new name; the original signature stays).
    native fun transfer_with_uid_key<T: key>(obj: T, recipient: address);

    /// Share an object: anyone can use it as a mutable transaction input.
    /// Unlike `freeze_object` (immutable forever), shared objects stay
    /// mutable but lose single-owner control — the Sui `share_object` model.
    /// The object must have `key` and `store`.
    public native fun share_object<T: key + store>(obj: T);

    /// Share a key-only object (new native name; original signature stays).
    public native fun share_object_key<T: key>(obj: T);

    /// Helper to share an object. Redirects to `share_object` native.
    public fun public_share_object<T: key + store>(obj: T) {
        share_object(obj)
    }

    /// Entry wrapper for `public_freeze_object` (PTBs may only call entry
    /// functions on this runtime).
    public entry fun freeze_entry<T: key + store>(obj: T, ctx: &mut TxContext) {
        let _ = ctx;
        public_freeze_object(obj)
    }

    /// Entry wrapper for `public_share_object`.
    public entry fun share_entry<T: key + store>(obj: T, ctx: &mut TxContext) {
        let _ = ctx;
        public_share_object(obj)
    }

    #[test]
    fun test_total_amount() {
        let transfers = vector::empty<Transfer>();
        vector::push_back(
            &mut transfers,
            create_transfer(@0x1, @0x2, 100)
        );
        vector::push_back(
            &mut transfers,
            create_transfer(@0x2, @0x3, 200)
        );
        vector::push_back(
            &mut transfers,
            create_transfer(@0x3, @0x4, 300)
        );

        assert!(total_amount(&transfers) == 600, 0);
    }

    #[test]
    #[expected_failure(abort_code = ERR_OVERFLOW)]
    fun test_total_amount_overflow() {
        let transfers = vector::empty<Transfer>();
        vector::push_back(
            &mut transfers,
            create_transfer(@0x1, @0x2, 18446744073709551615)
        );
        vector::push_back(&mut transfers, create_transfer(@0x2, @0x3, 1));
        total_amount(&transfers);
    }

    #[test]
    #[expected_failure(abort_code = ERR_INVALID_AMOUNT)]
    fun test_create_transfer_zero_amount() {
        create_transfer(@0x1, @0x2, 0);
    }

    #[test]
    #[expected_failure(abort_code = ERR_SAME_ADDRESS)]
    fun test_create_transfer_same_address() {
        create_transfer(@0x1, @0x1, 100);
    }

}
