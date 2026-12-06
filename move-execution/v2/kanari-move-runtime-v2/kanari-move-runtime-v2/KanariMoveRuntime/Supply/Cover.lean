module

public import KanariMoveRuntime.Supply.Store

/-!
# From `hcover` assumption to a concrete, write-path-preserved invariant

`Supply/Store.lean` states the residual precondition as an opaque function

```text
hcover : ∀ T c, capSupply T = some c → T ∈ tracked
```

This module replaces it with a **concrete database invariant** over the finite
inputs Rust uses in `tracked_fungible_token_types_from_inventory`
(`src/state/supply/supply_validation.rs:9`):

* `issuedKeys` — token types with a canonical `TreasuryCap<T>` object in the
  `ObjectSupplyInventory.issued` map;
* `visibleKeys` — keys of `inventory.visible` (canonical `Coin<T>` /
  `Balance<T>` objects);
* `lockedKeys` — token types decoded from holder object bytes;
* `gasCoin` — inserted unconditionally by Rust.

`CoverInv` says every token whose cap scan returns a total appears in that
derived set. Rust builds the tracked set directly from `issued.keys()` and
always adds the gas coin, so the invariant is maintained by construction:
writing a cap object adds its token type to `issuedKeys`, while visible and
locked values only grow the set.

Consequently `CoverInv` needs to be checked **once on the initial inventory**;
it is an inductive invariant of every normal write. Generic `move_writes` that
target `object:` / `object_index` remain the escape hatch and are covered by
`Runtime/ResidualGuards`.

No claim is made about Rust code that has not been modelled here. -/

@[expose] public section

namespace KanariMoveRuntime
namespace Supply
namespace Cover

/-- The finite inputs from which Rust derives the tracked set. -/
structure TrackedStore where
  store : SupplyStore
  issuedKeys : List TokenType
  visibleKeys : List TokenType
  lockedKeys : List TokenType

/-- Rust's derived tracked set: cap-object token types, canonical visible keys,
object-decoded locked token types, and the unconditionally inserted gas coin.
`List.all` is insensitive to order and duplicates, so a flat append is faithful
for membership. -/
def trackedTokens (v : TrackedStore) : List TokenType :=
  v.issuedKeys ++ v.visibleKeys ++ v.lockedKeys ++ [gasCoin]

/-- Every token whose cap scan returns a total is tracked. This is the concrete
replacement for the opaque `hcover` hypothesis. -/
def CoverInv (v : TrackedStore) : Prop :=
  ∀ (T : TokenType) (c : Nat),
    v.store.capSupply T = some c → T ∈ trackedTokens v

/-- The checker over the derived tracked set, with the locked map supplied
separately (Rust derives it from `compute_object_supply_inventory()`). -/
def coveredCheck (v : TrackedStore) (locked : TokenType → Nat) : Bool :=
  rustSupplyCheck v.store locked (trackedTokens v)

/-- **No opaque cover assumption needed here.** Acceptance by the checker over
the derived set bounds every token that has a cap total. -/
theorem coveredCheck_sound {v : TrackedStore} {locked : TokenType → Nat}
    (hv : CoverInv v) (hcheck : coveredCheck v locked = true)
    (T : TokenType) {c : Nat} (hc : v.store.capSupply T = some c) :
    v.store.walletCache T ≤ v.store.issuedSupply T ∧
      v.store.walletCache T + locked T ≤ v.store.issuedSupply T := by
  exact rustSupplyCheck_sound hcheck (hv T c hc)

/-- The cap scan found a treasury cap for `T`. -/
def hasCapObject (v : TrackedStore) (T : TokenType) : Bool :=
  (v.store.capSupply T).isSome

theorem hasCapObject_of_some {v : TrackedStore} {T : TokenType} {c : Nat}
    (hc : v.store.capSupply T = some c) : hasCapObject v T = true := by
  simp [hasCapObject, hc]

/-- Executable startup check. `candidates` is the finite list of token types
whose cap objects were enumerated from the initial inventory. The check accepts
only when every token with a cap total is in the derived tracked set. -/
def coverCheckStartup (v : TrackedStore) : List TokenType → Bool
  | [] => true
  | T :: Ts => (!hasCapObject v T || T ∈ trackedTokens v) && coverCheckStartup v Ts

/-- Membership witness extracted from a successful startup check. -/
theorem coverCheckStartup_mem_of_mem (v : TrackedStore) (candidates : List TokenType)
    (T : TokenType) (hcheck : coverCheckStartup v candidates = true)
    (hcand : T ∈ candidates) :
    hasCapObject v T = true → T ∈ trackedTokens v := by
  induction candidates with
  | nil => simp at hcand
  | cons U Us ih =>
      intro hpt
      simp [coverCheckStartup] at hcheck
      rcases hcheck with ⟨hUcheck, hUscheck⟩
      simp only [List.mem_cons] at hcand
      rcases hcand with hEq | hInUs
      · subst U
        simpa [hpt] using hUcheck
      · exact ih hUscheck hInUs hpt

/-- Acceptance of the startup check gives `CoverInv` without any opaque
`hcover` hypothesis, provided the candidate list is complete. -/
theorem coverCheckStartup_sound {v : TrackedStore} {candidates : List TokenType}
    (hcomplete : ∀ T, hasCapObject v T = true → T ∈ candidates)
    (hcheck : coverCheckStartup v candidates = true) : CoverInv v := by
  intro T c hc
  have hpt := hasCapObject_of_some hc
  exact coverCheckStartup_mem_of_mem v candidates T hcheck (hcomplete T hpt) hpt

/-- If each finite input only grows, the derived tracked set only grows. -/
theorem trackedTokens_mono {v w : TrackedStore}
    (hi : List.Subset v.issuedKeys w.issuedKeys)
    (hw : List.Subset v.visibleKeys w.visibleKeys)
    (hl : List.Subset v.lockedKeys w.lockedKeys) :
    List.Subset (trackedTokens v) (trackedTokens w) := by
  intro U hU
  simp only [trackedTokens, List.mem_append, List.mem_singleton] at hU ⊢
  rcases hU with ((hU | hU) | hU) | hU
  · exact Or.inl (Or.inl (Or.inl (hi hU)))
  · exact Or.inl (Or.inl (Or.inr (hw hU)))
  · exact Or.inl (Or.inr (hl hU))
  · exact Or.inr hU

/-- A treasury-cap object write: the cap scan reports its total and the token
type joins the issued keys (Rust derives `inventory.issued` from the same
canonical object pass). -/
def writeTreasuryCap (v : TrackedStore) (T : TokenType) (cap : TreasuryCap) : TrackedStore where
  store :=
    { v.store with
      capSupply := fun U =>
        if U = T then some cap.total_supply else v.store.capSupply U }
  issuedKeys := T :: v.issuedKeys
  visibleKeys := v.visibleKeys
  lockedKeys := v.lockedKeys

/-- Writing a cap through the normal path preserves `CoverInv`. -/
theorem writeTreasuryCap_preserves_CoverInv {v : TrackedStore} {T : TokenType}
    {cap : TreasuryCap} (hv : CoverInv v) : CoverInv (writeTreasuryCap v T cap) := by
  classical
  intro U cap' hU
  by_cases hUT : U = T
  · subst U
    simp [trackedTokens, writeTreasuryCap]
  · dsimp [writeTreasuryCap] at hU
    simp [hUT] at hU
    have hmem := hv U cap' hU
    exact trackedTokens_mono
      (v := v) (w := writeTreasuryCap v T cap)
      (fun U' hU' => List.mem_cons_of_mem T hU')
      (List.Subset.refl _) (List.Subset.refl _) hmem

/-- The native path writes the `GAS_COIN` cap object. Gas is in the derived set
unconditionally, and the write also records its token type in `issuedKeys`. -/
def writeNativeSupply (v : TrackedStore) (cap : TreasuryCap) : TrackedStore where
  store :=
    { v.store with
      nativeTotal := cap.total_supply
      capSupply := fun U =>
        if U = gasCoin then some cap.total_supply else v.store.capSupply U }
  issuedKeys := gasCoin :: v.issuedKeys
  visibleKeys := v.visibleKeys
  lockedKeys := v.lockedKeys

/-- The native-supply write preserves `CoverInv`. -/
theorem writeNativeSupply_preserves_CoverInv {v : TrackedStore} {cap : TreasuryCap}
    (hv : CoverInv v) : CoverInv (writeNativeSupply v cap) := by
  classical
  intro U cap' hU
  by_cases hUgas : U = gasCoin
  · subst U
    simp [trackedTokens, writeNativeSupply]
  · dsimp [writeNativeSupply] at hU
    simp [hUgas] at hU
    have hmem := hv U cap' hU
    exact trackedTokens_mono
      (v := v) (w := writeNativeSupply v cap)
      (fun U' hU' => List.mem_cons_of_mem gasCoin hU')
      (List.Subset.refl _) (List.Subset.refl _) hmem

/-- Adding a visible-index key only enlarges the derived tracked set. -/
def addVisibleKey (v : TrackedStore) (T : TokenType) : TrackedStore :=
  { v with visibleKeys := T :: v.visibleKeys }

theorem addVisibleKey_preserves_CoverInv {v : TrackedStore} {T : TokenType}
    (hv : CoverInv v) : CoverInv (addVisibleKey v T) := by
  intro U cap' hU
  have hmem := hv U cap' hU
  exact trackedTokens_mono
    (v := v) (w := addVisibleKey v T)
    (List.Subset.refl _) (fun U' hU' => List.mem_cons_of_mem T hU')
    (List.Subset.refl _) hmem

/-- Adding a locked-record token only enlarges the derived tracked set. -/
def addLockedKey (v : TrackedStore) (T : TokenType) : TrackedStore :=
  { v with lockedKeys := T :: v.lockedKeys }

theorem addLockedKey_preserves_CoverInv {v : TrackedStore} {T : TokenType}
    (hv : CoverInv v) : CoverInv (addLockedKey v T) := by
  intro U cap' hU
  have hmem := hv U cap' hU
  exact trackedTokens_mono
    (v := v) (w := addLockedKey v T)
    (List.Subset.refl _) (List.Subset.refl _)
    (fun U' hU' => List.mem_cons_of_mem T hU') hmem

end Cover
end Supply
end KanariMoveRuntime
