# STEP 1 & 2 Diagnostic Test Runner
# Tests profit safety margin + strict pool freshness improvements

param(
    [int]$DurationSeconds = 120,
    [string]$TestName = "step1_step2_fixes"
)

Write-Host "========================================" -ForegroundColor Green
Write-Host "Running Diagnostic Test: $TestName" -ForegroundColor Green
Write-Host "Duration: ${DurationSeconds}s" -ForegroundColor Green
Write-Host "========================================" -ForegroundColor Green

# Setup environment
$env:DRY_RUN = 'true'
$env:PAPER_EXECUTION = 'true'
$env:ENABLE_FLASH_LOAN_ARB = 'true'
$env:RUST_LOG = 'info'

# Generate log filename with timestamp
$timestamp = Get-Date -Format "yyyyMMdd_HHmmss"
$logFile = "diagnostic_${TestName}_${timestamp}.log.err"
$tempOut = [System.IO.Path]::GetTempFileName()

Write-Host "Log file: $logFile" -ForegroundColor Cyan
Write-Host "Starting bot..." -ForegroundColor Yellow

# Start bot process
$proc = Start-Process -FilePath ".\target\release\rust-ethereum-mev-bot.exe" `
    -NoNewWindow `
    -PassThru `
    -RedirectStandardError $logFile `
    -RedirectStandardOutput $tempOut `
    -ErrorAction SilentlyContinue

if ($null -eq $proc) {
    Write-Host "ERROR: Failed to start bot process" -ForegroundColor Red
    exit 1
}

Write-Host "Bot PID: $($proc.Id)" -ForegroundColor Cyan
Write-Host "Running test..." -ForegroundColor Yellow

# Wait for test duration
Start-Sleep -Seconds $DurationSeconds

# Stop bot
Write-Host "Stopping bot..." -ForegroundColor Yellow
try {
    Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
} catch {
    Write-Host "Bot process already stopped" -ForegroundColor Yellow
}

Start-Sleep -Seconds 2

# Analyze results
Write-Host "" -ForegroundColor White
Write-Host "========================================" -ForegroundColor Green
Write-Host "Results Summary" -ForegroundColor Green
Write-Host "========================================" -ForegroundColor Green

if (Test-Path $logFile) {
    $logSize = (Get-Item $logFile).Length / 1MB
    Write-Host "Log size: $([math]::Round($logSize, 2))MB" -ForegroundColor Cyan
    
    # Extract key metrics
    Write-Host "" -ForegroundColor White
    Write-Host "Simulation Metrics:" -ForegroundColor Yellow
    
    $failures = @(Select-String "SIMULATION-FAILURE-DETAILS" $logFile -ErrorAction SilentlyContinue)
    Write-Host "  Simulation failures: $($failures.Count)" -ForegroundColor Cyan
    
    if ($failures.Count -gt 0) {
        Write-Host "  Sample failures:" -ForegroundColor Yellow
        $failures | Select-Object -First 3 | ForEach-Object {
            $match = [regex]::Match($_.Line, 'decoded_reason=([^s]+)')
            if ($match.Success) {
                Write-Host "    - $($match.Groups[1].Value.Trim())" -ForegroundColor Cyan
            }
        }
    }
    
    # Check for profit failures vs stale failures
    $profitFail = @(Select-String 'Profit Fail|min_profit' $logFile -ErrorAction SilentlyContinue).Count
    $staleFail = @(Select-String 'stale|SwapFailed' $logFile -ErrorAction SilentlyContinue).Count
    
    Write-Host "  Profit-related failures: $(if ($profitFail -gt 0) { $profitFail } else { "0" })" -ForegroundColor Cyan
    Write-Host "  Stale reserve failures: $(if ($staleFail -gt 0) { $staleFail } else { "0" })" -ForegroundColor Cyan
    
    # Opportunities executed
    $oppsFound = @(Select-String "OPPORTUNITY_FOUND" $logFile -ErrorAction SilentlyContinue).Count
    $oppsDispatched = @(Select-String "OPPORTUNITY_DISPATCHED" $logFile -ErrorAction SilentlyContinue).Count
    
    Write-Host "" -ForegroundColor White
    Write-Host "Opportunity Pipeline:" -ForegroundColor Yellow
    Write-Host "  Opportunities found: $oppsFound" -ForegroundColor Cyan
    Write-Host "  Opportunities dispatched: $oppsDispatched" -ForegroundColor Cyan
    
    # Bundle metrics
    $bundlesBuilt = @(Select-String "bundle_built|SIMULATOR_RESULT" $logFile -ErrorAction SilentlyContinue).Count
    Write-Host "  Bundles built (estimated): $(if ($bundlesBuilt -gt 0) { $bundlesBuilt } else { "0" })" -ForegroundColor Cyan
    
    Write-Host "" -ForegroundColor White
    Write-Host "Next steps:" -ForegroundColor Yellow
    Write-Host "  1. Compare failure counts against baseline (0% success rate, 67% stale, 33% profit)" -ForegroundColor Cyan
    Write-Host "  2. If improvements detected, run STEP 4 (parallel RPC providers)" -ForegroundColor Cyan
    Write-Host "  3. Document final metrics" -ForegroundColor Cyan
    
} else {
    Write-Host "ERROR: Log file not found: $logFile" -ForegroundColor Red
}

# Cleanup
Remove-Item $tempOut -ErrorAction SilentlyContinue

Write-Host "" -ForegroundColor White
Write-Host "Test complete!" -ForegroundColor Green
