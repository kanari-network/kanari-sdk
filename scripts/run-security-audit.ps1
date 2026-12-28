param(
    [switch]$NoFetch
)

$ErrorActionPreference = 'Stop'

$repoRoot = Resolve-Path (Join-Path $PSScriptRoot '..')
Push-Location $repoRoot
try {
    $productionTree = (cargo tree -p kanari-node --edges normal,build | Out-String)
    if ($LASTEXITCODE -ne 0) {
        throw 'Unable to inspect the kanari-node production dependency graph'
    }
    foreach ($blockedCrate in @('im', 'sized-chunks')) {
        if ($productionTree -match "(?m)^\s*$([regex]::Escape($blockedCrate))\s+v") {
            throw "$blockedCrate is present in the kanari-node production dependency graph"
        }
    }
    Write-Host 'Production dependency gate passed: known unsound Move-tooling crates are not in kanari-node normal/build dependencies.'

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
