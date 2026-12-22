# Consensus (DAG / Mysticeti)

## Sub-features

- Mysticeti DAG: block receive/validate/store (WAL), commit rule, leader
  linearization, sub-DAG -> checkpoint
- Authority mapping and committee construction
- WAL replay and recovery
- Multi-node cluster scripts
- Peer-authority admission mapping
- Epoch committee rotation

## How to get to it (user POV)

- Start a 3-validator cluster and watch checkpoints advance
- Restart a validator and expect it to recover its DAG state
- Change the authority set / committee and expect a clean reconfiguration

## Driving it with verify-kanari

- Single crate: `cd crates\mysticeti; cargo test -p dag` (56 tests)
- Kanari bridge: `cargo test -p kanari-core --lib dag`
- Cluster:
  ```powershell
  crates/kanari-node/scripts/setup-multi-node.ps1 -NodeCount 3 -Network devnet -AllowReuseData
  # or per node:
  crates/kanari-node/scripts/start-node.ps1 -NodeId 1 -Network devnet -Authorities "0x1,0x2,0x3" ...
  ```
  Run nodes from long-lived background shells; processes spawned by a
  short-lived command die with it.
- Health: `kanari_health` on 19001/19011/19021 (bearer token when configured)

Evidence: checkpoint height advancing on all nodes, matching state roots,
WAL presence, recovery logs.

## Gotchas

- The WAL carries no committee fingerprint: a WAL written under another
  committee (or another authority order) is rejected by authority range only.
  Reordering the authorities list changes every node's index.
- A torn WAL tail is not truncated on open: it can be skipped or panic on the
  next replay.
- `Core::open` panics when the WAL has pending entries but no own-block record.
- The Kanari bridge opens the core with `fsync = false`: a power loss can
  rewind the committer cursor.
- Duplicate consensus public keys are accepted (one key = two authorities).
- `last_seen_by_authority` is now non-panicking, but a peer-supplied
  `SubscribeOwnFrom(u64::MAX)` still overflows `from_excluded + 1`.
- Checkpoint and DAG sync buffers are bounded by entry count, not bytes.
- Pending blocks referencing never-existing vertices are retried forever.
- The Mysticeti TCP sync network (`NetworkSyncer`/`Network`) authenticates
  peers only by source port + fixed handshake constants. The Kanari node does
  not start it (it drives `Core`/`Committer` and moves blocks over libp2p
  gossip), so this affects the replica/simulator harnesses, not the deployed
  node; the crypto layer now exposes `sign_bytes`/`verify_bytes` for a future
  signed handshake.
