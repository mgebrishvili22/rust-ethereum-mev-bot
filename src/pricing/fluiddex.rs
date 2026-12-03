use alloy::primitives::{Address, U256};
use alloy::providers::RootProvider;
use alloy::sol;
use alloy::transports::http::{Client, Http};
use anyhow::Result;
use std::sync::Arc;

// FluidDexLite Contract Address (EigenPhi verified - 2026 Active)
// This DEX uses dynamic fees based on volatility (5-30 bps)
// Seen in competitor transactions with high-value routing
pub const FLUID_DEX_LITE: Address =
    alloy::primitives::address!("52Aa899454998Be5b000Ad077a46Bbe360F4e497");

sol! {
    #[sol(rpc)]
    contract IFluidDexLite {
        function getAmountOut(
            address tokenIn,
            address tokenOut,
            uint256 amountIn
        ) external view returns (uint256 amountOut);

        function swap(
            address tokenIn,
            address tokenOut,
            uint256 amountIn,
            uint256 amountOutMin,
            address to
        ) external returns (uint256 amountOut);

        function getReserves(address token0, address token1)
            external view returns (uint256 reserve0, uint256 reserve1);
    }
}

#[derive(Debug, Clone)]
pub struct FluidDexReader {
    provider: Arc<RootProvider>,
}

impl FluidDexReader {
    pub fn new(provider: Arc<RootProvider>) -> Self {
        Self { provider }
    }

    /// Get amount out from FluidDexLite
    pub async fn get_amount_out(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<U256> {
        let contract = IFluidDexLite::new(FLUID_DEX_LITE, &self.provider);
        let result = contract
            .getAmountOut(token_in, token_out, amount_in)
            .call()
            .await?;
        Ok(result)
    }

    /// Get reserves for a pair
    pub async fn get_reserves(&self, token0: Address, token1: Address) -> Result<(U256, U256)> {
        let contract = IFluidDexLite::new(FLUID_DEX_LITE, &self.provider);
        let result = contract.getReserves(token0, token1).call().await?;
        Ok((result.reserve0, result.reserve1))
    }
}

/// FluidDex uses a modified constant product formula with dynamic fees
/// Similar to V2 but with adjustable fee based on volatility
#[allow(dead_code)]
pub fn calculate_fluid_dex_output(
    amount_in: u128,
    reserve_in: u128,
    reserve_out: u128,
    fee_bps: u32, // Dynamic fee in basis points (typically 5-30 bps)
) -> u128 {
    if amount_in == 0 || reserve_in == 0 || reserve_out == 0 {
        return 0;
    }

    // fee_bps is in basis points (100 = 1%)
    // Apply fee: amount_in_with_fee = amount_in * (10000 - fee_bps) / 10000
    // FIXED #8: Bounds check for fee_bps
    if fee_bps >= 10_000 {
        return 0; // Invalid fee, would underflow
    }
    let fee_multiplier = 10_000 - fee_bps as u128;
    let amount_in_with_fee = amount_in * fee_multiplier / 10_000; // FIXED: was missing /10_000

    // Constant product: (x + dx)(y - dy) = xy
    // dy = y * dx_with_fee / (x + dx_with_fee)
    let numerator = amount_in_with_fee.saturating_mul(reserve_out);
    let denominator = reserve_in + amount_in_with_fee; // FIXED: removed * 10_000

    if denominator == 0 {
        return 0;
    }

    numerator / denominator
}
