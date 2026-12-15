# zkLogin Setup, Calling, and Contract Reference

This document is the operator + integrator reference for Kanari zkLogin:
how to configure a node, how clients call it, and the on-chain contract
that anchors trust. It describes the code as it exists today (single
authoritative paths, fail-closed everywhere — no silent fallbacks).

Related documents:

- [ZKLOGIN_CEREMONY.md](ZKLOGIN_CEREMONY.md) — Groth16 ceremony and chain
  acceptance checklist (transcript auditing, pin lifecycle).
- [ZK_SUI_PARITY.md](ZK_SUI_PARITY.md) — design notes on Sui parity for
  the privacy proof path.

Source of truth in code:

| Concern                          | Location                                                                                  |
| -------------------------------- | ----------------------------------------------------------------------------------------- |
| Admission policy (env → policy)  | `lazacrypto` repo: `lazacrypto/src/signatures/zk/zk_authenticator.rs` (git dep, re-exported via kanari-crypto)                              |
| Salt derivation / salt service   | `crates/shared-crypto/src/salt_service.rs`                                  |
| Node startup (policy + VK pins)  | `crates/kanari-node/src/app.rs`                                                           |
| RPC endpoints, key file handling | `crates/kanari-rpc-server/src/lib.rs`, `.../src/rpc_server.rs`                            |
| CLI client                       | `crates/kanari/src/command/zklogin_cli/`                                                  |
| On-chain pin registry            | `crates/kanari-frameworks/packages/kanari-system/sources/crypto/authenticator_state.move` |

## 0. Terminology and modes

zkLogin lets a user act on-chain with a Google account. The chain never
holds a long-term user secret: the user creates a short-lived **ephemeral
key** (hybrid Ed25519 + ML-DSA-65), binds it into the OAuth `nonce`, and
signs transactions with it. The transaction sender is an address derived
from `(iss, aud, sub, salt, randomness)`.

Two bundle modes are admitted:

- **JWT mode** — the bundle carries the OIDC JWT. The node verifies the
  JWT locally against a pinned JWKS snapshot plus issuer/audience
  allow-lists. Simple and linkable.
- **Proof mode (privacy)** — the bundle carries a Groth16 proof of the
  binding circuit instead of a raw JWT. Admission verifies the proof
  against a ceremony verifying key (VK) whose fingerprint is pinned
  on-chain. The JWT itself never reaches the chain.

Everything is fail-closed: if any part of the required configuration is
missing or malformed, admission stays disabled and zkLogin transactions
are rejected. There is no "run anyway" mode.

## 1. Node configuration (operator)

### 1.1 Admission policy environment variables

Read once at node startup by
`zklogin_admission_policy_from_env()`. Setting **none** of them leaves
admission disabled (`Ok(None)`). Setting any of them with a malformed
value aborts startup with an error — a half-configured trust root must
never run.

| Variable                              | Required             | Default                          | Meaning                                                                                                        |
| ------------------------------------- | -------------------- | -------------------------------- | -------------------------------------------------------------------------------------------------------------- |
| `KANARI_ZKLOGIN_ALLOWED_ISSUERS`      | for JWT mode         | —                                | Comma-separated JWT `iss` allow-list, e.g. `https://accounts.google.com`                                       |
| `KANARI_ZKLOGIN_ALLOWED_AUDIENCES`    | for JWT mode         | —                                | Comma-separated JWT `aud` allow-list (your OAuth client IDs)                                                   |
| `KANARI_ZKLOGIN_JWKS_PATH`            | for JWT mode         | —                                | Path to a pinned JWKS snapshot file (JSON)                                                                     |
| `KANARI_ZKLOGIN_JWKS_JSON`            | alternative to above | —                                | Inline JWKS JSON. Set exactly one of `JWKS_PATH` / `JWKS_JSON`; both set is a startup error                    |
| `KANARI_ZKLOGIN_REPLAY_TTL_SECS`      | no                   | `3600`                           | Replay-guard cache TTL in seconds                                                                              |
| `KANARI_ZKLOGIN_CHAIN_EPOCH`          | no                   | `0`                              | Starting validator epoch used by admission checks                                                              |
| `KANARI_ZKLOGIN_SALT_PASSPHRASE`      | for salt service     | —                                | Passphrase that encrypts/decrypts the salt master key at rest (see §1.2)                                       |
| `KANARI_ZKLOGIN_SALT_PASSPHRASE_FILE` | alternative to above | —                                | Path to a secret file holding the passphrase (Docker/K8s secret, KMS-injected). Set exactly one of inline/file |
| `KANARI_ZKLOGIN_PK_PATH`              | no                   | `<data_dir>/zklogin/ceremony.pk` | Proving key file served at `GET /zklogin/pk` (see §1.3)                                                        |
| `KANARI_STATE_DB`                     | no                   | built-in default data dir        | Chain data directory; anchors the default PK and salt-key paths                                                |

Notes:

- VK pins are **never** taken from the environment. They are loaded from
  the on-chain `AuthenticatorState` object at startup (§3). A startup
  line confirms installation: `installed N zkLogin VK pin(s) from
authenticator state`. If the object is missing or the pin list is
  empty, proof-mode bundles are rejected.
- Epochs are 24-hour units derived from checkpoint timestamps. Clients
  default to a `current + 2` session epoch window.

### 1.2 Salt master key (encrypted at rest)

The salt service derives each account's salt statelessly:

```
salt = HMAC-SHA256(master_key,
                   "kanari-salt-derive-v1" || BE64(len(iss))||iss
                                        || BE64(len(aud))||aud
                                        || BE64(len(sub))||sub)
```

There is no per-user salt database. The **master key is the root of
trust for every served address**, so it is stored encrypted at rest:

- **Location:** `<data_dir>/../kanari-zklogin-salt/salt-master.key`
  (deliberately beside, not inside, the chain DB — wiping the chain
  must not rotate addresses; the service secret outlives chain resets,
  Sui/Enoki model).
- **Format:** AES-256-GCM + Argon2id document (`kanari_crypto::encryption`,
  format v2 JSON). The plaintext key never touches disk. v1/legacy
  encrypted documents are rejected as unsupported.
- **Unlock:** exactly one of
  - `KANARI_ZKLOGIN_SALT_PASSPHRASE` (inline), or
  - `KANARI_ZKLOGIN_SALT_PASSPHRASE_FILE` (path to a secret file —
    the standard way to consume a Docker/Kubernetes secret or a
    KMS-injected file).

  Setting both is a startup error. Setting neither leaves the salt
  service disabled: the endpoint answers `404` (fail-closed). On Unix
  the secret file must not be readable by group/others (`chmod 600`);
  a looser mode is rejected rather than silently accepted.

- **Permissions:** Unix `0600` from creation; Windows the node applies
  `icacls /inheritance:r /grant:r <current user>:F` before the key is
  published into place. If permissions cannot be restricted, key
  writing fails and the service stays disabled — an unrestricted key
  file is never published.
- **Atomicity:** the encrypted document is written to a sibling
  `salt-master.key.tmp`, permissions are hardened, then it is renamed
  over the target. A crash can never leave a truncated or
  looser-permission key file.
- **Creation:** first start with a passphrase generates a fresh 32-byte
  key from OS randomness. No plaintext key file is ever created.
- **Legacy migration:** a pre-existing plaintext hex key file is
  migrated in place on first start **with the passphrase set** —
  same key bytes, same derived addresses. Without a passphrase the
  legacy file is refused and the service stays disabled.
- **Fingerprint:** the node logs a public SHA-256 fingerprint of the
  key (`key fingerprint <hex>`) at startup. Record it with the backup:
  it proves a restore holds the same key without revealing it.
- **Backup drill:** `kanari zklogin salt-key [--path <file>]` verifies
  an encrypted key file read-only and prints its fingerprint. Run it
  against the offline backup after every rotation of the backup media.
- **Rotation:** never rotate. Rotating or losing the key (or its
  passphrase) permanently changes every derived address. Back up the
  encrypted file **and** the passphrase together, offline/encrypted.

### 1.3 Proving key distribution

Trust-wise the proving key (PK) is public material — integrity comes
from the on-chain VK pin checked at admission. The node distributes it
so clients do not need a separate channel:

- File: `KANARI_ZKLOGIN_PK_PATH`, or default
  `<data_dir>/zklogin/ceremony.pk` (conventional ceremony output).
- Served at `GET /zklogin/pk` (§2.3), read from disk per request,
  capped at 64 MiB (`MAX_ZKLOGIN_PK_BYTES`; current circuit PK ≈ 42 MiB).
  Clients should cache it locally.
- Missing file or unset path → `404`; clients fall back to JWT mode.

### 1.4 Example operator setup (PowerShell)

```powershell
# --- Chain data dir (already the node default, shown for clarity) ---
$env:KANARI_STATE_DB = "$env:USERPROFILE\.kanari\db\kanari-db"

# --- JWT admission policy (pinned JWKS snapshot) ---
$env:KANARI_ZKLOGIN_ALLOWED_ISSUERS   = "https://accounts.google.com"
$env:KANARI_ZKLOGIN_ALLOWED_AUDIENCES = "1041694414791-4e9tgsn3ai7n0bu7296jbm68hsfftjee.apps.googleusercontent.com"
$env:KANARI_ZKLOGIN_JWKS_PATH         = "D:\move-jamae\kanari-sdk\config\zklogin\google-jwks.json"

# --- Salt service: unlocks (or creates + migrates) the encrypted key ---
# Option A (inline):
$env:KANARI_ZKLOGIN_SALT_PASSPHRASE = "<long passphrase chosen on this machine>"
# Option B (secret file — preferred on shared hosts / containers):
# $env:KANARI_ZKLOGIN_SALT_PASSPHRASE_FILE = "D:\secrets\kanari-salt-pass"
# Set exactly one of A/B. The secret file must be readable only by the node user.

# --- Optional: explicit proving key location ---
# $env:KANARI_ZKLOGIN_PK_PATH = "<data_dir>\zklogin\ceremony.pk"

# Start the node; expect in the log:
#   "installed 1 zkLogin VK pin(s) from authenticator state"
#   "zkLogin derived-salt service enabled (key fingerprint <hex>)"
# Record that fingerprint with the encrypted key backup.

# Backup drill (read-only; run on the backup copy):
kanari zklogin salt-key --path D:\backup\salt-master.key
```

Get a fresh Google JWKS snapshot into the pinned file (operator step,
then restart the node — the policy is built once at startup):

```powershell
Invoke-WebRequest "https://www.googleapis.com/oauth2/v3/certs" `
  -OutFile "D:\move-jamae\kanari-sdk\config\zklogin\google-jwks.json"
```

Key rotation (JWKS): providers rotate signing keys; when Google rotates,
refresh the pinned file and restart the node. JWTs signed with retired
`kid`s are rejected — that is correct behavior, not an outage to
work around by widening trust.

### 1.5 Client-side environment

| Variable                          | Used by           | Meaning                                                                                             |
| --------------------------------- | ----------------- | --------------------------------------------------------------------------------------------------- |
| `KANARI_ZKLOGIN_CLIENT_ID`        | CLI / app         | OAuth client ID (expected JWT `aud`). CLI built-in default is the public Kanari Google client ID    |
| `KANARI_ZKLOGIN_CLIENT_SECRET`    | CLI (Web clients) | OAuth client secret; falls back to a hidden interactive prompt. Desktop clients never need it       |
| `KANARI_ZKLOGIN_SALT_SERVICE_URL` | CLI / app         | **Required.** Base URL of the node running the salt service. There is no device-local salt fallback |

Transport rule: the salt service URL must be **HTTPS**, except loopback
URLs in development. Release builds enforce this end-to-end (a narrowly
scoped debug-only exception exists for one exact dev endpoint; it does
not exist in release builds).

## 2. Calling (client integration)

### 2.1 End-to-end flow

1. **Ephemeral key.** The client generates a fresh hybrid ephemeral key
   (Ed25519 + ML-DSA-65) per session.
2. **Nonce binding.** `SHA256(ephemeral_pubkey)` is folded into the
   OAuth request `nonce` (with `max_epoch` and `randomness`), so the
   issued JWT is bound to _this_ ephemeral key and _this_ session.
3. **Google login.** Browser OIDC round-trip (`code` → `id_token`)
   against Google endpoints.
4. **Salt recovery.** The client asks the node's salt service
   (`POST /zklogin/salt`, §2.3) for its salt. The service re-verifies
   the JWT (pinned JWKS, allow-lists, expiry), the nonce binding, and
   possession of the ephemeral secret before deriving the salt.
5. **Address derivation.** `address = derive(iss, aud, sub, salt,
randomness)` — identical on every device for the same Google
   identity, because the salt comes from the service, not the device.
6. **Bundle + send.** JWT mode: submit the signed bundle (JWT =
   linkable). Proof mode: generate the Groth16 binding proof (§2.4),
   submit the proof package instead.
7. **Admission.** The node checks (cheap-to-expensive, fail-closed):
   ephemeral signature over the tx hash → JWT checks (signature/`kid`,
   `iss`/`aud` allow-lists, expiry, nonce binding, derived-address
   match) **or** Groth16 verification against the on-chain pinned VK →
   replay guard. A rejected attempt never consumes the replay slot.

### 2.2 CLI reference (`kanari zklogin ...`)

| Command             | Purpose                                                                              | Key flags                                                                                                                                                                                                      |
| ------------------- | ------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `login`             | Google login; saves a session                                                        | `--client-id`, `--provider google`, `--max-epoch`, `--port 8765`, `--manual`, `--no-browser`, `--client-secret`, `--proof`, `--pk <file>`, `--salt-service <https-url>` (or `KANARI_ZKLOGIN_SALT_SERVICE_URL`) |
| `status`            | Show session (address, expiry, validity)                                             | —                                                                                                                                                                                                              |
| `logout`            | Delete a session (default: latest)                                                   | —                                                                                                                                                                                                              |
| `sign`              | Sign bytes with a session ephemeral secret                                           | `--address`, `--message`, `--message-hex`                                                                                                                                                                      |
| `setup-circuit`     | Demo-grade Groth16 setup (**toxic waste — not production**)                          | `--iss`, `--aud`, `--out-pk`, `--out-vk`, `--contributor`, `--prev-transcript`, `--out-transcript`                                                                                                             |
| `prove`             | Generate a proof package for a session                                               | `--pk <file>`, `--out <package.json>`, `--address`                                                                                                                                                             |
| `verify-proof`      | Verify a proof package offline against a required ceremony pin                       | `--package`, `--pin`                                                                                                                                                                                           |
| `verify-transcript` | Audit a ceremony transcript against VK/PK files and the chain link                   | (see `ZKLOGIN_CEREMONY.md`)                                                                                                                                                                                    |
| `salt-key`          | Verify an encrypted salt key file read-only (backup drill) and print its fingerprint | `--path` (default: `<data_dir>/../kanari-zklogin-salt/salt-master.key`); passphrase via env / secret file                                                                                                      |

Example (proof mode, end-to-end):

```powershell
$env:KANARI_ZKLOGIN_SALT_SERVICE_URL = "https://node.example:19001"

# 1. Fetch the public proving key once (cache it; ~42 MiB)
Invoke-WebRequest "https://node.example:19001/zklogin/pk" -OutFile ceremony.pk

# 2. Login (browser) — session + address derivation via the salt service
kanari zklogin login --salt-service https://node.example:19001

# 3. Generate the privacy proof package
kanari zklogin prove --pk ceremony.pk --out proof-package.json

# 4. Verify offline against the on-chain pinned VK fingerprint
kanari zklogin verify-proof --package proof-package.json --pin <vk_fingerprint_hex>
```

`setup-circuit` exists for development and ceremony rehearsal only. Its
output must never be treated as canonical; production uses the MPC
ceremony PK whose VK is pinned on-chain (§3).

### 2.3 RPC endpoint contract

#### `GET /zklogin/pk` — proving key download

| Case                                    | Response                                     |
| --------------------------------------- | -------------------------------------------- |
| PK configured and within the 64 MiB cap | `200 application/octet-stream`, raw PK bytes |
| No PK path configured, or file missing  | `404` text/plain                             |
| Configured PK exceeds the size cap      | `413` text/plain                             |

#### `POST /zklogin/salt` — salt recovery

Request (`application/json`; hex fields accept an optional `0x` prefix):

```json
{
  "jwt": "<google id_token>",
  "ephemeral_pubkey": "<hex>",
  "randomness": "<hex, exactly 32 bytes>",
  "max_epoch": 123,
  "ephemeral_sig": "<hex signature over the salt-request digest>"
}
```

Success: `200 {"salt_hex": "<hex>"}`.

| Case                                                                        | Response                    |
| --------------------------------------------------------------------------- | --------------------------- |
| Salt service not configured on this node (no encrypted key / no passphrase) | `404` text/plain            |
| Admission policy not installed / no pinned JWKS                             | `503` text/plain            |
| Malformed hex, or `randomness` not 32 bytes                                 | `400` text/plain            |
| Incomplete JSON body                                                        | `422` (framework extractor) |
| JWT / nonce-binding / ephemeral-possession verification fails               | `401` text/plain            |

The service is custodial by design (Sui/Enoki model): its operator's
master key determines every served salt. The request proves possession
of the ephemeral secret and a valid, nonce-bound JWT before anything
is derived, so the endpoint cannot be used as a salt oracle for other
accounts.

### 2.4 Proof-mode notes

- The proof binds `(salt, sub/commitments, randomness, address,
max_epoch, vk fingerprint)`; admission extracts the address from the
  verified proof and requires equality with the bundle sender.
- The VK that matters is the one whose **fingerprint is pinned
  on-chain** (§3). A proof produced under an attacker ceremony verifies
  cryptographically yet is rejected at admission because its VK is not
  pinned (covered by `proof_mode_rejects_attacker_ceremony_end_to_end`).
- Removing the last pin is a valid governance action; effect: proof
  mode stops working (fail-closed) until a new pin is added. JWT mode
  is unaffected.

## 3. Contract: `kanari_system::authenticator_state`

The pin registry is a single shared Move object created at genesis.
Its `admin` field is retargeted at genesis to the governance/DAO
address (from the framework placeholder); only `admin` may rotate pins.
Nodes read the pin list from this object at startup — **rotation is a
governance transaction, not a node config edit.**

Location:
`crates/kanari-frameworks/packages/kanari-system/sources/crypto/authenticator_state.move`

### 3.1 State

```move
struct AuthenticatorState has key, store {
    id: UID,
    admin: address,
    vk_pins: vector<vector<u8>>   // each pin: 32-byte ceremony VK fingerprint
}
```

### 3.2 Views (anyone)

| Function                   | Returns                                         |
| -------------------------- | ----------------------------------------------- |
| `admin(state)`             | address allowed to rotate pins                  |
| `vk_pins(state)`           | `&vector<vector<u8>>` — all pinned fingerprints |
| `vk_pin_count(state)`      | `u64` — number of pins                          |
| `contains_pin(state, pin)` | `bool` — membership test                        |

### 3.3 Writes (admin only)

```move
public fun add_vk_pin(state: &mut AuthenticatorState, pin: vector<u8>, ctx: &TxContext)
public fun remove_vk_pin(state: &mut AuthenticatorState, pin: &vector<u8>, ctx: &TxContext)
```

Rules and abort codes:

| Condition                          | Abort                 |
| ---------------------------------- | --------------------- |
| Sender is not `state.admin`        | `E_NOT_ADMIN = 1`     |
| Pin already present (`add_vk_pin`) | `E_DUPLICATE_PIN = 2` |
| Pin not present (`remove_vk_pin`)  | `E_PIN_NOT_FOUND = 3` |
| Pin length ≠ 32 bytes              | `E_INVALID_PIN = 4`   |

### 3.4 Calling the contract (pin lifecycle)

1. Run the ceremony and produce the transcript; read
   `vk_fingerprint_hex` (32 bytes) from it (see `ZKLOGIN_CEREMONY.md`).
2. From the **admin/DAO address**, submit a transaction calling
   `add_vk_pin(shared_state, pin_bytes, ctx)` with the shared
   `AuthenticatorState` object as input.
3. Restart nodes (or roll the binary): at startup each node loads the
   pin list, installs it into the admission policy, and logs
   `installed N zkLogin VK pin(s) from authenticator state`.
4. Rotation = `remove_vk_pin` (old) + `add_vk_pin` (new) in governance
   transactions, then node restart. There is deliberately no env-based
   VK override.

### 3.5 What the node enforces with the pins

- Proof-mode admission requires the bundle's VK fingerprint to be in
  `vk_pins`; empty list ⇒ all proof bundles rejected.
- Pins are installed only from chain state. Environment variables
  cannot add, remove, or override them (asserted in
  `crates/kanari-crypto/tests/unit/zk_authenticator_tests.rs`:
  "env must not supply VK pins (state is authoritative)").

## 4. Security notes

- **Fail-closed by construction.** No env → no admission. No
  passphrase → no salt service. No pin → no proof mode. Malformed
  config → startup error, never a half-open trust root.
- **Salt key at rest.** The key file is AES-256-GCM + Argon2id
  encrypted, written atomically, and restricted to the node user
  (`0600` on Unix; `icacls`-scoped ACL on Windows, enforced before the
  file is published). An unrestricted or plaintext key file is never
  created or accepted.
- **Passphrase custody.** The passphrase comes from the process
  environment or a secret file; use the file form with Docker/K8s
  secrets or a KMS-injected path on shared hosts. Prefer injecting
  secrets this way over embedding them in service unit files.
- **Backup verifiability.** Record the startup key fingerprint with the
  backup and re-run `kanari zklogin salt-key` against the backup
  periodically. A matching fingerprint proves the backup restores the
  same network addresses.
- **Residual operational risk (not closable by code).** The passphrase
  still lives on the host (env or secret file); a root-level attacker
  who reads both the key file and the secret can derive every served
  salt. Only external custody — KMS/HSM with policy-gated unwrap — plus
  host hardening removes that class of risk; the code boundary for it
  is `shared_crypto::salt_key` (single place that
  resolves and decrypts the key).
- **Replay protection.** Admission records accepted bundle digests in
  a TTL-bounded replay guard (`KANARI_ZKLOGIN_REPLAY_TTL_SECS`); a
  rejected attempt does not burn the honest sender's slot.
- **Transport.** Salt-service and PK URLs must be HTTPS (loopback
  excepted in development). Plaintext HTTP release configurations are
  rejected by clients.
- **Ceremony honesty.** `setup-circuit` (single-contributor) is a
  development tool. Production trust requires the MPC ceremony and
  transcript verification described in `ZKLOGIN_CEREMONY.md`; an
  independent audit of the circuit/ceremony remains outstanding.

## 4.1 Production readiness gates

Code-side items are complete and covered by tests. The remaining gates
require people/network operations outside this repository, and must be
tracked as release blockers rather than assumed:

| Gate                                                                                                                      | Owner             | Evidence required                                                                             |
| ------------------------------------------------------------------------------------------------------------------------- | ----------------- | --------------------------------------------------------------------------------------------- |
| KMS/HSM (or equivalent) custody for the salt passphrase, no long-lived secret readable by a compromised host              | Operator security | KMS key policy + unwrap audit trail; `salt_key` passphrase sourced from the KMS-injected file |
| Encrypted offline backup of key + passphrase, restore drill with matching `kanari zklogin salt-key` fingerprint           | Operator          | Dated drill record with fingerprint                                                           |
| Multi-node epoch committee rotation drill on a real network (partition window, boundary checkpoint, non-member sync-only) | Infra             | Runbook + observed logs across the epoch boundary                                             |
| Independent security audit of the zkLogin circuit, ceremony, and node admission path                                      | External auditor  | Published audit report with findings closed                                                   |
| MPC ceremony (production VK pinned on-chain, transcript verified)                                                         | Multi-party       | `verify-transcript` output + on-chain pin transaction                                         |

## 5. Troubleshooting

| Symptom                                                        | Likely cause                                                                   | Fix                                                                                                  |
| -------------------------------------------------------------- | ------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------- |
| Salt endpoint `404`                                            | Salt service not configured: no passphrase env, or key file missing/unreadable | Set `KANARI_ZKLOGIN_SALT_PASSPHRASE`; check the startup log for the exact reason                     |
| Salt endpoint `503`                                            | Admission policy not installed, or no pinned JWKS                              | Set the §1.1 env vars (issuers, audiences, JWKS) and restart                                         |
| Log: `cannot decrypt salt master key`                          | Wrong `KANARI_ZKLOGIN_SALT_PASSPHRASE` / secret file                           | Use the passphrase the file was encrypted/migrated with                                              |
| Log: `both ...SALT_PASSPHRASE and ..._FILE are set`            | Two passphrase sources configured                                              | Keep exactly one                                                                                     |
| Log: `cannot restrict permissions on ...`                      | `icacls` failed (Windows) or `chmod` failed (Unix)                             | Fix directory/file permissions or run as the node user; key writing is refused until then            |
| Log: `legacy plaintext salt master key ... no longer accepted` | Old plaintext key file and no passphrase set                                   | Set the passphrase; first start migrates in place with the same key                                  |
| Log: `installed 0 zkLogin VK pin(s)` / proof bundles rejected  | No pin on-chain, or node not restarted after pinning                           | Pin via §3.4 from the admin address; restart the node                                                |
| `/zklogin/pk` `404`                                            | PK path unset or `ceremony.pk` missing at `<data_dir>/zklogin/`                | Place the ceremony PK there or set `KANARI_ZKLOGIN_PK_PATH`                                          |
| JWT rejected after working before                              | Google rotated signing keys (`kid` retired)                                    | Refresh the pinned JWKS file (§1.4) and restart                                                      |
| Login works, address differs per device                        | Clients not using the same salt service URL                                    | Set the same `KANARI_ZKLOGIN_SALT_SERVICE_URL` everywhere; device-local salts do not exist by design |
