# Sui Object-Model Parity Roadmap

Goal: make `kanari-move-runtime-v2` a **pure object model**: every piece of
state that can be owned, mutated, transferred or deleted is an object, with no
address→resource account ledger, no `borrow_global`, and no ad-hoc native
persistence side channels.

This is a multi-phase migration. Each phase must end with `cargo check` and the
relevant test suites green. Phases are ordered by dependency, not by size.

Legend: `[ ]` not started · `[~]` in progress · `[x]` done

---

## Phase 0 — Baseline & guardrails

- [x] Audit current divergences from Sui (see `OBJECT_MANAGEMENT_IMPROVEMENTS.md`).
- [x] Add conformance tests across runtime test targets:
  - fresh object ids use Sui's regular object derivation:
    `Blake2b-256(0xf1 || tx_digest || ids_created.to_le_bytes())`,
  - entry execution requires the Sui 32-byte transaction digest,
  - owner is exactly one of address / object / shared / immutable,
  - mutating an object through `&mut` increments its version and changes its
    digest,
  - Move global-storage writes are rejected.
- [x] Compatibility policy: breaking wire/state changes are accepted; reset
      devnet/checkpoints rather than preserve compatibility.

## Phase 1 — Object-owned objects (Sui `Owner::ObjectOwner`)

- [x] Add `ObjectOwnerKind::ObjectOwner(String)` to `kanari-types`
      (appended last, so BCS discriminants of existing checkpoints are stable).
- [x] Thread the new variant through every exhaustive match (engine, RPC, CLI).
- [x] Store object-owned objects in the owned-object index keyed by parent
      object id (via `ObjectOwnerKind::owner_address` / `is_owned`).
- [x] Add `owner_address` / `is_owned` / `owner_object_id` helpers.
- [x] Tests for ownership helpers and BCS discriminant stability.
- [x] Only allow an object-owned input if the transaction also declares its
      parent object (Sui's child-object rule), enforced in
      `BlockchainEngine::validate_transaction_object_access`.
- [x] Delete children when the parent is deleted: `StateManager::object_descendants`
      walks `ObjectOwner` edges and `apply_deleted_objects` cascades the
      deletion, appending the descendants to `ChangeSet::deleted_objects`.
- [x] Add end-to-end tests: create parent → child → child is
      `ObjectOwner(parent)`; transferring the parent leaves the subtree
      attached; deleting the parent cascades through grandchildren; deleting a
      child leaves the parent and siblings intact.

Known limitation (tracked for Phase 6): a child created and its parent deleted
inside the _same_ changeset is not yet collapsed, because cascade expansion runs
over committed objects before created objects are applied. Dynamic fields will
become live child objects in Phase 6, which is the natural place to fix this.

## Phase 2 — Remove Move global storage

Audit result: **no `kanari-system` module uses VM global storage**. There is no
`move_to` / `move_from` / bare `borrow_global` / `exists<T>` anywhere in the
framework packages. The Kanari-specific `object::save_object` /
`object::borrow_global[_mut]` APIs and their native implementations have also
been removed. Object mutations now persist through explicit object parameters
and ordinary entry write-back.

- [x] Reject any `move_cs.accounts().resources()` write at both the effects
      parser (`parse_move_changeset`) and the persistence boundary
      (`apply_move_changeset`). A transaction that reaches global storage now
      fails instead of writing a parallel ledger.
- [x] Remove `resource:` keys from `is_canonical_state_root_key`, the commit
      supply-inventory check, genesis evidence, and `MoveVMState`. The
      `ResourceResolver` now returns `None`; there is no resource read path.
- [x] Stop producing `move_writes` for resources. `ChangeSet::move_writes` now
      carries only `module:` (package publishing) and `system:` metadata keys.
- [x] Remove `clock::timestamp_ms_by_address`; clock reads now require an
      explicit `&Clock` object input instead of resolving the object through
      `borrow_global`. Clock creation transfers the fresh object directly.
- [x] Rewrite `collection` mutations to receive `&mut Collection`/`&mut NftCap`
      object references; remove its address-based mutable borrow and save calls.
- [x] Remove KRC-1155 save side channels; its token and balance mutations use
      explicit mutable object references and normal entry write-back.
- [x] Remove `coin`/`pay` save side channels; mint, burn, split, join, and
      joined payments persist through ordinary object write-back. End-to-end
      tests cover treasury supply changes, consumed coins, and joined-payment
      remainders.
- [x] Rewrite remaining modules from `object::save_object` +
      `object::borrow_global*` to Sui-style by-value / `&mut T` object
      parameters: `deny_list`, `multisig`, and KRC paths. Deny-list reads and
      writes receive the shared `DenyList` explicitly; multisig proposals are
      shared objects; KRC mutations use explicit object references.
- [x] Remove `save_object`, `borrow_global`, `borrow_global_mut` from
      `object.move` and their natives in `kanari-system-natives`.
- [x] Remove the native borrow/save writeback extensions and runtime-side
      preloading used only by those APIs.

Validation: `cargo test -p kanari-move-runtime-v2 --lib` passes (168 tests).
Coin, AMM, deny-list, dynamic-field, governance, and escrow integration tests
pass with current object refs. Framework and escrow Move packages build,
including escrow tests.

## Phase 3 — Mandatory object refs

- [x] Reject object inputs and gas-payment refs without both version and
      digest at the RPC boundary and transaction admission.
- [x] Change `ObjectRef.version` / `digest` from `Option<_>` to required
      `u64` / `String`.
- [x] Update SDK, RPC builders, CLI, wallet and every test constructor.
- [x] Make gas payment objects carry full refs too.

## Phase 4 — Shared-object consensus ordering

- [x] Add `Shared { initial_shared_version }` to the owner model.
- [x] Track the ordering version of every shared object input.
- [x] Route shared-object transactions through the consensus layer
      (`kanari-core` / Mysticeti) before execution.
- [x] Reject shared-object mutations that are not consensus-ordered.

The shared-owner encoding changed the canonical genesis root and checkpoint
hash. The later object-only root migration changed them again;
`STATE_SCHEMA_VERSION` is now `canonical-state-root-v4`, and all pinned genesis
manifests use the current values. Existing databases/checkpoints using earlier
schema versions must be reset/reinitialized before running this version.

## Phase 5 — Object-only state root

- [x] Make the SMT root commit over canonical `object:<id>` records, including
      live dynamic-field objects, rather than legacy `resource:` keys.
- [x] Exclude `resource:`, `df:`, and unindexed `move_writes` from canonical
      state-root membership; indexed modules and required `system:` metadata
      remain canonical.
- [x] Validate that shared-object snapshots can be reconstructed from object
      records without owner/package indexes.

## Phase 6 — Dynamic fields as live objects

- [x] Stop storing dynamic-field values in the `df:` byte store.
- [x] Create each field value as a real child object with
      `ObjectOwnerKind::ObjectOwner(parent)`.
- [x] Remove the `df:` byte store and durable `child.rs` link mirror; child
      enumeration is derived from live object records.
- [x] Add cross-runtime tests for add / read / mutate / remove, including
      ownership and version checks for the live field object.

## Phase 7 — Conformance & cleanup

- [x] Remove the legacy `resource:` read path and stale resource persistence
      terminology; retain only the Move VM-required resolver stub returning
      `None`, and reject non-module/non-system Move write keys before mutation.
- [x] Add Sui-semantics coverage for ownership variants, transfer, freeze,
      share, delete/cascade, live dynamic fields, and child objects across
      `sui_object_model_conformance`, `coin_split_transfer`,
      `object_ownership_cascade`, and dynamic-field integration tests.
- [x] Update `README.md` and `OBJECT_MANAGEMENT_IMPROVEMENTS.md` to state that
      application state in the runtime is object-only.

Validation: targeted state-root, object ownership, transfer/freeze/share, and
dynamic-field integration tests pass. Legacy `df:`/`resource:` records are
ignored rather than migrated; reset devnet/checkpoints when adopting this state
schema.

---

## Non-goals

- Byte-for-byte wire compatibility with Sui (`TransactionData` layout, gas
  coin, package format). Parity here means **object-model semantics**, not
  identical bytes.
- Re-implementing Mysticeti inside this crate; consensus ordering is Phase 4
  and lives in the consensus crates.
