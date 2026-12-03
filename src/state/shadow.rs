//! Shadow Pool State — Pending Mempool Transaction Prediction Layer

use alloy::primitives::{Address, TxHash, U256, B256};
use dashmap::DashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use tracing::{debug, info};

use super::pool::{Pool, PoolVariant, UniswapV2Pool, UniswapV3Pool};

/// Maximum number of shadow pool entries (memory bound)
const MAX_SHADOW_ENTRIES: usize = 2048;

/// Maximum age of a shadow entry in seconds before it's considered stale
const MAX_SHADOW_AGE_SECS: u64 = 15;

/// Metadata for a shadow pool entry
#[derive(Debug, Clone)]
struct ShadowEntry {
    /// The pool with predicted (post-pending-tx) reserves
    pool: Pool,
    /// Which pending tx caused this prediction
    caused_by: TxHash,
    /// When this prediction was made
    created_at: Instant,
    /// Block number when this was created
    block: u64,
    /// Number of pending txs stacked on this pool (cumulative impact)
    pending_count: u32,
}

/// Shadow Pool State — predicts post-mempool pool reserves
pub struct ShadowPoolState {
    /// Pool ID (B256) → predicted post-pending-tx pool state
    shadow_pools: DashMap<B256, ShadowEntry>,
    /// Current block number
    current_block: AtomicU64,
    /// Telemetry counters
    predictions_made: AtomicU64,
    predictions_used: AtomicU64,
    flushes: AtomicU64,
}

impl ShadowPoolState {
    pub fn new() -> Self {
        Self {
            shadow_pools: DashMap::with_capacity(512),
            current_block: AtomicU64::new(0),
            predictions_made: AtomicU64::new(0),
            predictions_used: AtomicU64::new(0),
            flushes: AtomicU64::new(0),
        }
    }

    /// Called on NewBlock — flush ALL shadow state.
    pub fn on_new_block(&self, block_number: u64) {
        let prev = self.current_block.swap(block_number, Ordering::SeqCst);
        if block_number > prev {
            let count = self.shadow_pools.len();
            self.shadow_pools.clear();
            self.flushes.fetch_add(1, Ordering::Relaxed);
            if count > 0 {
                debug!(
                    "[SHADOW] Flushed {} shadow pools on block {} (predictions_made={}, used={})",
                    count, block_number,
                    self.predictions_made.swap(0, Ordering::Relaxed),
                    self.predictions_used.swap(0, Ordering::Relaxed),
                );
            }
        }
    }

    pub fn predict_impact(
        &self,
        tx_hash: TxHash,
        path: &[Address],
        amount_in: U256,
        canonical_pools: &DashMap<B256, Pool>,
    ) -> usize {
        if path.len() < 2 || amount_in.is_zero() { return 0; }
        if self.shadow_pools.len() >= MAX_SHADOW_ENTRIES { self.evict_oldest(); }

        let block = self.current_block.load(Ordering::Relaxed);
        let mut current_amount = amount_in;
        let mut updated = 0usize;

        for window in path.windows(2) {
            let (token_a, token_b) = (window[0], window[1]);
            let pool_id = match self.find_pool_id_for_pair(token_a, token_b, canonical_pools) {
                Some(id) => id,
                None => break,
            };

            let effective_pool = self.get_shadow_pool(&pool_id).unwrap_or_else(|| {
                canonical_pools.get(&pool_id).map(|p| p.clone()).unwrap()
            });

            let zero_for_one = effective_pool.token0 == token_a;
            let sim_result = match &effective_pool.variant {
                PoolVariant::UniswapV2(v2) => Self::simulate_v2(v2, current_amount, zero_for_one),
                PoolVariant::UniswapV3(v3) => Self::simulate_v3(v3, current_amount, zero_for_one),
                PoolVariant::UniswapV4(v4) => {
                    let v3_equiv = UniswapV3Pool {
                        sqrt_price_x96: v4.sqrt_price_x96,
                        liquidity: v4.liquidity,
                        tick: v4.tick,
                        fee: v4.fee,
                        factory: None,
                        real_reserve0: None,
                        real_reserve1: None,
                        ticks: Vec::new(),
                    };
                    Self::simulate_v3(&v3_equiv, current_amount, zero_for_one)
                }
                // Do not turn an unsupported venue into a synthetic V2 pool.
                // Shadow state must fail closed rather than publish a quote
                // that the executor cannot reproduce.
                _ => None,
            };

            let (amount_out, predicted_variant) = match sim_result {
                Some(r) => r,
                None => break,
            };

            let mut predicted = effective_pool.clone();
            predicted.variant = predicted_variant;
            predicted.last_updated_block = block;

            let pending_count = self.shadow_pools.get(&pool_id).map(|e| e.pending_count + 1).unwrap_or(1);
            self.shadow_pools.insert(pool_id, ShadowEntry {
                pool: predicted, caused_by: tx_hash, created_at: Instant::now(), block, pending_count,
            });
            updated += 1;
            self.predictions_made.fetch_add(1, Ordering::Relaxed);
            current_amount = amount_out;
            if current_amount.is_zero() { break; }
        }
        updated
    }

    pub fn apply_pool_state(&self, mut predicted: Pool, caused_by: TxHash) {
        if self.shadow_pools.len() >= MAX_SHADOW_ENTRIES { self.evict_oldest(); }
        let block = self.current_block.load(Ordering::Relaxed);
        predicted.last_updated_block = block.max(predicted.last_updated_block);
        let id = predicted.get_id();
        let pending_count = self.shadow_pools.get(&id).map(|e| e.pending_count + 1).unwrap_or(1);
        self.shadow_pools.insert(id, ShadowEntry {
            pool: predicted, caused_by, created_at: Instant::now(), block, pending_count,
        });
        self.predictions_made.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get_shadow_pool(&self, pool_id: &B256) -> Option<Pool> {
        let entry = self.shadow_pools.get(pool_id)?;
        if entry.created_at.elapsed().as_secs() > MAX_SHADOW_AGE_SECS {
            drop(entry);
            self.shadow_pools.remove(pool_id);
            return None;
        }
        self.predictions_used.fetch_add(1, Ordering::Relaxed);
        Some(entry.pool.clone())
    }

    pub fn get_pool_by_id_with_shadow(
        &self,
        pool_id: &B256,
        canonical_pools: &DashMap<B256, Pool>,
    ) -> Option<Pool> {
        if let Some(shadow) = self.get_shadow_pool(pool_id) { return Some(shadow); }
        canonical_pools.get(pool_id).map(|p| p.clone())
    }

    pub fn get_reserves_by_id_with_shadow(
        &self,
        pool_id: &B256,
        canonical_pools: &DashMap<B256, Pool>,
    ) -> Option<(u128, u128, bool)> {
        if let Some(shadow) = self.get_shadow_pool(pool_id) {
            let (r0, r1) = shadow.get_virtual_reserves();
            return Some((r0, r1, true));
        }
        if let Some(entry) = canonical_pools.get(pool_id) {
            let (r0, r1) = entry.get_virtual_reserves();
            return Some((r0, r1, false));
        }
        None
    }

    fn find_pool_id_for_pair(&self, t0: Address, t1: Address, pools: &DashMap<B256, Pool>) -> Option<B256> {
        let mut best: Option<(B256, u128)> = None;
        for entry in pools.iter() {
            let p = entry.value();
            if (p.token0 == t0 && p.token1 == t1) || (p.token0 == t1 && p.token1 == t0) {
                let (r0, r1) = p.get_virtual_reserves();
                let total = r0.saturating_add(r1);
                if total > best.map(|(_, b)| b).unwrap_or(0) { best = Some((*entry.key(), total)); }
            }
        }
        best.map(|(id, _)| id)
    }

    /// Marks a pool as touched by a private MEV-Share hint
    pub fn set_last_hint_block(&self, pool_id: B256, block: u64) {
        // We can reuse the shadow_pools map to mark these hints
        // We create a "hint" entry that doesn't necessarily change reserves but marks activity
        if self.shadow_pools.len() >= MAX_SHADOW_ENTRIES { self.evict_oldest(); }
        
        // Try to get existing pool or skip if not found
        // Since we don't have canonical pools here, we just mark activity if already shadowed
        // Or better, we can add a separate map for hints if needed.
        // For now, let's just use debug log until we have a better way to trigger strategy.
        debug!("[SHADOW] Hint recorded for pool {:?} at block {}", pool_id, block);
    }

    fn evict_oldest(&self) {
        if let Some(oldest) = self.shadow_pools.iter().min_by_key(|e| e.value().created_at) {
            let id = *oldest.key();
            drop(oldest);
            self.shadow_pools.remove(&id);
        }
    }

    fn simulate_v2(v2: &UniswapV2Pool, amount_in: U256, zero_for_one: bool) -> Option<(U256, PoolVariant)> {
        let (reserve_in, reserve_out) = if zero_for_one { (v2.reserve0, v2.reserve1) } else { (v2.reserve1, v2.reserve0) };
        if reserve_in == 0 || reserve_out == 0 { return None; }
        let amount_in_u128: u128 = amount_in.to::<u128>();
        if amount_in_u128 == 0 { return None; }
        let fee_bps = v2.fee as u128;
        let amount_in_with_fee = amount_in_u128.checked_mul(10_000 - fee_bps)?;
        let numerator = amount_in_with_fee.checked_mul(reserve_out)?;
        let denominator = reserve_in.checked_mul(10_000)?.checked_add(amount_in_with_fee)?;
        let amount_out = numerator / denominator;
        if amount_out == 0 || amount_out >= reserve_out { return None; }
        let (new_r0, new_r1) = if zero_for_one { (reserve_in + amount_in_u128, reserve_out - amount_out) } else { (reserve_out - amount_out, reserve_in + amount_in_u128) };
        Some((U256::from(amount_out), PoolVariant::UniswapV2(UniswapV2Pool { reserve0: new_r0, reserve1: new_r1, fee: v2.fee })))
    }

    fn simulate_v3(v3: &UniswapV3Pool, amount_in: U256, zero_for_one: bool) -> Option<(U256, PoolVariant)> {
        if v3.liquidity == 0 || v3.sqrt_price_x96.is_zero() { return None; }
        let amount_in_u128: u128 = amount_in.to::<u128>();
        if amount_in_u128 == 0 { return None; }
        let q96 = U256::from(1u128 << 96);
        let liq = U256::from(v3.liquidity);
        let fee_ppm = v3.fee as u128;
        let effective_in = U256::from(amount_in_u128.checked_mul(1_000_000 - fee_ppm)? / 1_000_000);
        if zero_for_one {
            let numerator = liq.saturating_mul(v3.sqrt_price_x96);
            let denominator = liq.saturating_mul(q96) + effective_in.saturating_mul(v3.sqrt_price_x96);
            if denominator.is_zero() { return None; }
            let new_sqrt_price = numerator.saturating_mul(q96) / denominator;
            if new_sqrt_price.is_zero() { return None; }
            let delta_sqrt = v3.sqrt_price_x96 - new_sqrt_price;
            let amount_out_u256 = liq.saturating_mul(delta_sqrt) / q96;
            let amount_out: u128 = amount_out_u256.to::<u128>();
            if amount_out == 0 { return None; }
            Some((U256::from(amount_out), PoolVariant::UniswapV3(UniswapV3Pool {
                sqrt_price_x96: new_sqrt_price, liquidity: v3.liquidity, tick: 0, fee: v3.fee, factory: v3.factory, real_reserve0: v3.real_reserve0, real_reserve1: v3.real_reserve1, ticks: v3.ticks.clone(),
            })))
        } else {
            let delta_sqrt = effective_in.saturating_mul(q96) / liq;
            let new_sqrt_price = v3.sqrt_price_x96.saturating_add(delta_sqrt);
            let price_diff = new_sqrt_price - v3.sqrt_price_x96;
            let product = v3.sqrt_price_x96.saturating_mul(new_sqrt_price);
            if product.is_zero() { return None; }
            let amount_out_u256 = liq.saturating_mul(q96).saturating_mul(price_diff) / product;
            let amount_out: u128 = amount_out_u256.to::<u128>();
            if amount_out == 0 { return None; }
            Some((U256::from(amount_out), PoolVariant::UniswapV3(UniswapV3Pool {
                sqrt_price_x96: new_sqrt_price, liquidity: v3.liquidity, tick: 0, fee: v3.fee, factory: v3.factory, real_reserve0: v3.real_reserve0, real_reserve1: v3.real_reserve1, ticks: v3.ticks.clone(),
            })))
        }
    }
}
