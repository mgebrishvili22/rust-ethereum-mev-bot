@echo off
REM v60: Bundle Fanout Strategy Test
REM Runs for 15 minutes in DRY_RUN mode to test multi-bundle submission

set DRY_RUN=true
set RUST_LOG=info
set ENABLE_ATOMIC_ARB=true
set ENABLE_FLASH_LOAN_ARB=true
set ENABLE_CYCLIC_ARB=true
set ENABLE_BACKRUN=true

echo ========================================
echo Bundle Fanout Test - 15 minute run
echo ========================================
echo.
echo Expected logs:
echo   [BUNDLE-FANOUT] block=... bundles_sent=1/2/3
echo   [BUNDLE-CHOICE] rank=1/2/3 strategy=...
echo   [PHANTOM-GUARD] Route ... suppressed
echo.
echo Starting bot...
timeout /t 900 target\release\mev-bot.exe 2> run_fanout_test.log.err

echo.
echo Test complete. Checking results...
echo.

REM Count fanout log lines
findstr /C:"[BUNDLE-FANOUT]" run_fanout_test.log.err > nul
if %errorlevel% equ 0 (
    echo [OK] Bundle fanout logs found
) else (
    echo [WARN] No bundle fanout logs found
)

REM Count multi-bundle blocks
findstr /R /C:"\[BUNDLE-FANOUT\].*bundles_sent=[2-9]" run_fanout_test.log.err > nul
if %errorlevel% equ 0 (
    echo [OK] Multi-bundle blocks detected (sent 2+ bundles)
) else (
    echo [INFO] All blocks sent 0-1 bundles (no multi-bundle blocks)
)

REM Check for phantom guard
findstr /C:"[PHANTOM-GUARD]" run_fanout_test.log.err > nul
if %errorlevel% equ 0 (
    echo [OK] Phantom guard active
) else (
    echo [INFO] No phantom guard suppressions (routes were successful)
)

echo.
echo Full logs in: run_fanout_test.log.err
echo.
pause
