# Parallel execution (Block-STM)

## Sub-features

- Speculative parallel execution with per-tx version deltas (MVCC)
- Read-version validation: `(writer index, generation)` per observed key
- Dependency-aware invalidation (changed-key intersection)
- Optional adaptive estimation window (`KANARI_BLOCKSTM_ESTIMATION`,
  `KANARI_BLOCKSTM_ESTIMATION_WINDOW`)
- Serial fallback and serial retry
- Metrics: `blockstm_reexecuted_txs_total`, `blockstm_serial_retry_txs_total`
- Deterministic result: parallel output must equal strict serial execution

## How to get to it (user POV)

- Submit a block of conflicting transactions (same coin, same object, same
  dynamic field) and observe the same effects as running them one by one
- Watch re-execution counters when conflicts are high

## Driving it with verify-kanari

- `cargo test -p kanari-core --lib blockstm`
- `cargo test -p kanari-storage --lib state_view` - MVCC primitives
- `cargo test -p kanari-storage --lib read_versions_valid`
- `cargo test -p kanari-storage --lib reinstalled_version_after_truncate`
- `cargo test -p kanari-storage --lib reread_after_value_change`
- `cargo test -p kanari-core --lib parallel` - wave executor
- Estimation: `estimation_window_matches_whole_wave_execution` asserts the
  window is only a scheduling knob (identical results for any window)

Evidence: effects of the parallel run vs the serial run for the same block,
re-execution counters, state root after commit.

## Gotchas

- Generations are globally unique per store lifetime. Never compare only the
  writer index: a re-executed slot at the same index is a different version.
- The read log keeps the first observation per key. A second read that sees a
  different value invalidates the incarnation; do not "upgrade" the log.
- `truncate_from` + reinstall must not revive stale reads (generation counter).
- The estimation window is a performance knob only; if it ever changes results
  it is a bug.
- Serial fallback runs on the same state in order; a speculative commit must
  never be skipped or reordered by it.
- Blind writes (written keys never read) are validated against the latest
  predecessor version too.
