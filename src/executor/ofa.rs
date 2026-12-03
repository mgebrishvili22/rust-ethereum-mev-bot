//! Order Flow Auction (OFA) Module
//!
//! Bid on exclusive orderflow from:
//! - MEVBlocker
//! - Flashbots Protect  
//! - Private RPC providers
//!
//! 2026: This is the new competitive edge - accessing private orderflow

use alloy::primitives::{Bytes, TxHash, U256};
use std::collections::HashMap;
use tokio::sync::RwLock;
use tracing::{debug, info};

/// Orderflow auction bid
#[derive(Debug, Clone)]
pub struct OrderflowBid {
    pub tx_hash: TxHash,
    pub bid_amount: U256,      // ETH we're willing to pay for this orderflow
    pub refund_percentage: u8, // % of MEV to refund to user
    pub max_block: u64,
    pub our_tx: Bytes, // Our backrun transaction
}

/// Orderflow provider configuration
#[derive(Debug, Clone)]
pub struct OrderflowProvider {
    pub name: String,
    pub endpoint: String,
    pub min_refund_pct: u8, // Minimum refund % required
    pub priority: u8,       // Higher = check first
}

/// Known orderflow providers (2026)
pub fn get_orderflow_providers() -> Vec<OrderflowProvider> {
    vec![
        OrderflowProvider {
            name: "MEVBlocker".to_string(),
            endpoint: "https://rpc.mevblocker.io".to_string(),
            min_refund_pct: 90,
            priority: 10,
        },
        OrderflowProvider {
            name: "Flashbots Protect".to_string(),
            endpoint: "https://rpc.flashbots.net".to_string(),
            min_refund_pct: 90,
            priority: 9,
        },
        OrderflowProvider {
            name: "MEV Blocker Fast".to_string(),
            endpoint: "https://rpc.mevblocker.io/fast".to_string(),
            min_refund_pct: 90,
            priority: 8,
        },
        OrderflowProvider {
            name: "Beaver Build Private".to_string(),
            endpoint: "https://rpc.beaverbuild.org".to_string(),
            min_refund_pct: 85,
            priority: 7,
        },
        OrderflowProvider {
            name: "Titan Builder".to_string(),
            endpoint: "https://your-rpc-endpoint.example".to_string(),
            min_refund_pct: 85,
            priority: 6,
        },
    ]
}

/// OFA Strategy Manager
pub struct OrderFlowAuction {
    providers: Vec<OrderflowProvider>,
    active_bids: RwLock<HashMap<TxHash, OrderflowBid>>,
    total_bids: RwLock<u64>,
    won_auctions: RwLock<u64>,
}

impl OrderFlowAuction {
    pub fn new() -> Self {
        Self {
            providers: get_orderflow_providers(),
            active_bids: RwLock::new(HashMap::new()),
            total_bids: RwLock::new(0),
            won_auctions: RwLock::new(0),
        }
    }

    /// Calculate optimal bid for orderflow
    pub fn calculate_bid(&self, expected_profit: U256, gas_cost: U256, min_refund_pct: u8) -> U256 {
        // Net profit after gas
        let net_profit = expected_profit.saturating_sub(gas_cost);

        // Our share (100 - refund%)
        let our_share_pct = 100u8.saturating_sub(min_refund_pct);

        // Bid = 80% of our share (leave 20% margin)
        let our_profit = net_profit * U256::from(our_share_pct) / U256::from(100u8);
        let bid = our_profit * U256::from(80u8) / U256::from(100u8);

        debug!(
            "OFA bid calculation: profit={}, our_share={}%, bid={}",
            net_profit, our_share_pct, bid
        );

        bid
    }

    /// Submit bid for orderflow
    pub async fn submit_bid(&self, bid: OrderflowBid) -> anyhow::Result<()> {
        let mut active = self.active_bids.write().await;
        let mut total = self.total_bids.write().await;

        active.insert(bid.tx_hash, bid.clone());
        *total += 1;

        info!(
            " OFA bid submitted: {:?} for {} wei",
            bid.tx_hash, bid.bid_amount
        );
        Ok(())
    }

    /// Record auction win
    pub async fn record_win(&self, tx_hash: TxHash) {
        let mut active = self.active_bids.write().await;
        let mut won = self.won_auctions.write().await;

        if active.remove(&tx_hash).is_some() {
            *won += 1;
            info!(" OFA auction won: {:?}", tx_hash);
        }
    }

    /// Get win rate
    pub async fn win_rate(&self) -> f64 {
        let total = *self.total_bids.read().await;
        let won = *self.won_auctions.read().await;

        if total == 0 {
            return 0.0;
        }

        won as f64 / total as f64
    }

    /// Get providers sorted by priority
    pub fn get_providers(&self) -> &[OrderflowProvider] {
        &self.providers
    }
}

impl Default for OrderFlowAuction {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bid_calculation() {
        let ofa = OrderFlowAuction::new();

        // 1 ETH profit, 0.1 ETH gas, 90% refund
        let expected_profit = U256::from(1_000_000_000_000_000_000u128); // 1 ETH
        let gas_cost = U256::from(100_000_000_000_000_000u128); // 0.1 ETH

        let bid = ofa.calculate_bid(expected_profit, gas_cost, 90);

        // Net = 0.9 ETH, our share = 10% = 0.09 ETH, bid = 80% = 0.072 ETH
        let expected_bid = U256::from(72_000_000_000_000_000u128);
        assert_eq!(bid, expected_bid);
    }

    #[test]
    fn test_provider_priorities() {
        let ofa = OrderFlowAuction::new();
        let providers = ofa.get_providers();

        assert!(!providers.is_empty());
        assert_eq!(providers[0].name, "MEVBlocker");
        assert!(providers[0].priority > providers[1].priority);
    }

    #[tokio::test]
    async fn test_win_rate() {
        let ofa = OrderFlowAuction::new();

        // Initially 0
        assert_eq!(ofa.win_rate().await, 0.0);

        // Submit 2 bids
        let bid1 = OrderflowBid {
            tx_hash: TxHash::default(),
            bid_amount: U256::from(1000u128),
            refund_percentage: 90,
            max_block: 100,
            our_tx: Bytes::new(),
        };
        ofa.submit_bid(bid1.clone()).await.unwrap();
        ofa.submit_bid(bid1).await.unwrap();

        // Win 1
        ofa.record_win(TxHash::default()).await;

        // Win rate should be 0.5 (1/2)
        assert_eq!(ofa.win_rate().await, 0.5);
    }
}
