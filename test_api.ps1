# MEV Bot - API Test Script
# Tests all dashboard API endpoints

param(
    [string]$ApiBase = "http://localhost:3001"
)

Write-Host "🧪 Testing MEV Bot Dashboard API" -ForegroundColor Green
Write-Host "API Base: $ApiBase" -ForegroundColor Cyan
Write-Host ""

function Test-Endpoint {
    param(
        [string]$Path,
        [string]$Description
    )

    Write-Host "Testing: $Description" -ForegroundColor Yellow
    Write-Host "  GET $ApiBase$Path" -ForegroundColor Gray

    try {
        $response = Invoke-RestMethod -Uri "$ApiBase$Path" -Method Get -TimeoutSec 5
        Write-Host "  ✅ Success" -ForegroundColor Green

        # Show sample data
        if ($response -is [PSCustomObject]) {
            $json = $response | ConvertTo-Json -Depth 2 -Compress
            if ($json.Length -gt 150) {
                Write-Host "  📄 $($json.Substring(0, 147))..." -ForegroundColor Gray
            } else {
                Write-Host "  📄 $json" -ForegroundColor Gray
            }
        }
        Write-Host ""
        return $true
    }
    catch {
        Write-Host "  ❌ Failed: $($_.Exception.Message)" -ForegroundColor Red
        Write-Host ""
        return $false
    }
}

Write-Host "🔍 Checking if bot is running..." -ForegroundColor Cyan
$botRunning = Test-Connection -ComputerName localhost -Port 3001 -TimeoutSeconds 2 -ErrorAction SilentlyContinue

if (-not $botRunning) {
    Write-Host "❌ Bot is not running on port 3001" -ForegroundColor Red
    Write-Host "Start it with: .\start_bot.ps1" -ForegroundColor Yellow
    Write-Host ""
    exit 1
}

Write-Host "✅ Bot is running" -ForegroundColor Green
Write-Host ""

# Test all endpoints
$results = @{
    status = Test-Endpoint "/api/status" "System Status"
    metrics = Test-Endpoint "/api/metrics" "KPI Metrics"
    opportunities = Test-Endpoint "/api/opportunities" "Recent Opportunities"
    bundles = Test-Endpoint "/api/bundles" "Recent Bundles"
    strategies = Test-Endpoint "/api/strategies" "Strategy Stats"
    kpi = Test-Endpoint "/api/kpi" "Full KPI Snapshot"
}

# Test control endpoints
Write-Host "Testing: Control Panel" -ForegroundColor Yellow
Write-Host "  POST $ApiBase/api/control/pause" -ForegroundColor Gray
try {
    Invoke-RestMethod -Uri "$ApiBase/api/control/pause" -Method Post -TimeoutSec 5 | Out-Null
    Write-Host "  ✅ Pause command sent" -ForegroundColor Green
    Start-Sleep -Seconds 1

    Invoke-RestMethod -Uri "$ApiBase/api/control/resume" -Method Post -TimeoutSec 5 | Out-Null
    Write-Host "  ✅ Resume command sent" -ForegroundColor Green
    $results.control = $true
}
catch {
    Write-Host "  ❌ Failed: $($_.Exception.Message)" -ForegroundColor Red
    $results.control = $false
}
Write-Host ""

# Summary
Write-Host "============================================" -ForegroundColor Green
Write-Host "📊 Test Summary" -ForegroundColor Green
Write-Host "============================================" -ForegroundColor Green

$passed = ($results.Values | Where-Object { $_ -eq $true }).Count
$total = $results.Count

foreach ($key in $results.Keys) {
    $status = if ($results[$key]) { "✅" } else { "❌" }
    Write-Host "  $status $key"
}

Write-Host ""
Write-Host "Results: $passed/$total tests passed" -ForegroundColor Cyan

if ($passed -eq $total) {
    Write-Host "🎉 All tests passed! Dashboard is fully operational." -ForegroundColor Green
} else {
    Write-Host "⚠️  Some tests failed. Check bot logs for errors." -ForegroundColor Yellow
}
