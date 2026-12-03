//! Continuous Pool Refresher
//!
//! Periodically re-fetches on-chain reserves for ALL pool types via multicall.
//! Ensures pool state remains accurate even when WebSocket events are missed.
//! This is the critical data-accuracy layer: stale reserves -> wrong profit estimates -> gas_loss.

use alloy::primitives::{Address, Bytes, U256};
use alloy::providers::RootProvider;
use alloy::transports::http::{Client, Http};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tracing::{info, debug};

use crate::state::State;
use crate::state::pool::PoolVariant;
use crate::state::multicall::MulticallBatcher;

/// Continuous Pool Refresher - keeps ALL pool reserves fresh via periodic multicall
/// Runs every N blocks (configurable), preventing stale reserves from causing gas_loss rejections
pub struct ContinuousPoolRefresher {
    state: Arc<State>,
    multicall: MulticallBatcher,
    refresh_interval_blocks: u64,
    last_refresh_block: AtomicU64,
    refreshing: AtomicBool,
}

impl ContinuousPoolRefresher {
    pub fn new(
        state: Arc<State>,
        provider: Arc<RootProvider>,
        interval_blocks: u64,
    ) -> Self {
        Self {
            state,
            multicall: MulticallBatcher::new(provider),
            refresh_interval_blocks: interval_blocks,
            last_refresh_block: AtomicU64::new(0),
            refreshing: AtomicBool::new(false),
        }
    }

    /// Check if enough blocks have elapsed since last refresh
    pub fn should_refresh(&self, current_block: u64) -> bool {
        let last = self.last_refresh_block.load(Ordering::Relaxed);
        current_block >= last + self.refresh_interval_blocks
    }

    /// Called on every NewBlock; only actually refreshes every N blocks
    /// Uses CAS to prevent concurrent refresh storms
    pub async fn maybe_refresh(&self, current_block: u64) {
        if !self.should_refresh(current_block) {
            return;
        }
        // Prevent concurrent refreshes (multiple NewBlock events in quick succession)
        if self.refreshing.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        self.refresh_all(current_block).await;
        self.refreshing.store(false, Ordering::SeqCst);
    }

    /// Public API: Force refresh all pools (used by Main event loop for FIX #61)
    /// This ensures Flash Loan & Atomic Arb always have fresh pool state
    pub async fn refresh_all_pools(&self) -> anyhow::Result<()> {
        // Use current block from state's latest_block tracking
        let current_block = self.state.latest_block.load(Ordering::Relaxed);
        if current_block == 0 {
            return Ok(()); // Not synced yet
        }
        self.refresh_all(current_block).await;
        Ok(())
    }

    /// Force refresh all pool types
    async fn refresh_all(&self, current_block: u64) {
        let start = std::time::Instant::now();

        let v2_updated = self.refresh_v2_pools(current_block).await;
        let v3_updated = self.refresh_v3_pools(current_block).await;

        let elapsed = start.elapsed();

        let v2_total = self.state.pools.iter()
            .filter(|p| matches!(p.variant, PoolVariant::UniswapV2(_)))
            .count();

        info!(
            "ðŸ”„ Continuous refresh @ block {}: {}/{} V2, {} V3 updated ({:.1}s)",
            current_block, v2_updated, v2_total, v3_updated, elapsed.as_secs_f64()
        );

        self.last_refresh_block.store(current_block, Ordering::Relaxed);
        // ðŸš" FIX #62: Rebuild pool_graph after refreshing reserves
        // Flash/Atomic strategies need up-to-date cross-DEX pool index for counterpart lookups
        // Without this, they can't find pools_for_pair() results even though pools exist
        let mut pg = self.state.pool_graph.write();
        pg.rebuild_from_pools(&self.state.pools, current_block);
        debug!(
            "[FIX #62] Pool graph rebuilt: {} tokens, {} pools",
            pg.token_count(),
            pg.pool_count()
        );
        drop(pg); // Release lock immediately
    }

    /// Refresh all V2 pools via getReserves() multicall
    async fn refresh_v2_pools(&self, current_block: u64) -> usize {
        let v2_pools: Vec<Address> = self.state.pools.iter()
            .filter(|p| matches!(p.variant, PoolVariant::UniswapV2(_)))
            .map(|p| p.address)
            .collect();

        if v2_pools.is_empty() {
            return 0;
        }

        let calls: Vec<(Address, Bytes)> = v2_pools.iter()
            .map(|addr| (*addr, MulticallBatcher::encode_get_reserves()))
            .collect();

        let results = self.multicall.execute_batch(calls).await;
        let mut updated = 0usize;
        let mut changed = 0usize;

        for (i, result) in results.iter().enumerate() {
            if i >= v2_pools.len() { break; }
            if let Some(data) = result {
                if data.len() >= 64 {
                    let reserve0 = parse_u112(&data[0..32]);
                    let reserve1 = parse_u112(&data[32..64]);

                    if reserve0 > 0 || reserve1 > 0 {
                        let pool_addr = v2_pools[i];
                        if let Some(mut pool) = self.state.pools.get_mut(&pool_addr) {
                            // Track if reserves actually changed
                            let (old_r0, old_r1) = pool.get_virtual_reserves();
                            if old_r0 != reserve0 || old_r1 != reserve1 {
                                changed += 1;
                            }
                            pool.update_v2_reserves(reserve0, reserve1, current_block);
                            updated += 1;
                        }
                    }
                }
            }
        }

        if changed > 0 {
            debug!("V2 refresh: {}/{} pools had reserve changes", changed, updated);
        }

        updated
    }

    /// Refresh all V3 pools via slot0() + liquidity() multicall
    async fn refresh_v3_pools(&self, current_block: u64) -> usize {
        let v3_pools: Vec<Address> = self.state.pools.iter()
            .filter(|p| matches!(p.variant, PoolVariant::UniswapV3(_)))
            .map(|p| p.address)
            .collect();

        if v3_pools.is_empty() {
            return 0;
        }

        let mut calls = Vec::with_capacity(v3_pools.len() * 2);
        for addr in &v3_pools {
            calls.push((*addr, MulticallBatcher::encode_slot0()));
            calls.push((*addr, MulticallBatcher::encode_liquidity()));
        }

        let results = self.multicall.execute_batch(calls).await;
        let mut updated = 0usize;

        for (i, addr) in v3_pools.iter().enumerate() {
            let slot0_idx = i * 2;
            let liq_idx = i * 2 + 1;

            let slot0_data = match results.get(slot0_idx).and_then(|r| r.as_ref()) {
                Some(d) => d,
                None => continue,
            };
            let liq_data = match results.get(liq_idx).and_then(|r| r.as_ref()) {
                Some(d) => d,
                None => continue,
            };

            if slot0_data.len() < 64 { continue; }
            let sqrt_price_x96 = U256::from_be_slice(&slot0_data[0..32]);
            let tick = parse_i32_from_slot(&slot0_data[32..64]);

            if liq_data.len() < 32 { continue; }
            let liquidity = parse_u128_from_slot(&liq_data[0..32]);

            // FIX AUDIT-C2: Zero-liquidity V3 pools must be updated (not skipped).
            // Previously `if liquidity == 0 { continue; }` left stale positive liquidity
            // in state, causing strategies to route through empty pools → on-chain reverts.
            // Now we update the pool to reflect zero liquidity so strategies can skip it.
            if let Some(mut pool) = self.state.pools.get_mut(addr) {
                pool.update_v3_state(sqrt_price_x96, liquidity, tick, current_block);
                updated += 1;
            }
        }

        updated
    }
}

/// Parse uint112 from 32-byte ABI slot (right-aligned)
fn parse_u112(data: &[u8]) -> u128 {
    if data.len() < 32 { return 0; }
    let mut bytes = [0u8; 16];
    bytes[2..16].copy_from_slice(&data[18..32]);
    u128::from_be_bytes(bytes)
}

/// Parse int24/int32 from 32-byte ABI slot (sign-extended)
fn parse_i32_from_slot(data: &[u8]) -> i32 {
    if data.len() < 32 { return 0; }
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&data[28..32]);
    i32::from_be_bytes(bytes)
}

/// Parse uint128 from 32-byte ABI slot
fn parse_u128_from_slot(data: &[u8]) -> u128 {
    if data.len() < 32 { return 0; }
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&data[16..32]);
    u128::from_be_bytes(bytes)
}
