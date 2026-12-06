# Object/Gas Ref Boundary Audit (practical)

## Scope

This note records the current enforced contract for object refs and gas refs, and the evidence/tests added.
It is **not** a formal refinement proof of Rust engine/RPC/consensus/storage/crypto.

## Enforced contract (shared objects)

- Shared object refs must carry `version = initial_shared_version`.
- Shared object refs must carry `digest = current stored object digest`.
- Enforced in:
  - Engine admission: `crates/kanari-core/src/engine.rs` (`validate_transaction_object_access`)
  - RPC state-match: `crates/kanari-rpc-server/src/transaction/validation.rs` (`validate_object_inputs_match_state`)
  - RPC shape (non-view shared): `validate_object_inputs_and_gas_mode` requires initial version + digest
  - RPC view shape: `validate_view_object_inputs` requires full ref
  - Runtime load/view: `move-execution/v2/kanari-move-runtime-v2/src/move_runtime/mod.rs` (`load_object_by_ref_checked`) (Lean model exists)
  - Constructors: `crates/kanari/src/command/rpc_helpers/mod.rs`, `crates/kanari/src/command/client_cli/view.rs`, `crates/kanari/src/command/client_cli/fanout.rs`, `crates/kanari/src/command/gas_and_coin_selection/mod.rs`, `crates/kanari-rpc-server/src/transaction/object_inputs.rs`

## Gas payment refs

- Engine validates gas payment owner/type/version/digest and overlap rules.
- RPC submit path now also validates gas payment ref matches current state (`validate_gas_payment_match_state`).

## Evidence (executed)

- `cargo test -p kanari-core --lib` => 224 passed, 0 failed, 2 ignored
- `cargo test -p kanari-rpc-server --lib` (skip 3 long-running tests) => 93 passed, 0 failed
- New negative/property tests:
  - `shared_object_ref_rejects_stale_digest_after_mutation` (core)
  - `shared_object_input_rejects_stale_digest_after_mutation` (rpc)
  - `shared_transaction_input_rejects_empty_digest_at_shape` (rpc)
  - `gas_payment_rejects_stale_state_ref` (rpc)
  - `ref_version_contract_property_sweep` (rpc)
  - `shared_shape_requires_initial_version_and_digest` (proptest, rpc)
  - `view_shared_shape_requires_full_ref` (proptest, rpc)
- Recovery/adversarial evidence:
  - `restart_recovers_checkpoint_metadata_from_durable_commit_marker`
  - `restarted_engine_preserves_replay_protection_and_multi_checkpoint_progress`
  - `arbitrary_byzantine_native_block_never_advances_checkpoint`
- Crash/recovery campaign harness: `scripts/crash_recovery_campaign.ps1`

## Remaining gaps (not closed by this note)

- True crash-fault injection (process kill/fs fault) across commit/checkpoint/marker boundaries.
- Broad fuzz/property campaign across bytecode/runtime/RPC parser/object-ref combinations.
- Formal refinement proof / full crypto domain-separation audit.
