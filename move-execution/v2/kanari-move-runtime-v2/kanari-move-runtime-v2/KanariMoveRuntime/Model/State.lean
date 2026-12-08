module

public import KanariMoveRuntime.Model.Balance
public import KanariMoveRuntime.Model.Treasury

/-!
# Kanari Move Runtime v2 — state model

Trusted core: the runtime's object-derived supply bookkeeping
(`crates/kanari-move-runtime-v2/src/state/supply/`, `state/apply/mod.rs`).

`State` captures what `validate_supply_inventory` reads:

- `tokenSupplies : TokenType → Nat` — wallet-visible supply derived from
  canonical `Coin<T>` / `Balance<T>` objects (`inventory.visible`); no owner
  ledger is maintained.
- `capTotal : TreasuryCap → Nat` — treasury-cap total supply per scanned cap.

`capTotal` is authoritative for the check (`totalSupply` in
`Supply/Statement.lean`); `tokenSupplies` is a derived observation. The proven
invariant only depends on `capTotal` and the coin list.

The supply invariant (in `Supply/Statement.lean`) is:

    ∀ T, wallet_visible_supply(T) ≤ total_supply(T)

where `wallet_visible_supply(T)` is the sum of `Coin` balances and
`total_supply(T)` is the scanned treasury-cap total. This is what
`validate_supply_inventory` checks in `validate_token_supply_bound`.
-/

@[expose] public section

namespace KanariMoveRuntime

/-- The runtime's supply-relevant state projection.
- `tokenSupplies` maps each token type to the object-derived visible supply
  (`inventory.visible`).
- `capTotal` maps each treasury cap to its `total_supply` field. -/
structure State where
  /-- Object-derived wallet-visible supply per token type. -/
  tokenSupplies : TokenType → Nat
  /-- Treasury-cap total supply per cap. -/
  capTotal : TreasuryCap → Nat

/-- Overwrite the cached total supply of `cap`. This mirrors replacing the
`total_supply` field of the shared treasury-cap object. -/
def State.setCapTotal (st : State) (cap : TreasuryCap) (total : Nat) : State :=
  { st with capTotal := fun c => if c = cap then total else st.capTotal c }

/-- Cache the effect of `0x2::coin::mint<T>(cap, amount)` on `state.capTotal`
(the authoritative `TreasuryCap<T>.total_supply` is incremented by `amount`). -/
def State.mintCap (st : State) (cap : TreasuryCap) (amount : Nat) : State :=
  st.setCapTotal cap (st.capTotal cap + amount)

/-- Cache the effect of `0x2::coin::burn<T>(cap, amount)` on `state.capTotal`
(the authoritative `TreasuryCap<T>.total_supply` is decremented by `amount`). -/
def State.burnCap (st : State) (cap : TreasuryCap) (amount : Nat) : State :=
  st.setCapTotal cap (st.capTotal cap - amount)

@[simp] theorem State.mintCap_self (st : State) (cap : TreasuryCap) (amount : Nat) :
    (st.mintCap cap amount).capTotal cap = st.capTotal cap + amount := by
  simp [State.mintCap, State.setCapTotal]

@[simp] theorem State.mintCap_other (st : State) (cap other : TreasuryCap)
    (amount : Nat) (h : other ≠ cap) :
    (st.mintCap cap amount).capTotal other = st.capTotal other := by
  simp [State.mintCap, State.setCapTotal, h]

@[simp] theorem State.burnCap_self (st : State) (cap : TreasuryCap) (amount : Nat) :
    (st.burnCap cap amount).capTotal cap = st.capTotal cap - amount := by
  simp [State.burnCap, State.setCapTotal]

@[simp] theorem State.burnCap_other (st : State) (cap other : TreasuryCap)
    (amount : Nat) (h : other ≠ cap) :
    (st.burnCap cap amount).capTotal other = st.capTotal other := by
  simp [State.burnCap, State.setCapTotal, h]

end KanariMoveRuntime
