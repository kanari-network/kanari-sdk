param(
    [ValidateRange(1, 86400)]
    [int]$SecondsPerTarget = 300,

    [ValidateSet('none', 'address')]
    [string]$Sanitizer = 'address',

    [ValidateRange(1, 256)]
    [int]$Workers = 4,

    [ValidateRange(1, 1000000)]
    [int]$CryptoCases = 8192
)

$ErrorActionPreference = 'Stop'

$repoRoot = Resolve-Path (Join-Path $PSScriptRoot '..')

Write-Host "Kanari ULTIMATE fuzz campaign"
Write-Host "  seconds_per_target=$SecondsPerTarget sanitizer=$Sanitizer workers=$Workers crypto_cases=$CryptoCases"

Push-Location $repoRoot
try {
    & (Join-Path $repoRoot 'scripts/run-libfuzzer-campaign.ps1') -SecondsPerTarget $SecondsPerTarget -Sanitizer $Sanitizer
    if ($LASTEXITCODE -ne 0) { throw "run-libfuzzer-campaign failed with exit code $LASTEXITCODE" }

    & (Join-Path $repoRoot 'scripts/run-fuzz-campaign.ps1') -Workers $Workers -IncludeIgnoredLongRuns
    if ($LASTEXITCODE -ne 0) { throw "run-fuzz-campaign failed with exit code $LASTEXITCODE" }

    & (Join-Path $repoRoot 'scripts/run-crypto-fuzz-campaign.ps1') -Cases $CryptoCases -Workers $Workers
    if ($LASTEXITCODE -ne 0) { throw "run-crypto-fuzz-campaign failed with exit code $LASTEXITCODE" }
}
finally {
    Pop-Location
}

Write-Host "Kanari ULTIMATE fuzz campaign completed: all suites passed."
