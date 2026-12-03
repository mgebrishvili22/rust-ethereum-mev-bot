@echo off
set DRY_RUN=true
set NO_TUI=true
set RUST_LOG=info
echo Starting DRY RUN test...
target\release\rust-ethereum-mev-bot.exe > run_v51_compete.log 2> run_v51_compete.log.err
