//! Dynamic Bribe System â€” Optimal MEV Bundle Bribe Calculation
//!
//! Philosophy: Pay the MINIMUM bribe that wins the auction. Never overpay.
//!
//! Architecture:
//! 1. Tiered base rate by profit size (small profit â†’ keep more, large profit â†’ can afford more)
//! 2. Gas/congestion boost (rising gas = more competition = need higher bribe)
//! 3. Safety cap (net profit must never go negative; configurable min floor)
//! 4. Adaptive feedback loop (failures â†’ +5%, easy wins â†’ -3%)
//!
//! The key insight: a $2 opportunity at 30% bribe ($0.60) loses to a bot bidding 90%.
//! But a $200 opportunity at 50% bribe ($100) wins when competitors only see $100 profit.
//! The tiered system is correct for low-competition niches. The adaptive loop adjusts
//! automatically when competition increases.

use std::collections::{HashMap, VecDeque};
use std::sync::RwLock;
use std::time::{Duration, Instant};
use tracing::{debug, info};

use crate::pricing::victim_classifier::VictimProfile;

// ============================================================================
// CORE DATA STRUCTURES
// ============================================================================

/// All inputs for bribe calculation
#[derive(Debug, Clone)]
pub struct BribeContext {
    /// Gross profit before any deductions, in wei
    pub gross_profit_wei: u128,
    /// Estimated gas cost in wei (base_fee * gas_limit)
    pub gas_cost_wei: u128,
    /// Current ETH price in USD (for USD-floor safety constraint)
    pub eth_price_usd: f64,
    /// Current base fee in gwei
    pub base_fee_gwei: u64,
    /// Strategy name: "Sandwich", "CyclicArbitrage", "Backrun", etc.
    pub strategy: String,
    /// Minimum net profit we must keep, in USD (safety floor)
    /// Default: 1.0 ($1 minimum after everything deducted)
    pub min_net_profit_usd: f64,
}

/// Result of bribe calculation
#[derive(Debug, Clone)]
pub struct BribeResult {
    /// Bribe percentage (0â€“70)
    pub bribe_pct: u8,
    /// Actual bribe amount in wei
    pub bribe_wei: u128,
    /// What we keep after gas + bribe, in wei
    pub net_kept_wei: u128,
    /// What we keep after gas + bribe, in USD
    pub net_kept_usd: f64,
    /// True if safety floor kicked in and capped the bribe
    pub safety_capped: bool,
    /// Human-readable explanation for logging
    pub reason: String,
}

// ============================================================================
// PURE CALCULATION FUNCTION (no state, fully testable)
// ============================================================================

/// Calculate optimal bribe given context and an adaptive offset.
///
/// `adaptive_offset_pct`: signed adjustment from historical learning.
///   -3 = winning easily, reduce bribe
///   0  = neutral
///   +5 = losing bundles, increase bribe
///
/// Returns `BribeResult` with wei amounts and safety guarantees.
pub fn calculate_dynamic_bribe(ctx: &BribeContext, adaptive_offset_pct: i8) -> BribeResult {
    // --- Guard: if gas costs eat all profit, bail ---
    if ctx.gross_profit_wei == 0 || ctx.eth_price_usd <= 0.0 {
        return BribeResult {
            bribe_pct: 0,
            bribe_wei: 0,
            net_kept_wei: 0,
            net_kept_usd: 0.0,
            safety_capped: false,
            reason: "zero profit or price".into(),
        };
    }

    let profit_after_gas = ctx.gross_profit_wei.saturating_sub(ctx.gas_cost_wei);
    if profit_after_gas == 0 {
        return BribeResult {
            bribe_pct: 0,
            bribe_wei: 0,
            net_kept_wei: 0,
            net_kept_usd: 0.0,
            safety_capped: false,
            reason: "gas cost exceeds profit".into(),
        };
    }

    let profit_usd = (profit_after_gas as f64 / 1e18) * ctx.eth_price_usd;

    // --- TIER 1: Base bribe percentage by profit magnitude ---
    // V46 FIX: Invert logic - keep more for small profits, give more for large profits
    // Small profit = high risk = keep most. Large profit = competitive = give more to builder.
    let base_pct: f64 = if profit_usd < 2.0 {
        5.0 // Very small - keep almost everything
    } else if profit_usd < 10.0 {
        10.0 // Small - keep 90%
    } else if profit_usd < 50.0 {
        20.0 // Medium - keep 80%
    } else if profit_usd < 200.0 {
        35.0 // Large - give 35% to builder
    } else {
        50.0 // Very large - competitive bidding
    };

    // --- TIER 2: Gas/congestion boost ---
    // Rising base fee = more bots active = need higher bribe to win inclusion.
    let gas_boost: f64 = if ctx.base_fee_gwei > 150 {
        20.0
    } else if ctx.base_fee_gwei > 80 {
        12.0
    } else if ctx.base_fee_gwei > 40 {
        6.0
    } else {
        0.0
    };

    // --- TIER 3: Adaptive feedback from historical outcomes ---
    let adaptive: f64 = adaptive_offset_pct as f64;

    // Edge retention cap: avoid overpaying when gas already eats the edge.
    let edge_ratio = if ctx.gas_cost_wei > 0 {
        profit_after_gas as f64 / ctx.gas_cost_wei as f64
    } else {
        f64::INFINITY
    };
    // V46 FIX: More conservative caps to ensure positive net
    let thin_edge_cap: f64 = if edge_ratio < 1.5 {
        15.0 // Very thin edge - give only 15%
    } else if edge_ratio < 2.5 {
        25.0 // Thin edge - give 25%
    } else if edge_ratio < 4.0 {
        40.0 // Good edge - give 40%
    } else {
        60.0 // Great edge - give up to 60%
    };
    let retention_cap: f64 = if profit_usd < 5.0 {
        20.0 // Small profit - keep 80%
    } else if profit_usd < 20.0 {
        35.0 // Medium profit - keep 65%
    } else {
        50.0 // Large profit - keep 50%
    };
    let dynamic_cap = thin_edge_cap.min(retention_cap).clamp(5.0, 60.0);

    // --- Raw bribe percentage: sum of all components, clamped by dynamic cap ---
    let raw_pct = (base_pct + gas_boost + adaptive).clamp(10.0, dynamic_cap);

    // --- Compute raw bribe in wei ---
    let bribe_raw_wei = (profit_after_gas as f64 * raw_pct / 100.0) as u128;

    // --- SAFETY CAP: ensure minimum net profit ---
    // We must keep at least `min_net_profit_usd` after paying bribe.
    let min_net_profit_wei = ((ctx.min_net_profit_usd / ctx.eth_price_usd) * 1e18) as u128;
    let bribe_max_wei = profit_after_gas.saturating_sub(min_net_profit_wei);

    let (bribe_abs_wei, safety_capped) = if bribe_raw_wei > bribe_max_wei {
        (bribe_max_wei, true)
    } else {
        (bribe_raw_wei, false)
    };

    // --- Recompute actual percentage from final wei amount ---
    let actual_pct = if profit_after_gas > 0 {
        ((bribe_abs_wei as f64 / profit_after_gas as f64) * 100.0).round() as u8
    } else {
        0
    };

    let net_kept_wei = profit_after_gas.saturating_sub(bribe_abs_wei);
    let net_kept_usd = (net_kept_wei as f64 / 1e18) * ctx.eth_price_usd;

    let reason = format!(
        "strategy={} profit_usd={:.2} base={:.0}% gas_boost={:.0}% adaptive={:+.0}% cap={:.0}% raw={:.0}% -> final={}% net_kept=${:.2}{}",
        ctx.strategy, profit_usd, base_pct, gas_boost, adaptive, dynamic_cap, raw_pct,
        actual_pct, net_kept_usd,
        if safety_capped { " [SAFETY_CAP]" } else { "" }
    );

    BribeResult {
        bribe_pct: actual_pct,
        bribe_wei: bribe_abs_wei,
        net_kept_wei,
        net_kept_usd,
        safety_capped,
        reason,
    }
}

// ============================================================================
// ADAPTIVE ENGINE (stateful wrapper around the pure function)
// ============================================================================

/// One recorded bundle outcome for a strategy
struct BribeRecord {
    success: bool,
    timestamp: Instant,
}

/// DynamicBribeEngine â€” wraps `calculate_dynamic_bribe` with adaptive history.
///
/// Usage:
///   let engine = DynamicBribeEngine::new();
///   let result = engine.calculate(BribeContext { ... });
///   // after execution:
///   engine.record_outcome("Sandwich", true);
pub struct DynamicBribeEngine {
    /// Per-strategy rolling history, last 100 outcomes each
    history: RwLock<HashMap<String, VecDeque<BribeRecord>>>,
}

impl DynamicBribeEngine {
    pub fn new() -> Self {
        Self {
            history: RwLock::new(HashMap::new()),
        }
    }

    /// Main entry point: compute optimal bribe for an opportunity.
    pub fn calculate(&self, ctx: BribeContext) -> BribeResult {
        let offset = self.adaptive_offset_pct(&ctx.strategy);
        let result = calculate_dynamic_bribe(&ctx, offset);

        info!("[BRIBE] {} | {}", ctx.strategy, result.reason);

        result
    }

    /// Record whether a submitted bundle was included (success) or dropped (failure).
    /// Called after execution in executor/service.rs or main.rs.
    pub fn record_outcome(&self, strategy: &str, success: bool) {
        if let Ok(mut map) = self.history.write() {
            let records = map
                .entry(strategy.to_string())
                .or_insert_with(VecDeque::new);
            records.push_back(BribeRecord {
                success,
                timestamp: Instant::now(),
            });
            // Keep only last 100
            while records.len() > 100 {
                records.pop_front();
            }
        }
    }

    /// Compute adaptive offset based on recent win rate for this strategy.
    ///
    /// - Win rate > 80% (winning easily) â†’ -3% (we can save money)
    /// - Win rate 40â€“80% (healthy)       â†’  0% (no change needed)
    /// - Win rate 20â€“40% (struggling)    â†’ +3% (increase slightly)
    /// - Win rate < 20% (losing badly)   â†’ +5% (significant increase)
    fn adaptive_offset_pct(&self, strategy: &str) -> i8 {
        if let Ok(map) = self.history.read() {
            if let Some(records) = map.get(strategy) {
                // Only consider outcomes from the last 30 minutes
                let now = Instant::now();
                let recent: Vec<bool> = records
                    .iter()
                    .filter(|r| now.duration_since(r.timestamp) < Duration::from_secs(1800))
                    .map(|r| r.success)
                    .collect();

                if recent.len() < 5 {
                    // Not enough data yet â€” neutral
                    return 0;
                }

                let wins = recent.iter().filter(|&&s| s).count();
                let rate = wins as f64 / recent.len() as f64;

                let offset = if rate > 0.8 {
                    -3 // Winning too easily â€” reduce bribe to save money
                } else if rate > 0.4 {
                    0 // Healthy win rate â€” no adjustment
                } else if rate > 0.2 {
                    3 // Struggling â€” increase bribe
                } else {
                    5 // Very low win rate â€” significant boost
                };

                debug!(
                    "[BRIBE_ADAPT] strategy={} recent={} wins={} rate={:.0}% -> offset={:+}%",
                    strategy,
                    recent.len(),
                    wins,
                    rate * 100.0,
                    offset
                );

                return offset;
            }
        }
        0
    }

    // =========================================================================
    // BACKWARD COMPATIBILITY â€” old callers use this signature
    // =========================================================================

    /// Legacy interface for profit.rs integration.
    /// Converts old separate parameters into BribeContext and calls calculate().
    pub fn calculate_bribe(
        &self,
        profit_usd: f64,
        gas_gwei: u64,
        strategy: &str,
        _victim: Option<&VictimProfile>, // kept for compat, unused in new logic
        _time_since_block: Duration,     // kept for compat, unused in new logic
        _competition_level: u8,          // absorbed into gas_gwei tier instead
    ) -> BribeDecision {
        // Convert profit_usd back to approximate wei (we don't have exact wei here)
        // Use a synthetic gross_profit_wei for the tiered calculation
        let eth_price = 3500.0_f64; // fallback price â€” caller should use BribeContext directly
        let gross_profit_wei = ((profit_usd / eth_price) * 1e18) as u128;
        let gas_cost_wei = (gas_gwei as u128) * 1_000_000_000 * 200_000; // rough: 200k gas

        let ctx = BribeContext {
            gross_profit_wei,
            gas_cost_wei,
            eth_price_usd: eth_price,
            base_fee_gwei: gas_gwei,
            strategy: strategy.to_string(),
            min_net_profit_usd: 1.0,
        };

        let result = self.calculate(ctx);

        BribeDecision {
            bribe_percentage: result.bribe_pct,
            base_component: 0.0,
            time_pressure: 1.0,
            competition_factor: 1.0,
            profit_curve: 1.0,
            victim_adjustment: 1.0,
        }
    }

    /// Legacy quick bribe â€” now routes through calculate_dynamic_bribe.
    pub fn quick_bribe(&self, profit_usd: f64, strategy: &str) -> u8 {
        let eth_price = 3500.0_f64;
        let gross_profit_wei = ((profit_usd / eth_price) * 1e18) as u128;
        let ctx = BribeContext {
            gross_profit_wei,
            gas_cost_wei: 0,
            eth_price_usd: eth_price,
            base_fee_gwei: 20,
            strategy: strategy.to_string(),
            min_net_profit_usd: 1.0,
        };
        let result = calculate_dynamic_bribe(&ctx, self.adaptive_offset_pct(strategy));
        result.bribe_pct
    }

    /// Legacy record_outcome with extra params â€” simplified to record success/failure.
    pub fn record_outcome_legacy(
        &self,
        _bribe_pct: u8,
        _profit_usd: f64,
        strategy: &'static str,
        success: bool,
    ) {
        self.record_outcome(strategy, success);
    }
}

impl Default for DynamicBribeEngine {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// LEGACY STRUCT (kept for backward compat with profit.rs callers)
// ============================================================================

/// Legacy bribe decision struct â€” still returned by calculate_bribe() for compat.
#[derive(Debug, Clone)]
pub struct BribeDecision {
    pub bribe_percentage: u8,
    pub base_component: f64,
    pub time_pressure: f64,
    pub competition_factor: f64,
    pub profit_curve: f64,
    pub victim_adjustment: f64,
}

// ============================================================================
// UNIT TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(profit_usd: f64, gas_gwei: u64) -> BribeContext {
        BribeContext {
            gross_profit_wei: ((profit_usd / 3500.0) * 1e18) as u128,
            gas_cost_wei: 0,
            eth_price_usd: 3500.0,
            base_fee_gwei: gas_gwei,
            strategy: "CyclicArbitrage".into(),
            min_net_profit_usd: 1.0,
        }
    }

    #[test]
    fn test_tiered_base_pct() {
        let r1 = calculate_dynamic_bribe(&ctx(1.0, 10), 0);
        assert!(
            r1.bribe_pct <= 20,
            "tiny profit: expected â‰¤20%, got {}%",
            r1.bribe_pct
        );

        let r2 = calculate_dynamic_bribe(&ctx(5.0, 10), 0);
        assert!(
            r2.bribe_pct <= 35,
            "$5 profit: expected â‰¤35%, got {}%",
            r2.bribe_pct
        );

        let r3 = calculate_dynamic_bribe(&ctx(100.0, 10), 0);
        assert!(
            r3.bribe_pct >= 45 && r3.bribe_pct <= 60,
            "$100 profit: expected 45-60%, got {}%",
            r3.bribe_pct
        );
    }

    #[test]
    fn test_max_70_pct() {
        // Even with high gas and positive adaptive offset, must never exceed 70%
        let r = calculate_dynamic_bribe(&ctx(1000.0, 200), 5);
        assert!(
            r.bribe_pct <= 70,
            "must never exceed 70%, got {}%",
            r.bribe_pct
        );
    }

    #[test]
    fn test_safety_floor() {
        // With $1 min floor and tiny profit, bribe should be capped
        let mut c = ctx(1.5, 10);
        c.min_net_profit_usd = 1.0;
        let r = calculate_dynamic_bribe(&c, 0);
        assert!(
            r.net_kept_usd >= 0.9,
            "net kept should be near $1, got ${:.2}",
            r.net_kept_usd
        );
        // Safety may or may not trip depending on rounding, just check not negative
        assert!(r.net_kept_wei > 0);
    }

    #[test]
    fn test_gas_boost() {
        let r_low = calculate_dynamic_bribe(&ctx(50.0, 10), 0);
        let r_high = calculate_dynamic_bribe(&ctx(50.0, 200), 0);
        assert!(
            r_high.bribe_pct > r_low.bribe_pct,
            "high gas should produce higher bribe: {} vs {}",
            r_high.bribe_pct,
            r_low.bribe_pct
        );
    }

    #[test]
    fn test_adaptive_feedback() {
        let engine = DynamicBribeEngine::new();
        // Record 10 failures
        for _ in 0..10 {
            engine.record_outcome("Sandwich", false);
        }
        let r_after_losses = engine.calculate(ctx(50.0, 20));

        // Record 10 wins
        for _ in 0..10 {
            engine.record_outcome("Sandwich", true);
        }
        // Add 10 more wins to push rate > 80%
        for _ in 0..10 {
            engine.record_outcome("Sandwich", true);
        }
        let r_after_wins = engine.calculate(ctx(50.0, 20));

        assert!(
            r_after_losses.bribe_pct >= r_after_wins.bribe_pct,
            "losses should produce higher bribe than wins: {} vs {}",
            r_after_losses.bribe_pct,
            r_after_wins.bribe_pct
        );
    }

    #[test]
    fn test_zero_profit() {
        let r = calculate_dynamic_bribe(
            &BribeContext {
                gross_profit_wei: 0,
                gas_cost_wei: 0,
                eth_price_usd: 3500.0,
                base_fee_gwei: 20,
                strategy: "Backrun".into(),
                min_net_profit_usd: 1.0,
            },
            0,
        );
        assert_eq!(r.bribe_pct, 0);
        assert_eq!(r.bribe_wei, 0);
    }
}
