                                                                                                                     //! Flash Loan Optimizer - Optimize flash loan usage for maximum profit

use alloy::primitives::{Address, U256};
use std::collections::HashMap;

/// Flash loan provider info
#[derive(Debug, Clone)]
pub struct FlashProvider {
    pub name: String,
    pub address: Address,
    pub fee_bps: u32,   // Fee in basis points
    pub max_loan: U256, // Maximum loan amount
    pub supported_tokens: Vec<Address>,
    pub gas_overhead: u64, // Extra gas for this provider
}

/// Flash loan recommendation
#[derive(Debug, Clone)]
pub struct FlashRecommendation {
    pub provider: String,
    pub provider_address: Address,
    pub token: Address,
    pub amount: U256,
    pub fee: U256,
    pub net_profit: U256,
    pub gas_savings: u64,
}

/// The Flash Loan Optimizer
pub struct FlashOptimizer {
    providers: Vec<FlashProvider>,
    token_prices: HashMap<Address, f64>, // In ETH
}

impl FlashOptimizer {
    pub fn new() -> Self {
        let providers = vec![
            FlashProvider {
                name: "Balancer".to_string(),
                address: "0xBA12222222228d8Ba445958a75a0704d566BF2C8"
                    .parse()
                    .unwrap(),
                fee_bps: 0, // Balancer has 0 fee!
                max_loan: U256::from(100_000_000_000_000_000_000_000u128), // 100k ETH
                supported_tokens: vec![
                    "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
                        .parse()
                        .unwrap(), // WETH
                    "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
                        .parse()
                        .unwrap(), // USDC
                    "0x6B175474E89094C44Da98b954EessddeD8D3C0"
                        .parse()
                        .unwrap_or(Address::ZERO), // DAI (fallback)
                ],
                gas_overhead: 30_000,
            },
            FlashProvider {
                name: "Aave V3".to_string(),
                address: "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2"
                    .parse()
                    .unwrap(),
                fee_bps: 5, // 0.05%
                max_loan: U256::from(50_000_000_000_000_000_000_000u128),
                supported_tokens: vec![
                    "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
                        .parse()
                        .unwrap(),
                    "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
                        .parse()
                        .unwrap(),
                ],
                gas_overhead: 50_000,
            },
            FlashProvider {
                name: "Uniswap V3".to_string(),
                address: "0xE592427A0AEce92De3Edee1F18E0157C05861564"
                    .parse()
                    .unwrap(),
                fee_bps: 5, // 0.05% (via flash swap)
                max_loan: U256::from(20_000_000_000_000_000_000_000u128),
                supported_tokens: vec!["0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
                    .parse()
                    .unwrap()],
                gas_overhead: 40_000,
            },
        ];

        Self {
            providers,
            token_prices: HashMap::new(),
        }
    }

    /// Update token price
    pub fn update_price(&mut self, token: Address, price_eth: f64) {
        self.token_prices.insert(token, price_eth);
    }

    /// Find best flash loan provider for an amount
    pub fn recommend(
        &self,
        token: Address,
        amount: U256,
        expected_profit: U256,
        gas_price_gwei: u64,
    ) -> Option<FlashRecommendation> {
        let mut best: Option<FlashRecommendation> = None;
        let mut best_net_profit = U256::ZERO;

        for provider in &self.providers {
            // Check if provider supports this token
            if !provider.supported_tokens.contains(&token) {
                continue;
            }

            // Check if amount is within limits
            if amount > provider.max_loan {
                continue;
            }

            // Calculate fee
            let fee = amount * U256::from(provider.fee_bps) / U256::from(10000);

            // Calculate gas cost of using this provider
            let gas_cost_wei = U256::from(provider.gas_overhead)
                * U256::from(gas_price_gwei)
                * U256::from(1_000_000_000u64);

            // Net profit
            let total_cost = fee + gas_cost_wei;
            if expected_profit <= total_cost {
                continue; // No profit
            }

            let net_profit = expected_profit - total_cost;

            if net_profit > best_net_profit {
                best_net_profit = net_profit;
                best = Some(FlashRecommendation {
                    provider: provider.name.clone(),
                    provider_address: provider.address,
                    token,
                    amount,
                    fee,
                    net_profit,
                    gas_savings: if provider.fee_bps == 0 {
                        provider.gas_overhead
                    } else {
                        0
                    },
                });
            }
        }

        best
    }

    /// Check if flash loan is profitable
    pub fn is_profitable(&self, _amount: U256, expected_profit: U256, gas_price_gwei: u64) -> bool {
        // Minimum cost: Balancer (0 fee) + gas
        let min_gas_cost =
            U256::from(30_000u64) * U256::from(gas_price_gwei) * U256::from(1_000_000_000u64);
        expected_profit > min_gas_cost
    }

    /// Get provider by name
    pub fn get_provider(&self, name: &str) -> Option<&FlashProvider> {
        self.providers.iter().find(|p| p.name == name)
    }

    /// Calculate optimal loan amount for profit target
    pub fn optimal_loan_amount(&self, profit_target: U256, spread_bps: u32) -> U256 {
        // profit = amount * spread - fees - gas
        // Solve for amount: amount = profit / (spread - fee_rate)
        let effective_spread = spread_bps.saturating_sub(5); // Assume 0.05% fee
        if effective_spread == 0 {
            return U256::ZERO;
        }

        profit_target * U256::from(10000) / U256::from(effective_spread)
    }

    /// Get stats
    pub fn stats(&self) -> FlashStats {
        FlashStats {
            providers: self.providers.len(),
            zero_fee_available: self.providers.iter().any(|p| p.fee_bps == 0),
            max_available: self
                .providers
                .iter()
                .map(|p| p.max_loan)
                .max()
                .unwrap_or(U256::ZERO),
        }
    }
}

impl Default for FlashOptimizer {
    fn default() -> Self {
        Self::new()
    }
}

/// Flash loan statistics
#[derive(Debug, Clone)]
pub struct FlashStats {
    pub providers: usize,
    pub zero_fee_available: bool,
    pub max_available: U256,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_recommend_balancer_first() {
        let optimizer = FlashOptimizer::new();
        let weth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
            .parse()
            .unwrap();

        let rec = optimizer.recommend(
            weth,
            U256::from(10_000_000_000_000_000_000u128), // 10 ETH
            U256::from(100_000_000_000_000_000u128),    // 0.1 ETH profit
            30,                                         // 30 gwei
        );

        assert!(rec.is_some());
        let rec = rec.unwrap();
        assert_eq!(rec.provider, "Balancer"); // Should pick 0-fee provider
        assert_eq!(rec.fee, U256::ZERO);
    }

    #[test]
    fn test_profitability_check() {
        let optimizer = FlashOptimizer::new();

        // Very low profit - should be unprofitable
        let profitable = optimizer.is_profitable(
            U256::from(1_000_000_000_000_000_000u128), // 1 ETH
            U256::from(100_000_000_000_000u128),       // 0.0001 ETH profit
            100,                                       // 100 gwei
        );
        assert!(!profitable);

        // Good profit - should be profitable
        let profitable = optimizer.is_profitable(
            U256::from(10_000_000_000_000_000_000u128),
            U256::from(100_000_000_000_000_000u128), // 0.1 ETH
            30,
        );
        assert!(profitable);
    }
}
