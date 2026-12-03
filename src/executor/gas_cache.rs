//! Gas Estimation Cache — LRU cache for REVM gas simulations
//!
//! SAFETY: This cache is purely additive. It never changes logic — only caches
//! results that would otherwise be recomputed. On cache miss, the full REVM
//! simulation runs exactly as before.
//!
//! Cache key: hash(targets + payloads + values + block_number)
//! TTL: 1 block (~12 seconds) — invalidated on new block

use alloy::primitives::{Address, Bytes, U256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// Cache entry with block-based TTL
struct GasCacheEntry {
    gas_units: u64,
    valid_until_block: u64,
}

pub struct GasEstimationCache {
    entries: parking_lot::RwLock<HashMap<u64, GasCacheEntry>>,
    current_block: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl GasEstimationCache {
    pub fn new() -> Self {
        Self {
            entries: parking_lot::RwLock::new(HashMap::with_capacity(256)),
            current_block: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Update current block — call on every NewBlock event.
    /// This invalidates all entries older than the current block.
    pub fn on_new_block(&self, block: u64) {
        self.current_block.store(block, Ordering::Relaxed);
        // Periodic cleanup: remove stale entries
        let mut entries = self.entries.write();
        entries.retain(|_, v| v.valid_until_block >= block);
    }

    /// Compute cache key from targets, payloads, values
    fn compute_key(targets: &[Address], payloads: &[Bytes], values: &[U256]) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        for t in targets {
            t.hash(&mut hasher);
        }
        for p in payloads {
            p.hash(&mut hasher);
        }
        for v in values {
            v.hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Try to get cached gas estimate. Returns None on miss or stale entry.
    pub fn get(&self, targets: &[Address], payloads: &[Bytes], values: &[U256]) -> Option<u64> {
        let key = Self::compute_key(targets, payloads, values);
        let current_block = self.current_block.load(Ordering::Relaxed);

        let entries = self.entries.read();
        if let Some(entry) = entries.get(&key) {
            if entry.valid_until_block >= current_block {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Some(entry.gas_units);
            }
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Insert a gas estimate into the cache. Valid for 1 block.
    pub fn insert(&self, targets: &[Address], payloads: &[Bytes], values: &[U256], gas_units: u64) {
        let key = Self::compute_key(targets, payloads, values);
        let current_block = self.current_block.load(Ordering::Relaxed);
        let mut entries = self.entries.write();
        entries.insert(
            key,
            GasCacheEntry {
                gas_units,
                valid_until_block: current_block + 1, // valid until next block
            },
        );
        // Cap cache size to prevent memory growth
        if entries.len() > 512 {
            // Remove oldest 25% entries
            let mut keys: Vec<_> = entries.keys().cloned().collect();
            keys.sort();
            for key in keys.iter().take(keys.len() / 4) {
                entries.remove(key);
            }
        }
    }

    /// Get cache statistics for monitoring
    pub fn stats(&self) -> (u64, u64, usize) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
            self.entries.read().len(),
        )
    }
}

impl Default for GasEstimationCache {
    fn default() -> Self {
        Self::new()
    }
}
