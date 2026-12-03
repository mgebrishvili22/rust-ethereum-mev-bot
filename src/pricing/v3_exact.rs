//! Exact Uniswap V3 swap math — faithful port of the V3 Core swap loop (TickMath +
//! SqrtPriceMath + SwapMath + tick crossing). Replaces the single-tick approximation in
//! impact.rs (which assumed constant liquidity → wrong output on tick-crossing swaps →
//! missed ~64% of arbs that involve V3/V4). MUST be fork-verified vs on-chain QuoterV2
//! (see bin/v3_exact_verify.rs) before wiring into pricing.
//!
//! All math is integer-exact (U256/U512), matching Solidity rounding.

use alloy::primitives::{U256, U512};

const MIN_TICK: i32 = -887272;
const MAX_TICK: i32 = 887272;
/// Q96 = 2^96
fn q96() -> U256 { U256::from(1u128) << 96 }

/// 512-bit mulDiv: floor(a*b/denom). Solidity FullMath.mulDiv (rounding down).
fn mul_div(a: U256, b: U256, denom: U256) -> U256 {
    if denom.is_zero() { return U256::ZERO; }
    let prod = U512::from(a) * U512::from(b);
    let res = prod / U512::from(denom);
    U256::from(res) // result fits in 256 by V3 invariants
}
/// ceil(a*b/denom)
fn mul_div_round_up(a: U256, b: U256, denom: U256) -> U256 {
    let r = mul_div(a, b, denom);
    let prod = U512::from(a) * U512::from(b);
    if (prod % U512::from(denom)) > U512::ZERO { r + U256::from(1u8) } else { r }
}

/// TickMath.getSqrtRatioAtTick — sqrtPriceX96 for a tick (the magic-constant bit trick).
pub fn get_sqrt_ratio_at_tick(tick: i32) -> U256 {
    let abs_tick = tick.unsigned_abs() as u128;
    // ratio in Q128.128
    let mut ratio: U256 = if abs_tick & 0x1 != 0 {
        U256::from_str_radix("fffcb933bd6fad37aa2d162d1a594001", 16).unwrap()
    } else {
        U256::from(1u128) << 128
    };
    let muls: [(u128, &str); 19] = [
        (0x2, "fff97272373d413259a46990580e213a"),
        (0x4, "fff2e50f5f656932ef12357cf3c7fdcc"),
        (0x8, "ffe5caca7e10e4e61c3624eaa0941cd0"),
        (0x10, "ffcb9843d60f6159c9db58835c926644"),
        (0x20, "ff973b41fa98c081472e6896dfb254c0"),
        (0x40, "ff2ea16466c96a3843ec78b326b52861"),
        (0x80, "fe5dee046a99a2a811c461f1969c3053"),
        (0x100, "fcbe86c7900a88aedcffc83b479aa3a4"),
        (0x200, "f987a7253ac413176f2b074cf7815e54"),
        (0x400, "f3392b0822b70005940c7a398e4b70f3"),
        (0x800, "e7159475a2c29b7443b29c7fa6e889d9"),
        (0x1000, "d097f3bdfd2022b8845ad8f792aa5825"),
        (0x2000, "a9f746462d870fdf8a65dc1f90e061e5"),
        (0x4000, "70d869a156d2a1b890bb3df62baf32f7"),
        (0x8000, "31be135f97d08fd981231505542fcfa6"),
        (0x10000, "9aa508b5b7a84e1c677de54f3e99bc9"),
        (0x20000, "5d6af8dedb81196699c329225ee604"),
        (0x40000, "2216e584f5fa1ea926041bedfe98"),
        (0x80000, "48a170391f7dc42444e8fa2"),
    ];
    for (bit, hexc) in muls.iter() {
        if abs_tick & bit != 0 {
            let c = U256::from_str_radix(hexc, 16).unwrap();
            ratio = (ratio * c) >> 128;
        }
    }
    if tick > 0 {
        ratio = U256::MAX / ratio;
    }
    // sqrtPriceX96 = (ratio >> 32) rounded up if remainder
    let shifted: U256 = ratio >> 32usize;
    let rem: U256 = ratio - (shifted << 32usize);
    if rem.is_zero() { shifted } else { shifted + U256::from(1u8) }
}

/// TickMath.getTickAtSqrtRatio — inverse (binary-search fallback for exactness within range).
/// We use a binary search over [MIN_TICK, MAX_TICK] which is exact to 1 tick (V3 stores tick
/// such that getSqrtRatioAtTick(tick) <= sqrt < getSqrtRatioAtTick(tick+1)).
pub fn get_tick_at_sqrt_ratio(sqrt_price_x96: U256) -> i32 {
    let mut lo = MIN_TICK;
    let mut hi = MAX_TICK;
    while lo < hi {
        let mid = lo + (hi - lo + 1) / 2;
        if get_sqrt_ratio_at_tick(mid) <= sqrt_price_x96 { lo = mid; } else { hi = mid - 1; }
    }
    lo
}

/// SqrtPriceMath.getAmount0Delta (roundUp) between two sqrt prices for a given liquidity.
fn get_amount0_delta(mut a: U256, mut b: U256, liquidity: u128, round_up: bool) -> U256 {
    if a > b { std::mem::swap(&mut a, &mut b); }
    if a.is_zero() { return U256::ZERO; }
    let l = U256::from(liquidity);
    let num1 = l << 96;
    let num2 = b - a;
    if round_up {
        let t = mul_div_round_up(num1, num2, b);
        mul_div_round_up(t, U256::from(1u8), a) // == ceil(t / a)
    } else {
        let t = mul_div(num1, num2, b);
        t / a
    }
}

/// SqrtPriceMath.getAmount1Delta.
fn get_amount1_delta(mut a: U256, mut b: U256, liquidity: u128, round_up: bool) -> U256 {
    if a > b { std::mem::swap(&mut a, &mut b); }
    let l = U256::from(liquidity);
    let diff = b - a;
    if round_up { mul_div_round_up(l, diff, q96()) } else { mul_div(l, diff, q96()) }
}

/// SqrtPriceMath.getNextSqrtPriceFromInput (amountIn added). zeroForOne → token0 in.
fn get_next_sqrt_price_from_input(sqrt: U256, liquidity: u128, amount_in: U256, zero_for_one: bool) -> U256 {
    let l = U256::from(liquidity);
    if zero_for_one {
        // from amount0 rounding up: liquidity*sqrt / (liquidity + amount*sqrt/Q96)... use the
        // numerator form: (L*Q96*sqrt) / (L*Q96 + amount*sqrt)
        let numerator = l << 96;
        let product = amount_in * sqrt;
        let denom = numerator + product;
        mul_div_round_up(numerator, sqrt, denom)
    } else {
        // from amount1 rounding down: sqrt + amount*Q96/L
        let quotient = mul_div(amount_in, q96(), l);
        sqrt + quotient
    }
}

/// SwapMath.computeSwapStep → (sqrtPriceNext, amountIn(consumed, incl fee handled outside),
/// amountOut, feeAmount). exactIn only (we only price exact-input arbs).
fn compute_swap_step(
    sqrt_current: U256,
    sqrt_target: U256,
    liquidity: u128,
    amount_remaining: U256,
    fee_pips: u32,
) -> (U256, U256, U256, U256) {
    let zero_for_one = sqrt_current >= sqrt_target;
    let fee = U256::from(fee_pips);
    let one_e6 = U256::from(1_000_000u32);

    // amountRemainingLessFee = amountRemaining * (1e6 - fee) / 1e6
    let amount_remaining_less_fee = mul_div(amount_remaining, one_e6 - fee, one_e6);
    let amount_in_to_target = if zero_for_one {
        get_amount0_delta(sqrt_target, sqrt_current, liquidity, true)
    } else {
        get_amount1_delta(sqrt_current, sqrt_target, liquidity, true)
    };

    let (sqrt_next, amount_in, amount_out);
    if amount_remaining_less_fee >= amount_in_to_target {
        // reaches the target tick boundary
        sqrt_next = sqrt_target;
        amount_in = amount_in_to_target;
    } else {
        // partial: price moves within the tick range
        sqrt_next = get_next_sqrt_price_from_input(sqrt_current, liquidity, amount_remaining_less_fee, zero_for_one);
        amount_in = if zero_for_one {
            get_amount0_delta(sqrt_next, sqrt_current, liquidity, true)
        } else {
            get_amount1_delta(sqrt_current, sqrt_next, liquidity, true)
        };
    }
    amount_out = if zero_for_one {
        get_amount1_delta(sqrt_next, sqrt_current, liquidity, false)
    } else {
        get_amount0_delta(sqrt_current, sqrt_next, liquidity, false)
    };

    // feeAmount: if not reaching target and exactIn, fee = amountRemaining - amountIn; else
    // fee = amountIn * fee / (1e6 - fee) rounded up.
    let fee_amount = if sqrt_next != sqrt_target {
        amount_remaining - amount_in
    } else {
        mul_div_round_up(amount_in, fee, one_e6 - fee)
    };
    (sqrt_next, amount_in, amount_out, fee_amount)
}

/// One initialized tick: tick index + liquidityNet (signed, as stored in V3 `ticks(tick)`).
#[derive(Clone, Copy, Debug)]
pub struct TickData {
    pub tick: i32,
    pub liquidity_net: i128,
}

#[derive(Clone, Copy, Debug)]
pub struct ExactSwapQuote {
    pub amount_out: U256,
    pub sqrt_price_x96: U256,
    pub tick: i32,
    pub liquidity: u128,
    pub initialized_ticks_crossed: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExactSwapFailure {
    ZeroLiquidity,
    InvalidSqrtPrice,
    ZeroAmountIn,
    InvalidFee,
    InvalidTickSpacing,
    InvalidCurrentTick,
    InvalidTickWindow,
    TickWindowExhausted,
    LiquidityExhausted,
    PriceLimitReached,
    ArithmeticOverflowOrUnderflow,
    IterationLimit,
    NoProgress,
    InputNotFullyConsumed,
    ZeroOutput,
}

impl ExactSwapFailure {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ZeroLiquidity => "zero_active_liquidity",
            Self::InvalidSqrtPrice => "invalid_sqrt_price",
            Self::ZeroAmountIn => "zero_amount_in",
            Self::InvalidFee => "invalid_fee",
            Self::InvalidTickSpacing => "invalid_tick_spacing",
            Self::InvalidCurrentTick => "invalid_current_tick",
            Self::InvalidTickWindow => "invalid_initialized_tick_window",
            Self::TickWindowExhausted => "initialized_tick_window_exhausted",
            Self::LiquidityExhausted => "liquidity_exhausted_at_initialized_tick",
            Self::PriceLimitReached => "price_limit_reached_before_full_input",
            Self::ArithmeticOverflowOrUnderflow => "arithmetic_overflow_or_underflow",
            Self::IterationLimit => "tick_walk_iteration_limit",
            Self::NoProgress => "tick_walk_no_progress",
            Self::InputNotFullyConsumed => "input_not_fully_consumed",
            Self::ZeroOutput => "zero_output",
        }
    }
}

/// EXACT V3 exact-input swap, walking ticks like the V3 Core swap loop.
/// `ticks` = initialized ticks sorted ascending by tick index (with liquidityNet).
/// Returns a quote only when the complete input is consumed using the supplied
/// initialized-tick window. An incomplete window must never be treated as if a
/// partial fill were the output for the full exact-input amount.
pub fn swap_exact_input(
    sqrt_price_x96: U256,
    liquidity: u128,
    current_tick: i32,
    fee_pips: u32,
    tick_spacing: i32,
    ticks: &[TickData],
    amount_in: U256,
    zero_for_one: bool,
) -> Option<ExactSwapQuote> {
    swap_exact_input_detailed(
        sqrt_price_x96,
        liquidity,
        current_tick,
        fee_pips,
        tick_spacing,
        ticks,
        amount_in,
        zero_for_one,
    )
    .ok()
}

/// Detailed form used by route diagnostics. Pricing callers can keep using
/// `swap_exact_input`; both paths share the same fail-closed swap walk.
pub fn swap_exact_input_detailed(
    sqrt_price_x96: U256,
    liquidity: u128,
    current_tick: i32,
    fee_pips: u32,
    tick_spacing: i32,
    ticks: &[TickData],
    amount_in: U256,
    zero_for_one: bool,
) -> Result<ExactSwapQuote, ExactSwapFailure> {
    if liquidity == 0 {
        return Err(ExactSwapFailure::ZeroLiquidity);
    }
    if sqrt_price_x96.is_zero() {
        return Err(ExactSwapFailure::InvalidSqrtPrice);
    }
    if amount_in.is_zero() {
        return Err(ExactSwapFailure::ZeroAmountIn);
    }
    if fee_pips >= 1_000_000 {
        return Err(ExactSwapFailure::InvalidFee);
    }
    if tick_spacing <= 0 {
        return Err(ExactSwapFailure::InvalidTickSpacing);
    }
    if !(-887_272..=887_272).contains(&current_tick) {
        return Err(ExactSwapFailure::InvalidCurrentTick);
    }
    if ticks.iter().any(|tick| {
        !(-887_272..=887_272).contains(&tick.tick) || tick.tick % tick_spacing != 0
    }) || ticks.windows(2).any(|pair| pair[0].tick >= pair[1].tick)
    {
        return Err(ExactSwapFailure::InvalidTickWindow);
    }
    let sqrt_limit = if zero_for_one {
        get_sqrt_ratio_at_tick(MIN_TICK) + U256::from(1u8)
    } else {
        get_sqrt_ratio_at_tick(MAX_TICK) - U256::from(1u8)
    };

    let mut amount_remaining = amount_in;
    let mut amount_out_total = U256::ZERO;
    let mut sqrt = sqrt_price_x96;
    let mut tick = current_tick;
    let mut liq = liquidity;
    let mut guard = 0u32;
    let mut initialized_ticks_crossed = 0u32;

    while amount_remaining > U256::ZERO && sqrt != sqrt_limit {
        guard += 1;
        if guard > 256 {
            return Err(ExactSwapFailure::IterationLimit);
        }

        // next initialized tick in the swap direction
        let next_tick_opt = if zero_for_one {
            ticks.iter().rev().find(|t| t.tick < tick).map(|t| t.tick)
        } else {
            ticks.iter().find(|t| t.tick > tick).map(|t| t.tick)
        };
        // A missing next initialized tick means this snapshot does not cover
        // the remaining swap. Refuse the quote instead of returning a partial fill.
        let tick_next = match next_tick_opt {
            Some(t) => t.clamp(MIN_TICK, MAX_TICK),
            None => return Err(ExactSwapFailure::TickWindowExhausted),
        };
        let sqrt_next_tick = get_sqrt_ratio_at_tick(tick_next);
        // clamp target to the price limit
        let sqrt_target = if zero_for_one {
            if sqrt_next_tick < sqrt_limit { sqrt_limit } else { sqrt_next_tick }
        } else {
            if sqrt_next_tick > sqrt_limit { sqrt_limit } else { sqrt_next_tick }
        };

        let (sqrt_after, amount_in_step, amount_out_step, fee_step) =
            compute_swap_step(sqrt, sqrt_target, liq, amount_remaining, fee_pips);

        let consumed = amount_in_step
            .checked_add(fee_step)
            .ok_or(ExactSwapFailure::ArithmeticOverflowOrUnderflow)?;
        if consumed.is_zero() && sqrt_after == sqrt {
            return Err(ExactSwapFailure::NoProgress);
        }
        amount_remaining = amount_remaining
            .checked_sub(consumed)
            .ok_or(ExactSwapFailure::ArithmeticOverflowOrUnderflow)?;
        amount_out_total = amount_out_total
            .checked_add(amount_out_step)
            .ok_or(ExactSwapFailure::ArithmeticOverflowOrUnderflow)?;
        sqrt = sqrt_after;

        if sqrt == sqrt_next_tick {
            // crossed an initialized tick → apply liquidityNet
            if let Some(td) = ticks.iter().find(|t| t.tick == tick_next) {
                let net = if zero_for_one {
                    td.liquidity_net
                        .checked_neg()
                        .ok_or(ExactSwapFailure::ArithmeticOverflowOrUnderflow)?
                } else {
                    td.liquidity_net
                };
                liq = if net >= 0 {
                    liq.checked_add(net as u128)
                        .ok_or(ExactSwapFailure::ArithmeticOverflowOrUnderflow)?
                } else {
                    liq.checked_sub(net.unsigned_abs())
                        .ok_or(ExactSwapFailure::ArithmeticOverflowOrUnderflow)?
                };
                if liq == 0 && !amount_remaining.is_zero() {
                    return Err(ExactSwapFailure::LiquidityExhausted);
                }
            }
            initialized_ticks_crossed = initialized_ticks_crossed.saturating_add(1);
            tick = if zero_for_one { tick_next - 1 } else { tick_next };
        } else {
            tick = get_tick_at_sqrt_ratio(sqrt);
            break; // price didn't reach next tick → swap fully consumed within this range
        }
    }
    if !amount_remaining.is_zero() && sqrt == sqrt_limit {
        return Err(ExactSwapFailure::PriceLimitReached);
    }
    if !amount_remaining.is_zero() {
        return Err(ExactSwapFailure::InputNotFullyConsumed);
    }
    if amount_out_total.is_zero() {
        return Err(ExactSwapFailure::ZeroOutput);
    }
    Ok(ExactSwapQuote {
            amount_out: amount_out_total,
            sqrt_price_x96: sqrt,
            tick,
            liquidity: liq,
            initialized_ticks_crossed,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_quote_reports_missing_tick_window() {
        let err = swap_exact_input_detailed(
            q96(),
            1_000_000,
            0,
            3_000,
            60,
            &[],
            U256::from(1_000u64),
            true,
        )
        .unwrap_err();

        assert_eq!(err, ExactSwapFailure::TickWindowExhausted);
        assert_eq!(err.as_str(), "initialized_tick_window_exhausted");
    }

    #[test]
    fn exact_quote_reports_liquidity_exhaustion_at_tick() {
        let ticks = [TickData {
            tick: -1,
            liquidity_net: 1,
        }];
        let err = swap_exact_input_detailed(
            q96(),
            1,
            0,
            0,
            1,
            &ticks,
            U256::from(1_000_000u64),
            true,
        )
        .unwrap_err();

        assert_eq!(err, ExactSwapFailure::LiquidityExhausted);
    }

    #[test]
    fn exact_quote_reports_invalid_tick_snapshot() {
        let ticks = [TickData {
            tick: -1,
            liquidity_net: 0,
        }];
        let err = swap_exact_input_detailed(
            q96(),
            1_000_000,
            0,
            3_000,
            10,
            &ticks,
            U256::from(1_000u64),
            true,
        )
        .unwrap_err();

        assert_eq!(err, ExactSwapFailure::InvalidTickWindow);
    }
}

