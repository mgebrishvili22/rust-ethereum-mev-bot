use alloy::primitives::{Address, U256};
use alloy::providers::RootProvider;
use alloy::transports::http::{Client, Http};
use alloy::sol;
use anyhow::Result;
use std::sync::Arc;

// Bancor V3 Network Interface
sol! {
    #[sol(rpc)]
    contract IBancorNetwork {
        function collectionByPool(address pool) external view returns (address);
        
        function poolToken(address pool) external view returns (address);
        
        function poolLiquidity(address pool) external view returns (uint256 stakedBalance, uint256 tradingLiquidity);
        
        function tradingEnabled(address pool) external view returns (bool);
        
        function tradingFeePPM(address pool) external view returns (uint32);
        
        function tradeBySourceAmount(
            address sourceToken,
            address targetToken,
            uint256 sourceAmount,
            uint256 minReturnAmount,
            uint256 deadline,
            address beneficiary
        ) external returns (uint256);
    }
    
    #[sol(rpc)]
    contract IBancorNetworkInfo {
        function tradingLiquidity(address pool) external view returns (uint256);
    }
}

// Bancor V3 Network (Ethereum mainnet)
#[allow(dead_code)]
pub const BANCOR_NETWORK: Address = alloy::primitives::address!("eEF417e1D5CC832e619ae18D2F140De2999dD4fB");
#[allow(dead_code)]
pub const BANCOR_NETWORK_INFO: Address = alloy::primitives::address!("8E303D296851B320e6a697bAcB979d13c9D6E760");

// BNT Token
#[allow(dead_code)]
pub const BNT: Address = alloy::primitives::address!("1F573D6Fb3F13d689FF844B4cE37794d79a7FF1C");

#[allow(dead_code)]
pub struct BancorV3Reader {
    provider: Arc<RootProvider>,
}

#[allow(dead_code)]
impl BancorV3Reader {
    pub fn new(provider: Arc<RootProvider>) -> Self {
        Self { provider }
    }

    /// Get pool liquidity
    pub async fn get_pool_liquidity(&self, pool: Address) -> Result<(U256, U256)> {
        let network = IBancorNetwork::new(BANCOR_NETWORK, &self.provider);
        
        let result = network.poolLiquidity(pool).call().await?;
        
        Ok((result.stakedBalance, result.tradingLiquidity))
    }

    /// Check if trading is enabled for pool
    pub async fn is_trading_enabled(&self, pool: Address) -> Result<bool> {
        let network = IBancorNetwork::new(BANCOR_NETWORK, &self.provider);
        
        let result = network.tradingEnabled(pool).call().await?;
        
        Ok(result)
    }

    /// Get trading fee in PPM (parts per million)
    pub async fn get_trading_fee_ppm(&self, pool: Address) -> Result<u32> {
        let network = IBancorNetwork::new(BANCOR_NETWORK, &self.provider);
        
        let result = network.tradingFeePPM(pool).call().await?;
        
        Ok(result)
    }

    /// Get pool token address
    pub async fn get_pool_token(&self, pool: Address) -> Result<Address> {
        let network = IBancorNetwork::new(BANCOR_NETWORK, &self.provider);
        
        let result = network.poolToken(pool).call().await?;
        
        Ok(result)
    }

    /// Calculate output amount for Bancor trade
    /// Bancor uses bonding curve: price = supply / reserve_ratio
    /// For Carbon (V3), it's more complex with strategies
    pub fn calculate_output_amount(
        &self,
        amount_in: u128,
        liquidity: u128,
        fee_ppm: u32,
    ) -> u128 {
        // Apply fee
        let amount_after_fee = amount_in * (1_000_000 - fee_ppm as u128) / 1_000_000;
        
        // Simplified calculation - real Bancor uses more complex bonding curves
        // Output = (amount_in * liquidity) / (liquidity + amount_in)
        let output = (amount_after_fee * liquidity) / (liquidity + amount_after_fee);
        
        output
    }

    /// Calculate price from Bancor pool
    /// For small trades, price ≈ 1:1 with slippage based on trade size vs liquidity
    pub fn calculate_price(
        &self,
        trading_liquidity: u128,
        staked_balance: u128,
    ) -> f64 {
        // Price ratio between BNT and pool token
        if staked_balance == 0 {
            return 0.0;
        }
        
        trading_liquidity as f64 / staked_balance as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_output_calculation() {
        let reader = BancorV3Reader {
            provider: Arc::new(
                alloy::providers::ProviderBuilder::new()
                    .disable_recommended_fillers()
                    .connect_http("http://localhost:8545".parse().unwrap())
            ),
        };
        
        // Trade 100 tokens with 10000 liquidity and 0.1% fee (1000 PPM)
        let output = reader.calculate_output_amount(
            100_000_000_000_000_000,       // 100 tokens
            10000_000_000_000_000_000,     // 10000 liquidity
            1000,                           // 0.1% fee
        );
        
        // Should get approximately 99 tokens (after 0.1% fee, with minimal slippage)
        assert!(output > 98_000_000_000_000_000);
        assert!(output < 100_000_000_000_000_000);
    }

    #[test]
    fn test_price_calculation() {
        let reader = BancorV3Reader {
            provider: Arc::new(
                alloy::providers::ProviderBuilder::new()
                    .disable_recommended_fillers()
                    .connect_http("http://localhost:8545".parse().unwrap())
            ),
        };
        
        // Equal liquidity should give price of 1.0
        let price = reader.calculate_price(
            1000_000_000_000_000_000, // 1000 trading liquidity
            1000_000_000_000_000_000, // 1000 staked balance
        );
        
        assert!((price - 1.0).abs() < 0.0001);
    }
}
