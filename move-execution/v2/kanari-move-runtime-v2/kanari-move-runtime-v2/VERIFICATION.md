# Verification scope and attestation

**Status: scoped attestation, not a whole-runtime proof.** Last verified
2026-11-23.

This document records exactly what is machine-checked, what is modelled and
tested, and what is explicitly out of scope for the Lean work in this
directory. It exists so that the result is never over-claimed.

## 1. The bounded claim

> For the **supply-relevant path** of `StateManager::apply_changeset`, every
> state returned by the validated pipeline satisfies the runtime bound
>
> ```text
> ∀ T ∈ tracked,
>   wallet_visible_supply(T) ≤ total_supply(T)
>     ∧ wallet_visible_supply(T) + object_locked_supply(T) ≤ total_supply(T)
> ```
>
> provided the preconditions in §3 hold. This is a theorem about the Lean
> model of those phases, corroborated by a differential test against the real
> Rust per-token check. It is not a claim about code outside
> `KanariMoveRuntime`.

A separate, independent machine-checked result covers the scheduling
algorithm in `src/scheduler.rs`: the waves produced by
`TransactionScheduler::schedule` partition the input in order, are non-empty,
respect `MAX_SPECULATIVE_WAVE_SIZE = 64`, and never group transactions that
share a conflict key. This is a theorem about a faithful model of the
`schedule` function, not about runtime concurrency or linearizability.

A related model-level result covers the scheduler's wave consumer loop. Under
`EngineOK` (extensional read/write manifest completeness) and `Nodup` waves,
`engineFold_eq_seqFold` proves that the modelled commit-or-replay loop equals
the strict serial fold. It is a conditional equivalence about the model; it
does not prove that Rust manifests are complete, that epoch fences or the VM
are correct, or that the runtime is concurrent/linearizable.

A separate correspondence artifact records 21 apply anchors plus 4 batch-burn
anchors over the supply-relevant parts of `state/apply` and `state/supply`,
mirrors Rust's derived tracked set and object-decoded locked-value sums, and reduces the
mirrored phase order to `applyFull_safe`. A drift checker detects shifted or
deleted anchors. Current Rust derives supply from `Coin<T>`/`Balance<T>`/
`TreasuryCap<T>` objects and has no scalar supply record or explicit per-owner
`i128` delta fold; the Lean `ownerDeltas`/`caps` fields are an abstraction of
those object-derived balances, not a line-by-line mirror of a fold. This is a
line-anchored Lean correspondence artifact, not a proof about Rust execution or
about code outside the declared ranges.

A further, independent model covers `MoveRuntime::load_object_by_ref_checked`
(`src/move_runtime/mod.rs:391-433`). `Runtime.ObjectRefValidation` models the
lookup-miss path, the shared/non-shared version selector
(`initial_shared_version` vs stored version), and the digest check, and proves
`load_ok_iff_valid` plus the error classifications. The digest is tied to the
object fields (`id`, `version`, `owner_kind`, `type_name`, `data`) via an
uninterpreted `hashFn`, and `stale_version_digest_rejected` proves that a
reference minted from an older state cannot be accepted against a newer one —
conditional on `VersionInjective hashFn`. It also records the `expected 1,
found 3` regression (`shared_mutated_version_accepted`,
`buggy_rule_rejects_shared_mutated_version`). This is a model of one function,
not a refinement proof about Rust execution; 15 object-ref/digest anchors are
drift-checked by `scripts/CheckObjectRefAnchors.lean`.

Three residual risks have Lean-side artefacts: an executable startup check that
turns acceptance into `CoverInv` for cap objects, a guard that rejects generic
Move writes to supply-critical keys, and a
supply model of the sibling batch-native-burn fast path whose success reduces
to the existing checked native apply theorem. These are conditional on a
complete candidate list, a faithful key classifier, and a faithful mirror of
the Rust eligibility predicates respectively. Compiler, VM, RocksDB,
serialization, object versions, event/NFT/collection effects and concurrency
remain external boundaries; Lean cannot verify them without a semantics or
extractor for those components.

The allowed one-sentence summary is:

> _Inside `KanariMoveRuntime`, the supply-relevant apply path is covered by
> machine-checked Lean proofs and a Lean/Rust differential test for the
> per-token bound; a drift-checked line-anchored mirror records the Rust apply
> correspondence; startup cover, Move-write and batch-burn guards cover the
> previously listed residual supply risks; the `schedule` wave-partition
> algorithm is machine-checked; and the modelled wave consumer loop is
> conditionally proved equivalent to the serial fold._

The following claims are **not** made:

- `kanari-move-runtime-v2` is fully formally verified.
- Every Rust line in the apply path is proof-carrying.
- The opaque `hcover` predicate in `Supply/Store.lean` has been globally
  eliminated; concrete `CoverInv`, its startup check, and its preservation
  lemmas are proved only for the modelled paths.
- The Rust engine, epoch fence, VM, RocksDB, serialization, object versions,
  event/NFT/collection effects, or runtime concurrency is formally verified.
- The batch-burn mirror proves a successful _modelled_ burn; it does not prove
  that Rust's eligibility predicates, object writes or indexes are correct.

A separate model covers the new v2 object store layout (object_latest pointer + objectv:<id>:<version> blobs) and the commit/prune guards we added after the corruption bug.

Model.VersionedObjectStore and Runtime.VersionedObjectCommitProof prove small model-level facts that match the Rust code: saving an object writes the blob and latest pointer together, delete removes only the latest pointer (tombstone blocks recreate), commit rejects a pointer that targets a missing blob or a blob deleted in the same batch, and prune leaves an object alone when the latest pointer version is not in the scanned set.

This is only a model of those guards in state/access.rs, state/commit.rs, and kanari-storage/src/persistent_store.rs. It is not a proof of the full Rust storage/runtime or crash behavior.

## 2. What is machine-checked

All items below are `sorry`/`admit`/`axiom`-free and built by Lean
`v4.37.0-rc1` with Mathlib pinned in `lake-manifest.json`.

| Area                  | Artifact                                 | Checked statement                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| --------------------- | ---------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Per-token bound       | `Supply/Store.lean`                      | `rustTokenBound_sound`, `rustTokenBound_complete`: `rustTokenBound` mirrors `validate_token_supply_bound`, including `u64::checked_add` overflow rejection                                                                                                                                                                                                                                                                                                     |
| Cap-based mint/burn   | `Supply/Proof.lean`, `Supply/Trace.lean` | `mint_preserves`, `Ledger.burn_preserves`, `coinSupplyOf_transfer_pair`, `reachable_invariant`                                                                                                                                                                                                                                                                                                                                                                 |
| Negative case         | `Supply/Counterexample.lean`             | `fundOutside_breaks`, `invariant_fails`, `check_rejects`                                                                                                                                                                                                                                                                                                                                                                                                       |
| Native apply          | `Runtime/ApplyProof.lean`                | `applyChangesetNative_preserves`, `applyChangesetValidated_safe`: checked `i128` net delta, one checked `u64` total update, covered owner debits, full bound                                                                                                                                                                                                                                                                                                   |
| Gate                  | `Runtime/FullApplyProof.lean`            | `fullGate_sound`, `fullGate_complete`                                                                                                                                                                                                                                                                                                                                                                                                                          |
| Treasury caps         | `Runtime/FullApplyProof.lean`            | `writeCap_nativeCapAgrees`, `writeCaps_nativeCapAgrees`                                                                                                                                                                                                                                                                                                                                                                                                        |
| Gas object            | `Runtime/FullApplyProof.lean`            | `debitCoin_spec`, `debitCoin_none_of_insufficient`, `applyGas_walletCache_eq_sum`, `applyGas_neg_le`                                                                                                                                                                                                                                                                                                                                                           |
| Native bridge         | `Runtime/FullApplyProof.lean`            | `applyNativePhase_gas_bound`, `applyNativePhase_nativeCapAgrees`, `writeNativeTotal_nativeCapAgrees`                                                                                                                                                                                                                                                                                                                                                           |
| Locked reconciliation | `Runtime/FullApplyProof.lean`            | `reconcileLocked_bound`, `reconcileAll_preserves_bound` using delta `(issued_after - issued_before) - (visible_after - visible_before)`                                                                                                                                                                                                                                                                                                                        |
| Non-supply writes     | `Runtime/FullApplyProof.lean`            | `applyNonSupply_preserves_bound`                                                                                                                                                                                                                                                                                                                                                                                                                               |
| Composition           | `Runtime/FullApplyProof.lean`            | `applyFullCore_preserves`, `applyFull_eq_repaired_of_bound`, **`applyFull_safe`**                                                                                                                                                                                                                                                                                                                                                                              |
| Scheduler             | `Runtime/SchedulerProof.lean`            | `schedule_flatten`, `schedule_waves_nonempty`, `schedule_wave_size`, `schedule_wave_disjoint` — properties of the model of `src/scheduler.rs` (no runtime concurrency claim)                                                                                                                                                                                                                                                                                   |
| Cover                 | `Supply/Cover.lean`                      | `CoverInv`, `coveredCheck_sound`, `coverCheckStartup_sound`, and preservation under modelled treasury/native/visible/locked writes                                                                                                                                                                                                                                                                                                                             |
| Engine loop           | `Runtime/EngineLoop.lean`                | `engineFold_eq_seqFold` — conditional equality of modelled wave execution and serial fold under `EngineOK` and `Nodup` waves                                                                                                                                                                                                                                                                                                                                   |
| Rust apply anchors    | `Runtime/RustApplyCorrespondence.lean`   | `rustAnchors_wellFormed`, `batchBurnAnchors_wellFormed`, `rustApplyFull_safe`, `rustApplyFull_safe_derived` — 21 apply + 4 batch-burn line anchors                                                                                                                                                                                                                                                                                                             |
| Object-ref validation | `Runtime/ObjectRefValidation.lean`       | `load_ok_iff_valid`, `load_missing_object`, `load_version_mismatch`, `load_digest_mismatch`, `load_success`, `objectRefValid_digest`, `digest_version_determined`, `stale_version_digest_rejected`, `shared_mutated_version_accepted`, `buggy_rule_rejects_shared_mutated_version`, `objectRefAnchors_wellFormed` — model of `load_object_by_ref_checked` incl. the lookup miss and digest/version binding (digest theorems conditional on `VersionInjective`) |
| Batch burn            | `Runtime/BatchBurnProof.lean`            | `batchBurnNative_safe`, `batchBurnNative_total_nonincreasing`, `batchBurnNative_net_nonpositive` — modelled fast path reduces to the checked native transition                                                                                                                                                                                                                                                                                                 |
| Move-write guard      | `Runtime/ResidualGuards.lean`            | `guardedApplyMoveWrites_no_critical`, `guardedApplyMoveWrites_preserves_bound` — supply-critical key rejection contingent on a faithful classifier                                                                                                                                                                                                                                                                                                             |
| Residual grid         | `scripts/CheckResidualGuards.lean`       | 147 native/batch vectors, 7 guard vectors, 2 startup-cover vectors — Lean-only executable consistency check, not a Rust differential test                                                                                                                                                                                                                                                                                                                      |

`applyFull_safe` is the terminal guarantee: if the validated full pipeline
returns a state, that state passes the modelled runtime supply check.
`coveredCheck_sound` is the cover-side guarantee: over the concrete derived
tracked set, acceptance bounds every token with a cap object, provided
`CoverInv` holds on the startup database and normal writes preserve it.
`coverCheckStartup_sound` supplies that startup invariant when the enumerated
candidate list is complete. `batchBurnNative_safe` is conditional on eligibility
and on the delta/state mirror; it does not certify Rust's structural checks.
`guardedApplyMoveWrites_preserves_bound` is conditional on `classify` matching
Rust's canonical key construction; the guard rejects rather than repairs.
`engineFold_eq_seqFold` is conditional: it gives equality of modelled wave
execution and serial execution only when `EngineOK` and `Nodup` are supplied.
`rustApplyFull_safe` is only a reduction: if the mirrored Rust phase order
returns a state, the existing `applyFull_safe` theorem supplies the bound. It
does not establish that the Rust source, compiler, DB, VM, or runtime semantics
match the mirror.

## 3. Preconditions and modelling assumptions

The bounded claim holds only together with these conditions:

1. **Cover of capped tokens.** `Supply/Store.lean` still records the opaque
   predicate
   ```lean
   hcover : ∀ (T : TokenType) (c : TreasuryCap), capOf T = some c → T ∈ tracked
   ```
   for its original checker theorem. `Supply/Cover.lean` replaces it for a
   concrete `TrackedStore` with `CoverInv`, a checkable invariant over the
   finite inputs Rust unions into `tracked_fungible_token_types_from_inventory`:
   `issuedKeys`, visible keys, object-locked keys and `GAS_COIN`.
   `coveredCheck_sound` needs no opaque cover hypothesis, and
   `writeTreasuryCap_preserves_CoverInv`,
   `writeNativeSupply_preserves_CoverInv`,
   `addVisibleKey_preserves_CoverInv` and `addLockedKey_preserves_CoverInv`
   prove preservation under the modelled normal writes.
   `hasCapObject` and `coverCheckStartup_sound` add an executable
   startup check for cap objects, provided the candidate list enumerates every
   cap object.
   `Runtime.ResidualGuards.guardedApplyMoveWrites` can reject changesets whose
   generic `move_writes` target `total_supply`, `object:` or `object_index`
   keys, provided `classify` matches Rust's key construction. Both checks must
   be wired into the real API by its owner; this library only proves their
   Lean-side soundness.
2. **Tracked set contains the gas coin.** The cover invariant and the checker
   assume `gasCoin ∈ tracked`.
3. **Input plausibility.** The changeset model receives the same supply inputs
   Rust computes: object-derived balance changes, created cap writes,
   gas-object change, the canonical candidate-clone index value
   (`nativeIndexVisible`), and the pre-apply snapshots used for reconciliation.
4. **Checked arithmetic.** Native net deltas fit `i128`; totals, caps, and
   locked amounts fit `u64`; rejected overflow is modeled as `none`.
5. **Gate correspondence.** `fullGate` models
   `validate_supply_inventory`; native cap agreement is enforced by
   `apply_explicit_native_burn`, which updates the canonical
   `TreasuryCap<KANARI>` object.
6. **Supply-field fidelity.** `FullState` encodes the fields that affect the
   bound. Other fields are present to prove write phases supply-neutral, not
   to verify their exact Rust serialization.
7. **Digest version commitment.** `stale_version_digest_rejected` and
   `digest_version_determined` in `Runtime.ObjectRefValidation` assume
   `VersionInjective hashFn`, an abstraction of `object_digest_v1` committing
   to the object version. The other object-ref theorems (`load_ok_iff_valid`,
   the error classifications, and the `expected 1, found 3` regression) do not
   need that hypothesis. The hash itself is uninterpreted; blake3 collision
   resistance is not formalised.

## 4. What is modelled inside `KanariMoveRuntime` only

Non-supply writes (index, Move-write and access-version fields in `FullState`)
are represented explicitly and proved supply-neutral by
`applyNonSupply_preserves_bound`. Their concrete byte layout, serialization and
storage behaviour are **not** part of this Lean library.

The scheduler model is also inside `KanariMoveRuntime`, but it proves only the
properties of the single-threaded `schedule` function listed in §2. It does
not prove anything about parallel execution, conflict retries, or
linearizability of the engine that consumes the waves.

`Runtime/EngineLoop.lean` models that consumer as commit-or-replay and proves
`engineFold_eq_seqFold` only under `EngineOK` and `Nodup` waves. `EngineOK` is
an extensional locality hypothesis: executions agree whenever they agree on
their declared read keys, and every key actually written appears in the
declared write set. It is not a proof that Rust produces complete manifests,
that epoch fences or the VM behave correctly, or that the retry policy is
linearizable. The modelled fallback is serial replay of an anomalous wave,
not a proof about real concurrent execution.

`Runtime/RustApplyCorrespondence.lean` is inside `KanariMoveRuntime` only. Its
anchors cover the supply-relevant ranges of `state/apply` and `state/supply`
plus four ranges of the sibling batch-burn API (`mod.rs:675-855`); the supply
arithmetic of that API is modelled in `Runtime/BatchBurnProof`. Profiling,
logging, error-message text, RocksDB/overlay plumbing, Move VM and entry
loading, serialization beyond the modelled balance/cap extraction,
object-version and index details, event/NFT/collection/module effects, the
batch-burn structural eligibility predicates, and all concurrency claims are
outside the mirror. The drift checker verifies that anchors still point at live
source ranges, but it cannot prove the initial transcription faithful.

`Runtime/ObjectRefValidation.lean` models a single function,
`load_object_by_ref_checked`, plus the digest preimage shape. The digest hash is
uninterpreted and the correspondence is a manual, line-anchored transcription
(15 drift-checked anchors; see `OBJECT_REF_CORRESPONDENCE.md`). No refinement
link to Rust execution is claimed. The callers, object-storage backends, Move VM
entry path and concurrency remain outside the model.

These external boundaries cannot be discharged by more Lean theorems alone: a
Rust semantics or extractor, a model of the storage engine and VM, and a
linearizability proof would be required. They are listed here as limits, not
as implicit assumptions of the bounded claim.

No claim is made here about anything outside `KanariMoveRuntime`.

The Rust test run below is only a cross-check of the per-token bound, not a
claim about other runtime components:

```text
cargo test -p kanari-move-runtime-v2 --no-fail-fast
  => 208 passed; 0 failed
     (144 unit + 64 integration + 0 doc)
```

## 5. Differential test

`testdata/token_bound_vectors.tsv` contains 216 rows generated by
`scripts/GenerateVectors.lean`. Each row is
`total_supply <TAB> wallet_visible <TAB> object_locked <TAB> accept`, where
`accept = 1` exactly when the Lean `rustTokenBound` accepts.

`src/state/supply/supply_validation.rs::tests::lean_vectors_match_rust`
(included under `#[cfg(test)]`) asserts that the real
`StateManager::validate_token_supply_bound` accepts exactly the same rows,
including `u64::MAX` overflow cases. The Rust runtime path is unchanged; only
a test module was added. These 216 vectors cover the per-token check only, not
the whole apply path. `scripts/CheckResidualGuards.lean` adds 147 native/batch,
7 Move-write guard and 2 startup-cover vectors inside Lean; those are not
cross-checked against Rust and must not be described as a Rust differential
test.

## 6. Reproduction

From this directory (`.../kanari-move-runtime-v2/kanari-move-runtime-v2`):

```powershell
lake build
# Build completed successfully (1241 jobs), 0 errors, 0 warnings

lake env lean --run scripts/CheckRustAnchors.lean
# Rust anchor check passed: 25 anchors (21 apply, 4 batch-burn)
# Re-transcribed 2026-12-06 against the object-derived apply/supply layout
# (mod.rs apply_changeset/apply_changeset_with_options/apply_changeset_core,
#  apply_created_objects, apply_gas_object_debits; supply_balances/validation/store).

lake env lean --run scripts/CheckObjectRefAnchors.lean
# Object-ref anchor check passed: 15 anchors

lake env lean --run scripts/CheckResidualGuards.lean
# Residual guard check passed: 147 native/batch vectors, 7 guard vectors,
# 2 startup cover vectors

lake env lean --run scripts/GenerateVectors.lean
# 216 rows
```

From the workspace root (`D:\move-jamae\kanari-sdk`):

```powershell
cargo test -p kanari-move-runtime-v2 --lib lean_vectors_match_rust
# 1 passed; 0 failed

cargo test -p kanari-move-runtime-v2 --no-fail-fast
# 208 passed; 0 failed

rustfmt --edition 2024 --check `
  move-execution/v2/kanari-move-runtime-v2/src/state/supply/supply_validation.rs
# clean
```

Also checked:

```powershell
# no sorry/admit/axiom declarations under KanariMoveRuntime/
# (historical mentions in Supply/Proof.lean comments describe removed holes)
# all .lake/packages/** working trees clean
```

## 7. How to cite this work

Use:

> Machine-checked Lean proofs cover the supply-relevant apply path
> (`Runtime.ApplyProof`, `Runtime.FullApplyProof`) with theorem `applyFull_safe`,
> the concrete startup cover invariant (`Supply.Cover`), the modelled batch-burn
> fast path (`Runtime.BatchBurnProof`), the Move-write supply guard
> (`Runtime.ResidualGuards`), the `schedule` wave-partition algorithm
> (`Runtime.SchedulerProof`), and the conditional wave-engine equivalence
> (`Runtime.EngineLoop`), the checked object-ref load model
> (`Runtime.ObjectRefValidation`, digest theorems conditional on a
> version-injective hash), plus a 216-vector Lean/Rust differential test and a
> drift-checked 25-anchor Rust apply mirror and 15 object-ref/digest anchors.
> The remainder of
> `kanari-move-runtime-v2` is covered by the Rust test suite, not formally
> verified.

Do **not** shorten this to “the runtime is formally verified”.
