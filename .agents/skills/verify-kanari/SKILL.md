---
name: verify-kanari
description: Verify a Kanari change end-to-end (engine, Move runtime, RPC, node) by driving the real code paths and collecting evidence. Use before declaring a bug fix or feature done.
---

# Verify Kanari

Adapted from Lauren Tan's (@poteto) `verification-skill-example`
(github.com/poteto/verification-skill-example, private reference).

Verify a change in this repo by driving the real paths and showing evidence a
skeptical reviewer would accept - not "look, it compiles".

## Pick a flow

1. Match the change to one or more files in
   [`references/features/`](references/features/). Start there: each file lists
   what exists, how a user reaches it, how to drive it, and what usually lies.
2. Build what you changed: `cargo build -p kanari-node` (or `cargo check
   --workspace --all-targets` while iterating).
3. Drive every reachable entry point the change can affect - success, error,
   empty and persistence paths.
4. Capture evidence (test output, RPC response, state root, events, DB rows).
5. For a broad sweep, walk `references/features/README.md` top to bottom.

## Proof bar

- Exercise the production path, not a private helper that skips validation.
  Mocks count only at the same boundary an unavailable external dependency
  would use - never to skip the renderer, an RPC, persistence, or the tool path
  under test.
- Show the trigger and the stable end state in the same evidence.
- Verify side effects, not just return values: state root, object counters,
  supply inventory, events, index lists, persisted rows.
- Run the targeted test suite, not only the new test:
  `cargo test -p <crate> <filter>`.
- If a path is unreachable (needs Linux/WSL, needs a funded account, needs
  another network), name it, say why, and cover the closest real path left.

## Driving conventions

- Engine-level: `cargo test -p kanari-core --lib <filter>` (checkpoint,
  blockstm, programmable_, owned, wrapping...).
- Move runtime: `cargo test -p kanari-move-runtime-v2 --lib <filter>`, plus the
  integration tests under `move-execution/v2/kanari-move-runtime-v2/tests/`.
- RPC: start the node (see `rpc-api.md`), then
  `curl.exe -s -X POST http://127.0.0.1:19001 -H "Content-Type: application/json"
  -H "Authorization: Bearer $env:KANARI_RPC_AUTH_TOKEN" -d '{...}'`.
  JSON-RPC is POST-only; a browser GET is not a valid check.
- Multi-node: `crates/kanari-node/scripts/setup-multi-node.ps1` +
  `start-node.ps1` (see `consensus.md`).
- Never disable a safety check to make a path reachable. If a guard blocks
  you, that is a finding, not an obstacle.
- Tests must not depend on the operator's environment (e.g. a globally set
  `KANARI_RPC_AUTH_TOKEN`); use the explicit test constructors.

## Feature map

The behavior inventory lives in [`references/features/`](references/features/).
Every file uses the same four H2s:

1. `Sub-features`
2. `How to get to it (user POV)`
3. `Driving it with verify-kanari`
4. `Gotchas`
