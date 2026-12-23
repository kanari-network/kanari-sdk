# Security Audit Readiness Package

Status: prepared, pending independent external review.
Commit under review: `600963c4b97124e2c08a0646d72979428ded66be` (`move-lang-2027`).
Prepared: 2026-12-20.

This package summarizes what an auditor can verify today. It is not a claim
that an independent audit has already occurred; see `SECURITY_AUDIT_SCOPE.md`
for the audit scope and deliverables.

## 1. Toolchain and verification commands

Toolchain is pinned by `rust-toolchain.toml`. Supply-chain gates use
`cargo-deny` (configuration in `deny.toml`) and are enforced in CI by
`.github/workflows/security-gates.yml`.

```powershell
cargo deny check advisories bans sources licenses
cargo clippy -p kanari-core -p kanari-move-runtime-v2 -p kanari-rpc-server -p kanari-storage --all-targets -- -D warnings
cargo test -p kanari-rpc-server --lib
cargo test -p kanari-core --lib mempool
cargo test -p kanari-core --lib checkpoint
cargo test -p kanari-move-runtime-v2 --lib
```

## 2. Latest verification results

| Check | Result |
| --- | --- |
| `cargo deny check advisories bans sources licenses` | Pass. No active RUSTSEC advisory; `bincode` and `chrono` unmaintained advisories are documented ignores in `deny.toml`. Duplicate versions and git sources are warnings only. |
| `cargo clippy ... -D warnings` | Pass (`kanari-core`, `kanari-move-runtime-v2`, `kanari-rpc-server`, `kanari-storage`). |
| `cargo test -p kanari-rpc-server --lib` | 114 passed, 0 failed. |
| `cargo test -p kanari-core --lib mempool` | 12 passed, 0 failed. |
| `cargo test -p kanari-core --lib checkpoint` | 39 passed, 0 failed, 1 ignored (long-running adversarial test). |
| Fuzz targets (`move-execution/v2/kanari-move-runtime-v2/fuzz`) | 6 targets present. Cannot link on Windows MSVC (missing ASan runtime thunk); coverage-guided fuzzing runs on Linux + ASAN as required by the audit scope. |

## 3. Findings closed in this cycle

| # | Severity | Area | Finding | Remediation |
| --- | --- | --- | --- | --- |
| 1 | Medium | RPC | `KANARI_RPC_AUTH_TOKEN` was only checked for presence at bind time; requests were never authenticated. | Bearer-token middleware with constant-time comparison, `401` + `WWW-Authenticate`, unit tests. `crates/kanari-rpc-server/src/rpc_server.rs`. |
| 2 | Medium | RPC | CORS defaulted to `Any`. | Default is now closed; wildcard requires explicit `KANARI_RPC_CORS_ORIGIN=*`. |
| 3 | Medium | Secrets | Dev-wallet password committed in `crates/kanari-faucet/.env` and used as script defaults. | File untracked, script defaults removed (`-Password` or `KANARI_LOAD_PASSWORD` required), history rewritten for every ref and force-pushed. |
| 4 | Low | Keys | `object:`/`module:`/`system:` prefixes were string literals scattered across the runtime. | Single source in `crates/kanari-storage/src/keys.rs` (`OBJECT_KEY_PREFIX`, `MODULE_KEY_PREFIX`, `SYSTEM_KEY_PREFIX`); runtime uses the constants. |
| 5 | Low | Mempool | zkLogin admission was recorded before the whole batch passed validation, locking valid transactions out after a later rejection. | Admission recorded only after full batch validation. |
| 6 | Low | Mempool | Pending transactions were persisted one-by-one; a partial failure left on-disk entries for a batch reported as failed. | One atomic write batch before the in-memory commit. |
| 7 | Medium | Consensus | A committed Mysticeti batch that failed to finalize was acked and silently dropped, diverging the node from the network. | Only the successfully finalized prefix is acked; the failed batch stays pending and is retried, with a loud error. |
| 8 | Low | Move runtime | Framework hash pinning was opt-in with no way to require it. | Disk framework artifacts are pinned intrinsically to the bytecode embedded in the binary; no environment override exists. Documented in `FRAMEWORK_UPGRADE_POLICY.md`. |
| 9 | Low | Deployment | Container runtime ran as root. | Distroless `:nonroot`, data-dir ownership seeded; compose RPC host port bound to `127.0.0.1`. |
| 10 | Low | Supply chain | GitHub Actions were pinned by mutable tag. | Every `uses:` is pinned to a commit SHA across all workflows. |

## 4. Residual risk and open items

- **Wallet password rotation**: the dev-wallet password was exposed historically.
  Rotating the keystore password is an operator action and was not performed in
  this cycle. The exposed value must be considered compromised.
- **External audit**: no independent audit has been completed. This document is
  preparation only.
- **Bug bounty**: no program is evidenced in the repository.
- **Fuzzing**: requires Linux + ASAN; the Windows host used for this package
  cannot link the sanitizer runtime.
- **GitHub object retention**: after a history rewrite, unreachable objects may
  remain retrievable by SHA on the hosting side until garbage collection; the
  hosting provider must be asked to purge them.
- **Framework hash pinning** is intrinsic: on-disk framework artifacts must
  match the set embedded in the running binary. Incompatible upgrades require a
  fresh database or snapshot; there is no runtime override.
- **Unmaintained dependencies**: `bincode` and `chrono` carry unmaintained
  advisories (documented in `deny.toml`), not known vulnerabilities.

## 5. Evidence checklist for the auditor

- [x] Reviewed commit hash (above)
- [x] Supply-chain gate output (`cargo deny`)
- [x] Clippy `-D warnings` output for the in-scope crates
- [x] Unit/integration test summaries for RPC and checkpoint paths
- [x] Fuzz target inventory
- [ ] Independent audit report (to be produced by the auditor)
- [ ] Signed release artifact + SBOM + provenance (see `RELEASE_SIGNING_POLICY.md`)
- [ ] Multi-hour four-validator chaos and soak evidence (see `SECURITY_SOAK_TESTING.md`)
