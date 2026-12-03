//! MEV-Share Refund Calculator - Calculate and distribute MEV back to users

use alloy::primitives::{Address, U256};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct RefundConfig {
    pub min_refund_wei: U256,
    pub max_refund_percentage: u8,
    pub builder_percentage: u8,
    pub searcher_percentage: u8,
}

impl Default for RefundConfig {
    fn default() -> Self {
        Self {
            min_refund_wei: U256::from(1_000_000_000_000_000u128), // 0.001 ETH
            max_refund_percentage: 90,
            builder_percentage: 10,
            searcher_percentage: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RefundDistribution {
    pub user_refund: U256,
    pub builder_share: U256,
    pub searcher_share: U256,
    pub total_mev: U256,
}

pub struct RefundCalculator {
    config: RefundConfig,
    pending_refunds: HashMap<Address, U256>,
}

impl RefundCalculator {
    pub fn new(config: RefundConfig) -> Self {
        Self {
            config,
            pending_refunds: HashMap::new(),
        }
    }

    pub fn calculate_distribution(&self, total_mev: U256, _user: Address) -> RefundDistribution {
        // User gets lion share of MEV
        let user_percentage =
            100 - self.config.builder_percentage - self.config.searcher_percentage;
        let user_refund = total_mev * U256::from(user_percentage) / U256::from(100);
        let builder_share =
            total_mev * U256::from(self.config.builder_percentage) / U256::from(100);
        let searcher_share = total_mev - user_refund - builder_share;

        RefundDistribution {
            user_refund,
            builder_share,
            searcher_share,
            total_mev,
        }
    }

    pub fn is_refund_worthy(&self, mev_amount: U256) -> bool {
        let potential_refund =
            mev_amount * U256::from(self.config.max_refund_percentage) / U256::from(100);
        potential_refund >= self.config.min_refund_wei
    }

    pub fn add_pending_refund(&mut self, user: Address, amount: U256) {
        *self.pending_refunds.entry(user).or_insert(U256::ZERO) += amount;
    }

    pub fn get_pending_refund(&self, user: Address) -> U256 {
        *self.pending_refunds.get(&user).unwrap_or(&U256::ZERO)
    }

    pub fn clear_pending(&mut self, user: Address) -> U256 {
        self.pending_refunds.remove(&user).unwrap_or(U256::ZERO)
    }

    pub fn total_pending(&self) -> U256 {
        self.pending_refunds
            .values()
            .fold(U256::ZERO, |acc, v| acc + *v)
    }

    pub fn encode_refund_tx(&self, user: Address, amount: U256) -> Vec<u8> {
        // Simple ETH transfer encoding
        let mut data = Vec::new();
        data.extend_from_slice(user.as_slice());
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_distribution() {
        let calc = RefundCalculator::new(RefundConfig::default());
        let dist =
            calc.calculate_distribution(U256::from(1_000_000_000_000_000_000u128), Address::ZERO);

        // User should get 90%
        assert_eq!(dist.user_refund, U256::from(900_000_000_000_000_000u128));
        assert_eq!(dist.builder_share, U256::from(100_000_000_000_000_000u128));
    }

    #[test]
    fn test_refund_worthy() {
        let calc = RefundCalculator::new(RefundConfig::default());

        // 0.01 ETH MEV should be worthy (refund > 0.001 ETH)
        assert!(calc.is_refund_worthy(U256::from(10_000_000_000_000_000u128)));

        // 0.0001 ETH MEV should not be worthy
        assert!(!calc.is_refund_worthy(U256::from(100_000_000_000_000u128)));
    }
}
