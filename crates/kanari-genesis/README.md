# genesis — Genesis Manifest Generator

`genesis` is a small standalone binary that generates the pinned genesis
manifest JSON files (`<network>-genesis.json`) for a Kanari deployment.

A genesis manifest is the portable identity of a chain: it pins the genesis
checkpoint hash and the genesis state root that every node of the network
must agree on. Node startup scripts (for example
`crates/kanari-node/setup-multi-node.ps1` and `start-node.ps1`) resolve the
manifest from this directory by default, and the engine validates a node's
genesis checkpoint against the manifest before serving traffic.

## What it does

For a given deployment genesis-address pair (dev wallet + DAO fee collector)
the tool:

1. Computes the genesis state root for that pair. The canonical pair uses
   the cached canonical root; a custom pair runs a fresh genesis in memory
   to derive its root (slower, startup-only cost).
2. Derives the genesis checkpoint hash from that root
   (`Checkpoint::genesis_with_state_root`).
3. Writes `<out-dir>/<network>-genesis.json` atomically (temp file + rename)
   so a crash mid-write never leaves a partial manifest behind.

The computation reuses the exact same code paths as the node engine
(`genesis_root_for_addresses` in `kanari-core`), so generated pins cannot
drift from what nodes compute at startup.

## Build and run

```powershell
# Build
cargo build -p kanari-genesis

# Regenerate all canonical manifests (run from the repo root)
cargo run -p kanari-genesis

# Or run the built binary directly
.\target\debug\genesis.exe --network devnet
```

## Options

```
Generate genesis manifest JSON files pinning the genesis checkpoint hash and state root

Usage: genesis [OPTIONS]

Options:
      --network <NETWORK>          Networks to generate (comma-separated; default: devnet,testnet,mainnet)
      --out-dir <OUT_DIR>          Output directory (default: crates/kanari-genesis) [default: crates/kanari-genesis]
      --dev-address <DEV_ADDRESS>  Genesis dev wallet override (default: canonical dev wallet)
      --dao-address <DAO_ADDRESS>  Genesis DAO fee-collector override (default: canonical DAO wallet)
  -h, --help                       Print help
```

| Flag            | Description                                                                                                                          |
| --------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| `--network`     | Comma-separated network names. Each name `N` produces `<out-dir>/N-genesis.json`. Default: `devnet,testnet,mainnet`.                 |
| `--out-dir`     | Output directory, relative to the current working directory. Default: `crates/kanari-genesis` (correct when run from the repo root). |
| `--dev-address` | Override the genesis dev wallet (receives the initial KANARI supply and the `TreasuryCap<KANARI>`). Default: canonical dev wallet.   |
| `--dao-address` | Override the DAO fee collector (receives every gas fee). Default: canonical DAO wallet.                                              |

## Quick start — canonical manifests

From the repo root:

```powershell
cargo run -p kanari-genesis
```

Output:

```
wrote crates/kanari-genesis\devnet-genesis.json (state_root=f639…, checkpoint_hash=cf0a…)
wrote crates/kanari-genesis\testnet-genesis.json (state_root=f639…, checkpoint_hash=cf0a…)
wrote crates/kanari-genesis\mainnet-genesis.json (state_root=f639…, checkpoint_hash=cf0a…)
```

With no address overrides the tool regenerates the canonical pins checked
into this directory. Re-running it on an unchanged codebase is a no-op
content-wise.

## Custom deployment genesis

A deployment with its own dev/DAO wallets generates a different genesis
root, and therefore a different chain identity. Generate the manifests for
that deployment, distribute them to every node, and start each node with
matching environment variables **at genesis creation time**:

```powershell
cargo run -p kanari-genesis -- --dev-address 0x<your-dev-wallet> --dao-address 0x<your-dao-wallet>

$env:KANARI_GENESIS_DEV_ADDRESS = "0x<your-dev-wallet>"
$env:KANARI_GENESIS_DAO_ADDRESS = "0x<your-dao-wallet>"
# ... start the nodes (first boot creates the store and persists the pair)
```

The tool prints a note reminding you of the required environment variables
whenever a non-canonical pair is used.

Important properties:

- The pair is chosen once, at genesis creation, and persisted by the engine
  in the chain store. Later env changes are ignored (with a warning).
- Every node executing the same chain must use the same pair: fee credits
  and genesis ownership are consensus state, so mismatched nodes diverge.
- The pair is immutable for the life of a database. Rotating the fee
  recipient later requires a new genesis (database reset), not an env change.

## Output format

```json
{
  "format_version": 1,
  "network": "devnet",
  "protocol_version": "0.4.2",
  "state_schema_version": "canonical-state-root-v5",
  "genesis_checkpoint_hash": "cf0a73d2c6ffd2df7ff634fb3f2453df1f43ebe5d65ae2a3cfd8a863c3c5ae3a",
  "genesis_state_root": "f6396c222b6e9635b7218fa218502768519fd2e0dbd3fd690f1c7bcf6fc3f936"
}
```

| Field                     | Meaning                                                                                                                                             |
| ------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| `format_version`          | Manifest format version (`1`).                                                                                                                      |
| `network`                 | Network name this manifest belongs to.                                                                                                              |
| `protocol_version`        | Version of the `genesis` binary that wrote the file (workspace version at compile time). Node startup checks compatibility against its own version. |
| `state_schema_version`    | Canonical state-root schema pin (`canonical-state-root-v5`).                                                                                        |
| `genesis_checkpoint_hash` | Hash of genesis checkpoint 0 for this deployment's genesis root.                                                                                    |
| `genesis_state_root`      | Canonical object-derived state root at genesis for this deployment's address pair.                                                                  |

## When to regenerate

Regenerate and redistribute the manifests whenever any of these change:

- Framework bytecode or genesis execution logic (changes the root).
- The deployment genesis-address pair (changes the root).
- The binary's protocol version (changes only `protocol_version`).

Existing databases created under a previous genesis refuse to boot against
new pins by design (fail-closed `Legacy genesis root detected` error). The
fix is to reset the database and let it rebuild genesis, or restore the
previous binary. There is intentionally no root migration path.

The canonical files in this directory are kept honest by the test
`pinned_genesis_manifests_use_canonical_object_root` in `kanari-core`,
which fails if the checked-in manifests no longer match the computed
canonical root/hash — so a stale manifest cannot slip through unnoticed.

## Troubleshooting

- **`--out-dir` writes to an unexpected place** — the path is relative to
  the current working directory. Run from the repo root, or pass an
  absolute `--out-dir`.
- **Custom addresses take much longer** — the first run for a
  non-canonical pair executes a full genesis in memory to compute the
  root. This is expected and happens once per invocation.
- **Invalid address errors** — addresses must be valid hex account
  addresses (with or without `0x`, short forms are zero-padded). Zero
  addresses are rejected, and dev and DAO must differ.
- **Invalid network name errors** — names containing path separators
  (`/`, `\`) or equal to `.`/`..` are rejected before anything is written.
- **Leftover `.json.lock` files** — the atomic writer creates a sibling
  lock file during the write; this tool removes it afterwards. A leftover
  lock file only ever appears if the process is killed mid-write.

## Files in this directory

| Path                                                                  | Purpose                                                       |
| --------------------------------------------------------------------- | ------------------------------------------------------------- |
| `src/main.rs`                                                         | The generator binary (single-file implementation).            |
| `Cargo.toml`                                                          | Crate manifest (binary crate `genesis`).                      |
| `devnet-genesis.json`, `testnet-genesis.json`, `mainnet-genesis.json` | Checked-in canonical manifest pins, regenerated by this tool. |
