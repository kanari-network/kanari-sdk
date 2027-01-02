# Start a specific Kanari node
param(
    [Parameter(Mandatory=$true)]
    [int]$NodeId = 1,

    [ValidateSet("mainnet", "testnet", "devnet")]
    [string]$Network = "testnet",
    [string]$DataDir = "",
    [string]$BaseDataDir = "$env:USERPROFILE\.kanari\node-db",
    [int]$BasePeerPort = 19000,
    [int]$BaseRpcPort = 19001,
    [string]$RpcHost = "0.0.0.0",
    [string]$Authorities = "",
    [string]$Bootstrap = "",
    [string]$GenesisPath = "",
    [string]$NodeConfigPath = "",
    [string]$ConsensusPrivateKeyFile = "",
    [string]$ConsensusPublicKeys = "",
    [string]$ConsensusKeyDir = "$env:USERPROFILE\.kanari\consensus-keys",
    [string]$PeerAuthority = "",
    [string]$PeerAuthorityFile = "",
    [switch]$Fullnode = $false,
    [string]$AuthorityRpcUrls = ""
)

. (Join-Path $PSScriptRoot 'node-script-common.ps1')

$ports = Get-NodePorts -NodeId $NodeId -BasePeerPort $BasePeerPort -BaseRpcPort $BaseRpcPort
$p2pPort = $ports.P2pPort
$rpcPort = $ports.RpcPort
$dataDir = Get-NodeDataDir -NodeId $NodeId -DataDir $DataDir -BaseDataDir $BaseDataDir
$authId = "0x$NodeId"
$localIp = Get-LanIpAddress
$rpcConnectHost = Get-RpcConnectHost -RpcHost $RpcHost -LanIp $localIp
$rpcUrl = Get-NodeRpcUrl -HostIp $rpcConnectHost -RpcPort $rpcPort
$genesisPath = Get-GenesisManifestPath -Network $Network -GenesisPath $GenesisPath
if (-not [string]::IsNullOrWhiteSpace($NodeConfigPath)) {
    if (-not (Test-Path -LiteralPath $NodeConfigPath -PathType Leaf)) {
        Write-Host "Node config not found: $NodeConfigPath" -ForegroundColor Red
        exit 1
    }
    $NodeConfigPath = (Resolve-Path -LiteralPath $NodeConfigPath).Path
}

if (-not (Test-Path $dataDir)) {
    New-Item -ItemType Directory -Path $dataDir -Force | Out-Null
}

Write-Host '========================================' -ForegroundColor Cyan
Write-Host 'Starting Kanari Node' $NodeId -ForegroundColor Green
Write-Host '========================================' -ForegroundColor Cyan
Write-Host 'P2P Port:' $p2pPort -ForegroundColor Yellow
Write-Host 'RPC Port:' $rpcPort -ForegroundColor Yellow
Write-Host 'RPC Bind Host:' $RpcHost -ForegroundColor Yellow
Write-Host 'Network:' $Network -ForegroundColor Yellow
if (-not [string]::IsNullOrWhiteSpace($NodeConfigPath)) {
    Write-Host 'Node Config:' $NodeConfigPath -ForegroundColor Yellow
}
Write-Host 'Data Dir:' $dataDir -ForegroundColor Yellow
Write-Host 'Genesis:' $genesisPath -ForegroundColor Yellow
Write-Host "RPC URL:  $rpcUrl" -ForegroundColor Yellow
Write-Host '========================================' -ForegroundColor Cyan
Write-Host ''

try {
    $exeInfo = Find-KanariNodeExecutable
    $exePath = $exeInfo.Path
    Write-Host $exeInfo.Label -ForegroundColor $exeInfo.Color
} catch {
    Write-Host 'Error: kanari-node executable not found!' -ForegroundColor Red
    exit 1
}

Write-Host ''

if ([string]::IsNullOrWhiteSpace($Authorities)) {
    Write-Host 'Error: multi-node DAG startup requires -Authorities so kanari-node can pass --authority-id and --authorities explicitly.' -ForegroundColor Red
    exit 1
}

if ($Fullnode -and [string]::IsNullOrWhiteSpace($AuthorityRpcUrls)) {
    Write-Host 'Error: -Fullnode requires -AuthorityRpcUrls (comma-separated authority RPC endpoints to pull quorum-certified checkpoints from).' -ForegroundColor Red
    exit 1
}

if (-not $Fullnode -and [string]::IsNullOrWhiteSpace($ConsensusPrivateKeyFile)) {
    $ConsensusPrivateKeyFile = Join-Path $ConsensusKeyDir "node$NodeId-consensus-private-key.key"
    if (-not (Test-Path $ConsensusPrivateKeyFile)) {
        $legacyPrivateKeyPath = Join-Path $ConsensusKeyDir "node$NodeId-consensus-private-key.hex"
        if (Test-Path $legacyPrivateKeyPath) {
            $ConsensusPrivateKeyFile = $legacyPrivateKeyPath
        } else {
            Write-Host "Error: consensus private key not found: $ConsensusPrivateKeyFile" -ForegroundColor Red
            Write-Host "Run setup-multi-node.ps1 first, or pass -ConsensusPrivateKeyFile explicitly." -ForegroundColor Yellow
            exit 1
        }
    }
}

if (-not $Fullnode -and -not (Test-Path $ConsensusPrivateKeyFile)) {
        Write-Host "Error: consensus private key not found: $ConsensusPrivateKeyFile" -ForegroundColor Red
        exit 1
}

if ([string]::IsNullOrWhiteSpace($ConsensusPublicKeys)) {
    $ConsensusPublicKeys = Join-Path $ConsensusKeyDir "consensus-public-keys.bcs"
}

if (-not (Test-Path $ConsensusPublicKeys)) {
    Write-Host "Error: consensus public keys file not found: $ConsensusPublicKeys" -ForegroundColor Red
    Write-Host "Run setup-multi-node.ps1 first, or pass -ConsensusPublicKeys explicitly." -ForegroundColor Yellow
    exit 1
}

if (-not (Test-Path $genesisPath)) {
    Write-Host "Error: genesis manifest not found: $genesisPath" -ForegroundColor Red
    Write-Host "Run setup-multi-node.ps1 or genesis-export first." -ForegroundColor Yellow
    exit 1
}

$peerAuthorityFileArg = ""
if (-not [string]::IsNullOrWhiteSpace($PeerAuthorityFile)) {
    if (-not (Test-Path $PeerAuthorityFile)) {
        Write-Host "Error: peer authority file not found: $PeerAuthorityFile" -ForegroundColor Red
        exit 1
    }
    $peerAuthorityFileArg = (Resolve-Path $PeerAuthorityFile).Path
}

if (-not $Fullnode -and [string]::IsNullOrWhiteSpace($PeerAuthority) -and $peerAuthorityFileArg -eq "") {
    Write-Host "Error: -PeerAuthority or -PeerAuthorityFile is required; the catch-up admission gate cannot be disabled." -ForegroundColor Red
    exit 1
}

if (-not [string]::IsNullOrWhiteSpace($PeerAuthority)) {
    Write-Host "Peer-authority mapping: $PeerAuthority" -ForegroundColor Yellow
}
if ($peerAuthorityFileArg -ne "") {
    Write-Host "Peer-authority file: $peerAuthorityFileArg" -ForegroundColor Yellow
}

if ($Fullnode) {
    $nodeArgs = @(
        "start",
        "--network", $Network,
        "--p2p-port", $p2pPort,
        "--rpc-port", $rpcPort,
        "--rpc-host", $RpcHost,
        "--data-dir", $dataDir,
        "--fullnode",
        "--authorities", $Authorities,
        "--genesis", $genesisPath,
        "--consensus-public-keys", $ConsensusPublicKeys
    )
} else {
    $nodeArgs = @(
        "start",
        "--network", $Network,
        "--p2p-port", $p2pPort,
        "--rpc-port", $rpcPort,
        "--rpc-host", $RpcHost,
        "--data-dir", $dataDir,
        "--authority-id", $authId,
        "--authorities", $Authorities,
        "--genesis", $genesisPath,
        "--consensus-private-key-file", $ConsensusPrivateKeyFile,
        "--consensus-public-keys", $ConsensusPublicKeys
    )
}

if ($Bootstrap -ne "") {
    $nodeArgs += @("--bootstrap", $Bootstrap)
}
if (-not [string]::IsNullOrWhiteSpace($PeerAuthority)) {
    $nodeArgs += @("--peer-authority", $PeerAuthority)
}
if ($peerAuthorityFileArg -ne "") {
    $nodeArgs += @("--peer-authority-file", $peerAuthorityFileArg)
}
if (-not [string]::IsNullOrWhiteSpace($NodeConfigPath)) {
    $nodeArgs += @("--config", $NodeConfigPath)
}

# Node-to-node sync uses the P2P sync protocol (peer discovery), not operator RPC URLs.
if (-not [string]::IsNullOrWhiteSpace($AuthorityRpcUrls)) {
    Write-Host "Note: -AuthorityRpcUrls is ignored (sync uses P2P discovery/protocol)." -ForegroundColor Yellow
}

& $exePath @nodeArgs
