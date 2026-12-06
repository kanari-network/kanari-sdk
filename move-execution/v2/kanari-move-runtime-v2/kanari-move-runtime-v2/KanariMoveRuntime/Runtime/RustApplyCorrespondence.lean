module

public import KanariMoveRuntime.Runtime.FullApplyProof
public import KanariMoveRuntime.Supply.Cover

/-!
# Line-anchored supply-relevant Rust apply correspondence

This module does **not** claim that the Rust apply path is formally verified.
Lean's kernel checks Lean terms; a hand-written mirror is not a proof about a
Rust file unless an independent Rust semantics/extractor is supplied. What is
provided here is the strongest honest artifact available inside
`KanariMoveRuntime`:

* explicit `RustAnchor` records naming the Rust file and line range mirrored
  by each supply-relevant step;
* a mirror of the Rust-derived tracked set and object-decoded embedded value sums;
* named phase aliases whose bodies are the already machine-checked
  `Runtime.FullApplyProof` phase functions;
* a terminal theorem reducing the mirrored pipeline to `applyFull_safe`.

Included ranges (all under `move-execution/v2/kanari-move-runtime-v2/src/`):

* `state/apply/mod.rs`: 57-105, 180-217, 228-377, 400-573, 578-673;
* `state/apply/apply_phases.rs`: 17-274;
* `state/apply/apply_treasury.rs`: 20-114;
* `state/apply/apply_clock.rs`: 21-46;
* `state/supply/supply_balances.rs`: 147-376, 759-807;
* `state/supply/supply_validation.rs`: 9-48, 129-182;
* `state/supply/supply_store.rs`: 16-78.

The current Rust apply path is object-derived: there is no scalar supply record
and no explicit per-owner i128 delta fold. The Lean `ownerDeltas` / `walletCache`
/ `caps` fields are therefore an abstraction of balances that Rust derives from
`Coin<T>` / `Balance<T>` / `TreasuryCap<T>` objects, not a line-by-line mirror
of a fold that no longer exists. The anchors below point at the functions that
now realise each supply-relevant step.

The sibling batch-burn fast path (`mod.rs:675-855`) has its own supply model in
`Runtime.BatchBurnProof` plus four range anchors in `batchBurnAnchors`; only its
supply arithmetic is mirrored, not its structural eligibility predicates or
object writes.

Explicitly skipped: profiling/logging/error-message text, RocksDB and overlay
plumbing, Move VM/entry loading, serialization byte layout beyond the already
modelled balance/cap extraction, event/NFT/collection/module effects, and all
concurrency claims.

The theorem `rustApplyFull_safe` is about this mirror and reduces to the
existing `Runtime.FullApplyProof.applyFull_safe`. It is not a theorem that the
Rust compiler, VM, database, or Rust source semantics are correct. -/

@[expose] public section

namespace KanariMoveRuntime
namespace Runtime
namespace RustApply

open KanariMoveRuntime
open KanariMoveRuntime.Supply

/-! ## Machine-readable line anchors -/

/-- A source anchor for one mirrored or explicitly skipped Rust range. The
`marker` is a stable token that must occur inside the range; the drift checker
uses it to detect shifted line numbers. -/
structure RustAnchor where
  file : String
  first : Nat
  last : Nat
  label : String
  marker : String

/-- Entry guards, cheap over-issue precheck, and the validated apply call. -/
def anchorEntryGuards : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 57, 105,
    "entry guards, cheap over-issue precheck, validated apply",
    "pub fn apply_changeset"⟩

/-- Candidate clone, unvalidated core, strict validation, and commit-back. -/
def anchorValidatedWrapper : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 180, 217,
    "candidate clone / strict validate / commit", "apply_changeset_with_options"⟩

/-- Core apply flow: deletions, created objects, gas debits, indexes, tail. -/
def anchorApplyCore : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 228, 377,
    "core apply flow and phase ordering", "fn apply_changeset_core"⟩

/-- Created-object writes, versioning, gas adjustment and index updates. -/
def anchorCreatedObjects : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 400, 573,
    "created-object writes, versioning, gas adjustment, indexes",
    "fn apply_created_objects"⟩

/-- Explicit gas-object debit pass. -/
def anchorGasObjectPass : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 578, 673,
    "explicit gas-object balance adjustment", "fn apply_gas_object_debits"⟩

/-- Explicit native burn: conflict gate, underflow check, cap write. -/
def anchorNativeBurn : RustAnchor :=
  ⟨"src/state/apply/apply_treasury.rs", 20, 40,
    "explicit native burn gate and cap update", "apply_explicit_native_burn"⟩

/-- Single canonical `TreasuryCap<KANARI>` write. -/
def anchorNativeCapWrite : RustAnchor :=
  ⟨"src/state/supply/supply_store.rs", 16, 43,
    "canonical TreasuryCap object write", "save_native_total_supply"⟩

/-- Deleted-object cascade and tombstones. -/
def anchorDeletedObjects : RustAnchor :=
  ⟨"src/state/apply/apply_phases.rs", 17, 99,
    "deleted-object cascade and tombstones", "apply_deleted_objects"⟩

/-- Collection and NFT membership index. -/
def anchorCollectionIndex : RustAnchor :=
  ⟨"src/state/apply/apply_phases.rs", 101, 129,
    "collection membership index", "index_collections"⟩

/-- Generic Move module/system writes. -/
def anchorMoveWrites : RustAnchor :=
  ⟨"src/state/apply/apply_phases.rs", 133, 157,
    "move module and system metadata writes", "apply_move_writes"⟩

/-- Dynamic-field additions and removals. -/
def anchorDynamicFields : RustAnchor :=
  ⟨"src/state/apply/apply_phases.rs", 160, 274,
    "dynamic-field add/remove", "apply_dynamic_fields"⟩

/-- Canonical object inventory, issued supply and locked values. -/
def anchorObjectInventory : RustAnchor :=
  ⟨"src/state/supply/supply_balances.rs", 147, 348,
    "canonical object inventory and locked values", "compute_object_supply_inventory"⟩

/-- Layout-driven decode of embedded `Coin<T>`/`Balance<T>` values. -/
def anchorLockedDecode : RustAnchor :=
  ⟨"src/state/supply/supply_balances.rs", 350, 376,
    "layout-driven locked-value decode", "decode_locked_values"⟩

/-- Wallet-visible supply derived from standalone coin objects. -/
def anchorWalletSupply : RustAnchor :=
  ⟨"src/state/supply/supply_balances.rs", 759, 761,
    "canonical visible supply", "compute_wallet_supply_index"⟩

/-- Per-owner balance recompute from owned coin objects. -/
def anchorOwnedBalances : RustAnchor :=
  ⟨"src/state/supply/supply_balances.rs", 783, 807,
    "per-owner balance recompute", "compute_owned_token_balances"⟩

/-- Derived tracked token set: visible, locked, issued and gas coin. -/
def anchorTrackedSet : RustAnchor :=
  ⟨"src/state/supply/supply_validation.rs", 9, 25,
    "derived tracked token set", "tracked_fungible_token_types_from_inventory"⟩

/-- Per-token bound check. -/
def anchorValidation : RustAnchor :=
  ⟨"src/state/supply/supply_validation.rs", 27, 48,
    "per-token supply bound check", "validate_token_supply_bound"⟩

/-- Strict no-lost-tokens validation grid over one canonical inventory. -/
def anchorStrictValidation : RustAnchor :=
  ⟨"src/state/supply/supply_validation.rs", 129, 182,
    "strict no-lost-tokens validation", "validate_supply_inventory"⟩

/-- Issued supply lookup, indexed wallet supply. -/
def anchorSupplyStore : RustAnchor :=
  ⟨"src/state/supply/supply_store.rs", 48, 78,
    "issued supply lookup and indexed wallet supply", "issued_supply_for_token"⟩

/-- Clock and locked-holder type predicates. -/
def anchorClockPredicates : RustAnchor :=
  ⟨"src/state/apply/apply_clock.rs", 21, 46,
    "clock and locked-holder predicates", "is_system_clock_type"⟩

/-- Owned-object index maintenance helpers. -/
def anchorTreasuryHelpers : RustAnchor :=
  ⟨"src/state/apply/apply_treasury.rs", 44, 114,
    "owned-object index maintenance helpers",
    "remove_owned_object_index_variants"⟩

/-- All included anchors. -/
def rustAnchors : List RustAnchor :=
  [ anchorEntryGuards, anchorValidatedWrapper, anchorApplyCore, anchorCreatedObjects,
    anchorGasObjectPass, anchorNativeBurn, anchorNativeCapWrite, anchorDeletedObjects,
    anchorCollectionIndex, anchorMoveWrites, anchorDynamicFields, anchorObjectInventory,
    anchorLockedDecode, anchorWalletSupply, anchorOwnedBalances, anchorTrackedSet,
    anchorValidation, anchorStrictValidation, anchorSupplyStore, anchorClockPredicates,
    anchorTreasuryHelpers ]

theorem rustAnchors_wellFormed : ∀ a ∈ rustAnchors, a.first ≤ a.last := by
  decide

/-- Batch-burn entry and structural eligibility gates. -/
def anchorBatchBurnEligibility : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 675, 744,
    "batch-burn entry and structural eligibility gates",
    "try_apply_owned_native_burn_batch_without_supply_validation"⟩

/-- Parallel eligibility, checked burn derivation and coin rewrite. -/
def anchorBatchBurnDeltas : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 745, 807,
    "batch-burn checked delta derivation and object rewrite",
    "let burn_amount"⟩

/-- Net burn total, cap update and visible-supply burn. -/
def anchorBatchBurnSupply : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 809, 839,
    "batch-burn net-delta gate and total supply update",
    "let next_total_supply"⟩

/-- Owner-index-free object writes and access versions. -/
def anchorBatchBurnCommit : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 841, 854,
    "batch-burn object writes and access versions",
    "advance_access_versions_for_keys"⟩

/-- All batch-burn anchors. -/
def batchBurnAnchors : List RustAnchor :=
  [anchorBatchBurnEligibility, anchorBatchBurnDeltas, anchorBatchBurnSupply,
    anchorBatchBurnCommit]

theorem batchBurnAnchors_wellFormed : ∀ a ∈ batchBurnAnchors, a.first ≤ a.last := by
  decide

/-- The supply-relevant phases in Rust apply order. -/
inductive RustPhase where
  | entryGuards
  | validatedWrapper
  | nativeDeltaFold
  | nativeTotalWrite
  | ownerStatePass
  | treasuryCapWrite
  | objectPasses
  | gasObjectPass
  | recomputeOwners
  | objectLockedInventory
  | nonSupplyTail
  | canonicalVisibleCache
  | validationGate

/-- Anchor attached to each mirrored phase. -/
def phaseAnchor : RustPhase → RustAnchor
  | .entryGuards => anchorEntryGuards
  | .validatedWrapper => anchorValidatedWrapper
  | .nativeDeltaFold => anchorNativeBurn
  | .nativeTotalWrite => anchorNativeCapWrite
  | .ownerStatePass => anchorTreasuryHelpers
  | .treasuryCapWrite => anchorNativeCapWrite
  | .objectPasses => anchorCreatedObjects
  | .gasObjectPass => anchorGasObjectPass
  | .recomputeOwners => anchorOwnedBalances
  | .objectLockedInventory => anchorObjectInventory
  | .nonSupplyTail => anchorMoveWrites
  | .canonicalVisibleCache => anchorWalletSupply
  | .validationGate => anchorValidation

/-- Phase anchors are a subset of the declared anchor list. -/
theorem phaseAnchor_mem_rustAnchors (p : RustPhase) : phaseAnchor p ∈ rustAnchors := by
  cases p <;> simp [phaseAnchor, rustAnchors]

/-! ## Object-decoded locked values and tracked set -/

/-- Mirror of one embedded `Coin<T>`/`Balance<T>` value decoded from holder
object bytes by `decode_locked_values` (`state/supply/supply_balances.rs:350`). -/
structure EmbeddedCoinValue where
  holderObjectId : Nat
  holderType : TokenType
  owner : Nat
  tokenType : TokenType
  amount : Nat

/-- Total of a list of amounts. Kept recursive so the proof needs no big-op import. -/
def sumAmounts : List EmbeddedCoinValue → Nat
  | [] => 0
  | r :: rs => r.amount + sumAmounts rs

/-- Checked sum of decoded embedded values for one normalized token type, as
computed by `compute_object_supply_inventory()` (`supply_balances.rs:147`). -/
def embeddedSupplyOf (records : List EmbeddedCoinValue) (T : TokenType) : Nat :=
  sumAmounts (records.filter fun r => r.tokenType = T)

@[simp] theorem sumAmounts_nil : sumAmounts [] = 0 := rfl
@[simp] theorem sumAmounts_cons (r : EmbeddedCoinValue) (rs : List EmbeddedCoinValue) :
    sumAmounts (r :: rs) = r.amount + sumAmounts rs := rfl

theorem sumAmounts_append (as bs : List EmbeddedCoinValue) :
    sumAmounts (as ++ bs) = sumAmounts as + sumAmounts bs := by
  induction as with
  | nil => simp
  | cons a as ih => simp [ih, Nat.add_assoc]

theorem embeddedSupplyOf_nil (T : TokenType) : embeddedSupplyOf [] T = 0 := rfl

theorem embeddedSupplyOf_cons_of_ne {records : List EmbeddedCoinValue} {r : EmbeddedCoinValue}
    {T : TokenType} (hne : r.tokenType ≠ T) :
    embeddedSupplyOf (r :: records) T = embeddedSupplyOf records T := by
  simp [embeddedSupplyOf, hne]

theorem embeddedSupplyOf_cons_of_eq {records : List EmbeddedCoinValue} {r : EmbeddedCoinValue}
    {T : TokenType} (heq : r.tokenType = T) :
    embeddedSupplyOf (r :: records) T = r.amount + embeddedSupplyOf records T := by
  simp [embeddedSupplyOf, heq]

theorem embeddedSupplyOf_append (as bs : List EmbeddedCoinValue) (T : TokenType) :
    embeddedSupplyOf (as ++ bs) T = embeddedSupplyOf as T + embeddedSupplyOf bs T := by
  simp [embeddedSupplyOf, sumAmounts_append]

/-- Supply-relevant Rust state with the finite inputs Rust uses to derive the
tracked set kept explicit. -/
structure RustState where
  full : FullState
  embeddedValues : List EmbeddedCoinValue
  issuedKeys : List TokenType
  visibleKeys : List TokenType

/-- The `locked` function of `FullState` must be the checked embedded-value sum. -/
def RustStateWF (r : RustState) : Prop :=
  ∀ T : TokenType, r.full.locked T = embeddedSupplyOf r.embeddedValues T

/-- Mirror of Rust's derived tracked set: cap-object token types, canonical
visible keys, object-decoded locked token types, and the unconditional gas
coin. -/
def derivedTracked (r : RustState) : List TokenType :=
  r.issuedKeys ++ r.visibleKeys ++
    r.embeddedValues.map (fun rec => rec.tokenType) ++ [gasCoin]

/-- View of `FullState` through the faithful `SupplyStore` shape. The map stores
only the cap total, which is the only field `FullState` retains. -/
def rustSupplyStoreOf (r : RustState) : SupplyStore :=
  { nativeTotal := r.full.total
    capSupply := r.full.caps
    walletCache := r.full.walletCache }

/- The corresponding `Supply.Cover.TrackedStore`, used only to identify the
derived tracked set with `Cover.trackedTokens`. -/
def coverStoreOf (r : RustState) : Supply.Cover.TrackedStore :=
  { store := rustSupplyStoreOf r
    issuedKeys := r.issuedKeys
    visibleKeys := r.visibleKeys
    lockedKeys := r.embeddedValues.map (fun rec => rec.tokenType) }

theorem derivedTracked_eq_coverTracked (r : RustState) :
    derivedTracked r = Supply.Cover.trackedTokens (coverStoreOf r) := by
  rfl

theorem gasCoin_mem_derivedTracked (r : RustState) : gasCoin ∈ derivedTracked r := by
  simp [derivedTracked]

theorem derivedTracked_mono {r r' : RustState}
    (hidx : List.Subset r.issuedKeys r'.issuedKeys)
    (hw : List.Subset r.visibleKeys r'.visibleKeys)
    (hl : List.Subset (r.embeddedValues.map (fun rec => rec.tokenType))
      (r'.embeddedValues.map (fun rec => rec.tokenType))) :
    List.Subset (derivedTracked r) (derivedTracked r') := by
  rw [derivedTracked_eq_coverTracked, derivedTracked_eq_coverTracked]
  exact Supply.Cover.trackedTokens_mono hidx hw hl

/-! ## Mirrored phase functions

Each definition below is an alias of the corresponding already-proved
`FullApplyProof` phase. The anchor in the doc comment records the Rust range;
the alias body records the exact Lean transition used by the proof. -/

/-- @rust_mirror `apply_treasury.rs:20-40`, `supply_store.rs:16-43`.
The Lean `ownerDeltas` field abstracts the object-derived native balance
changes; current Rust has no explicit i128 fold. -/
def rustNativeDeltaFold (s : FullState) (cs : ChangeSetModel) : Option FullState :=
  applyNativePhase s cs.ownerDeltas

/-- @rust_mirror `apply_treasury.rs:20-40`, `supply_store.rs:16-43`. -/
def rustTreasuryCapWrite (s : FullState) (cs : ChangeSetModel) : FullState :=
  writeCaps s cs.capWrites

/-- @rust_mirror `mod.rs:578-673`. -/
def rustGasObjectPass (s : FullState) (cs : ChangeSetModel) : Option FullState :=
  applyGasOption s cs.gas

/-- @rust_mirror `supply_balances.rs:147-348`, `supply_validation.rs:57-60`. -/
def rustObjectLockedInventory (before after : FullState) (cs : ChangeSetModel) :
    Option (TokenType → Nat) :=
  reconcileAll before after cs.tracked

/-- @rust_mirror `apply_phases.rs:133-274`, `mod.rs:348-354`. -/
def rustNonSupplyPass (s : FullState) (cs : ChangeSetModel) : FullState :=
  applyNonSupply s cs

/-- @rust_mirror `supply_balances.rs:759-761`, `apply/mod.rs:103-104`. -/
def rustCanonicalVisibleCache (s : FullState) (cs : ChangeSetModel) : FullState :=
  applyCanonicalVisibleCache s cs.nativeIndexVisible

/-- @rust_mirror `supply_validation.rs:129-182`. -/
def rustSupplyGate (s : FullState) (cs : ChangeSetModel) : Bool :=
  fullGate s cs.tracked

/-- @rust_mirror `supply_validation.rs:27-48` per-token bound. -/
def rustValidateTokenSupplyBound (total wallet locked : Nat) : Bool :=
  Supply.rustTokenBound total wallet locked

theorem rustNativeDeltaFold_eq (s : FullState) (cs : ChangeSetModel) :
    rustNativeDeltaFold s cs = applyNativePhase s cs.ownerDeltas := rfl

theorem rustTreasuryCapWrite_eq (s : FullState) (cs : ChangeSetModel) :
    rustTreasuryCapWrite s cs = writeCaps s cs.capWrites := rfl

theorem rustGasObjectPass_eq (s : FullState) (cs : ChangeSetModel) :
    rustGasObjectPass s cs = applyGasOption s cs.gas := rfl

theorem rustObjectLockedInventory_eq (before after : FullState) (cs : ChangeSetModel) :
    rustObjectLockedInventory before after cs = reconcileAll before after cs.tracked := rfl

theorem rustNonSupplyPass_eq (s : FullState) (cs : ChangeSetModel) :
    rustNonSupplyPass s cs = applyNonSupply s cs := rfl

theorem rustCanonicalVisibleCache_eq (s : FullState) (cs : ChangeSetModel) :
    rustCanonicalVisibleCache s cs = applyCanonicalVisibleCache s cs.nativeIndexVisible := rfl

theorem rustSupplyGate_eq (s : FullState) (cs : ChangeSetModel) :
    rustSupplyGate s cs = fullGate s cs.tracked := rfl

theorem rustValidateTokenSupplyBound_ok_iff {total wallet locked : Nat} :
    rustValidateTokenSupplyBound total wallet locked = true ↔
      Supply.rustTokenBound total wallet locked = true := Iff.rfl

/-- The mirrored treasury phase keeps persisted native-cap agreement. -/
theorem rustTreasuryCapWrite_nativeCapAgrees {s : FullState} {cs : ChangeSetModel}
    (h : nativeCapAgrees s) : nativeCapAgrees (rustTreasuryCapWrite s cs) := by
  simpa [rustTreasuryCapWrite] using (writeCaps_nativeCapAgrees (writes := cs.capWrites) h)

/-- The mirrored locked-reconciliation phase preserves the full bound. -/
theorem rustObjectLockedInventory_preserves_bound
    {before after : FullState} {cs : ChangeSetModel} {locked' : TokenType → Nat}
    (hcap : nativeCapAgrees after) (hpre : fullBound before cs.tracked)
    (hwa : ∀ T ∈ cs.tracked, after.walletCache T ≤ issuedOf after T)
    (hrec : rustObjectLockedInventory before after cs = some locked') :
    fullBound (withLocked after locked') cs.tracked := by
  rw [rustObjectLockedInventory_eq] at hrec
  exact reconcileAll_preserves_bound (tracked := cs.tracked) hcap hpre hwa hrec

/-- The mirrored non-supply tail cannot change the bound. -/
theorem rustNonSupplyPass_preserves_bound {s : FullState} {cs : ChangeSetModel}
    {tracked : List TokenType} (h : fullBound s tracked) :
    fullBound (rustNonSupplyPass s cs) tracked := by
  simpa [rustNonSupplyPass] using (applyNonSupply_preserves_bound (cs := cs) h)

/-- The mirrored canonical visible projection preserves the full bound under
the explicit `nativeIndexVisible` fit hypothesis. -/
theorem rustCanonicalVisibleCache_preserves_bound {s : FullState} {cs : ChangeSetModel}
    {tracked : List TokenType}
    (hfit : cs.nativeIndexVisible ≤ s.total - s.locked gasCoin)
    (hgas : gasCoin ∈ tracked) (h : fullBound s tracked) :
    fullBound (rustCanonicalVisibleCache s cs) tracked := by
  simpa [rustCanonicalVisibleCache] using
    (applyCanonicalVisibleCache_preserves_bound (tracked := tracked) hfit hgas h)

/-- The gate over the mirrored derived tracked set gives the full bound for
exactly that set. -/
theorem rustSupplyGate_sound_of_derived {r : RustState} {cs : ChangeSetModel}
    (htr : cs.tracked = derivedTracked r)
    (hg : rustSupplyGate r.full cs = true) :
    fullBound r.full (derivedTracked r) := by
  rw [rustSupplyGate_eq] at hg
  rw [htr] at hg
  exact fullGate_sound hg

/-! ## Mirrored Rust apply order and terminal theorem -/

/-- The Rust phase order, expressed with the mirrored aliases. -/
def rustApplyFullCore (s : FullState) (cs : ChangeSetModel) : Option FullState :=
  match rustNativeDeltaFold s cs with
  | none => none
  | some s1 =>
      let s2 := rustTreasuryCapWrite s1 cs
      match rustGasObjectPass s2 cs with
      | none => none
      | some s3 =>
          match rustObjectLockedInventory s s3 cs with
          | none => none
          | some locked' =>
              some (rustNonSupplyPass (withLocked s3 locked') cs)

/-- The validated wrapper: core, canonical visible projection, strict gate,
and commit. -/
def rustApplyFull (s : FullState) (cs : ChangeSetModel) : Option FullState :=
  match rustApplyFullCore s cs with
  | none => none
  | some s0 =>
      let s' := rustCanonicalVisibleCache s0 cs
      if rustSupplyGate s' cs then some s' else none

theorem rustApplyFullCore_eq_fullApplyCore (s : FullState) (cs : ChangeSetModel) :
    rustApplyFullCore s cs = applyFullCore s cs := rfl

theorem rustApplyFull_eq_fullApply (s : FullState) (cs : ChangeSetModel) :
    rustApplyFull s cs = applyFull s cs := rfl

/-- Terminal correspondence theorem. This is a reduction from the mirrored
pipeline to the existing machine-checked terminal guarantee; it is not a proof
about Rust execution. -/
theorem rustApplyFull_safe {s : FullState} {cs : ChangeSetModel} {s' : FullState}
    (h : rustApplyFull s cs = some s') : fullBound s' cs.tracked := by
  rw [rustApplyFull_eq_fullApply] at h
  exact applyFull_safe h

/-- The same guarantee stated over Rust's derived tracked set. -/
theorem rustApplyFull_safe_derived {r : RustState} {cs : ChangeSetModel} {s' : FullState}
    (htr : cs.tracked = derivedTracked r)
    (h : rustApplyFull r.full cs = some s') :
    fullBound s' (derivedTracked r) := by
  simpa [htr] using (rustApplyFull_safe h)

end RustApply
end Runtime
end KanariMoveRuntime
