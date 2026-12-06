module

public import KanariMoveRuntime.Supply.Statement
public import KanariMoveRuntime.Supply.Proof
open KanariMoveRuntime

/-
# Kanari Move Runtime v2 — faithful model of `issued_supply_for_token`

`Statement.lean` models the check with an abstract `capOf`. The real Rust
lookup scans canonical objects:

```text
issued_supply_for_token(T):
  scan canonical objects for TreasuryCap<T>
  exactly one -> cap.total_supply
  duplicates   -> protocol error (fail closed)
  none         -> 0
```

(`state/supply/supply_store.rs:48`.) `validate_no_lost_tokens()` uses
`u64::checked_add` for `wallet_visible + object_locked`, where both sides are
derived by `compute_object_supply_inventory()` from canonical `Coin<T>` /
`Balance<T>` objects, including values decoded from holder object bytes
(`state/supply/supply_balances.rs:147`).

The `TreasuryCap<T>` object bytes are the only supply authority.
`SupplyStore` models the cap scan directly as an optional total per token,
with `none` meaning zero issued supply (never a cached hint).

* `rustTokenBound` — `checked_add` plus the two `<=` conjuncts;
* `SupplyStore.issuedSupply` — the cap total, or zero when no cap exists;
* `rustSupplyCheck` — the loop of `validate_supply_inventory`;
* `rustSupplyCheck_sound` — acceptance implies the bound for the
  authoritative total;
* `reconciled_bound` — if the wallet cache is reconciled with the canonical
  coin scan (which `validate_supply_invariants` enforces), acceptance implies
  the canonical wallet supply fits;
* `no_cap_check_zero` — a capless token can only pass with zero visible and
  zero locked supply, matching Rust's `issued.get(...).unwrap_or(0)`;
* `ofState_check_sound` — the bridge back to `SupplyInvariant` for states
  whose cap totals agree with the scanned cap objects.

The remaining modelling assumption is `hcover`: every token type with a cap
object must appear in `tracked` (in Rust the derived tracked set includes
`inventory.issued.keys()`, the visible keys, the locked keys and `GAS_COIN`).
-/

@[expose] public section

namespace KanariMoveRuntime

namespace Supply

/-- The largest `u64`, as a `Nat`. -/
def u64Max : Nat := 2 ^ 64 - 1

/-- `u64::checked_add`, modeled on `Nat`: `none` exactly on overflow. -/
def checkedAdd (a b : Nat) : Option Nat :=
  if a + b ≤ u64Max then some (a + b) else none

theorem checkedAdd_some {a b c : Nat} (h : checkedAdd a b = some c) :
    c = a + b := by
  unfold checkedAdd at h
  split at h
  · exact (Option.some.inj h).symm
  · cases h

theorem checkedAdd_none {a b : Nat} (h : u64Max < a + b) :
    checkedAdd a b = none := by
  unfold checkedAdd
  simp [Nat.not_le.mpr h]

/-- Executable mirror of `validate_token_supply_bound`: the accounted supply
is computed with checked addition, then both bounds are compared. -/
def rustTokenBound (total wallet locked : Nat) : Bool :=
  match checkedAdd wallet locked with
  | none => false
  | some accounted => decide (wallet ≤ total) && decide (accounted ≤ total)

/-- Acceptance of the per-token bound implies both inequalities, with the
accounted supply equal to `wallet + locked` (the addition did not overflow). -/
theorem rustTokenBound_sound {total wallet locked : Nat}
    (h : rustTokenBound total wallet locked = true) :
    wallet ≤ total ∧ wallet + locked ≤ total := by
  unfold rustTokenBound at h
  cases hc : checkedAdd wallet locked with
  | none => rw [hc] at h; simp at h
  | some accounted =>
      rw [hc] at h
      have hacc : accounted = wallet + locked := checkedAdd_some hc
      subst accounted
      simpa [Bool.and_eq_true] using h

/-- Completeness of the per-token bound when the addition fits in a `u64`. -/
theorem rustTokenBound_complete {total wallet locked : Nat}
    (hwallet : wallet ≤ total) (haccounted : wallet + locked ≤ total)
    (hnoOverflow : wallet + locked ≤ u64Max) :
    rustTokenBound total wallet locked = true := by
  unfold rustTokenBound
  have hc : checkedAdd wallet locked = some (wallet + locked) := by
    unfold checkedAdd
    simp [hnoOverflow]
  rw [hc]
  simp [hwallet, haccounted]

/-- Object-derived issued-supply view used by `issued_supply_for_token`.

`capSupply` is the result of scanning canonical `TreasuryCap<T>` objects:
`some c` means exactly one cap with total `c`, `none` means no cap (issued
supply zero). A duplicate cap is a protocol error in Rust and is kept outside
this total-valued view. `walletCache` is the derived visible index
(`compute_wallet_supply_index` / `inventory.visible`), never a source of issued
supply. -/
structure SupplyStore where
  /-- Native `state.total_supply` mirror (equal to the `GAS_COIN` cap total). -/
  nativeTotal : Nat
  /-- Scanned canonical `TreasuryCap<T>` total; `none` means no cap object. -/
  capSupply : TokenType → Option Nat
  /-- Derived wallet-visible supply (`inventory.visible`). -/
  walletCache : TokenType → Nat

/-- `issued_supply_for_token`: the native total for the gas coin, otherwise the
unique cap total, otherwise zero. -/
def SupplyStore.issuedSupply (s : SupplyStore) (T : TokenType) : Nat :=
  if T = gasCoin then s.nativeTotal
  else (s.capSupply T).getD 0

@[simp] theorem SupplyStore.issuedSupply_gas (s : SupplyStore) :
    s.issuedSupply gasCoin = s.nativeTotal := by
  simp [SupplyStore.issuedSupply]

theorem SupplyStore.issuedSupply_of_cap {s : SupplyStore} {T : TokenType}
    {v : Nat} (hT : T ≠ gasCoin) (h : s.capSupply T = some v) :
    s.issuedSupply T = v := by
  simp [SupplyStore.issuedSupply, hT, h]

/-- With no cap object the runtime reports zero issued supply. -/
theorem SupplyStore.issuedSupply_no_cap {s : SupplyStore} {T : TokenType}
    (hT : T ≠ gasCoin) (h : s.capSupply T = none) :
    s.issuedSupply T = 0 := by
  simp [SupplyStore.issuedSupply, hT, h]

/-- Mirror of `validate_supply_inventory`: for every tracked token, compute the
accounted supply with checked addition and compare both bounds against
`issued_supply_for_token`. -/
def rustSupplyCheck (s : SupplyStore) (locked : TokenType → Nat)
    (tracked : List TokenType) : Bool :=
  tracked.all fun T =>
    match checkedAdd (s.walletCache T) (locked T) with
    | none => false
    | some accounted =>
      decide (s.walletCache T ≤ s.issuedSupply T) &&
        decide (accounted ≤ s.issuedSupply T)

/-- **Soundness of the faithful checker.** If `rustSupplyCheck` accepts
and `T` is tracked, the cached wallet supply and the accounted supply both fit
inside `issuedSupply T`. -/
theorem rustSupplyCheck_sound {s : SupplyStore} {locked : TokenType → Nat}
    {tracked : List TokenType} {T : TokenType}
    (h : rustSupplyCheck s locked tracked = true) (hT : T ∈ tracked) :
    s.walletCache T ≤ s.issuedSupply T ∧
      s.walletCache T + locked T ≤ s.issuedSupply T := by
  have hall := List.all_eq_true.mp h T hT
  change (match checkedAdd (s.walletCache T) (locked T) with
    | none => false
    | some accounted =>
      decide (s.walletCache T ≤ s.issuedSupply T) &&
        decide (accounted ≤ s.issuedSupply T)) = true at hall
  cases hc : checkedAdd (s.walletCache T) (locked T) with
  | none => rw [hc] at hall; simp at hall
  | some accounted =>
      rw [hc] at hall
      have hacc : accounted = s.walletCache T + locked T := checkedAdd_some hc
      subst accounted
      simpa [Bool.and_eq_true] using hall

/-- Acceptance also rules out an accounted-supply overflow, because the
accounted supply is bounded by a `u64` total. -/
theorem rustSupplyCheck_no_overflow {s : SupplyStore} {locked : TokenType → Nat}
    {tracked : List TokenType} {T : TokenType}
    (h : rustSupplyCheck s locked tracked = true) (hT : T ∈ tracked)
    (hTotal : s.issuedSupply T ≤ u64Max) :
    s.walletCache T + locked T ≤ u64Max := by
  have hs := rustSupplyCheck_sound h hT
  omega

/-- **Bridge to canonical balances.** `validate_supply_invariants` reconciles
the cached wallet supply with the canonical scan of owned coin objects
(`compute_wallet_supply_index`). Under that reconciliation, acceptance of the
fast check bounds the *canonical* wallet supply, not just the cache. -/
theorem reconciled_bound {s : SupplyStore} {locked : TokenType → Nat}
    {tracked : List TokenType} {coins : List Coin} {T : TokenType}
    (h : rustSupplyCheck s locked tracked = true) (hT : T ∈ tracked)
    (hrecon : s.walletCache T = coinSupplyOf coins T) :
    coinSupplyOf coins T ≤ s.issuedSupply T ∧
      coinSupplyOf coins T + locked T ≤ s.issuedSupply T := by
  have hs := rustSupplyCheck_sound h hT
  rw [← hrecon]
  exact hs

/-- **A missing cap means zero issued supply.** The current runtime reads the
cap total with `unwrap_or(0)`, so a capless token can only pass the bound when
both its visible and locked supply are zero. -/
theorem no_cap_check_zero {s : SupplyStore} {locked : TokenType → Nat}
    {T : TokenType} (hT : T ≠ gasCoin) (h : s.capSupply T = none)
    (hcheck : rustTokenBound (s.issuedSupply T) (s.walletCache T) (locked T) = true) :
    s.walletCache T = 0 ∧ locked T = 0 := by
  have hbound := rustTokenBound_sound hcheck
  rw [SupplyStore.issuedSupply_no_cap hT h] at hbound
  have hsum : s.walletCache T + locked T = 0 := Nat.le_zero.mp hbound.2
  exact Nat.add_eq_zero_iff.mp hsum

/-! ## Bridge back to the concrete `SupplyInvariant` -/

/-- The concrete state viewed through the faithful store model: the cap scan
for `T` is the cap that `capOf` selects, and the wallet cache is the canonical
coin scan. -/
def SupplyStore.ofState (st : State) (capOf : TokenType → Option TreasuryCap)
    (coins : List Coin) : SupplyStore where
  nativeTotal :=
    match capOf gasCoin with
    | some cap => st.capTotal cap
    | none => 0
  capSupply := fun T => (capOf T).map (fun cap => cap.total_supply)
  walletCache := fun T => coinSupplyOf coins T

theorem SupplyStore.ofState_issuedSupply_gas {st : State}
    {capOf : TokenType → Option TreasuryCap} {coins : List Coin}
    {cap : TreasuryCap} (hc : capOf gasCoin = some cap) :
    (SupplyStore.ofState st capOf coins).issuedSupply gasCoin = totalSupply st cap := by
  simp [SupplyStore.issuedSupply, SupplyStore.ofState, hc, totalSupply]

theorem SupplyStore.ofState_issuedSupply {st : State}
    {capOf : TokenType → Option TreasuryCap} {coins : List Coin}
    {T : TokenType} {cap : TreasuryCap}
    (hc : capOf T = some cap) (hT : T ≠ gasCoin) :
    (SupplyStore.ofState st capOf coins).issuedSupply T = cap.total_supply := by
  exact SupplyStore.issuedSupply_of_cap hT (by simp [SupplyStore.ofState, hc])

/-- **Faithful checker soundness for concrete states.** If the real lookup
returns the persisted treasury cap (and the cap's `total_supply` field agrees
with the state cache `capTotal`), and `tracked` covers every capped token plus
the gas coin, then acceptance by the faithful checker implies
`SupplyInvariant`. -/
theorem ofState_check_sound {st : State} {capOf : TokenType → Option TreasuryCap}
    {coins : List Coin} {locked : TokenType → Nat} {tracked : List TokenType}
    (hcheck : rustSupplyCheck (SupplyStore.ofState st capOf coins) locked tracked = true)
    (hcover : ∀ (T : TokenType) (c : TreasuryCap), capOf T = some c → T ∈ tracked)
    (hgasMem : gasCoin ∈ tracked)
    (hconsistent : ∀ (T : TokenType) (c : TreasuryCap), capOf T = some c →
      st.capTotal c = c.total_supply) :
    SupplyInvariant st coins capOf := by
  intro T c hc
  have hmem : T ∈ tracked := by
    by_cases hT : T = gasCoin
    · simpa [hT] using hgasMem
    · exact hcover T c hc
  have hsound := rustSupplyCheck_sound hcheck hmem
  have hi : (SupplyStore.ofState st capOf coins).issuedSupply T = totalSupply st c := by
    by_cases hT : T = gasCoin
    · subst T
      exact SupplyStore.ofState_issuedSupply_gas hc
    · rw [SupplyStore.ofState_issuedSupply hc hT, totalSupply, hconsistent T c hc]
  rw [hi] at hsound
  have hw : (SupplyStore.ofState st capOf coins).walletCache T = coinSupplyOf coins T := rfl
  rw [hw] at hsound
  simpa [walletVisibleSupply] using hsound.1

end Supply

end KanariMoveRuntime
