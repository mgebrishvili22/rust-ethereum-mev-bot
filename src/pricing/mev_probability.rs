//! MEV Success Probability Model
//!
//! Converts net profit into expected profit by modeling execution success rate.
//!
//! REALITY CHECK:
//! MEV bot does NOT win because net_profit > 0
//! It wins because: expected_profit = net_profit  success_probability
//!
//! Success killers:
//! - Backrun collision (multiple bots targeting same opportunity)
//! - Sandwich displacement (frontrunner blocks your entry)
//! - Builder reordering (block position uncertainty)
//! - Gas auction loss (can't afford competitive bid)
//! - Route complexity (more hops = more failure points)

use alloy::primitives::U256;
use super::mev_learning::LearnedParameters;

/// MEV execution success probability factors
#[derive(Debug, Clone)]
pub struct MevProbability {
    /// Base success rate (~60% for clean opportunities)
    pub base_success_rate: f64,
    /// Impact penalty (high impact = more competition)
    pub impact_penalty: f64,
    /// Gas competitiveness (bid vs market)
    pub gas_factor: f64,
    /// Hop complexity penalty (more hops = failure points)
    pub hop_penalty: f64,
    /// Mempool visibility risk (public vs private)
    pub visibility_risk: f64,
    /// Final combined probability
    pub success_probability: f64,
}

/// Compute MEV execution success probability
///
/// # Arguments
/// * `max_impact_pct` - Maximum price impact across all hops
/// * `hops` - Number of swaps in the route
/// * `gas_price_gwei` - Current gas price in Gwei
/// * `route_popularity` - Estimated competition level (0.0-1.0)
///
/// # Returns
/// Success probability (0.0-1.0)
///
/// # Formula
/// ```text
/// base = 0.60  (60% baseline for clean arb)
/// 
/// impact_penalty = 1.0 - (impact / 10.0)
///    1% impact: 0.90x
///    5% impact: 0.50x (near reject threshold)
/// 
/// hop_penalty = 0.95^hops
///    2 hops: 0.90x
///    3 hops: 0.86x
/// 
/// gas_factor = if gas > 50 gwei { 0.70 } else { 0.95 }
///    High gas = more competition
/// 
/// visibility_risk = 0.85  (15% mempool risk)
/// 
/// success_prob = base  impact_penalty  hop_penalty  gas_factor  visibility_risk
/// ```
pub fn compute_mev_success_probability(
    max_impact_pct: f64,
    hops: usize,
    gas_price_gwei: u64,
    route_popularity: f64,
) -> MevProbability {
    compute_mev_success_probability_with_params(max_impact_pct, hops, gas_price_gwei, route_popularity, None)
}

/// Compute MEV success probability with learned parameters
pub fn compute_mev_success_probability_with_params(
    max_impact_pct: f64,
    hops: usize,
    gas_price_gwei: u64,
    route_popularity: f64,
    learned_params: Option<&LearnedParameters>,
) -> MevProbability {
    // Use learned parameters or defaults
    let base_success_rate = learned_params.map(|p| p.base_success).unwrap_or(0.75); // Competitive bot with Flashbots
    let impact_exp = learned_params.map(|p| p.impact_penalty_exponent).unwrap_or(0.07); // Less aggressive impact penalty
    let hop_decay = learned_params.map(|p| p.hop_decay_rate).unwrap_or(0.97); // Each hop only 3% failure risk
    
    // Impact penalty: High impact attracts competition
    // Uses learned exponent for penalty curve
    let impact_penalty = (1.0 - (max_impact_pct * impact_exp)).max(0.3);
    
    // Hop complexity: Each hop adds failure risk (learned decay rate)
    let hop_penalty = hop_decay.powi(hops as i32);
    
    // Gas competitiveness: High gas = gas war = lower success
    let gas_factor = if gas_price_gwei > 80 {
        0.70 // Gas war territory
    } else if gas_price_gwei > 50 {
        0.85 // Competitive
    } else {
        0.95 // Normal conditions
    };
    
    // Mempool visibility risk: Public mempool = 15% sandwich/frontrun risk
    // (Future: this should be 0.98 for private submission)
    let visibility_risk = 0.95; // Private Flashbots submission
    
    // Route popularity penalty: Shared pools = more competition
    let popularity_penalty = (1.0 - route_popularity * 0.15).max(0.7); // Reduced for unique routes
    
    // Combined probability
    let success_probability = base_success_rate
        * impact_penalty
        * hop_penalty
        * gas_factor
        * visibility_risk
        * popularity_penalty;
    
    MevProbability {
        base_success_rate,
        impact_penalty,
        gas_factor,
        hop_penalty,
        visibility_risk,
        success_probability: success_probability.clamp(0.05f64, 0.95f64),
    }
}

/// Calculate expected profit (profit  success probability)
///
/// # Arguments
/// * `net_profit` - Net profit after all costs
/// * `success_prob` - Execution success probability
///
/// # Returns
/// Expected profit (U256)
pub fn calculate_expected_profit(net_profit: U256, success_prob: f64) -> U256 {
    let profit_f64 = net_profit.to::<u128>() as f64;
    let expected = profit_f64 * success_prob;
    U256::from(expected.max(0.0) as u128)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_low_risk_opportunity() {
        // Clean opportunity: low impact, 2 hops, normal gas
        let prob = compute_mev_success_probability(1.0, 2, 25, 0.1);
        
        assert!(prob.success_probability > 0.40, "Low risk should have >40% success");
        assert!(prob.success_probability < 0.60, "Should account for realistic MEV competition");
    }

    #[test]
    fn test_high_risk_opportunity() {
        // Risky: high impact, 3 hops, gas war
        let prob = compute_mev_success_probability(4.5, 3, 80, 0.8);
        
        assert!(prob.success_probability < 0.30, "High risk should have <30% success");
    }

    #[test]
    fn test_expected_profit_calculation() {
        let net_profit = U256::from(1_000_000_000_000_000_000u128); // 1.0 ETH
        let expected = calculate_expected_profit(net_profit, 0.50);
        
        let expected_eth = expected.to::<u128>() as f64 / 1e18;
        assert!((expected_eth - 0.5).abs() < 0.01, "Expected profit should be ~0.5 ETH");
    }
}

/// Calculate JIT MEV probability
///
/// JIT-specific factors:
/// - Liquidity size vs swap amount (larger position = more exposure)
/// - Gas cost competitiveness (JIT has higher gas overhead)
/// - Mempool timing risk (need to mint before victim swap)
pub fn compute_jit_mev_probability(
    swap_amount: u128,
    liquidity_amount: u128,
    _gas_limit: u64,
    gas_price_wei: u128,
) -> f64 {
    let base_rate = 0.65;
    let liq_ratio = liquidity_amount as f64 / swap_amount as f64;
    let sizing_factor = if liq_ratio < 1.0 { 0.70 } else if liq_ratio > 5.0 { 0.60 } else { 0.95 };
    let gas_price_gwei = gas_price_wei / 1_000_000_000;
    let gas_factor = if gas_price_gwei > 100 { 0.50 } else if gas_price_gwei > 50 { 0.70 } else { 0.90 };
    let timing_risk = 0.85; // Private submission timing advantage
    let probability: f64 = base_rate * sizing_factor * gas_factor * timing_risk;
    probability.clamp(0.05f64, 0.90f64)
}
