// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0
module kanari_system::dynamic_field {

    use kanari_system::object::UID;

    #[allow(unused_field)]
    /// A dynamic field is a key-value pair associated with an object.
    struct Field<Name: copy + drop + store, Value: store> has key, store {
        id: UID,
        name: Name,
        value: Value
    }

    #[allow(unused_const)]
    /// Error codes (Sui-compatible)
    const EFieldAlreadyExists: u64 = 0;

    #[allow(unused_const)]
    const EFieldDoesNotExist: u64 = 1;

    #[allow(unused_const)]
    /// The field exists but has a different value type.
    const EFieldTypeMismatch: u64 = 2;

    /// Adds a dynamic field to the object `object` with key `name` and value `value`.
    /// Aborts with `EFieldAlreadyExists` if the object already has a field with that key.
    public native fun add<Name: copy + drop + store, Value: store>(
        object: &mut UID,
        name: Name,
        value: Value
    );

    /// Mutably borrows the dynamic field associated with `name` on `object`.
    /// Aborts with `EFieldDoesNotExist` if the field does not exist.
    /// Aborts with `EFieldTypeMismatch` if the field exists with a different value type.
    public native fun borrow_mut<Name: copy + drop + store, Value: store>(
        object: &mut UID,
        name: Name
    ): &mut Value;

    /// Immutably borrows the dynamic field associated with `name` on `object`.
    /// Aborts with `EFieldDoesNotExist` if the field does not exist.
    /// Aborts with `EFieldTypeMismatch` if the field exists with a different value type.
    public native fun borrow<Name: copy + drop + store, Value: store>(
        object: &UID,
        name: Name
    ): &Value;

    /// Removes the dynamic field associated with `name` on `object` and returns the value.
    /// Aborts with `EFieldDoesNotExist` if the field does not exist.
    /// Aborts with `EFieldTypeMismatch` if the field exists with a different value type.
    public native fun remove<Name: copy + drop + store, Value: store>(
        object: &mut UID,
        name: Name
    ): Value;

    /// Returns true if `object` has a dynamic field with key `name`.
    public native fun exists_<Name: copy + drop + store>(
        object: &UID,
        name: Name
    ): bool;

    /// Returns true if `object` has a dynamic field with key `name` whose
    /// value type is exactly `Value`. Missing fields and type mismatches
    /// both return false; this never aborts.
    public native fun exists_with_type<Name: copy + drop + store, Value: store>(
        object: &UID,
        name: Name
    ): bool;

}
