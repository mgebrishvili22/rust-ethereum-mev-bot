#!/usr/bin/env pwsh
# Economic Pipeline Analyzer
# Extracts profitability metrics from MEV bot diagnostic logs
# Usage: .\analyze_economic_pipeline.ps1 -LogFile "runtime_validation_*.log"

param(
    [string]$LogFile = "",
    [int]$TopCount = 20,
    [switch]$SaveReport = $true
)

function Write-Header {
    param([string]$Title, [string]$Color = "Cyan")
    Write-Host ""
    Write-Host $Title -ForegroundColor $Color
    Write-Host ("=" * $Title.Length) -ForegroundColor Gray
}

# Get latest log if not specified
if (-not $LogFile -or $LogFile -eq "") {
    $latest = Get-ChildItem -Path "." -Filter "runtime_validation_*.log" -ErrorAction SilentlyContinue | 
        Sort-Object LastWriteTime -Descending | 
        Select-Object -First 1
    
    if ($latest) {
        $LogFile = $latest.FullName
        Write-Host "ℹ️  Using latest log: $($latest.Name)" -ForegroundColor Cyan
    } else {
        Write-Host "❌ No log files found. Specify -LogFile parameter." -ForegroundColor Red
        exit 1
    }
}

if (-not (Test-Path $LogFile)) {
    Write-Host "❌ Log file not found: $LogFile" -ForegroundColor Red
    exit 1
}

$LogSize = (Get-Item $LogFile).Length / 1MB
Write-Header "📊 Economic Pipeline Analysis" "Green"
Write-Host "Log File: $(Split-Path $LogFile -Leaf)" -ForegroundColor White
Write-Host "Size: $([math]::Round($LogSize, 2)) MB" -ForegroundColor Gray
Write-Host "Started: $(Get-Date)" -ForegroundColor Gray

# ============================================================================
# STAGE 1: COUNT OPPORTUNITIES
# ============================================================================

Write-Header "Stage 1: Opportunity Detection" "Cyan"

$totalOpps = @(Select-String -Path $LogFile -Pattern '\[OPPORTUNITY_').Count
$routeGenerated = @(Select-String -Path $LogFile -Pattern 'route|Route').Count
$profitFiltered = @(Select-String -Path $LogFile -Pattern '\[PROFIT_ENGINE\].*Filtered').Count

Write-Host "Opportunities Detected:       $totalOpps" -ForegroundColor Green
Write-Host "Routes Generated:             $routeGenerated (~$(if($totalOpps -gt 0) { [math]::Round($routeGenerated / $totalOpps * 100, 1) } else { 'N/A' })%)" -ForegroundColor $(if($routeGenerated -gt 0) { 'Yellow' } else { 'Red' })

# ============================================================================
# STAGE 2: REJECTION ANALYSIS
# ============================================================================

Write-Header "Stage 2: Rejection Reason Breakdown" "Red"

$negProfit = @(Select-String -Path $LogFile -Pattern 'NegativeProfit').Count
$belowMin = @(Select-String -Path $LogFile -Pattern 'BelowMinimum').Count
$gasTooExpensive = @(Select-String -Path $LogFile -Pattern 'GasTooExpensive').Count
$suspiciouslyHigh = @(Select-String -Path $LogFile -Pattern 'SuspiciouslyHigh').Count
$flashLoanKills = @(Select-String -Path $LogFile -Pattern 'FlashLoanKillsProfit').Count

$totalRejections = $negProfit + $belowMin + $gasTooExpensive + $suspiciouslyHigh + $flashLoanKills

Write-Host "Total Filter Rejections:      $totalRejections" -ForegroundColor $(if($totalRejections -gt 0) { 'Red' } else { 'Green' })
Write-Host ""

if ($totalRejections -gt 0) {
    $rejections = @(
        @{ Name = "NegativeProfit"; Count = $negProfit },
        @{ Name = "BelowMinimum"; Count = $belowMin },
        @{ Name = "GasTooExpensive"; Count = $gasTooExpensive },
        @{ Name = "SuspiciouslyHigh"; Count = $suspiciouslyHigh },
        @{ Name = "FlashLoanKillsProfit"; Count = $flashLoanKills }
    ) | Where-Object { $_.Count -gt 0 } | Sort-Object Count -Descending
    
    foreach ($rejection in $rejections) {
        $pct = [math]::Round(($rejection.Count / $totalRejections) * 100, 1)
        $barLength = [math]::Round($pct / 5)
        $bar = "█" * $barLength
        Write-Host "  • $($rejection.Name -replace '([A-Z])', ' $1').TrimStart()" -NoNewline
        Write-Host " " * (35 - $rejection.Name.Length - 3) -NoNewline
        Write-Host "$($rejection.Count) " -ForegroundColor Yellow -NoNewline
        Write-Host "($pct%) " -ForegroundColor Gray -NoNewline
        Write-Host $bar -ForegroundColor $(if($pct -gt 50) { 'Red' } elseif($pct -gt 25) { 'Yellow' } else { 'Gray' })
    }
    
    # Identify dominant reason
    $dominant = $rejections | Select-Object -First 1
    Write-Host ""
    Write-Host "🎯 DOMINANT REJECTION: " -NoNewline
    Write-Host "$($dominant.Name)" -ForegroundColor Red
    Write-Host "   This reason accounts for $([math]::Round(($dominant.Count / $totalRejections) * 100, 1))% of all rejections" -ForegroundColor Yellow
} else {
    Write-Host "✅ No rejections detected!" -ForegroundColor Green
}

# ============================================================================
# STAGE 3: PROFITABILITY METRICS
# ============================================================================

Write-Header "Stage 3: Profitability Analysis" "Magenta"

# Extract financial metrics using regex
$acceptedLines = @(Select-String -Path $LogFile -Pattern '✅.*strategy|Net=\$[0-9]')
$rejected = $profitFiltered

Write-Host "Opportunities Accepted:       $($acceptedLines.Count)" -ForegroundColor $(if($acceptedLines.Count -gt 0) { 'Green' } else { 'Red' })
Write-Host "Opportunities Rejected:       $rejected" -ForegroundColor $(if($rejected -gt 0) { 'Red' } else { 'Green' })
Write-Host "Acceptance Rate:              $(if($totalOpps -gt 0) { [math]::Round(($acceptedLines.Count / $totalOpps) * 100, 2) } else { 'N/A' })%" -ForegroundColor $(if($acceptedLines.Count -gt ($totalOpps * 0.1)) { 'Green' } else { 'Red' })

# Extract profit values
$profitMatches = @(Select-String -Path $LogFile -Pattern 'Net=\$([0-9.]+)' -AllMatches)
$profitValues = @($profitMatches | ForEach-Object { 
    $_.Matches | ForEach-Object { [double]($_.Groups[1].Value) }
})

$grossMatches = @(Select-String -Path $LogFile -Pattern 'Gross=\$([0-9.]+)' -AllMatches)
$grossValues = @($grossMatches | ForEach-Object { 
    $_.Matches | ForEach-Object { [double]($_.Groups[1].Value) }
})

$gasMatches = @(Select-String -Path $LogFile -Pattern 'Gas=\$([0-9.]+)' -AllMatches)
$gasValues = @($gasMatches | ForEach-Object { 
    $_.Matches | ForEach-Object { [double]($_.Groups[1].Value) }
})

$bribeMatches = @(Select-String -Path $LogFile -Pattern 'Bribe=\$([0-9.]+)' -AllMatches)
$bribeValues = @($bribeMatches | ForEach-Object { 
    $_.Matches | ForEach-Object { [double]($_.Groups[1].Value) }
})

Write-Host ""

if ($grossValues.Count -gt 0) {
    $avgGross = ($grossValues | Measure-Object -Average).Average
    $stdGross = if ($grossValues.Count -gt 1) {
        [math]::Sqrt(($grossValues | ForEach-Object { [math]::Pow($_ - $avgGross, 2) } | Measure-Object -Sum).Sum / ($grossValues.Count - 1))
    } else { 0 }
    $maxGross = ($grossValues | Measure-Object -Maximum).Maximum
    $minGross = ($grossValues | Measure-Object -Minimum).Minimum
    
    Write-Host "GROSS PROFIT (before costs):" -ForegroundColor Cyan
    Write-Host "  Average:  \$$([math]::Round($avgGross, 4))" -ForegroundColor White
    Write-Host "  Std Dev:  \$$([math]::Round($stdGross, 4))" -ForegroundColor Gray
    Write-Host "  Range:    \$$([math]::Round($minGross, 4)) → \$$([math]::Round($maxGross, 4))" -ForegroundColor Gray
    Write-Host "  Samples:  $($grossValues.Count)" -ForegroundColor Gray
}

Write-Host ""

if ($gasValues.Count -gt 0) {
    $avgGas = ($gasValues | Measure-Object -Average).Average
    $maxGas = ($gasValues | Measure-Object -Maximum).Maximum
    $minGas = ($gasValues | Measure-Object -Minimum).Minimum
    $gasAsPercent = if ($grossValues.Count -gt 0) {
        ($gasValues | Measure-Object -Average).Average / ($grossValues | Measure-Object -Average).Average * 100
    } else { 0 }
    
    Write-Host "GAS COSTS:" -ForegroundColor Cyan
    Write-Host "  Average:  \$$([math]::Round($avgGas, 4)) ($([math]::Round($gasAsPercent, 1))% of gross)" -ForegroundColor White
    Write-Host "  Range:    \$$([math]::Round($minGas, 4)) → \$$([math]::Round($maxGas, 4))" -ForegroundColor Gray
    Write-Host "  Samples:  $($gasValues.Count)" -ForegroundColor Gray
}

Write-Host ""

if ($bribeValues.Count -gt 0) {
    $avgBribe = ($bribeValues | Measure-Object -Average).Average
    $maxBribe = ($bribeValues | Measure-Object -Maximum).Maximum
    $minBribe = ($bribeValues | Measure-Object -Minimum).Minimum
    $bribeAsPercent = if ($grossValues.Count -gt 0) {
        ($bribeValues | Measure-Object -Average).Average / ($grossValues | Measure-Object -Average).Average * 100
    } else { 0 }
    
    Write-Host "BRIBE AMOUNTS (to builder):" -ForegroundColor Cyan
    Write-Host "  Average:  \$$([math]::Round($avgBribe, 4)) ($([math]::Round($bribeAsPercent, 1))% of gross)" -ForegroundColor White
    Write-Host "  Range:    \$$([math]::Round($minBribe, 4)) → \$$([math]::Round($maxBribe, 4))" -ForegroundColor Gray
    Write-Host "  Samples:  $($bribeValues.Count)" -ForegroundColor Gray
}

Write-Host ""

if ($profitValues.Count -gt 0) {
    $avgProfit = ($profitValues | Measure-Object -Average).Average
    $maxProfit = ($profitValues | Measure-Object -Maximum).Maximum
    $minProfit = ($profitValues | Measure-Object -Minimum).Minimum
    $stdProfit = if ($profitValues.Count -gt 1) {
        [math]::Sqrt(($profitValues | ForEach-Object { [math]::Pow($_ - $avgProfit, 2) } | Measure-Object -Sum).Sum / ($profitValues.Count - 1))
    } else { 0 }
    
    Write-Host "NET PROFIT (after all costs):" -ForegroundColor Cyan
    Write-Host "  Average:  \$$([math]::Round($avgProfit, 6))" -ForegroundColor Green
    Write-Host "  Std Dev:  \$$([math]::Round($stdProfit, 6))" -ForegroundColor Gray
    Write-Host "  Range:    \$$([math]::Round($minProfit, 6)) → \$$([math]::Round($maxProfit, 4))" -ForegroundColor Gray
    Write-Host "  Samples:  $($profitValues.Count)" -ForegroundColor Gray
    Write-Host "  Total:    \$$([math]::Round(($profitValues | Measure-Object -Sum).Sum, 2))" -ForegroundColor Yellow
}

# ============================================================================
# STAGE 4: KEY FINDINGS & RECOMMENDATIONS
# ============================================================================

Write-Header "Stage 4: Key Findings" "Yellow"

# Calculate conversion rates
$detectionToRejection = if ($totalOpps -gt 0) { [math]::Round(($rejected / $totalOpps) * 100, 1) } else { 0 }
$rejectionToRoute = if ($rejected -gt 0) { [math]::Round(($routeGenerated / $rejected) * 100, 1) } else { 0 }
$routeToAccepted = if ($routeGenerated -gt 0) { [math]::Round(($acceptedLines.Count / $routeGenerated) * 100, 1) } else { 0 }

Write-Host "Conversion Rates:" -ForegroundColor White
Write-Host "  Detection → After Filter:  $([math]::Round(($totalOpps - $rejected) / $totalOpps * 100, 1))%" -ForegroundColor $(if(($totalOpps - $rejected) / $totalOpps -gt 0.2) { 'Green' } else { 'Red' })
Write-Host "  Filtered → Routes:         $rejectionToRoute%" -ForegroundColor $(if($rejectionToRoute -gt 50) { 'Green' } else { 'Yellow' })
Write-Host "  Routes → Accepted:         $routeToAccepted%" -ForegroundColor $(if($routeToAccepted -gt 50) { 'Green' } else { 'Yellow' })

Write-Host ""
Write-Host "Critical Insights:" -ForegroundColor White

# Check for dominant patterns
if ($belowMin -gt ($profitFiltered * 0.4)) {
    Write-Host "  🚨 $([math]::Round(($belowMin / $profitFiltered) * 100, 1))% of rejections due to 'BelowMinimum'" -ForegroundColor Red
    Write-Host "     → Consider: Reducing MIN_PROFIT_USD threshold" -ForegroundColor Cyan
    Write-Host "     → Or: Increasing bribe aggressiveness to reach higher net profit" -ForegroundColor Cyan
}

if ($gasTooExpensive -gt ($profitFiltered * 0.3)) {
    Write-Host "  ⛽ $([math]::Round(($gasTooExpensive / $profitFiltered) * 100, 1))% of rejections due to 'GasTooExpensive'" -ForegroundColor Red
    Write-Host "     → Consider: Increasing gas cost threshold via config" -ForegroundColor Cyan
    Write-Host "     → Or: Focusing on lower-gas strategies (e.g., cyclic arb vs sandwich)" -ForegroundColor Cyan
}

if ($gasValues.Count -gt 0 -and $grossValues.Count -gt 0) {
    $avgGasPercent = ($gasValues | Measure-Object -Average).Average / ($grossValues | Measure-Object -Average).Average * 100
    if ($avgGasPercent -gt 80) {
        Write-Host "  ⚠️  Average gas cost is $([math]::Round($avgGasPercent, 1))% of gross profit!" -ForegroundColor Red
        Write-Host "     → This leaves minimal margin for bribe + profit" -ForegroundColor Cyan
    }
}

# ============================================================================
# STAGE 5: SAVE REPORT
# ============================================================================

if ($SaveReport) {
    $reportFile = "ECONOMIC_ANALYSIS_$(Get-Date -Format 'yyyyMMdd_HHmmss').txt"
    
    $report = @"
Economic Pipeline Analysis Report
Generated: $(Get-Date)
Log File: $(Split-Path $LogFile -Leaf)

OPPORTUNITY PIPELINE:
  Total Detected:        $totalOpps
  Filtered (rejected):   $rejected ($detectionToRejection%)
  Routes Generated:      $routeGenerated
  Accepted:             $($acceptedLines.Count)

REJECTION BREAKDOWN:
  Negative Profit:       $negProfit
  Below Minimum:         $belowMin
  Gas Too Expensive:     $gasTooExpensive
  Suspiciously High:     $suspiciouslyHigh
  Flash Loan Kills:      $flashLoanKills

PROFITABILITY METRICS:
  Gross Profit Avg:      `$$([math]::Round($avgGross, 4))
  Gas Cost Avg:          `$$([math]::Round($avgGas, 4))
  Bribe Avg:             `$$([math]::Round($avgBribe, 4))
  Net Profit Avg:        `$$([math]::Round($avgProfit, 6))

CONCLUSIONS:
  • Dominant rejection reason: $($dominant.Name)
  • Conversion efficiency: $(([math]::Round(($acceptedLines.Count / $totalOpps) * 100, 2)))%
  • Primary bottleneck: $(if($belowMin -gt ($profitFiltered * 0.4)) { 'Profitability threshold too high' } elseif($gasTooExpensive -gt ($profitFiltered * 0.3)) { 'Gas costs too high' } else { 'Multiple factors' })
"@

    $report | Out-File -FilePath $reportFile -Encoding UTF8
    Write-Host ""
    Write-Host "💾 Report saved: $reportFile" -ForegroundColor Green
}

Write-Host ""
Write-Host "✅ Analysis complete!" -ForegroundColor Green
Write-Host "Timestamp: $(Get-Date)" -ForegroundColor Gray
