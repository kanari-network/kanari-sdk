# Crypto Verification Scope and Assumptions

This document records what is actually proven, what is tested, and what is
assumed in `kanari-crypto` hardening. It exists so that security claims stay
within the evidence.

## What is formally verified (Verus)

Command: `cargo verus verify -p kanari-crypto --features verus`

Models and lemmas only cover pure decision logic and invariants:

- Password length policy (encryption/storage and wallet recommendation).
- Keystore invariants: key count limit, non-empty version.
- Mnemonic size bounds, wallet lock state, signing eligibility.
- Windows ACL policy decision model (owner-only, no inherited/deny/
  unexpected principals).
- TOCTOU decision models: reparse-point rejection, handle identity match
  (volume serial + file index), validated-object acceptance.

These proofs show that _given_ the modeled boolean observations, the decision
rules are fail-closed. They do **not** prove the correctness or security of the
observations themselves.

## Assumption boundaries (not proven here)

- **OS / Win32 semantics**: `CreateFileW`, `SetSecurityInfo`,
  `GetNamedSecurityInfoW`, `GetFileInformationByHandle`, handle identity
  (volume serial + file index), reparse-point behavior and race semantics are
  Windows behavior. We harden around them and test them, but do not verify the
  OS implementation.
- **Crypto libraries**: AES-GCM, Argon2id and the CSPRNG come from
  `laza-crypto`/platform entropy. Their implementations and hardware entropy
  are outside this repository's proof scope; they are covered by KAT/
  regression vectors and tamper tests instead.
- **FFI consumers**: after a secret crosses into Dart/Kotlin, zeroization is
  the consumer's responsibility. The Rust boundary minimizes plain `String`
  exposure but cannot control the host language's memory behavior.

## What is tested instead

- Deterministic fail-closed suites: keystore load/save/transact state machine,
  mnemonic state validation, wallet lock/bind/sign/verify state machine,
  Windows ACL parser abuse cases, Win32 handle wrapper abuse cases.
- Project KAT/regression vectors for the encryption format (decrypt, wrong
  password, tampered ciphertext).
- Fuzz harnesses under `crates/kanari-crypto/fuzz/` (see the nightly fuzz
  workflow); the Windows ACL parser target only exercises real logic on
  Windows runners.

## Known residual risks

- `open_handle_for_dacl()` validates the current path object against the
  already-opened DACL handle via identity comparison. Any path swap after that
  validation is irrelevant because the held handle is used, but the identity
  check itself relies on documented Win32 handle identity semantics.
- No external security audit has been performed.

## Dependency audit (cargo audit)

`cargo audit` reports **0 vulnerabilities** and 14 allowed warnings
(unmaintained/unsound transitive crates). Every warning traces to third-party
tooling, not to the crypto/runtime hot path:

- `im` / `sized-chunks` / `bitmaps` - move-analyzer and move-stackless-bytecode.
- `tui`, `unsafe-libyaml`, `bincode`, `chrono`, `derivative`, `difference`,
  `paste`, `basic-toml` - transitive deps of Move tooling, mysticeti DAG
  serialization, arkworks (via laza-crypto), the indexer and askama.

Fixing them requires upstream/vendored crate changes (move, mysticeti,
laza-crypto), which are out of scope for this repository's own hardening.

## Trusted Computing Base (what the proofs assume, not what they prove)

The Verus results (`cargo verus verify -p kanari-crypto -p kanari-storage`)
prove properties of our Rust/model code *assuming* the following are correct.
None of these are verified by this repository:

1. **Verus toolchain and SMT solver (z3)**: that the verifier and solver are
   sound (a proof assistant meta-assumption shared by all Verus projects).
2. **Rust compiler / LLVM**: that verified code compiles to the semantics
   Verus reasoned about (no miscompilation).
3. **Windows kernel / Win32 API contract**: `CreateFileW`,
   `GetFileInformationByHandle`, `SetSecurityInfo`, `GetNamedSecurityInfoW`,
   `GetAclInformation`, `GetAce`, `GetLengthSid`, `EqualSid` behave per
   Microsoft documentation, including handle-identity semantics
   (volume serial + file index) and reparse-point behavior. Our proofs only
   cover the decision logic built on top of those observations.
4. **Crypto library implementations** (`laza-crypto`): BLAKE3, AES-256-GCM,
   Argon2id and the CSPRNG meet their specifications. We test with KAT/
   regression vectors and tamper cases; we do not prove the primitives.
5. **Hardware/OS entropy**: the RNG seed source is unpredictable
   (`std::env` entropy / OS CSPRNG); we test freshness behavior
   (distinct nonce/salt/ciphertext), we do not prove entropy quality.
6. **Filesystem semantics**: rename/fsync/write-batch atomicity as provided
   by RocksDB and the OS.

If any of these assumptions fail, the guarantees derived from the proofs do
not hold. Closing assumptions 3-6 requires external partners (OS vendors,
library authors, hardware attestation) and an independent audit, not
repo-local changes.
