import re
import sys
import json
from collections import defaultdict

def strip_ansi(text):
    ansi_escape = re.compile(r'\x1B(?:[@-Z\\-_]|\[[0-?]*[ -/]*[@-~])')
    return ansi_escape.sub('', text)

def analyze_log(file_path):
    metrics = {
        "pending_recv": 0,
        "decoded_tx": 0,
        "pool_hits": 0,
        "candidates_found": 0,
        "sim_passed": 0,
        "bundles_submitted": 0,
        "bundles_included": 0,
        "failed_reasons": defaultdict(int),
        "total_profit_found": 0.0,
        "strat_timings": defaultdict(list)
    }

    # Robust Patterns
    re_pending = re.compile(r"pending stream alive:.*recv=(\d+).*routed=(\d+)", re.I)
    re_telem = re.compile(r"BACKRUN TELEM.*pending=(\d+).*decoded=(\d+).*pool_hit=(\d+)", re.I)
    re_found = re.compile(r"FOUND: profit=\$([\d\.]+)", re.I)
    re_sim_passed = re.compile(r"REVM PASSED", re.I)
    re_submitted = re.compile(r"Arb Tx hash: 0x", re.I)
    re_included = re.compile(r"\[INTEGRITY-PM\] Included bundle", re.I)
    re_fail = re.compile(r"REVM REVERTED: (.*)", re.I)
    re_timing = re.compile(r"\[STRAT-TIMING\] (.*?) = (\d+)ms", re.I)
    re_pnl = re.compile(r"PROFIT_REALIZED: \$([\d\.]+)", re.I)

    encodings = ['utf-16', 'utf-8']
    lines = []
    
    for enc in encodings:
        try:
            with open(file_path, 'r', encoding=enc, errors='ignore') as f:
                lines = f.readlines()
                if len(lines) > 0:
                    break
        except Exception as e:
            continue

    for line in lines:
        line = strip_ansi(line)
        # Pending stream
        m = re_pending.search(line)
        if m:
            metrics["pending_recv"] += int(m.group(1))
        
        # Decoding & Pool Hits
        m = re_telem.search(line)
        if m:
            metrics["decoded_tx"] += int(m.group(2))
            metrics["pool_hits"] += int(m.group(3))
        
        # Candidates
        m = re_found.search(line)
        if m:
            metrics["candidates_found"] += 1
            metrics["total_profit_found"] += float(m.group(1))
                
        # Sim Passed
        if re_sim_passed.search(line):
            metrics["sim_passed"] += 1
        
        # Submitted
        if re_submitted.search(line):
            metrics["bundles_submitted"] += 1
        
        # Fail reasons
        m = re_fail.search(line)
        if m:
            reason = m.group(1).strip()
            metrics["failed_reasons"][reason] += 1
        
        # Timings
        m = re_timing.search(line)
        if m:
            metrics["strat_timings"][m.group(1)].append(int(m.group(2)))

    # Final Formatting
    print("\n" + "="*50)
    print("📊 RUST MEV BOT - EXECUTION FUNNEL AUDIT")
    print("="*50)
    print(f"🔹 Pending Recv:      {metrics['pending_recv']}")
    print(f"🔹 Decoded TXs:      {metrics['decoded_tx']}")
    print(f"🔹 Pool Hits:        {metrics['pool_hits']}")
    print(f"🔹 Candidates Found: {metrics['candidates_found']}")
    print(f"🔹 REVM Passed:      {metrics['sim_passed']}")
    print(f"🔹 Submitted:        {metrics['bundles_submitted']}")
    print(f"🔹 Total Potential:  ${metrics['total_profit_found']:.2f}")
    
    print("\n📉 REJECTION ANALYSIS:")
    for reason, count in metrics["failed_reasons"].items():
        print(f"  - {reason}: {count}")
        
    print("\n⚡ LATENCY AUDIT (AVG):")
    for strat, times in metrics["strat_timings"].items():
        avg = sum(times) / len(times) if times else 0
        print(f"  - {strat:15}: {avg:.2f}ms")
    print("="*50 + "\n")

if __name__ == "__main__":
    log_file = "live_hunt_v2.log"
    if len(sys.argv) > 1:
        log_file = sys.argv[1]
    analyze_log(log_file)
