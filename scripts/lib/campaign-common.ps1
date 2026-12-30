# Shared helpers for the fuzz/campaign scripts.
# Dot-source this file instead of redefining Invoke-CheckedCargo per script.

# Run a cargo command and fail the campaign immediately if it fails.
# Windows PowerShell does not stop on native-command non-zero exits under
# $ErrorActionPreference, so check $LASTEXITCODE explicitly (fail fast).
# With -WorkDir, the command runs inside that directory (e.g. a fuzz crate).
function Invoke-CheckedCargo {
    # CargoArgs first so positional calls `Invoke-CheckedCargo @('test', ...)`
    # keep working; -WorkDir is always passed by name.
    param(
        [string[]]$CargoArgs,
        [string]$WorkDir
    )
    if ($WorkDir) {
        Push-Location $WorkDir
        try {
            & cargo @CargoArgs
            if ($LASTEXITCODE -ne 0) {
                throw "cargo $($CargoArgs -join ' ') failed with exit code $LASTEXITCODE in $WorkDir"
            }
        }
        finally {
            Pop-Location
        }
    }
    else {
        & cargo @CargoArgs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo $($CargoArgs -join ' ') failed with exit code $LASTEXITCODE"
        }
    }
}
