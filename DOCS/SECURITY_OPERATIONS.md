# Security Operations

## CLI secrets

Secret values must not be passed literally on the command line. The CLI
rejects literal values because process arguments can be exposed through
process listings, diagnostics, shell history, and CI logs.

Use one of these forms instead:

```powershell
# Read one secret from stdin
"$env:KANARI_WALLET_PASSWORD" | kanari client transfer ... --password -

# Use the environment fallback
$env:KANARI_WALLET_PASSWORD = Read-Host -AsSecureString
# Prefer a secret manager in production; do not commit this value.
kanari client transfer ...
```

The same rule applies to `keytool --password`, `keytool --private-key`,
`keytool --seed`, and `zklogin login --client-secret`. Use `-` for stdin,
the documented environment variable, or the interactive hidden prompt.

## Consensus signing keys

Production validators must use an explicitly provisioned authority signing key
and the complete committee public-key map. Do not use deterministic dev
bootstrap keys outside local development and tests.

## Dependency advisory triage

Run `scripts/run-security-audit.ps1 -NoFetch` before a release. In addition to
the workspace advisory scan, the script gates the production `kanari-node`
normal/build dependency graph against the known unsound Move-tooling crates
`im` and `sized-chunks`. These crates are currently reachable only through
Move analyzer/prover development paths, not the validator binary.

Do not silence a production advisory with an ignore flag. Replace or upgrade
the dependency and rerun the production graph gate and the affected runtime,
consensus, and node test suites. Unmaintained-but-not-unsound crates such as
legacy serialization/configuration tooling remain tracked as upgrade work and
must not be upgraded blindly when they carry consensus or persisted-format
compatibility risk.

Before starting a validator:

1. Provision the private signing key through the node's protected keystore or
   secret manager; never put it in argv, source control, or ordinary logs.
2. Configure the node's authority ID to match the committee entry.
3. Configure every committee member's public key and verify the committee
   membership out of band.
4. Ensure non-loopback RPC binds have bearer authentication configured.
5. Treat a protocol-version or genesis mismatch as a resync event; do not
   downgrade or replay old checkpoints.

The local dev bootstrap creates deterministic keys only to make isolated
development/test nodes usable. It is not a production key-management scheme.

## Framework upgrades

Framework module upgrades use a two-phase flow:

1. Stage the new module bytes in the pending framework-update store.
2. The next checkpoint applies the staged bytes to a candidate state and
   commits them atomically with the checkpoint state/root.
3. Pending bytes are cleared only after checkpoint metadata finalization.

A restart preserves staged bytes but does not make them canonical. If a
checkpoint fails after the durable state commit, the node writes a durable
commit marker, halts further finalization, and recovers checkpoint metadata
from that marker on restart. Operators must not delete the marker or retry
execution against the halted in-memory process.

Do not treat a framework file replacement on disk as an upgrade. Stage and
commit it through the checkpoint path, then verify the resulting checkpoint
state root and framework hash on every validator.

## Signing-key provisioning and rotation

Consensus private keys are local secrets. Provision them from a secret manager
or an encrypted key file with `KANARI_CONSENSUS_KEY_PASSWORD`; never place a
private key in argv, YAML, source control, or a public backup. Mainnet rejects
plaintext consensus-key files.

To rotate a validator key:

1. Generate the replacement key offline and verify its authority ID.
2. Add the replacement public key and committee membership to the next epoch
   entry in `KANARI_EPOCH_COMMITTEES_PATH`.
3. Validate that every authority has exactly one unique public key and that
   the schedule epochs are strictly increasing.
4. Distribute the new encrypted private key to the validator before the
   activation epoch; keep the old key available until all checkpoints through
   the old epoch are finalized.
5. Restart/reload the validator with the replacement key and verify that its
   authority ID matches the scheduled public key before signing.
6. Archive or revoke the old private key only after the committee transition
   is finalized and independently verified.

A key-file replacement alone does not rotate committee authority. Rotation is
valid only at a scheduled epoch boundary, with the public-key map and
checkpoint certificates agreeing on the same committee.
