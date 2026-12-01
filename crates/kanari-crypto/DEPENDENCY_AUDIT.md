# Kanari Crypto Dependency Audit

Last checked: 2026-11-28

Command highlights:

```text
cargo audit
cargo tree -p kanari-crypto --all-features
cargo clippy -p kanari-crypto --all-features -- -D warnings
cargo test -p kanari-crypto --all-features --quiet
cargo clippy -p kanari-crypto --lib --tests --benches -- -D warnings
cargo bench -p kanari-crypto --bench signature_schemes
```

## Result

`kanari-crypto` production PQC signing and verification no longer depends on
`pqcrypto-*`.

Current `kanari-crypto` PQC providers:

- Default/production feature set: `ml-dsa 0.1.2` for Dilithium-compatible
  ML-DSA-44/65/87 signing.
- Also enabled by the default `pqc` feature: `slh-dsa 0.2.0-rc.5` for
  SPHINCS+/SLH-DSA-SHA2-256f signing. `experimental-slh-dsa` is an alias;
  on-chain Move natives depend on the SLH-DSA verify path, so removing it from
  defaults is a consensus-visible change.

`slh-dsa` remains a release candidate without an independent audit. It is kept
in the default `pqc` set deliberately, with `#[cfg(feature = "slh-dsa")]`
call sites and fail-closed fallbacks as the documented kill-switch (see
`KEY_SIGNATURE_PATH_AUDIT.md`).

Historical PQC findings that previously affected this crate:

- `pqcrypto-dilithium 0.5.0` — `RUSTSEC-2024-0380`, unmaintained.
- `pqcrypto-sphincsplus 0.7.2` — `RUSTSEC-2026-0160`, unmaintained because PQClean is archived.
- `pqcrypto-traits 0.3.5` — `RUSTSEC-2026-0162`, unmaintained because PQClean is archived.
- `pqcrypto-internals 0.2.11` — `RUSTSEC-2026-0163`, unmaintained because PQClean is archived.

Other workspace findings can still appear in workspace-wide `cargo audit`
because unrelated workspace members/dependencies are outside this crate's
provider path.

## Resolved RustSec finding — RUSTSEC-2023-0071

`RUSTSEC-2023-0071` (Marvin Attack) affected `rsa < 0.10.0`; it is patched in
`rsa >= 0.10.0`. The workspace and `crates/mysticeti` lockfiles now pin
`rsa 0.10.0`, and the advisory ignore was removed from `deny.toml`,
`crates/mysticeti/deny.toml`, `.cargo/audit.toml`, and the audit script. It is
no longer a current finding for those workspaces.

Kanari's `rsa` usage remains restricted to RS256 public-key verification for
Move/JWS compatibility through
`kanari_crypto::signatures::rs256::verify_signature_rs256`; it is not used for
wallet private-key generation, account transaction signing, decryption, or any
RSA private-key operation in `kanari-crypto`.

Risk posture:

- Public verification is materially lower risk than RSA private-key operations.
- Do not add RSA signing/decryption APIs backed by this dependency.
- Keep RS256 behind strict input-size checks in Move natives and Rust helpers.

## Current mitigation in this crate

- New Dilithium-compatible keys are generated with `kanamldsa` provider metadata.
- New SPHINCS+/SLH-DSA keys are generated with `kanaslh` provider metadata
  when the `slh-dsa` feature is enabled (default via `pqc`).
- Hybrid and PQC signing dispatch preserves formatted key metadata.
- Wallet private-key formatting preserves `kanamldsa`, `kanaslh`, `kanapqc`,
  `kanahybrid`, and `kanari` prefixes instead of re-prefixing provider keys.
- PQC private key import rejects oversized formatted private keys before parsing.
- PQC/hybrid import tests include deterministic malformed seed corpus and higher proptest case counts.
- Signature verification tests include malformed tagged-address/signature corpus and oversized signature rejection coverage.
- Wallet/keystore compatibility tests cover legacy missing metadata, legacy array-form encrypted data, and older wallet TOML.
- Signature batch verification has bounded input validation and a benchmark
  harness covering classical, PQC, and hybrid schemes.
- `rayon` is used only to parallelize independent signature verifications; it
  does not change signature semantics.
- All mnemonic/seed derivation uses one domain-separated SHAKE256 construction
  (`Kanari-Mnemonic-v2` + per-curve label). No v1 domain, raw BIP39 bytes, or
  BIP32 scalar is reused as key material.
- HD path derivation uses `Kanari-HD-v2` for every curve. Paths are BIP44-shaped
  labels only; BIP32 arithmetic and all v1 HD domains have been removed, so one
  path never reuses scalar material across curves.
- The unused `bip32` dependency has been removed from the workspace.
- Ed25519 generation and private-key import reject weak/small-order verifying
  keys, matching strict verification and batch verification policy.
- Classical secret scalar and seed buffers are zeroized after derivation.

## Required production follow-up

- Coordinate the v2 derivation migration: classical, PQC, hybrid, and HD-path
  keys from old mnemonics all change, so wallets must import legacy private keys
  or perform an explicit, reviewed migration before using old accounts.
- Run the long crypto fuzz campaign in scheduled CI/nightly with multi-hour duration.
- Continue re-evaluating `slh-dsa` while it ships in the default `pqc` set;
  revisit the kill-switch after it leaves release-candidate status or receives
  an independent audit.
- Continue running `cargo audit` in CI on dependency updates and block newly introduced vulnerabilities.
- Continue expanding official Wycheproof corpus coverage beyond the currently
  vendored Ed25519, ECDSA P-256 SHA-256, and ECDSA secp256k1 SHA-256 vectors
  as additional Kanari-supported algorithms gain matching upstream vector files.
