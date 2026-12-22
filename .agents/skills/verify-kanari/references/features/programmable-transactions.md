# Programmable transactions (PTB)

## Sub-features

- Commands: `MoveCall`, `TransferObjects`, `SplitCoins`, `MergeCoins`,
  `MakeMoveVec`, `Publish`, `Upgrade`
- Args: `Pure`, `Input`, `GasCoin`, `Result`, `NestedResult`, `CreatedObject`
- Tx-level object inputs attached to the first command that references them
- Per-command working state; the final changeset is merged and compacted
- Return-value handling: returned coins are materialized, other returned
  objects must be materializable or the command aborts
- Linearity: objects consumed by value cannot be referenced again
- Gas coin: splittable/mergeable, must still cover the fee when the block ends

## How to get to it (user POV)

- Build a block with `kanari move call` / the wallet / `PtbBuilder`
- Reference a tx-level input, a previous command's result, a nested element, or
  a created object
- Pay gas with a coin that is also a mutable Move input

## Driving it with verify-kanari

- `cargo test -p kanari-core --lib programmable_` - full PTB suite
- `cargo test -p kanari-adapter` - adapter-level tests
- `cargo test -p kanari-types --lib ptb_builder` - builder index remapping,
  dedup, split handles
- `cargo test -p kanari-core --lib wrapping_an_object_removes_it_from_top_level_state`
- e2e chain: `cargo test -p kanari-e2e-tests --test chain_rpc`

Evidence: per-command changesets, the merged changeset, stored object
versions/owners, gas coin balance, effects.

## Gotchas

- `Input(i)` is a position in the flattened per-command input union
  (first-reference order) at execution, while the builder registers inputs in
  registration order. `PtbBuilder::build` remaps indices; hand-built commands
  that bypass the builder can still misbind objects.
- `PtbBuilderArg::Object` registers a per-command input too, shifting union
  positions. Do not assume `Input(i) == union[i]` for manually constructed
  commands.
- A PTB's declared input refs are pinned against block-start state once; the
  per-command refresh afterwards exists for in-block reuse only.
- Splitting/merging the gas coin is allowed, but the final gas coin balance
  must cover the fee - the block is rejected otherwise (apply would fail the
  whole checkpoint).
- Returned object values whose first 32 bytes match an existing object are
  treated as that object; compound returns like `(address, u64)` can be
  truncated by this heuristic (open finding).
- Coin materialization budget accounts for net debits of pre-existing coins,
  including coins consumed by value (into_balance / merge sources).
- Linearity: transfer/merge/split consume; MoveCall may take the same object
  mutably in several commands.
