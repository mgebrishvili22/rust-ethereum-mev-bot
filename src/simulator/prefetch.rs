//! State Prefetcher - Pre-warm cache for common DEX contracts

use alloy::primitives::{Address, U256, address};
use alloy::providers::{Provider, RootProvider};
use alloy::transports::http::{Client, Http};
use std::sync::Arc;
use tracing::{debug, info, warn};

/// Known DEX router and factory addresses to prefetch
pub const PREFETCH_ADDRESSES: &[Address] = &[
    // Uniswap V2
    address!("7a250d5630B4cF539739dF2C5dAcb4c659F2488D"), // V2 Router
    address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f"), // V2 Factory
    
    // Uniswap V3
    address!("E592427A0AEce92De3Edee1F18E0157C05861564"), // V3 Router
    address!("1F98431c8aD98523631AE4a59f267346ea31F984"), // V3 Factory
    
    // Sushiswap
    address!("d9e1cE17f2641f24aE83637ab66a2cca9C378B9F"), // Sushi Router
    
    // Common tokens
    address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"), // WETH
    address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"), // USDC
    
    // Flash loan providers
    address!("BA12222222228d8Ba445958a75a0704d566BF2C8"), // Balancer Vault
    address!("87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2"), // Aave V3 Pool
];

/// Storage slots for Uniswap V2 pairs
pub const UNISWAP_V2_PAIR_SLOTS: &[U256] = &[
    U256::from_limbs([6, 0, 0, 0]),  // token0
    U256::from_limbs([7, 0, 0, 0]),  // token1
    U256::from_limbs([8, 0, 0, 0]),  // reserves (packed)
];

/// State prefetcher for warming the fork cache
pub struct StatePrefetcher {
    provider: Arc<RootProvider>,
}

impl StatePrefetcher {
    pub fn new(provider: Arc<RootProvider>) -> Self {
        Self { provider }
    }
    
    /// Prefetch account info for known addresses
    pub async fn prefetch_accounts(&self, addresses: &[Address]) -> Vec<(Address, bool)> {
        let mut results = Vec::with_capacity(addresses.len());
        
        for addr in addresses {
            match self.provider.get_balance(*addr).await {
                Ok(_) => {
                    results.push((*addr, true));
                    debug!("Prefetched account: {:?}", addr);
                }
                Err(e) => {
                    warn!("Failed to prefetch {:?}: {}", addr, e);
                    results.push((*addr, false));
                }
            }
        }
        
        info!("Prefetched {}/{} accounts", 
            results.iter().filter(|(_, ok)| *ok).count(),
            addresses.len()
        );
        
        results
    }
    
    /// Prefetch storage slots for a V2 pair
    pub async fn prefetch_v2_pair(&self, pair: Address) -> Result<(), String> {
        for slot in UNISWAP_V2_PAIR_SLOTS {
            self.provider
                .get_storage_at(pair, *slot)
                .await
                .map_err(|e| e.to_string())?;
        }
        debug!("Prefetched V2 pair: {:?}", pair);
        Ok(())
    }
    
    /// Batch prefetch V2 pairs
    pub async fn prefetch_v2_pairs(&self, pairs: &[Address]) -> usize {
        let mut success = 0;
        for pair in pairs {
            if self.prefetch_v2_pair(*pair).await.is_ok() {
                success += 1;
            }
        }
        info!("Prefetched {}/{} V2 pairs", success, pairs.len());
        success
    }
    
    /// Prefetch all known addresses
    pub async fn prefetch_all(&self) {
        info!("Starting state prefetch for {} addresses...", PREFETCH_ADDRESSES.len());
        self.prefetch_accounts(PREFETCH_ADDRESSES).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_prefetch_addresses() {
        assert!(!PREFETCH_ADDRESSES.is_empty());
    }
}
