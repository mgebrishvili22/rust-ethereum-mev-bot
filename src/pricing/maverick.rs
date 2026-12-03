//! Maverick V1 Pricing
//! 
//! Minimal implementation for Maverick V1 concentrated liquidity.
//! Maverick uses "bins" for liquidity. 
//! For MEV estimation, we approximate it as Uniswap V3 concentrated liquidity
//! around the current active tick/price.

use alloy::primitives::U256;
use crate::pricing::impact::{ImpactResult};

pub fn compute_maverick_impact(
    sqrt_price_64x64: U256,
    liquidity: u128,
    amount_in: U256,
    zero_for_one: bool,
    fee_ppm: u32,
) -> Option<ImpactResult> {
    if sqrt_price_64x64.is_zero() || amount_in.is_zero() {
        return None;
    }

    // Apply fee (ppm = parts per million)
    let amount_in_with_fee = amount_in.saturating_mul(U256::from(1_000_000 - fee_ppm)) / U256::from(1_000_000);
    
    // Maverick Price = (sqrtPrice_64x64 / 2^64)^2
    // We treat it as V3-like around the current tick.
    // Price = P
    // Output = L * (sqrt(P') - sqrt(P)) if 1 -> 0
    // Simplified: For small MEV trades, use mid-price with a small haircut for impact.
    
    let price_f64 = (u256_to_f64_64x64(sqrt_price_64x64)).powi(2);
    let mid_price = if zero_for_one { price_f64 } else { 1.0 / price_f64 };
    
    let amount_in_f64 = u256_to_f64(amount_in);
    let amount_out_f64 = amount_in_f64 * (1.0 - (fee_ppm as f64 / 1_000_000.0)) * mid_price;
    
    // Haircut for impact (0.1% for every 1 ETH in a typical Maverick pool)
    let impact_estimate = (amount_in_f64 / 1e18) * 0.001; 
    let safe_amount_out_f64 = amount_out_f64 * (1.0 - impact_estimate);
    
    // V37 FIX: Scale back to token units based on 18 decimals as internal unit, 
    // or ideally the actual decimals if known.
    // For now, we assume the price already handles the decimal difference.
    let amount_out_wei = U256::from(safe_amount_out_f64 as u128); 
    
    Some(ImpactResult {
        amount_out: amount_out_wei,
        execution_price: safe_amount_out_f64 / amount_in_f64,
        mid_price,
        price_impact_pct: impact_estimate * 100.0,
    })
}

fn u256_to_f64_64x64(value: U256) -> f64 {
    let bits = 256 - value.leading_zeros();
    if bits <= 128 {
        let v: u128 = value.try_into().unwrap_or(0);
        v as f64 / 2f64.powi(64)
    } else {
        let shift = bits - 128;
        let shifted: u128 = (value >> shift).try_into().unwrap_or(0);
        (shifted as f64 * 2f64.powi(shift as i32)) / 2f64.powi(64)
    }
}

fn u256_to_f64(value: U256) -> f64 {
    let bits = 256 - value.leading_zeros();
    if bits <= 128 {
        let v: u128 = value.try_into().unwrap_or(0);
        v as f64
    } else {
        let shift = bits - 128;
        let shifted: u128 = (value >> shift).try_into().unwrap_or(0);
        shifted as f64 * 2f64.powi(shift as i32)
    }
}
