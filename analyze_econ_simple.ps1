# Simple Economic Pipeline Analyzer
param([string]$LogFile)

if (-not $LogFile) {
    $LogFile = Get-ChildItem -Filter "economic_diagnostic_*.log" | Sort-Object LastWriteTime -Descending | Select-Object -First 1 | Select-Object -ExpandProperty FullName
}

if (-not (Test-Path $LogFile)) {
    Write-Host "❌ Log file not found: $LogFile"
    exit 1
}

Write-Host ""
Write-Host "═══════════════════════════════════════════════════════════════" -ForegroundColor Green
Write-Host "  ECONOMIC PIPELINE DIAGNOSTIC ANALYSIS" -ForegroundColor Green
Write-Host "═══════════════════════════════════════════════════════════════" -ForegroundColor Green
Write-Host ""

# Extract metrics from log
$totalOpps = @(Select-String -Path $LogFile -Pattern "\[OPPORTUNITY_").Count
$negProfit = @(Select-String -Path $LogFile -Pattern "profit_negative").Count
$belowMin = @(Select-String -Path $LogFile -Pattern "profit_below_minimum").Count
$gasTooHigh = @(Select-String -Path $LogFile -Pattern "gas_too_high").Count
$notCompetitive = @(Select-String -Path $LogFile -Pattern "route_not_competitive").Count
$bribeTooHigh = @(Select-String -Path $LogFile -Pattern "bribe_too_high").Count
$accepted = @(Select-String -Path $LogFile -Pattern "class=ACCEPTED").Count

Write-Host "OPPORTUNITIES:" -ForegroundColor Cyan
Write-Host "  Total Detected:           $totalOpps" -ForegroundColor White
Write-Host "  Accepted (ready to go):   $accepted" -ForegroundColor Green

Write-Host ""
Write-Host "REJECTIONS:" -ForegroundColor Red
$totalRejected = $negProfit + $belowMin + $gasTooHigh + $notCompetitive + $bribeTooHigh
Write-Host "  Total Rejected:           $totalRejected" -ForegroundColor White

if ($totalRejected -gt 0) {
    Write-Host ""
    Write-Host "  Breakdown:" -ForegroundColor Gray
    if ($belowMin -gt 0) {
        $pct = [math]::Round(($belowMin / $totalRejected) * 100, 1)
        Write-Host "    • Below Minimum Profit:  $belowMin ($pct%)" -ForegroundColor $(if ($belowMin -gt $totalRejected * 0.4) { "Red" } else { "Yellow" })
    }
    if ($gasTooHigh -gt 0) {
        $pct = [math]::Round(($gasTooHigh / $totalRejected) * 100, 1)
        Write-Host "    • Gas Too High:          $gasTooHigh ($pct%)" -ForegroundColor Yellow
    }
    if ($negProfit -gt 0) {
        $pct = [math]::Round(($negProfit / $totalRejected) * 100, 1)
        Write-Host "    • Negative Profit:       $negProfit ($pct%)" -ForegroundColor Yellow
    }
    if ($notCompetitive -gt 0) {
        $pct = [math]::Round(($notCompetitive / $totalRejected) * 100, 1)
        Write-Host "    • Not Competitive:       $notCompetitive ($pct%)" -ForegroundColor Yellow
    }
    if ($bribeTooHigh -gt 0) {
        $pct = [math]::Round(($bribeTooHigh / $totalRejected) * 100, 1)
        Write-Host "    • Bribe Too High:        $bribeTooHigh ($pct%)" -ForegroundColor Yellow
    }
}

# Extract profit values
$econ_lines = Select-String -Path $LogFile -Pattern "\[ECON_DECISION\]" 
$grossValues = @()
$gasValues = @()
$bribeValues = @()
$afterBribeValues = @()

foreach ($line in $econ_lines) {
    $lineStr = $line.Line
    
    # Extract gross=$X
    if ($lineStr -match "gross=\$([0-9.]+)") {
        $grossValues += [double]$Matches[1]
    }
    
    # Extract gas=$X
    if ($lineStr -match " gas=\$([0-9.]+)") {
        $gasValues += [double]$Matches[1]
    }
    
    # Extract bribe=$X
    if ($lineStr -match " bribe=\$([0-9.]+)") {
        $bribeValues += [double]$Matches[1]
    }
    
    # Extract after_bribe=$X
    if ($lineStr -match "after_bribe=\$([0-9.]+)") {
        $afterBribeValues += [double]$Matches[1]
    }
}

Write-Host ""
Write-Host "PROFITABILITY METRICS:" -ForegroundColor Cyan

if ($grossValues.Count -gt 0) {
    $avgGross = ($grossValues | Measure-Object -Average).Average
    $maxGross = ($grossValues | Measure-Object -Maximum).Maximum
    $minGross = ($grossValues | Measure-Object -Minimum).Minimum
    Write-Host "  Gross Profit (before costs):" -ForegroundColor White
    Write-Host "    Average: \$$([math]::Round($avgGross, 4))" -ForegroundColor Green
    Write-Host "    Range:   \$$([math]::Round($minGross, 4)) → \$$([math]::Round($maxGross, 4))" -ForegroundColor Gray
}

if ($gasValues.Count -gt 0) {
    $avgGas = ($gasValues | Measure-Object -Average).Average
    $maxGas = ($gasValues | Measure-Object -Maximum).Maximum
    Write-Host "  Gas Costs:" -ForegroundColor White
    Write-Host "    Average: \$$([math]::Round($avgGas, 4))" -ForegroundColor Gray
    Write-Host "    Max:     \$$([math]::Round($maxGas, 4))" -ForegroundColor Gray
}

if ($bribeValues.Count -gt 0) {
    $avgBribe = ($bribeValues | Measure-Object -Average).Average
    Write-Host "  Bribe Amount:" -ForegroundColor White
    Write-Host "    Average: \$$([math]::Round($avgBribe, 4))" -ForegroundColor Gray
}

if ($afterBribeValues.Count -gt 0) {
    $avgAfterBribe = ($afterBribeValues | Measure-Object -Average).Average
    $maxAfterBribe = ($afterBribeValues | Measure-Object -Maximum).Maximum
    Write-Host "  Final Net Profit:" -ForegroundColor White
    Write-Host "    Average: \$$([math]::Round($avgAfterBribe, 6))" -ForegroundColor Green
    Write-Host "    Max:     \$$([math]::Round($maxAfterBribe, 4))" -ForegroundColor Green
    Write-Host "    Total:   \$$([math]::Round(($afterBribeValues | Measure-Object -Sum).Sum, 2))" -ForegroundColor Yellow
}

Write-Host ""
Write-Host "KEY FINDINGS:" -ForegroundColor Yellow

if ($belowMin -gt ($totalRejected * 0.4)) {
    Write-Host "  🎯 DOMINANT BOTTLENECK: Below-Minimum Profit Filter" -ForegroundColor Red
    Write-Host "     $([math]::Round(($belowMin / $totalRejected) * 100, 1))% of rejections are due to profit threshold" -ForegroundColor Red
    Write-Host "     → Recommendation: Lower MIN_PROFIT_USD or increase bribe efficiency" -ForegroundColor Cyan
} elseif ($gasTooHigh -gt ($totalRejected * 0.3)) {
    Write-Host "  🎯 DOMINANT BOTTLENECK: Gas Costs Too High" -ForegroundColor Red
    Write-Host "     $([math]::Round(($gasTooHigh / $totalRejected) * 100, 1))% of rejections are due to gas" -ForegroundColor Red
    Write-Host "     → Recommendation: Focus on lower-gas strategies" -ForegroundColor Cyan
} else {
    Write-Host "  🎯 Multiple factors contributing to rejections" -ForegroundColor Yellow
}

Write-Host ""
Write-Host "════════════════════════════════════════════════════════════════" -ForegroundColor Green
Write-Host "  Analysis Complete!" -ForegroundColor Green
Write-Host "════════════════════════════════════════════════════════════════" -ForegroundColor Green
Write-Host ""

# Save report
$reportFile = "ECONOMIC_ANALYSIS_$(Get-Date -Format 'yyyyMMdd_HHmmss').txt"
$report = @"
ECONOMIC PIPELINE ANALYSIS
Generated: $(Get-Date)

PIPELINE BREAKDOWN:
  Opportunities Detected:    $totalOpps
  Opportunities Accepted:    $accepted
  Total Rejections:          $totalRejected

REJECTION REASONS:
  Below Minimum Profit:      $belowMin
  Gas Too High:              $gasTooHigh  
  Negative Profit:           $negProfit
  Not Competitive:           $notCompetitive
  Bribe Too High:            $bribeTooHigh

DOMINANT REJECTION:
$(if ($belowMin -gt ($totalRejected * 0.4)) { "  BELOW-MINIMUM PROFIT FILTER" } elseif ($gasTooHigh -gt ($totalRejected * 0.3)) { "  GAS TOO HIGH FILTER" } else { "  MULTIPLE FACTORS" })

PROFITABILITY SUMMARY:
  Average Gross Profit:      `$$([math]::Round($avgGross, 4))
  Average Gas Cost:          `$$([math]::Round($avgGas, 4))
  Average Bribe:             `$$([math]::Round($avgBribe, 4))
  Average Net Profit:        `$$([math]::Round($avgAfterBribe, 6))
"@

$report | Out-File -FilePath $reportFile
Write-Host "📄 Report saved: $reportFile" -ForegroundColor Green
