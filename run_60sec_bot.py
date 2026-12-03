#!/usr/bin/env python3
import subprocess
from pathlib import Path
import os
from pathlib import Path
import time
from pathlib import Path
import sys
from pathlib import Path
from datetime import datetime

# Set working directory
workdir = str(Path(__file__).resolve().parent)
os.chdir(workdir)

# Generate timestamp for log files
timestamp = datetime.now().strftime("%Y%m%d_%H%M")
logfile = f"FULL_ANALYSIS_LOG_1hour_{timestamp}.txt"
errfile = f"FULL_ANALYSIS_LOG_1hour_ERR_{timestamp}.txt"

print(f"Starting 60-second bot run")
print(f"Log file: {logfile}")
print(f"Err file: {errfile}")
print(f"Timestamp: {timestamp}")

# Set environment variables
env = os.environ.copy()
env["RUST_LOG"] = "trace"
env["NO_TUI"] = "true"
env["DECISION_TRACE_JSON"] = "true"

# Open log files
with open(logfile, 'w') as out_f, open(errfile, 'w') as err_f:
    # Start the process
    start_time = datetime.now()
    print(f"RUN_START: {start_time}")
    
    proc = subprocess.Popen(
        [r".\target\release\rust-ethereum-mev-bot.exe"],
        stdout=out_f,
        stderr=err_f,
        env=env
    )
    
    # Wait for 60 seconds
    time.sleep(60)
    
    # Terminate the process
    try:
        proc.terminate()
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()
    
    end_time = datetime.now()
    print(f"RUN_END: {end_time}")

# Verify files exist and read timestamps
if os.path.exists(logfile):
    with open(logfile, 'r') as f:
        first_line = f.readline()
        f.seek(0)
        lines = f.readlines()
        last_line = lines[-1] if lines else ""
    
    print(f"STDOUT_LOG: {os.path.join(workdir, logfile)}")
    print(f"First log entry: {first_line.strip()[:100]}")
    print(f"Last log entry: {last_line.strip()[:100]}")

if os.path.exists(errfile):
    print(f"STDERR_LOG: {os.path.join(workdir, errfile)}")

print("Done")
