[CmdletBinding()]
param(
    [string]$ComposeFile = 'C:\EthereumNode\docker-compose.nethermind.yml',
    [int]$RpcWaitSeconds = 600,
    [int]$BeaconWaitSeconds = 180,
    [string]$ReferenceRpcUrl = 'https://ethereum-rpc.publicnode.com'
)

$ErrorActionPreference = 'Stop'
$projectName = 'ethereumnode'
$rpcUrl = 'https://your-rpc-endpoint.example'
$beaconUrl = 'http://127.0.0.1:5052'

if (-not (Test-Path -LiteralPath $ComposeFile)) {
    throw "Compose file not found: $ComposeFile"
}

function Invoke-DockerChecked {
    param([Parameter(Mandatory)][string[]]$Arguments)

    & docker @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "Docker command failed (exit $LASTEXITCODE): docker $($Arguments -join ' ')"
    }
}

function Invoke-LocalHttpJson {
    param([Parameter(Mandatory)][string]$Uri)

    $curlArgsLocal = @('--noproxy', '*', '--http1.1', '--fail', '--silent', '--show-error', '--max-time', '5')
    $curlOutput = & curl.exe @curlArgsLocal $Uri 2>$null
    if ($LASTEXITCODE -ne 0) { return $null }

    try {
        return (($curlOutput -join [Environment]::NewLine) | ConvertFrom-Json)
    }
    catch {
        return $null
    }
}

function Preserve-UnmanagedContainer {
    param([Parameter(Mandatory)][string]$Name)

    $labelsJson = & docker inspect --format '{{json .Config.Labels}}' $Name 2>$null
    if ($LASTEXITCODE -ne 0) { return }

    $labels = $labelsJson | ConvertFrom-Json
    if ($labels.'com.docker.compose.project' -eq $projectName) { return }

    $status = & docker inspect --format '{{.State.Status}}' $Name
    if ($LASTEXITCODE -ne 0) {
        throw "Could not inspect existing container $Name."
    }
    if ($status -eq 'running') {
        Invoke-DockerChecked -Arguments @('stop', '--timeout', '60', $Name)
    }

    $preservedName = "$Name-preserved-$(Get-Date -Format 'yyyyMMdd-HHmmss')"
    Invoke-DockerChecked -Arguments @('rename', $Name, $preservedName)
    Write-Host "Preserved the previous $Name container as $preservedName. Its volumes were left intact."
}

$composeArgs = @('compose', '-p', $projectName, '-f', $ComposeFile)
& docker info --format '{{.ServerVersion}}' | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw 'Docker Desktop is not responding. Start Docker Desktop and run this script again.'
}

# The prior Nethermind container was created outside Compose. Keep it stopped
# and rename it before Compose takes over the same RPC ports and data directory.
Preserve-UnmanagedContainer -Name 'eth-nethermind'

Write-Host 'Starting Nethermind; waiting for the mainnet JSON-RPC endpoint...'
Invoke-DockerChecked -Arguments ($composeArgs + @('up', '-d', 'nethermind'))

$rpcDeadline = (Get-Date).AddSeconds($RpcWaitSeconds)
$rpcReady = $false
$lastRpcStatus = 'Waiting for the local endpoint.'
$nextRpcLog = (Get-Date).AddSeconds(10)
while ((Get-Date) -lt $rpcDeadline) {
    try {
        $response = Invoke-RestMethod -Uri $rpcUrl -Method Post -TimeoutSec 5 `
            -ContentType 'application/json' `
            -Body '{"jsonrpc":"2.0","method":"eth_chainId","params":[],"id":1}'
        if ($response.result -eq '0x1') {
            $rpcReady = $true
            break
        }
        if ($null -ne $response.error) {
            $lastRpcStatus = "RPC error: $($response.error.message)"
        }
        elseif ($null -eq $response) {
            $lastRpcStatus = 'RPC endpoint returned no valid JSON.'
        }
        else {
            $lastRpcStatus = "Unexpected chain ID response: $($response.result)"
        }
    }
    catch {
        $lastRpcStatus = $_.Exception.Message
    }
    if ((Get-Date) -ge $nextRpcLog) {
        Write-Host "Waiting for mainnet RPC: $lastRpcStatus"
        $nextRpcLog = (Get-Date).AddSeconds(10)
    }
    Start-Sleep -Seconds 2
}
if (-not $rpcReady) {
    throw "Nethermind did not return Ethereum mainnet chain ID within $RpcWaitSeconds seconds ($lastRpcStatus). Inspect: docker logs --tail 100 eth-nethermind"
}

$block = Invoke-RestMethod -Uri $rpcUrl -Method Post -TimeoutSec 10 `
    -ContentType 'application/json' `
    -Body '{"jsonrpc":"2.0","method":"eth_blockNumber","params":[],"id":2}'
if ($null -eq $block -or $null -eq $block.result) {
    throw 'Nethermind responded to chain ID but block-number RPC is unavailable.'
}
Write-Host "Nethermind JSON-RPC is ready: chainId=0x1 block=$($block.result) endpoint=$rpcUrl"

# Compare against a free public mainnet RPC when reachable. This catches the
# misleading case where eth_syncing is false while the local head is stale.
try {
    $reference = Invoke-RestMethod -Uri $ReferenceRpcUrl -Method Post -TimeoutSec 15 `
        -ContentType 'application/json' `
        -Body '{"jsonrpc":"2.0","method":"eth_blockNumber","params":[],"id":3}'
    if ($null -ne $reference.result) {
        $localHeight = [Convert]::ToUInt64($block.result.Substring(2), 16)
        $referenceHeight = [Convert]::ToUInt64($reference.result.Substring(2), 16)
        $blockLag = if ($referenceHeight -ge $localHeight) { $referenceHeight - $localHeight } else { 0 }
        Write-Host "Free reference RPC ${ReferenceRpcUrl}: head=$($reference.result); local lag=$('{0:N0}' -f $blockLag) blocks"
        if ($blockLag -gt 128) {
            Write-Warning 'Local execution data is behind the public head. Use the reference RPC for current-state tests until local sync catches up.'
        }
    }
}
catch {
    Write-Host "Free reference RPC check unavailable; local endpoint is still running: $($_.Exception.Message)"
}

Write-Host 'Starting Lighthouse on its fresh checkpoint volume...'
Invoke-DockerChecked -Arguments ($composeArgs + @('up', '-d', 'lighthouse-beacon'))

$beaconDeadline = (Get-Date).AddSeconds($BeaconWaitSeconds)
$beaconReady = $false
while ((Get-Date) -lt $beaconDeadline) {
    try {
        $sync = Invoke-LocalHttpJson -Uri "$beaconUrl/eth/v1/node/syncing"
        if ($null -ne $sync.data) {
            $beaconReady = $true
            break
        }
    }
    catch { }
    Start-Sleep -Seconds 5
}
if (-not $beaconReady) {
    throw "Lighthouse API did not become ready within $BeaconWaitSeconds seconds. Inspect: docker logs --tail 100 eth-lighthouse-beacon"
}

$headSlot = $sync.data.head_slot
$syncDistance = $sync.data.sync_distance
Write-Host "Lighthouse API is ready: syncing=$($sync.data.is_syncing) optimistic=$($sync.data.is_optimistic) headSlot=$headSlot syncDistance=$syncDistance elOffline=$($sync.data.el_offline) endpoint=$beaconUrl"
if ($sync.data.is_optimistic) {
    Write-Warning 'Beacon head is optimistic while the execution layer catches up; wait for is_optimistic=false and a small block lag before relying on local state.'
}
Write-Host 'RPC is local-only on 127.0.0.1:8545/8546. Docker will keep both node containers running with restart=unless-stopped.'
