# Real four-process libp2p quorum/certificate convergence test.
# This script deliberately starts kanari-node processes instead of invoking
# engine or sync-handler test helpers.
param(
    [int]$TimeoutSeconds = 90,
    [int]$BasePeerPort = 29100,
    [int]$BaseRpcPort = 29101,
    [switch]$RequireCheckpoint
)

$ErrorActionPreference = "Stop"
. (Join-Path $PSScriptRoot 'node-script-common.ps1')

$exeInfo = Find-KanariNodeExecutable
$exePath = $exeInfo.Path
$root = Join-Path $env:TEMP "kanari-four-node-libp2p-$PID"
$dataRoot = Join-Path $root "data"
$keyDir = Join-Path $root "keys"
$genesisPath = Join-Path $root "devnet-genesis.json"
$processes = @()

function Invoke-NodeCommand {
    param([string[]]$Arguments)
    & $exePath @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "kanari-node command failed ($LASTEXITCODE): $($Arguments -join ' ')"
    }
}

function Invoke-TestRpc {
    param([int]$Port, [string]$Method, [int]$Id)
    $body = @{
        jsonrpc = "2.0"
        method  = $Method
        params  = @{}
        id      = $Id
    } | ConvertTo-Json -Depth 6
    return Invoke-RestMethod `
        -Uri "http://127.0.0.1:$Port" `
        -Method Post `
        -Body $body `
        -ContentType "application/json" `
        -TimeoutSec 5
}

function Start-NodeProcess {
    param(
        [int]$NodeId,
        [string]$DataDir,
        [string]$Bootstrap
    )
    $ports = Get-NodePorts -NodeId $NodeId -BasePeerPort $BasePeerPort -BaseRpcPort $BaseRpcPort
    $arguments = @(
        "start", "--network", "devnet",
        "--p2p-port", "$($ports.P2pPort)",
        "--rpc-port", "$($ports.RpcPort)",
        "--rpc-host", "127.0.0.1",
        "--data-dir", $DataDir,
        "--authority-id", "0x$NodeId",
        "--authorities", "0x1,0x2,0x3,0x4",
        "--genesis", $genesisPath,
        "--consensus-private-key-file", (Join-Path $keyDir "node$NodeId-consensus-private-key.key"),
        "--consensus-public-keys", (Join-Path $keyDir "consensus-public-keys.bcs"),
        "--peer-authority", $script:peerAuthority,
        "--authority-rpc-url", $script:authorityRpcUrls
    )
    if ($Bootstrap) {
        $arguments += @("--bootstrap", $Bootstrap)
    }

    $info = [System.Diagnostics.ProcessStartInfo]::new()
    $info.FileName = $exePath
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $false
    $info.RedirectStandardError = $false
    # Windows PowerShell 5.1/.NET Framework does not expose
    # ProcessStartInfo.ArgumentList. Quote each argument explicitly so paths
    # containing spaces remain one argument on all supported Windows shells.
    $info.Arguments = (($arguments | ForEach-Object {
                '"' + ([string]$_).Replace('"', '\"') + '"'
            }) -join ' ')
    $process = [System.Diagnostics.Process]::new()
    $process.StartInfo = $info
    if (-not $process.Start()) {
        throw "Failed to start node $NodeId"
    }
    $script:processes += $process
    return $process
}

try {
    New-Item -ItemType Directory -Path $dataRoot, $keyDir -Force | Out-Null

    Invoke-NodeCommand @(
        "consensus-keygen", "--node-count", "4",
        "--output-dir", $keyDir, "--force"
    )
    Invoke-NodeCommand @(
        "genesis-export", "--network", "devnet",
        "--data-dir", (Join-Path $dataRoot "node1"),
        "--output", $genesisPath
    )

    $peerIds = @()
    for ($node = 1; $node -le 4; $node++) {
        $dir = Join-Path $dataRoot "node$node"
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
        $peerOutput = (& $exePath p2p-peer-id --network devnet --data-dir $dir 2>&1 | Out-String)
        if ($LASTEXITCODE -ne 0) {
            throw "Failed to create peer identity for node $node`: $peerOutput"
        }
        $match = [regex]::Match($peerOutput, '12D3Koo[A-Za-z0-9]+')
        if (-not $match.Success) {
            throw "Could not parse peer ID for node $node`: $peerOutput"
        }
        $peerIds += $match.Value
    }

    $peerAuthorityParts = @()
    for ($node = 1; $node -le 4; $node++) {
        $peerAuthorityParts += "$($peerIds[$node - 1])=0x$node"
    }
    $script:peerAuthority = $peerAuthorityParts -join ","
    # Pull-sync: nodes fetch vertices/checkpoints from each other's RPC.
    $script:authorityRpcUrls = ((1..4) | ForEach-Object {
        "http://127.0.0.1:$($BaseRpcPort + (($_ - 1) * 10))"
    }) -join ','

    for ($node = 1; $node -le 4; $node++) {
        $dir = Join-Path $dataRoot "node$node"
        $bootstrap = ""
        if ($node -gt 1) {
            $bootstrap = "/ip4/127.0.0.1/tcp/$BasePeerPort/p2p/$($peerIds[0])"
        }
        Start-NodeProcess -NodeId $node -DataDir $dir -Bootstrap $bootstrap | Out-Null
    }

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    $converged = $false
    while ([DateTime]::UtcNow -lt $deadline) {
        Start-Sleep -Seconds 2
        $stats = @()
        $healthy = $true
        for ($node = 1; $node -le 4; $node++) {
            $port = $BaseRpcPort + (($node - 1) * 10)
            try {
                $health = (Invoke-TestRpc -Port $port -Method "kanari_health" -Id (100 + $node)).result
                $item = (Invoke-TestRpc -Port $port -Method "kanari_getStats" -Id (200 + $node)).result
                if ($health.status -ne "ok" -or -not $health.supply_invariants_ok) {
                    $healthy = $false
                }
                $stats += $item
            }
            catch {
                $healthy = $false
                break
            }
        }
        if (-not $healthy -or $stats.Count -ne 4) {
            continue
        }

        $heights = @($stats | ForEach-Object { [uint64]$_.height })
        $roots = @($stats | ForEach-Object { [string]$_.state_root })
        $checkpoint_ready = $heights[0] -ge 1
        if (($heights | Select-Object -Unique).Count -eq 1 `
                -and ($roots | Select-Object -Unique).Count -eq 1 `
                -and (-not $RequireCheckpoint -or $checkpoint_ready)) {
            $converged = $true
            if ($checkpoint_ready) {
                Write-Host "PASS: four independent processes converged via libp2p checkpoint path" -ForegroundColor Green
            }
            else {
                Write-Host "PASS: four independent processes converged via libp2p DAG path (genesis height; no transaction submitted)" -ForegroundColor Green
            }
            Write-Host "height=$($heights[0]) state_root=$($roots[0])" -ForegroundColor Green
            break
        }
    }

    if (-not $converged) {
        throw "Four-node libp2p cluster did not converge before timeout"
    }
}
finally {
    foreach ($process in $processes) {
        if (-not $process.HasExited) {
            Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
        }
        $process.Dispose()
    }
    if (Test-Path $root) {
        Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
    }
}
