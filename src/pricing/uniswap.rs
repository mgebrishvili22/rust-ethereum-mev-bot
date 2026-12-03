#![allow(unused)]
use alloy::primitives::{U256, U512};

/// Uniswap V2 Constant Product Formula
/// amount_out = (amount_in * 997 * reserve_out) / (reserve_in * 1000 + amount_in * 997)
#[inline(always)]
pub fn get_amount_out(amount_in: U256, reserve_in: U256, reserve_out: U256) -> U256 {
    if amount_in.is_zero() || reserve_in.is_zero() || reserve_out.is_zero() {
        return U256::ZERO;
    }

    let amount_in_with_fee = amount_in * U256::from(997);
    let numerator = amount_in_with_fee * reserve_out;
    let denominator = (reserve_in * U256::from(1000)) + amount_in_with_fee;

    if denominator.is_zero() {
        return U256::ZERO;
    }

    let amount_out = numerator / denominator;
    
    // V42: Increase safety buffer to 1.0% (subtract 1.0%)
    // This is a high buffer to bypass local simulation failures.
    // amount_out = amount_out * 990 / 1000
    amount_out * U256::from(990) / U256::from(1000)
}

/// Uniswap V2 Get Amount In
/// amount_in = (reserve_in * amount_out * 1000) / ((reserve_out - amount_out) * 997) + 1
#[inline(always)]
pub fn get_amount_in(amount_out: U256, reserve_in: U256, reserve_out: U256) -> U256 {
    if amount_out.is_zero() || reserve_in.is_zero() || reserve_out.is_zero() || amount_out >= reserve_out {
        return U256::MAX;
    }

    let numerator = reserve_in * amount_out * U256::from(1000);
    let denominator = (reserve_out - amount_out) * U256::from(997);

    if denominator.is_zero() {
        return U256::MAX;
    }

    (numerator / denominator) + U256::from(1)
}

/// Floor `value * numerator / denominator` without requiring the intermediate
/// product to fit in U512. Used only for ratios in [0, 1].
fn checked_mul_ratio_floor(value: U512, numerator: U512, denominator: U512) -> Option<U512> {
    if denominator.is_zero() || numerator > denominator {
        return None;
    }
    let quotient = value / denominator;
    let remainder = value % denominator;
    quotient
        .checked_mul(numerator)?
        .checked_add(remainder.checked_mul(numerator)? / denominator)
}

fn integer_sqrt(value: U512) -> U512 {
    if value <= U512::from(1u8) {
        return value;
    }

    // Start at the next power of two at or above sqrt(value), so Newton's
    // iteration remains monotone decreasing without beginning at 2^256 for
    // small radicands.
    let bit_len = 512usize - value.leading_zeros();
    let initial_shift = (bit_len + 1) / 2;
    let mut estimate = U512::from(1u8) << initial_shift;
    loop {
        let next = (estimate + value / estimate) / U512::from(2u8);
        if next >= estimate {
            return estimate;
        }
        estimate = next;
    }
}

/// Candidate input maximizing `two_pool_output - input - lender_fee(input)`
/// for an oriented constant-product route A -> B -> A.
///
/// Pool fees are basis points. `lender_fee_percentage` is Balancer's 1e18-scaled
/// percentage and is bounded to its mainnet maximum (1%). The returned amount
/// is a continuous-model optimum rounded down; callers must re-quote it with
/// the exact pool implementation and apply gas, bid, slippage, and profit-floor
/// checks before using it.
pub fn get_optimal_2_hop_with_fees(
    r1_in: U256,
    r1_out: U256,
    r2_in: U256,
    r2_out: U256,
    fee1_bps: u32,
    fee2_bps: u32,
    lender_fee_percentage: U256,
) -> Option<U256> {
    const BPS_SCALE: u64 = 10_000;
    const BALANCER_FEE_SCALE: u64 = 1_000_000_000_000_000_000;
    const MAX_BALANCER_FEE: u64 = 10_000_000_000_000_000;

    if r1_in.is_zero()
        || r1_out.is_zero()
        || r2_in.is_zero()
        || r2_out.is_zero()
        || fee1_bps >= BPS_SCALE as u32
        || fee2_bps >= BPS_SCALE as u32
        || lender_fee_percentage > U256::from(MAX_BALANCER_FEE)
    {
        return None;
    }

    let to_wide = |value: U256| U512::from(value);
    let mut radicand = U512::from(1u8);
    for reserve in [r1_in, r1_out, r2_in, r2_out] {
        radicand = radicand.checked_mul(to_wide(reserve))?;
    }

    let bps_scale = U512::from(BPS_SCALE);
    let gamma1_num = U512::from(BPS_SCALE - fee1_bps as u64);
    let gamma2_num = U512::from(BPS_SCALE - fee2_bps as u64);
    radicand = checked_mul_ratio_floor(radicand, gamma1_num, bps_scale)?;
    radicand = checked_mul_ratio_floor(radicand, gamma2_num, bps_scale)?;

    let lender_scale = U512::from(BALANCER_FEE_SCALE);
    let lender_denominator = lender_scale.checked_add(to_wide(lender_fee_percentage))?;
    radicand = checked_mul_ratio_floor(radicand, lender_scale, lender_denominator)?;

    // Let D = r1_in * r2_in and B = gamma1 * (r2_in + gamma2 * r1_out).
    // The continuous optimum is (sqrt(r1_in*r1_out*r2_in*r2_out*gamma1*gamma2/lambda) - D) / B,
    // where lambda = 1 + lender_fee_rate. Keep the rational denominators
    // explicit to avoid floating-point loss near the no-arbitrage boundary.
    let sqrt_term = integer_sqrt(radicand);
    let d = to_wide(r1_in).checked_mul(to_wide(r2_in))?;
    if sqrt_term <= d {
        return None;
    }

    let b_inner = to_wide(r2_in)
        .checked_mul(bps_scale)?
        .checked_add(gamma2_num.checked_mul(to_wide(r1_out))?)?;
    let denominator = gamma1_num.checked_mul(b_inner)?;
    if denominator.is_zero() {
        return None;
    }
    let numerator = sqrt_term
        .checked_sub(d)?
        .checked_mul(U512::from(BPS_SCALE * BPS_SCALE))?;
    let input = (numerator / denominator).into_limbs();
    if input[4..].iter().any(|limb| *limb != 0) {
        return None;
    }
    let input = U256::from_limbs([input[0], input[1], input[2], input[3]]);
    (!input.is_zero()).then_some(input)
}

/// Compatibility helper for the standard 30-bps-per-pool, zero-lender-fee
/// case. `U256::ZERO` retains the original no-candidate sentinel.
#[inline(always)]
pub fn get_optimal_2_hop(r1_in: U256, r1_out: U256, r2_in: U256, r2_out: U256) -> U256 {
    get_optimal_2_hop_with_fees(r1_in, r1_out, r2_in, r2_out, 30, 30, U256::ZERO)
        .unwrap_or(U256::ZERO)
}

#[cfg(test)]
mod optimal_two_hop_tests {
    use super::*;

    const BALANCER_FEE_SCALE: u128 = 1_000_000_000_000_000_000;

    fn amount_out(amount_in: u128, reserve_in: u128, reserve_out: u128, fee_bps: u32) -> u128 {
        let amount_with_fee = amount_in * (10_000 - fee_bps as u128);
        amount_with_fee * reserve_out / (reserve_in * 10_000 + amount_with_fee)
    }

    fn balancer_fee(amount: u128, fee_percentage: u128) -> u128 {
        amount
            .saturating_mul(fee_percentage)
            .saturating_add(BALANCER_FEE_SCALE - 1)
            / BALANCER_FEE_SCALE
    }

    #[test]
    fn fee_aware_optimum_is_close_to_exact_integer_sweep() {
        let reserves = (1_000u128, 2_000u128, 1_000u128, 1_000u128);
        let lender_fee = U256::from(900_000_000_000_000u128);
        let optimum = get_optimal_2_hop_with_fees(
            U256::from(reserves.0),
            U256::from(reserves.1),
            U256::from(reserves.2),
            U256::from(reserves.3),
            30,
            50,
            lender_fee,
        )
        .expect("positive edge should produce an input candidate");
        let optimum = u128::try_from(optimum).expect("small test optimum fits u128");

        let exact_profit = |input: u128| {
            let mid = amount_out(input, reserves.0, reserves.1, 30);
            let output = amount_out(mid, reserves.2, reserves.3, 50);
            output.saturating_sub(input + balancer_fee(input, 900_000_000_000_000))
        };
        let candidate_profit = exact_profit(optimum);
        let brute_force_profit = (1..=500).map(exact_profit).max().unwrap_or_default();
        assert!(candidate_profit > 0);
        assert!(candidate_profit + 1 >= brute_force_profit);
    }

    #[test]
    fn optimum_accounts_for_lender_fee_and_no_trade_boundary() {
        let reserves = (1_000u128, 2_000u128, 1_000u128, 1_000u128);
        let zero_fee = get_optimal_2_hop_with_fees(
            U256::from(reserves.0), U256::from(reserves.1), U256::from(reserves.2),
            U256::from(reserves.3), 30, 30, U256::ZERO,
        ).unwrap();
        let lender_fee = get_optimal_2_hop_with_fees(
            U256::from(reserves.0), U256::from(reserves.1), U256::from(reserves.2),
            U256::from(reserves.3), 30, 30, U256::from(10_000_000_000_000_000u128),
        ).unwrap();
        assert!(lender_fee < zero_fee);

        assert!(get_optimal_2_hop_with_fees(
            U256::from(1_000u64), U256::from(1_000u64), U256::from(1_000u64),
            U256::from(1_000u64), 30, 30, U256::ZERO,
        ).is_none());
    }

    #[test]
    fn invalid_fee_inputs_fail_closed() {
        assert!(get_optimal_2_hop_with_fees(
            U256::from(1_000u64), U256::from(2_000u64), U256::from(1_000u64),
            U256::from(1_000u64), 10_000, 30, U256::ZERO,
        ).is_none());
        assert!(get_optimal_2_hop_with_fees(
            U256::from(1_000u64), U256::from(2_000u64), U256::from(1_000u64),
            U256::from(1_000u64), 30, 30, U256::from(10_000_000_000_000_001u128),
        ).is_none());
    }
}
