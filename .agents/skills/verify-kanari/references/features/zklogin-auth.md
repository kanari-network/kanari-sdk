# zkLogin and auth

## Sub-features

- zkLogin admission policy: issuer/audience allowlists, pinned JWKS
- Salt service: per-account salt derived from the master key (HMAC)
- Salt master key file: encrypted at rest, owner-only permissions,
  create-if-absent
- Proving key distribution (`/zklogin/pk`)
- Ephemeral keypair / nonce / JWT verification
- Authenticator state and VK pins
- Deny list

## How to get to it (user POV)

- Log in with a zkLogin wallet (`kanari zklogin login`)
- Request a salt from a node (`POST /zklogin/salt`)
- Fetch the proving key (`GET /zklogin/pk`)

## Driving it with verify-kanari

- `cargo test -p shared-crypto --lib salt_key`
- `cargo test -p kanari-crypto --lib zklogin`
- `cargo test -p kanari-rpc-server --lib zklogin` (pk endpoint, salt service)
- `cargo test -p kanari-system-natives --lib crypto`
- Live: `curl -s http://127.0.0.1:19001/zklogin/pk -H "Authorization: Bearer $env:KANARI_RPC_AUTH_TOKEN" -o pk.bin`

Evidence: derived address stability across password changes, salt equality
across concurrent starts, 401/400/503 responses for bad requests.

## Gotchas

- The salt master key is the root of every zkLogin address: never overwrite
  it. Creation is exclusive (`hard_link`, never rename-over).
- The BIP39 passphrase for HD derivation is `""`, never the keystore password:
  rotating a password must not change addresses.
- `LoadedSaltKey` redacts its key in `Debug`; do not add a raw field print.
- Passphrase-file permission checks are Unix-only.
- `derive_address` aborts on malformed hex output; it never returns an empty
  address.
- The salt service runs JWT/RSA verification on the blocking pool: it holds a
  std mutex.
