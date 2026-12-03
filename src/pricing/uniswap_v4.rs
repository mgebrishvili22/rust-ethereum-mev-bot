use alloy::primitives::{Address, U256};
use alloy::providers::RootProvider;
use alloy::transports::http::{Client, Http};
use alloy::sol;
use anyhow::Result;
use std::sync::Arc;

// Uniswap V4 Pool Manager Interface
sol! {
    #[sol(rpc)]
    contract IPoolManager {
        function getSlot0(bytes32 poolId) external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint24 protocolFee,
            uint24 lpFee
        );
        
        function getLiquidity(bytes32 poolId) external view returns (uint128 liquidity);
        
        function getPoolBitmapInfo(bytes32 poolId, int16 wordPos) external view returns (uint256 tickBitmap);
    }
    
    #[sol(rpc)]
    contract IHooks {
        function beforeSwap(address sender, bytes32 poolId, bool zeroForOne, int256 amountSpecified, bytes calldata hookData) external returns (bytes4);
        function afterSwap(address sender, bytes32 poolId, bool zeroForOne, int256 amountSpecified, int256 amountDelta, bytes calldata hookData) external returns (bytes4);
    }
}

// Uniswap V4 Pool Manager (mainnet address - will be deployed)
// This is a placeholder address - V4 is not yet deployed on mainnet
#[allow(dead_code)]
pub const POOL_MANAGER: Address = alloy::primitives::address!("0000000000000000000000000000000000000000");

#[allow(dead_code)]
pub struct UniswapV4PriceReader {
    _provider: Arc<RootProvider>,
}

#[allow(dead_code)]
impl UniswapV4PriceReader {
    pub fn new(provider: Arc<RootProvider>) -> Self {
        Self {
            _provider: provider,
        }
    }

    /// Get pool state from V4 PoolManager
    pub async fn get_pool_state(
        &self,
        pool_id: [u8; 32],
    ) -> Result<(U256, i32, u128)> {
        let pool_manager = IPoolManager::new(POOL_MANAGER, &self._provider);
        
        // Get slot0 data
        let result = pool_manager.getSlot0(pool_id.into()).call().await?;
        
        // Get liquidity
        let liquidity_result = pool_manager.getLiquidity(pool_id.into()).call().await?;
        
        // Convert tick from Signed<24, 1> to i32
        let tick_i32: i32 = result.tick.try_into()
            .map_err(|_| anyhow::anyhow!("Failed to convert tick to i32"))?;
        
        // Convert sqrtPriceX96 from U160 to U256
        let sqrt_price_u256 = U256::from(result.sqrtPriceX96);
        
        Ok((sqrt_price_u256, tick_i32, liquidity_result))
    }

    /// Calculate price from sqrtPriceX96
    /// Price = (sqrtPriceX96 / 2^96)^2
    pub fn sqrt_price_to_price(&self, sqrt_price_x96: U256, decimals0: u8, decimals1: u8) -> f64 {
        let sqrt_price = sqrt_price_x96.to::<u128>() as f64 / (1u128 << 96) as f64;
        let price = sqrt_price * sqrt_price;
        
        // Adjust for decimals
        let decimal_adjustment = 10f64.powi(decimals0 as i32 - decimals1 as i32);
        price * decimal_adjustment
    }

    /// Check if pool has custom hooks
    pub async fn has_hooks(&self, hook_address: Address) -> bool {
        // Zero address means no hooks
        hook_address != Address::ZERO
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sqrt_price_to_price() {
        let reader = UniswapV4PriceReader {
            _provider: Arc::new(
                alloy::providers::ProviderBuilder::new()
                    .disable_recommended_fillers()
                    .connect_http("http://localhost:8545".parse().unwrap())
            ),
        };
        
        // Example: If sqrtPriceX96 = 79228162514264337593543950336 (which is 2^96)
        // Then price should be 1.0
        let sqrt_price_x96 = U256::from(79228162514264337593543950336u128);
        let price = reader.sqrt_price_to_price(sqrt_price_x96, 18, 18);
        
        assert!((price - 1.0).abs() < 0.0001);
    }
}
