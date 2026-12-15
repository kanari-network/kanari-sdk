# Kanari Crypto Security Invariants

Security invariants for `crates/kanari-crypto`. The primitive modules (`hashs`, `keys`, `signatures`) live in the separate `laza-crypto` crate (git dependency pinned by `rev` in the root workspace) and are re-exported here; kanari-crypto is the only workspace crate that depends on laza-crypto directly. This document is not a claim of complete safety.

## Keystore (`keystore.rs`, `keystore/storage.rs`)

- Keystore/lock/temp files are owner-only at creation (Unix `0600`, Windows restricted ACL). Reads fail closed on insecure Unix permissions/symlinks.
- Loads never rewrite unchanged data. Read-modify-save goes through `Keystore::transact(...)` under one exclusive lock; lock files are never unlinked.
- Atomic writes: `create_new` temp file, permissions hardened, fsync file, rename, fsync parent dir.

## Encryption (`encryption.rs`, `encryption/stream.rs`)

- Password input is validated (length bounds) before KDF use. Only supported format versions are accepted; legacy formats (v1/no-AAD, array encodings, pre-compression wallet payloads) are rejected fail-closed.
- Ciphertext/nonce/salt are strict, size-bounded base64; AAD binds salt + format version.

## Wallet (`wallet.rs`)

- Private keys/seed phrases are zeroizing and redacted in `Debug`/errors.
- `sign()` verifies the bound password before using key material (fail closed if unbound/wrong). `lock()` zeroizes key, seed, and verifier.
- Residual risk: while unlocked, key material is in process memory. Isolation requires an external signer (HSM/enclave/KMS) whose key never enters this process.

## zkLogin (via laza-crypto `signatures/zk`)

- Admission paths enforce pinned trust roots/policy (VK/JWKS allow-lists, epoch bounds, replay checks as configured); the raw unpinned verifier is tooling-only inside laza-crypto.
- Replay cache is process-local best-effort; durable replay safety requires execution/mempool/committed-tx + object/gas version checks.

## Threat Model (summary)

Assets: keystore ciphertexts, wallet keys in memory, zkLogin admission decisions.

| Adversary                          | Controls                                                                            | Residual risk                                        |
| ---------------------------------- | ----------------------------------------------------------------------------------- | ---------------------------------------------------- |
| Local unprivileged user/process    | Owner-only modes/ACLs, fail-closed reads, exclusive locks                           | Same-user malware reads unlocked files               |
| Remote attacker (malformed inputs) | Strict bounded parsing, fail-closed verification, pinned trust roots, fuzzing in CI | Dependency 0-days                                    |
| Disk/tamper attacker               | Argon2id + AES-256-GCM authenticated encryption at rest                             | Authenticated encryption protects integrity at rest  |
| Compromised process memory         | Zeroizing secrets, `lock()`, redacted output                                        | Unlocked keys/copies in memory — use external signer |

Out of scope: OS hardening, KMS/HSM/MPC ceremony, consensus security, host side channels, independent external audit.

## Dependencies (summary)

Supply chain is gated in CI (`cargo deny check`: advisories/bans/licenses/sources; `cargo audit`) with per-advisory rationale in the root `deny.toml`. Primitives are fuzzed nightly from `crates/kanari-crypto/fuzz` (Linux CI); deterministic malformed-input regressions run in the normal test suite.
