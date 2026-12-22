# Kanari feature map

Behavior-level inventory of Kanari, organized around the Sui-parity surface.
Agents use this map to decide what to drive and what evidence counts; humans
use it as a regression checklist.

One file per area, shared conventions here.

## Baseline preconditions

- Build first: `cargo build -p kanari-node` (debug binary is used by the node scripts).
- Persistent tests use temp dirs; never point a test at a real data dir.
- The RPC requires `Authorization: Bearer $env:KANARI_RPC_AUTH_TOKEN` when
  `KANARI_RPC_AUTH_TOKEN` is set, and it is POST-only JSON-RPC.
- Do not disable safety checks (env bypasses, `deny` filters) to reach a path.
- Tests must not read the operator's environment implicitly: pass explicit
  values (`create_router_with_auth_token(state, None)` etc.).
- A path that is unreachable must be named with the reason (OS, network,
  funding, feature gate) and the closest real path covered instead.

## Proof and skip reporting

For a fix or feature, the relevant feature file defines the coverage set.

- Exercise every reachable entry point, mode, and the success, error, empty
  and persistence paths the change can affect.
- Record the action and the final observable state.
- Mocks count only behind the same production boundary an unavailable
  external dependency would use. They never count when they skip the Move VM,
  an RPC, persistence, or the code under test.
- When a path is unreachable, name it and cover the closest real path.

## Full sweep

Walk this map top to bottom for a broad regression, then run
`cargo check --workspace --all-targets` and the targeted crate suites.

## Index

### Object model
- [object-model](object-model.md): ownership kinds, closed ownership, UID/ID,
  versions, digests, linearity, wrapping.
- [dynamic-fields](dynamic-fields.md): dynamic fields, DOF child lifecycle,
  abort codes, index invariants.

### Execution
- [programmable-transactions](programmable-transactions.md): PTB commands,
  argument resolution, gas coin, return materialization, linearity.
- [parallel-execution](parallel-execution.md): Block-STM, MVCC, read-log
  validation, deterministic replay.
- [gas-and-supply](gas-and-supply.md): gas meter, settlement, rebates, supply
  inventory, treasury caps.

### Chain
- [checkpoints-and-sync](checkpoints-and-sync.md): checkpoint production and
  apply, state root, sync, pruning, recovery.
- [consensus](consensus.md): DAG vertices, Mysticeti, multi-node cluster,
  authority/peer mapping, WAL.

### Interface
- [rpc-api](rpc-api.md): JSON-RPC server, auth, paging, expensive endpoints.
- [zklogin-auth](zklogin-auth.md): zkLogin policy, salt service, proving key.

### Framework
- [treasury-governance-kiosk](treasury-governance-kiosk.md): TreasuryCap, USD
  faucet, governance, kiosk, transfer policy.
