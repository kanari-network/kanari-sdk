# zkLogin Production Checklist: Ceremony + Chain Integration

This document tracks the two items that cannot be closed by code alone,
what exactly they require, and what is already done.

## 1. Groth16 ceremony ( toxic waste → canonical VK )

Status: **NOT DONE — demo VKs only.**

The binding circuit (`kanari-crypto/src/signatures/zklogin_circuit.rs`)
is sound and tested, but every VK in existence today comes from a local
random setup (`setup_binding_circuit` / `kanari zklogin setup-circuit`).
Whoever ran the setup knows the trapdoor and can forge proofs for any
statement. No code in this repo can fix that; only independent humans can.

### What a sound ceremony requires

1. **N ≥ 3 independent operators** (different orgs/jurisdictions/machines),
   each running the pinned circuit code at an audited commit.
2. **Sequential transcript**: operator 1 runs setup, publishes
   `(VK_1, transcript_1)`; operator _k_ verifies all previous transcripts,
   then contributes. Every step is hash-chained:
   `round_k = SHA256(round_{k-1} || contributor_id || vk_hash_k || timestamp)`.
3. **Verification**: anyone replays the transcript — same code, same seeds
   policy (each operator uses private entropy) — and confirms the final VK.
4. **Pinning**: the final `vk_hash` is hardcoded as the ONLY accepted value
   in the consuming contracts / engine config (`verify_pinned_proof` takes
   the expected hash for exactly this).
5. **Destruction**: each operator attests (signed statement) to deleting
   their toxic waste. This step is social, not technical — which is why
   operator independence is the actual security.

### What the repo provides toward it

- Deterministic, reviewable circuit code (fixed structure; no
  value-dependent branching between setup and prove).
- `vk_fingerprint()` — the canonical 32-byte pin format.
- `verify_pinned_proof()` (Move) — rejects any VK except the pinned hash.
- `groth16::verify_pinned_proof()` (Rust) — same guarantee off-chain;
  `admit_zklogin_tx` requires the pin for proof mode, and
  `kanari zklogin verify-proof` refuses to run without `--pin`.
- `setup-circuit` / `prove` / `verify-proof` CLI flow that already speaks
  the final wire format, so swapping a demo VK for a ceremony VK changes
  no code paths — only the pinned hash.
- CI-time negative invariant test (`negative_invariants_canary_transform`)
  proving the statement _really_ is "public == hash(witnesses)": honest
  instances satisfy, any public/witness drift does not. Independent
  verifiers can replay it (`cargo test -p kanari-crypto negative_invariants`)
  as part of transcript auditing.

### Verifiable-transcript commitments (what a sound ceremony publishes)

When the ceremony runs, the transcript must be independently auditable,
not just hash-chained. Each round `k` publishes a **signed record**:

```text
round_k = {
  code_commit_sha,        # pinned circuit at an audited git commit
  build_hash,             # reproducible build artifact hash (OS/arch noted)
  prev_round_hash,        # SHA256 of the full round_{k-1} record
  vk_hash_k,              # SHA256 of compressed VK after this contribution
  contribution_hash,      # SHA256 of the contributor's private entropy
  contributor_key_id,     # ed25519/falcon public key label
  timestamp
}
round_k_hash = SHA256(canonical JSON of round_k)
round_k_sig  = Ed25519(sign(round_k_hash, contributor_sk))
```

Why `contribution_hash`: each operator commits to their private entropy
**before** the reveal phase. After the ceremony ends, releasing the entropy
lets anyone confirm `SHA256(entropy_i) == contribution_hash_i` and re-run
the entire contribution — so a contributor cannot swap entropy to
influence the final VK post-hoc, and the transcript is tamper-evident.

The final record also recomputes `vk_fingerprint(final_vk)` and every
operator's `round_k_sig` is collected so no single party can rewrite the
log. The pinned value shipped to contracts is a **weak binding between the
final VK hash and the transcript root**: contracts pin only
`vk_fingerprint(final_vk)` (32 bytes); the full transcript lives
off-chain for adversarial audit, and the `round_k` chain gives it meaning.

### Explicit non-goal

A "re-run setup N times and chain the hashes" tool is NOT provided on
purpose: with full re-setups, only the LAST contributor's honesty matters,
so such a transcript would look like a ceremony while adding zero
soundness. When operators are ready, implement transcript chaining per
§What above (or, better, a Groth16 update protocol), not before.

## 2. Chain acceptance of zkLogin transactions

Status: **fail-closed admission enforced; ingestion wired.**

What exists today (`kanari-crypto`):

- `CurveType::ZkLogin` + `ZkLogin:0x...` tagged senders route through the
  SAME `SignedTransaction::verify_signature()` the mempool already calls
  (`into_verified`), via `verify_zklogin_tx_signature`, which now enforces
  the process-global `ZkLoginAdmissionPolicy` (installed once at node
  startup from `KANARI_ZKLOGIN_*`; see `zklogin_admission_policy_from_env`):
  bundle JSON parse (version-checked) → `max_epoch` vs the policy epoch →
  mode verification bound to chain trust
  roots (proof mode REQUIRES the ceremony `vk_pin`; JWT mode REQUIRES the
  chain-pinned JWKS plus allow-listed `iss`/`aud`, bundle values ignored
  for trust) → recovered address compared with the sender. With NO policy
  installed every zkLogin bundle is rejected. Fail-closed at every step
  (see `tagged_dispatch_*` and `dispatch_rejects_*` tests).
  Verification itself carries NO replay state: it legitimately re-runs on
  every fresh deserialized copy of a transaction (simulation → mempool
  inside one RPC request, gossip ingress, vertex validation, commit), so
  the replay guard lives at the mempool admission boundary instead
  (`record_zklogin_admission` — see the Replay bullet below).
- `sign_message` / keygen / mnemonic paths REJECT ZkLogin (no private key
  exists by design).
- `admit_zklogin_tx` (with `AdmitOptions` carrying `vk_pin` + JWT
  allow-lists + pinned JWKS) remains the explicit-call-site admission
  function with caller-owned epoch and `ReplayCache`; the dispatch above
  is built on the same admitted verifier. The RAW
  `verify_zklogin_authenticator` (bundle trust roots) is offline-tooling
  only and documented as NOT admission-safe.

What remains for a node to accept such transactions:

1. **Client**: build `ZkLogin:` senders with bundle signatures
   (`encode_zklogin_tx_signature` exists; no CLI transfer path yet).
2. **Ingestion**: node startup installs the policy from chain config
   (`kanari-node` wires `zklogin_admission_policy_from_env` in
   `configure_engine_environment`; malformed config aborts startup, absent
   config keeps zkLogin disabled). Operators MUST advance the policy epoch
   via `set_zklogin_chain_epoch` as the chain progresses — proof-mode
   sessions carry no JWT `exp`, so the policy epoch is their ONLY
   timeliness bound at admission (Move `verify_session` re-enforces it
   against `tx_context::epoch` at execution).
3. **Replay**: the process-global admission guard
   (`record_zklogin_admission`, TTL from policy) sits at the MEMPOOL
   admission boundary, which every ingress path (RPC submit, gossip)
   crosses exactly once per fully verified hash. It deliberately does
   NOT live inside signature verification: verification re-runs on every
   fresh deserialized copy (simulation → mempool in one RPC request,
   gossip, vertex validation, commit), so a guard there rejects the
   transaction's own later verifications and stalls the node.
   `admit_zklogin_tx` + caller `ReplayCache` remain for explicit call
   sites; tx-hash dedup (`mempool.rs`) and the committed-tx index remain
   the durable layers.
   Regression coverage: `zklogin_replay_ttl_admits_once_and_survives_commit`
   runs the wallet flow (simulate → admit → duplicate → commit →
   resubmit) at TTL 3600.
   What the engine MUST still add: persist the replay log across restarts
   (a restart wipes the caches) and reject re-execution at the execution
   layer (object versions / object digests). Until then, keep TTL sized to
   the bundle lifetime (JWT `exp` window; epoch-length x span for proofs).
4. **Epoch binding (Move side)**: DONE. `verify_session` takes
   `ctx: &TxContext` and aborts `E_EXPIRED` when
   `max_epoch < tx_context::epoch(ctx)`; `verify_private_session`
   requires the ceremony VK hash and routes through `verify_pinned_proof`
   (unpinned acceptance no longer exists at this layer). Covered by
   `test_verify_session_rejects_expired_epoch` and
   `test_verify_private_session_wrong_pin_aborts` (260/260 framework
   tests green).
5. **DoS pricing**: pairing/RSA verification at admission is heavier than
   ed25519; mempool caps apply, but production gas pricing for the zk
   path needs calibration (see gas notes in `signatures/groth16.rs`).
6. **Ceremony pin everywhere**: `kanari zklogin verify-proof` now REQUIRES
   `--pin` (unpinned verification refused); Rust has
   `groth16::verify_pinned_proof`; Move has `verify_pinned_proof`.
   The remaining step is the ceremony itself (§1): until a ceremony VK
   exists and is the ONLY pinned value in configs/contracts, proof mode
   must stay disabled on mainnet.

## 2.5 Operator setup: node trust roots for JWT mode

Status: **manual, by design.** There is no built-in/devnet default —
admission is fail-closed until an operator pins the trust roots, on
EVERY network including devnet. A node started with no `KANARI_ZKLOGIN_*`
set logs _"zkLogin admission disabled"_ and rejects every zkLogin
transaction at signature verification (the wallet sees `Signature
verification failed`).

### One-time setup

1. **Pin the provider JWKS.** A committed snapshot lives at
   `config/zklogin/google-jwks.json` (Google's rotating sig keys). Use
   it as-is or fetch a fresh one:

   ```bash
   curl -sf https://www.googleapis.com/oauth2/v3/certs \
     -o config/zklogin/google-jwks.json
   ```

2. **Set the environment before starting the node** (all values are
   public identifiers / non-secret):

   ```bash
   export KANARI_ZKLOGIN_ALLOWED_ISSUERS="https://accounts.google.com"
   # Web client ID embedded in the CLI (`kanari zklogin login`) and the
   # Android app (ZkLoginAuth.DEFAULT_CLIENT_ID) — the JWT `aud`:
   export KANARI_ZKLOGIN_ALLOWED_AUDIENCES="1041694414791-4e9tgsn3ai7n0bu7296jbm68hsfftjee.apps.googleusercontent.com"
   export KANARI_ZKLOGIN_JWKS_PATH="config/zklogin/google-jwks.json"
   export KANARI_ZKLOGIN_REPLAY_TTL_SECS="3600"   # default if unset
   export KANARI_ZKLOGIN_CHAIN_EPOCH="0"          # start; advance as chain progresses
   # Salt service is ENABLED FROM THE START (derived salts,
   # Sui/Enoki style — see kanari_crypto::signatures::salt_service
   # trust model). Stateless derivation, no per-user DB:
   #   salt = HMAC-SHA256(master_key, iss|aud|sub)
   # Master key: held by the salt service itself in its own store
   # (<data_dir>/../kanari-zklogin-salt/salt-master.key), created with
   # OS randomness on first start and reused across restarts — the
   # Sui/Enoki model: the service secret is independent of the chain
   # DB lifecycle, so resetting the chain DB does NOT change derived
   # addresses. Back up that key file encrypted, never rotate it
   # (every served address changes with it). Deleting the salt
   # service dir is the only way to rotate (new wallet addresses).
   # Clients MUST use it: CLI --salt-service <https-url> (or env
   # KANARI_ZKLOGIN_SALT_SERVICE_URL); the app defaults to the pinned
   # environment node URL. There is no device-local salt fallback.
   # Proving key distribution likewise defaults to
   # <data_dir>/zklogin/ceremony.pk (override:
   # KANARI_ZKLOGIN_PK_PATH); 404 until the ceremony writes it there.
   # VK pins are NOT env: they live in the on-chain AuthenticatorState
   # object (kanari_system::authenticator_state). Pin the ceremony VK
   # fingerprint with a DAO-admin `add_vk_pin` transaction (§1), then
   # (re)start the node so it installs the pin list from state. With an
   # empty pin list, proof mode stays disabled — only JWT mode is admitted.
   ```

   Malformed values abort startup (fail-closed); set only ONE of
   `KANARI_ZKLOGIN_JWKS_JSON` / `KANARI_ZKLOGIN_JWKS_PATH`. If your
   clients use their own OAuth project, list THOSE client IDs in the
   audience allow-list instead — the bundle's `iss`/`aud`/JWKS are never
   trusted for admission.

3. **Start the node** and confirm the log line
   `zkLogin admission policy installed from environment`. Then sign in
   with the wallet (Google zkLogin) and send a transfer; a well-formed
   bundle from an allow-listed client now passes signature verification.

### Key rotation (required maintenance)

Google rotates its JWKS keys: after rotation the old `kid` disappears
from the endpoint, and sessions/JWTs signed with the retired key fail
admission (unknown kid) until the pinned set includes the new key.

The node refreshes automatically: every 12 hours it fetches the
provider JWKS (`KANARI_ZKLOGIN_JWKS_URL`, default Google certs),
unions it with the currently pinned set by `kid` (capped at 16 keys,
so the overlap keeps retired keys valid through the rotation window),
and reinstalls the admission policy only when a genuinely new `kid`
appears. Fetch failures keep the existing pinned set. The pinned
snapshot file (`KANARI_ZKLOGIN_JWKS_PATH`) still seeds the initial
set at startup; manual refresh + restart remains possible:

```bash
curl -sf https://www.googleapis.com/oauth2/v3/certs \
  -o config/zklogin/google-jwks.json && <restart node>
```

If transfers suddenly fail with signature verification after working
before, a stale JWKS pin is the first thing to check.

## 3. Done elsewhere (for the record)

- Distinct `Expired` error (bad signature no longer reports as expired).
- Nonce enforcement inside `verify_jwt_with_jwks` (`Some` param).
- JWT timeliness hardening in `verify_claims_timing`: `exp` required and
  enforced with 60s leeway; `iat` and `nbf` (when present) must not lie in
  the future beyond the leeway — a token that is not yet valid or claims a
  future issue time fails closed.
- `sub` enforced non-empty inside `verify_jwt_with_jwks` (an empty subject
  would alias every login of an issuer; non-empty is checked there and at
  address derivation).
- v1 address scheme removed; v2 fixed-width canonical.
- `max_epoch` enforcement: `check_max_epoch` + `admit_zklogin_tx` enforce
  it in Rust (both modes); Move-side comparison (`tx_context::epoch`)
  is item 2.4 above.
- Pin-required verification: `groth16::verify_pinned_proof` (Rust),
  `--pin` required in `kanari zklogin verify-proof`, `verify_pinned_proof`
  (Move). Unpinned proof acceptance remains only in explicitly-marked
  offline/demo paths.
- Session encryption at rest: 0600 files + logout (password-sealed
  sessions tracked as future work, not a vulnerability today).
