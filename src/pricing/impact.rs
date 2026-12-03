//! Price Impact Calculator
//!
//! Deterministic pool math for execution price and impact calculation.
//! This is the FOUNDATION for all profit simulation.
//!
//! PRINCIPLE: Price impact != slippage
//! - Impact: deterministic pool math result
//! - Slippage: execution uncertainty (comes later)

use alloy::primitives::U256;

/// Safe U256 → f64 conversion that handles values > u128::MAX
/// Uses bit shifting to avoid overflow: preserves ~15 significant digits
fn u256_to_f64(value: U256) -> f64 {
    let bits = 256 - value.leading_zeros();
    if bits <= 64 {
        let v: u64 = value.try_into().unwrap_or(0);
        v as f64
    } else if bits <= 128 {
        let v: u128 = value.try_into().unwrap_or(0);
        v as f64
    } else {
        // Shift right to fit in u128, then scale back up
        let shift = bits - 128;
        let shifted: u128 = (value >> shift).try_into().unwrap_or(0);
        shifted as f64 * 2f64.powi(shift as i32)
    }
}

/// Result of price impact calculation
#[derive(Debug, Clone)]
pub struct ImpactResult {
    /// Amount of tokens received after swap
    pub amount_out: U256,
    /// Execution price (output/input ratio)
    pub execution_price: f64,
    /// Mid-market price (no trade impact)
    pub mid_price: f64,
    /// Price impact as percentage (positive = worse price)
    pub price_impact_pct: f64,
}

/// Compute V2-style constant product impact
///
/// Formula:
/// ```text
/// amount_in_with_fee = amount_in * (10_000 - fee_bps)
/// numerator   = amount_in_with_fee * reserve_out
/// denominator = reserve_in * 10_000 + amount_in_with_fee
/// amount_out  = numerator / denominator
///
/// mid_price   = reserve_out / reserve_in
/// exec_price  = amount_out / amount_in
/// price_impact = 1 - (exec_price / mid_price)
/// ```
///
/// Returns `None` if:
/// - Reserves are zero
/// - Overflow occurs
/// - Division by zero
pub fn compute_v2_impact(
    reserve_in: U256,
    reserve_out: U256,
    amount_in: U256,
    fee_bps: u32,
) -> Option<ImpactResult> {
    // Guard: zero reserves
    if reserve_in.is_zero() || reserve_out.is_zero() || amount_in.is_zero() {
        return None;
    }

    // Apply fee
    let fee_multiplier = 10_000u32.checked_sub(fee_bps)?;
    let amount_in_with_fee = amount_in.checked_mul(U256::from(fee_multiplier))?;

    // Constant product formula
    let numerator = amount_in_with_fee.checked_mul(reserve_out)?;
    let denominator = reserve_in
        .checked_mul(U256::from(10_000u32))?
        .checked_add(amount_in_with_fee)?;

    let amount_out = numerator.checked_div(denominator)?;

    // V48 REFINED: Subtract safety margin for reserve drift.
    // Use 0.1% of amount_out or minimum 1000 wei, whichever is larger.
    // This provides meaningful buffer against liquidity race conditions.
    // 10 bps = 0.1%; stay in U256 here because the bounds check below must run
    // before any narrowing conversion of a pool amount.
    let margin_by_amount = amount_out / U256::from(1_000u64);
    let safety_margin = margin_by_amount.max(U256::from(1_000u64));
    let safe_amount_out = amount_out.saturating_sub(safety_margin);

    // Sanity check: output cannot exceed reserve
    if safe_amount_out >= reserve_out || safe_amount_out.is_zero() {
        return None;
    }

    // Safe conversion: values > u128::MAX are abnormal, skip them
    // (alloy's .to::<u128>() panics on overflow — explicit bounds check prevents crash)
    let u128_max = U256::from(u128::MAX);
    if reserve_in > u128_max
        || reserve_out > u128_max
        || amount_in > u128_max
        || safe_amount_out > u128_max
    {
        return None;
    }
    let reserve_in_u128 = reserve_in.to::<u128>();
    let reserve_out_u128 = reserve_out.to::<u128>();
    let amount_in_u128 = amount_in.to::<u128>();
    let amount_out_u128 = safe_amount_out.to::<u128>();

    // Mid-market price (no impact)
    let mid_price = reserve_out_u128 as f64 / reserve_in_u128 as f64;

    // Execution price (actual)
    let execution_price = amount_out_u128 as f64 / amount_in_u128 as f64;

    // Price impact percentage (positive = worse price)
    let price_impact_pct = (1.0 - (execution_price / mid_price)) * 100.0;

    Some(ImpactResult {
        amount_out: safe_amount_out,
        execution_price,
        mid_price,
        price_impact_pct,
    })
}

// ============================================================================
// Curve StableSwap pricing — proper get_dy implementation
//
// Follows the actual Curve vyper contracts:
//   Ann = A * N_COINS  (NOT A * N^N — common mistake)
//   get_D: Newton iteration for invariant
//   get_y:  Newton iteration for output balance
//
// For n=2 coins only. Falls back to V2 if A=0 or math diverges.
// ============================================================================

/// Solve for D (invariant) given N balances and Ann = A * N^N.
/// Generalized for N tokens.
fn stableswap_get_d_n(balances: &[U256], ann: U256) -> Option<U256> {
    let n = U256::from(balances.len());
    if n.is_zero() { return None; }
    
    let mut s = U256::ZERO;
    for &b in balances {
        s = s.checked_add(b)?;
    }
    if s.is_zero() { return Some(U256::ZERO); }

    let mut d = s;
    let n_pow_n = n.pow(n); // N^N

    for _ in 0..64 {
        let mut d_p = d;
        for &b in balances {
            // d_p = d_p * D / (n * b)
            d_p = d_p.checked_mul(d)?.checked_div(b.checked_mul(n)?)?;
        }

        let ann_eff = ann.checked_mul(s)? / n_pow_n;
        let num = ann_eff.checked_add(d_p.checked_mul(n)?)?.checked_mul(d)?;
        let den = ann.saturating_sub(U256::ONE).checked_mul(d)?.checked_add(
            n.checked_add(U256::ONE)?.checked_mul(d_p)?
        )?;
        
        if den.is_zero() { return None; }
        let d_new = num.checked_div(den)?;
        if d_new.abs_diff(d) <= U256::ONE { return Some(d_new); }
        d = d_new;
    }
    Some(d)
}

/// Solve for y (output balance of token j) given balances, invariant D, Ann, and new balance of token i.
fn stableswap_get_y_n(balances: &[U256], i: usize, j: usize, x_new: U256, d: U256, ann: U256) -> Option<U256> {
    let n = U256::from(balances.len());
    let n_pow_n = n.pow(n);
    
    let mut c = d;
    let mut s = U256::ZERO;
    
    for (idx, &b) in balances.iter().enumerate() {
        if idx == j { continue; }
        let x = if idx == i { x_new } else { b };
        s = s.checked_add(x)?;
        // c = c * D / (n * x)
        c = c.checked_mul(d)?.checked_div(x.checked_mul(n)?)?;
    }
    
    // c = c * D / (n * ann / n^n) -> c * D * n^n / (n * ann)
    c = c.checked_mul(d)?.checked_mul(n_pow_n)? / (n.checked_mul(ann)?);
    let b = s.checked_add(d.checked_div(ann)?)?;

    let mut y = d;
    for _ in 0..64 {
        let y_sq = y.checked_mul(y)?;
        let num = y_sq.checked_add(c)?;
        let den = y.checked_mul(U256::from(2u32))?.checked_add(b)?.saturating_sub(d);
        if den.is_zero() { return None; }
        let y_new = num.checked_div(den)?;
        if y_new.abs_diff(y) <= U256::ONE { return Some(y_new); }
        y = y_new;
    }
    Some(y)
}

/// Curve StableSwap get_dy for 2-token pools.
///
/// Follows the Curve vyper contract: Ann = A * N_COINS.
/// A_PRECISION normalisation: pools storing A * 100 are detected by A > 10_000
/// and divided by 100 before use.
pub fn compute_stableswap_impact(
    balance_in: U256,
    balance_out: U256,
    amount_in: U256,
    a_raw: u128,
    fee_bps: u32,
) -> Option<ImpactResult> {
    if balance_in.is_zero() || balance_out.is_zero() || amount_in.is_zero() {
        return None;
    }

    // Normalise A: Curve v2 pools store A * A_PRECISION (= 100).
    // Heuristic: if stored value > 10_000 treat as A*100 and divide out.
    let a_eff: u128 = if a_raw > 10_000 { a_raw / 100 } else { a_raw };
    let a_eff = a_eff.clamp(1, 2_000_000);

    // Ann = A * N_COINS (N=2)
    let ann = U256::from(a_eff * 2);

    let balances = vec![balance_in, balance_out];
    let d = stableswap_get_d_n(&balances, ann)?;

    let x_new = balance_in.checked_add(amount_in)?;
    let y_new = stableswap_get_y_n(&balances, 0, 1, x_new, d, ann)?;

    if balance_out <= y_new { return None; }
    let dy_gross = balance_out - y_new;

    // Apply fee (dy_gross * fee_bps / 10_000)
    let fee_amt = dy_gross.checked_mul(U256::from(fee_bps))?.checked_div(U256::from(10_000u32))?;
    let dy = dy_gross.saturating_sub(fee_amt);
    if dy.is_zero() { return None; }

    // Mid-price ≈ balance_out / balance_in (spot price at current state)
    let mid_price_num = u256_to_f64(balance_out);
    let mid_price_den = u256_to_f64(balance_in);
    if mid_price_den == 0.0 { return None; }
    let mid_price = mid_price_num / mid_price_den;

    let exec_price = u256_to_f64(dy) / u256_to_f64(amount_in);
    let price_impact_pct = (1.0 - exec_price / mid_price.max(1e-18)) * 100.0;

    Some(ImpactResult {
        amount_out: dy,
        execution_price: exec_price,
        mid_price,
        price_impact_pct,
    })
}

/// Compute multi-hop cumulative impact
///
/// This calculates the TOTAL price impact across multiple swaps,
/// which is NOT simply the sum of individual impacts.
pub fn compute_multihop_impact(
    hops: &[(U256, U256, u32)], // (reserve_in, reserve_out, fee_bps)
    amount_in: U256,
) -> Option<(U256, f64)> {
    let mut current_amount = amount_in;
    let mut total_impact = 0.0;

    for (reserve_in, reserve_out, fee_bps) in hops {
        let impact = compute_v2_impact(*reserve_in, *reserve_out, current_amount, *fee_bps)?;

        // Accumulate impact (compounding effect)
        total_impact =
            1.0 - ((1.0 - total_impact / 100.0) * (1.0 - impact.price_impact_pct / 100.0));
        total_impact *= 100.0;

        current_amount = impact.amount_out;
    }

    Some((current_amount, total_impact))
}

/// =========================================================================
/// V3 CONCENTRATED LIQUIDITY IMPACT ? PRODUCTION GRADE
/// =========================================================================
///
/// V3 uses a FUNDAMENTALLY different model than V2:
/// - V2: x * y = k (constant product over full range)
/// - V3: L^2 = x * y (concentrated liquidity in active tick range)
///
/// The math:
/// - sqrtPriceX96 encodes price as sqrt(token1/token0) * 2^96
/// - Liquidity L determines depth at current price
/// - Swap changes sqrtPrice, which may cross tick boundaries
///
/// For zero_for_one (selling token0 for token1):
///   new_sqrt_price = L * sqrt_price / (L + amount_in * sqrt_price / Q96)
///   amount_out = L * (sqrt_price - new_sqrt_price) / Q96
///
/// For one_for_zero (selling token1 for token0):
///   new_sqrt_price = sqrt_price + amount_in * Q96 / L
///   amount_out = L * Q96 * (new_sqrt_price - sqrt_price) / (sqrt_price * new_sqrt_price)
use crate::state::pool::{UniswapV3Pool, UniswapV4Pool};

/// V3 Impact Result with concentrated liquidity metrics
#[derive(Debug, Clone)]
pub struct V3ImpactResult {
    /// Amount of tokens received
    pub amount_out: U256,
    /// New sqrt price after swap
    pub new_sqrt_price_x96: U256,
    /// New tick after swap
    pub new_tick: i32,
    /// Active liquidity after the swap
    pub new_liquidity: u128,
    /// Mid-market price (no trade)
    pub mid_price: f64,
    /// Execution price (actual)
    pub execution_price: f64,
    /// Price impact percentage
    pub price_impact_pct: f64,
    /// Whether this swap would cross a tick boundary
    pub crosses_tick: bool,
    /// How many ticks would be crossed
    pub ticks_crossed: u32,
}

/// Compute V3 impact. Use the initialized-tick walker when tick coverage is
/// available; otherwise price only within the current tick range.
///
/// The constant-liquidity fallback is valid only while the swap stays inside
/// the current tick-spacing interval.
///
/// Returns None if:
/// - Liquidity is zero
/// - sqrtPrice is zero
/// - Amount would exceed tick range (need multi-tick)
/// - Overflow occurs
pub fn compute_v3_impact(
    v3: &UniswapV3Pool,
    amount_in: U256,
    zero_for_one: bool,
    fee_bps: u32,
) -> Option<V3ImpactResult> {
    if v3.liquidity == 0 || v3.sqrt_price_x96.is_zero() || amount_in.is_zero() {
        return None;
    }

    // Exact path: when nearby initialized ticks are present, walk them with the
    // V3 Core swap loop. Never fall back to constant-liquidity math if this quote
    // exhausts its tick window; that would turn incomplete state into fake profit.
    if !v3.ticks.is_empty() {
        let ticks: Vec<crate::pricing::v3_exact::TickData> = v3.ticks.iter()
            .map(|(t, n)| crate::pricing::v3_exact::TickData { tick: *t, liquidity_net: *n })
            .collect();
        let quote = crate::pricing::v3_exact::swap_exact_input(
            v3.sqrt_price_x96,
            v3.liquidity,
            v3.tick,
            fee_bps,
            crate::pricing::tick_math::tick_spacing(v3.fee),
            &ticks,
            amount_in,
            zero_for_one,
        )?;
        let out = quote.amount_out;
        if out > U256::ZERO {
            let exec = u256_to_f64(out) / u256_to_f64(amount_in).max(1.0);
            let sqrt_f64 = u256_to_f64(v3.sqrt_price_x96)
                / u256_to_f64(U256::from(1u128 << 96));
            let mid_price = sqrt_f64 * sqrt_f64;
            let reference_price = if zero_for_one {
                mid_price
            } else if mid_price > 0.0 {
                1.0 / mid_price
            } else {
                0.0
            };
            let price_impact_pct = if reference_price > 0.0 {
                ((1.0 - exec / reference_price) * 100.0).abs()
            } else {
                100.0
            };
            return Some(V3ImpactResult {
                amount_out: out,
                new_sqrt_price_x96: quote.sqrt_price_x96,
                new_tick: quote.tick,
                new_liquidity: quote.liquidity,
                mid_price,
                execution_price: exec,
                price_impact_pct,
                crosses_tick: quote.initialized_ticks_crossed > 0,
                ticks_crossed: quote.initialized_ticks_crossed,
            });
        }
        // The exact walk could not price the full swap from available ticks.
        return None;
    }

    let q96 = U256::from(1u128 << 96);
    let liquidity = U256::from(v3.liquidity);
    let sqrt_price = v3.sqrt_price_x96;

    // Apply fee (V3 fees are in millionths: 500 = 0.05%, 3000 = 0.3%, 10000 = 1%)
    let fee_millionths = fee_bps as u128;
    if fee_millionths >= 1_000_000 {
        return None;
    }
    let amount_after_fee = amount_in.checked_mul(U256::from(1_000_000u128 - fee_millionths))?
        / U256::from(1_000_000u128);

    let (amount_out, new_sqrt_price) = if zero_for_one {
        // Selling token0 for token1
        // new_sqrt = L * sqrt_price / (L + amount * sqrt_price / Q96)
        let amount_times_sqrt = amount_after_fee.checked_mul(sqrt_price)?;
        let amount_scaled = amount_times_sqrt / q96;
        let denom = liquidity.checked_add(amount_scaled)?;
        if denom.is_zero() {
            return None;
        }

        let numerator = liquidity.checked_mul(sqrt_price)?;
        let new_sqrt = numerator / denom;

        // Sanity: new price must be lower for zero_for_one
        if new_sqrt >= sqrt_price {
            return None;
        }

        // amount_out = L * (sqrt_price - new_sqrt) / Q96
        let diff = sqrt_price - new_sqrt;
        let out_numerator = liquidity.checked_mul(diff)?;
        let out = out_numerator / q96;

        (out, new_sqrt)
    } else {
        // Selling token1 for token0
        // new_sqrt = sqrt_price + amount * Q96 / L
        let delta_sqrt = amount_after_fee.checked_mul(q96)? / liquidity;
        let new_sqrt = sqrt_price.checked_add(delta_sqrt)?;

        // Sanity: new price must be higher for one_for_zero
        if new_sqrt <= sqrt_price {
            return None;
        }

        // amount_out = L * Q96 * (new_sqrt - sqrt_price) / (sqrt_price * new_sqrt)
        let diff = new_sqrt - sqrt_price;
        let numerator = liquidity.checked_mul(diff)?.checked_mul(q96)?;
        let denom = sqrt_price.checked_mul(new_sqrt)?;
        if denom.is_zero() {
            return None;
        }

        let out = numerator / denom;
        (out, new_sqrt)
    };

    if amount_out.is_zero() {
        return None;
    }

    // Calculate new tick from new sqrt price
    let new_tick = crate::pricing::tick_math::get_tick_at_sqrt_ratio(new_sqrt_price);

    // Check if we crossed a tick boundary
    let tick_spacing = crate::pricing::tick_math::tick_spacing(v3.fee);
    let current_aligned = v3.tick / tick_spacing;
    let new_aligned = new_tick / tick_spacing;
    let ticks_crossed = (current_aligned - new_aligned).unsigned_abs();
    let _crosses_tick = ticks_crossed > 0;

    // With no initialized-tick snapshot, constant liquidity is only a valid quote
    // while price remains inside the current tick-spacing interval. Crossing an
    // interval can change active liquidity, so reject it instead of extrapolating.
    if v3.ticks.is_empty() {
        let spacing = tick_spacing.max(1);
        let lower_boundary = v3.tick.div_euclid(spacing) * spacing;
        let crosses_unobserved_boundary = if zero_for_one {
            new_tick < lower_boundary
        } else {
            let upper_boundary = lower_boundary.saturating_add(spacing);
            new_tick >= upper_boundary
        };
        if crosses_unobserved_boundary {
            return None;
        }
    }

    // Calculate prices for impact measurement
    // V3 price = (sqrtPrice / Q96)^2
    // Use safe U256→f64 conversion that handles values > u128::MAX
    let sqrt_f64: f64 = u256_to_f64(sqrt_price) / u256_to_f64(q96);
    let mid_price = sqrt_f64 * sqrt_f64;

    let amount_in_f64: f64 = u256_to_f64(amount_in);
    let amount_out_f64: f64 = u256_to_f64(amount_out);
    if amount_in_f64 == 0.0 {
        return None;
    }

    let execution_price = amount_out_f64 / amount_in_f64; // always output/input

    let ref_price = if zero_for_one {
        mid_price
    } else {
        1.0 / mid_price
    };
    let _price_impact_pct = if ref_price > 0.0 {
        ((1.0 - execution_price / ref_price) * 100.0).abs()
    } else {
        100.0
    };

    // FIX #46B: Calibrated haircut for V3 tick-crossing
    // Previous: 10% per tick (extreme, caused 69% payback vs realistic 96%)
    // Reason: Uniswap V3 math already accounts for liquidity at each tick
    // Haircut should only compensate for integer rounding, not over-correction
    // New: 0.5% per tick crossing, max 5% total (aligns with real execution variance)
    let haircut_amount_out = if ticks_crossed > 0 {
        // 0.5% per tick: 1 tick=0.5%, 2 ticks=1%, 10 ticks=5% (capped)
        let reduction_pct = ((ticks_crossed as u64 * 50 + 99) / 100).min(5); // 0.5% per tick, max 5%
        amount_out * U256::from(100u64 - reduction_pct) / U256::from(100u64)
    } else {
        amount_out
    };

    // Reject if crossing >6 ticks (estimate too unreliable)
    if ticks_crossed > 6 {
        return None;
    }

    // Recalculate execution price with haircut
    let haircut_out_f64: f64 = u256_to_f64(haircut_amount_out);
    let haircut_exec_price = if amount_in_f64 > 0.0 {
        haircut_out_f64 / amount_in_f64
    } else {
        0.0
    };
    let haircut_impact = if ref_price > 0.0 {
        ((1.0 - haircut_exec_price / ref_price) * 100.0).abs()
    } else {
        100.0
    };

    Some(V3ImpactResult {
        amount_out: haircut_amount_out,
        new_sqrt_price_x96: new_sqrt_price,
        new_tick,
        new_liquidity: v3.liquidity,
        mid_price,
        execution_price: haircut_exec_price,
        price_impact_pct: haircut_impact,
        crosses_tick: ticks_crossed > 0,
        ticks_crossed,
    })
}

/// Compute V4 impact (same core math as V3, with hook fee adjustment)
pub fn compute_v4_impact(
    v4: &UniswapV4Pool,
    amount_in: U256,
    zero_for_one: bool,
) -> Option<V3ImpactResult> {
    // V4 = V3 core math + potential hook fee
    // Convert V4 to V3-compatible struct for calculation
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

    // V4 fee is same format as V3 (millionths)
    compute_v3_impact(&v3_equiv, amount_in, zero_for_one, v4.fee)
}

/// Universal impact dispatcher ? chooses V2 or V3 math based on pool type
///
/// This is the KEY function that all strategies should call.
/// Returns (amount_out, price_impact_pct) for any pool type.
pub fn compute_pool_impact(
    pool: &crate::state::pool::Pool,
    amount_in: U256,
    token_in: alloy::primitives::Address,
    fee_bps: u32,
) -> Option<ImpactResult> {
    // Phase 13: Specialized institutional math for high-value protocols
    if let Some(specialized) = crate::pricing::specialized_math::compute_institutional_impact(pool, amount_in, token_in) {
        return Some(specialized);
    }

    match &pool.variant {
        crate::state::pool::PoolVariant::UniswapV2(_) => {
            let (res0, res1) = pool.get_virtual_reserves();
            let (reserve_in, reserve_out) = if pool.token0 == token_in {
                (U256::from(res0), U256::from(res1))
            } else {
                (U256::from(res1), U256::from(res0))
            };
            compute_v2_impact(reserve_in, reserve_out, amount_in, fee_bps)
        }
        crate::state::pool::PoolVariant::UniswapV3(v3) => {
            let zero_for_one = pool.token0 == token_in;
            let v3_result = compute_v3_impact(v3, amount_in, zero_for_one, v3.fee)?;
            // Convert V3ImpactResult to ImpactResult for compatibility
            Some(ImpactResult {
                amount_out: v3_result.amount_out,
                execution_price: v3_result.execution_price,
                mid_price: v3_result.mid_price,
                price_impact_pct: v3_result.price_impact_pct,
            })
        }
        crate::state::pool::PoolVariant::UniswapV4(v4) => {
            let zero_for_one = pool.token0 == token_in;
            let v4_result = compute_v4_impact(v4, amount_in, zero_for_one)?;
            Some(ImpactResult {
                amount_out: v4_result.amount_out,
                execution_price: v4_result.execution_price,
                mid_price: v4_result.mid_price,
                price_impact_pct: v4_result.price_impact_pct,
            })
        }
        crate::state::pool::PoolVariant::Curve(curve) => {
            let token_out = if token_in == pool.token0 {
                pool.token1
            } else if token_in == pool.token1 {
                pool.token0
            } else {
                // If not token0/token1, check full list (Phase 13 N-token support)
                let other = curve.coins.iter().find(|&&c| c != token_in);
                match other {
                    Some(&c) => c,
                    None => return None,
                }
            };
            
            let i = curve.coins.iter().position(|&c| c == token_in)?;
            let j = curve.coins.iter().position(|&c| c == token_out)?;
            
            let balances_u256: Vec<U256> = curve.balances.iter().map(|&b| U256::from(b)).collect();
            
            // Use generalized stableswap math
            let d = stableswap_get_d_n(&balances_u256, U256::from(curve.a * 2))?; // Conservative Ann
            let x_new = balances_u256[i].checked_add(amount_in)?;
            let y_new = stableswap_get_y_n(&balances_u256, i, j, x_new, d, U256::from(curve.a * 2))?;
            
            if balances_u256[j] <= y_new { return None; }
            let dy_gross = balances_u256[j] - y_new;
            let fee_amt = dy_gross.checked_mul(U256::from(curve.fee))? / U256::from(10_000u32);
            let dy = dy_gross.saturating_sub(fee_amt);
            
            if dy.is_zero() { return None; }

            let mid_price = u256_to_f64(balances_u256[j]) / u256_to_f64(balances_u256[i]);
            let exec_price = u256_to_f64(dy) / u256_to_f64(amount_in);
            
            Some(ImpactResult {
                amount_out: dy,
                execution_price: exec_price,
                mid_price,
                price_impact_pct: (1.0 - exec_price / mid_price.max(1e-18)) * 100.0,
            })
        }
        crate::state::pool::PoolVariant::FluidDex(fluid) => {
            let (reserve_in, reserve_out) = if pool.token0 == token_in {
                (U256::from(fluid.reserve0), U256::from(fluid.reserve1))
            } else {
                (U256::from(fluid.reserve1), U256::from(fluid.reserve0))
            };
            compute_v2_impact(reserve_in, reserve_out, amount_in, fluid.fee)
        }
        crate::state::pool::PoolVariant::BalancerV2(bal) => {
            let token_out = if token_in == pool.token0 {
                pool.token1
            } else if token_in == pool.token1 {
                pool.token0
            } else {
                return None;
            };
            let i = bal.tokens.iter().position(|&t| t == token_in)?;
            let j = bal.tokens.iter().position(|&t| t == token_out)?;
            let reserve_in_raw = *bal.balances.get(i)?;
            let reserve_out_raw = *bal.balances.get(j)?;
            let reserve_in = U256::from(reserve_in_raw);
            let reserve_out = U256::from(reserve_out_raw);

            match &bal.pool_type {
                crate::state::pool::BalancerPoolType::Stable
                | crate::state::pool::BalancerPoolType::MetaStable
                | crate::state::pool::BalancerPoolType::ComposableStable => {
                    // Balancer AMP_PRECISION = 1000; effective A = amp / 1000.
                    // Use stored amp, or fall back to type-specific conservative defaults.
                    let effective_amp_raw: u128 = if bal.amp > 0 {
                        bal.amp as u128 / 1000
                    } else {
                        match &bal.pool_type {
                            crate::state::pool::BalancerPoolType::MetaStable => 500,
                            _ => 200,  // conservative default for Stable / ComposableStable
                        }
                    };
                    compute_stableswap_impact(U256::from(reserve_in_raw), U256::from(reserve_out_raw), amount_in, effective_amp_raw, bal.swap_fee)
                        .or_else(|| compute_v2_impact(reserve_in, reserve_out, amount_in, bal.swap_fee))
                }
                crate::state::pool::BalancerPoolType::Weighted => {
                    compute_v2_impact(reserve_in, reserve_out, amount_in, bal.swap_fee)
                }
            }
        }
        crate::state::pool::PoolVariant::Dodo(dodo) => {
            let (reserve_in, reserve_out) = if token_in == dodo.base_token {
                (
                    U256::from(dodo.base_reserve),
                    U256::from(dodo.quote_reserve),
                )
            } else {
                (
                    U256::from(dodo.quote_reserve),
                    U256::from(dodo.base_reserve),
                )
            };
            compute_v2_impact(reserve_in, reserve_out, amount_in, dodo.fee_bps)
        }
        crate::state::pool::PoolVariant::Maverick(mav) => {
            let zero_for_one = pool.token0 == token_in;
            crate::pricing::maverick::compute_maverick_impact(
                mav.sqrt_price_64x64,
                mav.liquidity,
                amount_in,
                zero_for_one,
                mav.fee,
            )
        }
        crate::state::pool::PoolVariant::AaveV3(aave) => {
            // Aave V3 "swap" is effectively borrowing. 
            // Execution price is 1.0 (assuming same asset or pegged), 
            // but we cap output by available liquidity.
            if amount_in.to::<u128>() > aave.available_liquidity {
                return None;
            }
            let fee_bps = aave.borrow_rate_bps; // Use borrow rate as "fee"
            let amount_out = amount_in.saturating_mul(U256::from(10_000 - fee_bps)) / U256::from(10_000);
            
            Some(ImpactResult {
                amount_out,
                execution_price: 1.0 - (fee_bps as f64 / 10_000.0),
                mid_price: 1.0,
                price_impact_pct: 0.0,
            })
        }
        crate::state::pool::PoolVariant::MakerPSM(psm) => {
            // Maker PSM is peg token <-> base token (e.g. USDC <-> DAI)
            // It has fixed fees: tin (peg -> base), tout (base -> peg)
            let is_peg_to_base = token_in == psm.peg_token;
            let fee_bps = if is_peg_to_base { psm.fee_in_bps } else { psm.fee_out_bps };
            
            if amount_in > psm.limit {
                return None;
            }
            
            let amount_out = amount_in.saturating_mul(U256::from(10_000 - fee_bps)) / U256::from(10_000);
            
            Some(ImpactResult {
                amount_out,
                execution_price: 1.0 - (fee_bps as f64 / 10_000.0),
                mid_price: 1.0,
                price_impact_pct: 0.0,
            })
        }
        crate::state::pool::PoolVariant::CurveV2(c2) => {
            // Real CryptoSwap pricing (verified 0-bps vs on-chain get_dy). Requires
            // the gamma params to be populated; skip otherwise (no phantom x*y=k).
            let i = c2.coins.iter().position(|&t| t == token_in)?;
            // Output coin: the other coin in a 2-coin pool, else the first non-input coin.
            let j = (0..c2.coins.len()).find(|&k| k != i)?;
            if c2.gamma.is_zero() || c2.a == 0 || c2.precisions.len() != c2.balances.len() {
                return None;
            }
            let dy = crate::pricing::curve_v2::compute_curve_v2_get_dy(
                &c2.balances,
                &c2.precisions,
                &c2.price_oracle,
                U256::from(c2.a),
                c2.gamma,
                c2.mid_fee as u64,
                c2.out_fee as u64,
                c2.fee_gamma,
                i,
                j,
                amount_in,
            )?;
            if dy.is_zero() { return None; }
            let bal_in = c2.balances.get(i).copied().unwrap_or(0);
            let mid = if bal_in > 0 { c2.balances.get(j).copied().unwrap_or(0) as f64 / bal_in as f64 } else { 0.0 };
            Some(ImpactResult {
                amount_out: dy,
                execution_price: 0.0,
                mid_price: mid,
                price_impact_pct: 0.0,
            })
        }
        crate::state::pool::PoolVariant::CowSwapSettlement(_) => {
            // CowSwap is a settlement trigger, not a swap pool for atomic arb.
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_zero_impact_small_trade() {
        // 1 ETH swap in 1000 ETH pool -> ~0.1% impact
        let reserve_in = U256::from(1000u128 * 10u128.pow(18));
        let reserve_out = U256::from(1000u128 * 10u128.pow(18));
        let amount_in = U256::from(1u128 * 10u128.pow(18));
        let fee_bps = 30; // 0.3%

        let result = compute_v2_impact(reserve_in, reserve_out, amount_in, fee_bps).unwrap();

        assert!(
            result.price_impact_pct < 0.2,
            "Small trade should have <0.2% impact"
        );
    }

    #[test]
    fn test_high_impact_large_trade() {
        // 100 ETH swap in 1000 ETH pool -> ~5% impact
        let reserve_in = U256::from(1000u128 * 10u128.pow(18));
        let reserve_out = U256::from(1000u128 * 10u128.pow(18));
        let amount_in = U256::from(100u128 * 10u128.pow(18));
        let fee_bps = 30;

        let result = compute_v2_impact(reserve_in, reserve_out, amount_in, fee_bps).unwrap();

        assert!(
            result.price_impact_pct > 3.0,
            "Large trade should have >3% impact"
        );
    }

    #[test]
    fn test_zero_reserves_returns_none() {
        let result = compute_v2_impact(U256::ZERO, U256::from(1000), U256::from(1), 30);
        assert!(result.is_none(), "Zero reserve should return None");
    }

    #[test]
    fn captured_v3_quote_needs_hydrated_ticks_across_spacing_boundary() {
        // Safe-paper corpus at block 26,437,180. The 10-tick spacing boundary
        // at -193780 is uninitialized; the next initialized tick is -193630.
        // This input crosses the spacing boundary but stops before that tick.
        let mut pool = UniswapV3Pool {
            sqrt_price_x96: U256::from(4_910_003_877_240_148_784_499_419u128),
            liquidity: 6_386_742_147_734_543,
            tick: -193_786,
            fee: 500,
            factory: None,
            real_reserve0: None,
            real_reserve1: None,
            ticks: Vec::new(),
        };
        let amount_in = U256::from(177_995_967u64);

        // Without an initialized-tick window, the conservative single-range
        // fallback fails closed at the spacing boundary.
        assert!(compute_v3_impact(&pool, amount_in, false, 500).is_none());

        // Same-block hydration supplies the next actual initialized tick, so
        // the exact walker can prove the full input is consumed before crossing it.
        pool.ticks = vec![(-193_630, 284_358_095_583_233)];
        let quote = compute_v3_impact(&pool, amount_in, false, 500)
            .expect("hydrated exact tick window should quote the complete input");
        assert!(quote.amount_out > U256::ZERO);
        assert_eq!(quote.ticks_crossed, 0);
        assert_eq!(quote.new_liquidity, pool.liquidity);
    }

    #[test]
    fn captured_v3_quote_needs_directional_bitmap_expansion_for_distant_tick() {
        // Safe-paper corpus at block 26,439,979. The three bitmap words around
        // current tick -32268 are empty; the nearest initialized zero-for-one
        // tick is -887200. The captured input ends near tick -34340, so the
        // far tick is enough to prove the full input is consumed first.
        let mut pool = UniswapV3Pool {
            sqrt_price_x96: U256::from(15_784_520_693_392_678_342_895_133_329u128),
            liquidity: 23_562_124_963_642_480_973_677_790u128,
            tick: -32_268,
            fee: 10_000,
            factory: None,
            real_reserve0: None,
            real_reserve1: None,
            ticks: Vec::new(),
        };
        let amount_in = U256::from_str_radix("13039205067861513021508625", 10).unwrap();

        assert!(compute_v3_impact(&pool, amount_in, true, 100).is_none());

        let liquidity_net = i128::from_str_radix("137d795a8bf07c5f9984de", 16).unwrap();
        pool.ticks = vec![(-887_200, liquidity_net)];
        let quote = compute_v3_impact(&pool, amount_in, true, 100)
            .expect("same-block distant initialized tick should bound the exact walk");
        assert!(quote.amount_out > U256::ZERO);
        assert_eq!(quote.ticks_crossed, 0);
        assert_eq!(quote.new_liquidity, pool.liquidity);
    }

    #[test]
    fn captured_v3_quote_fails_closed_when_last_lower_tick_removes_all_liquidity() {
        // Safe-paper corpus at block 26,440,162. A pinned read of bitmap words
        // -4 through -18 found no initialized tick below -194200; that tick's
        // liquidityNet equals the active liquidity, so zero-for-one exhausts
        // this pool's liquidity before consuming the captured exact input.
        let liquidity = 6_282_859_873_865u128;
        let pool = UniswapV3Pool {
            sqrt_price_x96: U256::from_str_radix("4893002890678281771039538", 10).unwrap(),
            liquidity,
            tick: -193_856,
            fee: 10_000,
            factory: None,
            real_reserve0: None,
            real_reserve1: None,
            ticks: vec![(-194_200, liquidity as i128)],
        };
        let amount_in = U256::from_str_radix("26053020865240446", 10).unwrap();

        assert!(compute_v3_impact(&pool, amount_in, true, 10_000).is_none());
    }

    #[test]
    fn captured_v3_single_tick_fallback_failures_with_pinned_nearest_ticks() {
        // 2026-11-18 safe-paper capture at parent block 26,442,631. Each pool
        // failed with the empty-tick fallback. Same-parent tickBitmap/ticks
        // reads supplied the nearest initialized tick below. This test first
        // preserves the fail-closed fallback result, then asserts whether that
        // verified tick is enough to complete each captured exact input.
        let fixtures: &[(&str, u32, i32, &str, u128, i32, i128, bool, &[&str])] = &[
            (
                "0x60594a405d53811d3bc4766596efd80fd545a270",
                500,
                -74719,
                "1890013412505200251659826585",
                13880751068512527870679,
                -74660,
                -52562568433602306662,
                false,
                &["281000651464290788", "283294575248140813"],
            ),
            (
                "0x7cb85f75e61226060453a997a7733f76707df337",
                500,
                -193983,
                "4861881150997706891431630",
                6386742147734543,
                -193630,
                284358095583233,
                false,
                &["99423455"],
            ),
            (
                "0x84f0bde4a5e023b022f2d2c1ae5b5b7884a4bb7e",
                100,
                9,
                "79263842647960138871594014682",
                164214725570176,
                1,
                164214532672503,
                true,
                &["87802509", "175604930"],
            ),
            (
                "0x8a7e585048bda875e64024118c506b14f78166dd",
                3000,
                7576,
                "115715740410810081974198012673",
                82457590138735196182,
                7680,
                -1278917742078859994,
                false,
                &["282666254387848881"],
            ),
            (
                "0x97944213d2caeea773da1c9b11b0525f25b749cc",
                3000,
                35752,
                "473354088455569365245175803902",
                68833020369150670672,
                36540,
                -68833020369150670672,
                false,
                &["284139196000124375"],
            ),
            (
                "0x9aac67deef711d438ad711ae495b8cb43a6ee1a8",
                3000,
                -9559,
                "49126857914653524790342693292",
                8747388627445748913649594,
                -3360,
                -8747388079926675182536393,
                false,
                &["87459901272298839037", "174914022055874272827"],
            ),
            (
                "0x9f178e86e42ddf2379cb3d2acf9ed67a1ed2550a",
                3000,
                -5637,
                "59771214546988926328219311011",
                24952753647244750965906,
                -6480,
                9969733421274094210,
                true,
                &[
                    "16938990342377885241",
                    "33876875453807258888",
                    "9691898527024046353",
                    "19382539938690894654",
                    "19382417006424809063",
                ],
            ),
            (
                "0xac5a2c404ebba22a869998089ac7893ff4e1f0a7",
                3000,
                -254289,
                "238420633110365163477362",
                82776664803822373,
                -254220,
                -1882190055223264,
                false,
                &["175020030"],
            ),
            (
                "0xd6993e525fadb23971a20bbb057af9841eae076f",
                10000,
                16448,
                "180317576667424221123630999014",
                35449740097607644630344,
                18000,
                6846984558325644031087,
                false,
                &["248678625703186558199"],
            ),
            (
                "0xe931b03260b2854e77e8da8378a1bc017b13cb97",
                10000,
                -101930,
                "484855962413369283226533620",
                1115010856299227770351,
                -103000,
                125760667012487894729,
                true,
                &["1302311748775524302350"],
            ),
        ];

        for (
            address,
            fee,
            tick,
            sqrt,
            liquidity,
            nearest_tick,
            liquidity_net,
            zero_for_one,
            inputs,
        ) in fixtures
        {
            let pool = UniswapV3Pool {
                sqrt_price_x96: U256::from_str_radix(sqrt, 10).unwrap(),
                liquidity: *liquidity,
                tick: *tick,
                fee: *fee,
                factory: None,
                real_reserve0: None,
                real_reserve1: None,
                ticks: Vec::new(),
            };
            for input in *inputs {
                let amount_in = U256::from_str_radix(input, 10).unwrap();
                assert!(
                    compute_v3_impact(&pool, amount_in, *zero_for_one, *fee).is_none(),
                    "{address} empty-tick capture must stay fail-closed for input {input}"
                );
                let mut hydrated = pool.clone();
                hydrated.ticks = vec![(*nearest_tick, *liquidity_net)];
                let quote = compute_v3_impact(&hydrated, amount_in, *zero_for_one, *fee);
                assert!(
                    quote.is_some(),
                    "{address} same-parent nearest tick {nearest_tick} should quote full input {input}"
                );
            }
        }
    }

    #[test]
    fn captured_v3_zero_for_one_quotes_match_after_directional_tick_hydration() {
        // The same-parent route corpus had two larger inputs on this pool in
        // the opposite direction from its small input. Its single-tick
        // fallback rejected both. Supplying the same-parent nearest lower
        // initialized tick makes exact local output match pinned QuoterV2.
        let mut pool = UniswapV3Pool {
            sqrt_price_x96: U256::from_str_radix("4861881150997706891431630", 10).unwrap(),
            liquidity: 6_386_742_147_734_543,
            tick: -193_983,
            fee: 500,
            factory: None,
            real_reserve0: None,
            real_reserve1: None,
            ticks: Vec::new(),
        };
        let cases = [
            ("66217602293790379", 249_074_731u64),
            ("131092975973202960", 492_793_896u64),
        ];

        for (input, expected_output) in cases {
            let amount_in = U256::from_str_radix(input, 10).unwrap();
            pool.ticks.clear();
            assert!(compute_v3_impact(&pool, amount_in, true, 500).is_none());

            pool.ticks = vec![(-194_430, 6_301_553_792_422_168)];
            let quote = compute_v3_impact(&pool, amount_in, true, 500)
                .expect("same-parent nearest initialized tick must consume the full captured input");
            assert_eq!(quote.amount_out, U256::from(expected_output));
        }
    }
}
