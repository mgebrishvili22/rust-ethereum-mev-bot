//! Mempool Analyzer - Deep study of pending transactions
//! Extracts intelligence from mempool patterns

use alloy::primitives::{Address, B256, U256};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Transaction type detected
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TxType {
    Swap,
    AddLiquidity,
    RemoveLiquidity,
    Transfer,
    Approve,
    FlashLoan,
    Arbitrage,
    Sandwich,
    Liquidation,
    Unknown,
}

/// A pending transaction analyzed
#[derive(Debug, Clone)]
pub struct AnalyzedTx {
    pub hash: B256,
    pub from: Address,
    pub to: Address,
    pub value: U256,
    pub gas_price: U256,
    pub gas_limit: u64,
    pub tx_type: TxType,
    pub tokens_involved: Vec<Address>,
    pub pools_involved: Vec<Address>,
    pub estimated_impact: f64, // Price impact 0-1
    pub is_mev_bot: bool,
    pub priority_fee: U256,
    pub seen_at: u64,
    pub block_target: u64,
}

/// Opportunity extracted from mempool
#[derive(Debug, Clone)]
pub struct MempoolOpportunity {
    pub opportunity_type: OpportunityType,
    pub victim_tx: B256,
    pub target_pool: Address,
    pub estimated_profit: i128,
    pub gas_cost: U256,
    pub urgency: f64, // 0-1, how urgent
    pub competition_level: f64,
    pub confidence: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpportunityType {
    Frontrun,
    Backrun,
    Sandwich,
    Copy,
    JustInTimeLiquidity,
}

/// Mempool statistics
#[derive(Debug, Clone, Default)]
pub struct MempoolStats {
    pub pending_count: usize,
    pub swap_count: usize,
    pub mev_bot_count: usize,
    pub avg_gas_price: U256,
    pub avg_priority_fee: U256,
    pub high_impact_txs: usize,
}

/// The Mempool Analyzer
pub struct MempoolAnalyzer {
    /// Recent pending transactions
    pending: RwLock<VecDeque<AnalyzedTx>>,
    /// Known MEV bot addresses
    known_bots: RwLock<HashMap<Address, BotProfile>>,
    /// Pool activity tracking
    pool_activity: RwLock<HashMap<Address, PoolActivity>>,
    /// Extracted opportunities
    opportunities: RwLock<Vec<MempoolOpportunity>>,
    /// Stats
    stats: RwLock<MempoolStats>,
    /// Max pending to track
    max_pending: usize,
}

/// Bot profile from mempool observation
#[derive(Debug, Clone, Default)]
pub struct BotProfile {
    pub address: Address,
    pub tx_count: u64,
    pub avg_gas_price: U256,
    pub avg_priority_fee: U256,
    pub success_rate: f64,
    pub favorite_pools: Vec<Address>,
    pub active_hours: [u64; 24],
    pub is_aggressive: bool,
}

/// Pool activity from mempool
#[derive(Debug, Clone, Default)]
pub struct PoolActivity {
    pub pool: Address,
    pub pending_swaps: u64,
    pub pending_volume: U256,
    pub avg_impact: f64,
    pub bot_activity: u64,
    pub last_seen: u64,
}

impl MempoolAnalyzer {
    pub fn new(max_pending: usize) -> Self {
        Self {
            pending: RwLock::new(VecDeque::with_capacity(max_pending)),
            known_bots: RwLock::new(HashMap::new()),
            pool_activity: RwLock::new(HashMap::new()),
            opportunities: RwLock::new(Vec::new()),
            stats: RwLock::new(MempoolStats::default()),
            max_pending,
        }
    }

    /// Analyze a pending transaction
    pub async fn analyze(&self, tx: AnalyzedTx) {
        // Update bot tracking
        if tx.is_mev_bot {
            let mut bots = self.known_bots.write().await;
            let profile = bots.entry(tx.from).or_default();
            profile.address = tx.from;
            profile.tx_count += 1;

            // Update averages
            let n = profile.tx_count as f64;
            let old_gas: u64 = profile.avg_gas_price.try_into().unwrap_or(0);
            let new_gas: u64 = tx.gas_price.try_into().unwrap_or(0);
            let avg_gas = ((n - 1.0) * old_gas as f64 + new_gas as f64) / n;
            profile.avg_gas_price = U256::from(avg_gas as u64);

            // Track favorite pools
            for pool in &tx.pools_involved {
                if !profile.favorite_pools.contains(pool) && profile.favorite_pools.len() < 20 {
                    profile.favorite_pools.push(*pool);
                }
            }

            // Is aggressive? (high gas, many txs)
            profile.is_aggressive = profile.tx_count > 10 && new_gas > 50_000_000_000;
        }

        // Update pool activity
        for pool in &tx.pools_involved {
            let mut activity = self.pool_activity.write().await;
            let pa = activity.entry(*pool).or_default();
            pa.pool = *pool;
            pa.pending_swaps += 1;
            pa.pending_volume += tx.value;
            pa.avg_impact = (pa.avg_impact + tx.estimated_impact) / 2.0;
            if tx.is_mev_bot {
                pa.bot_activity += 1;
            }
            pa.last_seen = current_timestamp();
        }

        // Extract opportunities
        if let Some(opp) = self.extract_opportunity(&tx).await {
            let mut opps = self.opportunities.write().await;
            if opps.len() > 1000 {
                opps.remove(0);
            }
            opps.push(opp);
        }

        // Update stats
        self.update_stats(&tx).await;

        // Store pending tx
        let mut pending = self.pending.write().await;
        if pending.len() >= self.max_pending {
            pending.pop_front();
        }
        pending.push_back(tx);
    }

    /// Extract opportunity from transaction
    async fn extract_opportunity(&self, tx: &AnalyzedTx) -> Option<MempoolOpportunity> {
        match tx.tx_type {
            TxType::Swap => {
                // Large swap = backrun opportunity
                if tx.estimated_impact > 0.005 {
                    // > 0.5% impact
                    let pool = tx.pools_involved.first()?;
                    return Some(MempoolOpportunity {
                        opportunity_type: OpportunityType::Backrun,
                        victim_tx: tx.hash,
                        target_pool: *pool,
                        estimated_profit: (tx.estimated_impact * 1e17) as i128, // Rough estimate
                        gas_cost: tx.gas_price * U256::from(200_000u64),
                        urgency: 0.8,
                        competition_level: if tx.is_mev_bot { 0.9 } else { 0.4 },
                        confidence: 0.6,
                    });
                }

                // Very large swap = sandwich candidate
                if tx.estimated_impact > 0.02 && !tx.is_mev_bot {
                    let pool = tx.pools_involved.first()?;
                    return Some(MempoolOpportunity {
                        opportunity_type: OpportunityType::Sandwich,
                        victim_tx: tx.hash,
                        target_pool: *pool,
                        estimated_profit: (tx.estimated_impact * 5e17) as i128,
                        gas_cost: tx.gas_price * U256::from(400_000u64),
                        urgency: 0.9,
                        competition_level: 0.7,
                        confidence: 0.5,
                    });
                }
            }
            TxType::AddLiquidity => {
                // JIT opportunity
                let pool = tx.pools_involved.first()?;
                if !tx.is_mev_bot {
                    return Some(MempoolOpportunity {
                        opportunity_type: OpportunityType::JustInTimeLiquidity,
                        victim_tx: tx.hash,
                        target_pool: *pool,
                        estimated_profit: 1e16 as i128, // Small but consistent
                        gas_cost: tx.gas_price * U256::from(300_000u64),
                        urgency: 0.7,
                        competition_level: 0.5,
                        confidence: 0.4,
                    });
                }
            }
            TxType::Arbitrage => {
                // Copy opportunity if profitable
                let pool = tx.pools_involved.first()?;
                return Some(MempoolOpportunity {
                    opportunity_type: OpportunityType::Copy,
                    victim_tx: tx.hash,
                    target_pool: *pool,
                    estimated_profit: 5e16 as i128, // May vary
                    gas_cost: tx.gas_price * U256::from(250_000u64),
                    urgency: 0.95, // Very urgent - compete!
                    competition_level: 0.95,
                    confidence: 0.3, // Low - they might know better
                });
            }
            _ => {}
        }

        None
    }

    /// Update stats
    async fn update_stats(&self, tx: &AnalyzedTx) {
        let mut stats = self.stats.write().await;
        stats.pending_count += 1;

        if tx.tx_type == TxType::Swap {
            stats.swap_count += 1
        }

        if tx.is_mev_bot {
            stats.mev_bot_count += 1;
        }

        if tx.estimated_impact > 0.01 {
            stats.high_impact_txs += 1;
        }

        // Update avg gas (EMA)
        let alpha = 0.1;
        let old_gas: u64 = stats.avg_gas_price.try_into().unwrap_or(0);
        let new_gas: u64 = tx.gas_price.try_into().unwrap_or(0);
        let avg = (alpha * new_gas as f64 + (1.0 - alpha) * old_gas as f64) as u64;
        stats.avg_gas_price = U256::from(avg);
    }

    /// Get best opportunities
    pub async fn best_opportunities(&self, limit: usize) -> Vec<MempoolOpportunity> {
        let opps = self.opportunities.read().await;
        let mut sorted: Vec<_> = opps
            .iter()
            .filter(|o| o.urgency > 0.5 && o.confidence > 0.3)
            .cloned()
            .collect();
        sorted.sort_by(|a, b| {
            let score_a = a.estimated_profit as f64 * a.confidence / a.competition_level;
            let score_b = b.estimated_profit as f64 * b.confidence / b.competition_level;
            score_b.partial_cmp(&score_a).unwrap()
        });
        sorted.into_iter().take(limit).collect()
    }

    /// Is this address a known bot?
    pub async fn is_known_bot(&self, addr: Address) -> bool {
        self.known_bots.read().await.contains_key(&addr)
    }

    /// Get bot profile
    pub async fn get_bot_profile(&self, addr: Address) -> Option<BotProfile> {
        self.known_bots.read().await.get(&addr).cloned()
    }

    /// Get pool activity
    pub async fn get_pool_activity(&self, pool: Address) -> Option<PoolActivity> {
        self.pool_activity.read().await.get(&pool).cloned()
    }

    /// Pending count for pool
    pub async fn pending_for_pool(&self, pool: Address) -> usize {
        self.pending
            .read()
            .await
            .iter()
            .filter(|tx| tx.pools_involved.contains(&pool))
            .count()
    }

    /// Current gas recommendation
    pub async fn recommended_gas(&self, urgency: f64) -> U256 {
        let stats = self.stats.read().await;
        let base: u64 = stats.avg_gas_price.try_into().unwrap_or(30_000_000_000);
        let multiplier = 1.0 + urgency * 0.5; // 1.0 - 1.5x
        U256::from((base as f64 * multiplier) as u64)
    }

    /// Get stats
    pub async fn stats(&self) -> MempoolStats {
        self.stats.read().await.clone()
    }

    /// Clear old data
    pub async fn cleanup(&self, max_age_secs: u64) {
        let now = current_timestamp();

        // Clean pending
        {
            let mut pending = self.pending.write().await;
            pending.retain(|tx| now - tx.seen_at < max_age_secs);
        }

        // Clean pool activity
        {
            let mut activity = self.pool_activity.write().await;
            activity.retain(|_, pa| now - pa.last_seen < max_age_secs);
        }
    }
}

impl Default for MempoolAnalyzer {
    fn default() -> Self {
        Self::new(10_000)
    }
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub type SharedMempoolAnalyzer = Arc<MempoolAnalyzer>;

pub fn create_mempool_analyzer() -> SharedMempoolAnalyzer {
    Arc::new(MempoolAnalyzer::new(10_000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_analyze_swap() {
        let analyzer = MempoolAnalyzer::new(1000);

        let tx = AnalyzedTx {
            hash: B256::repeat_byte(1),
            from: Address::repeat_byte(1),
            to: Address::repeat_byte(2),
            value: U256::from(1e18 as u128),
            gas_price: U256::from(50e9 as u64),
            gas_limit: 200_000,
            tx_type: TxType::Swap,
            tokens_involved: vec![Address::repeat_byte(10), Address::repeat_byte(11)],
            pools_involved: vec![Address::repeat_byte(100)],
            estimated_impact: 0.01, // 1% impact
            is_mev_bot: false,
            priority_fee: U256::from(2e9 as u64),
            seen_at: current_timestamp(),
            block_target: 18_000_000,
        };

        analyzer.analyze(tx).await;

        let stats = analyzer.stats().await;
        assert_eq!(stats.pending_count, 1);
        assert_eq!(stats.swap_count, 1);
    }

    #[tokio::test]
    async fn test_bot_detection() {
        let analyzer = MempoolAnalyzer::new(1000);
        let bot_addr = Address::repeat_byte(99);

        for i in 0..5 {
            let tx = AnalyzedTx {
                hash: B256::repeat_byte(i),
                from: bot_addr,
                to: Address::repeat_byte(2),
                value: U256::from(1e18 as u128),
                gas_price: U256::from(100e9 as u64), // High gas
                gas_limit: 200_000,
                tx_type: TxType::Arbitrage,
                tokens_involved: vec![],
                pools_involved: vec![Address::repeat_byte(100)],
                estimated_impact: 0.001,
                is_mev_bot: true,
                priority_fee: U256::from(10e9 as u64),
                seen_at: current_timestamp(),
                block_target: 18_000_000,
            };
            analyzer.analyze(tx).await;
        }

        assert!(analyzer.is_known_bot(bot_addr).await);
        let profile = analyzer.get_bot_profile(bot_addr).await.unwrap();
        assert_eq!(profile.tx_count, 5);
    }

    #[tokio::test]
    async fn test_opportunity_extraction() {
        let analyzer = MempoolAnalyzer::new(1000);

        // Large impact swap - should create backrun opportunity
        let tx = AnalyzedTx {
            hash: B256::repeat_byte(1),
            from: Address::repeat_byte(1),
            to: Address::repeat_byte(2),
            value: U256::from(10e18 as u128),
            gas_price: U256::from(50e9 as u64),
            gas_limit: 200_000,
            tx_type: TxType::Swap,
            tokens_involved: vec![],
            pools_involved: vec![Address::repeat_byte(100)],
            estimated_impact: 0.03, // 3% impact!
            is_mev_bot: false,
            priority_fee: U256::from(2e9 as u64),
            seen_at: current_timestamp(),
            block_target: 18_000_000,
        };

        analyzer.analyze(tx).await;

        let opps = analyzer.best_opportunities(10).await;
        assert!(!opps.is_empty());
    }
}
