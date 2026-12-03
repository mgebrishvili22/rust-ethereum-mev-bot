//! Real-Time Pool Synchronization via WebSocket Events
//!
//! ZERO RPC CALLS for price data - everything comes via event subscriptions
//!
//! Strategy:
//! 1. Subscribe to Sync events (V2) and Swap events (V3)
//! 2. Parse events and update local state INSTANTLY
//! 3. Never call getReserves() - we already know from events

use alloy::primitives::{Address, FixedBytes, B256, U256};
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use alloy::rpc::types::{Filter, Log};
use dashmap::DashMap;
use futures_util::StreamExt;
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::{debug, error, info, warn};

use crate::state::pool::{PoolVariant, UniswapV2Pool, UniswapV3Pool};
use crate::state::State;

// =============================================================================
// EVENT SIGNATURES
// =============================================================================

// Uniswap V2 Sync(uint112 reserve0, uint112 reserve1)
const SYNC_TOPIC: B256 = FixedBytes([
    0x1c, 0x41, 0x1e, 0x9a, 0x96, 0xe0, 0x71, 0x24, 0x1c, 0x2f, 0x21, 0xf7, 0x72, 0x6b, 0x17, 0xae,
    0x89, 0xe3, 0xca, 0xb4, 0xc7, 0x8b, 0xe5, 0x0e, 0x06, 0x2b, 0x03, 0xac, 0xee, 0x3a, 0x0d, 0x5b,
]);

// Uniswap V3 Swap event
const V3_SWAP_TOPIC: B256 = FixedBytes([
    0xc4, 0x2e, 0x04, 0x2c, 0xea, 0xa5, 0xcc, 0xae, 0xb3, 0x1c, 0x59, 0x91, 0x4f, 0xf7, 0x8e, 0x69,
    0x41, 0x7f, 0x65, 0x5e, 0xe3, 0x70, 0x42, 0x00, 0xd4, 0x9e, 0xfe, 0xa3, 0xd6, 0x57, 0x18, 0xc5,
]);

/// Price update notification
#[derive(Debug, Clone)]
pub struct PriceUpdate {
    pub pool_address: Address,
    pub block_number: u64,
}

/// Real-time pool state cache - LOCK-FREE for speed
pub struct RealtimePoolCache {
    /// V2 reserves: pool_address -> (reserve0, reserve1, last_block)
    pub v2_reserves: DashMap<Address, (u128, u128, u64)>,

    /// V3 state: pool_address -> (sqrtPriceX96, liquidity, tick, last_block)
    pub v3_state: DashMap<Address, (U256, u128, i32, u64)>,

    /// Broadcast channel for price updates
    update_tx: broadcast::Sender<PriceUpdate>,
}

impl RealtimePoolCache {
    pub fn new() -> (Self, broadcast::Receiver<PriceUpdate>) {
        let (tx, rx) = broadcast::channel(10000);
        (
            Self {
                v2_reserves: DashMap::new(),
                v3_state: DashMap::new(),
                update_tx: tx,
            },
            rx,
        )
    }

    /// Get V2 reserves - INSTANT, no RPC
    #[inline]
    pub fn get_v2_reserves(&self, pool: Address) -> Option<(u128, u128)> {
        self.v2_reserves.get(&pool).map(|r| (r.0, r.1))
    }

    /// Get V3 state - INSTANT, no RPC
    #[inline]
    pub fn get_v3_state(&self, pool: Address) -> Option<(U256, u128, i32)> {
        self.v3_state.get(&pool).map(|s| (s.0, s.1, s.2))
    }

    /// Update V2 reserves from Sync event
    pub fn update_v2(&self, pool: Address, reserve0: u128, reserve1: u128, block: u64) {
        // FIX AUDIT-SC3: Atomic check-and-update via entry() API.
        // Previously get() + insert() had TOCTOU race — between the check and insert,
        // another thread could insert newer data which would then be overwritten.
        self.v2_reserves.entry(pool)
            .and_modify(|existing| {
                if block >= existing.2 {
                    *existing = (reserve0, reserve1, block);
                }
            })
            .or_insert((reserve0, reserve1, block));
        let _ = self.update_tx.send(PriceUpdate {
            pool_address: pool,
            block_number: block,
        });
    }

    /// Update V3 state from Swap event
    pub fn update_v3(
        &self,
        pool: Address,
        sqrt_price: U256,
        liquidity: u128,
        tick: i32,
        block: u64,
    ) {
        // FIX AUDIT-SC3: Atomic check-and-update via entry() API.
        self.v3_state.entry(pool)
            .and_modify(|existing| {
                if block >= existing.3 {
                    *existing = (sqrt_price, liquidity, tick, block);
                }
            })
            .or_insert((sqrt_price, liquidity, tick, block));
        let _ = self.update_tx.send(PriceUpdate {
            pool_address: pool,
            block_number: block,
        });
    }

    /// Subscribe to price updates
    pub fn subscribe(&self) -> broadcast::Receiver<PriceUpdate> {
        self.update_tx.subscribe()
    }
}

/// WebSocket-based real-time synchronizer
pub struct RealtimeSynchronizer {
    cache: Arc<RealtimePoolCache>,
    state: Arc<State>,
    ws_url: String,
}

impl RealtimeSynchronizer {
    pub fn new(ws_url: String, state: Arc<State>, cache: Arc<RealtimePoolCache>) -> Self {
        Self {
            cache,
            state,
            ws_url,
        }
    }

    /// Start real-time synchronization - runs forever
    pub async fn start(self: Arc<Self>) {
        info!(" Starting REAL-TIME pool sync via WebSocket...");

        loop {
            match self.run_subscription().await {
                Ok(_) => {
                    warn!("WebSocket ended, reconnecting...");
                }
                Err(e) => {
                    error!("WebSocket error: {}, reconnecting in 1s...", e);
                    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                }
            }
        }
    }

    async fn run_subscription(&self) -> anyhow::Result<()> {
        let ws = WsConnect::new(&self.ws_url);
        let provider = ProviderBuilder::new().disable_recommended_fillers().connect_ws(ws).await?;

        info!(" WebSocket connected!");

        let pool_count = self.state.pools.len();
        info!(
            " Monitoring {} pools for real-time price changes",
            pool_count
        );

        // Subscribe to ALL Sync events (catches all V2 pools)
        let sync_filter = Filter::new().event_signature(SYNC_TOPIC);
        let mut sync_stream = provider.subscribe_logs(&sync_filter).await?.into_stream();

        // Subscribe to ALL V3 Swap events
        let swap_filter = Filter::new().event_signature(V3_SWAP_TOPIC);
        let mut swap_stream = provider.subscribe_logs(&swap_filter).await?.into_stream();

        info!(" Subscribed to Sync & Swap events - ZERO-LATENCY price updates active!");

        loop {
            tokio::select! {
                Some(log) = sync_stream.next() => {
                    self.handle_sync_event(&log);
                }
                Some(log) = swap_stream.next() => {
                    self.handle_swap_event(&log);
                }
            }
        }
    }

    /// Parse V2 Sync event and update state
    fn handle_sync_event(&self, log: &Log) {
        let pool_addr = log.address();

        // Only process pools we know about
        if !self.state.pools.contains_key(&pool_addr) {
            return;
        }

        if log.data().data.len() < 64 {
            return;
        }

        let data = &log.data().data;
        let reserve0 = parse_uint112(&data[0..32]);
        let reserve1 = parse_uint112(&data[32..64]);
        let block = log.block_number.unwrap_or(0);

        // Update cache (lock-free)
        self.cache.update_v2(pool_addr, reserve0, reserve1, block);

        // Update main state
        if let Some(mut pool) = self.state.pools.get_mut(&pool_addr) {
            if let PoolVariant::UniswapV2(ref mut v2) = pool.variant {
                v2.reserve0 = reserve0;
                v2.reserve1 = reserve1;
            }
        }

        debug!(" SYNC {} r0={} r1={}", pool_addr, reserve0, reserve1);
    }

    /// Parse V3 Swap event and update state
    fn handle_swap_event(&self, log: &Log) {
        let pool_addr = log.address();

        if !self.state.pools.contains_key(&pool_addr) {
            return;
        }

        // V3 Swap data: amount0, amount1, sqrtPriceX96, liquidity, tick
        if log.data().data.len() < 160 {
            return;
        }

        let data = &log.data().data;

        // sqrtPriceX96 at bytes 64-96
        let sqrt_price = U256::from_be_slice(&data[64..96]);

        // liquidity at bytes 96-128
        let liquidity = parse_uint128(&data[96..128]);

        // tick at bytes 128-160 (int24, sign-extended)
        let tick = parse_int24(&data[128..160]);

        let block = log.block_number.unwrap_or(0);

        self.cache
            .update_v3(pool_addr, sqrt_price, liquidity, tick, block);

        if let Some(mut pool) = self.state.pools.get_mut(&pool_addr) {
            if let PoolVariant::UniswapV3(ref mut v3) = pool.variant {
                v3.sqrt_price_x96 = sqrt_price;
                v3.liquidity = liquidity;
                v3.tick = tick;
            }
        }

        debug!(
            " SWAP {} sqrt={} liq={} tick={}",
            pool_addr, sqrt_price, liquidity, tick
        );
    }
}

/// Parse uint112 from 32-byte ABI-encoded slot
fn parse_uint112(data: &[u8]) -> u128 {
    if data.len() < 32 {
        return 0;
    }
    // uint112 max is ~5e33, fits in u128
    // Right-aligned in 32 bytes
    let mut bytes = [0u8; 16];
    bytes[2..16].copy_from_slice(&data[18..32]);
    u128::from_be_bytes(bytes)
}

/// Parse uint128 from 32-byte slot
fn parse_uint128(data: &[u8]) -> u128 {
    if data.len() < 32 {
        return 0;
    }
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&data[16..32]);
    u128::from_be_bytes(bytes)
}

/// Parse int24 from 32-byte slot (sign-extended)
fn parse_int24(data: &[u8]) -> i32 {
    if data.len() < 32 {
        return 0;
    }
    // int24 is in last 3 bytes, sign-extend to i32
    let b = &data[29..32];
    let sign_bit = b[0] & 0x80 != 0;
    let mut bytes = if sign_bit {
        [0xFF, b[0], b[1], b[2]]
    } else {
        [0x00, b[0], b[1], b[2]]
    };
    i32::from_be_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_uint112() {
        let mut data = [0u8; 32];
        data[31] = 100;
        assert_eq!(parse_uint112(&data), 100);

        data[30] = 1;
        assert_eq!(parse_uint112(&data), 356); // 1*256 + 100
    }

    #[test]
    fn test_parse_int24() {
        let mut data = [0u8; 32];
        data[31] = 10;
        assert_eq!(parse_int24(&data), 10);

        // Negative: -1 = 0xFFFFFF
        data[29] = 0xFF;
        data[30] = 0xFF;
        data[31] = 0xFF;
        assert_eq!(parse_int24(&data), -1);
    }
}
