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
- **Object-owned** objects are indexed under `owned_by_object:<parent-id>` and
  are **never** mixed into the address index. A child's parent id is
  address-shaped but is not an account.
- `owner_index` contains account owners only. An object-owned child adds its
  parent id to the object-owned index, never to `owner_index`.
- `Shared` records the version at which the object became shared; input
  validation requires that exact `initial_shared_version`.
- `Immutable` objects cannot be declared mutable inputs, and Move cannot mutate
  them. The one system-level exception is the canonical published `Package`
  object: a module upgrade rewrites that same immutable object to add modules
  (it is never a transaction input).
- **Mutation overflow is rejected.** Versioning uses `checked_add`, so an object
  at `u64::MAX` cannot wrap back to a lower version.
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
- Deletion is final. Every delete writes a durable tombstone
  (`system:deleted_object:<id>` → last committed version/digest) inside the
  canonical state root. Any later create that tries to reuse the id is rejected
  with `Object <id> was deleted at version <n> and cannot be recreated`, even
  across restarts and for hand-crafted changesets.

Enforced by `state/apply/apply_phases.rs`, `state/apply/mod.rs`; tested by
`tests/object_ownership_cascade.rs` (`deleted_object_id_cannot_be_recreated`).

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
- Field objects are surfaced as first-class `ObjectChange`s: a new field is
  `Created`, a rewritten field is `Mutated`, a removal is `Deleted`. Effects do
  not silently omit field objects.
- Field ids are deterministic slots (`parent + name type + name`), not
  independent identities: removing and re-adding the same field may reuse its
  id. The delete-finality tombstone in §5 applies to independently created
  objects, not to derived field slots.
- A parent id is a `UID`, not necessarily a top-level object. Framework
  `Bag`/`Table`/`PerTypeList` embed a `UID` inside another object and Move
  authorizes it with `&mut UID`. The runtime therefore does not require the
  parent id to resolve to a stored object; the VM already prevents forging a
  `&mut UID` the caller does not own.

Enforced by `crates/kanari-system-natives/src/dynamic_field.rs`,
`state/apply/apply_phases.rs`, `changeset/changeset_effects.rs`,
`changeset/changeset_access.rs`; tested by `dynamic_field` unit tests,
`tests/support/dynamic_field_e2e.rs`, and
`tests/object_ownership_cascade.rs`
(`dynamic_field_objects_are_reported_as_object_changes`).

## 7. Indexes

Derived indexes are part of the model, not a cache:

| Index                            | Membership                             |
| -------------------------------- | -------------------------------------- |
| `owned_objects:<address bytes>`  | address-owned objects only             |
| `owned_by_object:<parent bytes>` | objects whose `ObjectOwner` is that id |
| `object_index`                   | every live object                      |
| `owner_index`                    | address owners (for RPC queries)       |
| `package_index`                  | objects whose type is a package        |

An address is only in `owner_index` while it owns at least one address-owned
object: transferring or deleting the last one removes the owner entry, so
`owner_addresses()` never reports an address that owns nothing.

Indexes are maintained on create, mutate (owner change), transfer, and delete.
A rebuilt index set must be identical to the incrementally maintained one.

- `StateManager::rebuild_indexes_from_objects()` recomputes every
  object-derived index from the live object set (store plus overlay), dropping
  stale memberships first. This is the operator repair path.
- `StateManager::verify_indexes()` compares the live indexes against the
  object-derived expectation and names the first missing/unexpected membership.
- Collection indexes (`nft_collection_index`, `collection_members:*`) are
  object-derived like every other index: collections from `Collection`
  objects, membership from the `collection` address embedded in each
  KRC-721 `Nft` object. They are memory-resident only.

Enforced by `state/apply/mod.rs`, `state/indexes.rs`, `common/keys.rs`; tested
by `tests/object_ownership_cascade.rs` (`incremental_indexes_match_a_rebuild`).

## 8. Cross-cutting laws

1. An object's identity never changes.
2. An object's version never decreases.
3. The digest always reflects the current mutable state.
4. Ownership can only change through a valid lifecycle transition.
5. `Shared` keeps its initial version forever.
6. `Immutable` never changes again (system `Package` upgrades aside).
7. An object-owned child is not independently addressable as top-level input.
8. A child is only reachable through its parent.
9. Deleting a parent deletes the whole owned subtree.
10. Deleting a child leaves the rest of the tree intact.
11. Address-owned and object-owned indexes never mix.
12. A field id commits to parent, name type, and name bytes.
13. `UID` cannot be dropped without an explicit delete/wrap.
14. Object references are validated by the full-state digest.
15. A deleted id is final and cannot be recreated.
16. Derived indexes are always reproducible from live objects.

## 9. Known gaps / deliberate non-goals

These are tracked here so the model is not mistaken for something it is not.

- **Sui-only features are absent**: `Receiving`, `party_transfer`,
  `derived_object`, `ConsensusAddressOwner`, `Party`, `ConsensusV2` owner
  variants.
- **Dynamic object field values are materialized as real objects.** A
  `Field<Wrapper<Name>, Value>` is a first-class object owned by the parent, and
  the bound `Value` (whose UID is the child id) is also materialized as a
  first-class object owned by that field (`ObjectOwner(field_id)`). This makes
  `getObject(child_id)` work, keeps ownership/index invariants uniform, and lets
  `children`/remove operate on a real object record. The field's bytes still
  carry the value payload; the child object is the canonical runtime record.

Delete finality and embedded-UID parents are no longer gaps: tombstones and
per-field object effects are enforced (see §5 and §6).

## 10. Test map

| Area                                | Test                                                                                    |
| ----------------------------------- | --------------------------------------------------------------------------------------- |
| Digest laws                         | `cargo test -p kanari-types object_digest`                                              |
| Ownership index / cascade / delete  | `cargo test -p kanari-move-runtime-v2 --test object_ownership_cascade`                  |
| Delete tombstone across restart     | `cargo test -p kanari-move-runtime-v2 --test state_persistence delete_tombstone`        |
| Closed ownership input policy       | `cargo test -p kanari-core object_owned_input`                                          |
| Dynamic field id / resolver         | `cargo test -p kanari-system-natives dynamic_field`                                     |
| Framework Move laws (`UID`, delete) | `cargo run -p kanari -- move test` in `crates/kanari-frameworks/packages/kanari-system` |
