//! A2 Ã¢â‚¬â€ Backrun Sizing Engine
//!
//! Two-phase optimal size search:
//! 1. Coarse grid: test 6 sizes (0.25% to 8% of victim amount)
//! 2. Local ternary search: refine between best two neighbors
//!
//! Total: ~10 simulations per opportunity.
//! Single-hop: cross-pool same-pair arb (reverse on P' -> forward on Q).

use alloy::primitives::{Address, U256};
use crate::pricing::simulator::{simulate_swap, simulate_swap_on_state};
use crate::state::pool::{Pool, PoolVariant};
use crate::state::State;
use super::impact::VictimImpact;
use crate::executor::flashloan_router::{WETH, USDC, USDT, DAI};
use tracing::{debug, info};
use crate::pricing::victim_classifier::VictimProfile;

/// Result of sizing optimization
#[derive(Debug, Clone)]
pub struct SizingResult {
    pub optimal_amount: U256,
    pub profit_usd: f64,
    pub simulations_run: usize,
    pub matching_pool: Address,
}

/// Initial grid search to find a promising neighborhood
const GRID_RATIOS: [f64; 16] = [
    0.01, 0.02, 0.05, 0.08, 0.12, 0.18, 0.25, 0.32, 
    0.40, 0.50, 0.60, 0.70, 0.80, 0.90, 1.05, 1.25
];

/// V37 FINAL TIER: High-precision optimal sizing using iterative search.
/// Once we find the best grid point, we refine using a narrow window search.
pub fn find_optimal_size_high_precision(
    base_amount: U256,
    profit_func: impl Fn(U256) -> f64,
) -> U256 {
    let mut best_ratio = GRID_RATIOS[0];
    let mut max_profit = -f64::INFINITY;

    // 1. Grid search (Coarse)
    for &ratio in &GRID_RATIOS {
        let amt = U256::from((base_amount.to::<u128>() as f64 * ratio) as u128);
        let profit = profit_func(amt);
        if profit > max_profit {
            max_profit = profit;
            best_ratio = ratio;
        }
    }

    // 2. Binary refinement around best ratio (Fine)
    // We spend 4 extra simulations to nail the 0.1% precision point.
    let mut left = (best_ratio * 0.8).max(0.001);
    let mut right = best_ratio * 1.2;
    
    for _ in 0..4 {
        let mid1 = left + (right - left) / 3.0;
        let mid2 = right - (right - left) / 3.0;
        
        let p1 = profit_func(U256::from((base_amount.to::<u128>() as f64 * mid1) as u128));
        let p2 = profit_func(U256::from((base_amount.to::<u128>() as f64 * mid2) as u128));
        
        if p1 < p2 {
            left = mid1;
        } else {
            right = mid2;
        }
    }

    U256::from((base_amount.to::<u128>() as f64 * (left + right) / 2.0) as u128)
}

/// Find optimal backrun size using grid + ternary search
pub fn find_optimal_backrun_size(
    victim: &VictimImpact,
    eth_price: f64,
    state: &State,
    min_profit_usd: f64,
    victim_profile: Option<&VictimProfile>,
) -> Option<SizingResult> {
    let matching_pools = find_matching_pools(
        victim.token_in,
        victim.token_out,
        victim.pool_address,
        state,
    );

    if matching_pools.is_empty() {
        info!("SIZING_DIAG: pool={:.8} in={:.8} out={:.8} matching_pools=0",
            victim.pool_address, victim.token_in, victim.token_out);
        return None;
    }

    debug!("SIZING_DIAG: pool={:.8} in={:.8} out={:.8} matching_pools={}",
        victim.pool_address, victim.token_in, victim.token_out, matching_pools.len());

    // Dynamic sizing based on victim classification
    let sizing_multiplier = victim_profile
        .map(|vp| {
            let m = vp.jit_sizing_multiplier();
            debug!("VICTIM_SIZING: class={:?} multiplier={:.2}", vp.class, m);
            m
        })
        .unwrap_or(1.0);

    let mut best_result: Option<SizingResult> = None;
    let mut total_sims = 0usize;

    for matching_pool in &matching_pools {
        if let Some(result) = size_against_pool(victim, matching_pool, eth_price, &mut total_sims, sizing_multiplier) {
            if result.profit_usd > 0.0 {  // Keep any profitable result, final gas check handles threshold
                if best_result.as_ref().map_or(true, |b| result.profit_usd > b.profit_usd) {
                    best_result = Some(result);
                }
            }
        }
    }

    // Log sizing detail when matching pools exist (regardless of profit)
    if !matching_pools.is_empty() {
        let best_profit = best_result.as_ref().map_or(0.0, |r| r.profit_usd);
        let pool_type_str = match &victim.pool.variant {
        PoolVariant::UniswapV2(_) => "V2",
        PoolVariant::UniswapV3(_) => "V3",
        PoolVariant::UniswapV4(_) => "V4",
        PoolVariant::Curve(_) => "Curve",
        PoolVariant::BalancerV2(_) => "Bal",
        _ => "Other",
    };
    info!("SIZING_DETAIL: type={} pool={:.8} matching={} best_profit_usd={:.4} min_required={:.2} total_sims={}",
            pool_type_str, victim.pool_address, matching_pools.len(), best_profit, min_profit_usd, total_sims);
    }

    if let Some(ref mut r) = best_result {
        r.simulations_run = total_sims;
    }
    best_result
}

/// Size optimization against a single matching pool
fn size_against_pool(
    victim: &VictimImpact,
    matching_pool: &Pool,
    eth_price: f64,
    sim_count: &mut usize,
    sizing_multiplier: f64,
) -> Option<SizingResult> {
    let raw_victim: u128 = victim.amount_out.try_into().unwrap_or(0);
    if raw_victim == 0 { return None; }
    // Apply victim-class sizing multiplier (Whale=2.5x, Retail=0.8x)
    let victim_u128 = ((raw_victim as f64) * sizing_multiplier.clamp(0.3, 3.0)) as u128;

    // Dynamic breakeven check: skip if victim impact below fee-based breakeven
    let breakeven = breakeven_impact_pct(&victim.pool, matching_pool);
    if victim.impact_pct < breakeven {
        info!("BREAKEVEN_SKIP: victim_impact={:.3}% < breakeven={:.3}% match_fee={} pool={:.8}",
            victim.impact_pct, breakeven, get_pool_fee_normalized(matching_pool), matching_pool.address);
        return None;
    }

    // Phase 1: Coarse grid
    let mut grid_results: Vec<(f64, f64, U256)> = Vec::new();

    for &ratio in &GRID_RATIOS {
        let our_amount = U256::from((victim_u128 as f64 * ratio) as u128);
        if our_amount.is_zero() { continue; }

        let profit = simulate_backrun_profit(victim, matching_pool, our_amount, eth_price);
        *sim_count += 2;

        grid_results.push((ratio, profit, our_amount));
    }

    if grid_results.is_empty() { return None; }

    // Find best grid point
    let best_idx = grid_results.iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(i, _)| i)?;

    let best_grid_profit = grid_results[best_idx].1;
    if best_grid_profit <= 0.0 { return None; }

    // Phase 2: Ternary search between neighbors
    let low_ratio = if best_idx > 0 {
        grid_results[best_idx - 1].0
    } else {
        grid_results[best_idx].0 * 0.5
    };
    let high_ratio = if best_idx < grid_results.len() - 1 {
        grid_results[best_idx + 1].0
    } else {
        grid_results[best_idx].0 * 1.5
    };

    let mut lo = low_ratio;
    let mut hi = high_ratio;
    let mut best_profit = best_grid_profit;
    let mut best_amount = grid_results[best_idx].2;

    for _ in 0..4 {
        let m1 = lo + (hi - lo) / 3.0;
        let m2 = hi - (hi - lo) / 3.0;

        let amount_m1 = U256::from((victim_u128 as f64 * m1) as u128);
        let amount_m2 = U256::from((victim_u128 as f64 * m2) as u128);

        if amount_m1.is_zero() || amount_m2.is_zero() { break; }

        let profit_m1 = simulate_backrun_profit(victim, matching_pool, amount_m1, eth_price);
        let profit_m2 = simulate_backrun_profit(victim, matching_pool, amount_m2, eth_price);
        *sim_count += 4;

        if profit_m1 > profit_m2 {
            hi = m2;
            if profit_m1 > best_profit {
                best_profit = profit_m1;
                best_amount = amount_m1;
            }
        } else {
            lo = m1;
            if profit_m2 > best_profit {
                best_profit = profit_m2;
                best_amount = amount_m2;
            }
        }
    }

    if best_profit <= 0.0 { return None; }

    // ANTI-SANDWICH: 70% of optimal to reduce sandwich incentive
    let safe_amount = best_amount * U256::from(7u64) / U256::from(10u64);
    Some(SizingResult {
        optimal_amount: safe_amount,
        profit_usd: best_profit * 0.95, // conservative: profit at 70% is ~95% of peak
        simulations_run: 0,
        matching_pool: matching_pool.address,
    })
}

/// Simulate backrun profit for a given trade size
///
/// Victim did: token_in -> token_out on P (token_out expensive on P)
/// We do:
///   Step 1: token_out -> token_in on P' (reverse on displaced pool)
///   Step 2: token_in -> token_out on Q (forward on untouched pool)
/// Profit = step2_out - our_input (in token_out terms)
fn simulate_backrun_profit(
    victim: &VictimImpact,
    matching_pool: &Pool,
    our_amount: U256,
    eth_price: f64,
) -> f64 {
    let our_u128: u128 = our_amount.try_into().unwrap_or(0);
    if our_u128 == 0 { return -1.0; }

    // Step 1: Reverse on post-victim pool P'
    let reverse_direction = !victim.zero_for_one;

    let step1 = match simulate_swap_on_state(
        &victim.post_swap,
        our_amount,
        reverse_direction,
    ) {
        Some(r) => r,
        None => {
            debug!("SIM_FAIL: step1_none pool={:.8} our_amt={} z4o={} rev={}",
                victim.pool_address, our_amount, victim.zero_for_one, reverse_direction);
            return -1.0;
        },
    };
    let got_token_in = step1.amount_out;

    // Sanity: if step1 output is tiny (<100 wei), V3 sim is broken (tick-crossing)
    let step1_u128: u128 = got_token_in.try_into().unwrap_or(0);
    if step1_u128 < 100 {
        debug!("SIM_FAIL: step1_tiny pool={:.8} in={} step1_out={}",
            victim.pool_address, our_u128, step1_u128);
        return -1.0;
    }

    // Step 2: Forward on matching pool Q
    let step2 = match simulate_swap(matching_pool, got_token_in, victim.token_in) {
        Some(r) => r,
        None => {
            debug!("SIM_FAIL: step2_none pool={:.8} match={:.8} got_in={} token_in={:.8}",
                victim.pool_address, matching_pool.address, got_token_in, victim.token_in);
            return -1.0;
        },
    };
    let got_token_out_back = step2.amount_out;

    // Profit = token_out received - token_out we started with
    let our_output: u128 = got_token_out_back.try_into().unwrap_or(0);
    if our_output <= our_u128 {
        debug!("SIM_FAIL: no_edge pool={:.8} match={:.8} in={} step1_out={} step2_out={} (loss={})",
            victim.pool_address, matching_pool.address, our_u128, step1_u128,
            our_output, our_u128.saturating_sub(our_output));
        return -1.0;
    }

    let profit_raw = our_output - our_u128;

    // Sanity: profit > 50% of input is unrealistic (simulation overflow on low-liq pool)
    if profit_raw > our_u128 / 2 {
        debug!("SIM_FAIL: phantom_profit pool={:.8} match={:.8} in={} out={} profit={} ({}%)",
            victim.pool_address, matching_pool.address, our_u128, our_output,
            profit_raw, profit_raw * 100 / our_u128.max(1));
        return -1.0;
    }

    // Convert profit to USD
    let token_out = victim.token_out;
    if token_out == WETH {
        let usd = (profit_raw as f64 / 1e18) * eth_price;
        if usd > 10_000.0 || usd < 0.0 {
            debug!("SIM_FAIL: usd_cap pool={:.8} match={:.8} usd={:.2}",
                victim.pool_address, matching_pool.address, usd);
            return -1.0;
        }
        usd
    } else if token_out == USDC || token_out == USDT {
        let usd = profit_raw as f64 / 1e6;
        if usd > 10_000.0 || usd < 0.0 { return -1.0; }
        usd
    } else if token_out == DAI {
        let usd = profit_raw as f64 / 1e18;
        if usd > 10_000.0 || usd < 0.0 { return -1.0; }
        usd
    } else {
        if our_u128 == 0 { return -1.0; }
        let profit_ratio = profit_raw as f64 / our_u128 as f64;
        if profit_ratio > 1.0 { return -1.0; } // overflow guard
        let usd = profit_ratio * victim.trade_usd * 0.5;
        if usd > 10_000.0 || usd < 0.0 { return -1.0; }
        usd
    }
}

/// Find all pools with same token pair but different from victim's pool
/// Includes: V2, V3, V4, Curve multi-token, Balancer multi-token
/// Sorted by fee ascending ? low-fee matching pools break even at lower impact
pub fn find_matching_pools(
    token_a: Address,
    token_b: Address,
    exclude_pool: Address,
    state: &State,
) -> Vec<Pool> {
    use crate::state::pool::PoolVariant;
    let mut matches = Vec::new();

    for entry in state.pools.iter() {
        let pool = entry.value();
        if pool.address == exclude_pool { continue; }
        if state.is_pool_blacklisted_address(&pool.address) { continue; }

        // Standard pair match (V2, V3, V4, FluidDex)
        let mut pair_matches = (pool.token0 == token_a && pool.token1 == token_b)
            || (pool.token0 == token_b && pool.token1 == token_a);
        let mut direct_pair_supported = pair_matches;

        // Curve multi-token pools (e.g., 3pool has coins=[DAI,USDC,USDT])
        if !pair_matches {
            if let PoolVariant::Curve(ref curve) = pool.variant {
                pair_matches = curve.coins.contains(&token_a) && curve.coins.contains(&token_b);
                // Backrun sizing path assumes direct 2-token mapping for stable pools.
                direct_pair_supported = pair_matches && curve.coins.len() == 2;
            }
        }

        // Balancer V2 multi-token pools
        if !pair_matches {
            if let PoolVariant::BalancerV2(ref bal) = pool.variant {
                pair_matches = bal.tokens.contains(&token_a) && bal.tokens.contains(&token_b);
                // For multi-token Balancer pools, index mapping may be ambiguous in fast path.
                direct_pair_supported = pair_matches && bal.tokens.len() == 2;
            }
        }

        if !pair_matches { continue; }
        if !direct_pair_supported { continue; }

        // v35 FIX: Skip V3/V4 pools with zero liquidity or never refreshed
        match &pool.variant {
            PoolVariant::UniswapV3(v3) => {
                if v3.liquidity == 0 || pool.last_updated_block == 0 { continue; }
            }
            PoolVariant::UniswapV4(v4) => {
                if v4.liquidity == 0 || pool.last_updated_block == 0 { continue; }
            }
            _ => {}
        }

        let (r0, r1) = pool.get_virtual_reserves();
        if r0 == 0 || r1 == 0 { continue; }

        matches.push(pool.clone());
    }

    // Sort by fee ascending: V3-100 (0.01%) first, then V3-500 (0.05%), then V2 (0.30%)
    // This ensures we try the cheapest matching route first for maximum profit
    matches.sort_by(|a, b| {
        let fee_a = get_pool_fee_normalized(a);
        let fee_b = get_pool_fee_normalized(b);
        fee_a.cmp(&fee_b)
    });

    matches.truncate(8);

    if !matches.is_empty() {
        debug!("MATCH_POOLS: {:.8}/{:.8} found={} fees={:?}",
            token_a, token_b, matches.len(),
            matches.iter().map(|p| get_pool_fee_normalized(p)).collect::<Vec<_>>());
    }

    matches
}

/// Normalize pool fee to V3-scale (100=0.01%, 500=0.05%, 3000=0.30%, 10000=1%)
/// Used for sorting matching pools by fee cost
fn get_pool_fee_normalized(pool: &Pool) -> u32 {
    match &pool.variant {
        PoolVariant::UniswapV2(p) => p.fee * 100,        // 30 bps -> 3000
        PoolVariant::UniswapV3(p) => p.fee,              // already normalized
        PoolVariant::UniswapV4(p) => p.fee,              // already normalized
        PoolVariant::Curve(_) => 400,                     // ~4bps typical
        PoolVariant::BalancerV2(p) => p.swap_fee * 100,  // bps -> normalized
        PoolVariant::Bancor(p) => p.trading_fee_ppm / 10, // ppm/10 ~ normalized
        PoolVariant::FluidDex(p) => p.fee * 100,         // bps -> normalized
        PoolVariant::Dodo(p) => p.fee_bps * 100,         // bps -> normalized
        PoolVariant::Maverick(p) => p.fee / 10,          // ppm / 10 ~ normalized
        PoolVariant::AaveV3(p) => p.borrow_rate_bps * 100, // bps -> normalized
        PoolVariant::MakerPSM(p) => p.fee_in_bps * 100,
        PoolVariant::CurveV2(p) => p.mid_fee as u32 * 100,
        PoolVariant::CowSwapSettlement(_) => 0,
    }
}

/// Calculate the minimum impact% needed to break even given two pool fees
/// Returns breakeven_pct: impact must exceed this for profit
/// NOTE: This is a PRE-FILTER. The sizing step does actual profitability math.
/// We use 0.40 to be more aggressive — sizing will reject truly unprofitable ones.
fn breakeven_impact_pct(victim_pool: &Pool, matching_pool: &Pool) -> f64 {
    let fee_v = get_pool_fee_normalized(victim_pool) as f64 / 1_000_000.0;
    let fee_m = get_pool_fee_normalized(matching_pool) as f64 / 1_000_000.0;
    let combined = (1.0 - fee_v) * (1.0 - fee_m);
    if combined >= 1.0 { return 0.0; }
    ((1.0 / combined) - 1.0) * 100.0 * 0.40  // aggressive: let sizing decide actual profitability
}
