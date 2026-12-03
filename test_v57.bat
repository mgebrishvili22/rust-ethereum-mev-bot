@echo off
set RUST_LOG=info
set DRY_RUN=true
set MAX_POSITION_SIZE_ETH=100.0
set RPC_URL=ws://127.0.0.1:8546
set RPC_HTTP=https://your-rpc-endpoint.example
set PRIVATE_KEY=%PRIVATE_KEY%
set CONTRACT_ADDRESS=%CONTRACT_ADDRESS%
set COINBASE_PAY_ADDRESS=%COINBASE_PAY_ADDRESS%
set FLASHBOTS_AUTH_KEY=%FLASHBOTS_AUTH_KEY%

echo ============================================================
echo  MEV Bot V57 — Fix: impact.rs overflow + position limit
echo  DRY_RUN=true  |  MAX_POSITION_SIZE_ETH=100
echo  Running for 10 minutes...
echo ============================================================

powershell -Command "& { $proc = Start-Process -FilePath './target/release/rust-ethereum-mev-bot.exe' -RedirectStandardOutput 'run_v57_fix.log' -RedirectStandardError 'run_v57_fix.log.err' -PassThru -NoNewWindow; Start-Sleep 600; $proc.Kill(); Write-Host 'V57 10-min run complete.' }"
