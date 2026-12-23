# Framework Upgrades (kanari-system / move-stdlib)

How to ship a Move framework change (new module, new native, changed
signature).

## No legacy compatibility mode

On startup every node compares the framework bytecode on disk against:

1. the framework bytecode compiled into the running binary, and
2. the modules already stored in its database
   (`save_framework_modules` in
   `move-execution/v2/kanari-move-runtime-v2/src/move_runtime/load_system_modules/framework.rs`).

Disk artifacts must match the binary's embedded set. The database check then
runs Move's `Compatibility::full_check`:

- adding a `public fun` / new module / new native: **compatible**, boots fine
- changing an existing struct layout or function signature: **incompatible**,
  startup fails with `Incompatible ... upgrade` and refuses to continue

There is deliberately **no environment override** and no legacy execution
mode. A silent native swap or a replayed old layout would fork the network or
hide a state-root divergence.

## Upgrade procedure

1. Rebuild the framework bundles and the node from the same commit:

   ```powershell
   cargo test -p kanari-framework-builder
   cargo build -p kanari-node
   ```

2. Stop all running nodes.
3. If the change is compatibility-breaking, start from a fresh database (or a
   snapshot taken with the new binary's genesis). Do not reuse the old data
   directory.
4. Start all validators together and verify they report the same height,
   transaction count, and state root.

## When a reset is required

- any incompatible framework layout/signature change
- genesis / address layout changes (`0x1`, `0x2` reassigned)
- state-root divergence across nodes (mixed old/new binaries in one round)
- consensus key rotation without shared `consensus-public-keys.json`

Use the explicit reset flags (never the default):

```powershell
.\setup-multi-node.ps1 -NodeCount 4 -Network devnet -ResetSourceData -ResetReplicaData -ResetConsensusKeys
```

Without any flag, the script **refuses** to boot on reused data.

## Checklist for framework PRs

- [ ] `move test` green for the touched package
      (`cargo run -p kanari -- move test` in the package dir)
- [ ] `cargo test -p kanari-framework-builder` (regenerates bundles)
- [ ] Note in the PR whether the change is compatibility-breaking
- [ ] If breaking: plan a coordinated reset/upgrade window; there is no
      override to enable at runtime
