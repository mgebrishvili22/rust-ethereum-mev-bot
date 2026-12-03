use alloy::primitives::{Address, U256, FixedBytes};
use alloy::providers::RootProvider;
use alloy::transports::http::{Client, Http};
use alloy::sol;
use anyhow::Result;
use std::sync::Arc;

// Balancer V2 Vault Interface
sol! {
    #[sol(rpc)]
    contract IVault {
        function getPool(bytes32 poolId) external view returns (address pool, uint8 specialization);
        
        function getPoolTokens(bytes32 poolId) external view returns (
            address[] tokens,
            uint256[] balances,
            uint256 lastChangeBlock
        );
        
        function swap(
            bytes32 poolId,
            uint8 kind,
            address assetIn,
            address assetOut,
            uint256 amount,
            bytes userData
        ) external returns (uint256 amountCalculated);
        
        function flashLoan(
            address recipient,
            address[] tokens,
            uint256[] amounts,
            bytes userData
        ) external;
    }
    
    #[sol(rpc)]
    contract IWeightedPool {
        function getNormalizedWeights() external view returns (uint256[] weights);
        function getSwapFeePercentage() external view returns (uint256 swapFee);
    }
    
    #[sol(rpc)]
    contract IStablePool {
        function getAmplificationParameter() external view returns (uint256 value, bool isUpdating, uint256 precision);
        function getSwapFeePercentage() external view returns (uint256 swapFee);
    }
}

// Balancer V2 Vault (Ethereum mainnet)
#[allow(dead_code)]
pub const BALANCER_VAULT: Address = alloy::primitives::address!("BA12222222228d8Ba445958a75a0704d566BF2C8");

#[allow(dead_code)]
pub struct BalancerV2Reader {
    provider: Arc<RootProvider>,
}

#[allow(dead_code)]
impl BalancerV2Reader {
    pub fn new(provider: Arc<RootProvider>) -> Self {
        Self { provider }
    }

    /// Get pool tokens and balances from Vault
    pub async fn get_pool_tokens(
        &self,
        pool_id: FixedBytes<32>,
    ) -> Result<(Vec<Address>, Vec<U256>)> {
        let vault = IVault::new(BALANCER_VAULT, &self.provider);
        
        let result = vault.getPoolTokens(pool_id).call().await?;
        
        Ok((result.tokens, result.balances))
    }

    /// Get pool address from pool ID
    pub async fn get_pool_address(&self, pool_id: FixedBytes<32>) -> Result<Address> {
        let vault = IVault::new(BALANCER_VAULT, &self.provider);
        
        let result = vault.getPool(pool_id).call().await?;
        
        Ok(result.pool)
    }

    /// Get weighted pool weights
    pub async fn get_weights(&self, pool_address: Address) -> Result<Vec<U256>> {
        let pool = IWeightedPool::new(pool_address, &self.provider);
        
        let result = pool.getNormalizedWeights().call().await?;
        
        Ok(result)
    }

    /// Get swap fee for a pool
    pub async fn get_swap_fee(&self, pool_address: Address) -> Result<U256> {
        // Try as weighted pool first
        if let Ok(result) = IWeightedPool::new(pool_address, &self.provider)
            .getSwapFeePercentage()
            .call()
            .await
        {
            return Ok(result);
        }
        
        // Try as stable pool
        if let Ok(result) = IStablePool::new(pool_address, &self.provider)
            .getSwapFeePercentage()
            .call()
            .await
        {
            return Ok(result);
        }
        
        // Default to 0.1% if we can't determine
        Ok(U256::from(1000000000000000u64)) // 0.1% in 18 decimals
    }

    /// Calculate weighted pool spot price
    /// Formula: P = (balance_out / weight_out) / (balance_in / weight_in)
    pub fn calculate_weighted_price(
        &self,
        balance_in: u128,
        weight_in: u128,
        balance_out: u128,
        weight_out: u128,
    ) -> f64 {
        let numerator = balance_out as f64 / weight_out as f64;
        let denominator = balance_in as f64 / weight_in as f64;
        numerator / denominator
    }

    /// Calculate stable pool invariant (similar to Curve)
    /// D = (A * n^n * sum(x_i) + D^(n+1) / (n^n * prod(x_i))) / (A * n^n + D^n / (n^n * prod(x_i)) - 1)
    pub fn calculate_stable_invariant(&self, balances: &[u128], amp: u128) -> u128 {
        let n = balances.len() as u128;
        let sum: u128 = balances.iter().sum();
        
        // Simplified calculation - full version requires iterative solving
        // This is a placeholder that should be replaced with proper StableSwap math
        let amp_nn = amp * n.pow(n as u32);
        let approx_d = sum * amp_nn / (amp_nn + 1);
        
        approx_d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_weighted_price_calculation() {
        let reader = BalancerV2Reader {
            provider: Arc::new(
                alloy::providers::ProviderBuilder::new()
                    .disable_recommended_fillers()
                    .connect_http("http://localhost:8545".parse().unwrap())
            ),
        };
        
        // 50/50 pool with equal balances should have price = 1.0
        let price = reader.calculate_weighted_price(
            1000_000_000_000_000_000, // 1000 tokens
            500_000_000_000_000_000,  // 50% weight
            1000_000_000_000_000_000, // 1000 tokens
            500_000_000_000_000_000,  // 50% weight
        );
        
        assert!((price - 1.0).abs() < 0.0001);
    }

    #[test]
    fn test_weighted_price_80_20() {
        let reader = BalancerV2Reader {
            provider: Arc::new(
                alloy::providers::ProviderBuilder::new()
                    .disable_recommended_fillers()
                    .connect_http("http://localhost:8545".parse().unwrap())
            ),
        };
        
        // 80/20 pool: token0 = 1000 (80%), token1 = 250 (20%)
        // Price = (250/0.2) / (1000/0.8) = 1250 / 1250 = 1.0
        let price = reader.calculate_weighted_price(
            1000_000_000_000_000_000, // 1000 tokens (80%)
            800_000_000_000_000_000,  // 80% weight
            250_000_000_000_000_000,  // 250 tokens (20%)
            200_000_000_000_000_000,  // 20% weight
        );
        
        assert!((price - 1.0).abs() < 0.0001);
    }
}
