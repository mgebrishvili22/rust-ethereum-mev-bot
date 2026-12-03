# Economic Analysis - Simple Version
param([string]$LogFile)

if (-not $LogFile) {
    $LogFile = Get-ChildItem -Filter "economic_diagnostic_*.log" -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1 | Select-Object -ExpandProperty FullName
}

if (-not (Test-Path $LogFile)) {
    Write-Host "No log file found"
    exit 1
}

Write-Host ""
Write-Host "ECONOMIC PIPELINE ANALYSIS" -ForegroundColor Green
Write-Host "============================================================" -ForegroundColor Green
Write-Host ""

# Count occurrences
$tiff = (Get-Content $LogFile | Measure-Object -Line).Lines
$opportunities = (Select-String -Path $LogFile -Pattern "OPPORTUNITY_" | Measure-Object).Count
$accepted = (Select-String -Path $LogFile -Pattern "class=ACCEPTED" | Measure-Object).Count

$negProfit = (Select-String -Path $LogFile -Pattern "profit_negative" | Measure-Object).Count
$belowMin = (Select-String -Path $LogFile -Pattern "profit_below_minimum" | Measure-Object).Count
$gasToo = (Select-String -Path $LogFile -Pattern "gas_too_high" | Measure-Object).Count
$notComp = (Select-String -Path $LogFile -Pattern "route_not_competitive" | Measure-Object).Count
$bribeToo = (Select-String -Path $LogFile -Pattern "bribe_too_high" | Measure-Object).Count

Write-Host "DETECTION:" -ForegroundColor Cyan
Write-Host "  Opportunities: $opportunities"
Write-Host "  Accepted:      $accepted"
Write-Host ""

Write-Host "REJECTIONS:" -ForegroundColor Red
$totalRej = $negProfit + $belowMin + $gasToo + $notComp + $bribeToo
Write-Host "  Total:         $totalRej"
Write-Host "    Negative Profit:        $negProfit"
Write-Host "    Below Minimum:          $belowMin"
Write-Host "    Gas Too High:           $gasToo"
Write-Host "    Not Competitive:        $notComp"
Write-Host "    Bribe Too High:         $bribeToo"
Write-Host ""

if ($belowMin -gt 0 -and $belowMin -gt ($totalRej * 0.35)) {
    Write-Host "🎯 PRIMARY BOTTLENECK: Below-Minimum Profit" -ForegroundColor Red
    Write-Host "   $belowMin of $totalRej rejections ($([math]::Round(($belowMin/$totalRej)*100,1))%)" -ForegroundColor Yellow
} elseif ($gasToo -gt 0 -and $gasToo -gt ($totalRej * 0.25)) {
    Write-Host "🎯 PRIMARY BOTTLENECK: Gas Costs" -ForegroundColor Red
    Write-Host "   $gasToo of $totalRej rejections ($([math]::Round(($gasToo/$totalRej)*100,1))%)" -ForegroundColor Yellow
} else {
    Write-Host "Mixed rejection reasons" -ForegroundColor Yellow
}

Write-Host ""
Write-Host "Analysis complete!" -ForegroundColor Green
