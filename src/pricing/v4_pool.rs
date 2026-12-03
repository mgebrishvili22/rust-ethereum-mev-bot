//! Uniswap V4 Pool Manager Integration
//!
//! V4 introduces singleton architecture with hooks
//! Competitors are actively using V4 for complex MEV (seen in EigenPhi)

use alloy::primitives::{Address, U256};
use alloy::sol;

// V4 Pool Manager (Singleton)
pub const V4_POOL_MANAGER: Address =
    alloy::primitives::address!("000000000004444c5dc75cB358380D2e3dE08A90");

sol! {
    #[sol(rpc)]
    interface IPoolManager {
        struct PoolKey {
            address currency0;
            address currency1;
            uint24 fee;
            int24 tickSpacing;
            address hooks;
        }

        function swap(
            PoolKey calldata key,
            SwapParams calldata params,
            bytes calldata hookData
        ) external returns (int128 delta);

        struct SwapParams {
            bool zeroForOne;
            int256 amountSpecified;
            uint160 sqrtPriceLimitX96;
        }
    }
}

/// Calculate V4 swap output
/// V4 uses same math as V3 but with hook-adjusted fees

pub fn calculate_v4_output(
    amount_in: u128,
    liquidity: u128,
    sqrt_price_x96: U256,
    fee: u32,
    hook_fee_delta: i32, // Can be negative (rebate) or positive
    zero_for_one: bool,
) -> u128 {
    if amount_in == 0 || liquidity == 0 {
        return 0;
    }

    // Apply hook fee adjustment
    // FIXED: Handle negative hook fee that exceeds base fee
    let effective_fee = if hook_fee_delta < 0 {
        let rebate = (-hook_fee_delta) as u32;
        if rebate > fee {
            // FIXED #12: Use > not >= (exact rebate = 0 fee is valid)
            1 // Minimum 1 bip fee to prevent division issues
        } else {
            fee - rebate
        }
    } else {
        fee.saturating_add(hook_fee_delta as u32)
    };

    // Same math as V3 with adjusted fee
    let amount_remaining =
        U256::from(amount_in) * U256::from(1_000_000 - effective_fee) / U256::from(1_000_000);

    let q96 = U256::from(1) << 96;
    let liq = U256::from(liquidity);

    if zero_for_one {
        let product = amount_remaining * sqrt_price_x96;
        let denominator: U256 = (liq * q96) + product;

        if denominator.is_zero() {
            return 0;
        }

        let sqrt_next = (liq * sqrt_price_x96 * q96) / denominator;

        if sqrt_next > sqrt_price_x96 {
            return 0;
        }

        let diff = sqrt_price_x96 - sqrt_next;
        let amount_out: U256 = (liq * diff) / q96;

        amount_out.try_into().unwrap_or(0)
    } else {
        let delta_sqrt = (amount_remaining * q96) / liq;
        let sqrt_next = sqrt_price_x96 + delta_sqrt;

        let diff = sqrt_next - sqrt_price_x96;
        let numerator = liq * diff * q96;
        let denominator: U256 = sqrt_price_x96 * sqrt_next;
        if denominator.is_zero() {
            return 0;
        }

        let amount_out: U256 = numerator / denominator;
        amount_out.try_into().unwrap_or(0)
    }
}
