//! Phase 11: Real-time Competitor Tracker
//! 
//! Monitors the blockchain for successful MEV transactions from known competitors.
//! Extracts their bribe percentages and strategies to update our bidding logic.

use alloy::primitives::{Address, TxHash, U256, address, B256};
use alloy::rpc::types::{TransactionReceipt, Log};
use anyhow::Result;
use dashmap::DashMap;
use std::sync::Arc;
use tracing::{info, debug};

#[derive(Debug, Clone)]
pub struct CompetitorStats {
    pub last_bribe_pct: u8,
    pub total_wins: u64,
    pub strategies: Vec<String>,
}

pub struct CompetitorTracker {
    /// Competitor Address -> Stats
    competitors: DashMap<Address, CompetitorStats>,
    /// Address of our own contract to avoid self-tracking
    own_address: Address,
}

impl CompetitorTracker {
    pub fn new(own_address: Address) -> Self {
        let competitors = DashMap::new();
        
        // Seed addresses only. A guessed bribe percentage is not evidence and
        // must not drive our bids before we have measured comparable transactions.
        let seeds = vec![
            address!("ae2Fc483527B8EF03396B239f64Ab3ef44f18E2f"), // Jaredfromsubway
            address!("ea35c8bE9a3C287042a39E98aE91462067710971"), // SCP
            address!("6e67657929497042a39E98aE9146206771097100"), // Lido Arb
        ];

        for addr in seeds {
            competitors.insert(addr, CompetitorStats {
                last_bribe_pct: 0,
                total_wins: 0,
                strategies: vec![],
            });
        }

        Self { competitors, own_address }
    }

    /// Monitors a new block for competitor activity
    pub async fn monitor_block(&self, receipts: &[TransactionReceipt]) {
        for receipt in receipts {
            let sender = receipt.from;
            if sender == self.own_address { continue; }

            if self.competitors.contains_key(&sender) {
                self.process_competitor_win(sender, receipt);
            }
        }
    }

    fn process_competitor_win(&self, addr: Address, receipt: &TransactionReceipt) {
        // Institutional Logic: 
        // 1. Detect strategy from logs (e.g. Uniswap V3 Swap logs)
        // 2. Estimate bribe: (Gas Paid / Total Extracted Value)
        
        // Heuristic: If they paid > 50 Gwei priority fee, it's an MEV bribe
        // For now we use a simplified update logic
        if let Some(mut stats) = self.competitors.get_mut(&addr) {
            stats.total_wins += 1;
            info!("[COMPETITOR-WIN] {:?} won an auction! Total wins: {}", addr, stats.total_wins);
        }
    }

    pub fn get_bribe_suggestion(&self, builder_name: &str) -> u8 {
        let _ = builder_name;
        self.competitors
            .iter()
            .filter(|c| c.value().total_wins > 0)
            .map(|c| c.value().last_bribe_pct)
            .max()
            .unwrap_or(0)
    }
}
