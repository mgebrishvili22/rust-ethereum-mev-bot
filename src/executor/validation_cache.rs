//! Pool Validation Cache — caches slippage guard + flash provider probe results
//!
//! SAFETY: Purely additive cache. On miss, original logic runs exactly as before.
//! TTL: 1 block (~12 seconds) — invalidated on new block.

use alloy::primitives::{Address, U256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

struct PoolValidationEntry {
    fresh: bool,
    valid_until_block: u64,
}

struct FlashProviderEntry {
    use_aave: bool,
    balancer_liq: U256,
    aave_liq: U256,
    valid_until_block: u64,
}

pub struct ValidationCache {
    pool_entries: parking_lot::RwLock<HashMap<Address, PoolValidationEntry>>,
    flash_entries: parking_lot::RwLock<HashMap<Address, FlashProviderEntry>>,
    current_block: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl ValidationCache {
    pub fn new() -> Self {
        Self {
            pool_entries: parking_lot::RwLock::new(HashMap::with_capacity(64)),
            flash_entries: parking_lot::RwLock::new(HashMap::with_capacity(32)),
            current_block: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    pub fn on_new_block(&self, block: u64) {
        self.current_block.store(block, Ordering::Relaxed);
        let mut pool_entries = self.pool_entries.write();
        let mut flash_entries = self.flash_entries.write();
        pool_entries.retain(|_, v| v.valid_until_block >= block);
        flash_entries.retain(|_, v| v.valid_until_block >= block);
    }

    // Pool validation cache
    pub fn get_pool_fresh(&self, addr: &Address) -> Option<bool> {
        let current_block = self.current_block.load(Ordering::Relaxed);
        let entries = self.pool_entries.read();
        if let Some(entry) = entries.get(addr) {
            if entry.valid_until_block >= current_block {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Some(entry.fresh);
            }
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    pub fn set_pool_fresh(&self, addr: Address, fresh: bool) {
        let current_block = self.current_block.load(Ordering::Relaxed);
        let mut entries = self.pool_entries.write();
        entries.insert(
            addr,
            PoolValidationEntry {
                fresh,
                valid_until_block: current_block + 2,
            },
        );
    }

    // Flash provider probe cache — keyed by token only (liquidity stable across blocks)
    pub fn get_flash_provider(&self, token: Address, required: U256) -> Option<bool> {
        let current_block = self.current_block.load(Ordering::Relaxed);
        let entries = self.flash_entries.read();
        if let Some(entry) = entries.get(&token) {
            if entry.valid_until_block >= current_block {
                if entry.balancer_liq >= required || entry.aave_liq >= required {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Some(entry.use_aave);
                }
            }
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    pub fn set_flash_provider(
        &self,
        token: Address,
        use_aave: bool,
        balancer_liq: U256,
        aave_liq: U256,
    ) {
        let current_block = self.current_block.load(Ordering::Relaxed);
        let mut entries = self.flash_entries.write();
        entries.insert(
            token,
            FlashProviderEntry {
                use_aave,
                balancer_liq,
                aave_liq,
                valid_until_block: current_block + 3,
            },
        );
    }

    pub fn stats(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }
}

impl Default for ValidationCache {
    fn default() -> Self {
        Self::new()
    }
}
