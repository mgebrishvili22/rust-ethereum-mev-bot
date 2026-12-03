@echo off
set RUST_LOG=info
set DRY_RUN=true
set RPC_URL=ws://127.0.0.1:8546
set RPC_HTTP=https://your-rpc-endpoint.example
set PRIVATE_KEY=%PRIVATE_KEY%
set CONTRACT_ADDRESS=%CONTRACT_ADDRESS%
set COINBASE_PAY_ADDRESS=%COINBASE_PAY_ADDRESS%
set FLASHBOTS_AUTH_KEY=%FLASHBOTS_AUTH_KEY%

echo Starting MEV Bot v56 (Pool Heatmap) DRY RUN...
target\release\rust-ethereum-mev-bot.exe > run_v56_heatmap.log 2>&1
