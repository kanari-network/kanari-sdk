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

* `state/apply/mod.rs`: 17-44, 62-85, 87-131, 154-177, 198-256, 258-272,
  274-451, 454-559, 562-630, 632-642;
* `state/apply/apply_phases.rs`: 16-282;
* `state/apply/apply_treasury.rs`: 9-77;
* `state/apply/apply_clock.rs`: 32-46;
* `state/supply/supply_balances.rs`: 144-311;
* `state/supply/supply_validation.rs`: 59-137;
* `state/supply/supply_store.rs`: 9-77;
* `state/supply/supply_tracking.rs`: 38-140.

The sibling batch-burn fast path (`mod.rs:667-857`) has its own supply model in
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

/-- Entry size guards and the conditional full pre-validation. -/
def anchorEntryGuards : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 17, 44,
    "entry guards and conditional full validation", "pub fn apply_changeset"⟩

/-- Candidate clone, unvalidated core, strict validation, and commit-back. -/
def anchorValidatedWrapper : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 93, 115,
    "candidate clone / strict validate / commit", "apply_changeset_with_options"⟩

/-- Checked owner-delta fold and single native-total update. -/
def anchorNativeDelta : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 87, 131,
    "checked i128 delta fold and u64 total update", "let supply_delta"⟩

/-- Gas payer selection and native-balance snapshots. -/
def anchorGasSelection : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 132, 177,
    "gas payer selection and snapshot_native_balances", "snapshot_native_balances"⟩

/-- Owner state pass and global supply cache writes. -/
def anchorOwnerStatePass : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 198, 256,
    "owner balances, supply cache, native total write", "capture_supply_changed"⟩

/-- Treasury/NFT phase. -/
def anchorTreasuryPhase : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 258, 272,
    "treasury cap write-back and NFT hints", "apply_treasury_nft_balances"⟩

/-- Deleted and created object passes. -/
def anchorObjectPasses : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 274, 451,
    "deleted and created object passes", "created_objects"⟩

/-- Explicit gas-object pass. -/
def anchorGasObjectPass : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 454, 559,
    "explicit gas-object balance adjustment", "write_balance_to_object_bytes"⟩

/-- Owner recompute loop. -/
def anchorRecompute : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 569, 620,
    "owner balance recompute", "recompute_token_balances_for_owner"⟩

/-- Object-derived locked inventory and canonical visible index. -/
def anchorLockedAndFlush : RustAnchor :=
  ⟨"src/state/supply/supply_balances.rs", 144, 282,
    "canonical object inventory and locked values", "compute_object_supply_inventory"⟩

/-- Generic Move writes, dynamic fields, access versions. -/
def anchorNonSupplyTail : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 632, 642,
    "move writes / dynamic fields / access versions", "apply_move_writes"⟩

/-- Snapshot and debit validation helpers. -/
def anchorSnapshotHelpers : RustAnchor :=
  ⟨"src/state/apply/apply_phases.rs", 16, 86,
    "native snapshots and debit validation", "validate_owner_debits"⟩

/-- Treasury, deleted objects, indexes, Move writes, dynamic fields. -/
def anchorPhaseHelpers : RustAnchor :=
  ⟨"src/state/apply/apply_phases.rs", 90, 282,
    "treasury / deletes / indexes / move / dynamic fields", "apply_treasury_nft_balances"⟩

/-- Tracked types, canonical object inventory, holder decode. -/
def anchorSnapshotRecords : RustAnchor :=
  ⟨"src/state/supply/supply_balances.rs", 144, 311,
    "object inventory and embedded value decode", "decode_locked_values"⟩

/-- Persisted cap write-back and owned-object id helpers. -/
def anchorTreasuryHelpers : RustAnchor :=
  ⟨"src/state/apply/apply_treasury.rs", 9, 77,
    "persist_treasury_cap_state", "persist_treasury_cap_state"⟩

/-- Canonical visible index derived from standalone coin objects. -/
def anchorBalanceProbes : RustAnchor :=
  ⟨"src/state/supply/supply_balances.rs", 625, 630,
    "canonical visible supply", "compute_wallet_supply_index"⟩

/-- Clock and locked-holder type predicates. -/
def anchorClockPredicates : RustAnchor :=
  ⟨"src/state/apply/apply_clock.rs", 9, 46,
    "clock and locked-holder predicates", "is_system_clock_type"⟩

/-- Native cap check, tracked set, per-token bound, cached gate. -/
def anchorValidation : RustAnchor :=
  ⟨"src/state/supply/supply_validation.rs", 12, 150,
    "tracked set, bound check, cached gate", "validate_token_supply_bound"⟩

/-- Supply key construction, native total write, issued supply lookup. -/
def anchorSupplyStore : RustAnchor :=
  ⟨"src/state/supply/supply_store.rs", 11, 152,
    "supply keys and issued supply", "issued_supply_for_token"⟩

/-- Strict no-lost-tokens validation on the candidate clone. -/
def anchorStrictValidation : RustAnchor :=
  ⟨"src/state/supply/supply_validation.rs", 59, 137,
    "strict no-lost-tokens validation", "validate_no_lost_tokens"⟩

/-- Global supply adjustment, capture, and owner recompute. -/
def anchorSupplyTracking : RustAnchor :=
  ⟨"src/state/supply/supply_tracking.rs", 38, 140,
    "supply capture and owner recompute", "capture_supply_changed"⟩

/-- All included anchors. -/
def rustAnchors : List RustAnchor :=
  [ anchorEntryGuards, anchorValidatedWrapper, anchorNativeDelta, anchorGasSelection,
    anchorOwnerStatePass, anchorTreasuryPhase, anchorObjectPasses, anchorGasObjectPass,
    anchorRecompute, anchorLockedAndFlush, anchorNonSupplyTail, anchorSnapshotHelpers,
    anchorPhaseHelpers, anchorSnapshotRecords, anchorTreasuryHelpers, anchorBalanceProbes,
    anchorClockPredicates, anchorValidation, anchorSupplyStore, anchorStrictValidation,
    anchorSupplyTracking ]

theorem rustAnchors_wellFormed : ∀ a ∈ rustAnchors, a.first ≤ a.last := by
  decide

/-- Batch-burn eligibility gates and the rejected-extras check. -/
def anchorBatchBurnEligibility : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 667, 698,
    "batch-burn entry and structural eligibility gates",
    "try_apply_owned_native_burn_batch_without_supply_validation"⟩

/-- Checked owner-delta and supply-delta fold in the batch fast path. -/
def anchorBatchBurnDeltas : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 700, 770,
    "batch-burn canonical gas, debit checks and checked delta folds",
    "Native owned batch supply delta overflow"⟩

/-- The positive-delta rejection and single checked burn of total and cache. -/
def anchorBatchBurnSupply : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 783, 817,
    "batch-burn net-delta gate, total burn and visible-supply burn",
    "let burn_amount"⟩

/-- Owner balance writes, object writes, index and access-version tail. -/
def anchorBatchBurnCommit : RustAnchor :=
  ⟨"src/state/apply/mod.rs", 819, 856,
    "batch-burn owner recompute, object writes and access versions",
    "advance_access_versions"⟩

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
  | cachedGate

/-- Anchor attached to each mirrored phase. -/
def phaseAnchor : RustPhase → RustAnchor
  | .entryGuards => anchorEntryGuards
  | .validatedWrapper => anchorValidatedWrapper
  | .nativeDeltaFold => anchorNativeDelta
  | .nativeTotalWrite => anchorNativeDelta
  | .ownerStatePass => anchorOwnerStatePass
  | .treasuryCapWrite => anchorTreasuryPhase
  | .objectPasses => anchorObjectPasses
  | .gasObjectPass => anchorGasObjectPass
  | .recomputeOwners => anchorRecompute
  | .objectLockedInventory => anchorLockedAndFlush
  | .nonSupplyTail => anchorNonSupplyTail
  | .canonicalVisibleCache => anchorStrictValidation
  | .cachedGate => anchorValidation

/-- Phase anchors are a subset of the declared anchor list. -/
theorem phaseAnchor_mem_rustAnchors (p : RustPhase) : phaseAnchor p ∈ rustAnchors := by
  cases p <;> simp [phaseAnchor, rustAnchors]

/-! ## Object-decoded locked values and tracked set -/

/-- Mirror of one embedded `Coin<T>`/`Balance<T>` value decoded from holder
object bytes by `decode_locked_values` (`state/supply/supply_balances.rs:285`). -/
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
computed by `compute_object_supply_inventory()` (`supply_balances.rs:144`). -/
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

/-- Supply-relevant Rust state with the finite inputs Rust uses to derive
`tracked_fungible_token_types` kept explicit. -/
structure RustState where
  full : FullState
  embeddedValues : List EmbeddedCoinValue
  treasuryIndex : List TokenType
  walletKeys : List TokenType

/-- The `locked` function of `FullState` must be the checked embedded-value sum. -/
def RustStateWF (r : RustState) : Prop :=
  ∀ T : TokenType, r.full.locked T = embeddedSupplyOf r.embeddedValues T

/-- Mirror of Rust's derived tracked set: treasury index, wallet cache keys,
object-decoded locked token types, and the unconditional gas coin. -/
def derivedTracked (r : RustState) : List TokenType :=
  r.treasuryIndex ++ r.walletKeys ++
    r.embeddedValues.map (fun rec => rec.tokenType) ++ [gasCoin]

/-- Default address used only when reconstructing a `TreasuryCap` from the
simplified `FullState.caps` map. -/
def rustDefaultAddress : Address := ⟨"0x0"⟩

/-- View of `FullState` through the faithful `SupplyStore` shape. The owner and
token-type fields are universal placeholders; the map stores only the cap total,
which is the only field `FullState` retains. -/
def rustSupplyStoreOf (r : RustState) : SupplyStore :=
  { nativeTotal := r.full.total
    supplyKey := fun T =>
      match r.full.caps T with
      | some c => some (PersistedSupply.treasury
          { total_supply := c, owner := rustDefaultAddress, tokenType := T })
      | none => none
    supplyKeyRaw := fun _ => none
    walletCache := r.full.walletCache }

/- The corresponding `Supply.Cover.TrackedStore`, used only to identify the
derived tracked set with `Cover.trackedTokens`. -/
def coverStoreOf (r : RustState) : Supply.Cover.TrackedStore :=
  { store := rustSupplyStoreOf r
    treasuryIndex := r.treasuryIndex
    walletKeys := r.walletKeys
    lockedKeys := r.embeddedValues.map (fun rec => rec.tokenType) }

theorem derivedTracked_eq_coverTracked (r : RustState) :
    derivedTracked r = Supply.Cover.trackedTokens (coverStoreOf r) := by
  rfl

theorem gasCoin_mem_derivedTracked (r : RustState) : gasCoin ∈ derivedTracked r := by
  simp [derivedTracked]

theorem derivedTracked_mono {r r' : RustState}
    (hidx : List.Subset r.treasuryIndex r'.treasuryIndex)
    (hw : List.Subset r.walletKeys r'.walletKeys)
    (hl : List.Subset (r.embeddedValues.map (fun rec => rec.tokenType))
      (r'.embeddedValues.map (fun rec => rec.tokenType))) :
    List.Subset (derivedTracked r) (derivedTracked r') := by
  rw [derivedTracked_eq_coverTracked, derivedTracked_eq_coverTracked]
  exact Supply.Cover.trackedTokens_mono hidx hw hl

/-! ## Mirrored phase functions

Each definition below is an alias of the corresponding already-proved
`FullApplyProof` phase. The anchor in the doc comment records the Rust range;
the alias body records the exact Lean transition used by the proof. -/

/-- @rust_mirror `mod.rs:87-131` checked delta fold and native total write. -/
def rustNativeDeltaFold (s : FullState) (cs : ChangeSetModel) : Option FullState :=
  applyNativePhase s cs.ownerDeltas

/-- @rust_mirror `apply_treasury.rs:9-31`, `mod.rs:258-272`, `mod.rs:408-413`. -/
def rustTreasuryCapWrite (s : FullState) (cs : ChangeSetModel) : FullState :=
  writeCaps s cs.capWrites

/-- @rust_mirror `mod.rs:315-355`, `mod.rs:454-559`. -/
def rustGasObjectPass (s : FullState) (cs : ChangeSetModel) : Option FullState :=
  applyGasOption s cs.gas

/-- @rust_mirror `supply_balances.rs:144-311`, `mod.rs:105`. -/
def rustObjectLockedInventory (before after : FullState) (cs : ChangeSetModel) :
    Option (TokenType → Nat) :=
  reconcileAll before after cs.tracked

/-- @rust_mirror `mod.rs:562-567`, `mod.rs:632-642`. -/
def rustNonSupplyPass (s : FullState) (cs : ChangeSetModel) : FullState :=
  applyNonSupply s cs

/-- @rust_mirror `supply_balances.rs:625-630`, `apply/mod.rs:105`. -/
def rustCanonicalVisibleCache (s : FullState) (cs : ChangeSetModel) : FullState :=
  applyCanonicalVisibleCache s cs.nativeIndexVisible

/-- @rust_mirror `supply_validation.rs:54-75`, `supply_validation.rs:129-150`. -/
def rustCachedGate (s : FullState) (cs : ChangeSetModel) : Bool :=
  fullGate s cs.tracked

/-- @rust_mirror `supply_validation.rs:54-75` per-token bound. -/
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

theorem rustCachedGate_eq (s : FullState) (cs : ChangeSetModel) :
    rustCachedGate s cs = fullGate s cs.tracked := rfl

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
theorem rustCachedGate_sound_of_derived {r : RustState} {cs : ChangeSetModel}
    (htr : cs.tracked = derivedTracked r)
    (hg : rustCachedGate r.full cs = true) :
    fullBound r.full (derivedTracked r) := by
  rw [rustCachedGate_eq] at hg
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
      if rustCachedGate s' cs then some s' else none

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
