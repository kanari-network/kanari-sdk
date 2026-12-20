# Versioned Object Storage (Sui-inspired) - Design Proposal

Status: proposal only. No runtime behavior is changed by this document.

## Problem

Current storage keys objects as `object:{id}` and overwrites in place:

- no object history / MVCC snapshots,
- last-writer-wins across concurrent store instances,
- startup must scan every object to rebuild the cache,
- deletes are destructive,
- the DB grows without pruning.

Sui keys objects as `(ObjectID, Version)` immutable entries with rebuildable
derived indexes. This document plans the same direction here without breaking
the existing fail-closed guarantees.

## Target model

- Object key: `object:{id}:{version_be}` (immutable once written).
- Latest-version pointer: `object_latest:{id}` -> version (updated in the same
  atomic write batch as the new object entry).
- Deletes write a tombstone entry instead of removing history.
- Derived indexes (`object_index`, `owned_objects:*`, ...) stay rebuildable;
  their persistence is optional and must never be authority.
- Readers that need isolation pin a version (or the latest pointer) and read
  immutable entries.

## Phases

1. **Additive write path**: write both `object:{id}` (current format) and
   `object:{id}:{version}` + latest pointer. No reader changes; old DBs keep
   working; new entries are recoverable.
2. **Reader switch**: `get_object` resolves the latest pointer, falling back
   to the legacy key when absent. Keep fail-closed on malformed/missing.
3. **Migration**: one-time backfill of versioned entries from legacy records
   under a layout marker written in the same batch (same pattern as
   `movedb::initialize_sharded_layout`).
4. **Cleanup**: stop writing the legacy key after the marker is set; keep
   reading it until the next breaking release.
5. **Pruning/epoch storage**: epoch-indexed retention and an accumulator for
   old versions (only after 1-4 are stable in production).

## Invariants to keep (fail-closed)

- A versioned entry, once written, is never mutated.
- The latest pointer must reference an existing versioned entry.
- Index entries are derived; readers recompute from objects on mismatch.
- Malformed records abort startup; no silent repair.

## Risks

- DB size growth until pruning exists (phase 5).
- Root format impact: the canonical root keep-set must be decided explicitly
  (latest-only vs all versions) - a consensus decision, not an implementation
  detail.
- Every object access path (Move VM state, changesets, RPC, zkLogin) must be
  migrated and tested; this is a multi-week change with required resync of
  existing databases at the breaking step.
