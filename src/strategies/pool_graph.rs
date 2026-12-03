//! PHASE 1: Global Pool Graph
//!
//! Ultra-fast graph structure for cycle discovery.
//! Built once at startup, updated incrementally on pool events.
//!
//! Performance target: <1ms graph updates, <5ms cycle lookups.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use parking_lot::RwLock;
use alloy::primitives::{address, Address, U256, U512};
use crate::state::pool::{Pool, PoolVariant};
use crate::state::State;

const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const USDT: Address = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
const DAI: Address = address!("6B175474E89094C44Da98b954EedeAC495271d0F");

fn known_token_usd_quote(token: Address, eth_price_usd: f64) -> Option<(u8, f64)> {
    if token == WETH && eth_price_usd.is_finite() && eth_price_usd > 0.0 {
        Some((18, eth_price_usd))
    } else if token == USDC || token == USDT {
        Some((6, 1.0))
    } else if token == DAI {
        Some((18, 1.0))
    } else {
        None
    }
}

fn reserve_value_usd(amount: u128, token: Address, eth_price_usd: f64) -> Option<f64> {
    let (decimals, price) = known_token_usd_quote(token, eth_price_usd)?;
    let value = amount as f64 / 10_f64.powi(decimals as i32) * price;
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn depth_score_usd(depth_usd: f64) -> Option<u64> {
    if !depth_usd.is_finite() || depth_usd < 0.0 {
        return None;
    }
    if depth_usd == 0.0 {
        return Some(0);
    }
    // Log scale keeps deep pools distinguishable without letting reserve size
    // overwhelm every other route heuristic.
    Some((depth_usd.log10().max(0.0) * 1_000.0).round().min(10_000.0) as u64)
}

fn v3_virtual_reserves(sqrt_price_x96: U256, liquidity: u128) -> Option<(u128, u128)> {
    if sqrt_price_x96.is_zero() || liquidity == 0 {
        return None;
    }
    let q96 = U512::from(1u8) << 96usize;
    let sqrt = U512::from(sqrt_price_x96);
    let liq = U512::from(liquidity);
    let reserve0 = liq * q96 / sqrt;
    let reserve1 = liq * sqrt / q96;
    let max = U512::from(u128::MAX);
    if reserve0 > max || reserve1 > max {
        return None;
    }
    Some((reserve0.to::<u128>(), reserve1.to::<u128>()))
}

fn pair_reserves(pool: &Pool) -> Option<(u128, u128)> {
    match &pool.variant {
        PoolVariant::UniswapV2(v2) => Some((v2.reserve0, v2.reserve1)),
        PoolVariant::UniswapV3(v3) => v3_virtual_reserves(v3.sqrt_price_x96, v3.liquidity),
        PoolVariant::UniswapV4(v4) => v3_virtual_reserves(v4.sqrt_price_x96, v4.liquidity),
        PoolVariant::FluidDex(fluid) => Some((fluid.reserve0, fluid.reserve1)),
        PoolVariant::Dodo(dodo) => {
            if dodo.base_token == pool.token0 && dodo.quote_token == pool.token1 {
                Some((dodo.base_reserve, dodo.quote_reserve))
            } else if dodo.base_token == pool.token1 && dodo.quote_token == pool.token0 {
                Some((dodo.quote_reserve, dodo.base_reserve))
            } else {
                None
            }
        }
        PoolVariant::Curve(curve) => {
            let i0 = curve.coins.iter().position(|token| *token == pool.token0)?;
            let i1 = curve.coins.iter().position(|token| *token == pool.token1)?;
            Some((*curve.balances.get(i0)?, *curve.balances.get(i1)?))
        }
        PoolVariant::CurveV2(curve) => {
            let i0 = curve.coins.iter().position(|token| *token == pool.token0)?;
            let i1 = curve.coins.iter().position(|token| *token == pool.token1)?;
            Some((*curve.balances.get(i0)?, *curve.balances.get(i1)?))
        }
        PoolVariant::BalancerV2(balancer) => {
            let i0 = balancer.tokens.iter().position(|token| *token == pool.token0)?;
            let i1 = balancer.tokens.iter().position(|token| *token == pool.token1)?;
            Some((*balancer.balances.get(i0)?, *balancer.balances.get(i1)?))
        }
        _ => None,
    }
}

fn pool_liquidity_score(pool: &Pool, eth_price_usd: f64) -> Option<u64> {
    let (reserve0, reserve1) = pair_reserves(pool)?;
    let value0 = reserve_value_usd(reserve0, pool.token0, eth_price_usd);
    let value1 = reserve_value_usd(reserve1, pool.token1, eth_price_usd);
    let depth_usd = match (value0, value1) {
        (Some(a), Some(b)) => a.min(b) * 2.0,
        (Some(value), None) | (None, Some(value)) => value * 2.0,
        (None, None) => return None,
    };
    depth_score_usd(depth_usd)
}

/// Edge in the pool graph representing a liquidity pool
#[derive(Debug)]
pub struct PoolEdge {
    pub pool_address: Address,
    pub dex_type: DexType,
    pub token_in: Address,
    pub token_out: Address,
    pub fee_bps: u32,
    pub last_update_block: AtomicU64,
    pub liquidity_score: AtomicU64, // scaled 0-10000
}

impl Clone for PoolEdge {
    fn clone(&self) -> Self {
        Self {
            pool_address: self.pool_address,
            dex_type: self.dex_type,
            token_in: self.token_in,
            token_out: self.token_out,
            fee_bps: self.fee_bps,
            last_update_block: AtomicU64::new(self.last_update_block.load(Ordering::Relaxed)),
            liquidity_score: AtomicU64::new(self.liquidity_score.load(Ordering::Relaxed)),
        }
    }
}

impl PoolEdge {
    pub fn from_pool(pool: &Pool, token_in: Address, token_out: Address) -> Self {
        Self::from_pool_with_eth_price(pool, token_in, token_out, 3_000.0)
    }

    fn from_pool_with_eth_price(
        pool: &Pool,
        token_in: Address,
        token_out: Address,
        eth_price_usd: f64,
    ) -> Self {
        let (dex_type, fee_bps, fallback_liq_score) = match &pool.variant {
            PoolVariant::UniswapV2(v2) => {
                let liq = (v2.reserve0.saturating_add(v2.reserve1) / 1_000_000_000_000_000)
                    .min(u64::MAX as u128) as u64;
                (DexType::UniswapV2, v2.fee, liq.min(10000))
            }
            PoolVariant::UniswapV3(v3) => {
                let liq = (v3.liquidity / 1_000_000_000_000) as u64;
                (DexType::UniswapV3, v3.fee, liq.min(10000))
            }
            PoolVariant::UniswapV4(v4) => {
                let liq = (v4.liquidity / 1_000_000_000_000) as u64;
                (DexType::UniswapV4, v4.fee, liq.min(10000))
            }
            PoolVariant::Curve(_) => (DexType::Curve, 4, 5000), // ~0.04% fee
            PoolVariant::BalancerV2(bal) => (DexType::Balancer, bal.swap_fee, 5000),
            PoolVariant::FluidDex(_) => (DexType::FluidDex, 30, 3000),
            PoolVariant::Dodo(_) => (DexType::Dodo, 30, 2000),
            PoolVariant::Bancor(_) => (DexType::Bancor, 30, 1000),
            PoolVariant::Maverick(mav) => (DexType::Maverick, mav.fee / 100, 4000), // ppm -> bps
            PoolVariant::AaveV3(aave) => (DexType::AaveV3, aave.borrow_rate_bps, 8000),
            PoolVariant::MakerPSM(psm) => (DexType::AaveV3, psm.fee_in_bps, 9000),
            PoolVariant::CurveV2(c2) => (DexType::Curve, c2.mid_fee as u32, 5000),
            PoolVariant::CowSwapSettlement(_) => (DexType::UniswapV3, 0, 1000),
        };
        let liq_score = pool_liquidity_score(pool, eth_price_usd)
            .unwrap_or(fallback_liq_score)
            .min(10_000);

        Self {
            pool_address: pool.address,
            dex_type,
            token_in,
            token_out,
            fee_bps,
            last_update_block: AtomicU64::new(pool.last_updated_block),
            liquidity_score: AtomicU64::new(liq_score),
        }
    }

    #[inline]
    pub fn update_block(&self, block: u64) {
        self.last_update_block.fetch_max(block, Ordering::Relaxed);
    }

    #[inline]
    pub fn get_liquidity_score(&self) -> u64 {
        self.liquidity_score.load(Ordering::Relaxed)
    }

    #[inline]
    fn set_liquidity_score(&self, score: u64) {
        self.liquidity_score.store(score, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DexType {
    UniswapV2,
    UniswapV3,
    UniswapV4,
    Curve,
    Balancer,
    FluidDex,
    Dodo,
    Bancor,
    Maverick,
    AaveV3,
}

impl DexType {
    pub fn as_str(&self) -> &'static str {
        match self {
            DexType::UniswapV2 => "V2",
            DexType::UniswapV3 => "V3",
            DexType::UniswapV4 => "V4",
            DexType::Curve => "CURVE",
            DexType::Balancer => "BAL",
            DexType::FluidDex => "FLUID",
            DexType::Dodo => "DODO",
            DexType::Bancor => "BANCOR",
            DexType::Maverick => "MAVERICK",
            DexType::AaveV3 => "AAVE",
        }
    }
}

/// Global token graph with adjacency lists
///
/// Structure: token -> Vec<(neighbor_token, edge)>
///
/// This allows O(1) lookup of all pools connecting token A to any token B.
pub struct PoolGraph {
    /// Adjacency list: token -> list of (neighbor, edge)
    adjacency: RwLock<HashMap<Address, Vec<(Address, Arc<PoolEdge>)>>>,

    /// Pool address -> edge lookup for fast updates
    pool_edges: RwLock<HashMap<Address, Vec<Arc<PoolEdge>>>>,

    /// Hub tokens (WETH, USDC, USDT, DAI, WBTC) for prioritized search
    hub_tokens: HashSet<Address>,

    /// Statistics
    pub stats: GraphStats,
}

pub struct GraphStats {
    pub total_nodes: AtomicU64,
    pub total_edges: AtomicU64,
    pub updates_count: AtomicU64,
    pub last_build_ms: AtomicU64,
}

impl Default for GraphStats {
    fn default() -> Self {
        Self {
            total_nodes: AtomicU64::new(0),
            total_edges: AtomicU64::new(0),
            updates_count: AtomicU64::new(0),
            last_build_ms: AtomicU64::new(0),
        }
    }
}

impl PoolGraph {
    pub fn new() -> Self {
        use alloy::primitives::address;

        let mut hub_tokens = HashSet::new();
        hub_tokens.insert(address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2")); // WETH
        hub_tokens.insert(address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48")); // USDC
        hub_tokens.insert(address!("dAC17F958D2ee523a2206206994597C13D831ec7")); // USDT
        hub_tokens.insert(address!("6B175474E89094C44Da98b954EedeAC495271d0F")); // DAI
        hub_tokens.insert(address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599")); // WBTC

        Self {
            adjacency: RwLock::new(HashMap::with_capacity(50000)),
            pool_edges: RwLock::new(HashMap::with_capacity(60000)),
            hub_tokens,
            stats: GraphStats::default(),
        }
    }

    /// Build the graph from state (called once at startup)
    pub fn build_from_state(&self, state: &State) {
        self.build_from_state_with_eth_price(state, 3_000.0);
    }

    /// Build with the current ETH/USD quote so anchor-pool liquidity is ranked
    /// in comparable USD depth instead of adding raw reserves with mixed decimals.
    pub fn build_from_state_with_eth_price(&self, state: &State, eth_price_usd: f64) {
        let start = std::time::Instant::now();

        let mut adjacency = HashMap::with_capacity(50000);
        let mut pool_edges = HashMap::with_capacity(60000);
        let mut edge_count = 0u64;

        for entry in state.pools.iter() {
            let pool = entry.value();

            // Skip dead pools
            if !Self::is_pool_usable(pool) {
                continue;
            }

            // Create edges for both directions
            let edge_01 = Arc::new(PoolEdge::from_pool_with_eth_price(
                pool,
                pool.token0,
                pool.token1,
                eth_price_usd,
            ));
            let edge_10 = Arc::new(PoolEdge::from_pool_with_eth_price(
                pool,
                pool.token1,
                pool.token0,
                eth_price_usd,
            ));

            // Add to adjacency lists
            adjacency.entry(pool.token0)
                .or_insert_with(Vec::new)
                .push((pool.token1, edge_01.clone()));

            adjacency.entry(pool.token1)
                .or_insert_with(Vec::new)
                .push((pool.token0, edge_10.clone()));

            // Store for fast pool lookup
            pool_edges.insert(pool.address, vec![edge_01, edge_10]);
            edge_count += 2;
        }

        // Stable, liquidity-first adjacency ordering gives cycle-cache rebuilds
        // the same route order while letting the capped template builder see
        // stronger edges first. The block-scan cursor can then resume where it
        // left off instead of revisiting the same prefix.
        for neighbors in adjacency.values_mut() {
            neighbors.sort_by(|(token_a, edge_a), (token_b, edge_b)| {
                edge_b
                    .get_liquidity_score()
                    .cmp(&edge_a.get_liquidity_score())
                    .then_with(|| token_a.cmp(token_b))
                    .then_with(|| edge_a.pool_address.cmp(&edge_b.pool_address))
            });
        }

        let node_count = adjacency.len() as u64;

        // Swap in new graph data
        *self.adjacency.write() = adjacency;
        *self.pool_edges.write() = pool_edges;

        let elapsed = start.elapsed().as_millis() as u64;
        self.stats.total_nodes.store(node_count, Ordering::Relaxed);
        self.stats.total_edges.store(edge_count, Ordering::Relaxed);
        self.stats.last_build_ms.store(elapsed, Ordering::Relaxed);

        tracing::info!(
            "[POOL_GRAPH] Built: {} nodes, {} edges in {}ms",
            node_count, edge_count, elapsed
        );
    }

    /// Incremental update when a pool changes (PHASE 3)
    #[inline]
    pub fn update_pool(
        &self,
        pool: &Pool,
        block: u64,
        eth_price_usd: f64,
    ) -> Option<(u64, u64)> {
        let refreshed = Self::is_pool_usable(pool).then(|| {
            PoolEdge::from_pool_with_eth_price(pool, pool.token0, pool.token1, eth_price_usd)
                .get_liquidity_score()
        });
        let new_score = refreshed.unwrap_or(0);
        let update_block = block.max(pool.last_updated_block);
        let old_score = {
            let mut pool_edges = self.pool_edges.write();
            let edges = pool_edges.get_mut(&pool.address)?;
            let first = edges.first()?;
            if update_block < first.last_update_block.load(Ordering::Relaxed) {
                return None;
            }
            let old_score = first.get_liquidity_score();
            for edge in edges {
                edge.update_block(update_block);
                edge.set_liquidity_score(new_score);
            }
            old_score
        };

        if old_score != new_score {
            let mut adjacency = self.adjacency.write();
            for token in [pool.token0, pool.token1] {
                if let Some(neighbors) = adjacency.get_mut(&token) {
                    neighbors.sort_by(|(token_a, edge_a), (token_b, edge_b)| {
                        edge_b
                            .get_liquidity_score()
                            .cmp(&edge_a.get_liquidity_score())
                            .then_with(|| token_a.cmp(token_b))
                            .then_with(|| edge_a.pool_address.cmp(&edge_b.pool_address))
                    });
                }
            }
        }
        self.stats.updates_count.fetch_add(1, Ordering::Relaxed);
        Some((old_score, new_score))
    }

    /// Get all neighbors of a token with their connecting edges
    #[inline]
    pub fn get_neighbors(&self, token: Address) -> Vec<(Address, Arc<PoolEdge>)> {
        self.adjacency.read()
            .get(&token)
            .cloned()
            .unwrap_or_default()
    }

    /// Check if token is a hub (high-traffic token)
    #[inline]
    pub fn is_hub_token(&self, token: &Address) -> bool {
        self.hub_tokens.contains(token)
    }

    /// Get all edges for a specific pool
    #[inline]
    pub fn get_pool_edges(&self, pool_address: &Address) -> Option<Vec<Arc<PoolEdge>>> {
        self.pool_edges.read().get(pool_address).cloned()
    }

    /// Find direct path between two tokens (1-hop)
    #[inline]
    pub fn find_direct_edge(&self, from: Address, to: Address) -> Option<Arc<PoolEdge>> {
        let adj = self.adjacency.read();
        if let Some(neighbors) = adj.get(&from) {
            for (neighbor, edge) in neighbors {
                if *neighbor == to {
                    return Some(edge.clone());
                }
            }
        }
        None
    }

    /// Get every pool that connects two tokens. Multiple venues commonly trade
    /// the same pair; callers building routes must consider all of them rather
    /// than whichever pool happened to be inserted first.
    #[inline]
    pub fn find_direct_edges(&self, from: Address, to: Address) -> Vec<Arc<PoolEdge>> {
        self.adjacency
            .read()
            .get(&from)
            .map(|neighbors| {
                let mut edges = Vec::new();
                for (neighbor, edge) in neighbors {
                    if *neighbor == to {
                        edges.push(Arc::clone(edge));
                    }
                }
                edges
            })
            .unwrap_or_default()
    }

    fn is_pool_usable(pool: &Pool) -> bool {
        if pool.last_updated_block == 0 {
            return false;
        }
        match &pool.variant {
            PoolVariant::UniswapV2(v2) => v2.reserve0 > 0 && v2.reserve1 > 0,
            PoolVariant::UniswapV3(v3) => v3.liquidity > 0,
            PoolVariant::UniswapV4(v4) => v4.liquidity > 0,
            PoolVariant::Curve(curve) => {
                curve.a > 0
                    && curve.coins.iter().position(|token| *token == pool.token0)
                        .and_then(|i| curve.balances.get(i))
                        .is_some_and(|balance| *balance > 0)
                    && curve.coins.iter().position(|token| *token == pool.token1)
                        .and_then(|i| curve.balances.get(i))
                        .is_some_and(|balance| *balance > 0)
            }
            PoolVariant::BalancerV2(balancer) => {
                balancer.tokens.iter().position(|token| *token == pool.token0)
                    .and_then(|i| balancer.balances.get(i))
                    .is_some_and(|balance| *balance > 0)
                    && balancer.tokens.iter().position(|token| *token == pool.token1)
                        .and_then(|i| balancer.balances.get(i))
                        .is_some_and(|balance| *balance > 0)
            }
            PoolVariant::FluidDex(fluid) => fluid.reserve0 > 0 && fluid.reserve1 > 0,
            PoolVariant::Dodo(dodo) => {
                dodo.base_reserve > 0
                    && dodo.quote_reserve > 0
                    && ((dodo.base_token == pool.token0 && dodo.quote_token == pool.token1)
                        || (dodo.base_token == pool.token1 && dodo.quote_token == pool.token0))
            }
            // Keep the cycle universe limited to variants with both a usable
            // quote path and an executor encoder. Other strategies may route
            // additional pool kinds independently.
            _ => false,
        }
    }

    pub fn can_route_pool(pool: &Pool) -> bool {
        Self::is_pool_usable(pool)
    }

    pub fn has_pool(&self, pool_address: &Address) -> bool {
        self.pool_edges.read().contains_key(pool_address)
    }
}

impl Default for PoolGraph {
    fn default() -> Self {
        Self::new()
    }
}
