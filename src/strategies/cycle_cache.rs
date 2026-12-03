//! PHASE 2-3: Cycle Template Cache with Dirty Marking
//!
//! Precomputed cycle templates for ultra-fast route discovery.
//! Cycles are computed once at startup, then only "dirty" cycles are re-evaluated.
//!
//! Performance target: <10ms cycle discovery per block (vs 500-2000ms with DFS).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use parking_lot::RwLock;
use alloy::primitives::Address;
use super::pool_graph::{PoolGraph, DexType};

/// A precomputed cycle template
#[derive(Debug)]
pub struct CycleTemplate {
    /// Unique ID for this template
    pub id: u64,

    /// Sequence of pool addresses in the cycle
    pub pools: Vec<Address>,

    /// Sequence of tokens: [start, hop1, hop2, ..., start]
    pub tokens: Vec<Address>,

    /// DEX types for each hop
    pub dex_types: Vec<DexType>,

    /// Estimated base liquidity score (sum of pool scores)
    pub liquidity_score: AtomicU64,

    /// Whether this cycle includes at least one hub token
    pub has_hub_token: bool,

    /// Dirty flag: true if any pool in this cycle was updated
    dirty: AtomicBool,

    /// Last block this cycle was evaluated
    last_evaluated_block: AtomicU64,

    /// Historical success count (for ranking)
    success_count: AtomicU64,
}

impl Clone for CycleTemplate {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            pools: self.pools.clone(),
            tokens: self.tokens.clone(),
            dex_types: self.dex_types.clone(),
            liquidity_score: AtomicU64::new(self.liquidity_score.load(Ordering::Relaxed)),
            has_hub_token: self.has_hub_token,
            dirty: AtomicBool::new(self.dirty.load(Ordering::Relaxed)),
            last_evaluated_block: AtomicU64::new(self.last_evaluated_block.load(Ordering::Relaxed)),
            success_count: AtomicU64::new(self.success_count.load(Ordering::Relaxed)),
        }
    }
}

impl CycleTemplate {
    pub fn new(
        id: u64,
        pools: Vec<Address>,
        tokens: Vec<Address>,
        dex_types: Vec<DexType>,
        liquidity_score: u64,
        has_hub_token: bool,
    ) -> Self {
        Self {
            id,
            pools,
            tokens,
            dex_types,
            liquidity_score: AtomicU64::new(liquidity_score),
            has_hub_token,
            dirty: AtomicBool::new(true), // Start dirty for initial evaluation
            last_evaluated_block: AtomicU64::new(0),
            success_count: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn clear_dirty(&self, block: u64) {
        self.dirty.store(false, Ordering::Relaxed);
        self.last_evaluated_block.store(block, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_success(&self) {
        self.success_count.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn get_success_count(&self) -> u64 {
        self.success_count.load(Ordering::Relaxed)
    }

    /// Quick score for ranking (higher = better)
    #[inline]
    pub fn quick_score(&self) -> u64 {
        let hub_bonus = if self.has_hub_token { 1000 } else { 0 };
        let success_bonus = self.success_count.load(Ordering::Relaxed) * 100;
        self.liquidity_score
            .load(Ordering::Relaxed)
            .saturating_add(hub_bonus)
            .saturating_add(success_bonus)
    }

    #[inline]
    fn apply_pool_liquidity_delta(&self, old_score: u64, new_score: u64) {
        if new_score >= old_score {
            self.liquidity_score
                .fetch_add(new_score - old_score, Ordering::Relaxed);
        } else {
            self.liquidity_score
                .fetch_sub(old_score - new_score, Ordering::Relaxed);
        }
    }

    /// Number of hops in this cycle
    #[inline]
    pub fn hop_count(&self) -> usize {
        self.pools.len()
    }
}

/// Cache of precomputed cycle templates
pub struct CycleTemplateCache {
    /// All cycle templates, indexed by ID
    templates: RwLock<Vec<Arc<CycleTemplate>>>,

    /// Pool address -> list of template IDs that include this pool
    pool_to_templates: RwLock<HashMap<Address, Vec<u64>>>,

    /// Start token -> list of template IDs starting from this token
    token_to_templates: RwLock<HashMap<Address, Vec<u64>>>,

    /// Persistent cursor for block-wide scans. It survives cache rebuilds so
    /// the same high-liquidity prefix is not re-evaluated every rebuild cycle.
    block_scan_cursor: AtomicUsize,

    /// Statistics
    pub stats: CacheStats,
}

pub struct CacheStats {
    pub total_templates: AtomicU64,
    pub two_hop_count: AtomicU64,
    pub three_hop_count: AtomicU64,
    pub dirty_count: AtomicU64,
    pub last_build_ms: AtomicU64,
}

impl Default for CacheStats {
    fn default() -> Self {
        Self {
            total_templates: AtomicU64::new(0),
            two_hop_count: AtomicU64::new(0),
            three_hop_count: AtomicU64::new(0),
            dirty_count: AtomicU64::new(0),
            last_build_ms: AtomicU64::new(0),
        }
    }
}

impl CycleTemplateCache {
    pub fn new() -> Self {
        Self {
            templates: RwLock::new(Vec::with_capacity(100000)),
            pool_to_templates: RwLock::new(HashMap::with_capacity(50000)),
            token_to_templates: RwLock::new(HashMap::with_capacity(30000)),
            block_scan_cursor: AtomicUsize::new(0),
            stats: CacheStats::default(),
        }
    }

    /// Build cycle templates from the pool graph (called once at startup)
    ///
    /// This finds all 2-hop and 3-hop cycles through hub tokens.
    pub fn build_from_graph(&self, graph: &PoolGraph, hub_tokens: &[Address]) {
        let start = std::time::Instant::now();

        let mut templates = Vec::with_capacity(100000);
        let mut pool_to_templates: HashMap<Address, Vec<u64>> = HashMap::with_capacity(50000);
        let mut token_to_templates: HashMap<Address, Vec<u64>> = HashMap::with_capacity(30000);

        let mut template_id = 0u64;
        let mut two_hop = 0u64;
        let mut three_hop = 0u64;
        let three_hop_cap_per_hub = (50_000usize / hub_tokens.len().max(1)).max(1);

        // For each hub token, find all 2-hop and 3-hop cycles. A token pair can
        // have many pools (different DEXes and fee tiers), so enumerate every
        // edge between each pair instead of selecting the first one returned by
        // the adjacency list.
        for &start_token in hub_tokens {
            let mut hub_three_hop = 0usize;
            let neighbors_a = graph.get_neighbors(start_token);

            // 2-hop cycles: start -> A -> start
            'anchor: for (token_a, edge_sa) in &neighbors_a {
                // Every distinct pool pair can form its own 2-hop route.
                for edge_as in graph.find_direct_edges(*token_a, start_token) {
                    // Skip if same pool (can't use same pool twice)
                    if edge_sa.pool_address == edge_as.pool_address {
                        continue;
                    }

                    // Create 2-hop template
                    let template = Arc::new(CycleTemplate::new(
                        template_id,
                        vec![edge_sa.pool_address, edge_as.pool_address],
                        vec![start_token, *token_a, start_token],
                        vec![edge_sa.dex_type, edge_as.dex_type],
                        edge_sa.get_liquidity_score() + edge_as.get_liquidity_score(),
                        true, // starts from hub
                    ));

                    // Index by pools
                    pool_to_templates.entry(edge_sa.pool_address)
                        .or_default()
                        .push(template_id);
                    pool_to_templates.entry(edge_as.pool_address)
                        .or_default()
                        .push(template_id);

                    // Index by start token
                    token_to_templates.entry(start_token)
                        .or_default()
                        .push(template_id);

                    templates.push(template);
                    template_id += 1;
                    two_hop += 1;
                }

                // 3-hop cycles: start -> A -> B -> start
                let neighbors_b = graph.get_neighbors(*token_a);
                for (token_b, edge_ab) in &neighbors_b {
                    // Skip if token_b is start (would be 2-hop)
                    if *token_b == start_token {
                        continue;
                    }

                    // Skip same pool
                    if edge_ab.pool_address == edge_sa.pool_address {
                        continue;
                    }

                    // There can also be several closing pools from B to the
                    // anchor. Keep each valid combination so one duplicate pool
                    // cannot hide another DEX or fee tier.
                    for edge_bs in graph.find_direct_edges(*token_b, start_token) {
                        // Skip same pool
                        if edge_bs.pool_address == edge_sa.pool_address
                            || edge_bs.pool_address == edge_ab.pool_address
                        {
                            continue;
                        }

                        // Create 3-hop template
                        let template = Arc::new(CycleTemplate::new(
                            template_id,
                            vec![edge_sa.pool_address, edge_ab.pool_address, edge_bs.pool_address],
                            vec![start_token, *token_a, *token_b, start_token],
                            vec![edge_sa.dex_type, edge_ab.dex_type, edge_bs.dex_type],
                            edge_sa.get_liquidity_score()
                                + edge_ab.get_liquidity_score()
                                + edge_bs.get_liquidity_score(),
                            true,
                        ));

                        // Index by pools
                        pool_to_templates.entry(edge_sa.pool_address)
                            .or_default()
                            .push(template_id);
                        pool_to_templates.entry(edge_ab.pool_address)
                            .or_default()
                            .push(template_id);
                        pool_to_templates.entry(edge_bs.pool_address)
                            .or_default()
                            .push(template_id);

                        // Index by start token
                        token_to_templates.entry(start_token)
                            .or_default()
                            .push(template_id);

                        templates.push(template);
                        template_id += 1;
                        three_hop += 1;
                        hub_three_hop += 1;

                        // Divide the build budget across anchors so WETH's
                        // denser neighborhood cannot starve stable-token cycles.
                        if hub_three_hop >= three_hop_cap_per_hub {
                            break 'anchor;
                        }
                    }
                }
            }
        }

        let elapsed = start.elapsed().as_millis() as u64;

        // Store results
        *self.templates.write() = templates;
        *self.pool_to_templates.write() = pool_to_templates;
        *self.token_to_templates.write() = token_to_templates;

        // Update stats
        self.stats.total_templates.store(template_id, Ordering::Relaxed);
        self.stats.two_hop_count.store(two_hop, Ordering::Relaxed);
        self.stats.three_hop_count.store(three_hop, Ordering::Relaxed);
        self.stats.last_build_ms.store(elapsed, Ordering::Relaxed);

        tracing::info!(
            "[CYCLE_CACHE] Built: {} templates ({} 2-hop, {} 3-hop) in {}ms",
            template_id, two_hop, three_hop, elapsed
        );
    }

    /// Mark all cycles containing a pool as dirty (PHASE 3)
    #[inline]
    pub fn mark_pool_dirty(
        &self,
        pool_address: Address,
        liquidity_delta: Option<(u64, u64)>,
    ) {
        let p2t = self.pool_to_templates.read();
        let templates = self.templates.read();

        if let Some(template_ids) = p2t.get(&pool_address) {
            let mut dirty_count = 0u64;
            for &id in template_ids {
                if let Some(template) = templates.get(id as usize) {
                    if let Some((old_score, new_score)) = liquidity_delta {
                        template.apply_pool_liquidity_delta(old_score, new_score);
                    }
                    if !template.is_dirty() {
                        template.mark_dirty();
                        dirty_count += 1;
                    }
                }
            }
            self.stats.dirty_count.fetch_add(dirty_count, Ordering::Relaxed);
        }
    }

    /// Get all dirty cycles for evaluation, sorted by score
    pub fn get_dirty_cycles(&self, max_count: usize) -> Vec<Arc<CycleTemplate>> {
        let templates = self.templates.read();

        let mut dirty: Vec<Arc<CycleTemplate>> = templates
            .iter()
            .filter(|t| t.is_dirty())
            .cloned()
            .collect();

        let take = max_count.min(dirty.len());
        if take == 0 {
            return dirty;
        }

        // Select the best N first, then sort only that small result set. Sorting
        // every dirty template on each PoolUpdate made the hot path O(n log n)
        // even though callers consume at most 10 or 100 routes.
        let by_score = |a: &Arc<CycleTemplate>, b: &Arc<CycleTemplate>| {
            b.quick_score().cmp(&a.quick_score())
        };
        if take < dirty.len() {
            dirty.select_nth_unstable_by(take - 1, by_score);
        }
        dirty.truncate(take);
        dirty.sort_by(by_score);
        dirty
    }

    /// Get a bounded, rotating slice of templates for block-wide discovery.
    /// Pool-update callers should continue using `get_dirty_cycles`, which
    /// prioritizes the most liquid affected routes. The cursor survives graph
    /// cache rebuilds and prevents the block scan from restarting at template 0.
    pub fn get_dirty_cycles_window(&self, max_count: usize) -> Vec<Arc<CycleTemplate>> {
        if max_count == 0 {
            return Vec::new();
        }

        let templates = self.templates.read();
        let len = templates.len();
        if len == 0 {
            return Vec::new();
        }

        let start = self.block_scan_cursor.fetch_add(max_count, Ordering::Relaxed) % len;
        let window = max_count.min(len);
        let mut dirty = Vec::with_capacity(window);
        for offset in 0..window {
            let template = &templates[(start + offset) % len];
            if template.is_dirty() {
                dirty.push(Arc::clone(template));
            }
        }

        dirty.sort_by(|a, b| b.quick_score().cmp(&a.quick_score()));
        dirty
    }

    /// Get cycles starting from a specific token
    pub fn get_cycles_for_token(&self, token: Address, max_count: usize) -> Vec<Arc<CycleTemplate>> {
        let t2t = self.token_to_templates.read();
        let templates = self.templates.read();

        let mut result = Vec::with_capacity(max_count);

        if let Some(template_ids) = t2t.get(&token) {
            for &id in template_ids.iter().take(max_count * 2) {
                if let Some(template) = templates.get(id as usize) {
                    if template.is_dirty() {
                        result.push(template.clone());
                        if result.len() >= max_count {
                            break;
                        }
                    }
                }
            }
        }

        result
    }

    /// Reset dirty count (for stats)
    pub fn reset_dirty_count(&self) {
        self.stats.dirty_count.store(0, Ordering::Relaxed);
    }

    /// Get total template count
    pub fn len(&self) -> usize {
        self.templates.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for CycleTemplateCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::pool::{Pool, PoolVariant, UniswapV2Pool};
    use crate::state::State;
    use alloy::primitives::address;

    const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

    fn v2_pool(address: Address, token0: Address, token1: Address) -> Pool {
        Pool {
            address,
            token0,
            token1,
            last_updated_block: 100,
            variant: PoolVariant::UniswapV2(UniswapV2Pool {
                reserve0: 1_000_000_000_000_000_000,
                reserve1: 1_000_000_000_000_000_000,
                fee: 30,
            }),
        }
    }

    #[test]
    fn cycle_cache_keeps_alternate_pools_for_two_and_three_hop_routes() {
        let state = State::new();
        let token_a = Address::repeat_byte(0xaa);
        let token_b = Address::repeat_byte(0xbb);
        let weth_a = Address::repeat_byte(0x11);
        let a_b = Address::repeat_byte(0x12);
        let b_weth_1 = Address::repeat_byte(0x13);
        let b_weth_2 = Address::repeat_byte(0x14);

        state.update_pool(v2_pool(weth_a, WETH, token_a));
        state.update_pool(v2_pool(a_b, token_a, token_b));
        state.update_pool(v2_pool(b_weth_1, token_b, WETH));
        state.update_pool(v2_pool(b_weth_2, token_b, WETH));

        let graph = PoolGraph::new();
        graph.build_from_state(&state);
        assert_eq!(graph.find_direct_edges(token_b, WETH).len(), 2);

        let cache = CycleTemplateCache::new();
        cache.build_from_graph(&graph, &[WETH]);
        let cycles = cache.get_dirty_cycles(100);

        assert!(cycles.iter().any(|cycle| {
            cycle.pools.len() == 2
                && cycle.pools.contains(&b_weth_1)
                && cycle.pools.contains(&b_weth_2)
        }));
        assert!(cycles.iter().any(|cycle| {
            cycle.pools == vec![weth_a, a_b, b_weth_1]
                && cycle.tokens == vec![WETH, token_a, token_b, WETH]
        }));
        assert!(cycles.iter().any(|cycle| {
            cycle.pools == vec![weth_a, a_b, b_weth_2]
                && cycle.tokens == vec![WETH, token_a, token_b, WETH]
        }));
    }
}
