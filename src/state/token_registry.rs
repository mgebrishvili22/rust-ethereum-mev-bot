//! Automatic Token Discovery & Registry
use alloy::primitives::{address, Address, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::sol;
use alloy::transports::http::{Client, Http};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use tracing::info;

const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const USDT: Address = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
const DAI: Address = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
const WBTC: Address = address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");

sol! {
    #[sol(rpc)]
    interface IERC20Metadata {
        function symbol() external view returns (string);
        function decimals() external view returns (uint8);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenInfo {
    pub address: Address,
    pub symbol: String,
    pub decimals: u8,
    pub is_trusted: bool,
    pub pool_count: u32,
    pub total_liquidity: u128,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TokenRegistry {
    pub tokens: Vec<TokenInfo>,
}

impl TokenRegistry {
    pub fn load_or_create(path: &str) -> Self {
        if Path::new(path).exists() {
            if let Ok(data) = fs::read_to_string(path) {
                if let Ok(reg) = serde_json::from_str(&data) {
                    return reg;
                }
            }
        }
        Self::default()
    }
    pub fn save(&self, path: &str) -> anyhow::Result<()> {
        fs::write(path, serde_json::to_string_pretty(self)?)?;
        Ok(())
    }
}

pub struct LiveTokenRegistry {
    pub tokens: DashMap<Address, TokenInfo>,
    trusted: DashMap<Address, bool>,
}

impl LiveTokenRegistry {
    pub fn new() -> Self {
        let reg = Self {
            tokens: DashMap::new(),
            trusted: DashMap::new(),
        };
        for addr in [WETH, USDC, USDT, DAI, WBTC] {
            reg.trusted.insert(addr, true);
        }
        reg
    }
    pub fn from_registry(registry: &TokenRegistry) -> Self {
        let live = Self::new();
        for token in &registry.tokens {
            live.tokens.insert(token.address, token.clone());
            if token.is_trusted {
                live.trusted.insert(token.address, true);
            }
        }
        live
    }
    pub fn is_trusted(&self, addr: &Address) -> bool {
        self.trusted.contains_key(addr)
    }
    pub fn add(&self, info: TokenInfo) {
        if info.is_trusted {
            self.trusted.insert(info.address, true);
        }
        self.tokens.insert(info.address, info);
    }
    pub fn len(&self) -> usize {
        self.tokens.len()
    }
    pub fn to_registry(&self) -> TokenRegistry {
        TokenRegistry {
            tokens: self.tokens.iter().map(|e| e.value().clone()).collect(),
        }
    }
}

pub struct TokenDiscoveryEngine {
    provider: Arc<RootProvider>,
    registry: Arc<LiveTokenRegistry>,
}

impl TokenDiscoveryEngine {
    pub fn new(
        provider: Arc<RootProvider>,
        registry: Arc<LiveTokenRegistry>,
    ) -> Self {
        Self { provider, registry }
    }
    pub async fn discover_from_pool(&self, token0: Address, token1: Address, r0: u128, r1: u128) {
        if !self.registry.tokens.contains_key(&token0) {
            if let Some(info) = self.fetch_token(token0, r0).await {
                self.registry.add(info);
            }
        }
        if !self.registry.tokens.contains_key(&token1) {
            if let Some(info) = self.fetch_token(token1, r1).await {
                self.registry.add(info);
            }
        }
    }
    async fn fetch_token(&self, addr: Address, liq: u128) -> Option<TokenInfo> {
        let c = IERC20Metadata::new(addr, self.provider.clone());
        let symbol = c
            .symbol()
            .call()
            .await
            .ok()
            .map(|s| s._0)
            .unwrap_or_else(|| "???".to_string());
        let decimals = c.decimals().call().await.ok().map(|d| d._0).unwrap_or(18);
        Some(TokenInfo {
            address: addr,
            symbol,
            decimals,
            is_trusted: self.registry.is_trusted(&addr) || liq > 1_000_000_000_000_000_000,
            pool_count: 1,
            total_liquidity: liq,
        })
    }
}
