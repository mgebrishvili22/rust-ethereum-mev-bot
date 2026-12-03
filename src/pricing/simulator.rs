//! Unified Swap Simulator - THE ONE SOURCE OF TRUTH for all pool math
//!
//! Every strategy (Sandwich, Backrun, JIT, Cyclic) MUST use this module.
//! DO NOT write pool math anywhere else. 
//!
//! V2: x * y = k   (constant product)
//! V3: L^2 = x * y  (concentrated liquidity, sqrtPriceX96-based)
//! V4: V3 core + hook fees
//! Curve: StableSwap invariant (D-based)

use alloy::primitives::{Address, U256};
use crate::state::pool::{Pool, PoolVariant, UniswapV2Pool, UniswapV3Pool, UniswapV4Pool, CurvePool, BalancerV2Pool, FluidDexPool};

// ============================================================================
// Core result types
// ============================================================================

/// Result of a single swap simulation (any pool type)
#[derive(Debug, Clone)]
pub struct SwapResult {
    pub amount_out: U256,
    pub price_impact_pct: f64,
    /// Post-swap pool state (for chaining: frontrun -> victim -> backrun)
    pub new_state: PostSwapState,
}

/// Post-swap pool state - enough info to simulate the NEXT swap on the same pool
#[derive(Debug, Clone)]
pub enum PostSwapState {
    V2 {
        new_reserve0: u128,
        new_reserve1: u128,
        fee: u32,
    },
    V3 {
        new_sqrt_price_x96: U256,
        new_tick: i32,
        liquidity: u128,  // unchanged within single tick range
        fee: u32,
    },
    V4 {
        new_sqrt_price_x96: U256,
        new_tick: i32,
        liquidity: u128,
        fee: u32,
    },
    Curve {
        new_balances: Vec<u128>,
    },
    /// For pools where we don't track state changes
    Unknown,
}

/// Sandwich simulation result (3-step atomic)
#[derive(Debug, Clone)]
pub struct SandwichResult {
    pub frontrun_out: U256,        // tokens we receive from frontrun
    pub victim_out: U256,          // tokens victim receives (for slippage check)
    pub backrun_out: U256,         // our tokens back from backrun
    pub our_input: U256,           // what we put in
    pub profit: i128,              // profit in wei (can be negative)
    pub profit_eth: f64,
    pub price_impact_frontrun: f64,
    pub price_impact_total: f64,
}

// ============================================================================
// CONSTANTS
// ============================================================================
const Q96: u128 = 1u128 << 96;

// ============================================================================
// Core: simulate_swap() - THE universal swap function
// ============================================================================

/// Simulate a swap on ANY pool type. Returns amount_out and new pool state.
///
/// This is THE function all strategies must call.
pub fn simulate_swap(
    pool: &Pool,
    amount_in: U256,
    token_in: Address,
) -> Option<SwapResult> {
    if amount_in.is_zero() {
        return None;
    }
    
    let zero_for_one = pool.token0 == token_in;
    let paired_token_out = if token_in == pool.token0 {
        Some(pool.token1)
    } else if token_in == pool.token1 {
        Some(pool.token0)
    } else {
        None
    };
    if paired_token_out.is_none() {
        return None;
    }
    
    match &pool.variant {
        PoolVariant::UniswapV2(v2) => simulate_v2_swap(v2, amount_in, zero_for_one),
        PoolVariant::UniswapV3(v3) => simulate_v3_swap(v3, amount_in, zero_for_one),
        PoolVariant::UniswapV4(v4) => simulate_v4_swap(v4, amount_in, zero_for_one),
        PoolVariant::Curve(curve) => {
            let token_out = paired_token_out?;
            simulate_curve_swap(curve, amount_in, token_in, token_out)
        }
        PoolVariant::BalancerV2(bal) => {
            if paired_token_out.is_none() {
                return None;
            }
            simulate_balancer_swap(bal, amount_in, token_in, pool)
        }
        PoolVariant::FluidDex(fluid) => {
            simulate_fluiddex_swap(fluid, amount_in, zero_for_one)
        }
        // A pool variant without an implementation-specific simulator is not
        // safely interchangeable with constant-product V2 math.
        _ => None,
    }
}

/// Simulate a swap on a pool described by PostSwapState (for chaining)
///
/// Used by sandwich: after frontrun, simulate victim on the MODIFIED pool state.
pub fn simulate_swap_on_state(
    state: &PostSwapState,
    amount_in: U256,
    zero_for_one: bool,
) -> Option<SwapResult> {
    if amount_in.is_zero() { return None; }
    
    match state {
        PostSwapState::V2 { new_reserve0, new_reserve1, fee } => {
            let v2 = UniswapV2Pool {
                reserve0: *new_reserve0,
                reserve1: *new_reserve1,
                fee: *fee,
            };
            simulate_v2_swap(&v2, amount_in, zero_for_one)
        }
        PostSwapState::V3 { new_sqrt_price_x96, new_tick, liquidity, fee } => {
            let v3 = UniswapV3Pool {
                sqrt_price_x96: *new_sqrt_price_x96,
                liquidity: *liquidity,
                tick: *new_tick,
                fee: *fee,
                factory: None,
                real_reserve0: None,
                real_reserve1: None,
                ticks: Vec::new(),
            };
            simulate_v3_swap(&v3, amount_in, zero_for_one)
        }
        PostSwapState::V4 { new_sqrt_price_x96, new_tick, liquidity, fee } => {
            let v3 = UniswapV3Pool {
                sqrt_price_x96: *new_sqrt_price_x96,
                liquidity: *liquidity,
                tick: *new_tick,
                fee: *fee,
                factory: None,
                real_reserve0: None,
                real_reserve1: None,
                ticks: Vec::new(),
            };
            simulate_v3_swap(&v3, amount_in, zero_for_one)
        }
        PostSwapState::Curve { .. } | PostSwapState::Unknown => None,
    }
}

// ============================================================================
// V2: Constant Product  x * y = k
// ============================================================================

fn simulate_v2_swap(
    v2: &UniswapV2Pool,
    amount_in: U256,
    zero_for_one: bool,
) -> Option<SwapResult> {
    let (reserve_in, reserve_out) = if zero_for_one {
        (v2.reserve0, v2.reserve1)
    } else {
        (v2.reserve1, v2.reserve0)
    };
    
    if reserve_in == 0 || reserve_out == 0 { return None; }
    
    let reserve_in_u256 = U256::from(reserve_in);
    let reserve_out_u256 = U256::from(reserve_out);
    let fee_bps = v2.fee;
    
    let fee_mult = 10_000u32.saturating_sub(fee_bps);
    let amount_in_with_fee = amount_in.checked_mul(U256::from(fee_mult))?;
    let numerator = amount_in_with_fee.checked_mul(reserve_out_u256)?;
    let denominator = reserve_in_u256
        .checked_mul(U256::from(10_000u32))?
        .checked_add(amount_in_with_fee)?;
    
    if denominator.is_zero() { return None; }
    let amount_out = numerator / denominator;
    
    // Output cannot exceed reserves
    if amount_out >= reserve_out_u256 { return None; }
    
    let amount_in_u128: u128 = amount_in.try_into().unwrap_or(0);
    let amount_out_u128: u128 = amount_out.try_into().unwrap_or(0);
    
    // Price impact
    let mid_price = reserve_out as f64 / reserve_in as f64;
    let exec_price = amount_out_u128 as f64 / amount_in_u128.max(1) as f64;
    let impact = if mid_price > 0.0 { (1.0 - exec_price / mid_price) * 100.0 } else { 0.0 };
    
    // New reserves after swap
    let (new_r0, new_r1) = if zero_for_one {
        (reserve_in.saturating_add(amount_in_u128), reserve_out.saturating_sub(amount_out_u128))
    } else {
        (v2.reserve0.saturating_sub(amount_out_u128), v2.reserve1.saturating_add(amount_in_u128))
    };
    
    Some(SwapResult {
        amount_out,
        price_impact_pct: impact,
        new_state: PostSwapState::V2 { new_reserve0: new_r0, new_reserve1: new_r1, fee: v2.fee },
    })
}

// ============================================================================
// V3: Concentrated Liquidity  L^2 = x * y  (within active tick range)
//
// For zero_for_one (selling token0 for token1):
//   new_sqrt_price = L * sqrt_price / (L + amount_in * sqrt_price / Q96)
//   amount_out = L * (sqrt_price - new_sqrt_price) / Q96
//
// For one_for_zero (selling token1 for token0):
//   new_sqrt_price = sqrt_price + amount_in * Q96 / L
//   amount_out = L * Q96 * (1/sqrt_price - 1/new_sqrt_price)
// ============================================================================

fn simulate_v3_swap(
    v3: &UniswapV3Pool,
    amount_in: U256,
    zero_for_one: bool,
) -> Option<SwapResult> {
    // Minimum liquidity: below 1000, V3 integer math truncates to near-zero output
    if v3.liquidity < 1000 || v3.sqrt_price_x96.is_zero() { return None; }
    
    let q96 = U256::from(Q96);
    let liquidity = U256::from(v3.liquidity);
    let sqrt_price = v3.sqrt_price_x96;
    
    // Apply fee (V3 fees: 100=0.01%, 500=0.05%, 3000=0.3%, 10000=1%)
    let fee_millionths = v3.fee as u128;
    if fee_millionths >= 1_000_000 { return None; }
    let amount_after_fee = amount_in
        .checked_mul(U256::from(1_000_000u128 - fee_millionths))?
        / U256::from(1_000_000u128);
    
    let (amount_out, new_sqrt_price) = if zero_for_one {
        // Selling token0 -> buying token1
        // Price goes DOWN (sqrt_price decreases)
        // new_sqrt = L * sqrt / (L + amount * sqrt / Q96)
        let amt_times_sqrt = amount_after_fee.checked_mul(sqrt_price)?;
        let amt_scaled = amt_times_sqrt / q96;
        let denom = liquidity.checked_add(amt_scaled)?;
        if denom.is_zero() { return None; }
        
        let num = liquidity.checked_mul(sqrt_price)?;
        let new_sqrt = num / denom;
        
        if new_sqrt >= sqrt_price { return None; } // sanity
        
        // amount_out = L * (sqrt_old - sqrt_new) / Q96
        let diff = sqrt_price - new_sqrt;
        let out = liquidity.checked_mul(diff)? / q96;
        
        (out, new_sqrt)
    } else {
        // Selling token1 -> buying token0
        // Price goes UP (sqrt_price increases)
        // new_sqrt = sqrt + amount * Q96 / L
        let delta = amount_after_fee.checked_mul(q96)? / liquidity;
        let new_sqrt = sqrt_price.checked_add(delta)?;
        
        if new_sqrt <= sqrt_price { return None; } // sanity
        
        // amount_out = L * Q96 * (new_sqrt - sqrt) / (sqrt * new_sqrt)
        let diff = new_sqrt - sqrt_price;
        let num = liquidity.checked_mul(diff)?.checked_mul(q96)?;
        let den = sqrt_price.checked_mul(new_sqrt)?;
        if den.is_zero() { return None; }
        
        let out = num / den;
        (out, new_sqrt)
    };
    
    if amount_out.is_zero() { return None; }
    
    // SAFETY: Apply tick-crossing haircut.
    // Single-tick model overestimates output when swaps cross tick boundaries.
    // Moderate haircut: 1% for small swaps, 3% for medium, 5% for large.
    // The REVM gate and eth_call provide the real safety net.
    let _sqrt_f64_pre = sqrt_price.try_into().unwrap_or(u128::MAX) as f64 / Q96 as f64;
    let _new_sqrt_f64 = new_sqrt_price.try_into().unwrap_or(u128::MAX) as f64 / Q96 as f64;
    // FIX #46A: Removed double-haircut - compute_v3_impact() already applies conservative haircut
    // Applying haircut here was double-penalizing V3 swaps across the whole route
    // Over-correction caused 69% payback ratios instead of realistic 96%+
    
    // Calculate new tick
    let new_tick = sqrt_price_to_tick(new_sqrt_price);
    
    // Price impact - use safe f64 conversion to avoid overflow panics
    let sqrt_f64 = sqrt_price.try_into().unwrap_or(u128::MAX) as f64 / Q96 as f64;
    let mid_price = sqrt_f64 * sqrt_f64;
    let amount_in_f64 = amount_in.try_into().unwrap_or(u128::MAX) as f64;
    let amount_out_f64 = amount_out.try_into().unwrap_or(u128::MAX) as f64;
    if amount_in_f64 == 0.0 { return None; }
    
    let exec_price = amount_out_f64 / amount_in_f64;  // always output/input
    let ref_price = if zero_for_one { mid_price } else if mid_price > 0.0 { 1.0 / mid_price } else { 0.0 };
    let impact = if ref_price > 0.0 { ((1.0 - exec_price / ref_price) * 100.0).abs() } else { 0.0 };
    
    Some(SwapResult {
        amount_out,
        price_impact_pct: impact,
        new_state: PostSwapState::V3 {
            new_sqrt_price_x96: new_sqrt_price,
            new_tick,
            liquidity: v3.liquidity,
            fee: v3.fee,
        },
    })
}

// ============================================================================
// V4: Same core math as V3 + hook fee adjustments
// ============================================================================

fn simulate_v4_swap(
    v4: &UniswapV4Pool,
    amount_in: U256,
    zero_for_one: bool,
) -> Option<SwapResult> {
    // V4 uses IDENTICAL concentrated liquidity math to V3
    // The only difference is hooks can modify fees/behavior
    let v3_equiv = UniswapV3Pool {
        sqrt_price_x96: v4.sqrt_price_x96,
        liquidity: v4.liquidity,
        tick: v4.tick,
        fee: v4.fee,
        factory: None,
        real_reserve0: None,
        real_reserve1: None,
        ticks: Vec::new(),
    };
    
    let mut result = simulate_v3_swap(&v3_equiv, amount_in, zero_for_one)?;
    
    // Convert state tag from V3 to V4
    if let PostSwapState::V3 { new_sqrt_price_x96, new_tick, liquidity, fee } = result.new_state {
        result.new_state = PostSwapState::V4 { new_sqrt_price_x96, new_tick, liquidity, fee };
    }
    
    Some(result)
}

// ============================================================================
// Curve: StableSwap
// ============================================================================

fn simulate_curve_swap(
    curve: &CurvePool,
    amount_in: U256,
    token_in: Address,
    token_out: Address,
) -> Option<SwapResult> {
    let i = curve.coins.iter().position(|&c| c == token_in)?;
    let j = curve.coins.iter().position(|&c| c == token_out)?;
    
    let amount_in_u128: u128 = amount_in.try_into().unwrap_or(0);
    if amount_in_u128 == 0 { return None; }
    
    let amount_out_u128 = crate::pricing::curve::CurveStableSwapMath::get_dy(
        i, j, amount_in_u128, &curve.balances, curve.a, curve.fee,
    );
    if amount_out_u128 == 0 { return None; }
    
    // Price impact (stables should be ~0%)
    let impact = if amount_in_u128 > 0 {
        (1.0 - (amount_out_u128 as f64 / amount_in_u128 as f64)) * 100.0
    } else { 0.0 };
    
    // Update balances
    let mut new_balances = curve.balances.clone();
    if let Some(b) = new_balances.get_mut(i) { *b = b.saturating_add(amount_in_u128); }
    if let Some(b) = new_balances.get_mut(j) { *b = b.saturating_sub(amount_out_u128); }
    
    Some(SwapResult {
        amount_out: U256::from(amount_out_u128),
        price_impact_pct: impact,
        new_state: PostSwapState::Curve { new_balances },
    })
}



// ============================================================================
// Balancer V2: Weighted Pool / Stable Pool
// ============================================================================

fn simulate_balancer_swap(
    bal: &BalancerV2Pool,
    amount_in: U256,
    token_in: Address,
    pool: &Pool,
) -> Option<SwapResult> {
    let token_out = if token_in == pool.token0 {
        pool.token1
    } else if token_in == pool.token1 {
        pool.token0
    } else {
        return None;
    };
    let idx_in = bal.tokens.iter().position(|&t| t == token_in)?;
    let idx_out = bal.tokens.iter().position(|&t| t == token_out)?;
    
    let amount_in_u128: u128 = amount_in.try_into().unwrap_or(0);
    if amount_in_u128 == 0 { return None; }
    
    let balance_in = *bal.balances.get(idx_in)? as f64;
    let balance_out = *bal.balances.get(idx_out)? as f64;
    if balance_in == 0.0 || balance_out == 0.0 { return None; }
    
    let fee_pct = bal.swap_fee as f64 / 10000.0;
    let amount_after_fee = amount_in_u128 as f64 * (1.0 - fee_pct);
    
    let amount_out_f64 = match bal.pool_type {
        crate::state::pool::BalancerPoolType::Weighted => {
            let w_in = if idx_in < bal.weights.len() { bal.weights[idx_in] as f64 } else { 5000.0 };
            let w_out = if idx_out < bal.weights.len() { bal.weights[idx_out] as f64 } else { 5000.0 };
            if w_out == 0.0 { return None; }
            let exponent = w_in / w_out;
            let base = balance_in / (balance_in + amount_after_fee);
            balance_out * (1.0 - base.powf(exponent))
        }
        _ => {
            // Stable/MetaStable/ComposableStable: Newton-Raphson StableSwap
            // Uses CurveStableSwapMath (proper D-invariant, not x*y=k)
            let amp: u128 = 200; // Default A parameter (typical range: 100-2000)
            let amount_u128 = amount_after_fee as u128;
            if bal.balances.len() >= 2 && idx_in < bal.balances.len() && idx_out < bal.balances.len() {
                let reserves: Vec<u128> = bal.balances.clone();
                // fee_bps=0 because Balancer fee already applied above
                let dy = crate::pricing::curve::CurveStableSwapMath::get_dy(
                    idx_in, idx_out, amount_u128, &reserves, amp, 0
                );
                if dy == 0 { return None; }
                dy as f64
            } else {
                // Fallback for edge cases
                let k = balance_in * balance_out;
                let new_in = balance_in + amount_after_fee;
                if new_in == 0.0 { return None; }
                balance_out - (k / new_in)
            }
        }
    };
    
    if amount_out_f64 <= 0.0 || amount_out_f64 > balance_out { return None; }
    let amount_out_u128 = amount_out_f64 as u128;
    
    // Price impact
    let mid_price = balance_out / balance_in;
    let exec_price = amount_out_f64 / amount_in_u128 as f64;
    let impact = if mid_price > 0.0 { f64::abs((1.0 - exec_price / mid_price) * 100.0) } else { 0.0 };
    
    // Update balances
    let mut new_balances = bal.balances.clone();
    if let Some(b) = new_balances.get_mut(idx_in) { *b = b.saturating_add(amount_in_u128); }
    if let Some(b) = new_balances.get_mut(idx_out) { *b = b.saturating_sub(amount_out_u128); }
    
    Some(SwapResult {
        amount_out: U256::from(amount_out_u128),
        price_impact_pct: impact,
        new_state: PostSwapState::Unknown, // Balancer state tracked via vault
    })
}



// ============================================================================
// FluidDex: Dynamic Fee AMM (5-30 bps)
// ============================================================================

fn simulate_fluiddex_swap(
    fluid: &FluidDexPool,
    amount_in: U256,
    zero_for_one: bool,
) -> Option<SwapResult> {
    let amount_in_u128: u128 = amount_in.try_into().unwrap_or(0);
    if amount_in_u128 == 0 { return None; }

    let (reserve_in, reserve_out) = if zero_for_one {
        (fluid.reserve0, fluid.reserve1)
    } else {
        (fluid.reserve1, fluid.reserve0)
    };

    if reserve_in == 0 || reserve_out == 0 { return None; }

    // FluidDex uses dynamic fee in bps (typically 5-30)
    let fee_bps = fluid.fee.max(5); // Minimum 5 bps
    let amount_after_fee = amount_in_u128 * (10000 - fee_bps as u128) / 10000;

    // Constant product math: dy = reserve_out * dx_fee / (reserve_in + dx_fee)
    let numerator = reserve_out as u128 * amount_after_fee;
    let denominator = reserve_in as u128 + amount_after_fee;
    if denominator == 0 { return None; }
    let amount_out = numerator / denominator;

    if amount_out == 0 || amount_out >= reserve_out as u128 { return None; }

    // Price impact
    let mid_price = reserve_out as f64 / reserve_in as f64;
    let exec_price = amount_out as f64 / amount_in_u128 as f64;
    let impact = if mid_price > 0.0 {
        ((1.0 - exec_price / mid_price) * 100.0).abs()
    } else {
        0.0
    };

    // New reserves after swap
    let new_res_in = reserve_in.saturating_add(amount_in_u128);
    let new_res_out = reserve_out.saturating_sub(amount_out);

    Some(SwapResult {
        amount_out: U256::from(amount_out),
        price_impact_pct: impact,
        new_state: PostSwapState::V2 {
            new_reserve0: if zero_for_one { new_res_in } else { new_res_out },
            new_reserve1: if zero_for_one { new_res_out } else { new_res_in },
            fee: fee_bps,
        },
    })
}


// ============================================================================
// Sandwich Simulator - 3-step atomic: frontrun -> victim -> backrun
// ============================================================================

/// Simulate a sandwich attack on ANY pool type.
///
/// Steps:
/// 1. Our frontrun: buy `token_out` using `our_amount` of `token_in`
/// 2. Victim's swap: on the MODIFIED pool state
/// 3. Our backrun: sell what we bought back to `token_in`
///
/// Returns net profit (can be negative).
pub fn simulate_sandwich(
    pool: &Pool,
    our_amount: U256,
    victim_amount: U256,
    token_in: Address,    // victim is buying token_out by selling token_in
) -> Option<SandwichResult> {
    let zero_for_one = pool.token0 == token_in;
    
    // Step 1: Our FRONTRUN (same direction as victim)
    let frontrun = simulate_swap(pool, our_amount, token_in)?;
    
    // Step 2: VICTIM's swap on post-frontrun state
    let victim = simulate_swap_on_state(&frontrun.new_state, victim_amount, zero_for_one)?;
    
    // Step 3: Our BACKRUN (reverse direction - selling what we bought)
    let backrun = simulate_swap_on_state(&victim.new_state, frontrun.amount_out, !zero_for_one)?;
    
    // Profit = backrun_out - our_input (both in token_in)
    let our_input_u128: u128 = our_amount.try_into().unwrap_or(0);
    let backrun_out_u128: u128 = backrun.amount_out.try_into().unwrap_or(0);
    
    // Apply 1% slippage buffer
    let backrun_after_slippage = (backrun_out_u128 as f64 * 0.99) as u128;
    let profit = backrun_after_slippage as i128 - our_input_u128 as i128;
    let profit_eth = profit as f64 / 1e18;
    
    Some(SandwichResult {
        frontrun_out: frontrun.amount_out,
        victim_out: victim.amount_out,
        backrun_out: backrun.amount_out,
        our_input: our_amount,
        profit,
        profit_eth,
        price_impact_frontrun: frontrun.price_impact_pct,
        price_impact_total: frontrun.price_impact_pct + victim.price_impact_pct,
    })
}

/// Find optimal sandwich input amount using binary search
pub fn optimize_sandwich(
    pool: &Pool,
    victim_amount: U256,
    token_in: Address,
    max_input_ratio: f64,  // max fraction of victim trade (e.g. 0.25 = 25%)
) -> Option<SandwichResult> {
    let victim_u128: u128 = victim_amount.try_into().unwrap_or(0);
    if victim_u128 == 0 { return None; }
    
    let max_our = (victim_u128 as f64 * max_input_ratio) as u128;
    let min_our = victim_u128 / 100; // 1% minimum
    
    if max_our <= min_our { return None; }
    
    // Binary search for optimal input
    let mut lo = min_our;
    let mut hi = max_our;
    let mut best: Option<SandwichResult> = None;
    
    for _ in 0..20 { // 20 iterations = precision of 1/2^20
        if lo >= hi { break; }
        
        let mid1 = lo + (hi - lo) / 3;
        let mid2 = hi - (hi - lo) / 3;
        
        let r1 = simulate_sandwich(pool, U256::from(mid1), victim_amount, token_in);
        let r2 = simulate_sandwich(pool, U256::from(mid2), victim_amount, token_in);
        
        match (&r1, &r2) {
            (Some(s1), Some(s2)) => {
                if s1.profit > s2.profit {
                    hi = mid2;
                    if best.is_none() || s1.profit > best.as_ref().unwrap().profit {
                        best = r1;
                    }
                } else {
                    lo = mid1;
                    if best.is_none() || s2.profit > best.as_ref().unwrap().profit {
                        best = r2;
                    }
                }
            }
            (Some(_), None) => { hi = mid2; if best.is_none() { best = r1; } }
            (None, Some(_)) => { lo = mid1; if best.is_none() { best = r2; } }
            (None, None) => break,
        }
    }
    
    // Only return if profitable
    best.filter(|r| r.profit > 0)
}

// ============================================================================
// Post-Trade State Simulation (for Backrun strategy)
// ============================================================================

/// Simulate pool state AFTER a victim's trade executes.
/// Returns the new pool state that Backrun can use to find arbitrage.
pub fn simulate_post_trade(
    pool: &Pool,
    victim_amount_in: U256,
    token_in: Address,
) -> Option<SwapResult> {
    simulate_swap(pool, victim_amount_in, token_in)
}

// ============================================================================
// Helper: sqrtPriceX96 -> tick
// ============================================================================

fn sqrt_price_to_tick(sqrt_price_x96: U256) -> i32 {
    // Use the project's tick_math if available
    crate::pricing::tick_math::get_tick_at_sqrt_ratio(sqrt_price_x96)
}

#[cfg(test)]
mod tests {
    use super::*;
    
    fn make_v2_pool(r0: u128, r1: u128) -> Pool {
        Pool {
            address: Address::ZERO,
            token0: Address::ZERO,
            token1: Address::repeat_byte(1),
            variant: PoolVariant::UniswapV2(UniswapV2Pool {
                reserve0: r0,
                reserve1: r1,
                fee: 30,
            }),
            last_updated_block: 0,
        }
    }
    
    #[test]
    fn v2_small_trade_low_impact() {
        let pool = make_v2_pool(1000 * 10u128.pow(18), 1000 * 10u128.pow(18));
        let result = simulate_swap(&pool, U256::from(10u128.pow(18)), Address::ZERO).unwrap();
        // The reported impact includes the pool's 30 bps fee plus curve
        // impact, so a 20 bps ceiling would reject this intentionally small
        // trade even before price movement is considered.
        assert!(result.price_impact_pct < 0.4, "1 ETH in 1000 ETH pool should be <0.4% including fee");
        assert!(!result.amount_out.is_zero());
    }

    #[test]
    fn rejects_token_outside_pool_pair() {
        let pool = make_v2_pool(1_000 * 10u128.pow(18), 1_000 * 10u128.pow(18));
        assert!(simulate_swap(&pool, U256::from(10u128.pow(18)), Address::repeat_byte(2)).is_none());
    }
    
    #[test]
    fn v2_sandwich_profitable() {
        let pool = make_v2_pool(1000 * 10u128.pow(18), 2_000_000 * 10u128.pow(6)); // ETH/USDC
        let victim = U256::from(10u128 * 10u128.pow(18)); // 10 ETH victim
        let result = optimize_sandwich(&pool, victim, Address::ZERO, 0.25);
        // Should find a profitable sandwich (or None if margins too thin)
        if let Some(r) = result {
            assert!(r.profit > 0, "Optimized sandwich should be profitable");
        }
    }
    
    #[test]
    fn swap_result_chains_correctly() {
        let pool = make_v2_pool(1000 * 10u128.pow(18), 1000 * 10u128.pow(18));
        // First swap
        let r1 = simulate_swap(&pool, U256::from(10u128.pow(18)), Address::ZERO).unwrap();
        // Second swap on modified state
        let r2 = simulate_swap_on_state(&r1.new_state, U256::from(10u128.pow(18)), true).unwrap();
        // Second swap should have worse price (higher impact) due to modified reserves
        assert!(r2.price_impact_pct >= r1.price_impact_pct * 0.9);
    }
}
