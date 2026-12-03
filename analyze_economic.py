#!/usr/bin/env python3
"""
Economic Pipeline Diagnostic Analyzer
Analyzes MEV bot logs to identify profitability bottlenecks

Usage:
    python analyze_economic.py --log runtime_validation_*.log
    python analyze_economic.py --log latest  # Use most recent log
    python analyze_economic.py --log logs/debug.log --format detailed
"""

import re
import json
from pathlib import Path
from collections import defaultdict, Counter
from statistics import mean, median, stdev, quantiles
from datetime import datetime
from typing import List, Dict, Tuple, Optional
import argparse
import sys


class EconomicAnalyzer:
    """Analyzes economic decision logs from MEV bot"""
    
    def __init__(self, log_file: str):
        self.log_file = Path(log_file)
        if not self.log_file.exists():
            raise FileNotFoundError(f"Log file not found: {log_file}")
        
        self.opportunities = []
        self.rejections = defaultdict(int)
        self.accepted = []
        self.parse_logs()
    
    def parse_logs(self):
        """Parse log file and extract economic decisions"""
        with open(self.log_file, 'r', encoding='utf-8', errors='ignore') as f:
            for line in f:
                # Extract ECON_DECISION lines
                if '[ECON_DECISION]' in line:
                    self._parse_econ_line(line)
                
                # Extract profit filtering decisions
                elif '[PROFIT_ENGINE]' in line and 'Filtered' in line:
                    self._parse_rejection_line(line)
                
                # Count opportunities
                elif '[OPPORTUNITY_' in line:
                    self.opportunities.append(line)
                
                # Extract accepted bundles
                elif '✅' in line and ('strategy' in line.lower() or 'net=' in line.lower()):
                    self.accepted.append(line)
    
    def _parse_econ_line(self, line: str):
        """Parse economic decision line with detailed metrics"""
        # Pattern: [ECON_DECISION] class=... | gross=$X gas=$Y ... 
        metrics = {
            'raw_line': line,
            'class': self._extract_value(line, r'class=(\w+)'),
            'gross_profit': self._extract_float(line, r'gross=\$([\d.]+)'),
            'gas_cost': self._extract_float(line, r'gas=\$([\d.]+)'),
            'gas_percent': self._extract_float(line, r'\(([\d.]+)%\s+of\s+gross'),
            'bribe_amount': self._extract_float(line, r'bribe=\$([\d.]+)'),
            'bribe_pct': self._extract_int(line, r'bribe=\$[\d.]+ \((\d+)%\)'),
            'flash_fee': self._extract_float(line, r'flash=\$([\d.]+)'),
            'slippage': self._extract_float(line, r'slip=\$([\d.]+)'),
            'after_gas': self._extract_float(line, r'after_gas=\$([\d.]+)'),
            'after_bribe': self._extract_float(line, r'after_bribe=\$([\d.]+)'),
            'gas_source': self._extract_value(line, r'gas_src=(\w+)'),
            'base_fee': self._extract_float(line, r'base_fee_gwei=([\d.]+)'),
        }
        if metrics['class']:
            self.opportunities.append(metrics)
    
    def _parse_rejection_line(self, line: str):
        """Track rejection reasons"""
        if 'NegativeProfit' in line:
            self.rejections['profit_negative'] += 1
        elif 'BelowMinimum' in line:
            self.rejections['profit_below_minimum'] += 1
        elif 'GasTooExpensive' in line:
            self.rejections['gas_too_high'] += 1
        elif 'SuspiciouslyHigh' in line:
            self.rejections['route_not_competitive'] += 1
        elif 'FlashLoanKillsProfit' in line:
            self.rejections['bribe_too_high'] += 1
    
    def _extract_value(self, line: str, pattern: str) -> Optional[str]:
        """Extract string value from line"""
        match = re.search(pattern, line)
        return match.group(1) if match else None
    
    def _extract_float(self, line: str, pattern: str) -> Optional[float]:
        """Extract float value from line"""
        match = re.search(pattern, line)
        return float(match.group(1)) if match else None
    
    def _extract_int(self, line: str, pattern: str) -> Optional[int]:
        """Extract integer value from line"""
        match = re.search(pattern, line)
        return int(match.group(1)) if match else None
    
    def categorize_opportunities(self) -> Dict:
        """Categorize opportunities by status"""
        structured = [opp for opp in self.opportunities if isinstance(opp, dict)]
        
        return {
            'accepted': [o for o in structured if o['class'] == 'ACCEPTED'],
            'below_min': [o for o in structured if o['class'] == 'profit_below_minimum'],
            'negative': [o for o in structured if o['class'] == 'profit_negative'],
            'gas_too_high': [o for o in structured if o['class'] == 'gas_too_high'],
            'not_competitive': [o for o in structured if o['class'] == 'route_not_competitive'],
            'bribe_too_high': [o for o in structured if o['class'] == 'bribe_too_high'],
        }
    
    def calculate_statistics(self) -> Dict:
        """Calculate comprehensive statistics"""
        categories = self.categorize_opportunities()
        all_structured = [o for o in self.opportunities if isinstance(o, dict)]
        
        def extract_metrics(opp_list, key):
            values = [o[key] for o in opp_list if o.get(key) is not None]
            if not values:
                return None
            return {
                'count': len(values),
                'mean': mean(values),
                'median': median(values),
                'min': min(values),
                'max': max(values),
                'q25': quantiles(values, n=4)[0] if len(values) >= 4 else None,
                'q75': quantiles(values, n=4)[2] if len(values) >= 4 else None,
                'stdev': stdev(values) if len(values) > 1 else 0,
            }
        
        return {
            'total': len(all_structured),
            'gross_profit': extract_metrics(all_structured, 'gross_profit'),
            'gas_cost': extract_metrics(all_structured, 'gas_cost'),
            'gas_percent': extract_metrics(all_structured, 'gas_percent'),
            'bribe_amount': extract_metrics(all_structured, 'bribe_amount'),
            'bribe_pct': extract_metrics(all_structured, 'bribe_pct'),
            'after_gas': extract_metrics(all_structured, 'after_gas'),
            'after_bribe': extract_metrics(all_structured, 'after_bribe'),
            'base_fee': extract_metrics(all_structured, 'base_fee'),
        }
    
    def generate_report(self, format_type: str = 'summary') -> str:
        """Generate comprehensive analysis report"""
        categories = self.categorize_opportunities()
        stats = self.calculate_statistics()
        total_opps = len(self.opportunities)
        
        report_lines = [
            "=" * 70,
            "ECONOMIC PIPELINE DIAGNOSTIC REPORT",
            "=" * 70,
            f"Generated: {datetime.now().strftime('%Y-%m-%d %H:%M:%S')}",
            f"Log File: {self.log_file.name}",
            "",
            "OPPORTUNITY PIPELINE BREAKDOWN",
            "-" * 70,
            f"Total Opportunities:          {total_opps}",
            f"Accepted (ready for bundle):  {len(categories['accepted'])} ({self._pct(len(categories['accepted']), total_opps)}%)",
            f"Rejected (profit filter):     {sum(len(v) for k,v in categories.items() if k != 'accepted')} ({self._pct(sum(len(v) for k,v in categories.items() if k != 'accepted'), total_opps)}%)",
            "",
            "REJECTION REASON DISTRIBUTION",
            "-" * 70,
        ]
        
        rejection_breakdown = [
            ('Below Minimum Profit', len(categories['below_min'])),
            ('Gas Too High', len(categories['gas_too_high'])),
            ('Negative Profit', len(categories['negative'])),
            ('Route Not Competitive', len(categories['not_competitive'])),
            ('Bribe Too High', len(categories['bribe_too_high'])),
        ]
        
        total_rejected = sum(count for _, count in rejection_breakdown)
        for reason, count in sorted(rejection_breakdown, key=lambda x: x[1], reverse=True):
            if count > 0:
                pct = self._pct(count, total_rejected) if total_rejected > 0 else 0
                bar = "█" * int(pct / 5)
                report_lines.append(f"  {reason:.<40} {count:>5} ({pct:>5.1f}%) {bar}")
        
        report_lines.extend([
            "",
            "ECONOMIC METRICS ANALYSIS",
            "-" * 70,
        ])
        
        # Profitability metrics
        if stats['gross_profit']:
            gp = stats['gross_profit']
            report_lines.append(
                f"Gross Profit (before costs):"
            )
            report_lines.append(f"  Average: ${gp['mean']:.4f}  |  Q25: ${gp['q25']:.4f}  |  Q75: ${gp['q75']:.4f}")
            report_lines.append(f"  Range:   ${gp['min']:.4f} → ${gp['max']:.4f}")
            report_lines.append(f"  Stdev:   ${gp['stdev']:.4f}")
        
        if stats['gas_cost']:
            gc = stats['gas_cost']
            gp_pct = stats['gas_percent']
            report_lines.append(f"")
            report_lines.append(f"Gas Costs:")
            report_lines.append(f"  Average: ${gc['mean']:.4f}  |  {gp_pct['mean']:.1f}% of gross")
            report_lines.append(f"  Range:   ${gc['min']:.4f} → ${gc['max']:.4f}")
            if gc['mean'] > gp['mean'] * 0.8:
                report_lines.append(f"  ⚠️  WARNING: Gas consuming {gp_pct['mean']:.1f}% of gross profit!")
        
        if stats['bribe_amount']:
            br = stats['bribe_amount']
            br_pct = stats['bribe_pct']
            report_lines.append(f"")
            report_lines.append(f"Bribe Amounts (to builder):")
            report_lines.append(f"  Average: ${br['mean']:.4f}  |  {br_pct['mean']:.1f}%")
            report_lines.append(f"  Range:   ${br['min']:.4f} → ${br['max']:.4f}")
        
        if stats['after_bribe']:
            ap = stats['after_bribe']
            report_lines.append(f"")
            report_lines.append(f"Net Profit (final, after all costs):")
            report_lines.append(f"  Average: ${ap['mean']:.6f}")
            report_lines.append(f"  Q25-Q75: ${ap['q25']:.6f} → ${ap['q75']:.6f}")
            report_lines.append(f"  Range:   ${ap['min']:.6f} → ${ap['max']:.6f}")
        
        report_lines.extend([
            "",
            "KEY FINDINGS",
            "-" * 70,
        ])
        
        # Identify bottlenecks
        if len(categories['below_min']) > total_rejected * 0.4:
            report_lines.append(
                f"🎯 DOMINANT BOTTLENECK: Below-Minimum Profit Filter"
            )
            report_lines.append(
                f"   • {self._pct(len(categories['below_min']), total_rejected)}% of rejections are due to profit threshold"
            )
            report_lines.append(
                f"   • Estimated MIN_PROFIT_USD = $0.01 (set in config)"
            )
            report_lines.append(
                f"   • RECOMMENDATION: Lower threshold or increase bribe aggressiveness"
            )
        
        if len(categories['gas_too_high']) > total_rejected * 0.3:
            report_lines.append(
                f"🎯 BOTTLENECK: Gas Costs Too High ({self._pct(len(categories['gas_too_high']), total_rejected)}% of rejections)"
            )
            if stats['gas_percent'] and stats['gas_percent']['mean'] > 80:
                report_lines.append(
                    f"   • Average gas is {stats['gas_percent']['mean']:.1f}% of gross profit"
                )
                report_lines.append(
                    f"   • RECOMMENDATION: Focus on lower-gas strategies or increase gas cost threshold"
                )
        
        report_lines.extend([
            "",
            "CONVERSION EFFICIENCY",
            "-" * 70,
            f"Opportunities → After Filter: {self._pct(len(categories['accepted']), total_opps)}% pass through",
            f"Filter → Bundle Submission:   {self._pct(len(self.accepted), len(categories['accepted']) if categories['accepted'] else 1)} accepted bundles",
            f"Detection → Bundle:            {self._pct(len(self.accepted), total_opps)}% overall conversion",
        ])
        
        return "\n".join(report_lines)
    
    def _pct(self, count: int, total: int) -> float:
        """Calculate percentage"""
        return (count / total * 100) if total > 0 else 0.0
    
    def export_json(self) -> str:
        """Export analysis as JSON"""
        categories = self.categorize_opportunities()
        stats = self.calculate_statistics()
        
        return json.dumps({
            'timestamp': datetime.now().isoformat(),
            'log_file': str(self.log_file),
            'summary': {
                'total_opportunities': len(self.opportunities),
                'accepted': len(categories['accepted']),
                'rejected': sum(len(v) for k,v in categories.items() if k != 'accepted'),
            },
            'rejection_breakdown': {k: len(v) for k,v in categories.items()},
            'statistics': stats,
        }, indent=2, default=str)


def main():
    parser = argparse.ArgumentParser(
        description='Analyze MEV bot economic pipeline',
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog='''
Examples:
  python analyze_economic.py --log runtime_validation_20260315.log
  python analyze_economic.py --log latest --format detailed
  python analyze_economic.py --log logs/ --export report.json
        '''
    )
    
    parser.add_argument('--log', type=str, default='latest',
                       help='Log file path or "latest"')
    parser.add_argument('--format', choices=['summary', 'detailed'], default='summary',
                       help='Report format')
    parser.add_argument('--export', type=str, help='Export as JSON to file')
    parser.add_argument('--save-report', action='store_true',
                       help='Save report to file')
    
    args = parser.parse_args()
    
    # Find latest log if requested
    log_file = args.log
    if log_file == 'latest':
        logs = list(Path('.').glob('runtime_validation_*.log'))
        if not logs:
            print("❌ No runtime_validation_*.log files found", file=sys.stderr)
            sys.exit(1)
        log_file = str(max(logs, key=lambda p: p.stat().st_mtime))
        print(f"ℹ️  Using latest: {Path(log_file).name}")
    
    # Analyze
    try:
        analyzer = EconomicAnalyzer(log_file)
    except FileNotFoundError as e:
        print(f"❌ {e}", file=sys.stderr)
        sys.exit(1)
    
    # Generate report
    report = analyzer.generate_report(args.format)
    print(report)
    
    # Save report
    if args.save_report:
        report_file = f"ECONOMIC_ANALYSIS_{datetime.now().strftime('%Y%m%d_%H%M%S')}.txt"
        Path(report_file).write_text(report)
        print(f"\n💾 Report saved: {report_file}")
    
    # Export JSON
    if args.export:
        json_data = analyzer.export_json()
        Path(args.export).write_text(json_data)
        print(f"💾 JSON export saved: {args.export}")


if __name__ == '__main__':
    main()
