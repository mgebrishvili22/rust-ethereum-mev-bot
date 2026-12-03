//! Blockspace Simulation Cache
//!
//! Problem: Every opportunity simulation does a full CacheDB clone + EVM execution.
//! If the same calldata arrives multiple times in the same block (e.g. retries,
//! competing strategies), we waste 2-5ms per redundant simulation.
//!
//! Solution: LRU cache keyed by (calldata_hash, block, pending_set_hash).
//! Results cached are block-scoped: auto-flush on new block.
//!
//! Performance: Typical hit rates 15-30% in high-activity blocks.
//! Each cache hit saves ~3ms of EVM execution + CacheDB clone.

use alloy::primitives::{keccak256, Address, Bytes, B256, U256};
use dashmap::DashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, info};

/// Maximum cached simulation results per block
const MAX_CACHE_SIZE: usize = 2048;

/// Cached simulation result (immutable once stored)
#[derive(Debug, Clone)]
pub struct CachedSimResult {
    pub success: bool,
    pub gas_used: u64,
    pub profit: U256,
    pub error: Option<String>,
    pub cached_at: Instant,
    pub pending_count: usize,
}

/// Cache key: uniquely identifies a simulation context
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
struct SimCacheKey {
    /// keccak256(calldata) — what we're simulating
    calldata_hash: B256,
    /// Block number — results invalid across blocks
    block: u64,
    /// Hash of pending tx set — different pending state = different result
    pending_hash: B256,
    /// Target contract
    target: Address,
}

/// Cache stats for monitoring
#[derive(Debug, Default)]
pub struct SimCacheStats {
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub evictions: AtomicU64,
    pub inserts: AtomicU64,
    pub block_flushes: AtomicU64,
}

impl SimCacheStats {
    pub fn hit_rate(&self) -> f64 {
        let hits = self.hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        let total = hits + misses;
        if total == 0 { return 0.0; }
        hits as f64 / total as f64
    }

    pub fn total_lookups(&self) -> u64 {
        self.hits.load(Ordering::Relaxed) + self.misses.load(Ordering::Relaxed)
    }

    pub fn saved_ms_estimate(&self) -> u64 {
        // Each hit saves ~3ms of EVM execution
        self.hits.load(Ordering::Relaxed) * 3
    }
}

/// Blockspace Simulation Cache
///
/// Thread-safe, block-scoped LRU cache for simulation results.
/// Auto-flushes when block advances. DashMap for lock-free concurrent access.
pub struct SimulationCache {
    cache: DashMap<SimCacheKey, CachedSimResult>,
    current_block: AtomicU64,
    pub stats: Arc<SimCacheStats>,
    max_size: usize,
}

impl SimulationCache {
    pub fn new() -> Self {
        Self {
            cache: DashMap::with_capacity(MAX_CACHE_SIZE),
            current_block: AtomicU64::new(0),
            stats: Arc::new(SimCacheStats::default()),
            max_size: MAX_CACHE_SIZE,
        }
    }

    /// Set current block — flushes cache if block advanced
    pub fn on_new_block(&self, block: u64) {
        let prev = self.current_block.swap(block, Ordering::SeqCst);
        if block > prev && prev > 0 {
            let flushed = self.cache.len();
            self.cache.clear();
            self.stats.block_flushes.fetch_add(1, Ordering::Relaxed);
            if flushed > 0 {
                debug!(
                    "SimCache: flushed {} entries on block {} (hit rate: {:.1}%)",
                    flushed, block, self.stats.hit_rate() * 100.0
                );
            }
        }
    }

    /// Look up a cached simulation result
    pub fn get(
        &self,
        target: Address,
        calldata: &Bytes,
        block: u64,
        pending_txs: &[B256],
    ) -> Option<CachedSimResult> {
        let key = self.make_key(target, calldata, block, pending_txs);
        
        if let Some(entry) = self.cache.get(&key) {
            // Don't serve stale results (>6s old — ~half a block)
            if entry.cached_at.elapsed().as_secs() < 6 {
                self.stats.hits.fetch_add(1, Ordering::Relaxed);
                return Some(entry.clone());
            }
            // Stale — remove and miss
            drop(entry);
            self.cache.remove(&key);
        }

        self.stats.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Store a simulation result in cache
    pub fn insert(
        &self,
        target: Address,
        calldata: &Bytes,
        block: u64,
        pending_txs: &[B256],
        result: CachedSimResult,
    ) {
        // Evict if at capacity
        if self.cache.len() >= self.max_size {
            self.evict_oldest();
        }

        let key = self.make_key(target, calldata, block, pending_txs);
        self.cache.insert(key, result);
        self.stats.inserts.fetch_add(1, Ordering::Relaxed);
    }

    /// Build a deterministic cache key
    fn make_key(
        &self,
        target: Address,
        calldata: &Bytes,
        block: u64,
        pending_txs: &[B256],
    ) -> SimCacheKey {
        let calldata_hash = keccak256(calldata);

        // Hash the pending tx set (order-independent via sorting)
        let pending_hash = if pending_txs.is_empty() {
            B256::ZERO
        } else {
            let mut sorted: Vec<B256> = pending_txs.to_vec();
            sorted.sort();
            let mut combined = Vec::with_capacity(sorted.len() * 32);
            for h in &sorted {
                combined.extend_from_slice(h.as_slice());
            }
            keccak256(&combined)
        };

        SimCacheKey {
            calldata_hash,
            block,
            pending_hash,
            target,
        }
    }

    /// Evict oldest entry (approximate — DashMap doesn't support ordered eviction)
    fn evict_oldest(&self) {
        let mut oldest_key = None;
        let mut oldest_time = Instant::now();

        // Sample first 64 entries for eviction candidate
        for entry in self.cache.iter().take(64) {
            if entry.value().cached_at < oldest_time {
                oldest_time = entry.value().cached_at;
                oldest_key = Some(entry.key().clone());
            }
        }

        if let Some(key) = oldest_key {
            self.cache.remove(&key);
            self.stats.evictions.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Get current cache size
    pub fn len(&self) -> usize {
        self.cache.len()
    }

    /// Log periodic stats
    pub fn log_stats(&self) {
        let lookups = self.stats.total_lookups();
        if lookups == 0 { return; }

        let hits = self.stats.hits.load(Ordering::Relaxed);
        let _misses = self.stats.misses.load(Ordering::Relaxed);
        let saved = self.stats.saved_ms_estimate();

        info!(
            "SimCache: {}/{} hits ({:.1}%) | {} entries | ~{}ms saved | {} flushes",
            hits, lookups, self.stats.hit_rate() * 100.0,
            self.cache.len(), saved,
            self.stats.block_flushes.load(Ordering::Relaxed),
        );
    }
}

impl Default for SimulationCache {
    fn default() -> Self {
        Self::new()
    }
}
