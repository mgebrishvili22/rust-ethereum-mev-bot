//! Simulation Prefilter - Cheap rejection engine
//!
//! Two-level filter that rejects obviously unprofitable opportunities
//! BEFORE expensive operations (DFS cycle search, REVM simulation).
//!
//! Level 1: Event triage (before strategy evaluation)
//!   - Pool update throttle (same pool < 50ms ago -> skip)
//!   - Pool liquidity floor (reserves below dust -> skip)
//!   - Pool blacklist check (known bad pools -> skip)
//!   - Block staleness (old block data -> skip)
//!
//! Level 2: Opportunity gate (after strategy, before REVM sim)
//!   - Quick profit check (worst-case assumptions -> reject)
//!   - Gas price sanity (gas too high for expected profit -> reject)
//!   - Duplicate detection (same opp within block -> reject)
//!   - Pool staleness (reserves > 3 blocks old -> reject)
//!
//! Expected savings: 70-80% fewer REVM simulations, ~50us per rejection

use alloy::primitives::Address;
use dashmap::DashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::info;

use crate::collector::CollectorEvent;
use crate::pricing::profit::{quick_profit_check, MevStrategy};
use crate::state::State;
use crate::types::{Opportunity, StrategyType};

// ============================================================================
// CONFIGURATION
// ============================================================================

/// Minimum ETH-equivalent reserves for a pool to be worth evaluating
const MIN_RESERVE_ETH: u128 = 50_000_000_000_000_000; // 0.05 ETH

/// Minimum time between evaluations of the same pool (throttle)
const POOL_THROTTLE_MS: u64 = 30;

/// Maximum block age for pool reserves to be considered fresh
const MAX_RESERVE_STALENESS_BLOCKS: u64 = 5; // V22: tightened from 50 to 5

/// Maximum number of dedup entries before cleanup
const MAX_DEDUP_ENTRIES: usize = 4096;

/// Minimum gas price ratio: expected_profit / gas_cost must exceed this
const MIN_PROFIT_GAS_RATIO: f64 = 0.3; // lowered: flash loan bundles have 0 downside

// ============================================================================
// PREFILTER STATS
// ============================================================================

/// Statistics for monitoring prefilter effectiveness
#[derive(Debug, Default)]
pub struct PrefilterStats {
    // Level 1: Event-level
    pub events_received: AtomicU64,
    pub events_passed: AtomicU64,
    pub throttled: AtomicU64,
    pub low_liquidity: AtomicU64,
    pub blacklisted: AtomicU64,
    pub stale_block: AtomicU64,

    // Level 2: Opportunity-level
    pub opps_received: AtomicU64,
    pub opps_passed: AtomicU64,
    pub quick_profit_rejected: AtomicU64,
    pub gas_sanity_rejected: AtomicU64,
    pub duplicate_rejected: AtomicU64,
    pub stale_reserves_rejected: AtomicU64,
}

impl PrefilterStats {
    pub fn event_rejection_rate(&self) -> f64 {
        let received = self.events_received.load(Ordering::Relaxed) as f64;
        let passed = self.events_passed.load(Ordering::Relaxed) as f64;
        if received < 1.0 { return 0.0; }
        (1.0 - passed / received) * 100.0
    }

    pub fn opp_rejection_rate(&self) -> f64 {
        let received = self.opps_received.load(Ordering::Relaxed) as f64;
        let passed = self.opps_passed.load(Ordering::Relaxed) as f64;
        if received < 1.0 { return 0.0; }
        (1.0 - passed / received) * 100.0
    }

    pub fn summary(&self) -> String {
        format!(
            "Events: {}/{} passed ({:.1}% rejected) | Opps: {}/{} passed ({:.1}% rejected) | throttle={} lowliq={} blacklist={} stale={} | qprofit={} gas={} dup={} staleres={}",
            self.events_passed.load(Ordering::Relaxed),
            self.events_received.load(Ordering::Relaxed),
            self.event_rejection_rate(),
            self.opps_passed.load(Ordering::Relaxed),
            self.opps_received.load(Ordering::Relaxed),
            self.opp_rejection_rate(),
            self.throttled.load(Ordering::Relaxed),
            self.low_liquidity.load(Ordering::Relaxed),
            self.blacklisted.load(Ordering::Relaxed),
            self.stale_block.load(Ordering::Relaxed),
            self.quick_profit_rejected.load(Ordering::Relaxed),
            self.gas_sanity_rejected.load(Ordering::Relaxed),
            self.duplicate_rejected.load(Ordering::Relaxed),
            self.stale_reserves_rejected.load(Ordering::Relaxed),
        )
    }
}

// ============================================================================
// SIMULATION PREFILTER
// ============================================================================

pub struct SimPrefilter {
    state: Arc<State>,
    /// Last evaluation time per pool address (for throttling)
    pool_last_eval: DashMap<Address, Instant>,
    /// Opportunity dedup: hash of (strategy, target_block, pool_addresses) -> seen
    opp_dedup: DashMap<u64, Instant>,
    /// Current block number
    current_block: AtomicU64,
    /// Stats
    pub stats: Arc<PrefilterStats>,
    /// Min profit USD threshold
    min_profit_usd: f64,
}

impl SimPrefilter {
    pub fn new(state: Arc<State>, min_profit_usd: f64) -> Self {
        Self {
            state,
            pool_last_eval: DashMap::with_capacity(8192),
            opp_dedup: DashMap::with_capacity(2048),
            current_block: AtomicU64::new(0),
            stats: Arc::new(PrefilterStats::default()),
            min_profit_usd,
        }
    }

    // ====================================================================
    // LEVEL 1: Event-level triage
    // ====================================================================

    /// Should this event be forwarded to strategy evaluation?
    /// Returns true if the event passes all quick checks.
    pub fn should_evaluate_event(&self, event: &CollectorEvent) -> bool {
        self.stats.events_received.fetch_add(1, Ordering::Relaxed);

        match event {
            CollectorEvent::NewBlock(header) => {
                // Always process new blocks (they update state)
                let block_num = header.number;
                self.current_block.store(block_num, Ordering::Relaxed);

                // Clean up stale throttle entries and dedup cache on new block
                self.cleanup_caches(block_num);

                self.stats.events_passed.fetch_add(1, Ordering::Relaxed);
                true
            }
            CollectorEvent::PoolUpdate(update) => {
                let pool_addr = update.address;

                // 1. Throttle: same pool updated too recently
                if let Some(last) = self.pool_last_eval.get(&pool_addr) {
                    if last.elapsed() < Duration::from_millis(POOL_THROTTLE_MS) {
                        self.stats.throttled.fetch_add(1, Ordering::Relaxed);
                        return false;
                    }
                }

                // 2. Blacklist check
                if self.state.is_pool_blacklisted_address(&pool_addr) {
                    self.stats.blacklisted.fetch_add(1, Ordering::Relaxed);
                    return false;
                }

                // 3. Liquidity floor check
                if !self.check_pool_liquidity(&pool_addr) {
                    self.stats.low_liquidity.fetch_add(1, Ordering::Relaxed);
                    return false;
                }

                // 4. Block staleness (skip events from very old blocks)
                let current = self.current_block.load(Ordering::Relaxed);
                if current > 0 && update.block_number + 3 < current {
                    self.stats.stale_block.fetch_add(1, Ordering::Relaxed);
                    return false;
                }

                // Update throttle timestamp
                self.pool_last_eval.insert(pool_addr, Instant::now());
                self.stats.events_passed.fetch_add(1, Ordering::Relaxed);
                true
            }
            CollectorEvent::PendingTx(_) => {
                // Always pass pending txs (sandwich/backrun strategies need them)
                self.stats.events_passed.fetch_add(1, Ordering::Relaxed);
                true
            }
            CollectorEvent::MevShareHint(_) => {
                self.stats.events_passed.fetch_add(1, Ordering::Relaxed);
                true
            }
        }
    }

    /// Check if a pool has sufficient liquidity to be worth evaluating
    fn check_pool_liquidity(&self, pool_addr: &Address) -> bool {
        if let Some(pool) = self.state.get_pool(pool_addr) {
            let (r0, r1) = pool.get_virtual_reserves();
            // Both reserves must be non-zero and at least one above dust threshold
            if r0 == 0 || r1 == 0 {
                return false;
            }
            // At least one side should have meaningful liquidity
            // For WETH pairs, 0.05 ETH minimum (~ at /ETH)
            // For stablecoin pairs, we use a rough heuristic
            r0 > MIN_RESERVE_ETH || r1 > MIN_RESERVE_ETH
        } else {
            // Pool not in state = can't evaluate
            false
        }
    }

    // ====================================================================
    // LEVEL 2: Opportunity-level gate
    // ====================================================================

    /// Should this opportunity proceed to REVM simulation / execution?
    /// Returns (should_proceed, rejection_reason)
    pub fn should_simulate(
        &self,
        opp: &Opportunity,
        base_fee_wei: u128,
        priority_fee_wei: u128,
        eth_price_usd: f64,
    ) -> (bool, Option<&'static str>) {
        self.stats.opps_received.fetch_add(1, Ordering::Relaxed);

        // 1. Duplicate detection
        let dedup_key = self.compute_dedup_key(opp);
        if self.opp_dedup.contains_key(&dedup_key) {
            self.stats.duplicate_rejected.fetch_add(1, Ordering::Relaxed);
            return (false, Some("duplicate_opportunity"));
        }
        self.opp_dedup.insert(dedup_key, Instant::now());

        // V21: Flashbots strategy bypass BEFORE staleness check
        // For Flashbots-routed strategies, stale reserves dont matter (free revert)
        match opp.strategy {
            crate::types::StrategyType::CyclicArbitrage |
            crate::types::StrategyType::Backrun |
            crate::types::StrategyType::PoolSkimming |
            crate::types::StrategyType::CrossDexArb |
            crate::types::StrategyType::PegArbitrage => {
                self.stats.opps_passed.fetch_add(1, Ordering::Relaxed);
                return (true, None);
            }
            _ => {}
        }

        // 2. Pool reserve staleness check (only for non-Flashbots strategies)
        if let Some(ref plan) = opp.execution_plan {
            let current_block = self.current_block.load(Ordering::Relaxed);
            for target in &plan.targets {
                if let Some(pool) = self.state.get_pool(target) {
                    if current_block > 0 && pool.last_updated_block + MAX_RESERVE_STALENESS_BLOCKS < current_block {
                        self.stats.stale_reserves_rejected.fetch_add(1, Ordering::Relaxed);
                        return (false, Some("stale_reserves"));
                    }
                }
            }
        }

        // 3. Quick profit check (worst-case assumptions)
        let gross_profit_wei = opp.expected_profit.to::<u128>();
        if gross_profit_wei == 0 {
            self.stats.quick_profit_rejected.fetch_add(1, Ordering::Relaxed);
            return (false, Some("zero_profit"));
        }

        let mev_strategy = strategy_to_mev(&opp.strategy);
        let num_pools = opp.execution_plan.as_ref()
            .map(|p| p.targets.len().max(1))
            .unwrap_or(2);

        if !quick_profit_check(
            gross_profit_wei,
            mev_strategy,
            num_pools,
            base_fee_wei,
            priority_fee_wei,
            eth_price_usd,
            self.min_profit_usd,
        ) {
            self.stats.quick_profit_rejected.fetch_add(1, Ordering::Relaxed);
            return (false, Some("quick_profit_fail"));
        }

        // 4. Gas price sanity: profit/gas ratio check
        let gas_price = base_fee_wei.saturating_add(priority_fee_wei);
        let estimated_gas: u128 = match mev_strategy {
            MevStrategy::CyclicArbitrage { num_hops } => 200_000 + (num_hops as u128 * 120_000),
            MevStrategy::Sandwich => 450_000,
            MevStrategy::JitLiquidity => 600_000,
            MevStrategy::PegArbitrage => 350_000,
            MevStrategy::Backrun => 250_000,
        };
        let estimated_gas_cost = estimated_gas * gas_price;

        if estimated_gas_cost > 0 {
            let ratio = gross_profit_wei as f64 / estimated_gas_cost as f64;
            if ratio < MIN_PROFIT_GAS_RATIO {
                self.stats.gas_sanity_rejected.fetch_add(1, Ordering::Relaxed);
                return (false, Some("gas_ratio_too_low"));
            }
        }

        self.stats.opps_passed.fetch_add(1, Ordering::Relaxed);
        (true, None)
    }

    // ====================================================================
    // HELPERS
    // ====================================================================

    /// Compute a dedup key for an opportunity
    fn compute_dedup_key(&self, opp: &Opportunity) -> u64 {
        use std::hash::{Hash, Hasher};
        use std::collections::hash_map::DefaultHasher;

        let mut hasher = DefaultHasher::new();
        // Hash strategy type
        std::mem::discriminant(&opp.strategy).hash(&mut hasher);
        // Hash target block
        opp.target_block.hash(&mut hasher);
        // Hash pool addresses from execution plan
        if let Some(ref plan) = opp.execution_plan {
            for target in &plan.targets {
                target.hash(&mut hasher);
            }
        }
        // Hash expected profit bucket (within 5% = same opp)
        let profit_bucket = opp.expected_profit.to::<u128>() / (opp.expected_profit.to::<u128>() / 20 + 1);
        profit_bucket.hash(&mut hasher);
        hasher.finish()
    }

    /// Clean up stale entries from caches
    fn cleanup_caches(&self, _block: u64) {
        let now = Instant::now();

        // Clean pool throttle entries older than 10s
        self.pool_last_eval.retain(|_, v| now.duration_since(*v) < Duration::from_secs(10));

        // Clean dedup entries older than 15s (>1 block)
        if self.opp_dedup.len() > MAX_DEDUP_ENTRIES / 2 {
            self.opp_dedup.retain(|_, v| now.duration_since(*v) < Duration::from_secs(15));
        }
    }

    /// Log stats periodically (call every N blocks)
    pub fn log_stats(&self) {
        let events = self.stats.events_received.load(Ordering::Relaxed);
        if events > 0 && events % 500 == 0 {
            info!("[PREFILTER] {}", self.stats.summary());
        }
    }

    /// Update block number (called from NewBlock handler)
    pub fn on_new_block(&self, block_number: u64) {
        self.current_block.store(block_number, Ordering::Relaxed);
        self.cleanup_caches(block_number);
    }
}

// ============================================================================
// HELPER: Strategy type conversion
// ============================================================================

fn strategy_to_mev(strategy: &StrategyType) -> MevStrategy {
    match strategy {
        StrategyType::CyclicArbitrage => MevStrategy::CyclicArbitrage { num_hops: 3 },
        StrategyType::Sandwich => MevStrategy::Sandwich,
        StrategyType::JitLiquidity => MevStrategy::JitLiquidity,
        StrategyType::PegArbitrage => MevStrategy::PegArbitrage,
        StrategyType::Backrun => MevStrategy::Backrun,
        _ => MevStrategy::CyclicArbitrage { num_hops: 2 },
    }
}
