//! # TokenPoolGraph — Centralized token→pool index
//!
//! Shared by all strategies and the Opportunity Engine.
//! Lives in the lib crate so both `state/mod.rs` and `opportunity_engine.rs` can use it.

use std::collections::{HashMap, HashSet};
use alloy::primitives::{Address, B256};
use dashmap::DashMap;

use crate::state::pool::Pool;

/// Centralized token-to-pool mapping, maintained once and shared by all strategies.
pub struct TokenPoolGraph {
    /// token address → list of pool IDs containing that token
    pub token_to_pools: HashMap<Address, Vec<B256>>,
    /// pool ID → (token0, token1)
    pub pool_tokens: HashMap<B256, (Address, Address)>,
    /// Block number when last rebuilt
    last_rebuild_block: u64,
    /// Number of pools in the graph
    pool_count: usize,
}

impl TokenPoolGraph {
    pub fn new() -> Self {
        Self {
            token_to_pools: HashMap::new(),
            pool_tokens: HashMap::new(),
            last_rebuild_block: 0,
            pool_count: 0,
        }
    }

    /// Get all pool IDs containing a given token
    pub fn pools_for_token(&self, token: &Address) -> &[B256] {
        self.token_to_pools
            .get(token)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Get the token pair for a pool
    pub fn tokens_for_pool(&self, pool_id: &B256) -> Option<(Address, Address)> {
        self.pool_tokens.get(pool_id).copied()
    }

    /// Insert or update one pool without rebuilding the entire token graph.
    /// Discovery/hydration uses this so a newly learned live pool is searchable
    /// immediately instead of waiting for the next reserve-refresh cycle.
    pub fn upsert_pool(&mut self, pool_id: B256, token0: Address, token1: Address) {
        if let Some((old0, old1)) = self.pool_tokens.get(&pool_id).copied() {
            if old0 == token0 && old1 == token1 {
                return;
            }
            for token in [old0, old1] {
                let remove_key = if let Some(ids) = self.token_to_pools.get_mut(&token) {
                    ids.retain(|id| *id != pool_id);
                    ids.is_empty()
                } else {
                    false
                };
                if remove_key {
                    self.token_to_pools.remove(&token);
                }
            }
        }

        self.pool_tokens.insert(pool_id, (token0, token1));
        for token in [token0, token1] {
            let ids = self.token_to_pools.entry(token).or_default();
            if !ids.contains(&pool_id) {
                ids.push(pool_id);
            }
        }
        self.pool_count = self.pool_tokens.len();
    }

    /// Find all multi-hop cyclic paths starting and ending at `start_token` up to `max_depth`.
    pub fn find_multi_hop_cycles(
        &self,
        start_token: &Address,
        mut max_depth: usize,
    ) -> Vec<Vec<(B256, Address)>> {
        // V37 FINAL TIER: Increase depth to 6 for complex lending routes
        if max_depth < 6 { max_depth = 6; }
        self.find_multi_hop_cycles_capped(start_token, max_depth, 2000) // Increase results cap
    }

    /// Same as `find_multi_hop_cycles` but stops once `max_results` paths have been collected.
    pub fn find_multi_hop_cycles_capped(
        &self,
        start_token: &Address,
        max_depth: usize,
        max_results: usize,
    ) -> Vec<Vec<(B256, Address)>> {
        let mut results = Vec::new();
        let mut current_path = Vec::new();
        let mut visited_tokens = HashSet::new();
        let mut visited_pools = HashSet::new();

        visited_tokens.insert(*start_token);

        self.dfs_find_cycles_capped(
            start_token,
            start_token,
            max_depth,
            max_results,
            &mut current_path,
            &mut visited_tokens,
            &mut visited_pools,
            &mut results,
        );

        results
    }

    fn dfs_find_cycles_capped(
        &self,
        current_token: &Address,
        target_token: &Address,
        remaining_depth: usize,
        max_results: usize,
        current_path: &mut Vec<(B256, Address)>,
        visited_tokens: &mut HashSet<Address>,
        visited_pools: &mut HashSet<B256>,
        results: &mut Vec<Vec<(B256, Address)>>,
    ) {
        if remaining_depth == 0 || results.len() >= max_results {
            return;
        }

        let pools = self.pools_for_token(current_token);
        for &pool_id in pools {
            if results.len() >= max_results { break; }
            if visited_pools.contains(&pool_id) { continue; }

            if let Some((t0, t1)) = self.tokens_for_pool(&pool_id) {
                let next_token = if t0 == *current_token { t1 } else { t0 };

                if next_token == *target_token {
                    let mut final_path = current_path.clone();
                    final_path.push((pool_id, next_token));
                    results.push(final_path);
                } else if remaining_depth > 1 && !visited_tokens.contains(&next_token) {
                    visited_tokens.insert(next_token);
                    visited_pools.insert(pool_id);
                    current_path.push((pool_id, next_token));

                    self.dfs_find_cycles_capped(
                        &next_token, target_token, remaining_depth - 1, max_results,
                        current_path, visited_tokens, visited_pools, results,
                    );

                    current_path.pop();
                    visited_pools.remove(&pool_id);
                    visited_tokens.remove(&next_token);
                }
            }
        }
    }

    /// Find all pool IDs containing BOTH token0 and token1.
    pub fn pools_for_pair(&self, token0: &Address, token1: &Address) -> Vec<B256> {
        let pools_a = self.pools_for_token(token0);
        let pools_b = self.pools_for_token(token1);
        if pools_a.is_empty() || pools_b.is_empty() {
            return Vec::new();
        }
        let (smaller, larger) = if pools_a.len() <= pools_b.len() {
            (pools_a, pools_b)
        } else {
            (pools_b, pools_a)
        };
        let small_set: HashSet<B256> = smaller.iter().copied().collect();
        larger
            .iter()
            .filter(|p| small_set.contains(*p))
            .copied()
            .collect()
    }

    /// Rebuild the entire graph from the shared pool DashMap.
    pub fn rebuild_from_pools(&mut self, pools: &DashMap<B256, Pool>, block_number: u64) {
        self.token_to_pools.clear();
        self.pool_tokens.clear();

        for entry in pools.iter() {
            let pool_id = *entry.key();
            let pool = entry.value();
            let t0 = pool.token0;
            let t1 = pool.token1;

            self.pool_tokens.insert(pool_id, (t0, t1));
            self.token_to_pools.entry(t0).or_default().push(pool_id);
            self.token_to_pools.entry(t1).or_default().push(pool_id);
        }

        self.pool_count = self.pool_tokens.len();
        self.last_rebuild_block = block_number;
    }

    /// Rebuild graph with ONLY fresh pools.
    pub fn rebuild_from_fresh_pools(&mut self, pools: &DashMap<B256, Pool>, block_number: u64) {
        self.token_to_pools.clear();
        self.pool_tokens.clear();

        const V3_MAX_STALE: u64 = 50;
        const V2_MAX_STALE: u64 = 10;

        for entry in pools.iter() {
            let pool_id = *entry.key();
            let pool = entry.value();

            let age = block_number.checked_sub(pool.last_updated_block);
            let stale = match pool.variant {
                crate::state::pool::PoolVariant::UniswapV3(_) | crate::state::pool::PoolVariant::UniswapV4(_) => {
                    pool.last_updated_block == 0 || age.map(|value| value > V3_MAX_STALE).unwrap_or(true)
                }
                crate::state::pool::PoolVariant::MakerPSM(_) | crate::state::pool::PoolVariant::AaveV3(_) => {
                    false 
                }
                _ => {
                    pool.last_updated_block == 0 || age.map(|value| value > V2_MAX_STALE).unwrap_or(true)
                }
            };
            if stale { continue; }

            let t0 = pool.token0;
            let t1 = pool.token1;
            self.pool_tokens.insert(pool_id, (t0, t1));
            self.token_to_pools.entry(t0).or_default().push(pool_id);
            self.token_to_pools.entry(t1).or_default().push(pool_id);
        }

        self.pool_count = self.pool_tokens.len();
        self.last_rebuild_block = block_number;
    }

    pub fn pool_count(&self) -> usize {
        self.pool_count
    }

    pub fn token_count(&self) -> usize {
        self.token_to_pools.len()
    }

    #[allow(dead_code)]
    pub fn last_rebuild_block(&self) -> u64 {
        self.last_rebuild_block
    }
}
