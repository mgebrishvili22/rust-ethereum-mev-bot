use alloy::primitives::{Address, B256, U256, Bytes};
use alloy::providers::Provider;
use alloy::rpc::types::BlockId;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use tracing::{debug, info, warn};

use crate::state::State;
use crate::state::multicall::MulticallBatcher;
use crate::state::pool::{CurveV2AbiFamily, Pool, PoolVariant};

pub struct V3ReserveRefresher {
    state: Arc<State>,
    provider: Arc<alloy::providers::RootProvider>,
    multicall: MulticallBatcher,
    refresh_interval_blocks: u64,
    last_refresh_block: AtomicU64,
    refresh_in_flight: AtomicBool,
    max_pools_per_refresh: AtomicUsize,
    consecutive_refresh_failures: AtomicUsize,
    consecutive_refresh_successes: AtomicUsize,
    low_rate_rpc: bool,
    invalid_v2_cursor: AtomicU64,
    invalid_v34_cursor: AtomicU64,
    priority_v2_cursor: AtomicU64,
    priority_v34_cursor: AtomicU64,
    invalid_curve_cursor: AtomicU64,
    priority_curve_cursor: AtomicU64,
    nonpriority_curve_cursor: AtomicU64,
    nonpriority_v2_cursor: AtomicU64,
    nonpriority_v34_cursor: AtomicU64,
}

struct RefreshInFlight<'a>(&'a AtomicBool);

impl Drop for RefreshInFlight<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn encode_curve_index_call(selector: [u8; 4], index: usize) -> Bytes {
    let mut data = vec![0u8; 36];
    data[..4].copy_from_slice(&selector);
    data[28..36].copy_from_slice(&(index as u64).to_be_bytes());
    Bytes::from(data)
}

fn take_rotated<T: Clone, F: Fn(&T) -> B256>(
    mut values: Vec<T>,
    limit: usize,
    cursor: &AtomicU64,
    id_of: F,
) -> Vec<T> {
    if values.len() <= limit {
        return values;
    }
    values.sort_unstable_by_key(|value| id_of(value));
    let start = cursor.fetch_add(limit as u64, Ordering::Relaxed) as usize % values.len();
    (0..limit)
        .map(|offset| values[(start + offset) % values.len()].clone())
        .collect()
}

impl V3ReserveRefresher {
    pub fn new(
        state: Arc<State>,
        provider: Arc<alloy::providers::RootProvider>,
        low_rate_rpc: bool,
    ) -> Self {
        Self::new_with_multi_hop_focus(state, provider, low_rate_rpc, false)
    }

    pub fn new_with_multi_hop_focus(
        state: Arc<State>,
        provider: Arc<alloy::providers::RootProvider>,
        low_rate_rpc: bool,
        multi_hop_focus: bool,
    ) -> Self {
        let configured_interval = std::env::var("DEXREFRESH_INTERVAL_BLOCKS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok());
        let configured_pool_cap = std::env::var("DEXREFRESH_MAX_POOLS_PER_KIND")
            .ok()
            .and_then(|v| v.parse::<usize>().ok());
        let max_pools_per_refresh = if low_rate_rpc {
            // Shared RPC always uses the conservative profile, regardless of
            // the selected strategy profile or machine-level private-node cap.
            10
        } else if multi_hop_focus {
            // Route-relevant pools are refreshed synchronously before the scan
            // and again on demand after quote failures. Keep background
            // anti-entropy bounded so a large .env cap cannot monopolize each
            // new-head refresh. The cap splits fairly between priority and
            // long-tail pools, keeping a full 20k priority cohort within the
            // V3 50-block freshness window at the default setting.
            std::env::var("MULTIHOP_FOCUS_DEXREFRESH_MAX_POOLS_PER_KIND")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(2_000)
                .clamp(50, 2_000)
        } else {
            configured_pool_cap
                .map(|v| v.clamp(50, 50_000))
                .unwrap_or(2_000)
        };
        Self {
            state,
            provider: provider.clone(),
            multicall: MulticallBatcher::new(provider),
            low_rate_rpc,
            refresh_interval_blocks: if low_rate_rpc {
                // A shared endpoint must retain the 12-block minimum even if a
                // machine-level env var contains a private-node cadence.
                configured_interval.map(|v| v.clamp(12, 120)).unwrap_or(12)
            } else {
                configured_interval.map(|v| v.clamp(1, 120)).unwrap_or(1)
            },
            last_refresh_block: AtomicU64::new(0),
            refresh_in_flight: AtomicBool::new(false),
            consecutive_refresh_failures: AtomicUsize::new(0),
            consecutive_refresh_successes: AtomicUsize::new(0),
            // Fresh-pool budget PER KIND (V2 and V3/V4 each). Was hardcoded 2000
            // (~3721 of 16191 pools = 23% fresh) → CyclicUltra's freshness gate filtered
            // 100% of cycles (every cycle touched an unrefreshed pool) → 0 candidates.
            // Shared/free RPCs need a much smaller budget and a longer interval to avoid
            // rate-limit loops; private nodes can retain the wider per-block profile.
            max_pools_per_refresh: AtomicUsize::new(max_pools_per_refresh),
            invalid_v2_cursor: AtomicU64::new(0),
            invalid_v34_cursor: AtomicU64::new(0),
            priority_v2_cursor: AtomicU64::new(0),
            priority_v34_cursor: AtomicU64::new(0),
            invalid_curve_cursor: AtomicU64::new(0),
            priority_curve_cursor: AtomicU64::new(0),
            nonpriority_curve_cursor: AtomicU64::new(0),
            nonpriority_v2_cursor: AtomicU64::new(0),
            nonpriority_v34_cursor: AtomicU64::new(0),
        }
    }

    pub fn should_refresh(&self, current_block: u64) -> bool {
        let last = self.last_refresh_block.load(Ordering::Relaxed);
        !self.refresh_in_flight.load(Ordering::Acquire)
            && current_block >= last.saturating_add(self.refresh_interval_blocks)
    }

    pub fn refresh_interval_blocks(&self) -> u64 {
        self.refresh_interval_blocks
    }

    pub fn max_pools_per_refresh(&self) -> usize {
        self.max_pools_per_refresh.load(Ordering::Relaxed)
    }

    pub async fn refresh_reserves(
        &self,
        current_block: u64,
        block_id: BlockId,
        block_hash: B256,
        force: bool,
    ) -> bool {
        use std::time::Instant;
        use alloy::primitives::B256;

        if self
            .refresh_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            debug!("[V54-ULTRA] DEXREFRESH overlapping task skipped at block {}", current_block);
            return false;
        }
        let _refresh_guard = RefreshInFlight(&self.refresh_in_flight);

        let last = self.last_refresh_block.load(Ordering::Relaxed);
        if !force && current_block < last.saturating_add(self.refresh_interval_blocks) {
            return false;
        }

        let start = Instant::now();

        // Pool kind for each refresh interval: V2 (getReserves, 1 call), V3
        // (slot0+liq+2 balances, 4 calls), V4 (slot0+liq via StateView, 2 calls),
        // and CurveV2 (balances + price_scale). CurveV2 needs a pinned snapshot
        // because price_scale can change during a swap without appearing in its log.
        let mut v2_pools: Vec<(B256, Pool, u128)> = Vec::new();
        let mut v34_pools: Vec<(B256, Pool, u128, bool)> = Vec::new();
        let mut curve_pools: Vec<(B256, Pool)> = Vec::new();
        for entry in self.state.pools.iter() {
            match &entry.value().variant {
                PoolVariant::UniswapV2(v2) => {
                    // sort magnitude: reserve0 (proxy for depth)
                    v2_pools.push((*entry.key(), entry.value().clone(), v2.reserve0));
                }
                PoolVariant::UniswapV3(v3) => {
                    v34_pools.push((*entry.key(), entry.value().clone(), v3.liquidity, false));
                }
                PoolVariant::UniswapV4(v4) => {
                    v34_pools.push((*entry.key(), entry.value().clone(), v4.liquidity, true));
                }
                PoolVariant::CurveV2(curve) if (2..=3).contains(&curve.coins.len()) => {
                    curve_pools.push((*entry.key(), entry.value().clone()));
                }
                _ => {}
            }
        }

        // Sort each book by depth desc. Priority pools take a rotating share of
        // the same per-kind budget below; they must not be appended on top of it.
        v2_pools.sort_by(|a, b| b.2.cmp(&a.2));
        v34_pools.sort_by(|a, b| b.2.cmp(&a.2));
        let priority_ids: HashSet<B256> = self.state.priority_pool_ids().into_iter().collect();
        let invalid_ids: HashSet<B256> = self.state.invalid_pool_ids().into_iter().collect();
        let curve_pool_count = curve_pools.len();
        let mut invalid_curve = Vec::new();
        let mut priority_curve = Vec::new();
        let mut nonpriority_curve = Vec::new();
        for pool in curve_pools {
            if invalid_ids.contains(&pool.0) {
                invalid_curve.push(pool);
            } else if priority_ids.contains(&pool.0) {
                priority_curve.push(pool);
            } else {
                nonpriority_curve.push(pool);
            }
        }
        let curve_budget = if force && !self.low_rate_rpc {
            curve_pool_count
        } else if self.low_rate_rpc {
            16
        } else {
            64
        };
        let mut selected_curve = take_rotated(
            invalid_curve,
            curve_budget,
            &self.invalid_curve_cursor,
            |pool| pool.0,
        );
        let curve_remaining = curve_budget.saturating_sub(selected_curve.len());
        selected_curve.extend(take_rotated(
            priority_curve,
            curve_remaining,
            &self.priority_curve_cursor,
            |pool| pool.0,
        ));
        let curve_remaining = curve_budget.saturating_sub(selected_curve.len());
        selected_curve.extend(take_rotated(
            nonpriority_curve,
            curve_remaining,
            &self.nonpriority_curve_cursor,
            |pool| pool.0,
        ));
        let pool_budget = if force && !self.low_rate_rpc {
            // A private/local node can afford one complete repair pass after a
            // reorg; normal blocks stay on the rotating anti-entropy budget.
            v2_pools.len().max(v34_pools.len())
        } else {
            self.max_pools_per_refresh()
        };

        // Repair invalidated state first, then share remaining capacity between
        // harvested pools and the long-tail catalog. Otherwise a large priority
        // set can consume the entire budget and starve anti-entropy indefinitely.
        let mut invalid_v2 = Vec::new();
        let mut priority_v2 = Vec::new();
        let mut nonpriority_v2 = Vec::new();
        for pool in v2_pools {
            if invalid_ids.contains(&pool.0) {
                invalid_v2.push(pool);
            } else if priority_ids.contains(&pool.0) {
                priority_v2.push(pool);
            } else {
                nonpriority_v2.push(pool);
            }
        }
        let mut selected_v2 = take_rotated(
            invalid_v2,
            pool_budget,
            &self.invalid_v2_cursor,
            |pool| pool.0,
        );
        let remaining_v2_budget = pool_budget.saturating_sub(selected_v2.len());
        let priority_v2_budget = if nonpriority_v2.is_empty() {
            remaining_v2_budget
        } else {
            remaining_v2_budget.div_ceil(2)
        };
        selected_v2.extend(take_rotated(
            priority_v2,
            priority_v2_budget,
            &self.priority_v2_cursor,
            |pool| pool.0,
        ));
        let remaining_v2_budget = pool_budget.saturating_sub(selected_v2.len());
        selected_v2.extend(take_rotated(
            nonpriority_v2,
            remaining_v2_budget,
            &self.nonpriority_v2_cursor,
            |pool| pool.0,
        ));

        let mut invalid_v34 = Vec::new();
        let mut priority_v34 = Vec::new();
        let mut nonpriority_v34 = Vec::new();
        for pool in v34_pools {
            if invalid_ids.contains(&pool.0) {
                invalid_v34.push(pool);
            } else if priority_ids.contains(&pool.0) {
                priority_v34.push(pool);
            } else {
                nonpriority_v34.push(pool);
            }
        }
        let mut selected_v34 = take_rotated(
            invalid_v34,
            pool_budget,
            &self.invalid_v34_cursor,
            |pool| pool.0,
        );
        let remaining_v34_budget = pool_budget.saturating_sub(selected_v34.len());
        let priority_v34_budget = if nonpriority_v34.is_empty() {
            remaining_v34_budget
        } else {
            remaining_v34_budget.div_ceil(2)
        };
        selected_v34.extend(take_rotated(
            priority_v34,
            priority_v34_budget,
            &self.priority_v34_cursor,
            |pool| pool.0,
        ));
        let remaining_v34_budget = pool_budget.saturating_sub(selected_v34.len());
        selected_v34.extend(take_rotated(
            nonpriority_v34,
            remaining_v34_budget,
            &self.nonpriority_v34_cursor,
            |pool| pool.0,
        ));
        let v2_invalid = selected_v2.iter().filter(|pool| invalid_ids.contains(&pool.0)).count();
        let v2_priority = selected_v2.iter().filter(|pool| {
            priority_ids.contains(&pool.0) && !invalid_ids.contains(&pool.0)
        }).count();
        let v34_invalid = selected_v34.iter().filter(|pool| invalid_ids.contains(&pool.0)).count();
        let v34_priority = selected_v34.iter().filter(|pool| {
            priority_ids.contains(&pool.0) && !invalid_ids.contains(&pool.0)
        }).count();
        info!(
            "[DEXREFRESH-ROTATION] block={} cap_per_kind={} curve_cap={} V2 invalid={} priority={} long_tail={} V3V4 invalid={} priority={} long_tail={} CurveV2 selected={}",
            current_block,
            pool_budget,
            curve_budget,
            v2_invalid,
            v2_priority,
            selected_v2.len().saturating_sub(v2_invalid + v2_priority),
            v34_invalid,
            v34_priority,
            selected_v34.len().saturating_sub(v34_invalid + v34_priority),
            selected_curve.len(),
        );
        let v2_pools = selected_v2;
        let v34_pools = selected_v34;

        if v2_pools.is_empty() && v34_pools.is_empty() && selected_curve.is_empty() {
            self.last_refresh_block.fetch_max(current_block, Ordering::Relaxed);
            return true;
        }

        let selected_pool_count = v2_pools.len() + v34_pools.len() + selected_curve.len();

        info!("[V54-ULTRA] DEXREFRESH: Starting refresh of {} V2 + {} V3/V4 + {} CurveV2 pools (block {})",
            v2_pools.len(), v34_pools.len(), selected_curve.len(), current_block);

        let (updated, failed) = self
            .execute_pool_refresh(
                &v2_pools,
                &v34_pools,
                &selected_curve,
                current_block,
                block_id,
                block_hash,
            )
            .await;

        info!("[V54-ULTRA] DEXREFRESH complete: block={} updated={} failed={} took {}ms",
            current_block, updated, failed, start.elapsed().as_millis());
        let accepted = failed < selected_pool_count;
        if !accepted && self.low_rate_rpc {
            let failures = self
                .consecutive_refresh_failures
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            self.consecutive_refresh_successes.store(0, Ordering::Relaxed);
            let old_budget = self.max_pools_per_refresh();
            let smaller_budget = (old_budget / 2).max(10);
            self.max_pools_per_refresh.store(smaller_budget, Ordering::Relaxed);
            // Increase the cooldown after repeated 429/all-pool failures. Lowering
            // the batch alone cannot clear a provider-side rate window, and a
            // three-block retry repeatedly hit the same limit.
            let exponent = failures.saturating_sub(1).min(3) as u32;
            let retry_delay = self
                .refresh_interval_blocks
                .saturating_mul(1u64 << exponent)
                .min(120);
            let retry_base = current_block
                .saturating_add(retry_delay)
                .saturating_sub(self.refresh_interval_blocks);
            self.last_refresh_block.store(retry_base, Ordering::Relaxed);
            warn!(
                "[DEXREFRESH-BUDGET] aggregate failed at block={} selected={} old_pool_cap={} next_pool_cap={} consecutive_failures={} retry_after_blocks={}",
                current_block, selected_pool_count, old_budget, smaller_budget, failures, retry_delay
            );
            return false;
        }

        if self.low_rate_rpc && accepted {
            self.consecutive_refresh_failures.store(0, Ordering::Relaxed);
            if failed == 0 {
                let successes = self
                    .consecutive_refresh_successes
                    .fetch_add(1, Ordering::Relaxed)
                    .saturating_add(1);
                if successes >= 3 {
                    let old_budget = self.max_pools_per_refresh();
                    let larger_budget = old_budget.saturating_add(5).min(50);
                    if larger_budget > old_budget {
                        self.max_pools_per_refresh.store(larger_budget, Ordering::Relaxed);
                        info!(
                            "[DEXREFRESH-BUDGET] stable_successes={} pool_cap_increased={}→{}",
                            successes, old_budget, larger_budget
                        );
                    }
                    self.consecutive_refresh_successes.store(0, Ordering::Relaxed);
                }
            } else {
                self.consecutive_refresh_successes.store(0, Ordering::Relaxed);
            }
        }
        self.last_refresh_block.fetch_max(current_block, Ordering::Relaxed);
        accepted
    }

    /// Refresh a specific priority set before evaluation. It bypasses the periodic
    /// interval, but still caps each venue kind and rotates through large sets so a
    /// shared RPC profile cannot be overwhelmed by an oversized priority registry.
    pub async fn refresh_pool_ids(
        &self,
        ids: &[B256],
        current_block: u64,
        block_id: BlockId,
        block_hash: B256,
    ) -> usize {
        use alloy::primitives::B256;
        if ids.is_empty() { return 0; }
        let mut v2_pools: Vec<(B256, Pool, u128)> = Vec::new();
        let mut v34_pools: Vec<(B256, Pool, u128, bool)> = Vec::new();
        for id in ids {
            if let Some(entry) = self.state.pools.get(id) {
                let pool = entry.value().clone();
                match &pool.variant {
                    PoolVariant::UniswapV2(v2) => { let r = v2.reserve0; v2_pools.push((*id, pool, r)); }
                    PoolVariant::UniswapV3(v3) => { let l = v3.liquidity; v34_pools.push((*id, pool, l, false)); }
                    PoolVariant::UniswapV4(v4) => { let l = v4.liquidity; v34_pools.push((*id, pool, l, true)); }
                    _ => {}
                }
            }
        }
        if v2_pools.is_empty() && v34_pools.is_empty() { return 0; }
        let v2_pools = take_rotated(
            v2_pools,
            self.max_pools_per_refresh(),
            &self.priority_v2_cursor,
            |pool| pool.0,
        );
        let v34_pools = take_rotated(
            v34_pools,
            self.max_pools_per_refresh(),
            &self.priority_v34_cursor,
            |pool| pool.0,
        );
        let (updated, _failed) = self
            .execute_pool_refresh(&v2_pools, &v34_pools, &[], current_block, block_id, block_hash)
            .await;
        updated
    }

    /// Build the multicall for the given pool sets, execute it, and write fresh state back
    /// (marking each pool's `last_updated_block = current_block`). Shared by the per-block
    /// refresh and the on-demand refresh. Returns (updated, failed).
    async fn execute_pool_refresh(
        &self,
        v2_pools: &[(alloy::primitives::B256, Pool, u128)],
        v34_pools: &[(alloy::primitives::B256, Pool, u128, bool)],
        curve_pools: &[(B256, Pool)],
        current_block: u64,
        block_id: BlockId,
        block_hash: B256,
    ) -> (usize, usize) {
        use alloy::primitives::B256;
        const KIND_V2: u8 = 0;
        const KIND_V3: u8 = 1;
        const KIND_V4: u8 = 2;
        const KIND_CURVE_V2: u8 = 3;

        let canonical_hash = match self
            .provider
            .get_block_by_number(alloy::rpc::types::BlockNumberOrTag::Number(current_block))
            .await
        {
            Ok(Some(block)) if block.header.hash == block_hash => true,
            Ok(Some(block)) => {
                warn!(
                    "[DEXREFRESH-CANONICAL-GUARD] block={} requested_hash={:#x} canonical_hash={:#x}; discarding snapshot",
                    current_block,
                    block_hash,
                    block.header.hash
                );
                false
            }
            Ok(None) => {
                warn!(
                    "[DEXREFRESH-CANONICAL-GUARD] block={} requested_hash={:#x}; canonical header unavailable",
                    current_block,
                    block_hash
                );
                false
            }
            Err(error) => {
                warn!(
                    "[DEXREFRESH-CANONICAL-GUARD] block={} requested_hash={:#x}; canonical header lookup failed: {}",
                    current_block,
                    block_hash,
                    error
                );
                false
            }
        };
        if !canonical_hash {
            if !curve_pools.is_empty() {
                warn!(
                    "[CURVEV2-REFRESH] block={} selected={} updated=0 not_updated={} reason=noncanonical_snapshot",
                    current_block,
                    curve_pools.len(),
                    curve_pools.len(),
                );
            }
            return (0, 0);
        }

        // V4 state lives on the StateView periphery contract (getSlot0/getLiquidity),
        // NOT on the PoolManager singleton — the PoolManager only exposes extsload.
        let v4_state_view: Address = "7ffe42c4a5deea5b0fec41c94c136cf115597227".parse().unwrap();

        // Build a flat call list with a parallel (id, kind) descriptor so we can walk
        // results back per pool regardless of how many calls each kind contributed.
        let mut calls = Vec::new();
        let mut descriptors: Vec<(B256, u8, usize)> = Vec::new();
        for (id, pool, _) in v2_pools {
            calls.push((pool.address, MulticallBatcher::encode_get_reserves()));
            descriptors.push((*id, KIND_V2, 1));
        }
        for (id, pool, _, is_v4) in v34_pools {
            if *is_v4 {
                if let PoolVariant::UniswapV4(ref v4) = pool.variant {
                    calls.push((v4_state_view, MulticallBatcher::encode_v4_slot0(v4.pool_id)));
                    calls.push((v4_state_view, MulticallBatcher::encode_v4_liquidity(v4.pool_id)));
                    descriptors.push((*id, KIND_V4, 2));
                }
            } else {
                calls.push((pool.address, MulticallBatcher::encode_slot0()));
                calls.push((pool.address, MulticallBatcher::encode_liquidity()));
                calls.push((pool.token0, MulticallBatcher::encode_balance_of(pool.address)));
                calls.push((pool.token1, MulticallBatcher::encode_balance_of(pool.address)));
                descriptors.push((*id, KIND_V3, 4));
            }
        }
        for (id, pool) in curve_pools {
            let PoolVariant::CurveV2(curve) = &pool.variant else { continue; };
            let coin_count = curve.coins.len();
            if !(2..=3).contains(&coin_count) {
                continue;
            }
            for index in 0..coin_count {
                calls.push((
                    pool.address,
                    encode_curve_index_call([0x49, 0x03, 0xb0, 0xd1], index),
                ));
            }
            if coin_count == 2 {
                // Legacy two-coin CryptoSwap exposes price_scale() with no index.
                calls.push((pool.address, Bytes::from_static(&[0xb9, 0xe8, 0xc9, 0xfd])));
            } else {
                for index in 0..(coin_count - 1) {
                    calls.push((
                        pool.address,
                        encode_curve_index_call([0xa3, 0xf7, 0xcd, 0xd5], index),
                    ));
                }
            }
            descriptors.push((*id, KIND_CURVE_V2, coin_count * 2 - 1));
        }

        let results = self.multicall.execute_batch_at(calls, block_id).await;

        let canonical_before_commit = match self
            .provider
            .get_block_by_number(alloy::rpc::types::BlockNumberOrTag::Number(current_block))
            .await
        {
            Ok(Some(block)) if block.header.hash == block_hash => true,
            Ok(Some(block)) => {
                warn!(
                    "[DEXREFRESH-CANONICAL-GUARD] block={} requested_hash={:#x} canonical_hash={:#x}; discarding completed batch",
                    current_block,
                    block_hash,
                    block.header.hash
                );
                false
            }
            Ok(None) => {
                warn!(
                    "[DEXREFRESH-CANONICAL-GUARD] block={} requested_hash={:#x}; canonical header unavailable before commit",
                    current_block,
                    block_hash
                );
                false
            }
            Err(error) => {
                warn!(
                    "[DEXREFRESH-CANONICAL-GUARD] block={} requested_hash={:#x}; final canonical lookup failed: {}",
                    current_block,
                    block_hash,
                    error
                );
                false
            }
        };
        if !canonical_before_commit {
            if !curve_pools.is_empty() {
                warn!(
                    "[CURVEV2-REFRESH] block={} selected={} updated=0 not_updated={} reason=noncanonical_snapshot",
                    current_block,
                    curve_pools.len(),
                    curve_pools.len(),
                );
            }
            return (0, 0);
        }

        let mut updated = 0usize;
        let mut failed = 0usize;
        let mut stale_write_skipped = 0usize;
        let mut curve_updated = 0usize;
        let mut current_idx = 0usize;

        for (id, kind, call_count) in &descriptors {
            if *kind == KIND_V2 {
                let res_idx = current_idx;
                current_idx += 1;
                // getReserves() -> (uint112 reserve0, uint112 reserve1, uint32 ts)
                match results.get(res_idx).and_then(|r| r.as_ref()) {
                    Some(data) if data.len() >= 64 => {
                        let r0: u128 = U256::from_be_slice(&data[0..32]).try_into().unwrap_or(0);
                        let r1: u128 = U256::from_be_slice(&data[32..64]).try_into().unwrap_or(0);
                        if r0 > 0 && r1 > 0 {
                            if self.state.update_pool_from_snapshot(
                                *id,
                                current_block,
                                block_hash,
                                |p| {
                                p.update_v2_reserves(r0, r1);
                                },
                            ) {
                                updated += 1;
                            } else {
                                stale_write_skipped += 1;
                            }
                        } else { failed += 1; }
                    }
                    _ => { failed += 1; }
                }
                continue;
            }
            if *kind == KIND_CURVE_V2 {
                let first = current_idx;
                current_idx += *call_count;
                let Some(pool) = self.state.get_pool_by_id(id) else {
                    failed += 1;
                    continue;
                };
                let PoolVariant::CurveV2(curve) = &pool.variant else {
                    failed += 1;
                    continue;
                };
                let coin_count = curve.coins.len();
                if !(2..=3).contains(&coin_count) || *call_count != coin_count * 2 - 1 {
                    failed += 1;
                    continue;
                }
                let mut balances = Vec::with_capacity(coin_count);
                let mut valid = true;
                for offset in 0..coin_count {
                    match results.get(first + offset).and_then(|result| result.as_ref()) {
                        Some(data) if data.len() >= 32 => {
                            match U256::from_be_slice(&data[..32]).try_into() {
                                Ok(balance) => balances.push(balance),
                                Err(_) => {
                                    valid = false;
                                    break;
                                }
                            }
                        }
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                }
                let mut price_scale = Vec::with_capacity(coin_count - 1);
                if valid {
                    for offset in 0..(coin_count - 1) {
                        match results
                            .get(first + coin_count + offset)
                            .and_then(|result| result.as_ref())
                        {
                            Some(data) if data.len() >= 32 => {
                                price_scale.push(U256::from_be_slice(&data[..32]));
                            }
                            _ => {
                                valid = false;
                                break;
                            }
                        }
                    }
                }
                if !valid
                    || balances.iter().any(|balance| *balance == 0)
                    || price_scale.iter().any(|scale| scale.is_zero())
                {
                    failed += 1;
                    continue;
                }
                if self.state.update_pool_from_snapshot(*id, current_block, block_hash, |pool| {
                    if let PoolVariant::CurveV2(curve) = &mut pool.variant {
                        curve.balances = balances;
                        // This legacy field contains price_scale used by the quote,
                        // not the separately evolving on-chain price_oracle.
                        curve.price_oracle = price_scale;
                    }
                }) {
                    updated += 1;
                    curve_updated += 1;
                } else {
                    stale_write_skipped += 1;
                }
                continue;
            }
            let is_v4 = *kind == KIND_V4;
            if is_v4 {
                let slot0_idx = current_idx;
                let liq_idx = current_idx + 1;
                current_idx += 2;

                let (sqrt_price_x96, tick) = match results.get(slot0_idx).and_then(|r| r.as_ref()) {
                    Some(data) if data.len() >= 64 => {
                        let sqrt_p = U256::from_be_slice(&data[0..32]);
                        let tick = parse_i32_from_slot(&data[32..64]);
                        (sqrt_p, tick)
                    }
                    _ => { failed += 1; continue; }
                };

                let liquidity = match results.get(liq_idx).and_then(|r| r.as_ref()) {
                    Some(data) if data.len() >= 32 => parse_u128_from_slot(&data[0..32]),
                    _ => { failed += 1; continue; }
                };

                if self.state.update_pool_from_snapshot(
                    *id,
                    current_block,
                    block_hash,
                    |p| p.update_v4_state(sqrt_price_x96, liquidity, tick),
                ) {
                    updated += 1;
                } else {
                    stale_write_skipped += 1;
                }
            } else {
                let slot0_idx = current_idx;
                let liq_idx = current_idx + 1;
                let r0_idx = current_idx + 2;
                let r1_idx = current_idx + 3;
                current_idx += 4;

                let (sqrt_price_x96, tick) = match results.get(slot0_idx).and_then(|r| r.as_ref()) {
                    Some(data) if data.len() >= 64 => {
                        let sqrt_p = U256::from_be_slice(&data[0..32]);
                        let tick = parse_i32_from_slot(&data[32..64]);
                        (sqrt_p, tick)
                    }
                    _ => { failed += 1; continue; }
                };

                let liquidity = match results.get(liq_idx).and_then(|r| r.as_ref()) {
                    Some(data) if data.len() >= 32 => parse_u128_from_slot(&data[0..32]),
                    _ => { failed += 1; continue; }
                };

                let real_r0: Option<u128> = results.get(r0_idx)
                    .and_then(|r| r.as_ref())
                    .filter(|d| d.len() >= 32)
                    .and_then(|d| U256::from_be_slice(&d[..32]).try_into().ok());

                let real_r1: Option<u128> = results.get(r1_idx)
                    .and_then(|r| r.as_ref())
                    .filter(|d| d.len() >= 32)
                    .and_then(|d| U256::from_be_slice(&d[..32]).try_into().ok());

                if self.state.update_pool_from_snapshot(
                    *id,
                    current_block,
                    block_hash,
                    |p| {
                    p.update_v3_state(sqrt_price_x96, liquidity, tick);
                    if let PoolVariant::UniswapV3(ref mut v3) = p.variant {
                        v3.real_reserve0 = real_r0;
                        v3.real_reserve1 = real_r1;
                    }
                    },
                ) {
                    updated += 1;
                } else {
                    stale_write_skipped += 1;
                }
            }
        }

        if !curve_pools.is_empty() {
            info!(
                "[CURVEV2-REFRESH] block={} selected={} updated={} not_updated={}",
                current_block,
                curve_pools.len(),
                curve_updated,
                curve_pools.len().saturating_sub(curve_updated),
            );
        }

        if stale_write_skipped > 0 {
            info!(
                "[DEXREFRESH-STALE-GUARD] block={} skipped_newer_pool_states={}",
                current_block, stale_write_skipped
            );
        }

        (updated, failed)
    }

    /// Fetch nearby initialized ticks (tickBitmap → ticks().liquidityNet) for V3 pools and
    /// store them in pool.ticks → activates EXACT v3_exact pricing (vs single-tick approx).
    /// Batched into 2 multicalls (bitmaps, then ticks) for the whole set. Bound the input set.
    pub async fn refresh_v3_ticks(
        &self,
        ids: &[B256],
        current_block: u64,
        block_id: BlockId,
        block_hash: B256,
    ) -> usize {
        use std::collections::{HashMap, HashSet};
        let canonical = match self
            .provider
            .get_block_by_number(alloy::rpc::types::BlockNumberOrTag::Number(current_block))
            .await
        {
            Ok(Some(block)) if block.header.hash == block_hash => true,
            Ok(Some(block)) => {
                warn!(
                    "[DEXREFRESH-TICKS-CANONICAL-GUARD] block={} requested_hash={:#x} canonical_hash={:#x}; discarding tick snapshot",
                    current_block,
                    block_hash,
                    block.header.hash
                );
                false
            }
            Ok(None) => {
                warn!(
                    "[DEXREFRESH-TICKS-CANONICAL-GUARD] block={} requested_hash={:#x}; canonical header unavailable",
                    current_block,
                    block_hash
                );
                false
            }
            Err(error) => {
                warn!(
                    "[DEXREFRESH-TICKS-CANONICAL-GUARD] block={} requested_hash={:#x}; canonical header lookup failed: {}",
                    current_block,
                    block_hash,
                    error
                );
                false
            }
        };
        if !canonical {
            return 0;
        }
        fn spacing_for_fee(fee: u32) -> i32 { match fee { 100 => 1, 500 => 10, 3000 => 60, 10000 => 200, _ => 60 } }
        fn enc_signed(sel: [u8; 4], arg: i32) -> Bytes {
            let mut v = vec![0u8; 36];
            v[..4].copy_from_slice(&sel);
            if arg < 0 { for b in v[4..28].iter_mut() { *b = 0xff; } }
            v[28..36].copy_from_slice(&(arg as i64).to_be_bytes());
            Bytes::from(v)
        }
        const WORDS: i32 = 1;
        const DEMAND_WORD_BATCH: i32 = 8;
        const MAX_DEMAND_EXTRA_WORDS: i32 = 64;
        let max_ticks_per_pool = if self.low_rate_rpc { 8 } else { 256 };
        let mut bm_calls: Vec<(Address, Bytes)> = Vec::new();
        let mut bm_desc: Vec<(B256, Address, i32, i32)> = Vec::new();
        let mut pool_context: HashMap<B256, (Address, i32, i32, i32, bool, bool, bool, bool)> =
            HashMap::new();
        for id in ids {
            let Some(e) = self.state.pools.get(id) else { continue };
            let (addr, fee, tick) = match &e.value().variant {
                PoolVariant::UniswapV3(v3) => (e.value().address, v3.fee, v3.tick),
                _ => continue,
            };
            let spacing = spacing_for_fee(fee);
            let compressed = if tick < 0 && tick % spacing != 0 { tick / spacing - 1 } else { tick / spacing };
            let cur_word = compressed >> 8;
            let (
                demand_zero_for_one,
                demand_one_for_zero,
                deep_zero_for_one,
                deep_one_for_zero,
            ) = self
                .state
                .v3_tick_refresh_directions(*id, current_block);
            pool_context.insert(
                *id,
                (
                    addr,
                    spacing,
                    tick,
                    cur_word,
                    demand_zero_for_one,
                    demand_one_for_zero,
                    deep_zero_for_one,
                    deep_one_for_zero,
                ),
            );
            for w in (cur_word - WORDS)..=(cur_word + WORDS) {
                bm_calls.push((addr, enc_signed([0x53, 0x39, 0xc2, 0x96], w)));
                bm_desc.push((*id, addr, spacing, w));
            }
        }
        if bm_calls.is_empty() { return 0; }
        let bm_res = self
            .multicall
            .execute_batch_at(bm_calls, block_id)
            .await;
        let mut cand: HashMap<B256, (Address, i32, Vec<i32>)> = HashMap::new();
        // Retain per-pool bitmap read outcomes so an empty tick vector can be
        // distinguished from a pool that was not refreshed at this parent.
        let mut bitmap_reads: HashMap<B256, (usize, usize, Option<i32>, Option<i32>)> =
            HashMap::new();
        let append_bitmap_results = |descriptors: &[(B256, Address, i32, i32)],
                                     results: &[Option<Bytes>],
                                     candidates: &mut HashMap<B256, (Address, i32, Vec<i32>)>,
                                     read_counts: &mut HashMap<
                                         B256,
                                         (usize, usize, Option<i32>, Option<i32>),
                                     >| {
            for (i, (id, addr, spacing, word)) in descriptors.iter().enumerate() {
                let counts = read_counts.entry(*id).or_insert((0, 0, None, None));
                counts.0 = counts.0.saturating_add(1);
                let Some(Some(data)) = results.get(i) else { continue };
                if data.len() < 32 { continue; }
                counts.1 = counts.1.saturating_add(1);
                counts.2 = Some(counts.2.map(|min| min.min(*word)).unwrap_or(*word));
                counts.3 = Some(counts.3.map(|max| max.max(*word)).unwrap_or(*word));
                let bits = U256::from_be_slice(&data[0..32]);
                if bits.is_zero() { continue; }
                let Some((_, _, center_tick, _, _, _, _, _)) = pool_context.get(id) else {
                    continue;
                };
                let entry = candidates
                    .entry(*id)
                    .or_insert((*addr, *center_tick, Vec::new()));
                for bit in 0..256u32 {
                    if (bits >> bit) & U256::from(1u8) == U256::from(1u8) {
                        entry
                            .2
                            .push((((*word as i64) * 256 + bit as i64) as i32) * spacing);
                    }
                }
            }
        };
        append_bitmap_results(&bm_desc, &bm_res, &mut cand, &mut bitmap_reads);

        // The normal background pass covers three words around slot0. A
        // route-specific quote failure records its swap direction. Empty tick
        // windows expand until the nearest initialized tick is found; a failed
        // exact walk with an existing window expands toward as many as the
        // bounded per-pool tick limit. This keeps incomplete windows fail-closed.
        let demanded_pool_count = pool_context
            .values()
            .filter(|(_, _, _, _, zero_for_one, one_for_zero, _, _)| {
                *zero_for_one || *one_for_zero
            })
            .count();
        let mut expanded_bitmap_calls = 0usize;
        let mut extra_word_offset = WORDS + 1;
        while extra_word_offset <= MAX_DEMAND_EXTRA_WORDS + WORDS {
            let mut extra_calls: Vec<(Address, Bytes)> = Vec::new();
            let mut extra_desc: Vec<(B256, Address, i32, i32)> = Vec::new();
            for (id, context) in &pool_context {
                let (
                    addr,
                    spacing,
                    center_tick,
                    current_word,
                    demand_zero_for_one,
                    demand_one_for_zero,
                    deep_zero_for_one,
                    deep_one_for_zero,
                ) = *context;
                let ticks = cand
                    .get(id)
                    .map(|(_, _, ticks)| ticks.as_slice())
                    .unwrap_or(&[]);
                let lower_tick_count = ticks.iter().filter(|tick| **tick < center_tick).count();
                let upper_tick_count = ticks.iter().filter(|tick| **tick > center_tick).count();
                for (requested, expand_past_nearest, directional_tick_count, zero_for_one) in [
                    (
                        demand_zero_for_one,
                        deep_zero_for_one,
                        lower_tick_count,
                        true,
                    ),
                    (
                        demand_one_for_zero,
                        deep_one_for_zero,
                        upper_tick_count,
                        false,
                    ),
                ] {
                    let direction_complete = if expand_past_nearest {
                        directional_tick_count >= max_ticks_per_pool
                    } else {
                        directional_tick_count > 0
                    };
                    if !requested || direction_complete { continue; }
                    let end_offset = (extra_word_offset + DEMAND_WORD_BATCH - 1)
                        .min(MAX_DEMAND_EXTRA_WORDS + WORDS);
                    for offset in extra_word_offset..=end_offset {
                        let word = if zero_for_one {
                            current_word - offset
                        } else {
                            current_word + offset
                        };
                        extra_calls.push((addr, enc_signed([0x53, 0x39, 0xc2, 0x96], word)));
                        extra_desc.push((*id, addr, spacing, word));
                    }
                }
            }
            if extra_calls.is_empty() { break; }
            expanded_bitmap_calls = expanded_bitmap_calls.saturating_add(extra_calls.len());
            let extra_results = self
                .multicall
                .execute_batch_at(extra_calls, block_id)
                .await;
            append_bitmap_results(
                &extra_desc,
                &extra_results,
                &mut cand,
                &mut bitmap_reads,
            );
            extra_word_offset += DEMAND_WORD_BATCH;
        }
        if expanded_bitmap_calls > 0 {
            info!(
                "[DEXREFRESH-TICKS-EXPANDED] block={} block_hash={:#x} demanded_pools={} additional_bitmap_words={} max_words_per_direction={}",
                current_block,
                block_hash,
                demanded_pool_count,
                expanded_bitmap_calls,
                MAX_DEMAND_EXTRA_WORDS,
            );
        }
        let mut tk_calls: Vec<(Address, Bytes)> = Vec::new();
        let mut tk_desc: Vec<(B256, i32)> = Vec::new();
        for (id, (addr, center_tick, ticks)) in cand.iter_mut() {
            let (deep_zero_for_one, deep_one_for_zero) = pool_context
                .get(id)
                .map(|context| (context.6, context.7))
                .unwrap_or((false, false));
            ticks.sort_unstable_by_key(|tick| {
                let deep_direction_tick = (*tick < *center_tick && deep_zero_for_one)
                    || (*tick > *center_tick && deep_one_for_zero);
                (!deep_direction_tick, tick.abs_diff(*center_tick))
            });
            ticks.dedup();
            ticks.truncate(max_ticks_per_pool);
            ticks.sort_unstable();
            for t in ticks.iter() {
                tk_calls.push((*addr, enc_signed([0xf3, 0x0d, 0xba, 0x93], *t)));
                tk_desc.push((*id, *t));
            }
        }
        if tk_calls.is_empty() {
            for id in ids {
                let Some((addr, _, _, _, _, _, _, _)) = pool_context.get(id) else {
                    continue;
                };
                let (requested, succeeded, min_word, max_word) =
                    bitmap_reads.get(id).copied().unwrap_or_default();
                let stored_ticks = self
                    .state
                    .pools
                    .get(id)
                    .and_then(|entry| match &entry.value().variant {
                        PoolVariant::UniswapV3(v3) => Some(v3.ticks.len()),
                        _ => None,
                    })
                    .unwrap_or_default();
                let word_range = match (min_word, max_word) {
                    (Some(min), Some(max)) => format!("{}..{}", min, max),
                    _ => "none".to_owned(),
                };
                info!(
                    "[DEXREFRESH-TICK-POOL] block={} block_hash={:#x} pool={:#x} selected=true bitmap_words={} bitmap_words_ok={} bitmap_word_range={} bitmap_complete={} tick_candidates=0 tick_reads=0 tick_reads_ok=0 committed=false stored_ticks={}",
                    current_block,
                    block_hash,
                    addr,
                    requested,
                    succeeded,
                    word_range,
                    requested > 0 && requested == succeeded,
                    stored_ticks,
                );
            }
            return 0;
        }
        let tk_res = self
            .multicall
            .execute_batch_at(tk_calls, block_id)
            .await;
        let mut by_pool: HashMap<B256, Vec<(i32, i128)>> = HashMap::new();
        let mut tick_reads: HashMap<B256, (usize, usize)> = HashMap::new();
        let mask = (U256::from(1u8) << 128usize) - U256::from(1u8);
        for (i, (id, t)) in tk_desc.iter().enumerate() {
            let counts = tick_reads.entry(*id).or_insert((0, 0));
            counts.0 = counts.0.saturating_add(1);
            let Some(Some(data)) = tk_res.get(i) else { continue };
            if data.len() < 64 { continue; }
            counts.1 = counts.1.saturating_add(1);
            let net = (U256::from_be_slice(&data[32..64]) & mask).to::<u128>() as i128;
            by_pool.entry(*id).or_default().push((*t, net));
        }
        let canonical_before_commit = match self
            .provider
            .get_block_by_number(alloy::rpc::types::BlockNumberOrTag::Number(current_block))
            .await
        {
            Ok(Some(block)) if block.header.hash == block_hash => true,
            Ok(Some(block)) => {
                warn!(
                    "[DEXREFRESH-TICKS-CANONICAL-GUARD] block={} requested_hash={:#x} canonical_hash={:#x}; discarding completed tick batch",
                    current_block,
                    block_hash,
                    block.header.hash
                );
                false
            }
            Ok(None) => {
                warn!(
                    "[DEXREFRESH-TICKS-CANONICAL-GUARD] block={} requested_hash={:#x}; canonical header unavailable before commit",
                    current_block,
                    block_hash
                );
                false
            }
            Err(error) => {
                warn!(
                    "[DEXREFRESH-TICKS-CANONICAL-GUARD] block={} requested_hash={:#x}; final canonical lookup failed: {}",
                    current_block,
                    block_hash,
                    error
                );
                false
            }
        };
        if !canonical_before_commit {
            return 0;
        }

        let mut updated = 0usize;
        let mut committed_pools = HashSet::new();
        for (id, mut ticks) in by_pool {
            ticks.sort_by_key(|x| x.0);
            if self.state.update_pool_from_snapshot(id, current_block, block_hash, |pool| {
                if let PoolVariant::UniswapV3(ref mut v3) = pool.variant {
                    v3.ticks = ticks;
                }
            }) {
                updated += 1;
                committed_pools.insert(id);
            }
        }
        for id in ids {
            let Some((addr, _, _, _, _, _, _, _)) = pool_context.get(id) else {
                continue;
            };
            let (bitmap_requested, bitmap_succeeded, min_word, max_word) =
                bitmap_reads.get(id).copied().unwrap_or_default();
            let (tick_requested, tick_succeeded) = tick_reads.get(id).copied().unwrap_or_default();
            let tick_candidates = cand
                .get(id)
                .map(|(_, _, ticks)| ticks.len())
                .unwrap_or_default();
            let stored_ticks = self
                .state
                .pools
                .get(id)
                .and_then(|entry| match &entry.value().variant {
                    PoolVariant::UniswapV3(v3) => Some(v3.ticks.len()),
                    _ => None,
                })
                .unwrap_or_default();
            let word_range = match (min_word, max_word) {
                (Some(min), Some(max)) => format!("{}..{}", min, max),
                _ => "none".to_owned(),
            };
            info!(
                "[DEXREFRESH-TICK-POOL] block={} block_hash={:#x} pool={:#x} selected=true bitmap_words={} bitmap_words_ok={} bitmap_word_range={} bitmap_complete={} tick_candidates={} tick_reads={} tick_reads_ok={} committed={} stored_ticks={}",
                current_block,
                block_hash,
                addr,
                bitmap_requested,
                bitmap_succeeded,
                word_range,
                bitmap_requested > 0 && bitmap_requested == bitmap_succeeded,
                tick_candidates,
                tick_requested,
                tick_succeeded,
                committed_pools.contains(id),
                stored_ticks,
            );
        }
        updated
    }
}

fn parse_i32_from_slot(data: &[u8]) -> i32 {
    if data.len() < 32 { return 0; }
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&data[28..32]);
    i32::from_be_bytes(bytes)
}

fn parse_u128_from_slot(data: &[u8]) -> u128 {
    if data.len() < 32 { return 0; }
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&data[16..32]);
    u128::from_be_bytes(bytes)
}
