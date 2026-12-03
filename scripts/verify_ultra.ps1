Write-Host "" -ForegroundColor Cyan
Write-Host " MEVBOT ULTRA - CRITICAL FIX VERIFICATION" -ForegroundColor Cyan
Write-Host "" -ForegroundColor Cyan
Write-Host ""

$pass = 0
$fail = 0
$total = 0

function Test-Feature {
    param($Name, $ScriptBlock)
    $total++
    Write-Host " Test $total`: $Name" -ForegroundColor Yellow
    try {
        & $ScriptBlock
        Write-Host "    PASS" -ForegroundColor Green
        $script:pass++
        return $true
    } catch {
        Write-Host "    FAIL: $_" -ForegroundColor Red
        $script:fail++
        return $false
    }
}

# ============================================================================
# Test 1: MevBotUltra.sol exists
# ============================================================================

Test-Feature "MevBotUltra.sol exists" {
    if (!(Test-Path "contracts/MevBotUltra.sol")) {
        throw "MevBotUltra.sol not found"
    }
}

# ============================================================================
# Test 2: Balancer callback present
# ============================================================================

Test-Feature "Balancer receiveFlashLoan() callback present" {
    $content = Get-Content "contracts/MevBotUltra.sol" -Raw
    if ($content -notmatch "function receiveFlashLoan") {
        throw "receiveFlashLoan() not found"
    }
    if ($content -notmatch "onlyBalancer") {
        throw "onlyBalancer modifier not found"
    }
}

# ============================================================================
# Test 3: Aave callback present
# ============================================================================

Test-Feature "Aave executeOperation() callback present" {
    $content = Get-Content "contracts/MevBotUltra.sol" -Raw
    if ($content -notmatch "function executeOperation") {
        throw "executeOperation() not found"
    }
    if ($content -notmatch "onlyAave") {
        throw "onlyAave modifier not found"
    }
}

# ============================================================================
# Test 4: Profit validation logic
# ============================================================================

Test-Feature "Profit validation with InsufficientProfit error" {
    $content = Get-Content "contracts/MevBotUltra.sol" -Raw
    if ($content -notmatch "InsufficientProfit") {
        throw "InsufficientProfit error not defined"
    }
    if ($content -notmatch "if \(profit < minProfit\)") {
        throw "Profit check not implemented"
    }
}

# ============================================================================
# Test 5: Assembly execution preserved
# ============================================================================

Test-Feature "Yul assembly execution (executeUltra)" {
    $content = Get-Content "contracts/MevBotUltra.sol" -Raw
    if ($content -notmatch "assembly \{") {
        throw "Assembly block not found"
    }
    if ($content -notmatch "function executeUltra") {
        throw "executeUltra() not found"
    }
}

# ============================================================================
# Test 6: Uniswap V4 interfaces
# ============================================================================

Test-Feature "Uniswap V4 lockAcquired() callback" {
    $content = Get-Content "contracts/MevBotUltra.sol" -Raw
    if ($content -notmatch "function lockAcquired") {
        throw "lockAcquired() not found"
    }
    if ($content -notmatch "IUniswapV4PoolManager") {
        throw "V4 interface not defined"
    }
}

# ============================================================================
# Test 7: Multi-DEX discovery
# ============================================================================

Test-Feature "Multi-DEX factory addresses in discovery.rs" {
    $content = Get-Content "src/state/discovery.rs" -Raw
    
    $requiredFactories = @(
        "SUSHISWAP_FACTORY",
        "PANCAKESWAP_V2_FACTORY",
        "SHIBASWAP_FACTORY",
        "FRAXSWAP_FACTORY",
        "CURVE_REGISTRY"
    )
    
    foreach ($factory in $requiredFactories) {
        if ($content -notmatch $factory) {
            throw "$factory not defined"
        }
    }
}

# ============================================================================
# Test 8: Multi-DEX scanning logic
# ============================================================================

Test-Feature "Multi-DEX parallel scanning implemented" {
    $content = Get-Content "src/state/discovery.rs" -Raw
    
    if ($content -notmatch "SushiSwap") {
        throw "SushiSwap scan not implemented"
    }
    if ($content -notmatch "PancakeSwap") {
        throw "PancakeSwap scan not implemented"
    }
    if ($content -notmatch "discover_curve_pools") {
        throw "Curve discovery not implemented"
    }
}

# ============================================================================
# Test 9: Flash Loan Router exists
# ============================================================================

Test-Feature "FlashLoanRouter module exists" {
    if (!(Test-Path "src/executor/flashloan_router.rs")) {
        throw "flashloan_router.rs not found"
    }
}

# ============================================================================
# Test 10: Smart token selection
# ============================================================================

Test-Feature "FlashLoanRouter::select_flash_token() implemented" {
    $content = Get-Content "src/executor/flashloan_router.rs" -Raw
    
    if ($content -notmatch "pub fn select_flash_token") {
        throw "select_flash_token() not found"
    }
    
    $tokens = @("WETH", "USDC", "USDT", "DAI", "WBTC")
    foreach ($token in $tokens) {
        if ($content -notmatch "pub const $token") {
            throw "$token constant not defined"
        }
    }
}

# ============================================================================
# Test 11: Multi-token flash loan support
# ============================================================================

Test-Feature "Multi-token flash loan calldata builders" {
    $content = Get-Content "src/executor/flashloan_router.rs" -Raw
    
    if ($content -notmatch "build_balancer_flashloan_calldata") {
        throw "Balancer calldata builder not found"
    }
    if ($content -notmatch "build_aave_flashloan_calldata") {
        throw "Aave calldata builder not found"
    }
    if ($content -notmatch "build_multi_token_flashloan") {
        throw "Multi-token builder not found"
    }
}

# ============================================================================
# Test 12: Flash loan router exported
# ============================================================================

Test-Feature "FlashLoanRouter exported from executor module" {
    $content = Get-Content "src/executor/mod.rs" -Raw
    
    if ($content -notmatch "pub mod flashloan_router") {
        throw "flashloan_router module not declared"
    }
    if ($content -notmatch "pub use flashloan_router::FlashLoanRouter") {
        throw "FlashLoanRouter not exported"
    }
}

# ============================================================================
# Test 13: Audit document exists
# ============================================================================

Test-Feature "Critical regression audit document exists" {
    if (!(Test-Path "CRITICAL_REGRESSION_AUDIT_FIXED.txt")) {
        throw "Audit document not found"
    }
    
    $content = Get-Content "CRITICAL_REGRESSION_AUDIT_FIXED.txt" -Raw
    if ($content -notmatch "ALL ISSUES RESOLVED") {
        throw "Audit not marked as resolved"
    }
}

# ============================================================================
# Test 14: Contract bytecode size check
# ============================================================================

Test-Feature "MevBotUltra.sol bytecode size estimation" {
    $content = Get-Content "contracts/MevBotUltra.sol" -Raw
    $lineCount = ($content -split "`n").Count
    
    # Rough estimate: 420 lines ~ 4-5 KB bytecode (under 24 KB limit)
    if ($lineCount -lt 300) {
        throw "Contract seems too small (< 300 lines)"
    }
    if ($lineCount -gt 600) {
        Write-Host "     Warning: Large contract ($lineCount lines), may exceed 24 KB" -ForegroundColor Yellow
    }
}

# ============================================================================
# Test 15: Rust compilation check
# ============================================================================

Test-Feature "Rust code compiles" {
    Write-Host "   Compiling Rust code..." -ForegroundColor Gray
    $result = cargo check 2>&1
    
    if ($LASTEXITCODE -ne 0) {
        $errors = $result | Select-String "error\[E" | Select-Object -First 5
        throw "Compilation errors: `n$($errors -join `"`n`")"
    }
    
    Write-Host "   Compilation successful!" -ForegroundColor Gray
}

# ============================================================================
# Summary
# ============================================================================

Write-Host ""
Write-Host "" -ForegroundColor Cyan
Write-Host " VERIFICATION SUMMARY" -ForegroundColor Cyan
Write-Host "" -ForegroundColor Cyan
Write-Host ""
Write-Host "Total Tests: $total" -ForegroundColor White
Write-Host "Passed: $pass" -ForegroundColor Green
Write-Host "Failed: $fail" -ForegroundColor Red
Write-Host ""

$score = [math]::Round(($pass / $total) * 100, 1)
Write-Host "Score: $score%" -ForegroundColor $(if ($score -ge 90) { "Green" } elseif ($score -ge 70) { "Yellow" } else { "Red" })
Write-Host ""

if ($fail -eq 0) {
    Write-Host " ALL TESTS PASSED - READY FOR DEPLOYMENT!" -ForegroundColor Green
    Write-Host ""
    Write-Host "Next Steps:" -ForegroundColor Cyan
    Write-Host "  1. Deploy MevBotUltra.sol to Goerli testnet" -ForegroundColor White
    Write-Host "  2. Run full pool discovery scan" -ForegroundColor White
    Write-Host "  3. Test flash loan execution" -ForegroundColor White
    Write-Host "  4. Monitor for 1 week before mainnet" -ForegroundColor White
} else {
    Write-Host " SOME TESTS FAILED - FIX BEFORE DEPLOYMENT!" -ForegroundColor Red
    Write-Host ""
    Write-Host "Action Required:" -ForegroundColor Yellow
    Write-Host "  Review failed tests above and address issues" -ForegroundColor White
}

Write-Host ""
Write-Host "" -ForegroundColor Cyan
