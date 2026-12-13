# zkLogin Privacy Proof — Sui Parity Design

Goal: match Sui zkLogin's privacy guarantee — a transaction sender proves
"Google issued me a JWT for this address, bound to this ephemeral key"
**without** the JWT, `sub`, or salt ever appearing on-chain — while keeping
Kanari's post-quantum ephemeral layer (Ed25519+ML-DSA-65 hybrid).

## Where we are today

| Piece | Kanari today | Sui |
|---|---|---|
| Login flow | Google OIDC → JWT → ephemeral hybrid key → nonce → address | Same shape |
| Address derivation | SHA-256 fixed-width v2 over `(iss, aud, sub, salt)` | Poseidon over field hashes of claims + salt |
| Salt | Random 32B secret: device salt store by default (CLI `salts/`, app `_salts.json`), optionally custodied by the node-run salt service (`POST /zklogin/salt`, AES-GCM store file; operator can pair identity↔salt) so the same Google login recovers the same address on any device | Derived in-circuit-side from a master seed held by Mysten's salt server (Nitro Enclave + Shamir-sharded recovery; Enoki managed = derived salts); no per-user DB |
| Ephemeral key | Ed25519+ML-DSA-65 hybrid (PQ) | Ed25519/secp256k1/secp256r1 (classical) |
| Nonce | `SHA256("zkLogin-nonce-v2" ‖ SHA256(pub) ‖ epoch ‖ randomness)` | Poseidon(pub, max_epoch, randomness) |
| JWT mode | Full JWT in every bundle (linkable), verified vs chain-pinned JWKS at admission and in Move (`verify_pinned`) | Not used on-chain (JWT never leaves the client) |
| Proof mode | **Binding circuit (production path)**: Groth16 proves SHA-256 preimage knowledge (salt+sub → address, nonce binding) with secret random salt from the salt service; JWT is verified off-circuit at login (trusted-honest prover). A full JWT-in-circuit prototype (RSA/base64/SHA-256-varlen gadgets, ~2M constraints) was built and constraint-tested in-session, then **shelved/removed by decision**: local proving on phones is impractical at that size and it must not ship unreviewed | JWT signature verified **in-circuit** (RSA-2048 modpow + base64/JSON parsing constraints), claims hashed in-circuit |
| VK trust | Sequential contributor ceremony + transcript chain (tooling in CLI `setup-circuit`); pins live in the on-chain `AuthenticatorState` object (`kanari_system::authenticator_state`, DAO-admin rotation, read by nodes at startup — no env pins) and are checked at admission and in Move (`verify_pinned_proof`) | Authenticator state on-chain holds multiple circuit VKs |
| Proving | Local CLI (`kanari zklogin prove`) and FFI (`zklogin_prove`) for mobile; PK ≈ 42 MiB, prove ≈ seconds in release on desktop | External prover service OR client SDK; proving is server-grade work |
| Expiry | `max_epoch` (admission + Move) and JWT `exp` (JWT mode) | `max_epoch` proven in-circuit from the JWT itself |

## The gap to full Sui parity

1. **JWT-in-circuit verification.** The circuit must additionally constrain:
   - SHA-256 over `header.payload` of the compact JWT (already have the
     SHA-256 gadget from the current circuit),
   - base64url decode of header/payload/signature to bytes (fixed-layout
     parsing like Sui: known claim offsets, `iss`/`aud`/`exp`/`nonce`
     extracted by position, not a general JSON parser),
   - RSA-2048 PKCS#1 v1.5 verification: `sig^e mod n == EM` with `e=65537`
     (17 squarings/multiplications of 2048-bit limbs — the tractable part),
     modulus/exponent taken from the pinned provider JWK as public inputs
     or constants,
   - `iss`/`aud` equality against circuit constants (already the case),
   - `exp` **inside** the circuit bounding `max_epoch` (Sui derives
     `max_epoch` from the JWT `exp` claim with leeway), and
   - `nonce` claim equality with the Poseidon/SHA-256 nonce binding.
   With this, a valid proof alone authenticates the login event; the
   honest-client assumption disappears.

2. **Ceremony → production-grade.** Sequential re-setup (current tooling)
   trusts the last contributor. Production needs either a proper
   multi-party Phase-2 MPC (arkworks has no contribution-update API today;
   implementing it from the Groth16 spec is a separate audited project) or
   a transparent proof system (STARK) that needs no ceremony at all.
   Until then, pinning any single-run VK is a known-trust decision and
   must be recorded as such in the transcript chain.

3. **Proving infrastructure.** PK is 42 MiB and proving takes seconds on
   desktop; phones need either (a) a prover service (fetch proof over the
   network — witness stays in the wallet, only the proof travels), or
   (b) local proving with PK download + caching and a measured on-device
   budget. The FFI entry point (`zklogin_prove`) exists for both.

4. **VK rotation operations (done).** Pins rotate via governance
   transactions against the on-chain `AuthenticatorState` object
   (`add_vk_pin`/`remove_vk_pin`, DAO admin only); nodes install the pin
   list from that object at startup. Env-based pins were removed — the
   chain state is the single authority. Move-side pinning remains
   per-call (`verify_pinned_proof`).

## Non-goals / decisions already taken

- Address derivation stays SHA-256 v2 (no Poseidon switch): it is already
  hash-based (≈128-bit post-quantum preimage security), all deployed
  addresses/fixtures use it, and the circuit already has the SHA-256
  gadget. Sui's Poseidon choice is a field-efficiency optimization, not a
  security requirement we lack.
- Ephemeral stays hybrid Ed25519+ML-DSA-65: strictly stronger than Sui's
  classical ephemerals against quantum forgery of the session key.
- The legacy deterministic salt is removed: salt is wallet secret material
  (random, stored). Legacy deterministic-salt addresses remain spendable
  only from pre-migration session files; new logins never mint them.

## Phased plan

| Phase | Work | Exit criterion |
|---|---|---|
| P1 (done) | Hybrid ephemeral + random salt + nonce v2 + JWT mode admission pinning + FFI prove | Shipped; attack probes + fuzz clean |
| P2 | JWT-in-circuit constraint system (SHA-256 + base64/JSON layout + RSA-2048 verify, e=65537) with soundness test vectors from real Google JWTs; keep address/nonce statements identical | Proof verifies only for JWTs signed by the pinned provider key; tamper axes all fail (expand the existing negative-invariant canary to the JWT axes) |
| P3 | Ceremony: proper MPC Phase-2 implementation or migration of the statement to a transparent STARK; publish transcript; pin final VK(s) via rotation list | VK pin live on devnet with public transcript; old-VK proofs rejected after rotation |
| P4 | Prover service protocol (client sends witness-encrypted proving job OR fetches precomputed-shape proof) + PK distribution; measure on-device prove fallback | Mobile login to a privacy-mode address end-to-end on a physical device |

## Risks to call out before P2 ships

- A hand-rolled RSA-in-R1CS gadget is exactly where soundness bugs hide
  (missing limb range checks = forgeable proofs). P2 must land with the
  full tamper-axis canary and an external review of the gadget before any
  VK from it is pinned anywhere.
- Proving-key size (42 MiB today) will grow with the JWT gadget; budget
  distribution and mobile RAM accordingly, or lean on the prover service.
- Google rotates JWKS keys; the circuit must accept the provider modulus
  as public input (or support multiple pinned moduli), never a hard-coded
  single key.
