//! # Bundle Competition Simulator
//!
//! Estimates win probability against competing searcher bundles and
//! dynamically adjusts the builder tip to maximize expected profit
//! while maintaining a competitive inclusion rate.
//!
//! Integrates as a final adjustment layer on top of the adaptive bribe
//! engine (v49): the base bribe_pct from profit-tier + strategy + miss
//! escalation + gas pressure flows in, and a competition-adjusted
//! bribe_pct flows out.

use tracing::info;

use crate::types::StrategyType;

/// Inputs for competition simulation.
pub struct CompetitionContext {
    /// Base fee in gwei (from GasEstimate)
    pub base_fee_gwei: f64,
    /// Milliseconds elapsed since the current block arrived
    pub slot_elapsed_ms: u64,
    /// Net profit in USD (after gas)
    pub net_profit_usd: f64,
    /// Strategy type of this opportunity
    pub strategy: StrategyType,
    /// Bribe percentage from the adaptive engine (before competition adjustment)
    pub adaptive_bribe_pct: u128,
    /// Number of consecutive misses (already used by adaptive engine, but
    /// also signals how competitive the current market is)
    pub consecutive_misses: u64,
}

/// Result of competition simulation.
pub struct CompetitionResult {
    /// Final adjusted bribe percentage (clamped to [30, 95])
    pub final_bribe_pct: u128,
    /// Estimated win probability (0.0–1.0)
    pub win_probability: f64,
    /// Competition level classification
    pub level: CompetitionLevel,
    /// Competition adjustment applied (signed, in percentage points)
    pub adjustment: i64,
}

#[derive(Debug, Clone, Copy)]
pub enum CompetitionLevel {
    Low,
    Medium,
    High,
    Extreme,
}

impl std::fmt::Display for CompetitionLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompetitionLevel::Low => write!(f, "LOW"),
            CompetitionLevel::Medium => write!(f, "MED"),
            CompetitionLevel::High => write!(f, "HIGH"),
            CompetitionLevel::Extreme => write!(f, "EXTREME"),
        }
    }
}

/// Simulate bundle competition and return an adjusted bribe percentage.
///
/// This is a pure function — no state, no I/O. It estimates how many
/// competing searchers are likely targeting the same opportunity and
/// adjusts the tip accordingly.
pub fn simulate_competition(ctx: &CompetitionContext) -> CompetitionResult {
    // --- Factor 1: Profit visibility ---
    // Large profits on common pools are visible to many searchers.
    // Tiny profits are only found by specialized bots → less competition.
    let profit_competition = profit_visibility_score(ctx.net_profit_usd);

    // --- Factor 2: Strategy competition density ---
    // Backruns/Sandwiches are the most contested MEV types.
    // Niche strategies (JIT, LongTail, Governance) face fewer competitors.
    let strategy_competition = strategy_density(ctx.strategy);

    // --- Factor 3: Slot timing pressure ---
    // Early in slot (0-2s): builders still assembling, lower urgency.
    // Mid slot (2-6s): peak competition window.
    // Late slot (8-11s): deadline pressure, must bid aggressively.
    let timing_pressure = slot_timing_factor(ctx.slot_elapsed_ms);

    // --- Factor 4: Gas environment ---
    // High gas = fewer searchers profitable = less competition.
    // Low gas = many searchers viable = more competition.
    let gas_competition = gas_environment_factor(ctx.base_fee_gwei);

    // --- Factor 5: Consecutive misses ---
    // Sustained misses imply tighter competition and justify more aggressive bidding.
    let miss_pressure = if ctx.consecutive_misses >= 8 {
        0.95
    } else if ctx.consecutive_misses >= 5 {
        0.80
    } else if ctx.consecutive_misses >= 3 {
        0.60
    } else if ctx.consecutive_misses >= 1 {
        0.35
    } else {
        0.10
    };

    // --- Composite competition score [0.0 - 1.0] ---
    // Weighted combination: profit visibility is the strongest signal,
    // strategy density next, then timing and gas.
    let raw_score = profit_competition * 0.31
        + strategy_competition * 0.27
        + timing_pressure * 0.17
        + gas_competition * 0.13
        + miss_pressure * 0.12;
    let competition_score = raw_score.clamp(0.0, 1.0);

    // --- Classify competition level ---
    let level = if competition_score < 0.30 {
        CompetitionLevel::Low
    } else if competition_score < 0.55 {
        CompetitionLevel::Medium
    } else if competition_score < 0.80 {
        CompetitionLevel::High
    } else {
        CompetitionLevel::Extreme
    };

    // --- Bribe adjustment ---
    // Low competition → reduce bribe (keep more profit)
    // High competition → increase bribe (improve inclusion odds)
    let adjustment: i64 = match level {
        CompetitionLevel::Low => -5,     // Can afford to bid less
        CompetitionLevel::Medium => 0,   // Adaptive engine already tuned for this
        CompetitionLevel::High => 5,     // Need to outbid more searchers
        CompetitionLevel::Extreme => 10, // Maximum competition — bid very aggressively
    };

    // Apply adjustment on top of adaptive engine's bribe_pct
    let adjusted = (ctx.adaptive_bribe_pct as i64 + adjustment).clamp(30, 95) as u128;

    // --- Win probability estimate ---
    // Models the chance our bundle gets included given our tip level.
    // Higher bribe_pct at lower competition = higher win probability.
    let tip_ratio = adjusted as f64 / 95.0; // How close to ceiling
    let win_probability = estimate_win_probability(tip_ratio, competition_score);

    let result = CompetitionResult {
        final_bribe_pct: adjusted,
        win_probability,
        level,
        adjustment,
    };

    info!(
        "[COMPETE] score={:.2} level={} adj={:+}% | profit_vis={:.2} strat_dens={:.2} timing={:.2} gas_env={:.2} miss={:.2} misses={} | bribe {}%->{}% win_prob={:.0}%",
        competition_score,
        result.level,
        adjustment,
        profit_competition,
        strategy_competition,
        timing_pressure,
        gas_competition,
        miss_pressure,
        ctx.consecutive_misses,
        ctx.adaptive_bribe_pct,
        adjusted,
        win_probability * 100.0,
    );

    result
}

/// Profit visibility: how likely other searchers also found this opportunity.
///
/// Returns 0.0 (invisible) to 1.0 (every searcher sees it).
fn profit_visibility_score(net_profit_usd: f64) -> f64 {
    if net_profit_usd > 100.0 {
        0.95 // Huge arb: every serious searcher finds it
    } else if net_profit_usd > 50.0 {
        0.85
    } else if net_profit_usd > 20.0 {
        0.70 // Large: most top-tier searchers
    } else if net_profit_usd > 10.0 {
        0.55 // Medium: mid-tier searchers
    } else if net_profit_usd > 5.0 {
        0.40 // Small: fewer competitors
    } else if net_profit_usd > 2.0 {
        0.25 // Tiny: only specialized bots
    } else {
        0.10 // Dust: almost no competition
    }
}

/// Strategy competition density: how many searchers target this strategy type.
///
/// Returns 0.0 (unique) to 1.0 (most contested MEV type).
fn strategy_density(strategy: StrategyType) -> f64 {
    match strategy {
        // Most contested: every searcher runs these
        StrategyType::Sandwich => 0.90,
        StrategyType::Backrun => 0.85,
        StrategyType::AtomicArb => 0.80,

        // High competition: common strategies
        StrategyType::CyclicArbitrage => 0.70,
        StrategyType::CrossDexArb => 0.65,
        StrategyType::FlashLoanArb => 0.60,

        // Medium competition
        StrategyType::Liquidation => 0.50,
        StrategyType::PegArbitrage => 0.45,
        StrategyType::SplitRoute => 0.40,
        StrategyType::OrderFlow => 0.40,
        StrategyType::JitLiquidity => 0.35,
        StrategyType::GhoArbitrage => 0.30,

        // Low competition: niche strategies
        StrategyType::PoolSkimming => 0.25,
        StrategyType::StatisticalArb => 0.20,
        StrategyType::LongTailArb => 0.15,
        StrategyType::MultiBlockMev => 0.10,
        StrategyType::NftArbitrage => 0.10,
        StrategyType::GovernanceArb => 0.05,
    }
}

/// Slot timing pressure: urgency based on position within 12s slot.
///
/// Returns 0.0 (no pressure) to 1.0 (extreme deadline pressure).
fn slot_timing_factor(slot_elapsed_ms: u64) -> f64 {
    let elapsed_s = slot_elapsed_ms as f64 / 1000.0;
    if elapsed_s < 2.0 {
        0.10 // Very early: builders still receiving txs
    } else if elapsed_s < 4.0 {
        0.30 // Early-mid: bundles starting to flow in
    } else if elapsed_s < 6.0 {
        0.50 // Mid-slot: peak competition window
    } else if elapsed_s < 8.0 {
        0.65 // Late-mid: most bundles submitted
    } else if elapsed_s < 10.0 {
        0.80 // Late: deadline approaching
    } else {
        0.95 // Very late: emergency bidding
    }
}

/// Gas environment factor: competition level implied by current gas prices.
///
/// Returns 0.0 (few searchers profitable) to 1.0 (everyone profitable).
fn gas_environment_factor(base_fee_gwei: f64) -> f64 {
    if base_fee_gwei > 100.0 {
        0.15 // Very high gas: few searchers remain profitable
    } else if base_fee_gwei > 50.0 {
        0.30 // High gas: thins the competition
    } else if base_fee_gwei > 20.0 {
        0.50 // Medium gas: normal competition level
    } else if base_fee_gwei > 5.0 {
        0.70 // Low gas: many searchers profitable
    } else {
        0.85 // Very low gas: maximum field of competitors
    }
}

/// Estimate win probability given our tip ratio and competition score.
///
/// Tip ratio = our_bribe / max_bribe (0.0–1.0).
/// Competition score = how many searchers are competing (0.0–1.0).
///
/// Returns probability [0.0, 1.0].
fn estimate_win_probability(tip_ratio: f64, competition_score: f64) -> f64 {
    // Base win rate from tip level (sigmoid-like curve)
    // At tip_ratio=1.0 (95% bribe), base win ≈ 0.70
    // At tip_ratio=0.5 (47% bribe), base win ≈ 0.25
    let base_win = 1.0 / (1.0 + (-8.0 * (tip_ratio - 0.55)).exp());

    // Competition penalty: high competition reduces win probability
    // At competition=0: no penalty (solo searcher)
    // At competition=1.0: ~45% penalty
    let competition_penalty = 1.0 - (competition_score * 0.45);

    (base_win * competition_penalty).clamp(0.05, 0.95)
}

