param()

$dateStr = Get-Date -Format "yyyyMMdd_HHmm"
$logFile = "FULL_ANALYSIS_LOG_1hour_$dateStr.txt"
$errFile = "FULL_ANALYSIS_LOG_1hour_ERR_$dateStr.txt"
$workingDir = Split-Path -Parent $MyInvocation.MyCommand.Path

Push-Location $workingDir

$env:RUST_LOG = "trace"
$env:NO_TUI = "true"
$env:DECISION_TRACE_JSON = "true"

$exePath = Join-Path $workingDir "target\release\rust-ethereum-mev-bot.exe"

$startTime = Get-Date
Write-Host "Starting run at: $startTime"
Write-Host "Log file: $logFile"
Write-Host "Err file: $errFile"

$proc = Start-Process -FilePath $exePath -PassThru -NoNewWindow -RedirectStandardOutput $logFile -RedirectStandardError $errFile
$procId = $proc.Id

Write-Host "Process ID: $procId"
Write-Host "Running for 60 seconds..."

$stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
while ($stopwatch.Elapsed.TotalSeconds -lt 60) {
    Start-Sleep -Milliseconds 500
}
$stopwatch.Stop()

if (!$proc.HasExited) {
    Write-Host "Killing process..."
    & taskkill /PID $procId /F 2>$null
    Start-Sleep -Milliseconds 500
}

$endTime = Get-Date

Write-Host ""
Write-Host "Run completed"
Write-Host "Start: $startTime"
Write-Host "End: $endTime"

$logPath = Join-Path $workingDir $logFile
$errPath = Join-Path $workingDir $errFile

Write-Host ""
Write-Host "RESULT_STDOUT_LOG: $logPath"
Write-Host "RESULT_STDERR_LOG: $errPath"  
Write-Host "RESULT_START_TIME: $startTime"
Write-Host "RESULT_END_TIME: $endTime"

Pop-Location
