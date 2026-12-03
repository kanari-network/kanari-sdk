# Kanari Object Model

This document describes the object model implemented by
`move-execution/v2/kanari-move-runtime-v2` and the invariants the runtime is
expected to preserve. It is **not** a Sui parity contract: some Sui-only
features are deliberately absent. The goal is a self-consistent model with
enforceable laws.

Code is the source of truth. Every law below names the place that enforces it
and the tests that pin it.

## 1. Identity

| Law                                                                                                                                  | Enforcement                                                                    |
| ------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------ |
| Every object has one canonical id: `0x` + 64 lowercase hex digits.                                                                   | `kanari_types::object::canonical_object_id`, `common/ids.rs`                   |
| Equivalent spellings (`0x9`, `0x09`, full form) name the same object.                                                                | `canonical_object_id`; digest canonicalizes before hashing                     |
| A new object id is derived from the transaction digest and a per-transaction creation counter.                                       | `object::new` → `tx_context::fresh_object_address` → `native_derive_id`        |
| `UID` is linear: it has `store` but **no** `drop`. A live `UID` must be consumed by `object::delete` or wrapped into another object. | `kanari-system/sources/object.move`; Move compiler rejects unused `UID` values |

## 2. Digest (integrity commitment)

`object_digest_v1` commits to the whole mutable state:

```text
blake3(
  len(domain) || domain ||          // b"kanari/object/v1"
  len(id)     || canonical_id ||
  version_le ||
  len(owner_bcs) || owner_bcs ||
  len(type_name) || type_name ||
  len(data)   || data
)
```

Consequences enforced by `crates/kanari-types/src/transaction/objects.rs`
(`object_digest_tests`):

- Changing id, version, owner, type, or data changes the digest.
- The same inputs always produce the same digest.
- Length prefixes prevent field smearing.
- Short and full spellings of the same id commit identically.

Anything that checks an object reference (input, gas payment, previous ref)
compares against this digest, not a payload-only hash.

## 3. Ownership

`ObjectOwnerKind` is a closed enum with four variants:

```text
AddressOwner(String)                  // account-owned
Shared { initial_shared_version }     // shared, version pinned at creation
Immutable                             // frozen forever
ObjectOwner(String)                   // child owned by a parent object id
```

Laws:

- **Address-owned** objects are indexed under `owned_objects:<address>`.
- **Object-owned** objects are indexed under
  `object_owned_objects:<parent-id>` and are **never** mixed into the address
  index. A child's parent id is address-shaped but is not an account.
- `Shared` records the version at which the object became shared; input
  validation requires that exact `initial_shared_version`.
- `Immutable` objects cannot be declared mutable inputs.
- `ObjectOwner` is the last enum variant so existing BCS checkpoints keep their
  discriminants.

Enforced by `state/apply/*`, `common/keys.rs`,
`crates/kanari-core/src/engine.rs`; tested by
`tests/object_ownership_cascade.rs`.

## 4. Closed ownership (input policy)

An object-owned child is never a top-level transaction input.

- Access to a child is through its parent object, whose mutation authorizes the
  child.
- Declaring the child together with its parent does **not** make it legal.
  Allowing that would make ownership depend on an unverified co-declaration
  instead of the object graph.

Enforced in `crates/kanari-core/src/engine.rs` and
`move_runtime/entry.rs`; tested by
`crates/kanari-core/tests/unit/engine_mutable_input_tests.rs`.
Address-owned mutable inputs remain sender-only.

## 5. Lifecycle

```text
create ──► mutate ──► transfer
   │           │
   │           ├──► share (once)
   │           └──► freeze (immutable, final)
   └──────────────► delete
```

Laws:

- Creating an object assigns version `INITIAL_OBJECT_VERSION` unless the
  producer supplied a canonical version.
- Mutating an existing object increments its version by one. An identical
  system-clock replay is idempotent (does not bump the version) so state roots
  cannot split on replay.
- Deleting an object deletes its whole object-owned subtree. Cascaded ids are
  appended to `deleted_objects` so effects report the full subtree.
- Deleting a child does not touch its parent or siblings.
- Transferring a parent leaves the owned subtree attached.

Enforced by `state/apply/apply_phases.rs`, `state/apply/mod.rs`; tested by
`tests/object_ownership_cascade.rs`.

## 6. Dynamic fields

A dynamic field is backed by a real `Field<Name, Value>` object.

- Field id = BLAKE3 over a versioned domain plus length-prefixed
  `parent_id || name_type || name_bytes`
  (`kanari::dynamic-field::object-id::v2`).
- `name_type` is part of the id. BCS payloads are not injective across types
  (`u64(1)` and `vector<u8>[1]` share bytes), so omitting the type would alias
  two Move-visible fields.
- The field object's owner is `ObjectOwner(parent_id)` and it is indexed under
  the object-owned index of the parent.
- Field removals require the same `(name_type, name_bytes)` pair used to add
  them; the resolver and changeset both thread the name type through.

Enforced by `crates/kanari-system-natives/src/dynamic_field.rs`,
`state/apply/apply_phases.rs`, `changeset/changeset_access.rs`; tested by
`dynamic_field` unit tests and `tests/support/dynamic_field_e2e.rs`.

## 7. Indexes

Derived indexes are part of the model, not a cache:

| Index                            | Membership                             |
| -------------------------------- | -------------------------------------- |
| `owned_objects:<address>`        | address-owned objects only             |
| `object_owned_objects:<address>` | objects whose `ObjectOwner` is that id |
| `object_index`                   | every live object                      |
| `owner_index`                    | address owners (for RPC queries)       |

Indexes are maintained on create, mutate (owner change), transfer, and delete.
A rebuilt index set must be identical to the incrementally maintained one.

## 8. Cross-cutting laws

1. An object's identity never changes.
2. An object's version never decreases.
3. The digest always reflects the current mutable state.
4. Ownership can only change through a valid lifecycle transition.
5. `Shared` keeps its initial version forever.
6. `Immutable` never changes again.
7. An object-owned child is not independently addressable as top-level input.
8. A child is only reachable through its parent.
9. Deleting a parent deletes the whole owned subtree.
10. Deleting a child leaves the rest of the tree intact.
11. Address-owned and object-owned indexes never mix.
12. A field id commits to parent, name type, and name bytes.
13. `UID` cannot be dropped without an explicit delete/wrap.
14. Object references are validated by the full-state digest.

## 9. Known gaps / deliberate non-goals

These are tracked here so the model is not mistaken for something it is not.

- **Sui-only features are absent**: `Receiving`, `party_transfer`,
  `derived_object`, `ConsensusAddressOwner`, `Party`, `ConsensusV2` owner
  variants.
- **Dynamic object field values are not first-class objects yet.** A value with
  a `UID` is stored inside the `Field` object; `getObject(value_id)` does not
  find it and it has no separate version/owner record.
- **Embedded-UID dynamic field parents.** The apply-time check requires a
  dynamic field's parent id to resolve to a stored object. Framework
  `Bag`/`Table` carry an embedded `UID` that is not a top-level object, so
  building lists on those primitives currently fails with
  `Dynamic-field parent object ... does not exist` (pre-existing, reproduced on
  the parent commit). Fixing it means allowing embedded UIDs as field parents
  or registering them as objects.
- **Delete finality relies on id derivation + replay protection.** The runtime
  does not persist a tombstone for deleted ids; a crafted changeset could
  recreate a deleted id. In normal execution the id is a function of the unique
  transaction digest, and replayed transactions are rejected, so this is a
  defense-in-depth gap rather than an execution-path gap.

## 10. Test map

| Area                                | Test                                                                                    |
| ----------------------------------- | --------------------------------------------------------------------------------------- |
| Digest laws                         | `cargo test -p kanari-types object_digest`                                              |
| Ownership index / cascade           | `cargo test -p kanari-move-runtime-v2 --test object_ownership_cascade`                  |
| Closed ownership input policy       | `cargo test -p kanari-core object_owned_input`                                          |
| Dynamic field id / resolver         | `cargo test -p kanari-system-natives dynamic_field`                                     |
| Framework Move laws (`UID`, delete) | `cargo run -p kanari -- move test` in `crates/kanari-frameworks/packages/kanari-system` |
