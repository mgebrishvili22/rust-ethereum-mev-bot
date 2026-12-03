//! Multi-Hop Path Finder - Find profitable N-hop arbitrage paths
//! Inspired by competitor analysis showing 8-36 hop profitable txs

use crate::pricing::impact::compute_pool_impact;
use crate::state::pool::{supported_v3_factory, Pool, PoolVariant};
use crate::collector::{CollectorEvent, PoolEvent, PoolUpdate};
use alloy::primitives::{address, keccak256, Address, B256, U256, U512};
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomOrd};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

/// Default pools to explore per token at each DFS level
const DEFAULT_MAX_BRANCHING_PER_TOKEN: usize = 15;
/// Default total DFS iterations before aborting
const DEFAULT_MAX_DFS_ITERATIONS: usize = 10_000;
/// Default maximum results to collect
const DEFAULT_MAX_RESULTS: usize = 50;
/// Fallback gas estimate for the executor callback, flash repayment, and swaps.
const MULTIHOP_EXECUTOR_GAS_FLOOR: u64 = 800_000;
/// Hard process cap for opt-in route-corpus output. The default remains disabled.
const MAX_ROUTE_CORPUS_ROWS: usize = 2_000;
/// Bounded focus-only extension after repeated 80 ms search deadline hits.
const MAX_FOCUS_PER_PROBE_TIMEOUT_MS: u64 = 160;

/// A hop in the arbitrage path
#[derive(Debug, Clone)]
pub struct Hop {
    pub pool: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub dex: DexType,
    pub input_amount: U256,
    pub estimated_output: U256,
    pub price_impact: f64,
    pub gas_cost: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DexType {
    UniswapV2,
    UniswapV3,
    SushiSwap,
    Curve,
    Balancer,
    DODO,
    PancakeSwap,
    UniswapV4,
    Bancor,
    Maverick,
    AaveV3,
    FluidDex,
}

impl DexType {
    pub fn gas_per_swap(&self) -> u64 {
        match self {
            DexType::UniswapV2 => 60_000,
            DexType::UniswapV3 => 100_000,
            DexType::SushiSwap => 60_000,
            DexType::Curve => 150_000,
            DexType::Balancer => 120_000,
            DexType::DODO => 80_000,
            DexType::PancakeSwap => 65_000,
            DexType::Maverick => 90_000,
            DexType::AaveV3 => 160_000,
            DexType::FluidDex => 70_000,
            DexType::UniswapV4 => 110_000,
            DexType::Bancor => 140_000,
        }
    }
}

/// Complete arbitrage path
#[derive(Debug, Clone)]
pub struct ArbPath {
    pub hops: Vec<Hop>,
    pub start_token: Address,
    pub input_amount: U256,
    pub output_amount: U256,
    /// Nonnegative probe-size gross profit in raw token units. Losses at the
    /// probe size are stored as zero; use the signed normalized margin to rank
    /// loss-making probes before the sizing stage re-quotes the full range.
    pub profit: i128,
    /// Probe return minus input, in parts per billion of input. Kept signed so
    /// loss-making closed cycles do not collapse into indistinguishable ties.
    pub probe_margin_ppb: i64,
    pub total_gas: u64,
    pub profit_per_gas: f64,
    pub uses_flash_loan: bool,
}

impl Eq for ArbPath {}

impl PartialEq for ArbPath {
    fn eq(&self, other: &Self) -> bool {
        self.profit == other.profit && self.probe_margin_ppb == other.probe_margin_ppb
    }
}

impl PartialOrd for ArbPath {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ArbPath {
    fn cmp(&self, other: &Self) -> Ordering {
        self.profit
            .cmp(&other.profit)
            .then_with(|| self.probe_margin_ppb.cmp(&other.probe_margin_ppb))
    }
}

/// Pool data for pathfinding
#[derive(Debug, Clone)]
pub struct PoolData {
    pub address: Address,
    pub token0: Address,
    pub token1: Address,
    pub reserve0: U256,
    pub reserve1: U256,
    pub fee_bps: u32,
    pub dex: DexType,
    /// Immutable pricing snapshot shared through the graph's `Arc<PoolData>` entries.
    pub pool: Pool,
}

/// The Multi-Hop Path Finder
pub struct MultiHopFinder {
    /// All known pools indexed by token
    token_to_pools: RwLock<HashMap<Address, Vec<Arc<PoolData>>>>,
    /// Best paths found (cached)
    best_paths: RwLock<Vec<ArbPath>>,
    /// Configuration
    max_hops: usize,
    max_price_impact: f64,
    max_branching_per_token: usize,
    max_dfs_iterations: usize,
    max_results: usize,
}

impl MultiHopFinder {
    #[inline]
    fn env_usize(name: &str, default: usize, min: usize, max: usize) -> usize {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .map(|v| v.clamp(min, max))
            .unwrap_or(default)
    }

    pub fn new(max_hops: usize) -> Self {
        Self {
            token_to_pools: RwLock::new(HashMap::new()),
            best_paths: RwLock::new(Vec::new()),
            max_hops,
            // Route discovery retains closed cycles even when a seed-size quote
            // is unprofitable; the later size sweep may find a profitable range.
            max_price_impact: 0.05,                                // 5% max per hop
            max_branching_per_token: Self::env_usize(
                "MULTIHOP_MAX_BRANCHING_PER_TOKEN",
                DEFAULT_MAX_BRANCHING_PER_TOKEN,
                10,
                5_000,
            ),
            max_dfs_iterations: Self::env_usize(
                "MULTIHOP_MAX_DFS_ITERATIONS",
                DEFAULT_MAX_DFS_ITERATIONS,
                5_000,
                5_000_000,
            ),
            max_results: Self::env_usize("MULTIHOP_MAX_RESULTS", DEFAULT_MAX_RESULTS, 20, 5_000),
        }
    }

    /// Register a pool
    pub async fn register_pool(&self, pool: PoolData) {
        self.register_pools(std::iter::once(pool)).await;
    }

    /// Register a batch under one graph write lock. Refresh scans use this so
    /// the pathfinder snapshot stays aligned with the same state that passed
    /// the freshness filter.
    pub async fn register_pools(&self, pools: impl IntoIterator<Item = PoolData>) {
        let mut token_pools = self.token_to_pools.write().await;
        for pool in pools {
            let pool = Arc::new(pool);
            let list0 = token_pools.entry(pool.token0).or_default();
            if let Some(pos) = list0.iter().position(|p| p.address == pool.address) {
                list0[pos] = Arc::clone(&pool);
            } else {
                list0.push(Arc::clone(&pool));
            }

            let list1 = token_pools.entry(pool.token1).or_default();
            if let Some(pos) = list1.iter().position(|p| p.address == pool.address) {
                list1[pos] = pool;
            } else {
                list1.push(pool);
            }
        }
    }

    /// Find bounded closed routes starting from a token
    pub async fn find_paths(&self, start_token: Address, amount_in: U256) -> Vec<ArbPath> {
        self.find_paths_many(&[(start_token, amount_in)])
            .await
            .into_iter()
            .next()
            .unwrap_or_default()
    }

    /// Search multiple anchor tokens against one immutable graph snapshot. The
    /// strategy used to deep-clone the full pool graph once per anchor, tripling
    /// memory traffic on every scan even though all three searches used the same
    /// state.
    pub async fn find_paths_many(
        &self,
        queries: &[(Address, U256)],
    ) -> Vec<Vec<ArbPath>> {
        self.find_paths_many_with_pool_filter(queries, None, None).await
    }

    /// Search only routes whose pools are in the caller's known-fresh set. Filtering
    /// during DFS lets stale high-quote paths stop displacing lower-ranked fresh paths.
    pub async fn find_paths_many_fresh(
        &self,
        queries: &[(Address, U256)],
        fresh_pool_ids: &HashSet<Address>,
    ) -> Vec<Vec<ArbPath>> {
        self.find_paths_many_with_pool_filter(queries, Some(fresh_pool_ids), None).await
    }

    /// Fresh-pool search with a caller-controlled per-query wall-clock budget.
    /// The multi-size scanner uses a fresh independent deadline for each probe.
    pub async fn find_paths_many_fresh_with_budget(
        &self,
        queries: &[(Address, U256)],
        fresh_pool_ids: &HashSet<Address>,
        per_query_budget_ms: u64,
    ) -> Vec<Vec<ArbPath>> {
        self.find_paths_many_with_pool_filter(
            queries,
            Some(fresh_pool_ids),
            Some(per_query_budget_ms.clamp(5, MAX_FOCUS_PER_PROBE_TIMEOUT_MS)),
        )
        .await
    }

    async fn find_paths_many_with_pool_filter(
        &self,
        queries: &[(Address, U256)],
        allowed_pool_ids: Option<&HashSet<Address>>,
        budget_override_ms: Option<u64>,
    ) -> Vec<Vec<ArbPath>> {
        let total_started = Instant::now();
        if queries.is_empty() {
            return Vec::new();
        }
        // Release the graph lock before CPU-bound DFS so Swap updates can continue.
        let snapshot_started = Instant::now();
        let mut token_pools: HashMap<Address, Vec<Arc<PoolData>>> = {
            let graph = self.token_to_pools.read().await;
            graph
                .iter()
                .filter_map(|(token, pools)| {
                    let selected: Vec<Arc<PoolData>> = pools
                        .iter()
                        .filter(|pool| {
                            allowed_pool_ids
                                .map_or(true, |allowed| allowed.contains(&pool.address))
                        })
                        .cloned()
                        .collect();
                    (!selected.is_empty()).then_some((*token, selected))
                })
                .collect()
        };
        // Exclusions are an operator-reviewed startup set shared by all route
        // searches. Copy it once per scan to avoid a DashMap shard lock at every
        // DFS edge across the concurrent workers.
        let excluded_tokens: HashSet<Address> = crate::strategies::flash_loan_arb::route_excluded_tokens_global()
            .iter()
            .map(|entry| *entry.key())
            .collect();
        // Freshness filtering and reserve ordering used to run at every DFS
        // visit. On the live graph that repeated full adjacency scans and sorts
        // thousands of times per probe, consuming the search budget before a
        // route could close. Prepare this immutable snapshot once per batch.
        let mut snapshot_entries = 0usize;
        for (token, pools) in token_pools.iter_mut() {
            snapshot_entries += pools.len();
            pools.sort_by(|a, b| {
                let a_reserve_in = if a.token0 == *token { a.reserve0 } else { a.reserve1 };
                let b_reserve_in = if b.token0 == *token { b.reserve0 } else { b.reserve1 };
                b_reserve_in.cmp(&a_reserve_in)
            });
        }
        let snapshot_ms = snapshot_started.elapsed().as_millis();
        let search_started = Instant::now();
        // A bounded per-anchor budget keeps three broad scans from blocking the
        // strategy workers for hundreds of milliseconds. The external setting is
        // intentionally hard-capped; focused strategies handle hot-pool events.
        let budget_ms = budget_override_ms.unwrap_or_else(|| {
            Self::env_usize("MULTIHOP_TOKEN_TIMEOUT_MS", 50, 5, 60) as u64
        });
        let mut all_results = Vec::with_capacity(queries.len());
        let mut dfs_iterations_total = 0usize;
        let mut dfs_iterations_max_per_query = 0usize;
        let mut deadline_hit_queries = 0usize;
        let mut iteration_cap_hit_queries = 0usize;
        let mut closing_pools_by_start: HashMap<
            Address,
            HashMap<Address, Vec<&PoolData>>,
        > = HashMap::new();
        let mut closing_distance_by_start: HashMap<Address, HashMap<Address, usize>> =
            HashMap::new();

        for (start_token, _) in queries {
            if closing_pools_by_start.contains_key(start_token) {
                continue;
            }
            let mut closing_pools: HashMap<Address, Vec<&PoolData>> = HashMap::new();
            if let Some(start_pools) = token_pools.get(start_token) {
                for pool in start_pools {
                    let from_token = if pool.token0 == *start_token {
                        pool.token1
                    } else {
                        pool.token0
                    };
                    if from_token != *start_token {
                        closing_pools
                            .entry(from_token)
                            .or_default()
                            .push(pool.as_ref());
                    }
                }
            }
            for (from_token, pools) in &mut closing_pools {
                pools.sort_by(|a, b| {
                    let a_reserve_in = if a.token0 == *from_token { a.reserve0 } else { a.reserve1 };
                    let b_reserve_in = if b.token0 == *from_token { b.reserve0 } else { b.reserve1 };
                    b_reserve_in.cmp(&a_reserve_in)
                });
            }
            closing_pools_by_start.insert(*start_token, closing_pools);

            // Undirected pool edges let a bounded BFS identify dead-end branches
            // before DFS spends its per-query deadline exploring them.
            let mut distance_to_start = HashMap::new();
            let mut frontier = VecDeque::new();
            distance_to_start.insert(*start_token, 0usize);
            frontier.push_back(*start_token);
            while let Some(token) = frontier.pop_front() {
                let distance = distance_to_start[&token];
                if distance >= self.max_hops {
                    continue;
                }
                if let Some(adjacent) = token_pools.get(&token) {
                    for pool in adjacent {
                        let next_token = if pool.token0 == token {
                            pool.token1
                        } else {
                            pool.token0
                        };
                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            distance_to_start.entry(next_token)
                        {
                            entry.insert(distance + 1);
                            frontier.push_back(next_token);
                        }
                    }
                }
            }
            closing_distance_by_start.insert(*start_token, distance_to_start);
        }

        // The caller groups three input-size probes under each of three anchors.
        // Running the nine bounded probes concurrently avoids serializing each
        // anchor's three independent deadlines. Cap fan-out at the fixed 3x3
        // query count; each DFS still enforces its own wall-clock deadline.
        const MAX_SEARCH_WORKERS: usize = 9;
        let search_workers = queries.len().min(MAX_SEARCH_WORKERS);
        let queries_per_worker = queries.len().div_ceil(search_workers);
        let token_pools_ref = &token_pools;
        let closing_pools_by_start_ref = &closing_pools_by_start;
        let closing_distance_by_start_ref = &closing_distance_by_start;
        let excluded_tokens_ref = &excluded_tokens;
        let worker_results = std::thread::scope(|scope| {
            let mut workers = Vec::with_capacity(search_workers);
            for query_chunk in queries.chunks(queries_per_worker) {
                workers.push(scope.spawn(move || {
                    let mut chunk_results = Vec::with_capacity(query_chunk.len());
                    for (start_token, amount_in) in query_chunk {
                        let mut results = BinaryHeap::new();
                        let mut visited = HashSet::new();
                        let mut path = Vec::with_capacity(self.max_hops);
                        let iterations = AtomicUsize::new(0);
                        let deadline_expired = AtomicBool::new(false);
                        // This deadline is enforced inside DFS; Tokio timeout
                        // cannot preempt this synchronous search once it starts.
                        let deadline = Instant::now() + Duration::from_millis(budget_ms);
                        let closing_pools = closing_pools_by_start_ref
                            .get(start_token)
                            .expect("closing-pool index exists for every search token");
                        let closing_distances = closing_distance_by_start_ref
                            .get(start_token)
                            .expect("closing-distance index exists for every search token");

                        self.dfs_find_paths(
                            token_pools_ref,
                            closing_pools,
                            closing_distances,
                            excluded_tokens_ref,
                            *start_token,
                            *start_token,
                            *amount_in,
                            *amount_in,
                            &mut path,
                            &mut visited,
                            &mut results,
                            0,
                            &iterations,
                            &deadline_expired,
                            deadline,
                        );
                        let query_iterations = iterations.load(AtomOrd::Relaxed);
                        let mut paths: Vec<ArbPath> = results
                            .into_iter()
                            .map(|Reverse(path)| path)
                            .collect();
                        paths.sort_by(|a, b| b.cmp(a));
                        chunk_results.push((
                            paths,
                            query_iterations,
                            deadline_expired.load(AtomOrd::Relaxed),
                            query_iterations > self.max_dfs_iterations,
                        ));
                    }
                    chunk_results
                }));
            }
            workers
                .into_iter()
                .flat_map(|worker| worker.join().expect("multi-hop search worker panicked"))
                .collect::<Vec<_>>()
        });

        for (paths, query_iterations, deadline_hit, iteration_cap_hit) in worker_results {
            dfs_iterations_total = dfs_iterations_total.saturating_add(query_iterations);
            dfs_iterations_max_per_query = dfs_iterations_max_per_query.max(query_iterations);
            deadline_hit_queries += usize::from(deadline_hit);
            iteration_cap_hit_queries += usize::from(iteration_cap_hit);
            all_results.push(paths);
        }

        let result_counts: Vec<usize> = all_results.iter().map(Vec::len).collect();
        info!(
            "[MULTIHOP-PROFILE] queries={} search_workers={} graph_tokens={} allowed_pools={} snapshot_entries={} candidate_paths={:?} snapshot_ms={} search_ms={} total_ms={} dfs_iterations_total={} dfs_iterations_max_per_query={} deadline_hit_queries={} iteration_cap_hit_queries={}",
            queries.len(),
            search_workers,
            token_pools.len(),
            allowed_pool_ids.map(HashSet::len).unwrap_or(0),
            snapshot_entries,
            result_counts,
            snapshot_ms,
            search_started.elapsed().as_millis(),
            total_started.elapsed().as_millis(),
            dfs_iterations_total,
            dfs_iterations_max_per_query,
            deadline_hit_queries,
            iteration_cap_hit_queries,
        );

        all_results
    }

    fn dfs_find_paths(
        &self,
        token_pools: &HashMap<Address, Vec<Arc<PoolData>>>,
        closing_pools: &HashMap<Address, Vec<&PoolData>>,
        closing_distances: &HashMap<Address, usize>,
        excluded_tokens: &HashSet<Address>,
        start_token: Address,
        current_token: Address,
        start_amount: U256,
        current_amount: U256,
        path: &mut Vec<Hop>,
        visited: &mut HashSet<Address>,
        results: &mut BinaryHeap<Reverse<ArbPath>>,
        depth: usize,
        iterations: &AtomicUsize,
        deadline_expired: &AtomicBool,
        deadline: Instant,
    ) {
        // Iteration cap: abort if we've done too many iterations
        let iter_count = iterations.fetch_add(1, AtomOrd::Relaxed);
        if iter_count >= self.max_dfs_iterations {
            return;
        }
        if deadline_expired.load(AtomOrd::Relaxed) {
            return;
        }
        // Real wall-clock bound (the caller's tokio timeout can't cancel this sync DFS).
        // Check often enough that the configured wall-clock budget remains useful
        // even when each branch is expensive on a large graph.
        if iter_count & 63 == 0 && Instant::now() >= deadline {
            deadline_expired.store(true, AtomOrd::Relaxed);
            return;
        }

        // Base case: we're back at start with profit
        if depth > 0 && current_token == start_token {
            let profit = current_amount.saturating_sub(start_amount);
            let total_gas: u64 = path.iter().map(|h| h.gas_cost).sum();
            let profit_i128: i128 = profit.try_into().unwrap_or(i128::MAX);
            let probe_margin_ppb = Self::probe_margin_ppb(start_amount, current_amount);
            let candidate = ArbPath {
                hops: path.to_vec(),
                start_token,
                input_amount: start_amount,
                output_amount: current_amount,
                profit: profit_i128,
                probe_margin_ppb,
                total_gas,
                profit_per_gas: profit_i128 as f64 / total_gas as f64,
                uses_flash_loan: start_amount > U256::from(10_000_000_000_000_000_000u128), // > 10 ETH
            };

            if results.len() < self.max_results {
                results.push(Reverse(candidate));
            } else if results
                .peek()
                .map(|Reverse(weakest)| candidate > *weakest)
                .unwrap_or(false)
            {
                results.pop();
                results.push(Reverse(candidate));
            }
            return;
        }

        // Max depth reached
        if depth >= self.max_hops {
            return;
        }
        let remaining_hops = self.max_hops - depth;
        if closing_distances
            .get(&current_token)
            .map_or(true, |distance| *distance > remaining_hops)
        {
            return;
        }

        // Explore pre-filtered adjacent pools, already sorted by input-side
        // liquidity in the immutable snapshot.
        if let Some(pools) = token_pools.get(&current_token) {
            let remaining_hops_after_next = self.max_hops.saturating_sub(depth + 1);
            let pool_candidates: Vec<&PoolData> = if remaining_hops_after_next == 0 {
                // With one edge left, only a direct return to the anchor can
                // complete a route. Do not spend the deadline descending the
                // top-liquidity branches that cannot close within max_hops.
                closing_pools
                    .get(&current_token)
                    .cloned()
                    .unwrap_or_default()
            } else {
                let explore_limit = pools.len().min(self.max_branching_per_token);
                let mut candidates: Vec<&PoolData> = pools[..explore_limit]
                    .iter()
                    .map(Arc::as_ref)
                    .collect();
                if let Some(closures) = closing_pools.get(&current_token) {
                    for pool in closures {
                        if !candidates
                            .iter()
                            .any(|candidate| candidate.address == pool.address)
                        {
                            candidates.push(*pool);
                        }
                    }
                }
                if remaining_hops_after_next > 0 {
                    // Keep only branches whose shortest topological path back
                    // to the anchor fits in the remaining hop budget.
                    candidates.retain(|pool| {
                        let next_token = if pool.token0 == current_token {
                            pool.token1
                        } else {
                            pool.token0
                        };
                        closing_distances
                            .get(&next_token)
                            .map_or(false, |distance| *distance <= remaining_hops_after_next)
                    });
                }
                candidates
            };

            for pool in pool_candidates {
                // Get the other token
                let next_token = if pool.token0 == current_token {
                    pool.token1
                } else {
                    pool.token0
                };

                // Skip only explicitly reviewed retired/non-tradable tokens.
                if excluded_tokens.contains(&next_token) {
                    continue;
                }

                // Skip if already visited (except for returning to start)
                if visited.contains(&next_token) && next_token != start_token {
                    continue;
                }

                // Calculate output
                let (output, impact) =
                    self.calculate_swap_output(pool, current_token, current_amount);

                // Skip if price impact too high
                if impact > self.max_price_impact {
                    continue;
                }

                // Skip if output is zero or negative
                if output == U256::ZERO {
                    continue;
                }

                let hop = Hop {
                    pool: pool.address,
                    token_in: current_token,
                    token_out: next_token,
                    dex: pool.dex,
                    input_amount: current_amount,
                    estimated_output: output,
                    price_impact: impact,
                    gas_cost: pool.dex.gas_per_swap(),
                };

                path.push(hop);

                visited.insert(current_token);

                self.dfs_find_paths(
                    token_pools,
                    closing_pools,
                    closing_distances,
                    excluded_tokens,
                    start_token,
                    next_token,
                    start_amount,
                    output,
                    path,
                    visited,
                    results,
                    depth + 1,
                    iterations,
                    deadline_expired,
                    deadline,
                );

                visited.remove(&current_token);
                path.pop();
            }
        }
    }

    fn probe_margin_ppb(input: U256, output: U256) -> i64 {
        if input.is_zero() {
            return i64::MIN;
        }
        let (positive, delta) = if output >= input {
            (true, output - input)
        } else {
            (false, input - output)
        };
        let scaled = (U512::from(delta) * U512::from(1_000_000_000u64)) / U512::from(input);
        let magnitude = i64::try_from(scaled).unwrap_or(i64::MAX);
        if positive { magnitude } else { -magnitude }
    }

    /// Calculate swap output with price impact
    fn calculate_swap_output(
        &self,
        pool: &PoolData,
        token_in: Address,
        amount_in: U256,
    ) -> (U256, f64) {
        // Use the same deterministic quote implementation used to build the
        // execution plan. The old DFS called the generic single-tick simulator
        // for V3 while plan construction used exact tick-aware pricing, so it
        // could rank a route that execution could never reproduce.
        let fee_bps = detect_dex_fee(&pool.pool).basis_points();
        match compute_pool_impact(&pool.pool, amount_in, token_in, fee_bps) {
            Some(quote) if quote.amount_out > U256::ZERO => {
                // ImpactResult reports percent; DFS configuration is a fraction.
                // Treat invalid float results as maximally unsafe.
                let impact_fraction = if quote.price_impact_pct.is_finite() {
                    (quote.price_impact_pct.abs() / 100.0).min(1.0)
                } else {
                    1.0
                };
                (quote.amount_out, impact_fraction)
            }
            _ => (U256::ZERO, 1.0),
        }
    }

    /// Find best path for specific input
    pub async fn best_path(&self, start_token: Address, amount_in: U256) -> Option<ArbPath> {
        let paths = self.find_paths(start_token, amount_in).await;
        paths.into_iter().max_by_key(|p| p.profit)
    }

    /// Get cached best paths
    pub async fn cached_best_paths(&self, limit: usize) -> Vec<ArbPath> {
        let paths = self.best_paths.read().await;
        paths.iter().take(limit).cloned().collect()
    }

    /// Update cached paths (call periodically)
    pub async fn update_cache(&self, start_tokens: Vec<Address>, amounts: Vec<U256>) {
        let mut all_paths = Vec::new();

        for (token, amount) in start_tokens.iter().zip(amounts.iter()) {
            let paths = self.find_paths(*token, *amount).await;
            all_paths.extend(paths);
        }

        // Sort by profit and keep top 100
        all_paths.sort_by(|a, b| b.cmp(a));
        all_paths.truncate(100);

        *self.best_paths.write().await = all_paths;
    }

    /// Stats
    pub async fn stats(&self) -> MultiHopStats {
        let token_pools = self.token_to_pools.read().await;
        let total_pools: usize = token_pools.values().map(|v| v.len()).sum();
        let best_paths = self.best_paths.read().await;

        MultiHopStats {
            tokens_tracked: token_pools.len(),
            pools_indexed: total_pools / 2, // Each pool is in 2 token lists
            cached_paths: best_paths.len(),
            max_hops: self.max_hops,
        }
    }
}

impl Default for MultiHopFinder {
    fn default() -> Self {
        Self::new(8) // Default to 8 hops like top competitor
    }
}

#[derive(Debug, Clone)]
pub struct MultiHopStats {
    pub tokens_tracked: usize,
    pub pools_indexed: usize,
    pub cached_paths: usize,
    pub max_hops: usize,
}

#[derive(Debug, Clone)]
struct ProtectedQuoteDiagnostics {
    input_raw: u128,
    nominal_final_raw: u128,
    protected_final_raw: u128,
    nominal_profit_raw: u128,
    protected_profit_raw: u128,
    slippage_bps: u32,
}

#[derive(Debug, Clone)]
struct PlanRejectObservation {
    block: u64,
    anchor: Address,
    input: U256,
    gross_profit_usd: f64,
    flash_fee_cost_usd: f64,
    gas_cost_usd: f64,
    contract_bribe_cost_usd: f64,
    priority_bid_pct: u8,
    priority_bid_cost_usd: f64,
    net_profit_usd: f64,
    reason: &'static str,
    route: String,
    quote: Option<ProtectedQuoteDiagnostics>,
}

#[derive(Debug, Clone)]
struct RouteQuoteHop {
    amount_in: U256,
    amount_out: U256,
    fee_bps: u32,
    price_impact_pct: f64,
}

#[derive(Debug, Clone, Default)]
struct RouteQuoteTrace {
    final_output: Option<U256>,
    hops: Vec<RouteQuoteHop>,
    failure: Option<&'static str>,
    failure_hop_index: Option<usize>,
    failure_hop_amount_in: Option<U256>,
}

#[derive(Debug, Clone)]
struct RouteSizeCorpusSample {
    input: U256,
    size_source: &'static str,
    final_output: Option<U256>,
    gross_profit: U256,
    modeled_net_score: U256,
    hops: Vec<RouteQuoteHop>,
    quote_failure: Option<&'static str>,
    failure_hop_index: Option<usize>,
    failure_hop_amount_in: Option<U256>,
    candidate_status: Option<&'static str>,
    plan_status: Option<&'static str>,
    plan_reason: Option<&'static str>,
    expected_profit_eth_wei: Option<U256>,
    inner_calls: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Clone, Default)]
struct OptimizedRouteSizes {
    candidates: Vec<(U256, U256)>,
    corpus_samples: Vec<RouteSizeCorpusSample>,
    retry_sample: Option<RouteSizeCorpusSample>,
}

#[derive(Default)]
struct V3SameHeadRetryBudget {
    attempted_heads: parking_lot::Mutex<VecDeque<(u64, B256)>>,
}

impl V3SameHeadRetryBudget {
    fn claim(&self, head: (u64, B256)) -> bool {
        const RETAINED_HEADS: usize = 256;
        let mut attempted = self.attempted_heads.lock();
        if attempted.contains(&head) {
            return false;
        }
        attempted.push_back(head);
        while attempted.len() > RETAINED_HEADS {
            attempted.pop_front();
        }
        true
    }
}

struct V3SameHeadRetrySuccess {
    route_pools: Vec<Pool>,
    route_states: HashMap<Address, crate::state::CanonicalPoolState>,
    exact_trace: RouteQuoteTrace,
}

pub type SharedMultiHopFinder = Arc<MultiHopFinder>;

pub fn create_multi_hop_finder(max_hops: usize) -> SharedMultiHopFinder {
    Arc::new(MultiHopFinder::new(max_hops))
}


// ============================================================================
// MultiHopStrategy: Strategy trait wrapper for MultiHopFinder
// Runs as an active strategy alongside CyclicArbitrage, scanning for
// deeper multi-DEX routes (6-10+ hops) that cyclic DFS may miss.
// ============================================================================

use async_trait::async_trait;
use anyhow::Result;
use tracing::{info, debug, warn};
use crate::types::{GasCostUnit, Opportunity, PendingTransaction, PoolState};
use crate::opportunity_engine::SignalCategory;
use crate::state::State;
use crate::state::v3_reserve_refresher::V3ReserveRefresher;
use crate::pricing::oracle::UsdOracle;
use crate::pricing::gas::GasOracle;
use crate::pricing::fee_calculator::detect_dex_fee;
use crate::pricing::slippage::{compute_multihop_slippage, apply_hop_weighted_slippage};
use crate::executor::balancer_fee::BalancerFlashFeeCache;
use crate::executor::swap_encoder::build_multihop_steps;
use crate::executor::flashloan_router::{WETH, USDC, USDT};
use super::traits::Strategy;

pub struct MultiHopStrategy {
    finder: MultiHopFinder,
    state: Arc<State>,
    usd_oracle: Arc<UsdOracle>,
    gas_oracle: Option<Arc<GasOracle>>,
    contract_address: Option<Address>,
    min_profit_usd: f64,
    balancer_flash_fee_cache: Option<BalancerFlashFeeCache>,
    /// Counter to sync pools every N events (not every event)
    event_counter: AtomicU64,
    /// How often to re-sync pools (every N events)
    sync_interval: u64,
    /// Search cadence (every N events; 1 == every event)
    search_every_n_events: u64,
    /// Last known pool count in State
    last_pool_count: AtomicU64,
    v3_refresher: Option<Arc<V3ReserveRefresher>>,
    same_head_v3_retry_budget: V3SameHeadRetryBudget,
    /// Avoid repeating the expensive global DFS for every Swap in one block.
    last_search_head: parking_lot::Mutex<Option<(u64, B256)>>,
    /// Process-wide cap for opt-in route corpus output; defaults off.
    route_corpus_rows_emitted: AtomicUsize,
}

impl MultiHopStrategy {
    #[inline]
    fn env_bool(name: &str, default: bool) -> bool {
        std::env::var(name)
            .ok()
            .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
            .unwrap_or(default)
    }

    #[inline]
    fn env_u64(name: &str, default: u64, min: u64, max: u64) -> u64 {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(|v| v.clamp(min, max))
            .unwrap_or(default)
    }

    #[inline]
    fn env_f64(name: &str, default: f64, min: f64, max: f64) -> f64 {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .map(|v| v.clamp(min, max))
            .unwrap_or(default)
    }

    #[inline]
    fn env_u128(name: &str, default: u128, min: u128, max: u128) -> u128 {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<u128>().ok())
            .map(|v| v.clamp(min, max))
            .unwrap_or(default)
    }

    #[inline]
    fn env_usize(name: &str, default: usize, min: usize, max: usize) -> usize {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .map(|v| v.clamp(min, max))
            .unwrap_or(default)
    }

    #[inline]
    fn configured_resync_pool_delta() -> u64 {
        Self::env_u64("MULTIHOP_RESYNC_POOL_DELTA", 100, 1, 10_000)
    }

    #[inline]
    fn configured_sync_interval() -> u64 {
        Self::env_u64("MULTIHOP_SYNC_INTERVAL", 50, 1, 1_000)
    }

    #[inline]
    fn configured_search_every_n_events() -> u64 {
        if Self::env_bool("MULTIHOP_SEARCH_EVERY_EVENT", true) {
            1
        } else {
            Self::env_u64("MULTIHOP_SEARCH_EVERY_N_EVENTS", 2, 1, 200)
        }
    }

    fn configured_weth_start_wei() -> u128 {
        Self::env_u128(
            "MULTIHOP_START_WETH_WEI",
            30_000_000_000_000_000u128, // 0.03 WETH
            1_000_000_000_000_000u128,  // 0.001 WETH
            3_000_000_000_000_000_000u128, // 3 WETH
        )
    }

    fn configured_usdc_start_units() -> u128 {
        Self::env_u128(
            "MULTIHOP_START_USDC_UNITS",
            500_000_000u128, // 500 USDC (6 decimals)
            1_000_000u128,   // 1 USDC
            50_000_000_000u128, // 50k USDC
        )
    }

    fn configured_usdt_start_units() -> u128 {
        Self::env_u128(
            "MULTIHOP_START_USDT_UNITS",
            500_000_000u128, // 500 USDT (6 decimals)
            1_000_000u128,   // 1 USDT
            50_000_000_000u128, // 50k USDT
        )
    }

    fn max_pool_age_blocks(pool: &crate::state::pool::Pool) -> u64 {
        match &pool.variant {
            PoolVariant::UniswapV3(_) | PoolVariant::UniswapV4(_) => 50,
            _ => 10,
        }
    }

    fn pool_is_fresh(pool: &crate::state::pool::Pool, current_block: u64) -> bool {
        pool.last_updated_block != 0
            && pool.last_updated_block <= current_block
            && current_block - pool.last_updated_block
                <= Self::max_pool_age_blocks(pool)
    }

    pub fn new(
        state: Arc<State>,
        usd_oracle: Arc<UsdOracle>,
        min_profit_usd: f64,
    ) -> Self {
        let sync_interval = Self::configured_sync_interval();
        let search_every_n_events = Self::configured_search_every_n_events();
        info!(
            "MULTIHOP: configured sync_interval={} search_every_n_events={} strategy_profile={}",
            sync_interval,
            search_every_n_events,
            if crate::config::StrategyProfile::multi_hop_focus_enabled_from_env() {
                "multihop_focus"
            } else {
                "configured"
            },
        );
        Self {
            finder: MultiHopFinder::new(6), // 6 hops max (safe for 44K pool graph)
            state,
            usd_oracle,
            gas_oracle: None,
            contract_address: None,
            min_profit_usd,
            balancer_flash_fee_cache: None,
            event_counter: AtomicU64::new(0),
            sync_interval,
            search_every_n_events,
            last_pool_count: AtomicU64::new(0),
            v3_refresher: None,
            same_head_v3_retry_budget: V3SameHeadRetryBudget::default(),
            last_search_head: parking_lot::Mutex::new(None),
            route_corpus_rows_emitted: AtomicUsize::new(0),
        }
    }

    pub fn with_gas_oracle(mut self, gas_oracle: Arc<GasOracle>) -> Self {
        self.gas_oracle = Some(gas_oracle);
        self
    }

    pub fn with_contract_address(mut self, contract_address: Address) -> Self {
        self.contract_address = Some(contract_address);
        self
    }

    pub fn with_balancer_fee_cache(mut self, cache: BalancerFlashFeeCache) -> Self {
        self.balancer_flash_fee_cache = Some(cache);
        self
    }

    pub fn with_v3_refresher(mut self, refresher: Arc<V3ReserveRefresher>) -> Self {
        self.v3_refresher = Some(refresher);
        self
    }

    fn sample_has_retryable_empty_v3_failure(
        path: &ArbPath,
        pools: &[Pool],
        sample: &RouteSizeCorpusSample,
    ) -> Option<usize> {
        if sample.quote_failure != Some("quote_failed") {
            return None;
        }
        let hop_index = sample.failure_hop_index?;
        let pool = pools.get(hop_index)?;
        let hop = path.hops.get(hop_index)?;
        let PoolVariant::UniswapV3(v3) = &pool.variant else {
            return None;
        };
        let tick = v3.tick;
        if !(crate::pricing::tick_math::MIN_TICK..=crate::pricing::tick_math::MAX_TICK)
            .contains(&tick)
        {
            return None;
        }
        let lower_sqrt = crate::pricing::tick_math::get_sqrt_ratio_at_tick(tick);
        let upper_sqrt = if tick < crate::pricing::tick_math::MAX_TICK {
            crate::pricing::tick_math::get_sqrt_ratio_at_tick(tick + 1)
        } else {
            lower_sqrt
        };
        let valid_tick_price = !v3.sqrt_price_x96.is_zero()
            && v3.sqrt_price_x96 >= lower_sqrt
            && (tick == crate::pricing::tick_math::MAX_TICK
                || v3.sqrt_price_x96 < upper_sqrt);
        if !v3.ticks.is_empty()
            || v3.liquidity == 0
            || !valid_tick_price
            || !v3.factory.is_some_and(supported_v3_factory)
            || !((hop.token_in == pool.token0 && hop.token_out == pool.token1)
                || (hop.token_in == pool.token1 && hop.token_out == pool.token0))
        {
            return None;
        }
        Some(hop_index)
    }

    fn route_versions_match_retry_snapshot(
        path: &ArbPath,
        before: &HashMap<Address, crate::state::CanonicalPoolState>,
        after: &HashMap<Address, crate::state::CanonicalPoolState>,
        head: (u64, B256),
        refreshed_pool: Option<Address>,
    ) -> bool {
        path.hops.iter().all(|hop| {
            let (Some(before), Some(after)) = (before.get(&hop.pool), after.get(&hop.pool)) else {
                return false;
            };
            let (Some(before_version), Some(after_version)) = (before.version, after.version) else {
                return false;
            };
            let version_transition_is_valid = if refreshed_pool == Some(hop.pool) {
                after_version.block_number == head.0
                    && after_version.block_hash == Some(head.1)
            } else {
                after_version == before_version
            };
            before.version_is_canonical
                && before.cursor_is_end_of_block
                && after.version_is_canonical
                && after.cursor_is_end_of_block
                // An unchanged pool may last have changed in an earlier
                // canonical block. Its end-of-block cursor and canonical
                // ancestry make that state valid at this head; require the
                // same version before/after hydration for every other pool.
                && before_version.block_number <= head.0
                && before_version.block_hash.is_some()
                && version_transition_is_valid
        })
    }

    async fn refresh_and_requote_same_head(
        &self,
        path: &ArbPath,
        route_pools: &[Pool],
        saved_route_states: &HashMap<Address, crate::state::CanonicalPoolState>,
        sample: &RouteSizeCorpusSample,
        head: (u64, B256),
    ) -> Option<V3SameHeadRetrySuccess> {
        let failed_hop = Self::sample_has_retryable_empty_v3_failure(path, route_pools, sample)?;
        let refresher = self.v3_refresher.as_ref()?;
        if self.state.latest_block.load(AtomOrd::Acquire) != head.0 {
            return None;
        }
        let before = self.state.snapshot_canonical_pool_state();
        if before.head.is_none_or(|current| current.number != head.0 || current.hash != head.1)
            || !Self::route_versions_match_retry_snapshot(
                path,
                saved_route_states,
                &before.pools,
                head,
                None,
            )
        {
            return None;
        }

        let target_address = path.hops.get(failed_hop)?.pool;
        let target_id = route_pools.get(failed_hop)?.get_id();
        let refreshed = refresher
            .refresh_v3_ticks(
                &[target_id],
                head.0,
                alloy::rpc::types::BlockId::number(head.0.into()),
                head.1,
            )
            .await;
        if refreshed == 0 {
            return None;
        }

        if self.state.latest_block.load(AtomOrd::Acquire) != head.0 {
            return None;
        }
        let after = self.state.snapshot_canonical_pool_state();
        if after.head.is_none_or(|current| current.number != head.0 || current.hash != head.1)
            || !Self::route_versions_match_retry_snapshot(
                path,
                &before.pools,
                &after.pools,
                head,
                Some(target_address),
            )
        {
            return None;
        }
        if !after.pools.get(&target_address).is_some_and(|state| {
            matches!(&state.pool.variant, PoolVariant::UniswapV3(v3) if !v3.ticks.is_empty())
        }) {
            return None;
        }
        let refreshed_route_pools: Vec<Pool> = path
            .hops
            .iter()
            .map(|hop| after.pools.get(&hop.pool).map(|state| state.pool.clone()))
            .collect::<Option<_>>()?;
        let exact_trace = self.trace_route_quote_at_size(path, &refreshed_route_pools, sample.input);
        if exact_trace.failure.is_some() || exact_trace.final_output.is_none() {
            return None;
        }
        Some(V3SameHeadRetrySuccess {
            route_pools: refreshed_route_pools,
            route_states: after.pools,
            exact_trace,
        })
    }

    fn reserve_route_corpus_rows(&self, max_rows: usize, requested: usize) -> usize {
        if max_rows == 0 || requested == 0 {
            return 0;
        }
        loop {
            let current = self.route_corpus_rows_emitted.load(AtomOrd::Relaxed);
            if current >= max_rows {
                return 0;
            }
            let reserved = requested.min(max_rows - current);
            if self
                .route_corpus_rows_emitted
                .compare_exchange_weak(
                    current,
                    current + reserved,
                    AtomOrd::Relaxed,
                    AtomOrd::Relaxed,
                )
                .is_ok()
            {
                return reserved;
            }
        }
    }

    fn route_corpus_scan_id(chain_id: u64, block: u64, hash: B256) -> B256 {
        let mut bytes = b"mev-bot-multihop-scan-v1".to_vec();
        bytes.extend_from_slice(&chain_id.to_be_bytes());
        bytes.extend_from_slice(&block.to_be_bytes());
        bytes.extend_from_slice(hash.as_slice());
        keccak256(bytes)
    }

    fn route_corpus_route_id(anchor: Address, path: &ArbPath) -> B256 {
        let mut bytes = b"mev-bot-multihop-route-v1".to_vec();
        bytes.extend_from_slice(anchor.as_slice());
        for hop in &path.hops {
            bytes.extend_from_slice(hop.pool.as_slice());
            bytes.extend_from_slice(hop.token_in.as_slice());
            bytes.extend_from_slice(hop.token_out.as_slice());
        }
        keccak256(bytes)
    }

    fn known_route_token_decimals(token: Address) -> Option<u8> {
        if token == WETH || token == address!("6B175474E89094C44Da98b954EedeAC495271d0F") {
            Some(18)
        } else if token == USDC || token == USDT {
            Some(6)
        } else if token == address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599") {
            Some(8)
        } else {
            None
        }
    }

    fn route_quote_hop_status<'a>(
        quote_recorded: bool,
        hop_index: usize,
        failure_hop_index: Option<usize>,
        failure: Option<&'a str>,
    ) -> &'a str {
        if quote_recorded {
            "ok"
        } else if failure_hop_index == Some(hop_index) {
            failure.unwrap_or("quote_failed")
        } else if failure_hop_index
            .map(|failed_index| hop_index > failed_index)
            .unwrap_or(false)
        {
            "not_attempted_after_prior_hop_failure"
        } else {
            failure.unwrap_or("not_quoted")
        }
    }

    fn route_raw_amount_usd(token: Address, amount: U256, eth_price_usd: f64) -> Option<f64> {
        let amount_u128 = u128::try_from(amount).ok()?;
        if token == WETH {
            Some(amount_u128 as f64 / 1e18 * eth_price_usd)
        } else if token == USDC || token == USDT {
            Some(amount_u128 as f64 / 1e6)
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn route_corpus_record(
        &self,
        sample: &RouteSizeCorpusSample,
        path: &ArbPath,
        pools: &[Pool],
        canonical_pools: &HashMap<Address, crate::state::CanonicalPoolState>,
        configured_amount: U256,
        scan_id: B256,
        route_id: B256,
        head_block: u64,
        head_hash: B256,
        flash_fee_percentage: U256,
        flash_fee_block: u64,
        flash_fee_hash: B256,
        eth_price_usd: f64,
        gas_price_wei: u128,
        modeled_gas_units: u64,
        executor_bid_gas_cost_wei: U256,
        executor_bid_gas_used: u64,
        executor_bid_gas_limit: u64,
        priority_fee_wei: U256,
        minimum_keep_wei: U256,
        minimum_net_profit_usd: f64,
    ) -> serde_json::Value {
        let final_output = sample.final_output;
        let (delta_sign, delta_abs) = match final_output {
            Some(output) if output > sample.input => ("positive", output - sample.input),
            Some(output) if output < sample.input => ("negative", sample.input - output),
            Some(_) => ("zero", U256::ZERO),
            None => ("unavailable", U256::ZERO),
        };
        let gross_profit_usd = Self::route_raw_amount_usd(
            path.start_token,
            sample.gross_profit,
            eth_price_usd,
        );
        let signed_gross_delta_usd = Self::route_raw_amount_usd(
            path.start_token,
            delta_abs,
            eth_price_usd,
        )
        .map(|amount| if delta_sign == "negative" { -amount } else { amount });

        let flash_fee_raw = BalancerFlashFeeCache::fee_amount(
            sample.input,
            flash_fee_percentage,
        );
        let flash_fee_cost_usd = Self::route_raw_amount_usd(
            path.start_token,
            flash_fee_raw,
            eth_price_usd,
        );
        let gross_profit_for_costs_usd = gross_profit_usd.unwrap_or(0.0);
        let flash_fee_for_costs_usd = flash_fee_cost_usd.unwrap_or(f64::INFINITY);
        let profit_after_fee_usd = gross_profit_for_costs_usd - flash_fee_for_costs_usd;
        let gas_cost_wei = U256::from(modeled_gas_units)
            .saturating_mul(U256::from(gas_price_wei));
        let gas_cost_usd = gas_cost_wei
            .to::<u128>() as f64
            / 1e18
            * eth_price_usd;
        let profit_after_fee_eth_wei = if path.start_token == WETH {
            sample.gross_profit.saturating_sub(flash_fee_raw)
        } else {
            Self::usd_to_eth_wei(profit_after_fee_usd.max(0.0), eth_price_usd, false)
                .unwrap_or(U256::ZERO)
        };
        let contract_bribe_pct = Self::modeled_contract_bribe_pct(
            path.start_token,
            profit_after_fee_eth_wei,
            executor_bid_gas_cost_wei,
        );
        let contract_bribe_cost_usd =
            profit_after_fee_usd.max(0.0) * contract_bribe_pct as f64 / 100.0;
        let (priority_bid_pct, priority_bid_cost_wei) = if contract_bribe_pct == 0 {
            Self::modeled_external_priority_bid(
                profit_after_fee_eth_wei,
                executor_bid_gas_cost_wei,
                executor_bid_gas_used,
                executor_bid_gas_limit,
                priority_fee_wei,
                minimum_keep_wei,
            )
        } else {
            (0, U256::ZERO)
        };
        let priority_bid_cost_usd = priority_bid_cost_wei.to::<u128>() as f64
            / 1e18
            * eth_price_usd;
        let net_profit_usd = profit_after_fee_usd
            - gas_cost_usd
            - contract_bribe_cost_usd
            - priority_bid_cost_usd;

        let sizing_reason = if let Some(reason) = sample.quote_failure {
            reason
        } else if final_output.is_none() {
            "quote_failed"
        } else if delta_sign == "negative" || delta_sign == "zero" {
            "non_positive_gross_quote"
        } else if net_profit_usd < minimum_net_profit_usd {
            "modeled_net_below_min_profit_floor"
        } else if sample.modeled_net_score.is_zero() {
            "zero_optimizer_rank_score"
        } else {
            "sampled_size_not_selected_as_optimizer_peak"
        };

        let hop_rows: Vec<serde_json::Value> = path
            .hops
            .iter()
            .zip(pools.iter())
            .enumerate()
            .map(|(index, (hop, pool))| {
                let quote = sample.hops.get(index);
                let state = canonical_pools.get(&hop.pool);
                let version = state.and_then(|state| state.version);
                let state_digest = serde_json::to_vec(pool)
                    .ok()
                    .map(keccak256)
                    .map(|hash| format!("{hash:#x}"));
                let v3_failure_context = if sample.failure_hop_index == Some(index) {
                    match &pool.variant {
                        PoolVariant::UniswapV3(v3) => {
                            let zero_for_one = pool.token0 == hop.token_in;
                            let quote_failure_classification =
                                if v3.liquidity == 0 {
                                    "zero_active_liquidity".to_owned()
                                } else if v3.sqrt_price_x96.is_zero() {
                                    "invalid_sqrt_price".to_owned()
                                } else if v3.ticks.is_empty() {
                                    "no_initialized_tick_snapshot".to_owned()
                                } else if let Some(amount_in) = sample.failure_hop_amount_in {
                                    let ticks: Vec<crate::pricing::v3_exact::TickData> = v3
                                        .ticks
                                        .iter()
                                        .map(|(tick, liquidity_net)| {
                                            crate::pricing::v3_exact::TickData {
                                                tick: *tick,
                                                liquidity_net: *liquidity_net,
                                            }
                                        })
                                        .collect();
                                    match crate::pricing::v3_exact::swap_exact_input_detailed(
                                        v3.sqrt_price_x96,
                                        v3.liquidity,
                                        v3.tick,
                                        v3.fee,
                                        crate::pricing::tick_math::tick_spacing(v3.fee),
                                        &ticks,
                                        amount_in,
                                        zero_for_one,
                                    ) {
                                        Ok(_) => "diagnostic_exact_recheck_succeeded".to_owned(),
                                        Err(reason) => reason.as_str().to_owned(),
                                    }
                                } else {
                                    "failed_hop_input_unavailable".to_owned()
                                };
                            Some(serde_json::json!({
                                "factory": v3.factory.map(|factory| format!("{factory:#x}")),
                                "fee_pips": v3.fee,
                                "direction": if zero_for_one {
                                    "zero_for_one"
                                } else {
                                    "one_for_zero"
                                },
                                "current_tick": v3.tick,
                                "sqrt_price_x96": v3.sqrt_price_x96.to_string(),
                                "active_liquidity": v3.liquidity.to_string(),
                                "initialized_tick_count": v3.ticks.len(),
                                "min_supplied_initialized_tick": v3.ticks.iter().map(|(tick, _)| *tick).min(),
                                "max_supplied_initialized_tick": v3.ticks.iter().map(|(tick, _)| *tick).max(),
                                "quote_engine": if v3.ticks.is_empty() {
                                    "single_tick_fallback"
                                } else {
                                    "exact_tick_walk"
                                },
                                "quote_failure_classification": quote_failure_classification,
                            }))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                let mut row = serde_json::json!({
                    "pool": format!("{:#x}", hop.pool),
                    "dex": format!("{:?}", hop.dex),
                    "token_in": format!("{:#x}", hop.token_in),
                    "token_in_decimals": Self::known_route_token_decimals(hop.token_in),
                    "token_out": format!("{:#x}", hop.token_out),
                    "token_out_decimals": Self::known_route_token_decimals(hop.token_out),
                    "fee_bps": quote.map(|quote| quote.fee_bps)
                        .unwrap_or_else(|| detect_dex_fee(pool).basis_points()),
                    "amount_in_raw": quote
                        .map(|quote| quote.amount_in.to_string())
                        .or_else(|| {
                            (sample.failure_hop_index == Some(index))
                                .then(|| sample.failure_hop_amount_in.map(|amount| amount.to_string()))
                                .flatten()
                        }),
                    "amount_out_raw": quote.map(|quote| quote.amount_out.to_string()),
                    "price_impact_pct": quote.map(|quote| quote.price_impact_pct),
                    "pool_last_updated_block": pool.last_updated_block,
                    "pool_state_digest_keccak256": state_digest,
                    "state_version": version.map(|version| serde_json::json!({
                        "block_number": version.block_number,
                        "block_hash": version.block_hash.map(|hash| format!("{hash:#x}")),
                        "transaction_index": version.transaction_index,
                        "log_index": version.log_index,
                        "canonical": state.map(|state| state.version_is_canonical),
                        "end_of_block": state.map(|state| state.cursor_is_end_of_block),
                    })),
                    "quote_status": Self::route_quote_hop_status(
                        quote.is_some(),
                        index,
                        sample.failure_hop_index,
                        sample.quote_failure,
                    ),
                });
                if let Some(context) = v3_failure_context {
                    row["v3_failure_context"] = context;
                }
                row
            })
            .collect();

        let inner_calls = sample.inner_calls.clone();
        serde_json::json!({
            "schema_version": 1,
            "evidence_stage": "local_pool_quote_and_modeled_sizing",
            "scan_id": format!("{scan_id:#x}"),
            "route_id": format!("{route_id:#x}"),
            "chain_id": self.state.chain_id,
            "parent_block": head_block,
            "parent_hash": format!("{head_hash:#x}"),
            "anchor_token": format!("{:#x}", path.start_token),
            "anchor_decimals": Self::known_route_token_decimals(path.start_token),
            "configured_input_raw": configured_amount.to_string(),
            "input_raw": sample.input.to_string(),
            "size_source": sample.size_source,
            "quote_failure_hop_index": sample.failure_hop_index,
            "final_output_raw": final_output.map(|amount| amount.to_string()),
            "delta_sign": delta_sign,
            "delta_abs_raw": delta_abs.to_string(),
            "gross_delta_usd_estimate": signed_gross_delta_usd.filter(|v| v.is_finite()),
            "gross_profit_usd_estimate": gross_profit_usd.filter(|v| v.is_finite()),
            "hops": hop_rows,
            "flash_fee": {
                "provider": "Balancer",
                "percentage_raw_1e18": flash_fee_percentage.to_string(),
                "amount_raw": flash_fee_raw.to_string(),
                "source_block": flash_fee_block,
                "source_hash": format!("{flash_fee_hash:#x}"),
                "cost_usd_estimate": flash_fee_cost_usd.filter(|v| v.is_finite()),
            },
            "pricing_context": {
                "eth_price_usd": eth_price_usd.is_finite().then_some(eth_price_usd),
                "gas_price_wei": gas_price_wei.to_string(),
                "modeled_gas_units": modeled_gas_units,
                "modeled_gas_cost_wei": gas_cost_wei.to_string(),
                "modeled_gas_cost_usd": gas_cost_usd.is_finite().then_some(gas_cost_usd),
                "contract_bribe_pct": contract_bribe_pct,
                "contract_bribe_cost_usd": contract_bribe_cost_usd.is_finite().then_some(contract_bribe_cost_usd),
                "priority_bid_pct": priority_bid_pct,
                "priority_bid_cost_wei": priority_bid_cost_wei.to_string(),
                "priority_bid_cost_usd": priority_bid_cost_usd.is_finite().then_some(priority_bid_cost_usd),
                "effective_min_net_profit_usd": minimum_net_profit_usd,
                "modeled_net_usd_estimate": net_profit_usd.is_finite().then_some(net_profit_usd),
                "optimizer_rank_score_raw": sample.modeled_net_score.to_string(),
                "model_label": "math_estimate_not_execution_or_realized_pnl",
            },
            "candidate_status": sample.candidate_status.unwrap_or(sizing_reason),
            "sizing_rejection_reason": sizing_reason,
            "plan_status": sample.plan_status.unwrap_or("not_attempted"),
            "plan_reason": sample.plan_reason,
            "execution_plan_expected_profit_eth_wei": sample.expected_profit_eth_wei.map(|v| v.to_string()),
            "execution_plan_inner_calls": inner_calls,
            "outer_executor_calldata": serde_json::Value::Null,
            "outer_executor_calldata_reason": "constructed later by executor dispatch with provider, contract mode, retained-profit floor, bribe, target, fees, and retry context",
        })
    }

    fn usd_to_eth_wei(
        amount_usd: f64,
        eth_price_usd: f64,
        round_up: bool,
    ) -> Option<U256> {
        if !amount_usd.is_finite()
            || amount_usd < 0.0
            || !eth_price_usd.is_finite()
            || eth_price_usd <= 0.0
        {
            return None;
        }
        let amount_wei = amount_usd / eth_price_usd * 1e18;
        if !amount_wei.is_finite() || amount_wei > u128::MAX as f64 {
            return None;
        }
        let amount_wei = if round_up {
            amount_wei.ceil()
        } else {
            amount_wei.floor()
        };
        Some(U256::from(amount_wei as u128))
    }

    fn modeled_contract_bribe_pct(
        token: Address,
        gross_profit_after_flash_fee_wei: U256,
        gas_cost_wei: U256,
    ) -> u8 {
        if token != WETH {
            return 0;
        }
        let configured_cap = Self::env_u64("MAX_BUILDER_BRIBE_PCT", 50, 0, 90);
        if configured_cap == 0 {
            return 0;
        }
        let surplus = gross_profit_after_flash_fee_wei.saturating_sub(gas_cost_wei);
        let margin_bps = if gas_cost_wei.is_zero() {
            U256::from(20_000u64)
        } else {
            surplus.saturating_mul(U256::from(10_000u64)) / gas_cost_wei
        };
        let policy_pct = if margin_bps < U256::from(5_000u64) {
            25
        } else if margin_bps < U256::from(20_000u64) {
            40
        } else {
            50
        };
        policy_pct.min(configured_cap as u8)
    }

    /// Estimate only the extra priority-fee cost above the configured floor.
    /// This follows execute_with_flash_loan's 25/40/50% margin policy and
    /// retained-profit budget. The executor's exact gas estimate and fee cap
    /// remain authoritative during preflight.
    fn modeled_external_priority_bid(
        expected_profit_wei: U256,
        base_gas_cost_wei: U256,
        gas_used_estimate: u64,
        gas_limit_estimate: u64,
        priority_floor_wei: U256,
        minimum_keep_wei: U256,
    ) -> (u8, U256) {
        if gas_used_estimate == 0 || gas_limit_estimate == 0 {
            return (0, U256::ZERO);
        }
        let surplus = expected_profit_wei.saturating_sub(base_gas_cost_wei);
        let margin_bps = if base_gas_cost_wei.is_zero() {
            U256::from(20_000u64)
        } else {
            surplus.saturating_mul(U256::from(10_000u64)) / base_gas_cost_wei
        };
        let policy_pct = if margin_bps < U256::from(5_000u64) {
            25u8
        } else if margin_bps < U256::from(20_000u64) {
            40u8
        } else {
            50u8
        };
        // dispatch_candidate supplies route_max_pct=90. The adaptive bidding
        // manager clamps the operator cap to [5, 90] before applying it.
        let route_max_pct = Self::env_u64("MAX_BUILDER_BRIBE_PCT", 50, 0, 90) as u8;
        if route_max_pct == 0 {
            return (0, U256::ZERO);
        }
        let configured_cap = route_max_pct.clamp(5, 90);
        let bribe_pct = policy_pct.min(route_max_pct).clamp(5, configured_cap);
        let bid_budget = surplus.saturating_sub(minimum_keep_wei);
        let bribe_wei = bid_budget.saturating_mul(U256::from(bribe_pct))
            / U256::from(100u8);
        let priority_per_gas = bribe_wei / U256::from(gas_limit_estimate);
        let target_priority_wei = priority_per_gas.max(priority_floor_wei);
        // The executor converts the target to whole gwei before fee-cap
        // construction, so mirror that truncation here.
        let target_priority_gwei = target_priority_wei / U256::from(1_000_000_000u64);
        let floored_target_wei = target_priority_gwei
            .saturating_mul(U256::from(1_000_000_000u64));
        let extra_priority_wei = floored_target_wei.saturating_sub(priority_floor_wei);
        let extra_cost_wei = extra_priority_wei.saturating_mul(U256::from(gas_used_estimate));
        (bribe_pct, extra_cost_wei)
    }

    fn stable_priority_cost_raw(cost_wei: U256, eth_price_usd: f64) -> U256 {
        if !eth_price_usd.is_finite() || eth_price_usd <= 0.0 {
            return U256::MAX;
        }
        let Ok(cost_u128) = u128::try_from(cost_wei) else {
            return U256::MAX;
        };
        let cost_usd = cost_u128 as f64 / 1e18 * eth_price_usd;
        let stable_raw = cost_usd * 1e6; // USDC/USDT have 6 decimals here.
        if !stable_raw.is_finite() || stable_raw >= u128::MAX as f64 {
            return U256::MAX;
        }
        U256::from(stable_raw.ceil() as u128)
    }

    fn request_v3_tick_refresh_after_quote_failure(&self, pool: &Pool, token_in: Address) {
        if let PoolVariant::UniswapV3(v3) = &pool.variant {
            let zero_for_one = if token_in == pool.token0 {
                true
            } else if token_in == pool.token1 {
                false
            } else {
                return;
            };
            let current_head = self.state.latest_block.load(AtomOrd::Relaxed);
            self.state.request_v3_tick_refresh(
                pool.get_id(),
                current_head,
                zero_for_one,
                !v3.ticks.is_empty(),
            );
        }
    }

    /// Quote one fixed route at an arbitrary borrow size using the same pool
    /// math as candidate construction. Invalid tick windows and routes beyond
    /// the configured per-hop impact limit are rejected.
    fn route_profit_at_size(
        &self,
        path: &ArbPath,
        pools: &[Pool],
        amount_in: U256,
    ) -> Option<U256> {
        if amount_in.is_zero() || pools.len() != path.hops.len() || pools.is_empty() {
            return None;
        }

        let mut amount = amount_in;
        for (hop, pool) in path.hops.iter().zip(pools.iter()) {
            let fee_bps = detect_dex_fee(pool).basis_points();
            let Some(quote) = compute_pool_impact(pool, amount, hop.token_in, fee_bps) else {
                self.request_v3_tick_refresh_after_quote_failure(pool, hop.token_in);
                return None;
            };
            let impact_fraction = quote.price_impact_pct.abs() / 100.0;
            if !impact_fraction.is_finite()
                || impact_fraction > self.finder.max_price_impact
                || quote.amount_out.is_zero()
            {
                return None;
            }
            amount = quote.amount_out;
        }

        Some(amount.saturating_sub(amount_in))
    }

    /// Capture the raw per-hop values for a bounded route-corpus sample. This
    /// follows the same quote and impact checks as `route_profit_at_size` but
    /// retains the intermediate token amounts instead of collapsing losses to 0.
    fn trace_route_quote_at_size(
        &self,
        path: &ArbPath,
        pools: &[Pool],
        amount_in: U256,
    ) -> RouteQuoteTrace {
        if amount_in.is_zero() || pools.len() != path.hops.len() || pools.is_empty() {
            return RouteQuoteTrace {
                failure: Some("invalid_input_or_pool_snapshot"),
                ..RouteQuoteTrace::default()
            };
        }

        let mut amount = amount_in;
        let mut hops = Vec::with_capacity(path.hops.len());
        for (hop_index, (hop, pool)) in path.hops.iter().zip(pools.iter()).enumerate() {
            let fee_bps = detect_dex_fee(pool).basis_points();
            let Some(quote) = compute_pool_impact(pool, amount, hop.token_in, fee_bps) else {
                self.request_v3_tick_refresh_after_quote_failure(pool, hop.token_in);
                return RouteQuoteTrace {
                    hops,
                    failure: Some("quote_failed"),
                    failure_hop_index: Some(hop_index),
                    failure_hop_amount_in: Some(amount),
                    ..RouteQuoteTrace::default()
                };
            };
            let impact_fraction = quote.price_impact_pct.abs() / 100.0;
            if !impact_fraction.is_finite() || impact_fraction > self.finder.max_price_impact {
                return RouteQuoteTrace {
                    hops,
                    failure: Some("price_impact_limit"),
                    failure_hop_index: Some(hop_index),
                    failure_hop_amount_in: Some(amount),
                    ..RouteQuoteTrace::default()
                };
            }
            if quote.amount_out.is_zero() {
                return RouteQuoteTrace {
                    hops,
                    failure: Some("zero_amount_out"),
                    failure_hop_index: Some(hop_index),
                    failure_hop_amount_in: Some(amount),
                    ..RouteQuoteTrace::default()
                };
            }
            hops.push(RouteQuoteHop {
                amount_in: amount,
                amount_out: quote.amount_out,
                fee_bps,
                price_impact_pct: quote.price_impact_pct,
            });
            amount = quote.amount_out;
        }

        RouteQuoteTrace {
            final_output: Some(amount),
            hops,
            failure: None,
            failure_hop_index: None,
            failure_hop_amount_in: None,
        }
    }

    /// Sweep a bounded logarithmic range and return several high-scoring
    /// sizes around distinct peaks. The exact protected-output plan is built
    /// for each returned size, so a raw-profit winner cannot hide a feasible
    /// neighbor or another local peak.
    fn optimize_route_sizes(
        &self,
        path: &ArbPath,
        pools: &[Pool],
        profit_token: Address,
        configured_amount: U256,
        verified_probe_amount: U256,
        verified_probe_profit: Option<U256>,
        flash_fee_percentage: U256,
        modeled_gas_cost_wei: U256,
        executor_bid_gas_cost_wei: U256,
        executor_bid_gas_used: u64,
        executor_bid_gas_limit: u64,
        priority_floor_wei: U256,
        minimum_keep_wei: U256,
        eth_price_usd: f64,
        corpus_rows_to_capture: usize,
    ) -> OptimizedRouteSizes {
        if configured_amount.is_zero() || path.hops.is_empty() || pools.len() != path.hops.len() {
            return OptimizedRouteSizes::default();
        }
        // A nonzero V4 hook can alter amounts, fees, or swap execution. The
        // generic V3-style quote is not a sound sizing model for such a pool.
        if pools.iter().any(|pool| match &pool.variant {
            PoolVariant::UniswapV4(v4) => v4
                .hook_address
                .map(|hook| !hook.is_zero())
                .unwrap_or(false),
            _ => false,
        }) {
            return OptimizedRouteSizes::default();
        }

        // 32 logarithmic points cover approximately sqrt(2) size steps from
        // configured/256 through configured*256. A sparse probe plus one
        // ternary search can miss a second local peak around V3 tick changes.
        // Quotes apply the per-hop impact limit, cached rounded-up Balancer
        // fee, and the same fixed gas/WETH bribe model used by the final size
        // screen. The executor remains the final simulator/liquidity gate.
        const SCALE_Q8: [u64; 32] = [
            1, 2, 3, 4, 6, 8, 11, 16, 23, 32, 45, 64, 91, 128, 181, 256,
            362, 512, 724, 1_024, 1_448, 2_048, 2_896, 4_096, 5_793, 8_192,
            11_585, 16_384, 23_170, 32_768, 46_341, 65_536,
        ];
        const MAX_PEAKS_TO_REFINE: usize = 3;
        const MAX_PROTECTED_SIZE_CANDIDATES: usize = 5;
        const REFINE_ROUNDS: usize = 6;
        let max_multiplier = Self::env_u64("MULTIHOP_SIZE_MAX_MULTIPLIER", 256, 4, 256);
        let max_scale_q8 = max_multiplier.saturating_mul(256);
        let mut scales: Vec<u64> = SCALE_Q8
            .iter()
            .copied()
            .filter(|scale| *scale <= max_scale_q8)
            .collect();
        if scales.last().copied() != Some(max_scale_q8) {
            scales.push(max_scale_q8);
        }
        let score_after_modeled_costs = |amount: U256, gross_profit: U256| {
            let after_fee = gross_profit.saturating_sub(BalancerFlashFeeCache::fee_amount(
                amount,
                flash_fee_percentage,
            ));
            if profit_token != WETH {
                // Stable routes pay the builder through an external priority
                // bid. Gas is a size-independent cost, but the bid depends on
                // the route surplus, so reserve that variable part in ranking.
                let Ok(after_fee_u128) = u128::try_from(after_fee) else {
                    return U256::ZERO;
                };
                let profit_usd = after_fee_u128 as f64 / 1e6;
                let profit_eth_wei = Self::usd_to_eth_wei(profit_usd, eth_price_usd, false)
                    .unwrap_or(U256::ZERO);
                let (_, priority_cost_wei) = Self::modeled_external_priority_bid(
                    profit_eth_wei,
                    executor_bid_gas_cost_wei,
                    executor_bid_gas_used,
                    executor_bid_gas_limit,
                    priority_floor_wei,
                    minimum_keep_wei,
                );
                return after_fee.saturating_sub(
                    Self::stable_priority_cost_raw(priority_cost_wei, eth_price_usd),
                );
            }
            let bribe_pct = Self::modeled_contract_bribe_pct(
                profit_token,
                after_fee,
                executor_bid_gas_cost_wei,
            );
            let after_contract_bribe = after_fee
                .saturating_mul(U256::from(100u8.saturating_sub(bribe_pct)))
                .checked_div(U256::from(100u8))
                .unwrap_or(U256::ZERO);
            if bribe_pct > 0 {
                return after_contract_bribe.saturating_sub(modeled_gas_cost_wei);
            }
            let (_, priority_cost_wei) = Self::modeled_external_priority_bid(
                after_fee,
                executor_bid_gas_cost_wei,
                executor_bid_gas_used,
                executor_bid_gas_limit,
                priority_floor_wei,
                minimum_keep_wei,
            );
            after_fee
                .saturating_sub(modeled_gas_cost_wei)
                .saturating_sub(priority_cost_wei)
        };
        let mut samples: Vec<(U256, U256, U256)> = Vec::with_capacity(scales.len());
        let mut corpus_samples = Vec::with_capacity(corpus_rows_to_capture);
        let has_v3_route = pools
            .iter()
            .any(|pool| matches!(&pool.variant, PoolVariant::UniswapV3(_)));
        let make_retry_sample = |input: U256,
                                 size_source: &'static str,
                                 trace: RouteQuoteTrace|
         -> Option<RouteSizeCorpusSample> {
            let gross_profit = trace
                .final_output
                .map(|output| output.saturating_sub(input))
                .unwrap_or(U256::ZERO);
            let sample = RouteSizeCorpusSample {
                input,
                size_source,
                final_output: trace.final_output,
                gross_profit,
                modeled_net_score: score_after_modeled_costs(input, gross_profit),
                hops: trace.hops,
                quote_failure: trace.failure,
                failure_hop_index: trace.failure_hop_index,
                failure_hop_amount_in: trace.failure_hop_amount_in,
                candidate_status: None,
                plan_status: None,
                plan_reason: None,
                expected_profit_eth_wei: None,
                inner_calls: None,
            };
            Self::sample_has_retryable_empty_v3_failure(path, pools, &sample)
                .is_some()
                .then_some(sample)
        };
        // Same-head tick recovery must also work when route-corpus output is
        // disabled (the production default). Preserve one failed exact probe
        // independently of the bounded telemetry rows.
        let mut retry_sample = if verified_probe_profit.is_none() && has_v3_route {
            let trace = self.trace_route_quote_at_size(path, pools, verified_probe_amount);
            make_retry_sample(verified_probe_amount, "verified_probe", trace)
        } else {
            None
        };
        let mut retry_trace_attempted = retry_sample.is_some();
        for scale in &scales {
            let amount = (configured_amount.saturating_mul(U256::from(*scale))
                / U256::from(256u64))
                .max(U256::from(1u8));
            let capture_this_sample = corpus_samples.len() < corpus_rows_to_capture
                && matches!(*scale, 128 | 256);
            let trace = capture_this_sample
                .then(|| self.trace_route_quote_at_size(path, pools, amount));
            let gross_profit = if let Some(trace) = trace.as_ref() {
                trace
                    .final_output
                    .map(|output| output.saturating_sub(amount))
                    .unwrap_or(U256::ZERO)
            } else if amount == verified_probe_amount {
                verified_probe_profit.unwrap_or(U256::ZERO)
            } else {
                let quote = self.route_profit_at_size(path, pools, amount);
                if quote.is_none() && !retry_trace_attempted && has_v3_route {
                    // A successful seed probe does not guarantee that every
                    // larger optimizer size fits the attached tick snapshot.
                    // Trace only the first failed sweep size when corpus output
                    // is off, keeping this recovery diagnostic bounded.
                    retry_trace_attempted = true;
                    retry_sample = make_retry_sample(
                        amount,
                        "sweep_failure_probe",
                        self.trace_route_quote_at_size(path, pools, amount),
                    );
                }
                quote.unwrap_or(U256::ZERO)
            };
            let modeled_net_score = score_after_modeled_costs(amount, gross_profit);
            samples.push((amount, gross_profit, modeled_net_score));
            if let Some(trace) = trace {
                let sample = RouteSizeCorpusSample {
                    input: amount,
                    size_source: "bounded_sweep",
                    final_output: trace.final_output,
                    gross_profit,
                    modeled_net_score,
                    hops: trace.hops,
                    quote_failure: trace.failure,
                    failure_hop_index: trace.failure_hop_index,
                    failure_hop_amount_in: trace.failure_hop_amount_in,
                    candidate_status: None,
                    plan_status: None,
                    plan_reason: None,
                    expected_profit_eth_wei: None,
                    inner_calls: None,
                };
                if retry_sample.is_none()
                    && Self::sample_has_retryable_empty_v3_failure(path, pools, &sample).is_some()
                {
                    retry_sample = Some(sample.clone());
                    retry_trace_attempted = true;
                }
                corpus_samples.push(sample);
            }
        }

        // Add a closed-form seed only for an exactly two-hop V2 cycle. This is
        // a search point, never an executable quote: the same exact route quote,
        // modeled costs, protected plan, and retained-profit floor still decide
        // whether it survives. All other routes retain the existing sweep.
        let analytic_v2_seed = (|| {
            if path.hops.len() != 2
                || pools.len() != 2
                || path.hops[0].token_in != path.start_token
                || path.hops[0].token_out != path.hops[1].token_in
                || path.hops[1].token_out != path.start_token
                || path.hops[0].pool == path.hops[1].pool
                || path.hops[0].pool != pools[0].address
                || path.hops[1].pool != pools[1].address
            {
                return None;
            }

            let reserves_for_hop = |pool: &Pool, hop: &Hop| {
                if pool.address != hop.pool {
                    return None;
                }
                let PoolVariant::UniswapV2(v2) = &pool.variant else {
                    return None;
                };
                let (reserve_in, reserve_out) =
                    if hop.token_in == pool.token0 && hop.token_out == pool.token1 {
                        (v2.reserve0, v2.reserve1)
                    } else if hop.token_in == pool.token1 && hop.token_out == pool.token0 {
                        (v2.reserve1, v2.reserve0)
                    } else {
                        return None;
                    };
                Some((
                    U256::from(reserve_in),
                    U256::from(reserve_out),
                    detect_dex_fee(pool).basis_points(),
                ))
            };
            let (r1_in, r1_out, fee1_bps) = reserves_for_hop(&pools[0], &path.hops[0])?;
            let (r2_in, r2_out, fee2_bps) = reserves_for_hop(&pools[1], &path.hops[1])?;
            crate::pricing::uniswap::get_optimal_2_hop_with_fees(
                r1_in,
                r1_out,
                r2_in,
                r2_out,
                fee1_bps,
                fee2_bps,
                flash_fee_percentage,
            )
        })();

        if let Some(amount) = analytic_v2_seed {
            let minimum_size = (configured_amount / U256::from(256u64)).max(U256::from(1u8));
            let maximum_size = configured_amount
                .saturating_mul(U256::from(max_multiplier));
            if amount >= minimum_size && amount <= maximum_size {
                let existing_sample = samples
                    .iter()
                    .find(|sample| sample.0 == amount)
                    .copied();
                let size_source = if existing_sample.is_some() {
                    "bounded_sweep+analytic_v2_seed"
                } else {
                    "analytic_v2_seed"
                };
                if existing_sample.is_some() {
                    if let Some(corpus_sample) = corpus_samples
                        .iter_mut()
                        .find(|sample| sample.input == amount)
                    {
                        corpus_sample.size_source = size_source;
                    }
                }
                let capture_this_sample = corpus_samples.len() < corpus_rows_to_capture
                    && !corpus_samples.iter().any(|sample| sample.input == amount);
                let trace = capture_this_sample
                    .then(|| self.trace_route_quote_at_size(path, pools, amount));
                let gross_profit = if let Some(trace) = trace.as_ref() {
                    trace
                        .final_output
                        .map(|output| output.saturating_sub(amount))
                        .unwrap_or(U256::ZERO)
                } else if let Some((_, gross_profit, _)) = existing_sample {
                    gross_profit
                } else if amount == verified_probe_amount {
                    verified_probe_profit.unwrap_or(U256::ZERO)
                } else {
                    self.route_profit_at_size(path, pools, amount)
                        .unwrap_or(U256::ZERO)
                };
                let modeled_net_score = score_after_modeled_costs(amount, gross_profit);
                if existing_sample.is_none() {
                    samples.push((amount, gross_profit, modeled_net_score));
                }
                if let Some(trace) = trace {
                    corpus_samples.push(RouteSizeCorpusSample {
                        input: amount,
                        size_source,
                        final_output: trace.final_output,
                        gross_profit,
                        modeled_net_score,
                        hops: trace.hops,
                        quote_failure: trace.failure,
                        failure_hop_index: trace.failure_hop_index,
                        failure_hop_amount_in: trace.failure_hop_amount_in,
                        candidate_status: None,
                        plan_status: None,
                        plan_reason: None,
                        expected_profit_eth_wei: None,
                        inner_calls: None,
                    });
                }
            }
        }

        samples.sort_by(|a, b| a.0.cmp(&b.0));
        samples.dedup_by(|a, b| a.0 == b.0);

        let best_index = samples
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.2.cmp(&b.2))
            .map(|(index, _)| index);
        let Some(best_index) = best_index else {
            return OptimizedRouteSizes {
                candidates: Vec::new(),
                corpus_samples,
                retry_sample,
            };
        };
        if samples[best_index].1.is_zero() || samples[best_index].2.is_zero() {
            return OptimizedRouteSizes {
                candidates: Vec::new(),
                corpus_samples,
                retry_sample,
            };
        }

        let mut peak_indices = Vec::new();
        for index in 0..samples.len() {
            let score = samples[index].2;
            let at_least_left = index == 0 || score >= samples[index - 1].2;
            let at_least_right = index + 1 == samples.len() || score >= samples[index + 1].2;
            let beats_neighbor = index == 0
                || index + 1 == samples.len()
                || score > samples[index - 1].2
                || score > samples[index + 1].2;
            if !score.is_zero() && at_least_left && at_least_right && beats_neighbor {
                peak_indices.push(index);
            }
        }
        if peak_indices.is_empty() {
            peak_indices.push(best_index);
        }
        peak_indices.sort_by(|left, right| samples[*right].2.cmp(&samples[*left].2));
        peak_indices.truncate(MAX_PEAKS_TO_REFINE);

        let quote_at = |amount: U256| {
            let gross = if amount == verified_probe_amount {
                verified_probe_profit.unwrap_or(U256::ZERO)
            } else {
                self.route_profit_at_size(path, pools, amount)
                    .unwrap_or(U256::ZERO)
            };
            let modeled_net_score = score_after_modeled_costs(amount, gross);
            (gross, modeled_net_score)
        };

        let mut refined = Vec::with_capacity(peak_indices.len());
        for (peak_rank, peak_index) in peak_indices.into_iter().enumerate() {
            let (mut best_amount, mut best_gross, mut best_score) = samples[peak_index];
            let mut left = samples[peak_index.saturating_sub(1)].0;
            let mut right = samples[(peak_index + 1).min(samples.len() - 1)].0;

            // Also evaluate both grid neighbors of the best modeled-net peak
            // after slippage protection. Protected profit can rank these
            // slightly smaller sizes above the unprotected optimum.
            if peak_rank == 0 {
                for neighbor_index in [
                    peak_index.saturating_sub(1),
                    (peak_index + 1).min(samples.len() - 1),
                ] {
                    let (amount, gross, score) = samples[neighbor_index];
                    if !gross.is_zero() && !score.is_zero() {
                        refined.push((amount, gross, score));
                    }
                }
            }

            for _ in 0..REFINE_ROUNDS {
                let third = right.saturating_sub(left) / U256::from(3u8);
                if third.is_zero() {
                    break;
                }
                let mid1 = left + third;
                let mid2 = right - third;
                let (gross1, score1) = quote_at(mid1);
                let (gross2, score2) = quote_at(mid2);
                if score1 > best_score {
                    (best_amount, best_gross, best_score) = (mid1, gross1, score1);
                }
                if score2 > best_score {
                    (best_amount, best_gross, best_score) = (mid2, gross2, score2);
                }
                if score1 < score2 {
                    left = mid1;
                } else {
                    right = mid2;
                }
            }
            if !best_gross.is_zero() && !best_score.is_zero() {
                refined.push((best_amount, best_gross, best_score));
            }
        }

        refined.sort_by(|left, right| {
            right.2.cmp(&left.2).then_with(|| left.0.cmp(&right.0))
        });
        let mut seen = HashSet::new();
        let candidates = refined
            .into_iter()
            .filter_map(|(amount, gross, _)| seen.insert(amount).then_some((amount, gross)))
            .take(MAX_PROTECTED_SIZE_CANDIDATES)
            .collect();
        OptimizedRouteSizes {
            candidates,
            corpus_samples,
            retry_sample,
        }
    }

    /// Sync pools from State into MultiHopFinder
    async fn sync_pools_from_state(&self) {
        let current_count = self.state.pools.len() as u64;
        let last_count = self.last_pool_count.load(std::sync::atomic::Ordering::Relaxed);

        // Only re-sync if pool count changed significantly
        let delta = current_count.abs_diff(last_count);
        if last_count > 0 && delta < Self::configured_resync_pool_delta() {
            return;
        }

        let pools: Vec<PoolData> = self
            .state
            .pools
            .iter()
            .filter_map(|entry| Self::pool_data_from_state(entry.value()))
            .collect();
        let synced = pools.len() as u64;
        self.finder.register_pools(pools).await;

        self.last_pool_count.store(current_count, std::sync::atomic::Ordering::Relaxed);
        if synced > 0 {
            let stats = self.finder.stats().await;
            info!("MULTIHOP: Synced {} pools -> {} tokens, {} indexed pools",
                synced, stats.tokens_tracked, stats.pools_indexed);
        }
    }

    /// Refresh just the current fresh-pool slice before pathfinding. The reserve
    /// refresher mutates State directly and does not emit PoolUpdate events, so
    /// relying on event sync or pool-count changes leaves the finder graph stale.
    async fn sync_fresh_pools_from_state(
        &self,
        current_block: u64,
    ) -> (HashSet<Address>, HashMap<Address, crate::state::CanonicalPoolState>) {
        let canonical_snapshot = self.state.snapshot_canonical_pool_state();
        let mut allowed_pool_ids = HashSet::new();
        let mut fresh_pool_data = Vec::new();
        let mut fresh_by_kind = [0usize; 11];
        let mut stale_pools = 0usize;
        let mut future_pools = 0usize;
        let mut zero_reserve_pools = 0usize;
        let mut nonzero_excluded_pools = 0usize;
        for canonical_pool in canonical_snapshot.pools.values() {
            let pool_ref = &canonical_pool.pool;
            let kind = match &pool_ref.variant {
                PoolVariant::UniswapV2(_) => 0,
                PoolVariant::UniswapV3(_) => 1,
                PoolVariant::UniswapV4(_) => 2,
                PoolVariant::Curve(_) => 3,
                PoolVariant::CurveV2(_) => 4,
                PoolVariant::BalancerV2(_) => 5,
                PoolVariant::FluidDex(_) => 6,
                PoolVariant::AaveV3(_) => 7,
                PoolVariant::MakerPSM(_) => 8,
                PoolVariant::Maverick(_) => 9,
                PoolVariant::Dodo(_) | PoolVariant::Bancor(_) | PoolVariant::CowSwapSettlement(_) => 10,
            };
            if pool_ref.last_updated_block > current_block {
                future_pools += 1;
                continue;
            }
            if !Self::pool_is_fresh(pool_ref, current_block) {
                stale_pools += 1;
                continue;
            }
            fresh_by_kind[kind] += 1;
            let (reserve0, reserve1) = pool_ref.get_virtual_reserves();
            if reserve0 == 0 || reserve1 == 0 {
                zero_reserve_pools += 1;
                continue;
            }
            if let Some(pool_data) = Self::pool_data_from_state(pool_ref) {
                allowed_pool_ids.insert(pool_ref.address);
                fresh_pool_data.push(pool_data);
            } else {
                nonzero_excluded_pools += 1;
            }
        }
        let synced = fresh_pool_data.len();
        self.finder.register_pools(fresh_pool_data).await;
        info!(
            "[MULTIHOP-STATE-CENSUS] block={} total={} fresh={} stale={} future={} fresh_v2={} fresh_v3={} fresh_v4={} fresh_curve={} fresh_curvev2={} fresh_balancer={} fresh_fluid={} fresh_aave={} fresh_maker={} fresh_maverick={} fresh_other={} zero_reserve={} nonzero_excluded={} route_eligible={}",
            current_block,
            self.state.pools.len(),
            fresh_by_kind.iter().sum::<usize>(),
            stale_pools,
            future_pools,
            fresh_by_kind[0],
            fresh_by_kind[1],
            fresh_by_kind[2],
            fresh_by_kind[3],
            fresh_by_kind[4],
            fresh_by_kind[5],
            fresh_by_kind[6],
            fresh_by_kind[7],
            fresh_by_kind[8],
            fresh_by_kind[9],
            fresh_by_kind[10],
            zero_reserve_pools,
            nonzero_excluded_pools,
            synced,
        );
        debug!(
            "[MULTIHOP-STATE-SYNC] block={} fresh_graph_pools={}",
            current_block, synced
        );
        (allowed_pool_ids, canonical_snapshot.pools)
    }

    fn pool_data_from_state(pool: &Pool) -> Option<PoolData> {
        let (r0, r1) = pool.get_virtual_reserves();
        if r0 == 0 || r1 == 0 {
            return None;
        }

        let (dex, fee_bps) = match &pool.variant {
            PoolVariant::UniswapV2(v2) => (DexType::UniswapV2, v2.fee),
            PoolVariant::UniswapV3(v3) => (DexType::UniswapV3, v3.fee),
            // The active flash-loan submission path rejects V4 PoolManager
            // targets. Keep those pools out of this V2/V3/CEX-style cycle
            // graph so optimistic V4 quotes cannot occupy the top-K shortlist.
            PoolVariant::UniswapV4(_) => return None,
            PoolVariant::Curve(_) | PoolVariant::CurveV2(_) => (DexType::Curve, 4),
            PoolVariant::BalancerV2(_) => (DexType::Balancer, 30),
            PoolVariant::FluidDex(f) => (DexType::FluidDex, f.fee),
            // The active collector does not refresh Maverick state and the
            // executor has no Maverick calldata encoder. Exclude it from routes.
            PoolVariant::Maverick(_) => return None,
            // These variants have quote/proxy modeling but no executor swap-hop
            // calldata encoder. Do not let them enter executable MultiHop paths.
            PoolVariant::AaveV3(_) | PoolVariant::MakerPSM(_) => return None,
            _ => return None,
        };

        Some(PoolData {
            address: pool.address,
            token0: pool.token0,
            token1: pool.token1,
            reserve0: U256::from(r0),
            reserve1: U256::from(r1),
            fee_bps,
            dex,
            // Build the quote snapshot once. The finder stores PoolData behind
            // Arc so graph snapshots and DFS share this immutable pricing state.
            pool: Pool {
                address: pool.address,
                token0: pool.token0,
                token1: pool.token1,
                variant: pool.variant.clone(),
                last_updated_block: 0,
            },
        })
    }

    async fn sync_pool_from_event(&self, update: &PoolUpdate) {
        let pool = update
            .pool_id
            .and_then(|pool_id| self.state.get_pool_by_id(&pool_id))
            .or_else(|| self.state.get_pool(&update.address));
        if let Some(pool_data) = pool.as_ref().and_then(Self::pool_data_from_state) {
            self.finder.register_pool(pool_data).await;
        }
    }

    fn validated_token_path(start_token: Address, path: &ArbPath) -> Option<Vec<Address>> {
        if path.start_token != start_token || path.hops.len() < 2 {
            return None;
        }

        let mut current = start_token;
        let mut token_path = Vec::with_capacity(path.hops.len() + 1);
        token_path.push(start_token);
        for hop in &path.hops {
            if hop.token_in != current || hop.token_in == hop.token_out {
                return None;
            }
            current = hop.token_out;
            token_path.push(current);
        }

        (current == start_token).then_some(token_path)
    }

    fn hop_matches_pool_pair(hop: &Hop, token0: Address, token1: Address) -> bool {
        hop.token_in != hop.token_out
            && ((token0 == hop.token_in && token1 == hop.token_out)
                || (token1 == hop.token_in && token0 == hop.token_out))
    }


    /// Build an ExecutionPlan against the exact pool snapshot used for route
    /// sizing, so concurrent state updates cannot change the quote mid-build.
    fn build_execution_plan_from_path(
        &self,
        path: &ArbPath,
        route_pools: &[crate::state::pool::Pool],
        start_token: Address,
        expected_profit_eth_wei: U256,
        flash_fee_eth_wei: U256,
        quote_diagnostics: &mut Option<ProtectedQuoteDiagnostics>,
    ) -> Result<crate::types::ExecutionPlan, &'static str> {
        let n = path.hops.len();
        let Some(token_path) = Self::validated_token_path(start_token, path) else {
            debug!(
                "[MULTIHOP-ROUTE-REJECT] reason=disconnected_or_open_cycle start={:?} hops={}",
                start_token,
                n,
            );
            return Err("disconnected_or_open_cycle");
        };

        if route_pools.len() != n {
            return Err("pool_snapshot_len_mismatch");
        }

        // Reuse the immutable pool clones already used for probe verification
        // and size optimization. This avoids re-reading mutable State here while
        // retaining the freshness and token-pair checks before calldata encoding.
        let current_block = self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed);
        let mut pools: Vec<crate::state::pool::Pool> = Vec::with_capacity(n);

        for (hop, pool) in path.hops.iter().zip(route_pools.iter()) {
            if hop.pool != pool.address {
                return Err("pool_snapshot_address_mismatch");
            }
            if !Self::hop_matches_pool_pair(hop, pool.token0, pool.token1) {
                debug!(
                    "[MULTIHOP-ROUTE-REJECT] reason=pool_pair_mismatch pool={:?} hop={:?}->{:?} pool_tokens={:?}/{:?}",
                    hop.pool,
                    hop.token_in,
                    hop.token_out,
                    pool.token0,
                    pool.token1,
                );
                return Err("pool_pair_mismatch");
            }
            if !Self::pool_is_fresh(&pool, current_block) {
                return Err("pool_stale");
            }
            pools.push(pool.clone());
        }

        // Simulate to get amounts for slippage calculation
        let mut amounts_out: Vec<u128> = Vec::with_capacity(n);
        let mut hop_impacts: Vec<f64> = Vec::with_capacity(n);
        let mut current_amount = path.input_amount;

        for i in 0..n {
            let token_in = token_path[i];
            let fee_bps = detect_dex_fee(&pools[i]).basis_points();
            let impact = compute_pool_impact(&pools[i], current_amount, token_in, fee_bps);
            let out = if let Some(ref imp) = impact {
                hop_impacts.push(imp.price_impact_pct);
                match TryInto::<u128>::try_into(imp.amount_out) {
                    Ok(v) => v,
                    Err(_) => return Err("nominal_amount_out_overflow"),
                }
            } else {
                return Err("nominal_quote_failed");
            };
            amounts_out.push(out);
            current_amount = U256::from(out);
        }

        // Apply slippage protection
        let slippage_bps = compute_multihop_slippage(&hop_impacts);
        // Execution forwards the protected output from each hop as the next
        // hop's fixed input. Re-quote every downstream hop from that reduced
        // input before deriving its minOut; applying independent haircuts to
        // nominal outputs can demand more from a V2 pair than its actual input
        // supports, causing invariant reverts (for example Pancake: K).
        let mut protected_quotes: Vec<u128> = Vec::with_capacity(n);
        let mut protected = Vec::with_capacity(n);
        let mut protected_input = path.input_amount;
        for i in 0..n {
            let token_in = token_path[i];
            let fee_bps = detect_dex_fee(&pools[i]).basis_points();
            let impact = compute_pool_impact(
                &pools[i],
                protected_input,
                token_in,
                fee_bps,
            )
            .ok_or("protected_quote_failed")?;
            let output: u128 = impact
                .amount_out
                .try_into()
                .map_err(|_| "protected_amount_out_overflow")?;
            protected_quotes.push(output);
            protected = apply_hop_weighted_slippage(&protected_quotes, slippage_bps);
            protected_input = U256::from(
                *protected
                    .get(i)
                    .ok_or("protected_output_missing")?,
            );
        }

        let input_u128: u128 = path
            .input_amount
            .try_into()
            .map_err(|_| "input_amount_overflow")?;
        let nominal_final = *amounts_out.last().ok_or("nominal_output_missing")?;
        let protected_final = *protected.last().ok_or("protected_output_missing")?;
        let nominal_profit = nominal_final.saturating_sub(input_u128);
        let protected_profit = protected_final.saturating_sub(input_u128);
        *quote_diagnostics = Some(ProtectedQuoteDiagnostics {
            input_raw: input_u128,
            nominal_final_raw: nominal_final,
            protected_final_raw: protected_final,
            nominal_profit_raw: nominal_profit,
            protected_profit_raw: protected_profit,
            slippage_bps,
        });
        if nominal_profit == 0 {
            return Err("zero_nominal_profit");
        }
        if protected_profit == 0 {
            return Err("zero_protected_profit");
        }
        // The executor consumes this ETH-equivalent estimate for its strict
        // profit gates. Scale it to the route's recursively protected output so
        // the on-chain floor does not assume nominal, unprotected amounts.
        let protected_gross_expected_profit = expected_profit_eth_wei
            .saturating_mul(U256::from(protected_profit))
            / U256::from(nominal_profit);
        // The lender fee depends on the borrowed principal, not the realized
        // swap output. Subtract it after applying the protected-output ratio.
        let conservative_expected_profit =
            protected_gross_expected_profit.saturating_sub(flash_fee_eth_wei);

        // Build the multi-hop calldata
        let pool_refs: Vec<&crate::state::pool::Pool> = pools.iter().collect();
        let contract_address = self
            .contract_address
            .ok_or("missing_executor_contract")?;
        if contract_address.is_zero() {
            return Err("zero_executor_contract");
        }

        let (targets, payloads, values) = build_multihop_steps(
            &pool_refs,
            &token_path,
            &protected,
            path.input_amount,
            contract_address,
        );

        if targets.is_empty() {
            return Err("empty_encoded_plan");
        }

        Ok(crate::types::ExecutionPlan {
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            strategy_name: format!("Multi-Hop Finder ({}-hop)", n),
            expected_profit: conservative_expected_profit,
            targets,
            payloads,
            values,
            flash_loan_amount: Some(path.input_amount),
            flash_loan_token: Some(start_token),
            token_path,
            // Route scoring and execution use the shared Balancer fee snapshot.
            // Pin the provider so executor probing cannot switch to Aave and
            // silently change the fee schedule after sizing.
            flash_loan_provider: Some("Balancer".to_string()),
        })
    }
}

#[async_trait]
impl Strategy for MultiHopStrategy {
    fn name(&self) -> &str { "Multi-Hop Finder" }

    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::NewBlock, SignalCategory::PoolUpdate]
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::NewBlock(header) => {
                // Local-node refresh is committed before the manager evaluates the
                // NewBlock event. Reuse the pool-update search path so the finder
                // evaluates the refreshed snapshot instead of waiting for a later
                // log (which otherwise observes the previous freshness window).
                let Some(entry) = self.state.pools.iter().next() else {
                    return Ok(None);
                };
                let update = PoolUpdate {
                    address: entry.value().address,
                    pool_id: Some(*entry.key()),
                    event: PoolEvent::UniswapV2Sync {
                        reserve0: U256::ZERO,
                        reserve1: U256::ZERO,
                    },
                    block_number: header.number,
                    block_hash: Some(header.hash),
                    transaction_index: None,
                    log_index: None,
                    removed: false,
                };
                self.process_event(&CollectorEvent::PoolUpdate(update)).await
            }
            CollectorEvent::PoolUpdate(update) => {
                let count = self.event_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                // Keep the compact route graph in sync with reserve/price events;
                // a stable pool count does not mean pool prices are unchanged.
                self.sync_pool_from_event(update).await;

                // Sync pools periodically
                if count % self.sync_interval == 0 {
                    self.sync_pools_from_state().await;
                }

                // Search cadence decoupled from sync cadence so we do not skip 49/50 updates.
                if count % self.search_every_n_events != 0 {
                    return Ok(None);
                }

                // Pin fee, pool, and target selection to one state height. A
                // log from a block newer than the committed state is not ready
                // to scan; leave this height unclaimed so NewBlock can retry.
                let Some(snapshot_head) = self.state.canonical_head() else {
                    info!("[MULTIHOP-SNAPSHOT-SKIP] event_block={} reason=canonical_head_unavailable", update.block_number);
                    return Ok(None);
                };
                let snapshot_block = snapshot_head.number;
                let snapshot_hash = snapshot_head.hash;
                if update.block_number > snapshot_block {
                    info!(
                        "[MULTIHOP-SNAPSHOT-SKIP] event_block={} snapshot_block={} reason=state_behind_event",
                        update.block_number,
                        snapshot_block,
                    );
                    return Ok(None);
                }
                let Some(fee_cache) = self.balancer_flash_fee_cache.as_ref() else {
                    warn!("[MULTIHOP-FLASH-FEE] status=cache_not_configured candidate=skipped");
                    return Ok(None);
                };
                let Some(flash_fee_snapshot) = fee_cache.snapshot_for_head(snapshot_block, snapshot_hash) else {
                    warn!(
                        "[MULTIHOP-FLASH-FEE] status=unavailable_stale_or_hash_mismatch candidate=skipped current_block={} current_hash={:#x}",
                        snapshot_block, snapshot_hash
                    );
                    return Ok(None);
                };
                // Claim a search only after the fee cache is usable for bounded
                // route diagnostics. If it is unavailable, a later event can
                // retry when the background refresh catches up.
                let scan_key = (snapshot_block, snapshot_hash);
                let should_scan = {
                    let mut last_search_head = self.last_search_head.lock();
                    if *last_search_head == Some(scan_key) {
                        false
                    } else {
                        *last_search_head = Some(scan_key);
                        true
                    }
                };
                if !should_scan {
                    return Ok(None);
                }

                let eth_price = self.usd_oracle.get_eth_price_usd();
                if eth_price <= 0.0 { return Ok(None); }

                let (projected_base_fee_wei, priority_fee_wei) = if let Some(ref oracle) = self.gas_oracle {
                    let (base_fee_wei, priority_fee_wei) = oracle.get_fees();
                    let projected_base_fee_wei = base_fee_wei
                        .saturating_add(base_fee_wei / 8)
                        .saturating_add(1);
                    (projected_base_fee_wei, priority_fee_wei)
                } else {
                    (0, 500_000_000)
                };
                let gas_price_wei = projected_base_fee_wei.saturating_add(priority_fee_wei);

                // Discover cycles using a small probe so a single configured
                // flash-loan size does not decide whether a route exists. The
                // shortlist is then re-quoted over a logarithmic size range.
                let anchors = vec![
                    (WETH, U256::from(Self::configured_weth_start_wei())),
                    (USDC, U256::from(Self::configured_usdc_start_units())),
                    (USDT, U256::from(Self::configured_usdt_start_units())),
                ];
                // A single tiny probe can discard a route that only clears
                // trading fees at a larger size. Search three logarithmically
                // separated amounts concurrently under a bounded per-probe
                // deadline so wider size coverage does not serialize latency.
                const PROBE_SCALES: [(u64, u64); 3] = [(1, 64), (1, 1), (16, 1)];
                // The focus capture exhausted all 54 per-query deadlines at
                // 80 ms while the host retained CPU headroom. Extend only this
                // profile; configured mode keeps its existing 80 ms cap.
                const MAX_CONFIGURED_PER_PROBE_TIMEOUT_MS: u64 = 80;
                let multi_hop_focus =
                    crate::config::StrategyProfile::multi_hop_focus_enabled_from_env();
                let per_probe_budget_ms = if multi_hop_focus {
                    Self::env_u64(
                        "MULTIHOP_FOCUS_PER_PROBE_TIMEOUT_MS",
                        MAX_FOCUS_PER_PROBE_TIMEOUT_MS,
                        5,
                        MAX_FOCUS_PER_PROBE_TIMEOUT_MS,
                    )
                } else {
                    let configured_probe_budget_ms =
                        Self::env_u64("MULTIHOP_TOKEN_TIMEOUT_MS", 50, 5, 60);
                    let default_per_probe_budget_ms = configured_probe_budget_ms.min(40);
                    Self::env_u64(
                        "MULTIHOP_PER_PROBE_TIMEOUT_MS",
                        default_per_probe_budget_ms,
                        5,
                        MAX_CONFIGURED_PER_PROBE_TIMEOUT_MS,
                    )
                };
                let mut queries = Vec::with_capacity(anchors.len() * PROBE_SCALES.len());
                let mut query_anchor_indices = Vec::with_capacity(queries.capacity());
                for (anchor_index, (token, configured_amount)) in anchors.iter().enumerate() {
                    for (numerator, denominator) in PROBE_SCALES {
                        let probe_amount = configured_amount
                            .saturating_mul(U256::from(numerator))
                            / U256::from(denominator);
                        queries.push((*token, probe_amount.max(U256::from(1u8))));
                        query_anchor_indices.push(anchor_index);
                    }
                }
                let max_paths_per_token = if multi_hop_focus {
                    Self::env_usize("MULTIHOP_FOCUS_MAX_PATHS_PER_TOKEN", 32, 1, 200)
                } else {
                    Self::env_usize("MULTIHOP_MAX_PATHS_PER_TOKEN", 20, 1, 200)
                };
                let freshness_block = snapshot_block;
                let state_sync_started = std::time::Instant::now();
                let (fresh_pool_ids, mut canonical_pool_snapshot) =
                    self.sync_fresh_pools_from_state(freshness_block).await;
                let state_sync_ms = state_sync_started.elapsed().as_millis();
                info!(
                    "[MULTIHOP-FRESH-POOLS] block={} allowed={} total={} state_sync_ms={}",
                    freshness_block,
                    fresh_pool_ids.len(),
                    self.state.pools.len(),
                    state_sync_ms
                );
                let probed_paths = self
                    .finder
                    .find_paths_many_fresh_with_budget(
                        &queries,
                        &fresh_pool_ids,
                        per_probe_budget_ms,
                    )
                    .await;
                let mut merged_routes: Vec<HashMap<Vec<Address>, ArbPath>> = (0..anchors.len())
                    .map(|_| HashMap::new())
                    .collect();
                for (query_index, paths) in probed_paths.iter().enumerate() {
                    let Some(anchor_index) = query_anchor_indices.get(query_index).copied() else {
                        continue;
                    };
                    for path in paths {
                        let route_key: Vec<Address> =
                            path.hops.iter().map(|hop| hop.pool).collect();
                        let routes = &mut merged_routes[anchor_index];
                        match routes.entry(route_key) {
                            std::collections::hash_map::Entry::Occupied(mut entry)
                                if path > entry.get() =>
                            {
                                entry.insert(path.clone());
                            }
                            std::collections::hash_map::Entry::Occupied(_) => {}
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                entry.insert(path.clone());
                            }
                        }
                    }
                }
                let probe_routes = probed_paths.iter().map(Vec::len).sum::<usize>();
                let mut paths_by_token = Vec::with_capacity(anchors.len());
                for routes in merged_routes {
                    let mut paths: Vec<ArbPath> = routes.into_values().collect();
                    paths.sort_by(|a, b| b.cmp(a));
                    paths.truncate(max_paths_per_token);
                    paths_by_token.push(paths);
                }
                info!(
                    "[MULTIHOP-PROBES] anchors={} probes_per_anchor={} sizes=[1/64,1,16] per_probe_budget_ms={} max_search_workers={}",
                    anchors.len(),
                    PROBE_SCALES.len(),
                    per_probe_budget_ms,
                    queries.len().min(9),
                );
                let optimize_paths_per_token = if multi_hop_focus {
                    Self::env_usize(
                        "MULTIHOP_FOCUS_OPTIMIZE_PATHS_PER_TOKEN",
                        32,
                        1,
                        32,
                    )
                } else {
                    Self::env_usize("MULTIHOP_OPTIMIZE_PATHS_PER_TOKEN", 20, 1, 32)
                }
                .min(max_paths_per_token);
                let route_corpus_max_rows = Self::env_usize(
                    "MULTIHOP_ROUTE_CORPUS_MAX_ROWS",
                    0,
                    0,
                    MAX_ROUTE_CORPUS_ROWS,
                );
                let corpus_scan_id = Self::route_corpus_scan_id(
                    self.state.chain_id,
                    snapshot_block,
                    snapshot_hash,
                );
                if route_corpus_max_rows > 0 {
                    info!(
                        "[MULTIHOP-ROUTE-CORPUS] enabled=true process_cap={} rows_emitted={}",
                        route_corpus_max_rows,
                        self.route_corpus_rows_emitted.load(AtomOrd::Relaxed),
                    );
                }

                let mut best_opp: Option<Opportunity> = None;
                let mut best_profit_usd = 0.0f64;
                let mut stale_routes_rejected = 0usize;
                let current_block = snapshot_block;
                let minimum_net_profit_usd = crate::pricing::profit::effective_min_net_profit_usd(
                    self.min_profit_usd,
                );
                let minimum_keep_wei = Self::usd_to_eth_wei(
                    minimum_net_profit_usd,
                    eth_price,
                    true,
                )
                .unwrap_or(U256::MAX);

                let mut optimized_routes = 0usize;
                let mut size_peak_candidates_evaluated = 0usize;
                let mut size_bound_hits = 0usize;
                let mut shortlist_positive_routes = 0usize;
                let mut nonpositive_probe_routes = 0usize;
                let mut probe_quote_mismatches = 0usize;
                let mut size_search_rejected = 0usize;
                let mut minimum_net_floor_rejected = 0usize;
                let mut positive_net_below_floor_rejected = 0usize;
                let mut plan_build_rejected = 0usize;
                let mut fee_block_rejected = 0usize;
                let mut route_state_rejected = 0usize;
                let mut route_state_unprovable_rejected = 0usize;
                let mut route_state_missing_rejected = 0usize;
                let mut plan_reject_reasons =
                    std::collections::HashMap::<&'static str, usize>::new();
                let mut protected_floor_rejected = 0usize;
                let mut best_sized_gross_profit_usd: Option<f64> = None;
                let mut best_modeled_flash_fee_cost_usd: Option<f64> = None;
                let mut best_modeled_contract_bribe_cost_usd: Option<f64> = None;
                let mut best_modeled_priority_bid_cost_usd: Option<f64> = None;
                let mut best_modeled_gas_cost_usd: Option<f64> = None;
                let mut best_sized_net_usd: Option<f64> = None;
                let mut best_positive_below_floor: Option<PlanRejectObservation> = None;
                let mut best_plan_reject: Option<PlanRejectObservation> = None;
                let mut size_sweep_observations: Vec<(f64, String)> = Vec::new();
                let size_max_multiplier = Self::env_u64("MULTIHOP_SIZE_MAX_MULTIPLIER", 256, 4, 256);
                let sizing_started = std::time::Instant::now();
                let mut same_head_retry_used = false;
                for ((token, configured_amount), paths) in anchors.iter().zip(paths_by_token.iter()) {
                    for path in paths.iter().take(optimize_paths_per_token) {
                        if path.profit > 0 {
                            shortlist_positive_routes += 1;
                        } else {
                            nonpositive_probe_routes += 1;
                        }
                        let mut route_pools = Vec::with_capacity(path.hops.len());
                        let mut path_is_fresh = true;
                        for hop in &path.hops {
                            match canonical_pool_snapshot.get(&hop.pool) {
                                Some(pool_state)
                                    if Self::pool_is_fresh(&pool_state.pool, current_block) =>
                                {
                                    route_pools.push(pool_state.pool.clone());
                                }
                                _ => {
                                    path_is_fresh = false;
                                    break;
                                }
                            }
                        }
                        if !path_is_fresh || route_pools.len() != path.hops.len() {
                            stale_routes_rejected += 1;
                            continue;
                        }
                        let route_corpus_pools = route_pools.clone();
                        let mut route_corpus_states = HashMap::with_capacity(path.hops.len());
                        for hop in &path.hops {
                            if let Some(pool_state) = canonical_pool_snapshot.get(&hop.pool) {
                                route_corpus_states.insert(hop.pool, pool_state.clone());
                            }
                        }

                        // A path returned by DFS must reproduce its positive
                        // probe profit against the state snapshot used for sizing.
                        // Record mismatches explicitly: without this check a
                        // finder/executor state divergence looks like "no arb".
                        let probed_profit = U256::from(path.profit as u128);
                        let verified_probe_profit =
                            self.route_profit_at_size(path, &route_pools, path.input_amount);
                        if verified_probe_profit != Some(probed_profit) {
                            probe_quote_mismatches += 1;
                        }

                        // The conservative gas floor scores all candidates;
                        // the executor-shaped gas estimate below models its
                        // margin tier and dynamic priority bid.
                        let modeled_gas_units = path.total_gas.max(MULTIHOP_EXECUTOR_GAS_FLOOR);
                        let modeled_gas_cost_wei = U256::from(modeled_gas_units)
                            .saturating_mul(U256::from(gas_price_wei));
                        // execute_with_flash_loan's fallback estimate is
                        // 200k + 80k per encoded target, with a bounded gas
                        // limit buffer. Node preflight can replace this later.
                        let executor_bid_gas_used = 200_000u64
                            .saturating_add((path.hops.len() as u64).saturating_mul(80_000))
                            .min(4_000_000);
                        let executor_bid_gas_limit = ((executor_bid_gas_used as f64)
                            * Self::env_f64("GAS_LIMIT_BUFFER_MULT", 1.03, 1.00, 1.50))
                            .ceil() as u64;
                        let executor_bid_gas_cost_wei = U256::from(executor_bid_gas_used)
                            .saturating_mul(U256::from(gas_price_wei));
                        // Reserve one optional row for the analytical two-V2
                        // seed. Non-V2 and duplicate-seed routes release the
                        // unused slot immediately after optimization.
                        let reserved_corpus_rows =
                            self.reserve_route_corpus_rows(route_corpus_max_rows, 3);
                        let mut optimization = self.optimize_route_sizes(
                            path,
                            &route_pools,
                            *token,
                            *configured_amount,
                            path.input_amount,
                            verified_probe_profit,
                            flash_fee_snapshot.fee_percentage,
                            modeled_gas_cost_wei,
                            executor_bid_gas_cost_wei,
                            executor_bid_gas_used,
                            executor_bid_gas_limit,
                            U256::from(priority_fee_wei),
                            minimum_keep_wei,
                            eth_price,
                            reserved_corpus_rows,
                        );
                        let unused_corpus_rows = reserved_corpus_rows
                            .saturating_sub(optimization.corpus_samples.len());
                        if unused_corpus_rows > 0 {
                            self.route_corpus_rows_emitted
                                .fetch_sub(unused_corpus_rows, AtomOrd::Relaxed);
                        }
                        let retry_sample = if optimization.candidates.is_empty()
                            && !same_head_retry_used
                            && Self::env_bool("ENABLE_V3_EXACT", true)
                        {
                            optimization
                                .retry_sample
                                .as_ref()
                                .filter(|sample| {
                                    Self::sample_has_retryable_empty_v3_failure(
                                        path,
                                        &route_pools,
                                        sample,
                                    )
                                    .is_some()
                                })
                                .cloned()
                                .or_else(|| {
                                    optimization
                                        .corpus_samples
                                        .iter()
                                        .find(|sample| {
                                            Self::sample_has_retryable_empty_v3_failure(
                                                path,
                                                &route_pools,
                                                sample,
                                            )
                                            .is_some()
                                        })
                                        .cloned()
                                })
                        } else {
                            None
                        };
                        if let Some(retry_sample) = retry_sample {
                            same_head_retry_used = true;
                            let failure_hop = Self::sample_has_retryable_empty_v3_failure(
                                path,
                                &route_pools,
                                &retry_sample,
                            )
                            .expect("retry sample eligibility was checked");
                            let failed_pool = path.hops[failure_hop].pool;
                            if self.same_head_v3_retry_budget.claim((snapshot_block, snapshot_hash)) {
                                let retry_started = Instant::now();
                                let retry_timeout_ms = Self::env_u64(
                                    "MULTIHOP_SAME_HEAD_RETRY_TIMEOUT_MS",
                                    1_500,
                                    100,
                                    3_000,
                                );
                                let (retry_result, retry_timed_out) = match tokio::time::timeout(
                                    Duration::from_millis(retry_timeout_ms),
                                    self.refresh_and_requote_same_head(
                                        path,
                                        &route_pools,
                                        &canonical_pool_snapshot,
                                        &retry_sample,
                                        (snapshot_block, snapshot_hash),
                                    ),
                                )
                                .await
                                {
                                    Ok(result) => (result, false),
                                    Err(_) => (None, true),
                                };
                                if let Some(retry_result) = retry_result {
                                    let exact_output = retry_result
                                        .exact_trace
                                        .final_output
                                        .expect("successful exact re-quote has an output");
                                    let original_corpus_samples =
                                        std::mem::take(&mut optimization.corpus_samples);
                                    let mut retry_optimization = self.optimize_route_sizes(
                                        path,
                                        &retry_result.route_pools,
                                        *token,
                                        *configured_amount,
                                        path.input_amount,
                                        None,
                                        flash_fee_snapshot.fee_percentage,
                                        modeled_gas_cost_wei,
                                        executor_bid_gas_cost_wei,
                                        executor_bid_gas_used,
                                        executor_bid_gas_limit,
                                        U256::from(priority_fee_wei),
                                        minimum_keep_wei,
                                        eth_price,
                                        0,
                                    );
                                    retry_optimization.corpus_samples = original_corpus_samples;
                                    if let Some(sample) = retry_optimization
                                        .corpus_samples
                                        .iter_mut()
                                        .find(|sample| sample.input == retry_sample.input)
                                    {
                                        // Keep the original failure hop and its later-hop labels;
                                        // the separate retry log carries the successful quote.
                                        sample.candidate_status =
                                            Some("initial_quote_failed_same_head_retry_succeeded");
                                    }
                                    route_pools = retry_result.route_pools;
                                    for hop in &path.hops {
                                        if let Some(pool_state) =
                                            retry_result.route_states.get(&hop.pool)
                                        {
                                            canonical_pool_snapshot
                                                .insert(hop.pool, pool_state.clone());
                                        }
                                    }
                                    let retry_candidates = retry_optimization.candidates.len();
                                    optimization = retry_optimization;
                                    let exact_hops = retry_result
                                        .exact_trace
                                        .hops
                                        .iter()
                                        .enumerate()
                                        .map(|(index, hop)| {
                                            format!("{index}:{}>{}", hop.amount_in, hop.amount_out)
                                        })
                                        .collect::<Vec<_>>()
                                        .join(",");
                                    info!(
                                        "[MULTIHOP-V3-SAME-HEAD-RETRY] status=exact_input_succeeded block={} block_hash={:#x} route_id={} pool={:#x} failure_hop_index={} input_raw={} output_raw={} exact_hops=[{}] retry_candidates={} elapsed_ms={}",
                                        snapshot_block,
                                        snapshot_hash,
                                        Self::route_corpus_route_id(*token, path),
                                        failed_pool,
                                        failure_hop,
                                        retry_sample.input,
                                        exact_output,
                                        exact_hops,
                                        retry_candidates,
                                        retry_started.elapsed().as_millis(),
                                    );
                                } else if retry_timed_out {
                                    info!(
                                        "[MULTIHOP-V3-SAME-HEAD-RETRY] status=timed_out block={} block_hash={:#x} pool={:#x} input_raw={} reason=retry_deadline deadline_ms={} elapsed_ms={}",
                                        snapshot_block,
                                        snapshot_hash,
                                        failed_pool,
                                        retry_sample.input,
                                        retry_timeout_ms,
                                        retry_started.elapsed().as_millis(),
                                    );
                                } else {
                                    info!(
                                        "[MULTIHOP-V3-SAME-HEAD-RETRY] status=aborted block={} block_hash={:#x} pool={:#x} input_raw={} reason=canonical_version_or_exact_quote_guard elapsed_ms={}",
                                        snapshot_block,
                                        snapshot_hash,
                                        failed_pool,
                                        retry_sample.input,
                                        retry_started.elapsed().as_millis(),
                                    );
                                }
                            } else {
                                info!(
                                    "[MULTIHOP-V3-SAME-HEAD-RETRY] status=skipped block={} block_hash={:#x} pool={:#x} input_raw={} reason=head_budget_already_used",
                                    snapshot_block,
                                    snapshot_hash,
                                    failed_pool,
                                    retry_sample.input,
                                );
                            }
                        }
                        if optimization.candidates.is_empty() {
                            size_search_rejected += 1;
                        }
                        if !optimization.candidates.is_empty() {
                            optimized_routes += 1;
                        }
                        size_peak_candidates_evaluated += optimization.candidates.len();
                        let mut path_sweep_rows = Vec::with_capacity(optimization.candidates.len());
                        let mut path_sweep_best_net = f64::NEG_INFINITY;
                        for (optimal_input, optimized_profit) in optimization.candidates {
                        let corpus_sample_index = optimization
                            .corpus_samples
                            .iter()
                            .position(|sample| sample.input == optimal_input);
                        if let Some(sample) = corpus_sample_index
                            .and_then(|index| optimization.corpus_samples.get_mut(index))
                        {
                            sample.candidate_status = Some("selected_by_size_optimizer");
                        }
                        if optimized_profit == U256::ZERO {
                            if let Some(sample) = corpus_sample_index
                                .and_then(|index| optimization.corpus_samples.get_mut(index))
                            {
                                sample.candidate_status = Some("rejected_zero_gross_profit");
                            }
                            continue;
                        }
                        let Ok(profit_raw_u128) = u128::try_from(optimized_profit) else {
                            if let Some(sample) = corpus_sample_index
                                .and_then(|index| optimization.corpus_samples.get_mut(index))
                            {
                                sample.candidate_status = Some("rejected_profit_conversion_overflow");
                            }
                            continue;
                        };
                        let profit_raw = profit_raw_u128 as f64;
                        let profit_usd = if *token == WETH {
                            profit_raw / 1e18 * eth_price
                        } else {
                            profit_raw / 1e6 // USDC/USDT
                        };

                        // The route finder only sums per-swap gas. Include the
                        // executor/flash-callback fallback floor and next-block
                        // base-fee plus tip so the $5 screen does not pass on
                        // DEX-only gas estimates.
                        let gas_cost_eth = modeled_gas_units as f64 * gas_price_wei as f64 / 1e18;
                        let gas_cost_usd = gas_cost_eth * eth_price;
                        let flash_fee_raw = BalancerFlashFeeCache::fee_amount(
                            optimal_input,
                            flash_fee_snapshot.fee_percentage,
                        );
                        let flash_fee_cost_usd = if *token == WETH {
                            flash_fee_raw.to::<u128>() as f64 / 1e18 * eth_price
                        } else {
                            flash_fee_raw.to::<u128>() as f64 / 1e6
                        };
                        let profit_after_fee_usd = profit_usd - flash_fee_cost_usd;
                        let profit_after_fee_eth_wei = if *token == WETH {
                            optimized_profit.saturating_sub(flash_fee_raw)
                        } else {
                            Self::usd_to_eth_wei(profit_after_fee_usd.max(0.0), eth_price, false)
                                .unwrap_or(U256::ZERO)
                        };
                        let contract_bribe_pct = Self::modeled_contract_bribe_pct(
                            *token,
                            profit_after_fee_eth_wei,
                            executor_bid_gas_cost_wei,
                        );
                        let contract_bribe_cost_usd =
                            profit_after_fee_usd.max(0.0) * contract_bribe_pct as f64 / 100.0;
                        let (priority_bid_pct, priority_bid_cost_wei) = if contract_bribe_pct == 0 {
                            Self::modeled_external_priority_bid(
                                profit_after_fee_eth_wei,
                                executor_bid_gas_cost_wei,
                                executor_bid_gas_used,
                                executor_bid_gas_limit,
                                U256::from(priority_fee_wei),
                                minimum_keep_wei,
                            )
                        } else {
                            (0, U256::ZERO)
                        };
                        let priority_bid_cost_usd =
                            priority_bid_cost_wei.to::<u128>() as f64 / 1e18 * eth_price;
                        let net_profit_usd = profit_after_fee_usd
                            - gas_cost_usd
                            - contract_bribe_cost_usd
                            - priority_bid_cost_usd;
                        path_sweep_best_net = path_sweep_best_net.max(net_profit_usd);
                        path_sweep_rows.push(format!(
                            "input_raw={} gross_usd={:.9} flash_fee_usd={:.9} gas_usd={:.9} contract_bribe_pct={} contract_bribe_usd={:.9} priority_bid_pct={} priority_bid_cost_usd={:.9} modeled_net_usd={:.9}",
                            optimal_input,
                            profit_usd,
                            flash_fee_cost_usd,
                            gas_cost_usd,
                            contract_bribe_pct,
                            contract_bribe_cost_usd,
                            priority_bid_pct,
                            priority_bid_cost_usd,
                            net_profit_usd,
                        ));
                        if best_sized_net_usd
                            .map(|best| net_profit_usd > best)
                            .unwrap_or(true)
                        {
                            best_sized_gross_profit_usd = Some(profit_usd);
                            best_modeled_flash_fee_cost_usd = Some(flash_fee_cost_usd);
                            best_modeled_contract_bribe_cost_usd = Some(contract_bribe_cost_usd);
                            best_modeled_priority_bid_cost_usd = Some(priority_bid_cost_usd);
                            best_modeled_gas_cost_usd = Some(gas_cost_usd);
                            best_sized_net_usd = Some(net_profit_usd);
                        }

                        if net_profit_usd < minimum_net_profit_usd {
                            minimum_net_floor_rejected += 1;
                            if let Some(sample) = corpus_sample_index
                                .and_then(|index| optimization.corpus_samples.get_mut(index))
                            {
                                sample.candidate_status = Some("rejected_minimum_net_profit_floor");
                                sample.plan_status = Some("not_attempted_below_net_floor");
                                sample.plan_reason = Some("minimum_net_profit_floor");
                            }
                            if net_profit_usd > 0.0 {
                                positive_net_below_floor_rejected += 1;
                                let route = path
                                    .hops
                                    .iter()
                                    .zip(route_pools.iter())
                                    .map(|(hop, pool)| {
                                        format!(
                                            "{:?}:{:#x}:{:#x}->{:#x}@{}",
                                            hop.dex,
                                            hop.pool,
                                            hop.token_in,
                                            hop.token_out,
                                            pool.last_updated_block,
                                        )
                                    })
                                    .collect::<Vec<_>>()
                                    .join("|");
                                let positive = PlanRejectObservation {
                                    block: current_block,
                                    anchor: *token,
                                    input: optimal_input,
                                    gross_profit_usd: profit_usd,
                                    flash_fee_cost_usd,
                                    gas_cost_usd,
                                    contract_bribe_cost_usd,
                                    priority_bid_pct,
                                    priority_bid_cost_usd,
                                    net_profit_usd,
                                    reason: "positive_below_min_net_floor",
                                    route,
                                    quote: None,
                                };
                                if best_positive_below_floor
                                    .as_ref()
                                    .map(|best| positive.net_profit_usd > best.net_profit_usd)
                                    .unwrap_or(true)
                                {
                                    best_positive_below_floor = Some(positive);
                                }
                            }
                            continue;
                        }
                        if net_profit_usd > 2000.0 {
                            if let Some(sample) = corpus_sample_index
                                .and_then(|index| optimization.corpus_samples.get_mut(index))
                            {
                                sample.candidate_status = Some("rejected_stale_reserve_filter");
                                sample.plan_status = Some("not_attempted_stale_reserve_filter");
                            }
                            continue;
                        } // Stale reserve filter

                        if net_profit_usd > best_profit_usd {
                            let gross_profit_eth_wei = if *token == WETH {
                                optimized_profit
                            } else if let Some(amount) =
                                Self::usd_to_eth_wei(profit_usd, eth_price, false)
                            {
                                amount
                            } else {
                                continue;
                            };
                            let flash_fee_eth_wei = if *token == WETH {
                                flash_fee_raw
                            } else if let Some(amount) =
                                Self::usd_to_eth_wei(flash_fee_cost_usd, eth_price, true)
                            {
                                amount
                            } else {
                                continue;
                            };

                            let mut sized_path = path.clone();
                            sized_path.input_amount = optimal_input;
                            sized_path.output_amount = optimal_input.saturating_add(optimized_profit);
                            sized_path.profit = i128::try_from(optimized_profit).unwrap_or(i128::MAX);
                            sized_path.uses_flash_loan = true;
                            if optimal_input >= *configured_amount * U256::from(size_max_multiplier) {
                                size_bound_hits += 1;
                                info!(
                                    "[MULTIHOP-SIZE-BOUND] block={} route_hops={} best_size={} upper_bound={}",
                                    current_block,
                                    path.hops.len(),
                                    optimal_input,
                                    *configured_amount * U256::from(size_max_multiplier),
                                );
                            }

                            // Build execution plan from path hops
                            let mut quote_diagnostics = None;
                            let exec_plan = match self
                                .build_execution_plan_from_path(
                                    &sized_path,
                                    &route_pools,
                                    *token,
                                    gross_profit_eth_wei,
                                    flash_fee_eth_wei,
                                    &mut quote_diagnostics,
                                )
                            {
                                Ok(plan) => plan,
                                Err(reason) => {
                                    plan_build_rejected += 1;
                                    *plan_reject_reasons.entry(reason).or_default() += 1;
                                    if let Some(sample) = corpus_sample_index
                                        .and_then(|index| optimization.corpus_samples.get_mut(index))
                                    {
                                        sample.plan_status = Some("rejected");
                                        sample.plan_reason = Some(reason);
                                        sample.candidate_status = Some("rejected_plan_build");
                                    }
                                    let route = path
                                        .hops
                                        .iter()
                                        .zip(route_pools.iter())
                                        .map(|(hop, pool)| {
                                            format!(
                                                "{:?}:{:#x}:{:#x}->{:#x}@{}",
                                                hop.dex,
                                                hop.pool,
                                                hop.token_in,
                                                hop.token_out,
                                                pool.last_updated_block,
                                            )
                                        })
                                        .collect::<Vec<_>>()
                                        .join("|");
                                    let rejected = PlanRejectObservation {
                                        block: current_block,
                                        anchor: *token,
                                        input: optimal_input,
                                        gross_profit_usd: profit_usd,
                                        flash_fee_cost_usd,
                                        gas_cost_usd,
                                        contract_bribe_cost_usd,
                                        priority_bid_pct,
                                        priority_bid_cost_usd,
                                        net_profit_usd,
                                        reason,
                                        route,
                                        quote: quote_diagnostics,
                                    };
                                    if best_plan_reject
                                        .as_ref()
                                        .map(|best| rejected.net_profit_usd > best.net_profit_usd)
                                        .unwrap_or(true)
                                    {
                                        best_plan_reject = Some(rejected);
                                    }
                                    continue;
                                }
                            };
                            if let Some(sample) = corpus_sample_index
                                .and_then(|index| optimization.corpus_samples.get_mut(index))
                            {
                                sample.plan_status = Some("built");
                                sample.expected_profit_eth_wei = Some(exec_plan.expected_profit);
                                sample.inner_calls = Some(
                                    exec_plan.targets.iter()
                                        .zip(exec_plan.values.iter())
                                        .zip(exec_plan.payloads.iter())
                                        .map(|((target, value), payload)| serde_json::json!({
                                            "target": format!("{target:#x}"),
                                            "value_raw": value.to_string(),
                                            "payload": format!("0x{}", hex::encode(payload.as_ref())),
                                        }))
                                        .collect(),
                                );
                            }

                            let protected_profit_eth = exec_plan
                                .expected_profit
                                .try_into()
                                .unwrap_or(u128::MAX) as f64
                                / 1e18;
                            let protected_profit_usd = protected_profit_eth * eth_price;
                            let protected_bid_gas_used = 200_000u64
                                .saturating_add((exec_plan.targets.len() as u64).saturating_mul(80_000))
                                .min(4_000_000);
                            let protected_bid_gas_limit = ((protected_bid_gas_used as f64)
                                * Self::env_f64("GAS_LIMIT_BUFFER_MULT", 1.03, 1.00, 1.50))
                                .ceil() as u64;
                            let protected_bid_gas_cost_wei = U256::from(protected_bid_gas_used)
                                .saturating_mul(U256::from(gas_price_wei));
                            let protected_bribe_pct = Self::modeled_contract_bribe_pct(
                                *token,
                                exec_plan.expected_profit,
                                protected_bid_gas_cost_wei,
                            );
                            let protected_contract_bribe_usd = protected_profit_usd
                                * protected_bribe_pct as f64
                                / 100.0;
                            let (protected_priority_bid_pct, protected_priority_bid_cost_wei) =
                                if protected_bribe_pct == 0 {
                                    Self::modeled_external_priority_bid(
                                        exec_plan.expected_profit,
                                        protected_bid_gas_cost_wei,
                                        protected_bid_gas_used,
                                        protected_bid_gas_limit,
                                        U256::from(priority_fee_wei),
                                        minimum_keep_wei,
                                    )
                                } else {
                                    (0, U256::ZERO)
                                };
                            let protected_priority_bid_cost_usd =
                                protected_priority_bid_cost_wei.to::<u128>() as f64 / 1e18 * eth_price;
                            let protected_net_profit_usd = protected_profit_usd
                                - gas_cost_usd
                                - protected_contract_bribe_usd
                                - protected_priority_bid_cost_usd;
                            if protected_net_profit_usd < minimum_net_profit_usd {
                                protected_floor_rejected += 1;
                                if let Some(sample) = corpus_sample_index
                                    .and_then(|index| optimization.corpus_samples.get_mut(index))
                                {
                                    sample.candidate_status = Some("rejected_protected_net_profit_floor");
                                    sample.plan_status = Some("built_but_rejected_protected_net_floor");
                                    sample.plan_reason = Some("minimum_net_profit_floor_after_protected_requote");
                                }
                                continue;
                            }
                            if protected_net_profit_usd <= best_profit_usd {
                                if let Some(sample) = corpus_sample_index
                                    .and_then(|index| optimization.corpus_samples.get_mut(index))
                                {
                                    sample.candidate_status = Some("rejected_below_best_candidate");
                                    sample.plan_status = Some("built_but_not_best_candidate");
                                }
                                continue;
                            }
                            // Stale fee snapshots may be used to measure route
                            // coverage, but never to emit an execution candidate.
                            if flash_fee_snapshot.block_number != snapshot_block
                                || flash_fee_snapshot.block_hash != snapshot_hash
                            {
                                fee_block_rejected += 1;
                                if let Some(sample) = corpus_sample_index
                                    .and_then(|index| optimization.corpus_samples.get_mut(index))
                                {
                                    sample.candidate_status = Some("rejected_flash_fee_snapshot_mismatch");
                                    sample.plan_status = Some("built_but_fee_snapshot_mismatch");
                                    sample.plan_reason = Some("flash_fee_snapshot_not_pinned_to_route_head");
                                }
                                continue;
                            }

                            let route_versions: Vec<_> = path.hops.iter().map(|hop| {
                                canonical_pool_snapshot.get(&hop.pool)
                            }).collect();
                            let route_failure = path.hops.iter().zip(route_versions.iter())
                                .find_map(|(hop, entry)| match entry {
                                    None => Some((hop.pool, "missing_pool_state")),
                                    Some(pool_state) => match pool_state.version {
                                        None => Some((hop.pool, "missing_version_cursor")),
                                        Some(version) if version.block_hash.is_none() => {
                                            Some((hop.pool, "version_hash_missing"))
                                        }
                                        Some(_) if !pool_state.version_is_canonical => {
                                            Some((hop.pool, "version_hash_not_in_canonical_ancestry"))
                                        }
                                        _ => None,
                                    },
                                });
                            if let Some((failed_pool, reason)) = route_failure {
                                route_state_rejected += 1;
                                route_state_unprovable_rejected += 1;
                                if reason == "missing_pool_state" || reason == "missing_version_cursor" {
                                    route_state_missing_rejected += 1;
                                }
                                if let Some(sample) = corpus_sample_index
                                    .and_then(|index| optimization.corpus_samples.get_mut(index))
                                {
                                    sample.candidate_status = Some("rejected_route_state_provenance");
                                    sample.plan_status = Some("built_but_route_state_unproven");
                                    sample.plan_reason = Some(reason);
                                }
                                info!(
                                    "[MULTIHOP-CANDIDATE-REJECT] block={} head_hash={:#x} reason={} failed_pool={:#x} route_hops={} canonical_versions={}",
                                    snapshot_block,
                                    snapshot_hash,
                                    reason,
                                    failed_pool,
                                    path.hops.len(),
                                    route_versions.iter().filter(|entry| entry.is_some_and(|pool_state| pool_state.version.is_some() && pool_state.version_is_canonical)).count(),
                                );
                                continue;
                            }

                            best_profit_usd = protected_net_profit_usd;
                            let hop_desc: Vec<String> = path.hops.iter()
                                .map(|h| format!("{:.8}[{:?}]", h.pool, h.dex))
                                .collect();
                            let token_desc = std::iter::once(path.start_token)
                                .chain(path.hops.iter().map(|hop| hop.token_out))
                                .map(|token| format!("{:#x}", token))
                                .collect::<Vec<_>>()
                                .join(" -> ");
                            let end_of_block_hops = route_versions.iter().filter(|entry| {
                                entry.is_some_and(|pool_state| pool_state.cursor_is_end_of_block)
                            }).count();
                            info!("MULTIHOP CANDIDATE {}-hop: input={} optimized_gross=${:.2} flash_fee=${:.6} contract_bribe_pct={} priority_bid_pct={} priority_bid_cost=${:.6} protected_net_estimate=${:.2} gas={} canonical_head={:#x} end_of_block_state_hops={}/{} pools: {} tokens: {}",
                                path.hops.len(), optimal_input, profit_usd, flash_fee_cost_usd, protected_bribe_pct, protected_priority_bid_pct, protected_priority_bid_cost_usd, protected_net_profit_usd, modeled_gas_units, snapshot_hash, end_of_block_hops, route_versions.len(),
                                hop_desc.join(" -> "), token_desc);
                            
                            best_opp = Some(Opportunity {
                                strategy: crate::types::StrategyType::CyclicArbitrage,
                                expected_profit: exec_plan.expected_profit,
                                gas_cost: U256::from(modeled_gas_units),
                                gas_cost_unit: GasCostUnit::GasUnits,
                                transactions: vec![],
                                target_block: snapshot_block.saturating_add(1),
                                execution_plan: Some(exec_plan),
                                mev_success_probability: None,
                                jit_bundle_data: None,
            sandwich_bundle_data: None,
                            });
                            if let Some(sample) = corpus_sample_index
                                .and_then(|index| optimization.corpus_samples.get_mut(index))
                            {
                                sample.candidate_status = Some("candidate_returned_by_strategy");
                                sample.plan_status = Some("built_candidate_returned");
                            }
                        }
                        }
                        let route_id = Self::route_corpus_route_id(*token, path);
                        for sample in &optimization.corpus_samples {
                            let row = self.route_corpus_record(
                                sample,
                                path,
                                &route_corpus_pools,
                                &route_corpus_states,
                                *configured_amount,
                                corpus_scan_id,
                                route_id,
                                snapshot_block,
                                snapshot_hash,
                                flash_fee_snapshot.fee_percentage,
                                flash_fee_snapshot.block_number,
                                flash_fee_snapshot.block_hash,
                                eth_price,
                                gas_price_wei,
                                modeled_gas_units,
                                executor_bid_gas_cost_wei,
                                executor_bid_gas_used,
                                executor_bid_gas_limit,
                                U256::from(priority_fee_wei),
                                minimum_keep_wei,
                                minimum_net_profit_usd,
                            );
                            info!(
                                target: "multi_hop_route_corpus",
                                "MULTIHOP-ROUTE-CORPUS {}",
                                row,
                            );
                        }
                        if !path_sweep_rows.is_empty() {
                            let route = path
                                .hops
                                .iter()
                                .zip(route_pools.iter())
                                .map(|(hop, pool)| {
                                    format!("{:#x}@{}", hop.pool, pool.last_updated_block)
                                })
                                .collect::<Vec<_>>()
                                .join("->");
                            size_sweep_observations.push((
                                path_sweep_best_net,
                                format!(
                                    "anchor={:#x} route=[{}] fee_percentage_raw={} fee_source_block={} candidates=[{}]",
                                    token,
                                    route,
                                    flash_fee_snapshot.fee_percentage,
                                    flash_fee_snapshot.block_number,
                                    path_sweep_rows.join("; "),
                                ),
                            ));
                        }
                    }
                }

                let sizing_ms = sizing_started.elapsed().as_millis();
                if stale_routes_rejected > 0 {
                    info!(
                        "[MULTIHOP-FRESHNESS] block={} stale_routes_rejected={}",
                        current_block, stale_routes_rejected
                    );
                }

                info!(
                    "[MULTIHOP-SIZING] block={} head_hash={:#x} probe_routes={} unique_routes={} shortlist_positive={} nonpositive_probe_routes={} probe_quote_mismatches={} size_search_rejected={} optimized_routes={} size_peak_candidates_evaluated={} minimum_net_floor_rejected={} positive_net_below_floor_rejected={} plan_build_rejected={} plan_reject_reasons={:?} protected_floor_rejected={} fee_block_rejected={} route_state_rejected={} route_state_unprovable_rejected={} route_state_missing_rejected={} fee_percentage_raw={} fee_source_block={} fee_source_hash={:#x} best_sized_gross_profit_usd={:?} best_modeled_flash_fee_cost_usd={:?} best_modeled_gas_cost_usd={:?} best_modeled_contract_bribe_cost_usd={:?} best_modeled_priority_bid_cost_usd={:?} best_sized_net_usd={:?} size_bound_hits={} candidate_paths_per_anchor={} sizing_ms={}",
                    current_block,
                    snapshot_hash,
                    probe_routes,
                    paths_by_token.iter().map(Vec::len).sum::<usize>(),
                    shortlist_positive_routes,
                    nonpositive_probe_routes,
                    probe_quote_mismatches,
                    size_search_rejected,
                    optimized_routes,
                    size_peak_candidates_evaluated,
                    minimum_net_floor_rejected,
                    positive_net_below_floor_rejected,
                    plan_build_rejected,
                    plan_reject_reasons,
                    protected_floor_rejected,
                    fee_block_rejected,
                    route_state_rejected,
                    route_state_unprovable_rejected,
                    route_state_missing_rejected,
                    flash_fee_snapshot.fee_percentage,
                    flash_fee_snapshot.block_number,
                    flash_fee_snapshot.block_hash,
                    best_sized_gross_profit_usd,
                    best_modeled_flash_fee_cost_usd,
                    best_modeled_gas_cost_usd,
                    best_modeled_contract_bribe_cost_usd,
                    best_modeled_priority_bid_cost_usd,
                    best_sized_net_usd,
                    size_bound_hits,
                    optimize_paths_per_token,
                    sizing_ms,
                );
                size_sweep_observations
                    .sort_by(|left, right| right.0.total_cmp(&left.0));
                for (_, observation) in size_sweep_observations.into_iter().take(3) {
                    info!(
                        "[MULTIHOP-SIZE-SWEEP] block={} {}",
                        current_block, observation
                    );
                }
                if let Some(positive) = best_positive_below_floor {
                    info!(
                        "[MULTIHOP-SUBFLOOR-POSITIVE-TOP] block={} anchor={:#x} input_raw={} gross_profit_usd={:.9} modeled_flash_fee_usd={:.9} modeled_gas_cost_usd={:.9} modeled_contract_bribe_usd={:.9} modeled_priority_bid_pct={} modeled_priority_bid_cost_usd={:.9} net_after_modeled_costs_usd={:.9} reason={} route=[{}]",
                        positive.block,
                        positive.anchor,
                        positive.input,
                        positive.gross_profit_usd,
                        positive.flash_fee_cost_usd,
                        positive.gas_cost_usd,
                        positive.contract_bribe_cost_usd,
                        positive.priority_bid_pct,
                        positive.priority_bid_cost_usd,
                        positive.net_profit_usd,
                        positive.reason,
                        positive.route,
                    );
                }
                if let Some(rejected) = best_plan_reject {
                    info!(
                        "[MULTIHOP-PLAN-REJECT-TOP] block={} anchor={:#x} input_raw={} gross_profit_usd={:.9} modeled_flash_fee_usd={:.9} modeled_gas_cost_usd={:.9} modeled_contract_bribe_usd={:.9} modeled_priority_bid_pct={} modeled_priority_bid_cost_usd={:.9} pre_protection_net_usd={:.9} reason={} route=[{}] quote={:?}",
                        rejected.block,
                        rejected.anchor,
                        rejected.input,
                        rejected.gross_profit_usd,
                        rejected.flash_fee_cost_usd,
                        rejected.gas_cost_usd,
                        rejected.contract_bribe_cost_usd,
                        rejected.priority_bid_pct,
                        rejected.priority_bid_cost_usd,
                        rejected.net_profit_usd,
                        rejected.reason,
                        rejected.route,
                        rejected.quote,
                    );
                }

                let latest_block =
                    self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed);
                let latest_head = self.state.canonical_head();
                if latest_block != snapshot_block || latest_head.is_none_or(|head| {
                    head.number != snapshot_block || head.hash != snapshot_hash
                }) {
                    info!(
                        "[MULTIHOP-SNAPSHOT-DISCARD] snapshot_block={} snapshot_hash={:#x} latest_block={} latest_hash={:?} candidate_present={}",
                        snapshot_block,
                        snapshot_hash,
                        latest_block,
                        latest_head.map(|head| head.hash),
                        best_opp.is_some(),
                    );
                    return Ok(None);
                }
                Ok(best_opp)
            }
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> { Ok(None) }
    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> { Ok(None) }
    fn min_profit(&self) -> f64 {
        crate::pricing::profit::effective_min_net_profit_usd(self.min_profit_usd)
    }
    fn priority(&self) -> u8 { 6 }
    async fn estimate_gas_cost(&self, _opportunity: &Opportunity) -> Result<u64> {
        Ok(MULTIHOP_EXECUTOR_GAS_FLOOR)
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::pool::{UniswapV2Pool, UniswapV3Pool};

    #[test]
    fn failed_v3_quote_requests_exact_tick_refresh_for_next_head() {
        let state = Arc::new(State::new());
        state.latest_block.store(42, AtomOrd::Relaxed);
        let strategy = MultiHopStrategy::new(
            state.clone(),
            Arc::new(UsdOracle::new()),
            5.0,
        );
        let token0 = Address::repeat_byte(1);
        let token1 = Address::repeat_byte(2);
        let pool = Pool {
            address: Address::repeat_byte(77),
            token0,
            token1,
            variant: PoolVariant::UniswapV3(UniswapV3Pool {
                sqrt_price_x96: U256::from(4_910_003_877_240_148_784_499_419u128),
                liquidity: 6_386_742_147_734_543,
                tick: -193_786,
                fee: 500,
                factory: None,
                real_reserve0: None,
                real_reserve1: None,
                ticks: Vec::new(),
            }),
            last_updated_block: 42,
        };
        let mut hop = test_hop(77, token1, token0);
        hop.dex = DexType::UniswapV3;
        let path = test_path(token1, vec![hop]);

        assert!(strategy
            .route_profit_at_size(
                &path,
                std::slice::from_ref(&pool),
                U256::from(177_995_967u64),
            )
            .is_none());
        assert_eq!(state.v3_tick_refresh_demand_ids(43), vec![pool.get_id()]);
        assert_eq!(
            state.v3_tick_refresh_directions(pool.get_id(), 43),
            (false, true, false, false),
        );
    }

    #[test]
    fn failed_v3_quote_with_partial_window_requests_deeper_directional_refresh() {
        let state = Arc::new(State::new());
        state.latest_block.store(42, AtomOrd::Relaxed);
        let strategy = MultiHopStrategy::new(
            state.clone(),
            Arc::new(UsdOracle::new()),
            5.0,
        );
        let token0 = Address::repeat_byte(1);
        let token1 = Address::repeat_byte(2);
        let pool = Pool {
            address: Address::repeat_byte(78),
            token0,
            token1,
            variant: PoolVariant::UniswapV3(UniswapV3Pool {
                sqrt_price_x96: U256::from(4_910_003_877_240_148_784_499_419u128),
                liquidity: 6_386_742_147_734_543,
                tick: -193_786,
                fee: 500,
                factory: None,
                real_reserve0: None,
                real_reserve1: None,
                // The only tick is behind a one-for-zero swap. It proves this
                // snapshot is partial but cannot complete the exact tick walk.
                ticks: vec![(-193_800, 0)],
            }),
            last_updated_block: 42,
        };
        let mut hop = test_hop(78, token1, token0);
        hop.dex = DexType::UniswapV3;
        let path = test_path(token1, vec![hop]);

        assert!(strategy
            .route_profit_at_size(
                &path,
                std::slice::from_ref(&pool),
                U256::from(177_995_967u64),
            )
            .is_none());
        assert_eq!(state.v3_tick_refresh_demand_ids(43), vec![pool.get_id()]);
        assert_eq!(
            state.v3_tick_refresh_directions(pool.get_id(), 43),
            (false, true, false, true),
        );
    }

    #[test]
    fn route_corpus_marks_failed_hop_and_skips_later_hops() {
        let statuses: Vec<_> = (0..5)
            .map(|hop_index| {
                MultiHopStrategy::route_quote_hop_status(
                    hop_index < 2,
                    hop_index,
                    Some(2),
                    Some("quote_failed"),
                )
            })
            .collect();

        assert_eq!(
            statuses,
            vec![
                "ok",
                "ok",
                "quote_failed",
                "not_attempted_after_prior_hop_failure",
                "not_attempted_after_prior_hop_failure",
            ]
        );
    }

    #[test]
    fn route_corpus_reservation_keeps_a_bounded_multi_parent_budget() {
        let strategy = MultiHopStrategy::new(
            Arc::new(State::new()),
            Arc::new(UsdOracle::new()),
            5.0,
        );

        assert_eq!(strategy.reserve_route_corpus_rows(MAX_ROUTE_CORPUS_ROWS, 3), 3);
        assert_eq!(
            strategy.reserve_route_corpus_rows(MAX_ROUTE_CORPUS_ROWS, MAX_ROUTE_CORPUS_ROWS),
            MAX_ROUTE_CORPUS_ROWS - 3,
        );
        assert_eq!(strategy.reserve_route_corpus_rows(MAX_ROUTE_CORPUS_ROWS, 1), 0);
        assert_eq!(strategy.reserve_route_corpus_rows(0, 1), 0);
    }

    #[test]
    fn same_head_v3_retry_budget_allows_one_claim_per_canonical_head() {
        let budget = V3SameHeadRetryBudget::default();
        let hash_a = B256::repeat_byte(1);
        let hash_b = B256::repeat_byte(2);

        assert!(budget.claim((42, hash_a)));
        assert!(!budget.claim((42, hash_a)));
        assert!(budget.claim((42, hash_b)));
        assert!(budget.claim((43, hash_a)));
    }

    #[test]
    fn same_head_retry_accepts_unchanged_ancestor_versions_and_pinned_target_refresh() {
        let token_a = Address::repeat_byte(1);
        let token_b = Address::repeat_byte(2);
        let token_c = Address::repeat_byte(3);
        let target_pool = Address::repeat_byte(70);
        let other_pool = Address::repeat_byte(71);
        let head = (42, B256::repeat_byte(42));
        let mut first_hop = test_hop(70, token_a, token_b);
        let mut second_hop = test_hop(71, token_b, token_c);
        first_hop.pool = target_pool;
        second_hop.pool = other_pool;
        let path = test_path(token_a, vec![first_hop, second_hop]);
        let state_for = |address: Address, block_number: u64, block_hash: B256| {
            crate::state::CanonicalPoolState {
                pool: Pool {
                    address,
                    token0: token_a,
                    token1: token_b,
                    variant: PoolVariant::UniswapV2(UniswapV2Pool {
                        reserve0: 1,
                        reserve1: 1,
                        fee: 30,
                    }),
                    last_updated_block: block_number,
                },
                version: Some(crate::state::PoolStateVersion {
                    block_number,
                    block_hash: Some(block_hash),
                    transaction_index: u64::MAX,
                    log_index: u64::MAX,
                }),
                version_is_canonical: true,
                cursor_is_end_of_block: true,
            }
        };
        let target_old_hash = B256::repeat_byte(40);
        let other_hash = B256::repeat_byte(41);
        let mut before = HashMap::new();
        before.insert(target_pool, state_for(target_pool, 40, target_old_hash));
        before.insert(other_pool, state_for(other_pool, 41, other_hash));
        let mut after = before.clone();
        after.insert(target_pool, state_for(target_pool, head.0, head.1));

        assert!(MultiHopStrategy::route_versions_match_retry_snapshot(
            &path,
            &before,
            &after,
            head,
            Some(target_pool),
        ));
        assert!(!MultiHopStrategy::route_versions_match_retry_snapshot(
            &path,
            &before,
            &after,
            head,
            None,
        ));

        let mut changed_other_pool = after.clone();
        changed_other_pool.insert(other_pool, state_for(other_pool, head.0, head.1));
        assert!(!MultiHopStrategy::route_versions_match_retry_snapshot(
            &path,
            &before,
            &changed_other_pool,
            head,
            Some(target_pool),
        ));

        let mut wrong_target_hash = after.clone();
        wrong_target_hash.insert(
            target_pool,
            state_for(target_pool, head.0, B256::repeat_byte(99)),
        );
        assert!(!MultiHopStrategy::route_versions_match_retry_snapshot(
            &path,
            &before,
            &wrong_target_hash,
            head,
            Some(target_pool),
        ));
    }

    #[test]
    fn v3_retry_sample_is_available_when_route_corpus_is_disabled() {
        let state = Arc::new(State::new());
        let strategy = MultiHopStrategy::new(state, Arc::new(UsdOracle::new()), 5.0);
        let token0 = Address::repeat_byte(1);
        let token1 = Address::repeat_byte(2);
        let input = U256::from(177_995_967u64);
        let pool = Pool {
            address: Address::repeat_byte(77),
            token0,
            token1,
            variant: PoolVariant::UniswapV3(UniswapV3Pool {
                sqrt_price_x96: U256::from(4_910_003_877_240_148_784_499_419u128),
                liquidity: 6_386_742_147_734_543,
                tick: -193_786,
                fee: 500,
                factory: Some(crate::state::pool::UNISWAP_V3_FACTORY),
                real_reserve0: None,
                real_reserve1: None,
                ticks: Vec::new(),
            }),
            last_updated_block: 42,
        };
        let mut hop = test_hop(77, token1, token0);
        hop.dex = DexType::UniswapV3;
        let mut path = test_path(token1, vec![hop]);
        path.input_amount = input;

        let optimization = strategy.optimize_route_sizes(
            &path,
            std::slice::from_ref(&pool),
            WETH,
            input,
            input,
            None,
            U256::ZERO,
            U256::MAX,
            U256::ZERO,
            0,
            0,
            U256::ZERO,
            U256::ZERO,
            3_000.0,
            0,
        );

        assert!(optimization.candidates.is_empty());
        assert!(optimization.corpus_samples.is_empty());
        let retry_sample = optimization
            .retry_sample
            .expect("failed V3 probe should be retained without corpus rows");
        assert_eq!(retry_sample.input, input);
        assert_eq!(retry_sample.quote_failure, Some("quote_failed"));
        assert_eq!(retry_sample.failure_hop_index, Some(0));
        assert_eq!(retry_sample.failure_hop_amount_in, Some(input));
        assert_eq!(
            MultiHopStrategy::sample_has_retryable_empty_v3_failure(
                &path,
                std::slice::from_ref(&pool),
                &retry_sample,
            ),
            Some(0),
        );
    }

    #[test]
    fn v3_sweep_failure_is_retained_when_probe_succeeds_and_corpus_is_disabled() {
        let state = Arc::new(State::new());
        let mut strategy = MultiHopStrategy::new(state, Arc::new(UsdOracle::new()), 5.0);
        strategy.finder.max_price_impact = 1_000.0;
        let token0 = Address::repeat_byte(1);
        let token1 = Address::repeat_byte(2);
        let probe_input = U256::from(1_000_000u64);
        let configured_amount = U256::from(177_995_967u64);
        let pool = Pool {
            address: Address::repeat_byte(77),
            token0,
            token1,
            variant: PoolVariant::UniswapV3(UniswapV3Pool {
                sqrt_price_x96: U256::from(4_910_003_877_240_148_784_499_419u128),
                liquidity: 6_386_742_147_734_543,
                tick: -193_786,
                fee: 500,
                factory: Some(crate::state::pool::UNISWAP_V3_FACTORY),
                real_reserve0: None,
                real_reserve1: None,
                ticks: Vec::new(),
            }),
            last_updated_block: 42,
        };
        let mut hop = test_hop(77, token1, token0);
        hop.dex = DexType::UniswapV3;
        let mut path = test_path(token1, vec![hop]);
        path.input_amount = probe_input;
        let probe_profit = strategy.route_profit_at_size(
            &path,
            std::slice::from_ref(&pool),
            probe_input,
        );
        assert!(probe_profit.is_some(), "the verified probe quote should succeed");

        let optimization = strategy.optimize_route_sizes(
            &path,
            std::slice::from_ref(&pool),
            WETH,
            configured_amount,
            probe_input,
            probe_profit,
            U256::ZERO,
            U256::MAX,
            U256::ZERO,
            0,
            0,
            U256::ZERO,
            U256::ZERO,
            3_000.0,
            0,
        );

        assert!(optimization.corpus_samples.is_empty());
        let retry_sample = optimization
            .retry_sample
            .expect("sweep V3 failure should be retained without corpus rows");
        assert_eq!(retry_sample.size_source, "sweep_failure_probe");
        assert_ne!(retry_sample.input, probe_input);
        assert_eq!(retry_sample.quote_failure, Some("quote_failed"));
        assert_eq!(retry_sample.failure_hop_index, Some(0));
        assert_eq!(
            MultiHopStrategy::sample_has_retryable_empty_v3_failure(
                &path,
                std::slice::from_ref(&pool),
                &retry_sample,
            ),
            Some(0),
        );
    }

    fn test_v2_pool(
        address: Address,
        token0: Address,
        token1: Address,
        reserve0: u128,
        reserve1: u128,
        fee: u32,
    ) -> PoolData {
        PoolData {
            address,
            token0,
            token1,
            reserve0: U256::from(reserve0),
            reserve1: U256::from(reserve1),
            fee_bps: fee,
            dex: DexType::UniswapV2,
            pool: Pool {
                address,
                token0,
                token1,
                variant: PoolVariant::UniswapV2(UniswapV2Pool {
                    reserve0,
                    reserve1,
                    fee,
                }),
                last_updated_block: 0,
            },
        }
    }

    fn test_hop(pool: u8, token_in: Address, token_out: Address) -> Hop {
        Hop {
            pool: Address::repeat_byte(pool),
            token_in,
            token_out,
            dex: DexType::UniswapV2,
            input_amount: U256::from(1u8),
            estimated_output: U256::from(1u8),
            price_impact: 0.0,
            gas_cost: 60_000,
        }
    }

    fn test_path(start_token: Address, hops: Vec<Hop>) -> ArbPath {
        ArbPath {
            hops,
            start_token,
            input_amount: U256::from(1u8),
            output_amount: U256::from(2u8),
            profit: 1,
            probe_margin_ppb: 1_000_000_000,
            total_gas: 120_000,
            profit_per_gas: 1.0,
            uses_flash_loan: true,
        }
    }

    #[test]
    fn execution_route_validation_requires_connected_closed_pool_path() {
        let a = Address::repeat_byte(1);
        let b = Address::repeat_byte(2);
        let c = Address::repeat_byte(3);
        let closed = test_path(a, vec![test_hop(10, a, b), test_hop(11, b, a)]);
        let disconnected = test_path(a, vec![test_hop(10, a, b), test_hop(11, c, a)]);
        let open = test_path(a, vec![test_hop(10, a, b), test_hop(11, b, c)]);

        assert_eq!(
            MultiHopStrategy::validated_token_path(a, &closed),
            Some(vec![a, b, a]),
        );
        assert!(MultiHopStrategy::validated_token_path(a, &disconnected).is_none());
        assert!(MultiHopStrategy::validated_token_path(a, &open).is_none());
        assert!(MultiHopStrategy::hop_matches_pool_pair(&closed.hops[0], b, a));
        assert!(!MultiHopStrategy::hop_matches_pool_pair(&closed.hops[0], a, c));
    }

    #[tokio::test]
    async fn test_register_pool() {
        let finder = MultiHopFinder::new(4);

        let pool = test_v2_pool(
            Address::repeat_byte(1),
            Address::repeat_byte(10),
            Address::repeat_byte(11),
            1_000_000_000_000_000_000_000,
            2_000_000_000_000_000_000_000,
            30,
        );

        finder.register_pool(pool).await;

        let stats = finder.stats().await;
        assert_eq!(stats.tokens_tracked, 2);
    }

    #[tokio::test]
    async fn fresh_pool_search_finds_a_connected_profitable_cycle() {
        let mut finder = MultiHopFinder::new(4);
        finder.max_branching_per_token = 10;
        let token_a = Address::repeat_byte(1);
        let token_b = Address::repeat_byte(2);
        let token_c = Address::repeat_byte(3);
        let reserve = 1_000_000_000_000_000_000_000u128;

        let mut pools = vec![
            test_v2_pool(Address::repeat_byte(10), token_a, token_b, reserve, reserve * 2, 30),
            test_v2_pool(Address::repeat_byte(11), token_b, token_c, reserve * 2, reserve * 2, 30),
            test_v2_pool(Address::repeat_byte(12), token_c, token_a, reserve, reserve, 30),
        ];
        // Push the profitable C -> A return pool below the normal branch cap.
        // DFS should still consider it because it closes the route to its anchor.
        for index in 0..20u8 {
            let decoy_reserve = reserve * 100;
            pools.push(test_v2_pool(
                Address::repeat_byte(20 + index),
                token_c,
                Address::repeat_byte(100 + index),
                decoy_reserve,
                decoy_reserve,
                30,
            ));
        }
        let fresh_pool_ids = pools.iter().map(|pool| pool.address).collect();
        finder.register_pools(pools).await;

        let results = finder
            .find_paths_many_fresh_with_budget(
                &[(token_a, U256::from(1_000_000_000_000_000_000u128))],
                &fresh_pool_ids,
                5,
            )
            .await;

        assert!(results[0].iter().any(|path| {
            path.profit > 0
                && MultiHopStrategy::validated_token_path(token_a, path)
                    == Some(vec![token_a, token_b, token_c, token_a])
        }));
    }

    #[tokio::test]
    async fn fresh_pool_batch_keeps_all_probe_results_in_order() {
        let finder = MultiHopFinder::new(4);
        let token_a = Address::repeat_byte(1);
        let token_b = Address::repeat_byte(2);
        let token_c = Address::repeat_byte(3);
        let reserve = 1_000_000_000_000_000_000_000u128;
        let pools = vec![
            test_v2_pool(Address::repeat_byte(10), token_a, token_b, reserve, reserve * 2, 30),
            test_v2_pool(Address::repeat_byte(11), token_b, token_c, reserve * 2, reserve * 2, 30),
            test_v2_pool(Address::repeat_byte(12), token_c, token_a, reserve, reserve, 30),
        ];
        let fresh_pool_ids = pools.iter().map(|pool| pool.address).collect();
        finder.register_pools(pools).await;
        let queries: Vec<_> = (0..9)
            .map(|_| (token_a, U256::from(1_000_000_000_000_000_000u128)))
            .collect();

        let results = finder
            .find_paths_many_fresh_with_budget(&queries, &fresh_pool_ids, 5)
            .await;

        assert_eq!(results.len(), queries.len());
        assert!(results.iter().all(|paths| paths.iter().any(|path| {
            path.profit > 0
                && MultiHopStrategy::validated_token_path(token_a, path)
                    == Some(vec![token_a, token_b, token_c, token_a])
        })));
    }

    #[tokio::test]
    async fn test_triangle_path() {
        let finder = MultiHopFinder::new(4);

        let token_a = Address::repeat_byte(1);
        let token_b = Address::repeat_byte(2);
        let token_c = Address::repeat_byte(3);

        // Create triangle: A -> B -> C -> A
        finder
            .register_pool(test_v2_pool(
                Address::repeat_byte(10),
                token_a,
                token_b,
                1000e18 as u128,
                2000e18 as u128,
                30,
            ))
            .await;

        finder
            .register_pool(test_v2_pool(
                Address::repeat_byte(11),
                token_b,
                token_c,
                2000e18 as u128,
                1000e18 as u128,
                30,
            ))
            .await;

        finder
            .register_pool(test_v2_pool(
                Address::repeat_byte(12),
                token_c,
                token_a,
                1000e18 as u128,
                1010e18 as u128, // Slight imbalance for profit
                30,
            ))
            .await;

        let _paths = finder.find_paths(token_a, U256::from(1e18 as u128)).await;
        // May or may not find profitable path depending on reserves
        // The test validates the algorithm runs
        // Test passed - paths retrieved successfully
    }
}
