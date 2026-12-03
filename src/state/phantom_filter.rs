//! Phantom Arbitrage Elimination
//!
//! Prevents the bot from repeatedly submitting bundles for opportunities
//! that exist in stale local state but not on-chain.
//!
//! Key mechanisms:
//! 1. Route failure tracking - suppress routes that fail 2+ times consecutively
//! 2. Pool freshness filter - skip routes with stale pool data
//! 3. On-demand pool refresh - fetch fresh reserves after simulation failure

use alloy::primitives::{Address, U256};
use alloy::providers::RootProvider;
use alloy::sol;
use alloy::sol_types::SolCall;
use alloy::transports::http::{Client, Http};
use dashmap::DashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tracing::{debug, info, warn};

use crate::state::pool::PoolVariant;
use crate::state::State;

/// How many consecutive failures before suppressing a route
const PHANTOM_FAILURE_THRESHOLD: u32 = 4;

/// How many blocks to suppress a phantom route
const PHANTOM_SUPPRESSION_BLOCKS: u64 = 5;
/// Hard suppression window for repeatedly failing routes (after fallback attempts)
const PHANTOM_HARD_SUPPRESSION_BLOCKS: u64 = 15;

/// STEP 2 (REFINED): Moderate pool freshness validation (<2 blocks old)
/// Previous value: 10 blocks (too lenient - allowed stale reserves)
/// Refined from 0 blocks (too strict - filtered too many opportunities)
/// Current value: 2 blocks (balanced approach)
/// - Allows small block-level variance from normal chain activity
/// - Still filters pools updated 3+ blocks ago
/// - Better than 0, avoids over-filtering while maintaining freshness
/// Root cause: Pool reserves change within 100-200ms (1-2 mempool blocks)
/// Impact: Filters aged pools while keeping recent opportunities
const MAX_POOL_STALENESS_BLOCKS: u64 = 2;

// Uniswap V2 getReserves() call
sol! {
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
}

// Uniswap V3 slot0() call
sol! {
    function slot0() external view returns (
        uint160 sqrtPriceX96,
        int24 tick,
        uint16 observationIndex,
        uint16 observationCardinality,
        uint16 observationCardinalityNext,
        uint8 feeProtocol,
        bool unlocked
    );
    function liquidity() external view returns (uint128);
}

/// Route failure tracking entry
#[derive(Debug, Clone)]
struct RouteFailure {
    /// Number of consecutive failures
    fail_count: u32,
    /// Long-term failure pressure used for adaptive sizing
    adaptive_fail_score: u32,
    /// Block number of last failure
    last_failure_block: u64,
    /// Block number when suppression expires
    suppressed_until_block: u64,
}

/// Phantom Arbitrage Filter
pub struct PhantomFilter {
    /// Route hash -> failure tracking
    /// Key: hash of sorted pool addresses in the route
    route_failures: DashMap<u64, RouteFailure>,

    /// Telemetry counters
    pub routes_checked: AtomicU64,
    pub routes_suppressed: AtomicU64,
    pub pools_refreshed: AtomicU64,
    pub stale_pools_skipped: AtomicU64,
}

impl PhantomFilter {
    pub fn new() -> Self {
        Self {
            route_failures: DashMap::new(),
            routes_checked: AtomicU64::new(0),
            routes_suppressed: AtomicU64::new(0),
            pools_refreshed: AtomicU64::new(0),
            stale_pools_skipped: AtomicU64::new(0),
        }
    }

    /// Compute a hash for a route (set of pool addresses)
    fn route_hash(pools: &[Address]) -> u64 {
        let mut sorted: Vec<Address> = pools.to_vec();
        sorted.sort();
        let mut hasher = DefaultHasher::new();
        for addr in sorted {
            addr.hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Check if a route should be suppressed due to phantom failures
    /// Returns (is_suppressed, fail_count)
    pub fn should_suppress_route(&self, pools: &[Address], current_block: u64) -> (bool, u32) {
        self.routes_checked.fetch_add(1, Ordering::Relaxed);

        let hash = Self::route_hash(pools);

        if let Some(entry) = self.route_failures.get(&hash) {
            // Check if suppression is still active
            if current_block < entry.suppressed_until_block {
                self.routes_suppressed.fetch_add(1, Ordering::Relaxed);
                warn!("[PHANTOM-SUPPRESS] route={:016x} suppressed until block {} (current={}, fail_count={})",
                    hash, entry.suppressed_until_block, current_block, entry.fail_count);
                return (true, entry.fail_count.max(entry.adaptive_fail_score));
            }
            // Suppression expired, check if we should re-suppress
            if entry.fail_count >= PHANTOM_FAILURE_THRESHOLD {
                // Still has high failure count but suppression expired
                // Allow one more try
                return (false, entry.fail_count.max(entry.adaptive_fail_score));
            }
        }

        (false, 0)
    }

    /// Record a simulation failure for a route
    /// Returns true if the route should now be suppressed
    pub fn record_failure(&self, pools: &[Address], current_block: u64) -> bool {
        let hash = Self::route_hash(pools);

        let mut entry = self.route_failures.entry(hash).or_insert(RouteFailure {
            fail_count: 0,
            adaptive_fail_score: 0,
            last_failure_block: 0,
            suppressed_until_block: 0,
        });

        // Check if this is a consecutive failure (within 2 blocks of last failure)
        let is_consecutive = current_block <= entry.last_failure_block + 2;

        // Keep a longer-memory pressure score for sizing decisions.
        // This decays slowly across time and rises quickly on repeat failures.
        let adaptive_recent = current_block <= entry.last_failure_block + 8;
        if adaptive_recent {
            entry.adaptive_fail_score = entry.adaptive_fail_score.saturating_add(1).min(12);
        } else {
            let decayed = ((entry.adaptive_fail_score as f64) * 0.85).round() as u32;
            entry.adaptive_fail_score = decayed.saturating_add(1).clamp(1, 12);
        }

        if is_consecutive {
            entry.fail_count += 1;
        } else {
            // Non-consecutive failure - reset counter
            entry.fail_count = 1;
        }

        entry.last_failure_block = current_block;

        // If threshold reached, set suppression
        if entry.fail_count >= PHANTOM_FAILURE_THRESHOLD {
            entry.suppressed_until_block = current_block + PHANTOM_SUPPRESSION_BLOCKS;
            warn!("[PHANTOM-SUPPRESS] route={:016x} reached {} failures — suppressing for {} blocks (until block {})",
                hash, entry.fail_count, PHANTOM_SUPPRESSION_BLOCKS, entry.suppressed_until_block);
            return true;
        }

        debug!("[PHANTOM-TRACK] route={:016x} failure #{} at block {} (consecutive={})",
            hash, entry.fail_count, current_block, is_consecutive);
        false
    }

    /// Record a hard failure for a route and force immediate suppression.
    /// Used when a route fails even after executor-side fallbacks (e.g. profit_fail after retry).
    pub fn record_hard_failure(&self, pools: &[Address], current_block: u64, reason: &str) -> bool {
        let hash = Self::route_hash(pools);

        let mut entry = self.route_failures.entry(hash).or_insert(RouteFailure {
            fail_count: 0,
            adaptive_fail_score: 0,
            last_failure_block: 0,
            suppressed_until_block: 0,
        });

        entry.fail_count = entry
            .fail_count
            .saturating_add(1)
            .max(PHANTOM_FAILURE_THRESHOLD + 1);
        entry.adaptive_fail_score = entry.adaptive_fail_score.max(entry.fail_count).min(12);
        entry.last_failure_block = current_block;
        entry.suppressed_until_block = current_block + PHANTOM_HARD_SUPPRESSION_BLOCKS;

        warn!(
            "[PHANTOM-HARD-SUPPRESS] route={:016x} reason={} fail_count={} suppressing {} blocks (until block {})",
            hash,
            reason,
            entry.fail_count,
            PHANTOM_HARD_SUPPRESSION_BLOCKS,
            entry.suppressed_until_block
        );
        true
    }

    /// Record a simulation success for a route (clears failure tracking)
    pub fn record_success(&self, pools: &[Address]) {
        let hash = Self::route_hash(pools);
        self.route_failures.remove(&hash);
        debug!("[PHANTOM-CLEAR] route={:016x} succeeded — cleared failure tracking", hash);
    }

    /// Check if pools in a route have fresh state
    /// Only checks addresses that are actual pools (ignores token addresses, helpers, etc.)
    /// Returns (all_fresh, stale_pool_addresses)
    pub fn check_pool_freshness(&self, pools: &[Address], state: &State, current_block: u64) -> (bool, Vec<Address>) {
        let mut stale_pools = Vec::new();
        let mut pools_checked = 0usize;

        for &pool_addr in pools {
            // Only check addresses that are actual pools in our state
            // Ignore token addresses, helper contracts, etc.
            if let Some(pool) = state.get_pool(&pool_addr) {
                pools_checked += 1;
                let age = current_block.saturating_sub(pool.last_updated_block);
                if age > MAX_POOL_STALENESS_BLOCKS {
                    stale_pools.push(pool_addr);
                    debug!("[STALE-POOL] pool={} last_update={} current={} age={} blocks",
                        pool_addr, pool.last_updated_block, current_block, age);
                }
            }
            // If address is not a pool (e.g., token or helper), skip it
        }

        if !stale_pools.is_empty() && pools_checked > 0 {
            self.stale_pools_skipped.fetch_add(stale_pools.len() as u64, Ordering::Relaxed);
            warn!("[STALE-POOL] {} of {} pools are stale (age > {} blocks): {:?}",
                stale_pools.len(), pools_checked, MAX_POOL_STALENESS_BLOCKS,
                stale_pools.iter().take(3).collect::<Vec<_>>());
        }

        // Only consider stale if we found actual pools AND some are stale
        (stale_pools.is_empty() || pools_checked == 0, stale_pools)
    }

    /// Refresh pool reserves on-chain after simulation failure
    /// This is called when eth_call returns SwapFailed()
    pub async fn refresh_pools_on_failure(
        &self,
        pools: &[Address],
        state: &State,
        provider: &Arc<RootProvider>,
        current_block: u64,
    ) {
        for &pool_addr in pools {
            if let Some(pool) = state.get_pool(&pool_addr) {
                match &pool.variant {
                    PoolVariant::UniswapV2(_) => {
                        if let Err(e) = self.refresh_v2_pool(pool_addr, state, provider, current_block).await {
                            debug!("[POOL-REFRESH] V2 pool {} refresh failed: {}", pool_addr, e);
                        }
                    }
                    PoolVariant::UniswapV3(_) => {
                        if let Err(e) = self.refresh_v3_pool(pool_addr, state, provider, current_block).await {
                            debug!("[POOL-REFRESH] V3 pool {} refresh failed: {}", pool_addr, e);
                        }
                    }
                    _ => {
                        // Other pool types (Curve, Balancer, etc.) — skip for now
                        debug!("[POOL-REFRESH] Skipping non-V2/V3 pool {}", pool_addr);
                    }
                }
            }
        }
    }

    /// Refresh a V2 pool's reserves from on-chain
    async fn refresh_v2_pool(
        &self,
        pool_addr: Address,
        state: &State,
        provider: &Arc<RootProvider>,
        current_block: u64,
    ) -> Result<(), String> {
        use alloy::providers::Provider;

        // Encode getReserves() call
        let calldata = getReservesCall {}.abi_encode();

        let tx = alloy::rpc::types::TransactionRequest::default()
            .to(pool_addr)
            .input(calldata.into());

        let result = provider.call(&tx).await
            .map_err(|e| format!("RPC call failed: {}", e))?;

        // Decode result
        if result.len() < 64 {
            return Err("Invalid getReserves response".to_string());
        }

        let reserve0 = U256::from_be_slice(&result[0..32]);
        let reserve1 = U256::from_be_slice(&result[32..64]);

        // Safe conversion (reserves are uint112, always fit in u128)
        let r0: u128 = reserve0.try_into().unwrap_or(0);
        let r1: u128 = reserve1.try_into().unwrap_or(0);

        // Update state
        if let Some(mut pool) = state.pools.get_mut(&pool_addr) {
            pool.update_v2_reserves(r0, r1, current_block);
            self.pools_refreshed.fetch_add(1, Ordering::Relaxed);
            info!("[POOL-REFRESH] V2 {} updated: r0={} r1={} block={}",
                pool_addr, r0, r1, current_block);
        }

        Ok(())
    }

    /// Refresh a V3 pool's state from on-chain
    async fn refresh_v3_pool(
        &self,
        pool_addr: Address,
        state: &State,
        provider: &Arc<RootProvider>,
        current_block: u64,
    ) -> Result<(), String> {
        use alloy::providers::Provider;

        // Call slot0()
        let slot0_data = slot0Call {}.abi_encode();
        let tx_slot0 = alloy::rpc::types::TransactionRequest::default()
            .to(pool_addr)
            .input(slot0_data.into());

        let result_slot0 = provider.call(&tx_slot0).await
            .map_err(|e| format!("slot0 RPC call failed: {}", e))?;

        if result_slot0.len() < 64 {
            return Err("Invalid slot0 response".to_string());
        }

        // Parse sqrtPriceX96 (first 32 bytes, but only uses 20 bytes for uint160)
        let sqrt_price_raw = U256::from_be_slice(&result_slot0[0..32]);
        // Parse tick (int24, in bytes 32-64, but actually packed differently)
        // tick is int24, stored in the next 32 bytes
        let tick_raw = i32::from_be_bytes([
            result_slot0[60], result_slot0[61], result_slot0[62], result_slot0[63]
        ]);
        // Sign extend from 24 bits
        let tick = if tick_raw & 0x800000 != 0 {
            tick_raw | !0xFFFFFF // sign extend negative
        } else {
            tick_raw & 0xFFFFFF
        };

        // Call liquidity()
        let liq_data = liquidityCall {}.abi_encode();
        let tx_liq = alloy::rpc::types::TransactionRequest::default()
            .to(pool_addr)
            .input(liq_data.into());

        let result_liq = provider.call(&tx_liq).await
            .map_err(|e| format!("liquidity RPC call failed: {}", e))?;

        if result_liq.len() < 32 {
            return Err("Invalid liquidity response".to_string());
        }

        let liquidity_raw = U256::from_be_slice(&result_liq[0..32]);
        let liquidity: u128 = liquidity_raw.try_into().unwrap_or(0);

        // Update state
        if let Some(mut pool) = state.pools.get_mut(&pool_addr) {
            pool.update_v3_state(sqrt_price_raw, liquidity, tick, current_block);
            self.pools_refreshed.fetch_add(1, Ordering::Relaxed);
            info!("[POOL-REFRESH] V3 {} updated: sqrtP={} liq={} tick={} block={}",
                pool_addr, sqrt_price_raw, liquidity, tick, current_block);
        }

        Ok(())
    }

    /// Log telemetry and reset counters
    pub fn log_telemetry(&self) -> (u64, u64, u64, u64) {
        let checked = self.routes_checked.swap(0, Ordering::Relaxed);
        let suppressed = self.routes_suppressed.swap(0, Ordering::Relaxed);
        let refreshed = self.pools_refreshed.swap(0, Ordering::Relaxed);
        let stale = self.stale_pools_skipped.swap(0, Ordering::Relaxed);

        if checked > 0 || suppressed > 0 || refreshed > 0 || stale > 0 {
            info!("[PHANTOM-TELEMETRY] routes_checked={} suppressed={} pools_refreshed={} stale_skipped={}",
                checked, suppressed, refreshed, stale);
        }

        (checked, suppressed, refreshed, stale)
    }

    /// Clean up old entries (call periodically)
    pub fn cleanup(&self, current_block: u64) {
        let cleanup_threshold = current_block.saturating_sub(100);
        self.route_failures.retain(|_, v| v.last_failure_block > cleanup_threshold);
    }
}

impl Default for PhantomFilter {
    fn default() -> Self {
        Self::new()
    }
}
