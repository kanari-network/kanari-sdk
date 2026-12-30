param(
    [ValidateRange(1, 86400)]
    [int]$SecondsPerTarget = 60,

    [ValidateSet('none', 'address')]
    [string]$Sanitizer = 'none',

    [string[]]$Targets = @(),

    [switch]$ListOnly
)

$ErrorActionPreference = 'Stop'

# On Windows/MSVC the ASAN runtime thunk (clang_rt.asan_dynamic_runtime_thunk)
# may only exist under a standalone LLVM install (e.g. scoop), where the MSVC
# linker does not look by default. Put that dir on LIB (link-time search) and
# PATH (runtime DLL) so `--sanitizer address` can link and run.
if ($Sanitizer -eq 'address') {
    $asanLib = Get-ChildItem -Path 'C:\Users\TaroPukpui\scoop\apps\llvm\current\lib\clang\*\lib\windows' -Directory -ErrorAction SilentlyContinue |
        Where-Object { Test-Path (Join-Path $_.FullName 'clang_rt.asan_dynamic_runtime_thunk-x86_64.lib') } |
        Select-Object -First 1 -ExpandProperty FullName
    if ($asanLib) {
        $env:LIB = "$asanLib;$env:LIB"
        $env:PATH = "$asanLib;$env:PATH"
        Write-Host "ASAN runtime dir added to LIB/PATH: $asanLib"
    }
    # MSVC ASAN support libs (stl_asan.lib / VCASAN.lib) are absent unless the
    # VS ASAN component is installed. Rust binaries do not use the MSVC STL,
    # so a stub archive suffices: VCASAN.lib only needs to define the marker
    # symbol __you_must_link_with_VCAsan_lib referenced by ASAN-built C++
    # objects (e.g. librocksdb-sys). Build the stubs once under %TEMP%.
    $stubDir = Join-Path $env:TEMP 'kanari-asan-stubs'
    $vcasanStub = Join-Path $stubDir 'VCASAN.lib'
    if (-not (Test-Path $vcasanStub)) {
        $clExe = Get-ChildItem 'C:\Program Files\Microsoft Visual Studio\*\*\VC\Tools\MSVC\*\bin\HostX64\x64\cl.exe' -ErrorAction SilentlyContinue |
            Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
        $libExe = if ($clExe) { Join-Path (Split-Path $clExe) 'lib.exe' }
        if ($clExe -and $libExe -and (Test-Path $libExe)) {
            New-Item -ItemType Directory -Force -Path $stubDir | Out-Null
            Set-Content -Path (Join-Path $stubDir 'vcasan_stub.cpp') -Value 'extern "C" { int __you_must_link_with_VCAsan_lib = 0; }'
            Push-Location $stubDir
            try {
                & $clExe /nologo /c vcasan_stub.cpp | Out-Null
                & $libExe /nologo /OUT:VCASAN.lib vcasan_stub.obj | Out-Null
                Copy-Item 'VCASAN.lib' 'stl_asan.lib' -Force
            }
            finally {
                Pop-Location
            }
            Write-Host "ASAN stub libs built in $stubDir"
        }
    }
    if (Test-Path $vcasanStub) {
        $env:LIB = "$stubDir;$env:LIB"
    }
}

. (Join-Path $PSScriptRoot 'lib/campaign-common.ps1')

$repoRoot = Resolve-Path (Join-Path $PSScriptRoot '..')
$fuzzCrates = @(
    @{ Name = 'kanari-core'; Path = (Join-Path $repoRoot 'crates/kanari-core/fuzz') },
    @{ Name = 'kanari-crypto'; Path = (Join-Path $repoRoot 'crates/kanari-crypto/fuzz') },
    @{ Name = 'kanari-move-runtime-v2'; Path = (Join-Path $repoRoot 'move-execution/v2/kanari-move-runtime-v2/fuzz') }
)

$allTargets = @()
foreach ($crate in $fuzzCrates) {
    if (-not (Test-Path $crate.Path)) { continue }
    Push-Location $crate.Path
    try {
        $names = & cargo +nightly fuzz list
        if ($LASTEXITCODE -ne 0) { throw "cargo fuzz list failed for $($crate.Name)" }
    }
    finally {
        Pop-Location
    }
    foreach ($name in $names) {
        $n = [string]$name
        if ([string]::IsNullOrWhiteSpace($n)) { continue }
        $allTargets += [pscustomobject]@{ Crate = $crate.Name; Path = $crate.Path; Target = $n.Trim() }
    }
}

if ($Targets.Count -gt 0) {
    $wanted = @{}
    foreach ($t in $Targets) { $wanted[[string]$t] = $true }
    $allTargets = @($allTargets | Where-Object { $wanted.ContainsKey($_.Target) -or $wanted.ContainsKey("$($_.Crate)/$($_.Target)") })
}

if ($ListOnly) {
    $allTargets | Format-Table -AutoSize
    exit 0
}

if ($allTargets.Count -eq 0) { throw 'No fuzz targets selected.' }

Write-Host "Kanari libFuzzer campaign"
Write-Host "  targets=$($allTargets.Count) seconds_per_target=$SecondsPerTarget sanitizer=$Sanitizer"

foreach ($t in $allTargets) {
    Write-Host "==> [$($t.Crate)] $($t.Target)"
    Invoke-CheckedCargo -WorkDir $t.Path -CargoArgs @(
        '+nightly', 'fuzz', 'run', $t.Target,
        '--sanitizer', $Sanitizer,
        '--',
        "-max_total_time=$SecondsPerTarget",
        '-print_final_stats=1'
    )
}

Write-Host "Kanari libFuzzer campaign completed."
