param(
    [switch]$NoFetch
)

$ErrorActionPreference = 'Stop'

$repoRoot = Resolve-Path (Join-Path $PSScriptRoot '..')
Push-Location $repoRoot
try {
    $auditArgs = @(
        'audit',
        '--ignore', 'RUSTSEC-2026-0118', # hickory-proto optional mDNS lock entry; production default disables p2p-mdns.
        '--ignore', 'RUSTSEC-2026-0119'  # hickory-proto optional mDNS lock entry; production default disables p2p-mdns.
    )
    if ($NoFetch) {
        $auditArgs += '--no-fetch'
    }

    cargo @auditArgs
    cargo clippy --workspace --all-targets --quiet -- -D warnings
}
finally {
    Pop-Location
}
