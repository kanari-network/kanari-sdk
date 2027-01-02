# Security dependency audit policy

Run the local dependency/static audit with:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\run-security-audit.ps1
```

Current temporary RustSec risk acceptances:

- `RUSTSEC-2026-0118` / `RUSTSEC-2026-0119` (`hickory-proto 0.25.2`)
  - Source: optional `libp2p-mdns` lockfile entry from `libp2p`.
  - Mitigation: production default disables the `kanari-node/p2p-mdns` feature and `kanari-node`'s active dependency tree no longer includes `hickory-proto`.
  - Follow-up: remove the ignore when `libp2p` publishes a compatible release that moves mDNS to `hickory-proto >=0.26.1` or removes the vulnerable dependency path.
    Resolved acceptances (removed because the code no longer needs them):

- `RUSTSEC-2023-0071` (Marvin attack, `rsa < 0.10.0`)
  - Patched in `rsa >= 0.10.0`; workspace and nested `mysticeti` lockfiles pin `rsa 0.10.0`.
  - The ignore was removed from `deny.toml`, `third_party/mysticeti/deny.toml`,
    `.cargo/audit.toml`, and `scripts/run-security-audit.ps1`.
  - RS256 remains public-key verification only in `kanari-crypto`, `kanari-core`,
    and `kanari-system-natives`; no RSA private-key operation is exposed.

Do not add a new ignored advisory without recording:

1. the dependency path,
2. the production exposure,
3. the mitigation,
4. the removal condition.
