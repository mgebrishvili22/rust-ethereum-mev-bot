@echo off
set DRY_RUN=true
set NO_TUI=true
set RUST_LOG=info
target\release\rust-ethereum-mev-bot.exe > run_v52_router.log 2>&1
