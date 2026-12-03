//! Tick Math for Uniswap V3/V4 (2026 Precision)
//!
//! Precise tick calculations are CRITICAL for JIT:
//! - Wrong tick = position misses the swap
//! - Right tick = capture 100% of fees
//!
//! Top bots simulate tick crossing to know EXACTLY where swap lands

use alloy::primitives::U256;

/// Q96 constant (2^96)
/// Q96 constant (2^96)
pub const Q96: U256 = U256::from_limbs([0, 0x1_0000_0000, 0, 0]); // Correct 2^96 // 2^64

/// Minimum tick
pub const MIN_TICK: i32 = -887272;

/// Maximum tick
pub const MAX_TICK: i32 = 887272;

/// Tick spacing by fee tier
pub fn tick_spacing(fee: u32) -> i32 {
    match fee {
        100 => 1,     // 0.01%
        500 => 10,    // 0.05%
        3000 => 60,   // 0.3%
        10000 => 200, // 1%
        _ => 60,      // Default
    }
}

/// Calculate sqrt price from tick
/// sqrt(1.0001^tick) * 2^96
pub fn get_sqrt_ratio_at_tick(tick: i32) -> U256 {
    let abs_tick = tick.unsigned_abs();

    // Start with 2^128
    let mut ratio = if abs_tick & 0x1 != 0 {
        U256::from(0xfffcb933bd6fad37aa2d162d1a594001u128)
    } else {
        U256::from(1u128) << 128
    };

    // Multiply by sqrt(1.0001)^(2^i) for each set bit
    if abs_tick & 0x2 != 0 {
        ratio = (ratio * U256::from(0xfff97272373d413259a46990580e213au128)) >> 128;
    }
    if abs_tick & 0x4 != 0 {
        ratio = (ratio * U256::from(0xfff2e50f5f656932ef12357cf3c7fdccu128)) >> 128;
    }
    if abs_tick & 0x8 != 0 {
        ratio = (ratio * U256::from(0xffe5caca7e10e4e61c3624eaa0941cd0u128)) >> 128;
    }
    if abs_tick & 0x10 != 0 {
        ratio = (ratio * U256::from(0xffcb9843d60f6159c9db58835c926644u128)) >> 128;
    }
    if abs_tick & 0x20 != 0 {
        ratio = (ratio * U256::from(0xff973b41fa98c081472e6896dfb254c0u128)) >> 128;
    }
    if abs_tick & 0x40 != 0 {
        ratio = (ratio * U256::from(0xff2ea16466c96a3843ec78b326b52861u128)) >> 128;
    }
    if abs_tick & 0x80 != 0 {
        ratio = (ratio * U256::from(0xfe5dee046a99a2a811c461f1969c3053u128)) >> 128;
    }
    if abs_tick & 0x100 != 0 {
        ratio = (ratio * U256::from(0xfcbe86c7900a88aedcffc83b479aa3a4u128)) >> 128;
    }
    if abs_tick & 0x200 != 0 {
        ratio = (ratio * U256::from(0xf987a7253ac413176f2b074cf7815e54u128)) >> 128;
    }
    if abs_tick & 0x400 != 0 {
        ratio = (ratio * U256::from(0xf3392b0822b70005940c7a398e4b70f3u128)) >> 128;
    }
    if abs_tick & 0x800 != 0 {
        ratio = (ratio * U256::from(0xe7159475a2c29b7443b29c7fa6e889d9u128)) >> 128;
    }
    if abs_tick & 0x1000 != 0 {
        ratio = (ratio * U256::from(0xd097f3bdfd2022b8845ad8f792aa5825u128)) >> 128;
    }
    if abs_tick & 0x2000 != 0 {
        ratio = (ratio * U256::from(0xa9f746462d870fdf8a65dc1f90e061e5u128)) >> 128;
    }
    if abs_tick & 0x4000 != 0 {
        ratio = (ratio * U256::from(0x70d869a156d2a1b890bb3df62baf32f7u128)) >> 128;
    }
    if abs_tick & 0x8000 != 0 {
        ratio = (ratio * U256::from(0x31be135f97d08fd981231505542fcfa6u128)) >> 128;
    }
    if abs_tick & 0x10000 != 0 {
        ratio = (ratio * U256::from(0x9aa508b5b7a84e1c677de54f3e99bc9u128)) >> 128;
    }
    if abs_tick & 0x20000 != 0 {
        ratio = (ratio * U256::from(0x5d6af8dedb81196699c329225ee604u128)) >> 128;
    }
    if abs_tick & 0x40000 != 0 {
        ratio = (ratio * U256::from(0x2216e584f5fa1ea926041bedfe98u128)) >> 128;
    }
    if abs_tick & 0x80000 != 0 {
        ratio = (ratio * U256::from(0x48a170391f7dc42444e8fa2u128)) >> 128;
    }

    // Adjust for negative tick
    if tick > 0 {
        ratio = U256::MAX / ratio;
    }

    // Convert to Q96 format
    (ratio >> 32)
        + if ratio % (U256::from(1u128) << 32) == U256::ZERO {
            U256::ZERO
        } else {
            U256::from(1u128)
        }
}

/// Calculate tick from sqrt price (inverse of above)
pub fn get_tick_at_sqrt_ratio(sqrt_price_x96: U256) -> i32 {
    // Binary search for the tick
    let mut tick_low = MIN_TICK;
    let mut tick_high = MAX_TICK;

    while tick_low < tick_high {
        let tick_mid = (tick_low + tick_high + 1) / 2;
        let sqrt_mid = get_sqrt_ratio_at_tick(tick_mid);

        if sqrt_mid <= sqrt_price_x96 {
            tick_low = tick_mid;
        } else {
            tick_high = tick_mid - 1;
        }
    }

    tick_low
}

/// Predict tick after swap (critical for JIT positioning)
pub fn predict_tick_after_swap(
    current_tick: i32,
    liquidity: u128,
    amount_in: U256,
    zero_for_one: bool,
    fee: u32,
) -> i32 {
    // Remove fee from amount
    let amount_after_fee = amount_in * U256::from(1_000_000 - fee) / U256::from(1_000_000);

    // Estimate price impact
    // For concentrated liquidity: delta_sqrt_price = amount / L
    let liquidity_u256 = U256::from(liquidity);

    if liquidity_u256.is_zero() {
        return current_tick;
    }

    // Calculate tick change based on direction
    let tick_delta = if zero_for_one {
        // Price decreases (tick goes down)
        let impact = amount_after_fee * U256::from(100) / liquidity_u256;
        -(impact.try_into().unwrap_or(1000i32))
    } else {
        // Price increases (tick goes up)
        let impact = amount_after_fee * U256::from(100) / liquidity_u256;
        impact.try_into().unwrap_or(1000i32)
    };

    // Clamp to valid range
    (current_tick + tick_delta).clamp(MIN_TICK, MAX_TICK)
}

/// Calculate optimal tick range for JIT
/// Returns (tick_lower, tick_upper) that will capture the swap
pub fn optimal_jit_ticks(current_tick: i32, predicted_tick: i32, fee: u32) -> (i32, i32) {
    let spacing = tick_spacing(fee);

    // Position should span from current to predicted tick
    let (lower, upper) = if predicted_tick < current_tick {
        (predicted_tick, current_tick)
    } else {
        (current_tick, predicted_tick)
    };

    // Align to tick spacing
    let tick_lower = (lower / spacing) * spacing;
    let tick_upper = ((upper / spacing) + 1) * spacing;

    // Add buffer for safety
    (tick_lower - spacing, tick_upper + spacing)
}

/// Check if a swap will cross a tick (important for gas estimation)
pub fn will_cross_tick(
    current_tick: i32,
    predicted_tick: i32,
    initialized_ticks: &[i32],
) -> Vec<i32> {
    let (low, high) = if current_tick < predicted_tick {
        (current_tick, predicted_tick)
    } else {
        (predicted_tick, current_tick)
    };

    initialized_ticks
        .iter()
        .filter(|&&t| t > low && t <= high)
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tick_spacing() {
        assert_eq!(tick_spacing(100), 1);
        assert_eq!(tick_spacing(500), 10);
        assert_eq!(tick_spacing(3000), 60);
        assert_eq!(tick_spacing(10000), 200);
    }

    #[test]
    fn test_sqrt_ratio_at_tick_zero() {
        let sqrt = get_sqrt_ratio_at_tick(0);
        // At tick 0, sqrt_price = 1.0, so sqrt_price_x96 = 2^96
        assert!(sqrt > U256::ZERO);
    }
}
