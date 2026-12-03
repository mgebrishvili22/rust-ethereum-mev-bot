param(
  [string]$ConfigPath = "C:\EthereumNode\nethermind-custom.cfg",
  [int]$HttpPort = 8545,
  [int]$WsPort = 8546
)

$ErrorActionPreference = 'Stop'

Write-Host "Config: $ConfigPath" -ForegroundColor Cyan
if (!(Test-Path $ConfigPath)) {
  throw "Config not found: $ConfigPath"
}

$backupPath = "$ConfigPath.backup"
if (Test-Path $backupPath) {
  Write-Host "Backup found: $backupPath" -ForegroundColor Green
} else {
  Write-Host "Backup not found, creating: $backupPath" -ForegroundColor Yellow
  Copy-Item -Force $ConfigPath $backupPath
}

# Read config as text and try to parse JSON. Nethermind cfg is JSON.
$configText = Get-Content -Raw -Path $ConfigPath
try {
  $cfg = $configText | ConvertFrom-Json -ErrorAction Stop
} catch {
  Write-Host "Config JSON parse failed. Restoring from backup..." -ForegroundColor Yellow
  if (!(Test-Path $backupPath)) { throw "No backup to restore from." }
  Copy-Item -Force $backupPath $ConfigPath
  $configText = Get-Content -Raw -Path $ConfigPath
  $cfg = $configText | ConvertFrom-Json -ErrorAction Stop
}

# Common Nethermind keys live under JsonRpc in newer configs, but some custom cfgs keep flat keys.
# We'll update both patterns if present.

# Pattern A: cfg.JsonRpc.*
if ($null -ne $cfg.JsonRpc) {
  if ($null -ne $cfg.JsonRpc.Port) { $cfg.JsonRpc.Port = $HttpPort }
  if ($null -ne $cfg.JsonRpc.WebSocketsPort) { $cfg.JsonRpc.WebSocketsPort = $WsPort }
  if ($null -ne $cfg.JsonRpc.WebSocketsEnabled) { $cfg.JsonRpc.WebSocketsEnabled = $true }
}

# Pattern B: flat keys
if ($cfg.PSObject.Properties.Name -contains 'JsonRpcPort') { $cfg.JsonRpcPort = $HttpPort }
if ($cfg.PSObject.Properties.Name -contains 'WebSocketsPort') { $cfg.WebSocketsPort = $WsPort }
if ($cfg.PSObject.Properties.Name -contains 'WebSocketsEnabled') { $cfg.WebSocketsEnabled = $true }

# Safety: never set WS == HTTP
if ($WsPort -eq $HttpPort) { throw "WS port equals HTTP port ($HttpPort). Choose different ports." }

# Write back pretty JSON
$cfg | ConvertTo-Json -Depth 32 | Set-Content -Encoding UTF8 -Path $ConfigPath
Write-Host "Updated: HTTP=$HttpPort, WS=$WsPort" -ForegroundColor Green

Write-Host "Next: restart Nethermind (service or runner)." -ForegroundColor Cyan
