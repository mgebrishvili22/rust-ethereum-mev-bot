//! CEX-DEX Arbitrage - Detect price discrepancies between centralized and decentralized exchanges

use alloy::primitives::Address;
use std::collections::HashMap;
use tokio::sync::RwLock;

pub const WETH: &str = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";
pub const USDC: &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
pub const USDT: &str = "0xdAC17F958D2ee523a2206206994597C13D831ec7";

#[derive(Debug, Clone)]
pub struct CexPrice {
    pub exchange: String,
    pub symbol: String,
    pub bid: f64,
    pub ask: f64,
    pub timestamp: u64,
}

#[derive(Debug, Clone)]
pub struct DexPrice {
    pub pool: Address,
    pub dex: String,
    pub token0: Address,
    pub token1: Address,
    pub price: f64,
    pub liquidity_usd: f64,
}

#[derive(Debug, Clone)]
pub struct CefiDefiOpportunity {
    pub token: Address,
    pub cex_price: f64,
    pub dex_price: f64,
    pub spread_bps: i32,
    pub direction: ArbDirection,
    pub max_size_usd: f64,
    pub expected_profit_usd: f64,
}

#[derive(Debug, Clone, Copy)]
pub enum ArbDirection {
    BuyDexSellCex,
    BuyCexSellDex,
}

pub struct CefiDefiArbitrage {
    cex_prices: RwLock<HashMap<String, CexPrice>>,
    dex_prices: RwLock<HashMap<Address, DexPrice>>,
    min_spread_bps: i32,
    cex_fee_bps: u16,
    dex_fee_bps: u16,
}

impl CefiDefiArbitrage {
    pub fn new(min_spread_bps: i32) -> Self {
        Self {
            cex_prices: RwLock::new(HashMap::new()),
            dex_prices: RwLock::new(HashMap::new()),
            min_spread_bps,
            cex_fee_bps: 10, // 0.1% Binance taker fee
            dex_fee_bps: 30, // 0.3% Uniswap fee
        }
    }

    pub async fn update_cex_price(&self, price: CexPrice) {
        self.cex_prices
            .write()
            .await
            .insert(price.symbol.clone(), price);
    }

    pub async fn update_dex_price(&self, price: DexPrice) {
        self.dex_prices.write().await.insert(price.pool, price);
    }

    pub async fn find_opportunities(&self) -> Vec<CefiDefiOpportunity> {
        let cex = self.cex_prices.read().await;
        let dex = self.dex_prices.read().await;
        let mut opportunities = Vec::new();

        // Match CEX symbols to DEX pools
        for (symbol, cex_price) in cex.iter() {
            for (_, dex_price) in dex.iter() {
                if !self.symbols_match(symbol, dex_price) {
                    continue;
                }

                // Calculate spread
                let dex_mid = dex_price.price;
                let cex_mid = (cex_price.bid + cex_price.ask) / 2.0;

                let spread_bps = ((dex_mid / cex_mid - 1.0) * 10000.0) as i32;
                let total_fees = (self.cex_fee_bps + self.dex_fee_bps) as i32;

                // Check if profitable after fees
                if spread_bps.abs() > self.min_spread_bps + total_fees {
                    let direction = if spread_bps > 0 {
                        ArbDirection::BuyDexSellCex
                    } else {
                        ArbDirection::BuyCexSellDex
                    };

                    let max_size = dex_price.liquidity_usd * 0.01; // Max 1% of liquidity
                    let profit = max_size * (spread_bps.abs() - total_fees) as f64 / 10000.0;

                    opportunities.push(CefiDefiOpportunity {
                        token: dex_price.token0,
                        cex_price: cex_mid,
                        dex_price: dex_mid,
                        spread_bps,
                        direction,
                        max_size_usd: max_size,
                        expected_profit_usd: profit,
                    });
                }
            }
        }

        opportunities.sort_by(|a, b| {
            b.expected_profit_usd
                .partial_cmp(&a.expected_profit_usd)
                .unwrap()
        });
        opportunities
    }

    fn symbols_match(&self, symbol: &str, dex: &DexPrice) -> bool {
        let symbol_lower = symbol.to_lowercase();
        (symbol_lower.contains("eth")
            && format!("{:?}", dex.token0)
                .to_lowercase()
                .contains("c02aaa"))
            || (symbol_lower.contains("usdc")
                && format!("{:?}", dex.token0)
                    .to_lowercase()
                    .contains("a0b869"))
    }

    pub async fn clear(&self) {
        self.cex_prices.write().await.clear();
        self.dex_prices.write().await.clear();
    }
}
