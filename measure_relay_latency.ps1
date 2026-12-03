$ErrorActionPreference = "Stop"

$endpoints = @(
    [pscustomobject]@{ Name = "Titan";       Url = "https://your-rpc-endpoint.example" },
    [pscustomobject]@{ Name = "Beaver";      Url = "https://rpc.beaverbuild.org" },
    [pscustomobject]@{ Name = "Bloxroute";   Url = "https://mev.api.blxrbdn.com" },
    [pscustomobject]@{ Name = "Ultrasound";  Url = "https://relay.ultrasound.money" },
    [pscustomobject]@{ Name = "Agnostic";    Url = "https://agnostic-relay.net" },
    [pscustomobject]@{ Name = "Flashbots";   Url = "https://rpc.flashbots.net" },
    [pscustomobject]@{ Name = "Rsync";       Url = "https://rsync-builder.xyz" },
    [pscustomobject]@{ Name = "Builder0x69"; Url = "https://builder0x69.io" }
)

$body = '{"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}'

function Invoke-CurlTiming {
    param(
        [Parameter(Mandatory = $true)][string]$Url,
        [Parameter(Mandatory = $false)][string]$Proxy
    )

    $args = @(
        "-s",
        "-o", "NUL",
        "-w", "%{http_code} %{time_total}\n",
        "-H", "Content-Type: application/json",
        "--data", $body,
        "--max-time", "5",
        $Url
    )

    if ($Proxy -and $Proxy.Trim().Length -gt 0) {
        $args = @("-x", $Proxy) + $args
    }

    $out = & curl.exe @args
    $parts = $out -split " "
    $status = if ($parts.Length -ge 1) { $parts[0] } else { "000" }
    $timeSec = if ($parts.Length -ge 2) { [double]$parts[1] } else { 0 }

    return [pscustomobject]@{
        Status = $status
        TimeMs = [math]::Round($timeSec * 1000, 2)
    }
}
$proxyUrl = if ($env:BUNDLE_PROXY_URL) { $env:BUNDLE_PROXY_URL } else { 'http://127.0.0.1:8888' }

$results = foreach ($e in $endpoints) {
    $direct = Invoke-CurlTiming -Url $e.Url
    $proxy = Invoke-CurlTiming -Url $e.Url -Proxy $proxyUrl

    [pscustomobject]@{
        Relay = $e.Name
        DirectMs = $direct.TimeMs
        DirectStatus = $direct.Status
        ProxyMs = $proxy.TimeMs
        ProxyStatus = $proxy.Status
    }
}

$results | Format-Table -AutoSize
