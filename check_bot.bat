@echo off
echo Checking bot PID %1...
tasklist /fi "PID eq %1" /nh 2>nul
echo ---STDERR TAIL---
type "%~dp0bot_run34_stderr.log" 2>nul
echo ---STDOUT TAIL---
for /f "tokens=*" %%a in ('type "%~dp0bot_run34_stdout.log" 2^>nul ^| findstr "FLASH GAS-OK BLOCK-GUARD panic thread"') do echo %%a
echo ---DONE---
