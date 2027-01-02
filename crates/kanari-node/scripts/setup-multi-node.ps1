# Kanari Multi-Node Launcher
param(
    [int]$NodeCount = 3,
    [ValidateSet("mainnet", "testnet", "devnet")]
    [string]$Network = "testnet",
    [string]$SourceNodeDataDir = "$env:USERPROFILE\.kanari\db\kanari-db",
    [string]$ReplicaBaseDataDir = "$env:USERPROFILE\.kanari\db\node-db",
    [int]$BasePeerPort = 19000,
    [int]$BaseRpcPort = 19001,
    [string]$RpcHost = "0.0.0.0",
    [switch]$ResetReplicaData,
    [switch]$ResetSourceData,
    [switch]$AllowUnsafeResetPath,
    [switch]$AllowReuseData,
    [string]$GenesisPath = "",
    [string]$SnapshotPath = "",
    [switch]$SkipHealthCheck,
    [string]$ConsensusKeyDir = "$env:USERPROFILE\.kanari\consensus-keys",
    [switch]$ResetConsensusKeys,
    [string]$PeerAuthority = "",
    [string]$PeerAuthorityFile = "",
    [string]$NodeConfigPath = ""
)

. (Join-Path $PSScriptRoot 'node-script-common.ps1')

if ([string]::IsNullOrWhiteSpace($NodeConfigPath)) {
    $NodeConfigPath = Join-Path $PSScriptRoot '..\..\..\config\node\validator.yaml'
}
if (-not (Test-Path -LiteralPath $NodeConfigPath -PathType Leaf)) {
    Write-Host "Node config not found: $NodeConfigPath" -ForegroundColor Red
    exit 1
}
$nodeConfigPathResolved = (Resolve-Path -LiteralPath $NodeConfigPath).Path

$genesisPath = Get-GenesisManifestPath -Network $Network -GenesisPath $GenesisPath

function Test-DirectoryHasEntries {
    param(
        [string]$Path
    )

    if (-not (Test-Path $Path)) {
        return $false
    }

    return $null -ne (Get-ChildItem -LiteralPath $Path -Force -ErrorAction SilentlyContinue | Select-Object -First 1)
}

function Get-SetupNodeDataDir {
    param(
        [int]$NodeId
    )

    if ($NodeId -eq 1) {
        return $SourceNodeDataDir
    }
    return Get-NodeDataDir -NodeId $NodeId -DataDir "" -BaseDataDir $ReplicaBaseDataDir
}

function Assert-SafeResetPath {
    param(
        [string]$Path,
        [string]$Label
    )

    if ($AllowUnsafeResetPath) {
        return
    }

    $fullPath = [System.IO.Path]::GetFullPath($Path)
    $fullTrim = $fullPath.TrimEnd([char[]]@('\', '/'))
    $kanariHome = [System.IO.Path]::GetFullPath((Join-Path $env:USERPROFILE ".kanari"))
    $kanariTrim = $kanariHome.TrimEnd([char[]]@('\', '/'))
    $homeTrim = ([System.IO.Path]::GetFullPath($env:USERPROFILE)).TrimEnd([char[]]@('\', '/'))
    $rootTrim = ([System.IO.Path]::GetPathRoot($fullPath)).TrimEnd([char[]]@('\', '/'))
    $kanariPrefix = $kanariTrim + [System.IO.Path]::DirectorySeparatorChar

    if ($fullTrim -eq $homeTrim -or $fullTrim -eq $kanariTrim -or $fullTrim -eq $rootTrim) {
        throw "$Label reset path is too broad: $fullPath"
    }

    if (-not $fullTrim.StartsWith($kanariPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "$Label reset path must be under $kanariTrim unless -AllowUnsafeResetPath is passed: $fullPath"
    }
}

Write-Host "Starting Kanari Multi-Node Setup..." -ForegroundColor Green
Write-Host ""

if ($NodeCount -lt 1) {
    Write-Host "NodeCount must be at least 1." -ForegroundColor Red
    exit 1
}

# kanari-node start refuses single-authority DAG startup outright; use >= 2
# nodes here, or the Local command for single-node local mode.

Write-Host "Node count: $NodeCount" -ForegroundColor Cyan
Write-Host "Network: $Network" -ForegroundColor Cyan
Write-Host "Source node data dir (node1): $SourceNodeDataDir" -ForegroundColor Cyan
Write-Host "Replica base data dir (node2..N): $ReplicaBaseDataDir" -ForegroundColor Cyan
Write-Host "RPC bind host: $RpcHost" -ForegroundColor Cyan
Write-Host "Node config: $nodeConfigPathResolved" -ForegroundColor Cyan
if (Test-Path Env:KANARI_RPC_ALLOWED_HOSTS) {
    Write-Host "Warning: KANARI_RPC_ALLOWED_HOSTS is set and will override rpc.allowed_hosts from the node config." -ForegroundColor Yellow
}
Write-Host "Allow reuse existing data: $AllowReuseData" -ForegroundColor Cyan
Write-Host "Consensus key dir: $ConsensusKeyDir" -ForegroundColor Cyan
Write-Host "Peer-authority mapping: $(if ($PeerAuthority) { $PeerAuthority } elseif ($PeerAuthorityFile) { $PeerAuthorityFile } else { 'auto from node identities' })" -ForegroundColor Cyan
Write-Host "Genesis manifest: $genesisPath" -ForegroundColor Cyan
if (-not [string]::IsNullOrWhiteSpace($SnapshotPath)) {
    Write-Host "State snapshot: $SnapshotPath" -ForegroundColor Cyan
}
Write-Host ""

if (-not (Test-Path $SourceNodeDataDir)) {
    New-Item -ItemType Directory -Path $SourceNodeDataDir -Force | Out-Null
}
if (-not (Test-Path $ReplicaBaseDataDir)) {
    New-Item -ItemType Directory -Path $ReplicaBaseDataDir -Force | Out-Null
}

$existingReplicaDirs = @()
for ($i = 2; $i -le $NodeCount; $i++) {
    $nodeDir = Join-Path $ReplicaBaseDataDir "node$i"
    if (Test-DirectoryHasEntries -Path $nodeDir) {
        $existingReplicaDirs += $nodeDir
    }
}

$sourceHasExistingData = Test-DirectoryHasEntries -Path $SourceNodeDataDir
$hasReusableData = $sourceHasExistingData -or $existingReplicaDirs.Count -gt 0

if ($hasReusableData -and -not $AllowReuseData -and (-not $ResetSourceData -or -not $ResetReplicaData)) {
    Write-Host ""
    Write-Host "Refusing to launch multi-node cluster with reused data by default." -ForegroundColor Red
    Write-Host "This is a common cause of checkpoint/state-root divergence between nodes." -ForegroundColor Red
    if ($sourceHasExistingData) {
        Write-Host "Existing source data detected: $SourceNodeDataDir" -ForegroundColor Yellow
    }
    foreach ($nodeDir in $existingReplicaDirs) {
        Write-Host "Existing replica data detected: $nodeDir" -ForegroundColor Yellow
    }
    Write-Host ""
    Write-Host "Use one of these options:" -ForegroundColor Cyan
    Write-Host "  1. Fresh start: .\setup-multi-node.ps1 -NodeCount $NodeCount -ResetSourceData -ResetReplicaData" -ForegroundColor Cyan
    Write-Host "  2. Reuse intentionally: add -AllowReuseData" -ForegroundColor Cyan
    exit 1
}

if ($ResetSourceData) {
    Write-Host "ResetSourceData enabled: clearing source node database..." -ForegroundColor Yellow
    Assert-SafeResetPath -Path $SourceNodeDataDir -Label "SourceNodeDataDir"
    Get-ChildItem -LiteralPath $SourceNodeDataDir -Force -ErrorAction SilentlyContinue |
        Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
} else {
    Write-Host "Preserving source node database for node1." -ForegroundColor Cyan
}

if ($ResetReplicaData) {
    Write-Host "ResetReplicaData enabled: clearing replica node databases..." -ForegroundColor Yellow
    for ($i = 2; $i -le $NodeCount; $i++) {
        $nodeDir = Join-Path $ReplicaBaseDataDir "node$i"
        if (Test-Path $nodeDir) {
            Assert-SafeResetPath -Path $nodeDir -Label "Replica node$i"
            Remove-Item -LiteralPath $nodeDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
} else {
    Write-Host "Preserving replica node databases. Use -ResetReplicaData for a fresh sync set." -ForegroundColor Cyan
}

$authorities = @()
for ($i = 1; $i -le $NodeCount; $i++) {
    $authorities += "0x$i"
}
$authoritiesStr = $authorities -join ","

Write-Host "Authority committee: $authoritiesStr" -ForegroundColor Cyan

try {
    $exeInfo = Find-KanariNodeExecutable
    $exePath = $exeInfo.Path
    Write-Host $exeInfo.Label -ForegroundColor $exeInfo.Color
} catch {
    Write-Host 'Error: kanari-node executable not found! Build it first with: cargo build -p kanari-node' -ForegroundColor Red
    exit 1
}

if ($ResetConsensusKeys -and (Test-Path $ConsensusKeyDir)) {
    Write-Host "ResetConsensusKeys enabled: clearing consensus keys..." -ForegroundColor Yellow
    Assert-SafeResetPath -Path $ConsensusKeyDir -Label "ConsensusKeyDir"
    Remove-Item -LiteralPath $ConsensusKeyDir -Recurse -Force -ErrorAction SilentlyContinue
}

$publicKeysPath = Join-Path $ConsensusKeyDir "consensus-public-keys.bcs"
$missingConsensusKeys = -not (Test-Path $publicKeysPath)
for ($i = 1; $i -le $NodeCount; $i++) {
    $privateKeyPath = Join-Path $ConsensusKeyDir "node$i-consensus-private-key.key"
    $legacyPrivateKeyPath = Join-Path $ConsensusKeyDir "node$i-consensus-private-key.hex"
    if (-not (Test-Path $privateKeyPath) -and -not (Test-Path $legacyPrivateKeyPath)) {
        $missingConsensusKeys = $true
        break
    }
}

if ($missingConsensusKeys) {
    Write-Host "Generating consensus keys for $NodeCount node(s)..." -ForegroundColor Cyan
    & $exePath consensus-keygen --node-count $NodeCount --output-dir $ConsensusKeyDir --force
    if ($LASTEXITCODE -ne 0) {
        Write-Host "Failed to generate consensus keys." -ForegroundColor Red
        exit $LASTEXITCODE
    }
} else {
    Write-Host "Using existing consensus keys in $ConsensusKeyDir" -ForegroundColor Cyan
}

if (-not (Test-Path $genesisPath)) {
    $genesisParent = Split-Path -Parent $genesisPath
    New-Item -ItemType Directory -Path $genesisParent -Force | Out-Null
    Write-Host "Creating shared $Network genesis manifest..." -ForegroundColor Cyan
    & $exePath genesis-export --network $Network --data-dir $SourceNodeDataDir --output $genesisPath
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path $genesisPath)) {
        Write-Host "Failed to create genesis manifest: $genesisPath" -ForegroundColor Red
        exit 1
    }
} else {
    Write-Host "Using existing genesis manifest: $genesisPath" -ForegroundColor Green
}

if (-not [string]::IsNullOrWhiteSpace($SnapshotPath)) {
    if (-not (Test-Path $SnapshotPath)) {
        Write-Host "State snapshot not found: $SnapshotPath" -ForegroundColor Red
        exit 1
    }

    for ($i = 2; $i -le $NodeCount; $i++) {
        $nodeDir = Join-Path $ReplicaBaseDataDir "node$i"
        if (Test-DirectoryHasEntries -Path $nodeDir) {
            Write-Host "Cannot import snapshot into non-empty Node $i data dir: $nodeDir" -ForegroundColor Red
            Write-Host "Use -ResetReplicaData or omit -SnapshotPath for existing nodes." -ForegroundColor Yellow
            exit 1
        }
        New-Item -ItemType Directory -Path $nodeDir -Force | Out-Null
        Write-Host "Importing snapshot into Node $i..." -ForegroundColor Cyan
        & $exePath snapshot-import --network $Network --snapshot (Resolve-Path $SnapshotPath) --data-dir $nodeDir
        if ($LASTEXITCODE -ne 0) {
            Write-Host "Failed to import snapshot into Node $i." -ForegroundColor Red
            exit $LASTEXITCODE
        }
    }
}

$localIp = Get-LanIpAddress
if (-not $localIp) {
    Write-Host "Warning: no LAN IPv4 detected. Using 127.0.0.1 for local bootstrap and RPC health checks." -ForegroundColor Yellow
}
$bootstrapHost = if ($localIp) { $localIp } else { "127.0.0.1" }
$rpcConnectHost = Get-RpcConnectHost -RpcHost $RpcHost -LanIp $localIp

$peerAuthorityToUse = $PeerAuthority
$peerAuthorityFileToUse = ""
if (-not [string]::IsNullOrWhiteSpace($PeerAuthorityFile)) {
    if (-not (Test-Path $PeerAuthorityFile)) {
        Write-Host "Error: peer authority file not found: $PeerAuthorityFile" -ForegroundColor Red
        exit 1
    }
    $peerAuthorityFileToUse = (Resolve-Path $PeerAuthorityFile).Path
}

if ([string]::IsNullOrWhiteSpace($peerAuthorityToUse) -and $peerAuthorityFileToUse -eq "") {
    $mappedPeers = @()
    for ($i = 1; $i -le $NodeCount; $i++) {
        $nodeDataDir = Get-SetupNodeDataDir -NodeId $i
        if (-not (Test-Path $nodeDataDir)) {
            New-Item -ItemType Directory -Path $nodeDataDir -Force | Out-Null
        }
        $peerOutput = (& $exePath p2p-peer-id --network $Network --data-dir $nodeDataDir 2>&1 | Out-String)
        if ($LASTEXITCODE -ne 0) {
            Write-Host "Failed to read libp2p peer ID for node $i from $nodeDataDir" -ForegroundColor Red
            Write-Host $peerOutput -ForegroundColor Red
            exit $LASTEXITCODE
        }
        $peerMatch = [regex]::Match($peerOutput, '12D3Koo[A-Za-z0-9]+')
        if (-not $peerMatch.Success) {
            Write-Host "Could not parse libp2p peer ID for node $i from: $peerOutput" -ForegroundColor Red
            exit 1
        }
        $mappedPeers += "$($peerMatch.Value)=0x$i"
        Write-Host "Node $i peer authority: $($mappedPeers[-1])" -ForegroundColor Yellow
    }
    $peerAuthorityToUse = $mappedPeers -join ','
}

Write-Host ""
$startNow = Read-Host "Start all $NodeCount nodes now with node1 as source? (Y/N)"
if ($startNow -notmatch '^[Yy]') {
    Write-Host "Aborted." -ForegroundColor Yellow
    exit 0
}

$scriptPath = Join-Path $PSScriptRoot 'start-node.ps1'
$currentPS = (Get-Process -Id $PID).Path
$peerAuthorityCli = ""
if (-not [string]::IsNullOrWhiteSpace($peerAuthorityToUse)) {
    $peerAuthorityCli = " -PeerAuthority `"$peerAuthorityToUse`""
}
if ($peerAuthorityFileToUse -ne "") {
    $peerAuthorityCli += " -PeerAuthorityFile `"$peerAuthorityFileToUse`""
}

# Pull-sync sources: every node's RPC endpoint (checkpoint quorum signatures
# are merged across authorities by the receiving node).
$authorityRpcUrls = (@(1..$NodeCount) | ForEach-Object {
    $p = Get-NodePorts -NodeId $_ -BasePeerPort $BasePeerPort -BaseRpcPort $BaseRpcPort
    Get-NodeRpcUrl -HostIp $rpcConnectHost -RpcPort $p.RpcPort
}) -join ','
$peerAuthorityCli += " -AuthorityRpcUrls `"$authorityRpcUrls`""

for ($i = 1; $i -le $NodeCount; $i++) {
    $ports = Get-NodePorts -NodeId $i -BasePeerPort $BasePeerPort -BaseRpcPort $BaseRpcPort
    $nodeP2pPort = $ports.P2pPort
    $nodeRpcPort = $ports.RpcPort

    if ($i -eq 1) {
        $dataDir = $SourceNodeDataDir
        $argString = "-NoExit -ExecutionPolicy Bypass -File `"$scriptPath`" -NodeId $i -Network $Network -DataDir `"$dataDir`" -BasePeerPort $BasePeerPort -BaseRpcPort $BaseRpcPort -RpcHost `"$RpcHost`" -Authorities `"$authoritiesStr`" -GenesisPath `"$genesisPath`" -ConsensusKeyDir `"$ConsensusKeyDir`" -NodeConfigPath `"$nodeConfigPathResolved`"$peerAuthorityCli"
    } else {
        $dataDir = Get-NodeDataDir -NodeId $i -DataDir "" -BaseDataDir $ReplicaBaseDataDir
        $bootstrapAddr = "/ip4/$bootstrapHost/tcp/$BasePeerPort"
        $argString = "-NoExit -ExecutionPolicy Bypass -File `"$scriptPath`" -NodeId $i -Network $Network -DataDir `"$dataDir`" -BasePeerPort $BasePeerPort -BaseRpcPort $BaseRpcPort -RpcHost `"$RpcHost`" -Authorities `"$authoritiesStr`" -Bootstrap `"$bootstrapAddr`" -GenesisPath `"$genesisPath`" -ConsensusKeyDir `"$ConsensusKeyDir`" -NodeConfigPath `"$nodeConfigPathResolved`"$peerAuthorityCli"
    }

    Write-Host "Launching node $i | Authority 0x$i | P2P $nodeP2pPort | RPC $RpcHost`:$nodeRpcPort | DataDir $dataDir" -ForegroundColor Cyan
    Start-Process -FilePath $currentPS -ArgumentList $argString -WindowStyle Normal

    if ($i -eq 1) {
        Write-Host "Waiting 5 seconds for node1 source to initialize on ${bootstrapHost}:$BasePeerPort..." -ForegroundColor Cyan
        Start-Sleep -Seconds 5
    } else {
        Start-Sleep -Milliseconds 600
    }
}

Write-Host "Launched $NodeCount terminals successfully." -ForegroundColor Green
Write-Host "Node1 is the source node. Node2..N bootstrap from node1." -ForegroundColor Green

if (-not $SkipHealthCheck) {
    Write-Host ""
    Write-Host "Checking RPC health endpoints..." -ForegroundColor Cyan
    Start-Sleep -Seconds 3

    for ($i = 1; $i -le $NodeCount; $i++) {
        $ports = Get-NodePorts -NodeId $i -BasePeerPort $BasePeerPort -BaseRpcPort $BaseRpcPort
        $rpcUrl = Get-NodeRpcUrl -HostIp $rpcConnectHost -RpcPort $ports.RpcPort
        if ($i -eq 1) {
            Test-NodeHealth -RpcUrl $rpcUrl -NodeId $i -RequireBootstrappedState
        } else {
            Test-NodeHealth -RpcUrl $rpcUrl -NodeId $i
        }
    }
}
