//! Flash Loan Aggregator - Multi-source flash loans
//! Top bots use flash loans to maximize capital efficiency

use alloy::primitives::{Address, Bytes, U256};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Flash loan provider
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FlashLoanProvider {
    AaveV2,
    AaveV3,
    Balancer,
    UniswapV3,
    MakerDAO,
    DyDx,
}

impl FlashLoanProvider {
    pub fn fee_bps(&self) -> u32 {
        match self {
            FlashLoanProvider::AaveV2 => 9,    // 0.09%
            FlashLoanProvider::AaveV3 => 5,    // 0.05%
            FlashLoanProvider::Balancer => 0,  // Free!
            FlashLoanProvider::UniswapV3 => 5, // 0.05%
            FlashLoanProvider::MakerDAO => 0,  // Free
            FlashLoanProvider::DyDx => 2,      // ~0.02%
        }
    }

    pub fn address(&self) -> Address {
        match self {
            FlashLoanProvider::AaveV2 => "0x7d2768dE32b0b80b7a3454c06BdAc94A69DDc7A9"
                .parse()
                .unwrap(),
            FlashLoanProvider::AaveV3 => "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2"
                .parse()
                .unwrap(),
            FlashLoanProvider::Balancer => "0xBA12222222228d8Ba445958a75a0704d566BF2C8"
                .parse()
                .unwrap(),
            FlashLoanProvider::UniswapV3 => "0x1F98431c8aD98523631AE4a59f267346ea31F984"
                .parse()
                .unwrap(),
            FlashLoanProvider::MakerDAO => "0x1EB4CF3A948E7D72A198Fe073cCb8C7a948cD853"
                .parse()
                .unwrap(),
            FlashLoanProvider::DyDx => "0x1E0447b19BB6EcFdAe1e4AE1694b0C3659614e4e"
                .parse()
                .unwrap(),
        }
    }
}

/// Token availability per provider
#[derive(Debug, Clone)]
pub struct TokenAvailability {
    pub token: Address,
    pub provider: FlashLoanProvider,
    pub max_amount: U256,
    pub fee_bps: u32,
}

/// Flash loan request
#[derive(Debug, Clone)]
pub struct FlashLoanRequest {
    pub tokens: Vec<Address>,
    pub amounts: Vec<U256>,
    pub callback_data: Bytes,
}

/// Best flash loan option
#[derive(Debug, Clone)]
pub struct FlashLoanOption {
    pub provider: FlashLoanProvider,
    pub tokens: Vec<Address>,
    pub amounts: Vec<U256>,
    pub total_fee: U256,
    pub encoded_call: Bytes,
}

pub struct FlashLoanAggregator {
    availability: RwLock<HashMap<Address, Vec<TokenAvailability>>>,
    provider_limits: HashMap<FlashLoanProvider, U256>,
}

impl FlashLoanAggregator {
    pub fn new() -> Self {
        let mut limits = HashMap::new();
        limits.insert(
            FlashLoanProvider::AaveV3,
            U256::from(1_000_000_000_000_000_000_000_000u128),
        ); // 1M ETH
        limits.insert(
            FlashLoanProvider::Balancer,
            U256::from(500_000_000_000_000_000_000_000u128),
        );
        limits.insert(
            FlashLoanProvider::UniswapV3,
            U256::from(100_000_000_000_000_000_000_000u128),
        );

        Self {
            availability: RwLock::new(HashMap::new()),
            provider_limits: limits,
        }
    }

    /// Register token availability
    pub async fn register_availability(&self, avail: TokenAvailability) {
        let mut map = self.availability.write().await;
        map.entry(avail.token).or_insert_with(Vec::new).push(avail);
    }

    /// Find cheapest flash loan option
    pub async fn find_cheapest(&self, request: &FlashLoanRequest) -> Option<FlashLoanOption> {
        let availability = self.availability.read().await;

        // Try each provider
        let mut best_option: Option<FlashLoanOption> = None;
        let mut best_fee = U256::MAX;

        for provider in [
            FlashLoanProvider::Balancer, // Free first
            FlashLoanProvider::MakerDAO, // Free
            FlashLoanProvider::DyDx,     // Cheapest
            FlashLoanProvider::AaveV3,
            FlashLoanProvider::UniswapV3,
            FlashLoanProvider::AaveV2,
        ] {
            if self.can_fulfill(provider, &request.tokens, &request.amounts, &availability) {
                let fee = self.calculate_fee(provider, &request.amounts);

                if fee < best_fee {
                    best_fee = fee;
                    best_option = Some(FlashLoanOption {
                        provider,
                        tokens: request.tokens.clone(),
                        amounts: request.amounts.clone(),
                        total_fee: fee,
                        encoded_call: self.encode_flash_loan(provider, request),
                    });
                }
            }
        }

        best_option
    }

    /// Check if provider can fulfill request
    fn can_fulfill(
        &self,
        provider: FlashLoanProvider,
        tokens: &[Address],
        amounts: &[U256],
        availability: &HashMap<Address, Vec<TokenAvailability>>,
    ) -> bool {
        for (token, amount) in tokens.iter().zip(amounts.iter()) {
            if let Some(avails) = availability.get(token) {
                let provider_avail = avails.iter().find(|a| a.provider == provider);
                if let Some(a) = provider_avail {
                    if a.max_amount < *amount {
                        return false;
                    }
                } else {
                    return false;
                }
            } else {
                // Assume available from major providers
                if let Some(limit) = self.provider_limits.get(&provider) {
                    if *amount > *limit {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Calculate total fee
    fn calculate_fee(&self, provider: FlashLoanProvider, amounts: &[U256]) -> U256 {
        let fee_bps = provider.fee_bps();
        let total: U256 = amounts.iter().copied().sum();
        total * U256::from(fee_bps) / U256::from(10000u64)
    }

    /// Encode flash loan call
    fn encode_flash_loan(&self, provider: FlashLoanProvider, request: &FlashLoanRequest) -> Bytes {
        match provider {
            FlashLoanProvider::AaveV3 => self.encode_aave_v3(request),
            FlashLoanProvider::Balancer => self.encode_balancer(request),
            FlashLoanProvider::UniswapV3 => self.encode_uniswap_v3(request),
            _ => self.encode_aave_v3(request), // Default to Aave encoding
        }
    }

    fn encode_aave_v3(&self, request: &FlashLoanRequest) -> Bytes {
        // flashLoan(receiverAddress, assets[], amounts[], interestRateModes[], onBehalfOf, params, referralCode)
        // Selector: 0xab9c4b5d
        let mut data = Vec::with_capacity(512);
        data.extend_from_slice(&[0xab, 0x9c, 0x4b, 0x5d]);

        // Simplified encoding
        for token in &request.tokens {
            data.extend_from_slice(token.as_slice());
        }
        for amount in &request.amounts {
            data.extend_from_slice(&amount.to_be_bytes::<32>());
        }
        data.extend_from_slice(&request.callback_data);

        Bytes::from(data)
    }

    fn encode_balancer(&self, request: &FlashLoanRequest) -> Bytes {
        // flashLoan(recipient, tokens[], amounts[], userData)
        // Selector: 0x5c38449e
        let mut data = Vec::with_capacity(512);
        data.extend_from_slice(&[0x5c, 0x38, 0x44, 0x9e]);

        for token in &request.tokens {
            data.extend_from_slice(token.as_slice());
        }
        for amount in &request.amounts {
            data.extend_from_slice(&amount.to_be_bytes::<32>());
        }
        data.extend_from_slice(&request.callback_data);

        Bytes::from(data)
    }

    fn encode_uniswap_v3(&self, request: &FlashLoanRequest) -> Bytes {
        // flash(recipient, amount0, amount1, data)
        // Selector: 0x490e6cbc
        let mut data = Vec::with_capacity(256);
        data.extend_from_slice(&[0x49, 0x0e, 0x6c, 0xbc]);

        if request.amounts.len() >= 2 {
            data.extend_from_slice(&request.amounts[0].to_be_bytes::<32>());
            data.extend_from_slice(&request.amounts[1].to_be_bytes::<32>());
        }
        data.extend_from_slice(&request.callback_data);

        Bytes::from(data)
    }

    /// Get all available providers for a token
    pub async fn providers_for_token(&self, token: Address) -> Vec<FlashLoanProvider> {
        let avail = self.availability.read().await;
        avail
            .get(&token)
            .map(|v| v.iter().map(|a| a.provider).collect())
            .unwrap_or_else(|| vec![FlashLoanProvider::AaveV3, FlashLoanProvider::Balancer])
    }
}

impl Default for FlashLoanAggregator {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedFlashLoanAggregator = Arc<FlashLoanAggregator>;

pub fn create_flash_loan_aggregator() -> SharedFlashLoanAggregator {
    Arc::new(FlashLoanAggregator::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_provider_fees() {
        assert_eq!(FlashLoanProvider::Balancer.fee_bps(), 0);
        assert_eq!(FlashLoanProvider::AaveV3.fee_bps(), 5);
    }

    #[tokio::test]
    async fn test_aggregator() {
        let agg = FlashLoanAggregator::new();
        let providers = agg.providers_for_token(Address::ZERO).await;
        assert!(!providers.is_empty());
    }
}
