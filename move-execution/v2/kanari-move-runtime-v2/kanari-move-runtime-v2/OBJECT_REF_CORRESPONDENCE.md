# Object-ref validation: Lean ↔ Rust correspondence

Line-anchored map between
`KanariMoveRuntime/Runtime/ObjectRefValidation.lean` and the Rust code it
models. Anchors are valid as of commit `42f16b07` (2026-12-06). If the Rust
source shifts, re-run the anchor check described at the bottom.

This is a **model correspondence note**, not a proof about Rust execution. See
`VERIFICATION.md` for the global scope and non-claims.

## Rust anchors

| Rust location                                            | Code                                                                                                            |
| -------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| `src/storage/object_storage.rs:62-70`                    | `pub struct StoredObject { id, owner, owner_kind, type_name, data, version }`                                   |
| `src/storage/object_storage.rs:78-80`                    | `StoredObject::digest` → `object_digest_v1(id, version, owner_kind, type_name, data)`                           |
| `crates/kanari-types/src/transaction/objects.rs:9-21`    | `enum ObjectOwnerKind { AddressOwner, Shared{initial_shared_version}, Immutable, ObjectOwner }`                 |
| `crates/kanari-types/src/transaction/objects.rs:148-183` | `object_digest_v1` (blake3 over domain, id, version, owner bcs, type, data)                                     |
| `crates/kanari-types/src/transaction/objects.rs:190-195` | `pub struct ObjectRef { object_id, version, digest }`                                                           |
| `src/move_runtime/mod.rs:387-389`                        | `fn object_digest(stored)` → `stored.digest()`                                                                  |
| `src/move_runtime/mod.rs:391`                            | `fn load_object_by_ref_checked(&self, object_ref: &ObjectRef) -> Result<StoredObject>`                          |
| `src/move_runtime/mod.rs:392-395`                        | `get_object(&object_ref.object_id)?` + `with_context("... was not found")`                                      |
| `src/move_runtime/mod.rs:397`                            | `if let ObjectOwnerKind::Shared { initial_shared_version } = &stored_obj.owner_kind`                            |
| `src/move_runtime/mod.rs:398-404`                        | shared `ensure!(object_ref.version == initial_shared_version, ...)`                                             |
| `src/move_runtime/mod.rs:405-413`                        | shared digest: `actual_digest = object_digest(&stored_obj)`; `ensure!(actual_digest == object_ref.digest, ...)` |
| `src/move_runtime/mod.rs:414`                            | `return Ok(stored_obj)` (shared early return)                                                                   |
| `src/move_runtime/mod.rs:417-423`                        | non-shared `ensure!(stored_obj.version == object_ref.version, ...)`                                             |
| `src/move_runtime/mod.rs:424-431`                        | non-shared digest check                                                                                         |
| `src/move_runtime/mod.rs:432`                            | `Ok(stored_obj)`                                                                                                |

## Lean declarations

| Lean declaration (`KanariMoveRuntime.Runtime`)                       | Models                                                                             | Rust anchor                             |
| -------------------------------------------------------------------- | ---------------------------------------------------------------------------------- | --------------------------------------- |
| `OwnerKind` (+ `addressOwner`, `shared`, `immutable`, `objectOwner`) | `ObjectOwnerKind` (4 variants)                                                     | objects.rs:9-21                         |
| `ObjectRef` (`objectId`, `version`, `digest`)                        | `ObjectRef`                                                                        | objects.rs:190-195                      |
| `StoredObject` (`id`, `version`, `ownerKind`, `typeName`, `data`)    | `StoredObject` without the derived digest field                                    | object_storage.rs:62-70                 |
| `DigestInput`                                                        | the exact digest preimage                                                          | objects.rs:148-183                      |
| `digestInput`                                                        | projection of a stored object onto the preimage                                    | object_storage.rs:78-80                 |
| `storedDigest hashFn o`                                              | `StoredObject::digest` / `object_digest` with an uninterpreted `hashFn`            | object_storage.rs:78-80; mod.rs:387-389 |
| `checkedVersion o`                                                   | the version compared against: `initial_shared_version` when shared, else `version` | mod.rs:397-404 / 417-423                |
| `LoadError` (`notFound`, `versionMismatch`, `digestMismatch`)        | error variants implied by `with_context`/`ensure!`                                 | mod.rs:392-431                          |
| `LoadResult` (`ok stored`, `err error`)                              | `Result<StoredObject>`                                                             | mod.rs:391                              |
| `loadObjectByRefChecked hashFn lookup ref`                           | the whole checked load, including the lookup miss                                  | mod.rs:391-433                          |
| `ObjectRefValid hashFn ref stored`                                   | the two `ensure!` conditions on a found object                                     | mod.rs:397-431                          |
| `BuggyObjectRefValid hashFn ref stored`                              | the pre-fix rule (compare against stored `version` for every kind)                 | (removed by `42f16b07`)                 |
| `VersionInjective hashFn`                                            | abstraction of `object_digest_v1` committing to the version                        | objects.rs:148-183                      |

## Checked theorems and what each one establishes

| Theorem                                     | Statement                                                                                   | Depends on                |
| ------------------------------------------- | ------------------------------------------------------------------------------------------- | ------------------------- |
| `load_ok_iff_valid`                         | `loadObjectByRefChecked … = .ok stored ↔ ObjectRefValid …` (given the lookup hits `stored`) | —                         |
| `load_missing_object`                       | lookup miss → `.err .notFound`                                                              | —                         |
| `load_version_mismatch`                     | wrong compared version → `.err .versionMismatch`                                            | —                         |
| `load_digest_mismatch`                      | matching version, wrong digest → `.err .digestMismatch`                                     | —                         |
| `load_success`                              | hit + `ObjectRefValid` → `.ok stored`                                                       | —                         |
| `objectRefValid_digest`                     | acceptance forces `ref.digest = storedDigest hashFn stored`                                 | —                         |
| `digest_version_determined`                 | equal stored digests ⇒ equal versions                                                       | `VersionInjective hashFn` |
| `stale_version_digest_rejected`             | a ref minted from an older object state cannot be valid for a newer state                   | `VersionInjective hashFn` |
| `shared_mutated_version_accepted`           | fixed rule accepts the `expected 1, found 3` shared case                                    | —                         |
| `buggy_rule_rejects_shared_mutated_version` | pre-fix rule rejects that same valid case                                                   | —                         |

## Modelling assumptions (what the theorems do **not** claim)

1. **`hashFn` is uninterpreted.** The digest theorems are conditional on
   `VersionInjective hashFn`. That hypothesis abstracts the commitment property
   of `object_digest_v1`; it is _not_ proved from blake3, and blake3 collision
   resistance is not formalised here.
2. **No refinement link.** There is no proof that the Rust function executes the
   Lean model. The mapping above is a manual, line-anchored transcription.
3. **Digest preimage fidelity.** `DigestInput` records the fields that
   `object_digest_v1` documents as committed. The exact byte layout
   (`len`-prefixed framing, BCS of the owner, canonical id, blake3) is not
   modelled; only the fact that the digest is a function of those fields is.
4. **Owner-kind payloads.** `AddressOwner(String)` and `ObjectOwner(String)`
   payloads are not modelled because the checked load does not inspect them.
5. **Out of scope.** The rest of `load_object_by_ref_checked`'s callers, the
   Move VM entry path, object storage backends, and runtime concurrency are not
   covered by this module.

## Re-checking the anchors

The line anchors are machine-readable (`objectRefAnchors` in
`KanariMoveRuntime/Runtime/ObjectRefValidation.lean`) and checked by a drift
script. From this directory:

```powershell
lake env lean --run scripts/CheckObjectRefAnchors.lean
# Object-ref anchor check passed: 15 anchors
```

The check fails when an expected marker disappears or a range shrinks past the
marker; it does not prove the initial transcription faithful. The object-ref
anchors are listed in this document so a reviewer can confirm each Lean
declaration against the concrete Rust lines above.
