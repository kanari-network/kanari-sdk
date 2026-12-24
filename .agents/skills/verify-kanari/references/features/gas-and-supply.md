# Gas and supply

## Sub-features

- Gas meter: budget, consumption per operation, refund of unused gas
- Gas settlement: DAO fee coin, gas-object debit, per-coin unit price
- Storage cost and rebate
- Supply inventory: issued, visible (wallet), object-locked, accounted
- Treasury caps: `TreasuryCap<T>` total supply vs object inventory
- Holder index and per-token supply summaries
- Supply validation: `validate_supply_invariants`,
  `validate_no_lost_tokens(_cached)`

## How to get to it (user POV)

- Send a transaction and look at the fee charged and the DAO credit
- Mint/burn through a `TreasuryCap`
- Lock coins in a dynamic field or DOF and watch visible vs locked supply
- Query `kanari_listTokens` / `kanari_getTokenBalance`

## Driving it with verify-kanari

- `cargo test -p kanari-move-runtime-v2 --lib supply`
- `cargo test -p kanari-move-runtime-v2 --lib gas`
- `cargo test -p kanari-move-runtime-v2 --lib native_burn`
- `cargo test -p kanari-core --lib supply`
- `cargo test -p kanari-types --lib gas`
- End-to-end: run a transfer on the cluster and compare
  `kanari_getStats.total_supply` before/after (must be unchanged).

Evidence: fee charged, DAO coin, gas object before/after, cap object,
inventory fields, `validate_no_lost_tokens()` result.

## Gotchas

- The fee can be minted from the owner-wide balance while the debit targets one
  gas object: a dust gas object plus a second funded coin can pass the
  pre-check and then fail at apply.
- PTB native commands can spend the gas coin; the block must end with enough
  balance for the fee.
- Gas price is only checked `> 0` on the admission path: a huge price
  overflows the cost multiplication.
- Native-only PTBs never run the synthetic-transaction ownership check.
- Failed transactions still pay gas; the failure changeset must be buildable
  (a multiplication overflow there aborts the checkpoint).
- Native transfer/burn fast paths charge a flat fee and skip storage/VM
  metering, unlike the generic path.
- Storage fee is denominated in Mist but charged in the settlement coin's base
  units.
- Supply invariant violations fail fast in both legacy v1 and v2 runtimes;
  there is no environment override.
