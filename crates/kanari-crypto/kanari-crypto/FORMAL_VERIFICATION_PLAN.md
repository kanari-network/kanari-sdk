# Kanari Crypto Formal Verification Plan (primitives + Rust↔Lean refinement)

Status: planning/spec artifacts created; not completed formal proofs.

## 1) Primitive cryptographic spec/proof scope (required)

### Targets

- Ed25519 (RFC8032 / ed25519-dalek behavior)
- ECDSA/secp256k1 (K256)
- ECDSA/secp256r1 (P256)
- Dilithium2/3/5 (ML-DSA family behavior as used)
- Falcon512/1024 (FN-DSA as used)
- SPHINCS+ SHA256-256f-robust (as used)
- zkLogin (circuit/proof verification assumptions and transcript/domain separation)

### Required spec artifacts per primitive

- Functional spec: keygen/sign/verify domain, encoding, failure cases.
- Security properties: correctness, EUF-CMA (or scheme-appropriate), SUF-CMA where relevant.
- Hash/KDF assumptions: domain separation, collision/preimage resistance assumptions.
- Encoding spec: byte formats, prefix/tag handling, canonical parsing.

### Current repo artifact

- Lean placeholder spec structures: `crates/kanari-crypto/kanari-crypto/KanariCrypto/Primitives.lean`
- Lean protocol assumption layer: `KanariCrypto/Protocol.lean`

## 2) Rust↔Lean refinement scope (required)

### Toolchain candidates (choose per component)

- Aeneas/Charon + Lean: Rust translation to Lean-friendly model.
- Creusot/Why3: deductive verification for Rust.
- Verus: Rust verification with SMT.
- Kani: bounded model checking (not full proof).

### Recommended phased approach

1. Start with non-primitive dispatch/policy/parsing (pure logic):
   - `keys.rs` tag parse/display/classification
   - `signatures/mod.rs` dispatch gating (`ZkLogin` reject, tagged-address required)
2. Prove model correspondence/refinement for selected pure functions.
3. Add primitive specs as assumptions, then prove protocol composition.
4. Only then attempt primitive-level proofs or bind to vetted external proofs.

### Rust symbol mapping (initial)

- `kanari_crypto::keys::CurveType::{is_post_quantum,is_hybrid,security_level,from_str,fmt}`
- `kanari_crypto::keys::KeyPair::parse_tagged_address`
- `kanari_crypto::signatures::sign_message` (ZkLogin rejection)
- `kanari_crypto::signatures::verify_signature` (tagged address required)
- `kanari_crypto::signatures::verify_signature_with_curve` (route dispatch)

### Current executable correspondence

- `crates/kanari-crypto/tests/model_correspondence_test.rs`
- `crates/kanari-crypto/tests/model_dispatch_runtime_test.rs`
- Lean model build: `crates/kanari-crypto/kanari-crypto` (`lake build`)

## Exit criteria to honestly claim

- Primitive specs written and linked to implementation.
- Machine-checked proofs for selected primitives or imported vetted proofs with explicit assumptions.
- Formal refinement proofs for selected Rust functions/components against Lean spec.
- CI checks running Lean build + correspondence tests + refinement/proof jobs.
