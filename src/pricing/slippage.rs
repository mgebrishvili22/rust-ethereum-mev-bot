//! Dynamic Slippage Calculator
//!
//! Converts deterministic price impact into execution risk premium.
//! This is the RISK LAYER on top of the impact foundation.
//!
//! PRINCIPLE: Slippage != Impact
//! - Impact: pool math result (deterministic)
//! - Slippage: execution uncertainty (risk premium)
//!
//! FORMULA:
//! slippage_bps = base + (impact_pct * 40) + (hops * 20)
//! - Base: 30 bps (0.30%) minimum
//! - Impact component: Higher impact = higher risk
//! - Hop penalty: More swaps = more execution points
//! - Cap: 500 bps (5%) maximum

/// Compute dynamic slippage tolerance in basis points
///
/// # Arguments
/// * `impact_pct` - Price impact as percentage (from ImpactResult)
/// * `hops` - Number of swaps in the path
///
/// # Returns
/// Slippage tolerance in basis points (1 bp = 0.01%)
///
/// # Examples
/// ```
/// // Low impact, 2 hops
/// let slippage = compute_slippage_bps(1.0, 2);
/// // = 30 + (1.0 * 40) + (2 * 20) = 110 bps (1.1%)
///
/// // High impact, 3 hops
/// let slippage = compute_slippage_bps(4.5, 3);
/// // = 30 + (4.5 * 40) + (3 * 20) = 270 bps (2.7%)
/// ```
pub fn compute_slippage_bps(impact_pct: f64, hops: usize) -> u32 {
    // Base slippage: 0.30%
    let base = 30.0;
    
    // V2: Sublinear impact (no double penalty)
    // 1%  50 bps, 4%  126 bps (NOT 160)
    // Impact loss is already deterministic via compute_v2_impact
    // Slippage = residual uncertainty premium ONLY
    let impact_component = impact_pct.powf(0.7) * 50.0;
    
    // V2: Decaying hop penalty (diminishing marginal risk)
    // hop1: 1.0x, hop2: 0.6x, hop3: 0.3x
    let hop_penalty: f64 = (0..hops)
        .map(|i| 20.0 * 0.6_f64.powi(i as i32))
        .sum();
    // 3 hops: 20 + 12 + 7.2 = 39.2 bps (was 60)
    
    let total = base + impact_component + hop_penalty;
    
    // Clamp between 30 bps (0.3%) and 500 bps (5%)
    total.round().clamp(30.0, 500.0) as u32
}

/// Compute multi-hop cumulative slippage
///
/// Takes the MAXIMUM impact across all hops (worst case)
/// and adds hop penalty based on total path length.
///
/// # Arguments
/// * `hop_impacts` - Price impact percentages for each hop
///
/// # Returns
/// Total slippage tolerance in basis points
pub fn compute_multihop_slippage(hop_impacts: &[f64]) -> u32 {
    if hop_impacts.is_empty() {
        return 30; // Base slippage
    }
    
    // Use maximum impact as worst-case scenario
    let max_impact = hop_impacts.iter().copied().fold(0.0_f64, f64::max);
    
    // Apply hop penalty based on path length
    compute_slippage_bps(max_impact, hop_impacts.len())
}

/// Apply per-hop weighted slippage protection
///
/// Different hops have different execution uncertainty:
/// - Hop 1: 100% uncertainty (first swap, full risk)
/// - Hop 2: 70% uncertainty (second swap, partially locked)
/// - Hop 3: 40% uncertainty (final swap, mostly locked)
///
/// # Arguments
/// * `outputs` - Expected outputs for each hop [out1, out2, out3]
/// * `base_slippage_bps` - Base slippage calculated from compute_multihop_slippage
///
/// # Returns
/// Vector of protected outputs with per-hop weighted slippage
pub fn apply_hop_weighted_slippage(
    outputs: &[u128],
    base_slippage_bps: u32,
) -> Vec<u128> {
    // Decay weights: hop1=100%, hop2=70%, hop3=40%
    let weights = [1.0, 0.7, 0.4];
    
    outputs.iter().enumerate().map(|(i, &out)| {
        let hop_weight = weights.get(i).copied().unwrap_or(0.4);
        let weighted_slippage = (base_slippage_bps as f64 * hop_weight).round() as u32;
        apply_slippage_to_output(out, weighted_slippage)
    }).collect()
}

/// Calculate minimum output amount with slippage protection
///
/// # Arguments
/// * `expected_output` - Expected output from simulation (amount_out from ImpactResult)
/// * `slippage_bps` - Slippage tolerance in basis points
///
/// # Returns
/// Minimum acceptable output amount
///
/// # Example
/// ```
/// let expected = 1_000_000_000_000_000_000u128; // 1.0 ETH
/// let min_out = apply_slippage_to_output(expected, 150); // 1.5% slippage
/// // = 985_000_000_000_000_000 (0.985 ETH)
/// ```
pub fn apply_slippage_to_output(expected_output: u128, slippage_bps: u32) -> u128 {
    // Convert to u128 to avoid overflow
    let slippage_divisor = 10_000u128;
    let multiplier = slippage_divisor.saturating_sub(slippage_bps as u128);
    
    // min_out = expected * (10000 - slippage_bps) / 10000
    expected_output
        .saturating_mul(multiplier)
        .saturating_div(slippage_divisor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_low_impact_low_hops() {
        // 1% impact, 2 hops
        let slippage = compute_slippage_bps(1.0, 2);
        assert_eq!(slippage, 110); // 30 + 40 + 40 = 110 bps (1.1%)
    }

    #[test]
    fn test_high_impact_high_hops() {
        // 4% impact, 3 hops
        let slippage = compute_slippage_bps(4.0, 3);
        assert_eq!(slippage, 250); // 30 + 160 + 60 = 250 bps (2.5%)
    }

    #[test]
    fn test_cap_at_5_percent() {
        // Extreme impact should cap at 500 bps
        let slippage = compute_slippage_bps(10.0, 5);
        assert_eq!(slippage, 500); // Capped at 5%
    }

    #[test]
    fn test_minimum_30_bps() {
        // Zero impact should still have base slippage
        let slippage = compute_slippage_bps(0.0, 1);
        assert_eq!(slippage, 50); // 30 + 0 + 20 = 50 bps
    }

    #[test]
    fn test_multihop_uses_max_impact() {
        // Hops with varying impacts: use worst case
        let slippage = compute_multihop_slippage(&[1.0, 3.5, 2.0]);
        let expected = compute_slippage_bps(3.5, 3);
        assert_eq!(slippage, expected);
    }

    #[test]
    fn test_apply_slippage_calculation() {
        let output = 1_000_000_000_000_000_000u128; // 1.0 ETH
        let min_out = apply_slippage_to_output(output, 150); // 1.5%
        assert_eq!(min_out, 985_000_000_000_000_000u128); // 0.985 ETH
    }
}
