//! Memory Bank - Long-term learning memory for pools, tokens, and patterns
//! Persists knowledge across restarts and learns from every observation

use alloy::primitives::Address;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Pool quality rating
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PoolQuality {
    Excellent, // High volume, consistent profits
    Good,      // Decent opportunities
    Average,   // Occasional profits
    Poor,      // Rarely profitable
    Toxic,     // Avoid - losses, honeypots, rugs
}

/// Token reputation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenMemory {
    pub address: Address,
    pub symbol: String,
    pub first_seen: u64,
    pub trade_count: u64,
    pub profit_sum: i128, // Can be negative
    pub loss_count: u64,
    pub avg_slippage_bps: u32,
    pub is_honeypot: bool,
    pub has_tax: bool,
    pub tax_bps: u32,
    pub liquidity_score: u8,  // 0-100
    pub volatility_score: u8, // 0-100
    pub trust_score: u8,      // 0-100
}

impl TokenMemory {
    pub fn new(address: Address) -> Self {
        Self {
            address,
            symbol: String::new(),
            first_seen: current_timestamp(),
            trade_count: 0,
            profit_sum: 0,
            loss_count: 0,
            avg_slippage_bps: 0,
            is_honeypot: false,
            has_tax: false,
            tax_bps: 0,
            liquidity_score: 50,
            volatility_score: 50,
            trust_score: 50,
        }
    }

    pub fn update_trust(&mut self) {
        let profit_factor = if self.trade_count > 0 {
            (self.profit_sum as f64 / self.trade_count as f64)
                .max(-100.0)
                .min(100.0) as i32
        } else {
            0
        };

        let loss_penalty = (self.loss_count * 5) as i32;
        let honeypot_penalty = if self.is_honeypot { 100 } else { 0 };
        let tax_penalty = (self.tax_bps / 100) as i32;

        let score = 50i32 + profit_factor - loss_penalty - honeypot_penalty - tax_penalty;
        self.trust_score = score.max(0).min(100) as u8;
    }
}

/// Pool memory
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolMemory {
    pub address: Address,
    pub token0: Address,
    pub token1: Address,
    pub dex: String,
    pub quality: PoolQuality,
    pub first_seen: u64,
    pub opportunity_count: u64,
    pub success_count: u64,
    pub total_profit: i128,
    pub avg_profit_per_trade: i128,
    pub best_profit: u128,
    pub worst_loss: u128,
    pub avg_gas_used: u64,
    pub competition_level: u8, // 0-100 (higher = more bots)
    pub best_time_hours: Vec<u8>,
    pub last_profitable: u64,
}

impl PoolMemory {
    pub fn new(address: Address, token0: Address, token1: Address, dex: &str) -> Self {
        Self {
            address,
            token0,
            token1,
            dex: dex.to_string(),
            quality: PoolQuality::Average,
            first_seen: current_timestamp(),
            opportunity_count: 0,
            success_count: 0,
            total_profit: 0,
            avg_profit_per_trade: 0,
            best_profit: 0,
            worst_loss: 0,
            avg_gas_used: 200_000,
            competition_level: 50,
            best_time_hours: vec![],
            last_profitable: 0,
        }
    }

    pub fn update_quality(&mut self) {
        if self.opportunity_count < 10 {
            return; // Not enough data
        }

        let success_rate = self.success_count as f64 / self.opportunity_count as f64;
        let avg_profit = self.avg_profit_per_trade;

        self.quality = if self.worst_loss > 1_000_000_000_000_000_000 {
            // > 1 ETH loss
            PoolQuality::Toxic
        } else if success_rate > 0.5 && avg_profit > 0 {
            PoolQuality::Excellent
        } else if success_rate > 0.3 && avg_profit > 0 {
            PoolQuality::Good
        } else if success_rate > 0.1 {
            PoolQuality::Average
        } else {
            PoolQuality::Poor
        };
    }
}

/// Pattern memory - learned trading patterns
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatternMemory {
    pub pattern_id: String,
    pub description: String,
    pub occurrence_count: u64,
    pub success_when_acted: u64,
    pub avg_profit_when_acted: i128,
    pub conditions: Vec<String>, // Conditions that trigger this pattern
    pub confidence: f64,
}

/// The Memory Bank
pub struct MemoryBank {
    pub(crate) tokens: RwLock<HashMap<Address, TokenMemory>>,
    pub(crate) pools: RwLock<HashMap<Address, PoolMemory>>,
    pub(crate) patterns: RwLock<HashMap<String, PatternMemory>>,
    /// Blacklist - never touch these
    pub(crate) blacklist: RwLock<HashSet<Address>>,
    /// Whitelist - verified safe
    pub(crate) whitelist: RwLock<HashSet<Address>>,
    /// Token pairs that work well together
    pub(crate) good_pairs: RwLock<HashSet<(Address, Address)>>,
    /// Token pairs to avoid
    pub(crate) bad_pairs: RwLock<HashSet<(Address, Address)>>,
}

impl MemoryBank {
    pub fn new() -> Self {
        Self {
            tokens: RwLock::new(HashMap::new()),
            pools: RwLock::new(HashMap::new()),
            patterns: RwLock::new(HashMap::new()),
            blacklist: RwLock::new(HashSet::new()),
            whitelist: RwLock::new(HashSet::new()),
            good_pairs: RwLock::new(HashSet::new()),
            bad_pairs: RwLock::new(HashSet::new()),
        }
    }

    // === Token Memory ===

    pub async fn remember_token(&self, address: Address) -> TokenMemory {
        let mut tokens = self.tokens.write().await;
        tokens
            .entry(address)
            .or_insert_with(|| TokenMemory::new(address))
            .clone()
    }

    pub async fn update_token(
        &self,
        address: Address,
        profit: i128,
        success: bool,
        slippage_bps: u32,
    ) {
        let mut tokens = self.tokens.write().await;
        let mem = tokens
            .entry(address)
            .or_insert_with(|| TokenMemory::new(address));

        mem.trade_count += 1;
        mem.profit_sum += profit;
        if !success || profit < 0 {
            mem.loss_count += 1;
        }
        mem.avg_slippage_bps = (mem.avg_slippage_bps + slippage_bps) / 2;
        mem.update_trust();
    }

    pub async fn mark_honeypot(&self, address: Address) {
        let mut tokens = self.tokens.write().await;
        if let Some(mem) = tokens.get_mut(&address) {
            mem.is_honeypot = true;
            mem.trust_score = 0;
        }
        self.blacklist.write().await.insert(address);
    }

    pub async fn get_token_trust(&self, address: Address) -> u8 {
        self.tokens
            .read()
            .await
            .get(&address)
            .map(|t| t.trust_score)
            .unwrap_or(50)
    }

    // === Pool Memory ===

    pub async fn remember_pool(
        &self,
        address: Address,
        token0: Address,
        token1: Address,
        dex: &str,
    ) -> PoolMemory {
        let mut pools = self.pools.write().await;
        pools
            .entry(address)
            .or_insert_with(|| PoolMemory::new(address, token0, token1, dex))
            .clone()
    }

    pub async fn update_pool(&self, address: Address, profit: i128, success: bool, gas_used: u64) {
        let mut pools = self.pools.write().await;
        if let Some(mem) = pools.get_mut(&address) {
            mem.opportunity_count += 1;
            if success {
                mem.success_count += 1;
                mem.last_profitable = current_timestamp();
            }
            mem.total_profit += profit;
            if mem.opportunity_count > 0 {
                mem.avg_profit_per_trade = mem.total_profit / mem.opportunity_count as i128;
            }
            if profit > 0 {
                mem.best_profit = mem.best_profit.max(profit as u128);
            } else {
                mem.worst_loss = mem.worst_loss.max((-profit) as u128);
            }
            mem.avg_gas_used = (mem.avg_gas_used + gas_used) / 2;
            mem.update_quality();
        }
    }

    pub async fn get_pool_quality(&self, address: Address) -> PoolQuality {
        self.pools
            .read()
            .await
            .get(&address)
            .map(|p| p.quality)
            .unwrap_or(PoolQuality::Average)
    }

    pub async fn get_best_pools(&self, limit: usize) -> Vec<PoolMemory> {
        let pools = self.pools.read().await;
        let mut sorted: Vec<_> = pools.values().cloned().collect();
        sorted.sort_by(|a, b| b.avg_profit_per_trade.cmp(&a.avg_profit_per_trade));
        sorted.into_iter().take(limit).collect()
    }

    pub async fn get_toxic_pools(&self) -> Vec<Address> {
        let pools = self.pools.read().await;
        pools
            .iter()
            .filter(|(_, p)| matches!(p.quality, PoolQuality::Toxic | PoolQuality::Poor))
            .map(|(addr, _)| *addr)
            .collect()
    }

    // === Pattern Memory ===

    pub async fn learn_pattern(
        &self,
        pattern_id: &str,
        description: &str,
        conditions: Vec<String>,
    ) {
        let mut patterns = self.patterns.write().await;
        let entry = patterns
            .entry(pattern_id.to_string())
            .or_insert_with(|| PatternMemory {
                pattern_id: pattern_id.to_string(),
                description: description.to_string(),
                occurrence_count: 0,
                success_when_acted: 0,
                avg_profit_when_acted: 0,
                conditions,
                confidence: 0.5,
            });
        entry.occurrence_count += 1;
    }

    pub async fn pattern_result(&self, pattern_id: &str, success: bool, profit: i128) {
        let mut patterns = self.patterns.write().await;
        if let Some(p) = patterns.get_mut(pattern_id) {
            if success {
                p.success_when_acted += 1;
            }
            p.avg_profit_when_acted = (p.avg_profit_when_acted + profit) / 2;
            if p.occurrence_count > 0 {
                p.confidence = p.success_when_acted as f64 / p.occurrence_count as f64;
            }
        }
    }

    pub async fn get_confident_patterns(&self, min_confidence: f64) -> Vec<PatternMemory> {
        let patterns = self.patterns.read().await;
        patterns
            .values()
            .filter(|p| p.confidence >= min_confidence && p.occurrence_count >= 10)
            .cloned()
            .collect()
    }

    // === Blacklist/Whitelist ===

    pub async fn is_blacklisted(&self, address: Address) -> bool {
        self.blacklist.read().await.contains(&address)
    }

    pub async fn is_whitelisted(&self, address: Address) -> bool {
        self.whitelist.read().await.contains(&address)
    }

    pub async fn whitelist_token(&self, address: Address) {
        self.whitelist.write().await.insert(address);
        self.blacklist.write().await.remove(&address);
    }

    // === Pair Memory ===

    pub async fn mark_good_pair(&self, token0: Address, token1: Address) {
        let pair = if token0 < token1 {
            (token0, token1)
        } else {
            (token1, token0)
        };
        self.good_pairs.write().await.insert(pair);
        self.bad_pairs.write().await.remove(&pair);
    }

    pub async fn mark_bad_pair(&self, token0: Address, token1: Address) {
        let pair = if token0 < token1 {
            (token0, token1)
        } else {
            (token1, token0)
        };
        self.bad_pairs.write().await.insert(pair);
        self.good_pairs.write().await.remove(&pair);
    }

    pub async fn is_good_pair(&self, token0: Address, token1: Address) -> bool {
        let pair = if token0 < token1 {
            (token0, token1)
        } else {
            (token1, token0)
        };
        self.good_pairs.read().await.contains(&pair)
    }

    pub async fn get_pool_memory(&self, address: Address) -> Option<PoolMemory> {
        self.pools.read().await.get(&address).cloned()
    }

    pub async fn blacklist_token(&self, address: Address, _reason: String) {
        self.blacklist.write().await.insert(address);
    }

    // === Stats ===

    pub async fn stats(&self) -> MemoryStats {
        MemoryStats {
            tokens_known: self.tokens.read().await.len(),
            pools_known: self.pools.read().await.len(),
            patterns_learned: self.patterns.read().await.len(),
            blacklisted: self.blacklist.read().await.len(),
            whitelisted: self.whitelist.read().await.len(),
            good_pairs: self.good_pairs.read().await.len(),
            bad_pairs: self.bad_pairs.read().await.len(),
        }
    }
}

impl Default for MemoryBank {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct MemoryStats {
    pub tokens_known: usize,
    pub pools_known: usize,
    pub patterns_learned: usize,
    pub blacklisted: usize,
    pub whitelisted: usize,
    pub good_pairs: usize,
    pub bad_pairs: usize,
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub type SharedMemoryBank = Arc<MemoryBank>;

pub fn create_memory_bank() -> SharedMemoryBank {
    Arc::new(MemoryBank::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_token_memory() {
        let bank = MemoryBank::new();
        let token = Address::repeat_byte(1);

        bank.remember_token(token).await;
        bank.update_token(token, 1000, true, 50).await;
        bank.update_token(token, -500, false, 100).await;

        let trust = bank.get_token_trust(token).await;
        assert!(trust > 0);
    }

    #[tokio::test]
    async fn test_pool_quality() {
        let bank = MemoryBank::new();
        let pool = Address::repeat_byte(2);
        let t0 = Address::repeat_byte(3);
        let t1 = Address::repeat_byte(4);

        bank.remember_pool(pool, t0, t1, "uniswap_v2").await;

        // Simulate 15 trades with 60% success
        for i in 0..15 {
            bank.update_pool(
                pool,
                if i % 2 == 0 { 1000 } else { -500 },
                i % 5 != 0,
                200000,
            )
            .await;
        }

        let quality = bank.get_pool_quality(pool).await;
        assert!(!matches!(quality, PoolQuality::Toxic));
    }
}
