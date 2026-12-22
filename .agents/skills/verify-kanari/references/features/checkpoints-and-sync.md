# Checkpoints and sync

## Sub-features

- Checkpoint production: DAG vertices -> ordered txs -> execute -> effects ->
  state root -> commit
- Owned fast path (single-authority conflict-free checkpoint)
- Checkpoint apply/sync: prepare (execute or verify), root check, commit state
  + marker, metadata finalize, marker delete
- Durable commit marker and boot recovery
- Retention pruning and permanent replay index
- State root: canonical computation, `smt_status(audit=true)` comparison
- Snapshot export/import

## How to get to it (user POV)

- Produce checkpoints by submitting transactions to a validator
- Sync a fresh node from an existing one (checkpoint sync)
- Restart a node and expect the same height/root
- Enable retention and prune old history

## Driving it with verify-kanari

- `cargo test -p kanari-core --lib checkpoint` - production/apply/recovery
- `cargo test -p kanari-core --lib checkpoint_sync_round_trip_reproduces_state_root`
  (includes tampered-root rejection)
- `cargo test -p kanari-core --lib restart_recovers_checkpoint_metadata`
- `cargo test -p kanari-core --lib history_pruning`
- `cargo test -p kanari-core --lib legacy_genesis_database_is_always_refused`
- `cargo test -p kanari-e2e-tests --test chain_rpc`
- Live: `kanari_health`, `kanari_getStats`, `kanari_getSmtStatus` with
  `{"audit": true}`

Evidence: height, state root before/after, marker keys, epoch state, stored
effects, `smt_status` audit result.

## Gotchas

- Checkpoints hashed after pruning cannot be recomputed: recovery needs the
  transaction batch that pruning deletes (open finding: pruned node cannot
  restart).
- State is committed and published before sequence/prev-hash/duplicate/replay
  validation, and there is no rollback on a later failure.
- The durable marker can be overwritten by a later checkpoint if a finalize
  fails, making recovery expect the wrong sequence.
- Marker recovery does not replay the epoch advance and can overwrite newer
  epoch state.
- Custom `KANARI_GENESIS_*` addresses can never boot: the canonical genesis
  checkpoint root is compared against the custom root after the custom pair was persisted.
- RocksDB writes are not synced and `flush()` does not fsync the WAL: a power
  loss can lose an acknowledged checkpoint (the marker shares the batch).
- The commit root parameter was removed from `commit_with_raw_changes`: the
  caller must have verified the root beforehand.
