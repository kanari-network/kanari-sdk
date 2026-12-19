# zkLogin Manual (Setup, Usage, and On-Chain Calls)

This is the complete practical manual for zkLogin in this repository.

> **Important**
>
> - `setup-circuit` (local) is **demo-only** and generates toxic waste. Do not use it for production.
> - zkLogin admission is **fail-closed**. Missing policy/pin/configuration means zkLogin bundles are rejected.

## Related Document

- [ZKLOGIN_CEREMONY.md](ZKLOGIN_CEREMONY.md) - Ceremony and production trust checklist.

---

## 1. What zkLogin Is (Current Implementation)

- OIDC login + Groth16 binding proof flow.
- Ephemeral key is hybrid (Ed25519 + ML-DSA-65).
- Proof mode verifies binding (salt/sub/randomness) against a pinned VK fingerprint.
- On-chain VK pin registry is managed by `kanari_system::authenticator_state` (shared object, admin-controlled).

---

## 2. Prerequisites

- Rust/Cargo workspace builds successfully.
- Google OAuth Client ID (`aud`) for the intended flow.
- A reachable salt service endpoint (`<base>/zklogin/salt`).
- Node/operator access if you need to configure admission policy or pin VK on chain.

Check CLI:

```powershell
cargo run -p kanari -- zklogin --help
```

---

## 3. Local/Dev End-to-End Flow (Demo Only)

### Step 1: Generate PK/VK (Demo Setup)

This creates the proving key, verifying key, and transcript for the local demo circuit setup.

```powershell
cargo run -p kanari -- zklogin setup-circuit `
  --iss "https://accounts.google.com" `
  --aud "YOUR_GOOGLE_CLIENT_ID.apps.googleusercontent.com" `
  --out-pk .\zklogin.pk `
  --out-vk .\zklogin.vk `
  --contributor local-dev `
  --out-transcript .\zklogin.vk.transcript.json
```

Outputs:

- `zklogin.pk` (proving key)
- `zklogin.vk` (verifying key)
- `zklogin.vk.transcript.json` (contains `vk_fingerprint_hex`)

### Step 2: Get the VK Fingerprint (Pin)

The pin is the 32-byte VK fingerprint (64 hex characters).

```powershell
(Get-Content .\zklogin.vk.transcript.json | ConvertFrom-Json).vk_fingerprint_hex
```

You will use this value for:

- `zklogin verify-proof --pin ...`
- On-chain `add_vk_pin` (Move call)

### Step 3: Configure and Run Salt Service (Required for Login)

`zklogin login` always uses a salt service. Device-local salts are not supported.

Login calls:

- `POST <base>/zklogin/salt`

Example (client-side env):

```powershell
$env:KANARI_ZKLOGIN_SALT_SERVICE_URL="http://127.0.0.1:19001"
```

Notes:

- Loopback `http://127.0.0.1...` is allowed for development.
- Non-loopback endpoints must use `https://`.
- The node/service must be configured with salt key/passphrase settings (see Section 6).

### Step 4: Login (Create zkLogin Session)

```powershell
cargo run -p kanari -- zklogin login --salt-service "http://127.0.0.1:19001"
```

Or:

```powershell
$env:KANARI_ZKLOGIN_SALT_SERVICE_URL="http://127.0.0.1:19001"
cargo run -p kanari -- zklogin login
```

If login succeeds, a zkLogin session is saved locally and can be used by `prove`.

### Step 5: Generate Proof Package

```powershell
cargo run -p kanari -- zklogin prove `
  --pk .\zklogin.pk `
  --out .\zklogin-proof.json
```

For a specific session:

```powershell
cargo run -p kanari -- zklogin prove `
  --address 0xYOUR_ADDRESS `
  --pk .\zklogin.pk `
  --out .\zklogin-proof.json
```

### Step 6: Verify Proof Offline (Pinned)

```powershell
cargo run -p kanari -- zklogin verify-proof `
  --package .\zklogin-proof.json `
  --pin <VK_FINGERPRINT_HEX_64_CHARS>
```

Example:

```powershell
cargo run -p kanari -- zklogin verify-proof `
  --package .\zklogin-proof.json `
  --pin 1bb7cd8a4a10325a89109122e0222723679eb7591b8532eb0e0e54421de7756a
```

`--pin` is required. Unpinned verification is rejected.

---

## 4. On-Chain Pin Management (Move Calls)

Module:

- Package: `0x2`
- Module: `kanari_system::authenticator_state`
- Shared object: `AuthenticatorState` (created at genesis)

### Functions

| Function                                      | Access     | Purpose                        |
| --------------------------------------------- | ---------- | ------------------------------ |
| `add_vk_pin(state, pin: vector<u8>, ctx)`     | Admin only | Add a 32-byte VK fingerprint   |
| `remove_vk_pin(state, pin: &vector<u8>, ctx)` | Admin only | Remove a pinned VK fingerprint |
| `admin(state)`                                | View       | Admin address                  |
| `vk_pins(state)`                              | View       | Pinned VK fingerprints         |
| `vk_pin_count(state)`                         | View       | Pin count                      |
| `contains_pin(state, &pin)`                   | View       | Pin existence check            |

### Add VK Pin

```powershell
cargo run -p kanari -- move call `
  --package 0x2 `
  --module authenticator_state `
  --function add_vk_pin `
  --args 0x<AUTHENTICATOR_STATE_OBJECT_ID> hex:<VK_FINGERPRINT_HEX_64_CHARS>
```

### Remove VK Pin

```powershell
cargo run -p kanari -- move call `
  --package 0x2 `
  --module authenticator_state `
  --function remove_vk_pin `
  --args 0x<AUTHENTICATOR_STATE_OBJECT_ID> hex:<VK_FINGERPRINT_HEX_64_CHARS>
```

Notes:

- The signer must be the `AuthenticatorState` admin.
- If the pin list is empty, proof-mode zkLogin admission is rejected (fail-closed).
- The object ID is network-specific (from genesis/chain state).

---

## 5. Node/Operator Configuration (Admission and Services)

### 5.1 Admission Policy Environment Variables

Read at node startup. If values are malformed, startup fails (fail-closed behavior).

| Variable                              | Required                   | Purpose                                      |
| ------------------------------------- | -------------------------- | -------------------------------------------- |
| `KANARI_ZKLOGIN_ALLOWED_ISSUERS`      | JWT mode                   | Comma-separated issuer allow-list            |
| `KANARI_ZKLOGIN_ALLOWED_AUDIENCES`    | JWT mode                   | Comma-separated audience allow-list          |
| `KANARI_ZKLOGIN_JWKS_PATH`            | JWT mode (or JSON)         | JWKS snapshot file path                      |
| `KANARI_ZKLOGIN_JWKS_JSON`            | JWT mode (or PATH)         | Inline JWKS JSON (set only one of PATH/JSON) |
| `KANARI_ZKLOGIN_REPLAY_TTL_SECS`      | No                         | Replay guard TTL (default `3600`)            |
| `KANARI_ZKLOGIN_CHAIN_EPOCH`          | No                         | Starting validator epoch                     |
| `KANARI_ZKLOGIN_SALT_PASSPHRASE`      | Salt service               | Passphrase for encrypted salt master key     |
| `KANARI_ZKLOGIN_SALT_PASSPHRASE_FILE` | Salt service (alternative) | Passphrase file path (set only one source)   |
| `KANARI_ZKLOGIN_PK_PATH`              | No                         | Proving key path served by `/zklogin/pk`     |
| `KANARI_STATE_DB`                     | No                         | Data dir anchor for defaults                 |

### 5.2 Salt Service

- Login requires a salt service (`/zklogin/salt`).
- The salt master key is operator-controlled and sensitive.
- Use a passphrase/secret-file/KMS-backed secret injection for production.
- Use HTTPS outside loopback.

### 5.3 PK Hosting (Optional but Common)

- Nodes may serve the proving key via `GET /zklogin/pk`.
- `KANARI_ZKLOGIN_PK_PATH` overrides the default location.

---

## 6. Production Checklist (Summary)

1. Do **not** use local `setup-circuit` VK for production.
2. Run a real Groth16 ceremony and verify transcript (see `ZKLOGIN_CEREMONY.md`).
3. Pin only the ceremony VK fingerprint on-chain.
4. Configure node admission policy and salt service securely.
5. Use HTTPS for non-loopback endpoints.
6. Perform backup/restore drills and operational security hardening.
7. Complete external audit and readiness gates before production rollout.

---

## 7. Mobile and Prover Integration

- Proving is available via CLI (`kanari zklogin prove`) and FFI (`zklogin_prove`).
- Mobile apps still need full integration: login/session, salt service, matching PK/VK/pin.
- Proof generation is compute-heavy; measure on-device feasibility or use a prover service.
- VK pin rotation is an on-chain governance action (admin-only), not automatic in mobile apps.

---

## 8. Common Errors and Fixes

| Symptom                                        | Cause                                            | Fix                                                                        |
| ---------------------------------------------- | ------------------------------------------------ | -------------------------------------------------------------------------- |
| `Error: no zkLogin session found (...)`        | No saved login session                           | Run `kanari zklogin login` first                                           |
| `Error: no salt service configured ...`        | Missing salt service URL                         | Pass `--salt-service` or set `KANARI_ZKLOGIN_SALT_SERVICE_URL`             |
| `verify-proof` fails (pin mismatch)            | Wrong VK fingerprint or wrong proof/package pair | Use `vk_fingerprint_hex` from the same VK/setup used to generate the proof |
| Proof-mode rejected on chain                   | No pinned VK / policy not configured             | Pin VK on `AuthenticatorState` and verify node policy/startup config       |
| Login works but address differs across devices | Different salt service/master key context        | Use the same salt service URL/configuration consistently                   |
