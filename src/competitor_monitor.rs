//! Live competitor-arb monitor.
//!
//! Each block, scan receipts for transactions with >=2 recognized V2/V3/V4 swap pool IDs
//! and compare them against OUR live pool set. Other DEX event formats are outside this
//! monitor's denominator. Coverage does not establish that a transaction was profitable
//! or an arbitrage. The optional post-block evaluator is a current-state scan, not a replay
//! of the observed transaction.

use std::sync::Arc;
use alloy::providers::{Provider, RootProvider};
use alloy::transports::http::{Client, Http};
use alloy::primitives::{Address, B256, keccak256};
use alloy::rpc::types::eth::BlockNumberOrTag;
use std::time::Duration;
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::state::State;
use crate::state::ondemand::HydrationQueue;
use crate::state::pool::PoolVariant;

pub struct CompetitorMonitor {
    state: Arc<State>,
    provider: Arc<RootProvider>,
    v2_swap: B256,
    v3_swap: B256,
    v4_swap: B256,
    hydration: HydrationQueue,
    scan_in_flight: Arc<Semaphore>,
}

impl CompetitorMonitor {
    pub fn new(
        state: Arc<State>,
        provider: Arc<RootProvider>,
    ) -> Self {
        let hydration = HydrationQueue::new(provider.clone(), state.clone());
        Self {
            state,
            provider,
            // On-chain swap event topics (computed, not hardcoded).
            v2_swap: keccak256("Swap(address,uint256,uint256,uint256,uint256,address)"),
            v3_swap: keccak256("Swap(address,address,int256,int256,uint160,uint128,int24)"),
            v4_swap: keccak256("Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)"),
            hydration,
            scan_in_flight: Arc::new(Semaphore::new(1)),
        }
    }

    fn max_fresh_age(pool: &crate::state::pool::Pool) -> u64 {
        match &pool.variant {
            PoolVariant::UniswapV2(_) => 10,
            PoolVariant::UniswapV3(_) | PoolVariant::UniswapV4(_) => 50,
            _ => 10,
        }
    }

    /// Map a swap log to the pool id we'd key it by in state.pools: V2/V3 = pool address
    /// left-padded to B256; V4 = poolId (topic1). Returns None for non-swap logs.
    fn pool_id_of(&self, topic0: B256, addr: Address, topic1: Option<B256>) -> Option<B256> {
        if topic0 == self.v2_swap || topic0 == self.v3_swap {
            let mut b = [0u8; 32];
            b[12..32].copy_from_slice(addr.as_slice());
            Some(B256::from(b))
        } else if topic0 == self.v4_swap {
            topic1
        } else {
            None
        }
    }

    /// Scan one block (use a finalized block, e.g. head-1, so receipts exist).
    pub async fn scan_block(&self, block: u64) {
        let _scan_permit = match self.scan_in_flight.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                warn!(
                    "[COMPETITOR-MULTIPOOL] block={} skipped=scan_in_flight",
                    block
                );
                return;
            }
        };
        let receipts = match tokio::time::timeout(
            Duration::from_secs(8),
            self.provider
                .get_block_receipts(BlockNumberOrTag::Number(block).into()),
        )
        .await
        {
            Ok(Ok(Some(receipts))) => receipts,
            Ok(Ok(None)) => {
                warn!("[COMPETITOR-MULTIPOOL] block={} skipped=receipts_unavailable", block);
                return;
            }
            Ok(Err(_)) => {
                warn!("[COMPETITOR-MULTIPOOL] block={} skipped=rpc_error", block);
                return;
            }
            Err(_) => {
                warn!("[COMPETITOR-MULTIPOOL] block={} skipped=rpc_timeout timeout_ms=8000", block);
                return;
            }
        };

        let mut multi_pool_txs = 0usize;
        let mut total_pools = 0usize;
        let mut tracked_pools = 0usize;
        let mut fresh_pools = 0usize;
        let mut fully_covered_txs = 0usize;
        let mut fresh_covered_txs = 0usize;
        let mut examples: Vec<(B256, usize, usize, usize, Address)> = Vec::new();
        let mut missing_pool_addresses = std::collections::HashSet::new();
        let mut missing_v4_pool_ids = std::collections::HashSet::new();
        let current_block = self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed).max(block);
        for rcpt in &receipts {
            let mut ids: Vec<B256> = Vec::new();
            for log in rcpt.inner.logs() {
                let topic0 = match log.topics().first() { Some(t) => *t, None => continue };
                let topic1 = log.topics().get(1).copied();
                if let Some(id) = self.pool_id_of(topic0, log.address(), topic1) {
                    if !ids.contains(&id) { ids.push(id); }
                    if !self.state.pools.contains_key(&id) {
                        if topic0 == self.v2_swap || topic0 == self.v3_swap {
                            // Record every unknown V2/V3 swap pool, including pools
                            // used by single-pool swaps. They still matter to the
                            // searchable universe even when the tx is not multi-hop.
                            missing_pool_addresses.insert(log.address());
                        } else if topic0 == self.v4_swap {
                            // A V4 swap log exposes poolId, not the PoolKey. It cannot
                            // be hydrated as if the PoolManager were the pool address.
                            missing_v4_pool_ids.insert(id);
                        }
                    }
                }
            }
            if ids.len() < 2 { continue; }
            multi_pool_txs += 1;
            let have = ids.iter().filter(|i| self.state.pools.contains_key(*i)).count();
            let fresh = ids.iter().filter(|id| {
                self.state.get_pool_by_id(id).map(|pool| {
                    pool.last_updated_block > 0
                        && current_block.saturating_sub(pool.last_updated_block) <= Self::max_fresh_age(&pool)
                }).unwrap_or(false)
            }).count();
            total_pools += ids.len();
            tracked_pools += have;
            fresh_pools += fresh;
            // FEEDBACK LOOP: mark every arb pool we track as priority → it refreshes every
            // block → stays fresh → our finder can see STANDING arbs on it. Replay proved
            // we miss standing arbs on pools we HAVE but don't keep fresh (stale → gated).
            // This keeps exactly the pools where money is made fresh, bounded to active ones.
            for id in &ids {
                if self.state.pools.contains_key(id) { self.state.mark_priority_pool(*id); }
            }
            if have == ids.len() {
                fully_covered_txs += 1;
            }
            if fresh == ids.len() {
                fresh_covered_txs += 1;
            }
            if examples.len() < 4 {
                examples.push((rcpt.transaction_hash, ids.len(), have, fresh, rcpt.from));
            }
        }

        if multi_pool_txs > 0 {
            let pct = 100 * tracked_pools / total_pools.max(1);
            let fresh_pct = 100 * fresh_pools / total_pools.max(1);
            info!(
                "[COMPETITOR-MULTIPOOL] block={} recognized_multi_pool_swap_txs={} recognized_pools_touched={} known={} ({}%) fresh={} ({}%) stale_or_missing={} fully_known_txs={}/{} fully_fresh_txs={}/{}",
                block,
                multi_pool_txs,
                total_pools,
                tracked_pools,
                pct,
                fresh_pools,
                fresh_pct,
                total_pools.saturating_sub(fresh_pools),
                fully_covered_txs,
                multi_pool_txs,
                fresh_covered_txs,
                multi_pool_txs,
            );
            for (tx, hops, have, fresh, from) in &examples {
                info!("  [COMPETITOR-MULTIPOOL] tx={:?} from={:?} pools={} known={} fresh={} (profitability unclassified)", tx, from, hops, have, fresh);
            }
        }

        // Do not discard the rest of a block's discoveries after a per-block
        // allowance. HydrationQueue deduplicates addresses and runs at the
        // configured RPC concurrency; successfully hydrated pools are persisted
        // by State::register_discovered_pool for later restarts.
        let mut missing: Vec<Address> = missing_pool_addresses.into_iter().collect();
        missing.sort_unstable();
        let discovered = missing.len();
        let queued = missing.into_iter()
            .filter(|pool| self.hydration.enqueue_pool(*pool, "landed_competitor_swap"))
            .count();
        let mut missing_v4: Vec<B256> = missing_v4_pool_ids.into_iter().collect();
        missing_v4.sort_unstable();
        let unknown_v4 = missing_v4.len();
        let v4_queued = missing_v4
            .into_iter()
            .filter(|pool_id| {
                self.hydration
                    .enqueue_v4_pool_id(*pool_id, "landed_competitor_v4_swap")
            })
            .count();
        if discovered > 0 || unknown_v4 > 0 {
            info!(
                "[COMPETITOR-COVERAGE-GAPS] block={} unknown_v2v3_addresses={} hydration_queued={} unknown_v4_pool_ids={} v4_hydration_queued={} v4_resolution=on_demand_initialize_log_stateview",
                block, discovered, queued, unknown_v4, v4_queued
            );
        }
    }
}
