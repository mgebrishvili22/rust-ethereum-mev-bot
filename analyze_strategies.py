#!/usr/bin/env python3
"""
MEV Bot Strategy Comparison Analyzer
Compares profit metrics across different execution strategies
"""

import json
import sys
from pathlib import Path
from collections import defaultdict
from datetime import datetime
from typing import Dict, List, Any

def load_jsonl(filepath: str) -> List[Dict[str, Any]]:
    """Load JSONL file into list of dicts"""
    records = []
    try:
        with open(filepath, 'r') as f:
            for line in f:
                if line.strip():
                    records.append(json.loads(line))
    except Exception as e:
        print(f"Error loading {filepath}: {e}", file=sys.stderr)
    return records

def analyze_telemetry(records: List[Dict[str, Any]]) -> Dict[str, Any]:
    """Analyze telemetry records and extract metrics by strategy"""

    strategies = defaultdict(lambda: {
        'detected': [],
        'gas_ok': [],
        'dispatch': [],
        'complete': [],
        'failed': [],
        'total_profit_usd': 0,
        'total_gas_cost_usd': 0,
        'opportunities': 0,
        'successful': 0,
        'success_rate': 0,
    })

    # Track unique opportunities per strategy
    seen_opportunities = defaultdict(set)

    for record in records:
        strategy = record.get('strategy', 'Unknown')
        event = record.get('event', '')
        opp_id = record.get('opportunity_id', '')

        # Track unique opportunities
        if event == 'detected':
            seen_opportunities[strategy].add(opp_id)
            strategies[strategy]['opportunities'] += 1
            net_profit_usd = record.get('net_profit_usd', 0)
            if net_profit_usd > 0:
                strategies[strategy]['total_profit_usd'] += net_profit_usd

        # Track events
        if event == 'detected':
            strategies[strategy]['detected'].append(record)
        elif event == 'gas_ok':
            strategies[strategy]['gas_ok'].append(record)
        elif event == 'dispatch':
            strategies[strategy]['dispatch'].append(record)
        elif event == 'complete':
            strategies[strategy]['complete'].append(record)
            strategies[strategy]['successful'] += 1
            net_profit_usd = record.get('net_profit_usd', 0)
            strategies[strategy]['total_profit_usd'] += net_profit_usd

        # Track gas costs
        gas_cost_usd = record.get('gas_estimated_cost_usd', 0)
        if gas_cost_usd > 0:
            strategies[strategy]['total_gas_cost_usd'] += gas_cost_usd

        if 'error' in record and record['error']:
            strategies[strategy]['failed'].append(record)

    # Calculate success rates
    for strategy_name, data in strategies.items():
        if data['opportunities'] > 0:
            data['success_rate'] = (data['successful'] / data['opportunities']) * 100

    return dict(strategies)

def format_usd(value: float) -> str:
    """Format value as USD"""
    return f"${value:,.2f}"

def print_comparison_report(analysis: Dict[str, Any], output_file: str = None):
    """Print formatted comparison report"""

    report_lines = []

    report_lines.append("=" * 100)
    report_lines.append("MEV BOT STRATEGY COMPARISON REPORT")
    report_lines.append(f"Generated: {datetime.now().isoformat()}")
    report_lines.append("=" * 100)
    report_lines.append("")

    # Sort strategies by total profit (descending)
    sorted_strategies = sorted(
        analysis.items(),
        key=lambda x: x[1]['total_profit_usd'],
        reverse=True
    )

    # Summary by strategy
    report_lines.append("SUMMARY BY STRATEGY")
    report_lines.append("-" * 100)
    report_lines.append(f"{'Strategy':<25} {'Opportunities':<15} {'Successful':<15} {'Success Rate':<15} {'Total Profit':<20} {'Gas Cost':<20}")
    report_lines.append("-" * 100)

    for strategy_name, data in sorted_strategies:
        opportunities = data['opportunities']
        successful = data['successful']
        success_rate = data['success_rate']
        total_profit = format_usd(data['total_profit_usd'])
        gas_cost = format_usd(data['total_gas_cost_usd'])

        report_lines.append(
            f"{strategy_name:<25} {opportunities:<15} {successful:<15} {success_rate:>13.1f}% {total_profit:>19} {gas_cost:>19}"
        )

    report_lines.append("")
    report_lines.append("=" * 100)

    # Total summary
    total_opportunities = sum(d['opportunities'] for d in analysis.values())
    total_successful = sum(d['successful'] for d in analysis.values())
    total_profit = sum(d['total_profit_usd'] for d in analysis.values())
    total_gas_cost = sum(d['total_gas_cost_usd'] for d in analysis.values())
    overall_success_rate = (total_successful / total_opportunities * 100) if total_opportunities > 0 else 0

    report_lines.append("OVERALL STATISTICS")
    report_lines.append("-" * 100)
    report_lines.append(f"Total Opportunities Detected: {total_opportunities}")
    report_lines.append(f"Total Successful Executions: {total_successful}")
    report_lines.append(f"Overall Success Rate: {overall_success_rate:.1f}%")
    report_lines.append(f"Total Profit (USD): {format_usd(total_profit)}")
    report_lines.append(f"Total Gas Cost (USD): {format_usd(total_gas_cost)}")
    report_lines.append(f"Net Profit After Gas: {format_usd(total_profit - total_gas_cost)}")
    report_lines.append("")

    # Detailed breakdown
    report_lines.append("DETAILED STRATEGY BREAKDOWN")
    report_lines.append("=" * 100)

    for strategy_name, data in sorted_strategies:
        report_lines.append(f"\n{strategy_name}")
        report_lines.append("-" * 40)
        report_lines.append(f"  Opportunities Detected:     {data['opportunities']}")
        report_lines.append(f"  Successfully Executed:      {data['successful']}")
        report_lines.append(f"  Failed/Skipped:             {data['opportunities'] - data['successful']}")
        report_lines.append(f"  Success Rate:               {data['success_rate']:.1f}%")
        report_lines.append(f"  Total Profit:               {format_usd(data['total_profit_usd'])}")
        report_lines.append(f"  Total Gas Cost:             {format_usd(data['total_gas_cost_usd'])}")
        net_strat_profit = data['total_profit_usd'] - data['total_gas_cost_usd']
        report_lines.append(f"  Net Profit After Gas:       {format_usd(net_strat_profit)}")

        if data['opportunities'] > 0:
            avg_profit_per_opp = data['total_profit_usd'] / data['opportunities']
            report_lines.append(f"  Avg Profit Per Opportunity: {format_usd(avg_profit_per_opp)}")

    report_lines.append("\n" + "=" * 100)

    # Print and optionally save
    report_text = "\n".join(report_lines)
    print(report_text)

    if output_file:
        try:
            with open(output_file, 'w') as f:
                f.write(report_text)
            print(f"\nReport saved to: {output_file}")
        except Exception as e:
            print(f"Error saving report: {e}", file=sys.stderr)

def main():
    telemetry_dir = Path(__file__).parent / "data" / "telemetry"
    attempts_file = telemetry_dir / "attempts.jsonl"

    if not attempts_file.exists():
        print(f"Error: {attempts_file} not found", file=sys.stderr)
        sys.exit(1)

    print(f"Loading telemetry data from {attempts_file}...")
    records = load_jsonl(str(attempts_file))
    print(f"Loaded {len(records)} records\n")

    print("Analyzing strategies...")
    analysis = analyze_telemetry(records)

    output_file = Path(__file__).parent / f"strategy_comparison_{datetime.now().strftime('%Y%m%d_%H%M%S')}.txt"
    print_comparison_report(analysis, str(output_file))

if __name__ == "__main__":
    main()
