function Get-LanIpAddress {
    $adapters = Get-NetAdapter -ErrorAction SilentlyContinue |
        Where-Object {
            $_.Status -eq 'Up' -and
            $_.InterfaceDescription -notmatch 'Virtual|vEthernet|Hyper-V|Docker|VMware|Loopback'
        }

    foreach ($adapter in $adapters) {
        $ip = Get-NetIPAddress -InterfaceIndex $adapter.ifIndex -AddressFamily IPv4 -ErrorAction SilentlyContinue |
            Where-Object {
                $_.IPAddress -notmatch '^127\.' -and
                $_.IPAddress -notmatch '^169\.254\.'
            } |
            Select-Object -First 1
        if ($ip) {
            return $ip.IPAddress
        }
    }

    return (
        Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue |
            Where-Object {
                $_.IPAddress -notmatch '^127\.' -and
                $_.IPAddress -notmatch '^169\.254\.'
            } |
            Select-Object -First 1
    ).IPAddress
}

function Get-NodePorts {
    param(
        [int]$NodeId,
        [int]$BasePeerPort,
        [int]$BaseRpcPort
    )

    $offset = ($NodeId - 1) * 10
    return @{
        P2pPort = $BasePeerPort + $offset
        RpcPort = $BaseRpcPort + $offset
    }
}

function Get-NodeDataDir {
    param(
        [int]$NodeId,
        [string]$DataDir,
        [string]$BaseDataDir
    )

    if ($DataDir -ne "") {
        return $DataDir
    }

    return (Join-Path $BaseDataDir "node$NodeId")
}

function Get-GenesisManifestPath {
    param(
        [string]$Network,
        [string]$GenesisPath = ""
    )

    if (-not [string]::IsNullOrWhiteSpace($GenesisPath)) {
        return [System.IO.Path]::GetFullPath($GenesisPath)
    }

    $repoRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot "..\..\.."))
    return Join-Path $repoRoot (Join-Path "crates/kanari-genesis" "$Network-genesis.json")
}

function Get-NodeRpcUrl {
    param(
        [string]$HostIp,
        [int]$RpcPort
    )

    $cert = [Environment]::GetEnvironmentVariable("KANARI_RPC_TLS_CERT")
    $key = [Environment]::GetEnvironmentVariable("KANARI_RPC_TLS_KEY")
    if (($null -eq $cert) -ne ($null -eq $key)) {
        throw "KANARI_RPC_TLS_CERT and KANARI_RPC_TLS_KEY must be set together."
    }
    if ($null -ne $cert -and
        ([string]::IsNullOrWhiteSpace($cert) -or [string]::IsNullOrWhiteSpace($key))) {
        throw "KANARI_RPC_TLS_CERT and KANARI_RPC_TLS_KEY must not be empty."
    }

    $scheme = if ($null -ne $cert) { "https" } else { "http" }
    if ($HostIp) {
        return "$scheme`://$HostIp`:$RpcPort"
    }

    return "$scheme`://127.0.0.1:$RpcPort"
}

function Get-RpcConnectHost {
    param(
        [string]$RpcHost,
        [string]$LanIp
    )

    if ([string]::IsNullOrWhiteSpace($RpcHost)) {
        return "127.0.0.1"
    }

    if ($RpcHost -eq "0.0.0.0" -or $RpcHost -eq "::") {
        if ($LanIp) {
            return $LanIp
        }
        return "127.0.0.1"
    }

    if ($RpcHost -eq "localhost") {
        return "127.0.0.1"
    }

    return $RpcHost
}

function Find-KanariNodeExecutable {
    $localBuilds = @(
        @{
            Path = Join-Path $PSScriptRoot "..\..\..\target\release\kanari-node.exe"
            Kind = "release"
            Color = "Green"
        },
        @{
            Path = Join-Path $PSScriptRoot "..\..\..\target\debug\kanari-node.exe"
            Kind = "debug"
            Color = "Yellow"
        }
    ) | Where-Object { Test-Path $_.Path } | ForEach-Object {
        $resolvedPath = (Resolve-Path $_.Path).Path
        @{
            Path = $resolvedPath
            Kind = $_.Kind
            Color = $_.Color
            LastWriteTimeUtc = (Get-Item $resolvedPath).LastWriteTimeUtc
        }
    }

    if ($localBuilds.Count -gt 0) {
        $selected = $localBuilds | Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
        return @{
            Path = $selected.Path
            Label = "Using newest local $($selected.Kind) build: $($selected.Path) (built $($selected.LastWriteTimeUtc.ToString('u')))"
            Color = $selected.Color
        }
    }

    if (Get-Command kanari-node -ErrorAction SilentlyContinue) {
        return @{
            Path = "kanari-node"
            Label = "Using kanari-node from PATH"
            Color = "Green"
        }
    }

    throw "kanari-node executable not found"
}

function Invoke-KanariJsonRpc {
    param(
        [string]$RpcUrl,
        [string]$Method,
        [hashtable]$Params = @{},
        [int]$RequestId = 1
    )

    $body = @{
        jsonrpc = "2.0"
        method = $Method
        params = $Params
        id = $RequestId
    } | ConvertTo-Json -Depth 8

    # The RPC enforces KANARI_RPC_AUTH_TOKEN when it is set: forward it so
    # health checks work on secured nodes instead of failing with 401.
    $headers = @{}
    if (-not [string]::IsNullOrWhiteSpace($env:KANARI_RPC_AUTH_TOKEN)) {
        $headers["Authorization"] = "Bearer $($env:KANARI_RPC_AUTH_TOKEN)"
    }

    return Invoke-RestMethod -Uri $RpcUrl -Method Post -Body $body -ContentType "application/json" -Headers $headers -TimeoutSec 5
}

function Get-NodeHealthStatus {
    param(
        [string]$RpcUrl
    )

    $response = Invoke-KanariJsonRpc -RpcUrl $RpcUrl -Method "kanari_health" -RequestId 1
    return $response.result
}

function Get-NodeStats {
    param(
        [string]$RpcUrl
    )

    $response = Invoke-KanariJsonRpc -RpcUrl $RpcUrl -Method "kanari_getStats" -RequestId 2
    return $response.result
}

function Test-NodeHealth {
    param(
        [string]$RpcUrl,
        [int]$NodeId,
        [switch]$RequireBootstrappedState
    )

    try {
        $health = Get-NodeHealthStatus -RpcUrl $RpcUrl

        if (-not $health) {
            Write-Host "Node $NodeId health check returned no result." -ForegroundColor Yellow
            return
        }

        $status = $health.status
        $network = $health.network
        $supplyOk = $health.supply_invariants_ok
        $failFast = $health.fail_fast_enabled
        $strictPersistence = $health.strict_persistence_required
        $strictRoots = $health.strict_checkpoint_roots
        $persistentStorage = $health.persistent_storage_available

        if ($status -eq "ok" -and $supplyOk) {
            Write-Host "Node $NodeId health OK | network=$network | fail-fast=$failFast | strict-persistence=$strictPersistence | strict-roots=$strictRoots | persisted=$persistentStorage | $RpcUrl" -ForegroundColor Green
        } else {
            $detail = $health.supply_invariant_error
            Write-Host "Node $NodeId health DEGRADED | network=$network | fail-fast=$failFast | strict-persistence=$strictPersistence | strict-roots=$strictRoots | persisted=$persistentStorage | $RpcUrl" -ForegroundColor Yellow
            if ($detail) {
                Write-Host "  Supply invariant error: $detail" -ForegroundColor Yellow
            }
        }

        if ($RequireBootstrappedState) {
            $stats = Get-NodeStats -RpcUrl $RpcUrl

            if (-not $stats) {
                throw "Node $NodeId stats request returned no result."
            }

            if (($stats.total_supply -as [long]) -le 0) {
                throw "Node $NodeId reports total_supply=0 after startup."
            }

            Write-Host "Node $NodeId stats OK | total_supply=$($stats.total_supply) | owners=$($stats.total_owners)" -ForegroundColor Green
        }
    } catch {
        Write-Host "Node $NodeId health check failed at $RpcUrl : $($_.Exception.Message)" -ForegroundColor Yellow
    }
}
