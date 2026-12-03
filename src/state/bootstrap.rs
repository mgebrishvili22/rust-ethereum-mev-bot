//! Bootstrap Pool Reserves from RPC
//! Must run BEFORE realtime sync to have initial data

use alloy::primitives::{Address, Bytes, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::transports::http::{Client, Http};
use std::sync::Arc;
use tracing::{info, debug};

use crate::state::State;
use crate::state::pool::PoolVariant;
use crate::state::multicall::MulticallBatcher;

pub struct BootstrapLoader {
    state: Arc<State>,
    multicall: MulticallBatcher,
    provider: Arc<RootProvider>,
}

impl BootstrapLoader {
    pub fn new(state: Arc<State>, provider: Arc<RootProvider>) -> Self {
        Self {
            state,
            multicall: MulticallBatcher::new(provider.clone()),
            provider,
        }
    }

    /// Load current reserves for all V2 pools
    pub async fn load_v2_reserves(&self) -> usize {
        // Get current block number for accurate last_updated_block
        let current_block = self.provider.get_block_number().await.unwrap_or(0);
        let v2_pools: Vec<Address> = self.state.pools.iter()
            .filter(|p| matches!(p.variant, PoolVariant::UniswapV2(_)))
            .map(|p| p.address)
            .collect();

        if v2_pools.is_empty() {
            return 0;
        }

        info!(" Fetching reserves for {} V2 pools...", v2_pools.len());

        // Build multicall batch
        let calls: Vec<(Address, Bytes)> = v2_pools.iter()
            .map(|addr| (*addr, MulticallBatcher::encode_get_reserves()))
            .collect();

        info!("Calling multicall with {} calls", calls.len());
        let results = self.multicall.execute_batch(calls).await;
        info!("Multicall returned {} results", results.len());
        let mut updated = 0;

        for (i, result) in results.iter().enumerate() {
            if let Some(data) = result {
                if data.len() >= 64 {
                    // Parse getReserves() response: (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast)
                    let reserve0 = parse_u112(&data[0..32]);
                    let reserve1 = parse_u112(&data[32..64]);
                    
                    if reserve0 > 0 || reserve1 > 0 {
                        let pool_addr = v2_pools[i];
                        if let Some(mut pool) = self.state.pools.get_mut(&pool_addr) {
                            pool.update_v2_reserves(reserve0, reserve1, current_block);
                            updated += 1;
                            debug!("Updated {} r0={} r1={}", pool_addr, reserve0, reserve1);
                        }
                    }
                }
            }
        }

        info!(" Updated reserves for {}/{} V2 pools", updated, v2_pools.len());
        updated
    }

    /// Load current state for all V3 pools (slot0 + liquidity)
    pub async fn load_v3_state(&self) -> usize {
        let current_block = self.provider.get_block_number().await.unwrap_or(0);
        let v3_pools: Vec<Address> = self.state.pools.iter()
            .filter(|p| matches!(p.variant, PoolVariant::UniswapV3(_)))
            .map(|p| p.address)
            .collect();

        if v3_pools.is_empty() {
            return 0;
        }

        info!(" Fetching slot0+liquidity for {} V3 pools...", v3_pools.len());

        // Build multicall: slot0() + liquidity() for each pool
        let mut calls = Vec::with_capacity(v3_pools.len() * 2);
        for addr in &v3_pools {
            calls.push((*addr, MulticallBatcher::encode_slot0()));
            calls.push((*addr, MulticallBatcher::encode_liquidity()));
        }

        let results = self.multicall.execute_batch(calls).await;
        let mut updated = 0;

        for (i, addr) in v3_pools.iter().enumerate() {
            let slot0_idx = i * 2;
            let liq_idx = i * 2 + 1;

            // Get both results
            let slot0_data = match results.get(slot0_idx).and_then(|r| r.as_ref()) {
                Some(d) => d,
                None => continue,
            };
            let liq_data = match results.get(liq_idx).and_then(|r| r.as_ref()) {
                Some(d) => d,
                None => continue,
            };

            // slot0() returns: (uint160 sqrtPriceX96, int24 tick, ...)
            if slot0_data.len() < 64 { continue; }
            let sqrt_price_x96 = U256::from_be_slice(&slot0_data[0..32]);
            let tick = parse_i32_from_slot(&slot0_data[32..64]);

            // liquidity() returns uint128
            if liq_data.len() < 32 { continue; }
            let liquidity = parse_u128_from_slot(&liq_data[0..32]);

            // v34 FIX: DON'T skip dead pools — update them with liquidity=0
            // so downstream code knows they're dead (not stale cached fake data)
            if sqrt_price_x96.is_zero() && liquidity == 0 {
                // Completely uninitialized pool — mark it dead
                if let Some(mut pool) = self.state.pools.get_mut(addr) {
                    pool.update_v3_state(U256::ZERO, 0, 0, current_block);
                    debug!("V3 {} DEAD (sqrtP=0 liq=0) — marked at block {}", addr, current_block);
                }
                continue;
            }

            if let Some(mut pool) = self.state.pools.get_mut(addr) {
                pool.update_v3_state(sqrt_price_x96, liquidity, tick, current_block);
                updated += 1;
                if liquidity == 0 {
                    info!("V3 {} ZERO_LIQUIDITY sqrtP={} tick={} — marked at block {}", addr, sqrt_price_x96, tick, current_block);
                } else {
                    debug!("V3 {} sqrtP={} liq={} tick={}", addr, sqrt_price_x96, liquidity, tick);
                }
            }
        }

        info!(" Updated state for {}/{} V3 pools", updated, v3_pools.len());
        updated
    }
}

/// Parse uint112 from 32-byte slot (right-aligned)
fn parse_u112(data: &[u8]) -> u128 {
    if data.len() < 32 { return 0; }
    // uint112 fits in 14 bytes, take last 14 bytes
    let mut bytes = [0u8; 16];
    bytes[2..16].copy_from_slice(&data[18..32]);
    u128::from_be_bytes(bytes)
}

/// Parse int24/int32 from ABI-encoded 32-byte slot (sign-extended)
fn parse_i32_from_slot(data: &[u8]) -> i32 {
    if data.len() < 32 { return 0; }
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&data[28..32]);
    i32::from_be_bytes(bytes)
}

/// Parse uint128 from ABI-encoded 32-byte slot
fn parse_u128_from_slot(data: &[u8]) -> u128 {
    if data.len() < 32 { return 0; }
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&data[16..32]);
    u128::from_be_bytes(bytes)
}
