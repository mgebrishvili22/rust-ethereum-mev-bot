//! UniswapV3 Tick Analyzer - Deep analysis of concentrated liquidity
//! Competitors excel at exploiting tick-level inefficiencies

use alloy::primitives::{Address, U256};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Tick spacing for different fee tiers
pub const TICK_SPACINGS: [(u32, i32); 4] = [
    (100, 1),     // 0.01% fee
    (500, 10),    // 0.05% fee
    (3000, 60),   // 0.3% fee
    (10000, 200), // 1% fee
];

/// Liquidity position in a tick range
#[derive(Debug, Clone)]
pub struct LiquidityPosition {
    pub tick_lower: i32,
    pub tick_upper: i32,
    pub liquidity: u128,
    pub owner: Address,
}

/// V3 pool tick data
#[derive(Debug, Clone)]
pub struct V3PoolTicks {
    pub pool: Address,
    pub token0: Address,
    pub token1: Address,
    pub fee: u32,
    pub tick_spacing: i32,
    pub current_tick: i32,
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick_data: HashMap<i32, (u128, i128)>,
    pub positions: Vec<LiquidityPosition>,
}

/// Tick-level opportunity
#[derive(Debug, Clone)]
pub struct TickOpportunity {
    pub pool: Address,
    pub opportunity_type: TickOpportunityType,
    pub from_tick: i32,
    pub to_tick: i32,
    pub estimated_profit_bps: u32,
    pub liquidity_to_move: U256,
    pub confidence: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickOpportunityType {
    LiquidityGap,
    PriceDiscontinuity,
    JitLiquidity,
    TickCrossArb,
    ConcentratedArb,
}

pub struct V3TickAnalyzer {
    pools: RwLock<HashMap<Address, V3PoolTicks>>,
    opportunities: RwLock<Vec<TickOpportunity>>,
    ticks_analyzed: RwLock<u64>,
}

impl V3TickAnalyzer {
    pub fn new() -> Self {
        Self {
            pools: RwLock::new(HashMap::new()),
            opportunities: RwLock::new(Vec::new()),
            ticks_analyzed: RwLock::new(0),
        }
    }

    pub async fn register_pool(&self, pool: V3PoolTicks) {
        self.pools.write().await.insert(pool.pool, pool);
    }

    pub async fn update_tick(
        &self,
        pool: Address,
        tick: i32,
        liquidity_gross: u128,
        liquidity_net: i128,
    ) {
        let mut pools = self.pools.write().await;
        if let Some(p) = pools.get_mut(&pool) {
            p.tick_data.insert(tick, (liquidity_gross, liquidity_net));
        }
        *self.ticks_analyzed.write().await += 1;
    }

    pub async fn analyze_opportunities(&self) {
        let pools = self.pools.read().await;
        let mut new_opportunities = Vec::new();

        for (addr, pool) in pools.iter() {
            let gaps = self.find_liquidity_gaps(pool);
            for gap in gaps {
                new_opportunities.push(TickOpportunity {
                    pool: *addr,
                    opportunity_type: TickOpportunityType::LiquidityGap,
                    from_tick: gap.0,
                    to_tick: gap.1,
                    estimated_profit_bps: 10,
                    liquidity_to_move: U256::ZERO,
                    confidence: 0.6,
                });
            }

            if pool.liquidity < 1_000_000_000_000_000_000u128 {
                let lower = pool.current_tick - pool.tick_spacing;
                let upper = pool.current_tick + pool.tick_spacing;
                new_opportunities.push(TickOpportunity {
                    pool: pool.pool,
                    opportunity_type: TickOpportunityType::JitLiquidity,
                    from_tick: lower,
                    to_tick: upper,
                    estimated_profit_bps: 15,
                    liquidity_to_move: U256::ZERO,
                    confidence: 0.4,
                });
            }
        }

        *self.opportunities.write().await = new_opportunities;
    }

    fn find_liquidity_gaps(&self, pool: &V3PoolTicks) -> Vec<(i32, i32)> {
        let mut gaps = Vec::new();
        let current = pool.current_tick;
        let spacing = pool.tick_spacing;
        let mut prev_liq = 0u128;

        for i in -10..=10 {
            let tick = current - (current % spacing) + i * spacing;
            let liq = pool.tick_data.get(&tick).map(|(g, _)| *g).unwrap_or(0);
            if prev_liq > 0 && liq == 0 {
                gaps.push((tick - spacing, tick));
            }
            prev_liq = liq;
        }
        gaps
    }

    pub async fn best_opportunities(&self, limit: usize) -> Vec<TickOpportunity> {
        let opps = self.opportunities.read().await;
        let mut sorted = opps.clone();
        sorted.sort_by(|a, b| {
            let score_a = a.estimated_profit_bps as f64 * a.confidence;
            let score_b = b.estimated_profit_bps as f64 * b.confidence;
            score_b.partial_cmp(&score_a).unwrap()
        });
        sorted.into_iter().take(limit).collect()
    }

    pub async fn stats(&self) -> V3TickStats {
        let pools = self.pools.read().await;
        let opps = self.opportunities.read().await;
        let total_ticks: usize = pools.values().map(|p| p.tick_data.len()).sum();

        V3TickStats {
            pools_tracked: pools.len(),
            total_ticks,
            ticks_analyzed: *self.ticks_analyzed.read().await,
            opportunities_found: opps.len(),
        }
    }
}

impl Default for V3TickAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct V3TickStats {
    pub pools_tracked: usize,
    pub total_ticks: usize,
    pub ticks_analyzed: u64,
    pub opportunities_found: usize,
}

pub type SharedV3TickAnalyzer = Arc<V3TickAnalyzer>;

pub fn create_v3_tick_analyzer() -> SharedV3TickAnalyzer {
    Arc::new(V3TickAnalyzer::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_v3_tick_analyzer() {
        let analyzer = V3TickAnalyzer::new();
        let pool = V3PoolTicks {
            pool: Address::repeat_byte(1),
            token0: Address::repeat_byte(10),
            token1: Address::repeat_byte(11),
            fee: 3000,
            tick_spacing: 60,
            current_tick: 100000,
            sqrt_price_x96: U256::from(1u64) << 96,
            liquidity: 1_000_000_000_000_000_000u128,
            tick_data: HashMap::new(),
            positions: Vec::new(),
        };

        analyzer.register_pool(pool).await;
        let stats = analyzer.stats().await;
        assert_eq!(stats.pools_tracked, 1);
    }
}
