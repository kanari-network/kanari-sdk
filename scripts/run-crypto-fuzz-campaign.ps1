param(
    # Kept for CI compatibility (workflows still pass Hours/Minutes); the
    # campaign no longer loops until a deadline — it runs a single pass.
    [ValidateRange(0, 168)]
    [int]$Hours = 8,

    [ValidateRange(0, 10080)]
    [int]$Minutes = 0,

    [ValidateRange(1, 1000000)]
    [int]$Cases = 4096,

    [ValidateRange(1, 256)]
    [int]$Workers = 1,

    [switch]$SkipClippy,

    [switch]$SkipAudit
)

$ErrorActionPreference = 'Stop'

# Run a cargo command and fail the campaign immediately if it fails.
# Windows PowerShell does not stop on native-command non-zero exits under
# $ErrorActionPreference, so check $LASTEXITCODE explicitly (fail fast).
function Invoke-CheckedCargo {
    param([string[]]$CargoArgs)
    & cargo @CargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo $($CargoArgs -join ' ') failed with exit code $LASTEXITCODE"
    }
}

$repoRoot = Resolve-Path (Join-Path $PSScriptRoot '..')

Write-Host "Kanari crypto fuzz/dependency campaign (single pass)"
Write-Host "  cases=$Cases workers=$Workers"

Push-Location $repoRoot
try {
    $previousCases = $env:KANARI_CRYPTO_PROPTEST_CASES
    $env:KANARI_CRYPTO_PROPTEST_CASES = [string]$Cases

    if (-not $SkipClippy) {
        Invoke-CheckedCargo @('clippy', '-p', 'kanari-crypto', '--all-features', '--', '-D', 'warnings')
    }

    if (-not $SkipAudit) {
        Invoke-CheckedCargo @('audit', '-q')
    }

    Invoke-CheckedCargo @('test', '-p', 'kanari-crypto', '--all-features', '--test', 'fuzz_tests', '--', "--test-threads=$Workers")
    Invoke-CheckedCargo @('test', '-p', 'kanari-crypto', '--all-features', '--test', 'key_test', '--', "--test-threads=$Workers")
    Invoke-CheckedCargo @('test', '-p', 'kanari-crypto', '--all-features', '--test', 'signatures_test', '--', "--test-threads=$Workers")
    Invoke-CheckedCargo @('test', '-p', 'kanari-crypto', '--all-features', '--test', 'compatibility_test', '--', "--test-threads=$Workers")
}
finally {
    if ($null -eq $previousCases) {
        Remove-Item Env:\KANARI_CRYPTO_PROPTEST_CASES -ErrorAction SilentlyContinue
    }
    else {
        $env:KANARI_CRYPTO_PROPTEST_CASES = $previousCases
    }
    Pop-Location
}

Write-Host "Kanari crypto fuzz/dependency campaign completed: suite passed."
