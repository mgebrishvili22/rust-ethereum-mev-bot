//! Pool Heatmap Engine
//!
//! Tracks per-pool mempool activity and computes heat scores to identify
//! "hot pools" — pools with concentrated pending swap activity.
//!
//! Architecture:
//!   PendingTx → record() → per-pool activity accumulation
//!   NewBlock  → compute_hot_pools() → sorted heat ranking → top-N selection
//!
//! Heat Score Formula (per pool, per window):
//!   heat = 0.40 × swap_count_norm
//!        + 0.30 × volume_norm
//!        + 0.20 × imbalance_ratio
//!        + 0.10 × trader_diversity_norm
//!
//! With ~55k pools, this concentrates attention on the 50-100 most active
//! pools in the current mempool window, reducing simulation waste.

use alloy::primitives::Address;
use std::collections::{HashMap, HashSet};
use std::time::Instant;
use tracing::info;

use crate::state::State;
use crate::strategies::backrun::impact::estimate_trade_usd;
use crate::types::PendingTransaction;

// ============================================================================
// Constants
// ============================================================================

/// Rolling window for activity accumulation (seconds)
const HEATMAP_WINDOW_SECS: u64 = 15;
/// Maximum number of hot pools to select
const MAX_HOT_POOLS: usize = 100;
/// Minimum swaps to even consider a pool "hot"
const MIN_SWAPS_FOR_HOT: usize = 2;

// ============================================================================
// Per-Pool Activity Record
// ============================================================================

/// Accumulated activity for a single pool within the current window.
struct PoolActivity {
    /// Timestamps of swaps touching this pool (for window pruning)
    swap_times: Vec<Instant>,
    /// Total USD volume through this pool in the window
    total_volume_usd: f64,
    /// Volume going in each direction (token0→token1 vs token1→token0)
    volume_direction_a: f64,
    volume_direction_b: f64,
    /// Unique sender addresses (trader diversity)
    unique_senders: HashSet<Address>,
}

impl PoolActivity {
    fn new() -> Self {
        Self {
            swap_times: Vec::new(),
            total_volume_usd: 0.0,
            volume_direction_a: 0.0,
            volume_direction_b: 0.0,
            unique_senders: HashSet::new(),
        }
    }

    /// Record a new swap event for this pool.
    fn record_swap(&mut self, now: Instant, volume_usd: f64, direction_is_a: bool, sender: Address) {
        self.swap_times.push(now);
        self.total_volume_usd += volume_usd;
        if direction_is_a {
            self.volume_direction_a += volume_usd;
        } else {
            self.volume_direction_b += volume_usd;
        }
        self.unique_senders.insert(sender);
    }

    /// Prune old entries outside the rolling window.
    fn prune(&mut self, cutoff: Instant) {
        // Remove old timestamps
        self.swap_times.retain(|t| *t >= cutoff);
    }

    /// Number of swaps in the current window.
    fn swap_count(&self) -> usize {
        self.swap_times.len()
    }

    /// Imbalance ratio: how one-sided the flow is (0.0 = balanced, 1.0 = fully one-sided).
    fn imbalance_ratio(&self) -> f64 {
        let total = self.volume_direction_a + self.volume_direction_b;
        if total < 1.0 {
            return 0.0;
        }
        let dominant = self.volume_direction_a.max(self.volume_direction_b);
        // ratio ∈ [0.5, 1.0] → normalize to [0.0, 1.0]
        ((dominant / total) - 0.5) * 2.0
    }

    /// Number of unique traders.
    fn trader_count(&self) -> usize {
        self.unique_senders.len()
    }
}

// ============================================================================
// Telemetry
// ============================================================================

struct HeatmapTelemetry {
    pools_tracked: u64,
    hot_pools_selected: u64,
    total_swaps_recorded: u64,
    top_heat_score: f64,
}

impl HeatmapTelemetry {
    fn new() -> Self {
        Self {
            pools_tracked: 0,
            hot_pools_selected: 0,
            total_swaps_recorded: 0,
            top_heat_score: 0.0,
        }
    }

    fn log_and_reset(&mut self, block_number: u64) {
        info!(
            "[POOL-HEATMAP] block={} tracked={} hot={} swaps={} top_heat={:.4}",
            block_number, self.pools_tracked, self.hot_pools_selected,
            self.total_swaps_recorded, self.top_heat_score,
        );
        self.pools_tracked = 0;
        self.hot_pools_selected = 0;
        self.total_swaps_recorded = 0;
        self.top_heat_score = 0.0;
    }
}

// ============================================================================
// Pool Heatmap Engine
// ============================================================================

/// Tracks mempool activity per pool and selects "hot pools" for prioritized
/// simulation. Designed as a shared service queried by other modules.
pub struct PoolHeatmapEngine {
    /// Per-pool activity accumulator
    activity: HashMap<Address, PoolActivity>,
    /// Cached hot pool set (recomputed each block)
    hot_pools: HashSet<Address>,
    /// Telemetry
    telemetry: HeatmapTelemetry,
}

impl PoolHeatmapEngine {
    pub fn new() -> Self {
        Self {
            activity: HashMap::new(),
            hot_pools: HashSet::new(),
            telemetry: HeatmapTelemetry::new(),
        }
    }

    /// Record a pending transaction's pool activity. Called from PendingTx handler.
    pub fn record(&mut self, tx: &PendingTransaction, state: &State, eth_price: f64) {
        let intent = match &tx.decoded_intent {
            Some(i) => i,
            None => return,
        };

        let path = if intent.path.len() >= 2 {
            &intent.path[..]
        } else {
            return;
        };

        // Estimate trade size
        let trade_usd = estimate_trade_usd(intent.token_in, intent.amount_in, eth_price, state);
        if trade_usd < 1.0 {
            return; // Skip dust
        }

        let now = Instant::now();
        let sender = tx.from;

        // For each consecutive pair in the path, find the pool and record activity.
        // path = [tokenA, tokenB, tokenC] → pairs (A,B), (B,C) → look up pool for each
        for window in path.windows(2) {
            let token_a = window[0];
            let token_b = window[1];

            // Find pool for this pair via pool_graph
            let pool_addrs = state.pool_graph.read().pools_for_pair(&token_a, &token_b);
            if pool_addrs.is_empty() {
                continue;
            }

            // Direction: is the swap token_a → token_b (A) or token_b → token_a (B)?
            // Since the path goes left-to-right, token_in flows into the first token of the pair.
            let direction_is_a = intent.token_in == token_a
                || path.first().map(|&t| t == token_a).unwrap_or(false);

            // Record for ALL pools that handle this pair (typically 1-3 pools per pair)
            for pool_addr in &pool_addrs {
                let entry = self.activity.entry(*pool_addr).or_insert_with(PoolActivity::new);
                // Distribute volume evenly if multiple pools for same pair
                let vol_per_pool = trade_usd / pool_addrs.len() as f64;
                entry.record_swap(now, vol_per_pool, direction_is_a, sender);
                self.telemetry.total_swaps_recorded += 1;
            }
        }
    }

    /// Compute hot pools and return the set. Called at each NewBlock.
    pub fn select_hot_pools(&mut self, block_number: u64) -> HashSet<Address> {
        let cutoff = Instant::now()
            .checked_sub(std::time::Duration::from_secs(HEATMAP_WINDOW_SECS))
            .unwrap_or_else(Instant::now);

        // Prune old entries and remove dead pools
        self.activity.retain(|_addr, activity| {
            activity.prune(cutoff);
            activity.swap_count() > 0
        });

        self.telemetry.pools_tracked = self.activity.len() as u64;

        // Score all pools with enough activity
        let mut scored: Vec<(Address, f64)> = Vec::new();

        // Collect normalization denominators
        let max_swaps = self.activity.values()
            .map(|a| a.swap_count())
            .max()
            .unwrap_or(1) as f64;
        let max_volume = self.activity.values()
            .map(|a| a.total_volume_usd)
            .fold(0.0f64, f64::max)
            .max(1.0);
        let max_traders = self.activity.values()
            .map(|a| a.trader_count())
            .max()
            .unwrap_or(1) as f64;

        for (addr, activity) in &self.activity {
            if activity.swap_count() < MIN_SWAPS_FOR_HOT {
                continue;
            }

            let swap_norm = activity.swap_count() as f64 / max_swaps;
            let volume_norm = activity.total_volume_usd / max_volume;
            let imbalance = activity.imbalance_ratio();
            let diversity_norm = activity.trader_count() as f64 / max_traders;

            let heat = 0.40 * swap_norm
                     + 0.30 * volume_norm
                     + 0.20 * imbalance
                     + 0.10 * diversity_norm;

            scored.push((*addr, heat));
        }

        // Sort descending by heat
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        // Take top-N
        let top_n = scored.len().min(MAX_HOT_POOLS);
        self.hot_pools = scored.iter()
            .take(top_n)
            .map(|(addr, _)| *addr)
            .collect();

        self.telemetry.hot_pools_selected = self.hot_pools.len() as u64;
        self.telemetry.top_heat_score = scored.first().map(|(_, h)| *h).unwrap_or(0.0);
        self.telemetry.log_and_reset(block_number);

        self.hot_pools.clone()
    }

    /// Check if a specific pool is currently hot.
    pub fn is_hot(&self, pool: &Address) -> bool {
        self.hot_pools.contains(pool)
    }

    /// Get the current hot pool set (read-only, no recomputation).
    pub fn hot_pools(&self) -> &HashSet<Address> {
        &self.hot_pools
    }
}
