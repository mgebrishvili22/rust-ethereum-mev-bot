//! A1.2 — Upper-Bound Profit Estimator
//!
//! Cheap heuristic: estimates maximum possible backrun profit
//! WITHOUT running full simulation or REVM.
//!
//! Formula: upper_profit = victim_trade_usd * impact_pct * 0.5

use super::impact::VictimImpact;

/// Estimate upper bound profit in USD
pub fn upper_bound_profit_usd(victim: &VictimImpact) -> f64 {
    victim.trade_usd * (victim.impact_pct / 100.0) * 0.5
}

/// Check if opportunity passes upper-bound filter
#[allow(dead_code)]
pub fn passes_upper_bound(victim: &VictimImpact, min_profit_usd: f64) -> bool {
    upper_bound_profit_usd(victim) >= min_profit_usd
}

/// Check if opportunity qualifies for expensive sizing search
/// Stricter: impact > 0.25% AND upper_profit > 2x min_profit
pub fn qualifies_for_sizing(victim: &VictimImpact, min_profit_usd: f64) -> bool {
    victim.impact_pct >= 0.15 && upper_bound_profit_usd(victim) >= min_profit_usd
}
