# Minimal MCP-over-SSE client for EigenPhi mevscan.
# Usage: powershell -File mcp_eigenphi.ps1 -Action <list|call> -ToolName <name> -ArgsJson <json>
param(
  [string]$Action = "list",
  [string]$ToolName = "",
  [string]$ArgsJson = "{}",
  [int]$WaitSec = 25
)

$key = "YOUR_EIGENPHI_API_KEY"
$base = "https://eigenphi.com"
$sseOut = Join-Path $env:TEMP "eigenphi_sse_$PID.txt"
if (Test-Path $sseOut) { Remove-Item $sseOut -Force }

# 1) Open SSE stream on a background runspace, dump lines to file
$rs = [runspacefactory]::CreateRunspace(); $rs.Open()
$ps = [powershell]::Create(); $ps.Runspace = $rs
[void]$ps.AddScript({
  param($base, $key, $sseOut)
  try {
    $req = [System.Net.HttpWebRequest]::Create("$base/sse")
    $req.Method = "GET"; $req.Accept = "text/event-stream"
    $req.Headers.Add("Authorization", "Bearer $key")
    $req.AllowReadStreamBuffering = $false
    $resp = $req.GetResponse()
    $sr = New-Object IO.StreamReader($resp.GetResponseStream())
    while ($null -ne ($line = $sr.ReadLine())) {
      Add-Content -Path $sseOut -Value $line -Encoding UTF8
    }
  } catch {
    Add-Content -Path $sseOut -Value "SSE_ERROR: $($_.Exception.Message)" -Encoding UTF8
  }
}).AddArgument($base).AddArgument($key).AddArgument($sseOut)
$handle = $ps.BeginInvoke()

# 2) Wait for endpoint event (session id)
$endpoint = $null
$deadline = (Get-Date).AddSeconds(15)
while ((Get-Date) -lt $deadline -and -not $endpoint) {
  Start-Sleep -Milliseconds 300
  if (Test-Path $sseOut) {
    $lines = Get-Content $sseOut -ErrorAction SilentlyContinue
    foreach ($l in $lines) {
      if ($l -match "^data: (/messages/\S+)") { $endpoint = $matches[1]; break }
    }
  }
}
if (-not $endpoint) { Write-Output "FATAL: no endpoint event"; Get-Content $sseOut -ErrorAction SilentlyContinue | Select-Object -First 5; exit 1 }
Write-Output "SESSION: $endpoint"
$msgUrl = "$base$endpoint"
$hdr = @{ "Authorization" = "