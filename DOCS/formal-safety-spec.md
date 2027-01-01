# Formal Safety Spec (Versioned Objects + Block-STM)

Status: **formal spec + partial machine-checked model theorems** (Lean). Not a whole-runtime proof.
Lean model: `move-execution/v2/kanari-move-runtime-v2/kanari-move-runtime-v2/KanariMoveRuntime/Model/VersionedObjectStore.lean` and `.../Runtime/VersionedObjectCommitProof.lean`.

## Model
- `V(id,v)` = versioned blob `objectv:<id>:<v>`.
- `P(id)` = latest pointer `object_latest:<id> -> v` or absent.
- `Live(id,v) := P(id)=v ∧ V(id,v) exists`.
- Commit batch is atomic `(updates, deletes)`.

## Invariants
### I1 Pointer soundness (no dangling latest pointer)
`P(id)=v => V(id,v) exists`.
- Guard: `state/commit.rs` rejects pointer update when target blob missing/deleted in same commit.
- Lean: `pointerUpdateAllowed_false_when_missing`, `commit_guard_rejects_missing_blob`.
- Tests: `commit_safety_guards.rs`.

### I2 Save/delete local soundness
Save writes blob+pointer together; delete clears pointer only (history blobs remain).
- Guard: `save_object_record`, `delete_object_overlay`.
- Lean: `saveObjectRecord_live`, `deleteObject_pointer_none`, `deleteObject_preserves_blob`.

### I3 Prune safety
Latest pointer version is never deleted. If latest pointer version is missing from scanned versions, prune deletes nothing (fail-safe).
- Guard: `persistent_store::retention_deletes` / prune.
- Lean: `pruneDeletes_keeps_latest`, `pruneDeletes_failSafe_missingLatest`, `prune_preserves_latest_pointer_value`.
- Tests: prune unit tests + randomized pointer invariant + long campaign (ignored).

### I4 Block-STM serial equivalence obligation
Parallel execution must be observationally equivalent to legal sequential order (status/root/effects). 
- Guards: versioned access keys, read/write tracking, frontier version+digest checks, deleted-ref frontier checks, missing-version fences.
- Evidence: deterministic parallel-vs-sequential tests / randomized differential tests.
- Gap: no machine-checked opacity/serializability proof.

### I5 Commit atomicity / no resurrection
Atomic storage apply; tombstones prevent illegal recreate; create-then-delete same changeset must not resurrect.
- Guards: atomic batch apply, delete/apply ordering, create-then-delete skip.
- Tests: delete/recreate fail-closed, create-then-delete test.

## Remaining for "proof complete"
- Machine-check I4/I5 against real Rust/storage semantics (refinement proof).
- Model filesystem crash/restart behavior.
- Continuous long-running fuzzing + external audit.
