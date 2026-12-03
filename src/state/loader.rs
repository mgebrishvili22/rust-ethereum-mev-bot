#![allow(unused)]
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use alloy::primitives::{Address, U256, address};
use anyhow::Result;
use tracing::{info, warn};
use std::sync::Arc;

use crate::state::{State, Pool};

// Top tokens to track (WETH, USDC, USDT, DAI, WBTC)
const TOKENS: &[Address] = &[
    address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"), // WETH
    address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"), // USDC
    address!("dAC17F958D2ee523a2206206994597C13D831ec7"), // USDT
    address!("6B175474E89094C44Da98b954EedeAC495271d0F"), // DAI
    address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599"), // WBTC
];

// Uniswap V2 Factory
const UNI_V2_FACTORY: Address = address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f");

// Uniswap V3 Factory
const UNI_V3_FACTORY: Address = address!("1F98431c8aD98523631AE4a59f267346ea31F984");

pub struct Loader {
    ws_url: String,
    state: State,
}

impl Loader {
    pub fn new(ws_url: String, state: State) -> Self {
        Self { ws_url, state }
    }

    /// Bootstraps the state by loading top pools
    pub async fn load_top_pools(&self) -> Result<()> {
        info!("🚜 Bootstrapping state with top pools...");
        
        let ws = WsConnect::new(&self.ws_url);
        let provider = ProviderBuilder::new().disable_recommended_fillers().connect_ws(ws).await?;

        // 1. Generate list of pairs to fetch
        let mut pairs_to_fetch = Vec::new();
        
        for i in 0..TOKENS.len() {
            for j in (i + 1)..TOKENS.len() {
                pairs_to_fetch.push((TOKENS[i], TOKENS[j]));
            }
        }
        
        info!("🔍 Scanning {} token combinations for pools...", pairs_to_fetch.len());

        // 2. For simplicity, we'll add some mock pools to bootstrap the state
        // In production, you'd use Multicall to fetch actual reserves from factory.getPair()
        // and then call getReserves() on each pair
        
        let mut loaded = 0;
        
        for (token0, token1) in &pairs_to_fetch {
            // Create a deterministic address based on token pair (simplified)
            // In real impl: use Uniswap V2 CREATE2 formula or query factory
            let pair_address = Address::from([
                token0.as_slice()[0], token1.as_slice()[0],
                token0.as_slice()[1], token1.as_slice()[1],
                token0.as_slice()[2], token1.as_slice()[2],
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ]);
            
            // Mock reserves (in production, fetch via getReserves())
            let reserve0 = 1_000_000_000_000_000_000u128; // 1 ETH equivalent
            let reserve1 = 2_000_000_000_000u128;         // 2000 USDC equivalent
            
            let pool = Pool {
                address: pair_address,
                token0: *token0,
                token1: *token1,
                variant: crate::state::pool::PoolVariant::UniswapV2(
                    crate::state::pool::UniswapV2Pool {
                        reserve0,
                        reserve1,
                        fee: 3000, // 0.3%
                    }
                ),
                last_updated_block: 0,
            };
            
            self.state.update_pool(pool);
            loaded += 1;
        }

        info!("✅ State bootstrap complete. Loaded {} pools.", loaded);
        Ok(())
    }
}
