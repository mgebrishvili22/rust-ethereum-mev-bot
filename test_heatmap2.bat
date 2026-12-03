@echo off
set RUST_LOG=info
set DRY_RUN=true
if "%PRIVATE_KEY%"=="" (echo Configure PRIVATE_KEY in your local environment and exit /b 1)
if "%FLASHBOTS_AUTH_KEY%"=="" (echo Configure FLASHBOTS_AUTH_KEY in your local environment and exit /b 1)
if "%CONTRACT_ADDRESS%"=="" (echo Configure CONTRACT_ADDRESS in your local environment and exit /b 1)
if "%COINBASE_PAY_ADDRESS%"=="" (echo Configure COINBASE_PAY_ADDRESS in your local environment and exit /b 1)
set RPC_URL=ws://127.0.0.1:8546
set RPC_HTTP=https://your-rpc-endpoint.example
set "PRIVATE_KEY=%PRIVATE_KEY%"
set "CONTRACT_ADDRESS=%CONTRACT_ADDRESS%"
set "COINBASE_PAY_ADDRESS=%COINBASE_PAY_ADDRESS%"
set "FLASHBOTS_AUTH_KEY=%FLASHBOTS_AUTH_KEY%"
echo Starting POOL-HEATMAP dry-run validation...
target\release\rust-ethereum-mev-bot.exe 2>&1 | findstr /C:"POOL-HEATMAP" /C:"MULTI-BACKRUN" /C:"FLOW-PREDICT"
