//! Ultra High Performance MEV Optimizations
//! Target: Sub-millisecond latency for all operations

use alloy::primitives::{Address, U256};
use dashmap::DashMap;
use parking_lot::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

// ============================================================================
// 1. LOCK-FREE POOL STATE CACHE
// No mutex waiting = faster reads
// ============================================================================

// LockFreePoolCache - not Clone due to AtomicU64
pub struct LockFreePoolCache {
    // DashMap is lock-free for reads, minimal locking for writes
    reserves: DashMap<Address, (u128, u128)>,
    sqrt_prices: DashMap<Address, U256>,
    last_update: AtomicU64,
}

impl LockFreePoolCache {
    pub fn new() -> Self {
        Self {
            reserves: DashMap::with_capacity(10_000), // Pre-allocate
            sqrt_prices: DashMap::with_capacity(10_000),
            last_update: AtomicU64::new(0),
        }
    }

    #[inline(always)] // Force inline for speed
    pub fn get_reserves(&self, pool: &Address) -> Option<(u128, u128)> {
        self.reserves.get(pool).map(|r| *r)
    }

    #[inline(always)]
    pub fn update_reserves(&self, pool: Address, r0: u128, r1: u128) {
        self.reserves.insert(pool, (r0, r1));
        self.last_update.fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn get_sqrt_price(&self, pool: &Address) -> Option<U256> {
        self.sqrt_prices.get(pool).map(|p| *p)
    }
}

impl Default for LockFreePoolCache {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// 2. PRE-COMPUTED CONSTANTS (avoid runtime calculation)
// ============================================================================

pub mod precomputed {
    use alloy::primitives::U256;
    use once_cell::sync::Lazy;

    // Pre-computed 2^96 for V3 price calculations
    pub static Q96: Lazy<U256> = Lazy::new(|| U256::from(1u128 << 96));
    pub static Q96_SQUARED: Lazy<U256> = Lazy::new(|| *Q96 * *Q96);

    // Pre-computed fee denominators
    pub static FEE_DENOM_3000: Lazy<U256> = Lazy::new(|| U256::from(1_000_000u64 - 3000u64));
    pub static FEE_DENOM_500: Lazy<U256> = Lazy::new(|| U256::from(1_000_000u64 - 500u64));
    pub static FEE_DENOM_10000: Lazy<U256> = Lazy::new(|| U256::from(1_000_000u64 - 10000u64));

    // Pre-computed gas costs (avoid repeated U256::from)
    pub static GAS_21000: Lazy<U256> = Lazy::new(|| U256::from(21_000u64));
    pub static GAS_50000: Lazy<U256> = Lazy::new(|| U256::from(50_000u64));
    pub static GAS_150000: Lazy<U256> = Lazy::new(|| U256::from(150_000u64));

    // Common amounts
    pub static ONE_ETH: Lazy<U256> = Lazy::new(|| U256::from(1_000_000_000_000_000_000u64));
    pub static ONE_GWEI: Lazy<U256> = Lazy::new(|| U256::from(1_000_000_000u64));
}

// ============================================================================
// 3. BATCH PROCESSOR - Process multiple opportunities together
// ============================================================================

pub struct BatchProcessor {
    batch_size: usize,
    pending: RwLock<Vec<PendingOpp>>,
    processing: AtomicBool,
}

#[derive(Clone)]
pub struct PendingOpp {
    pub pool: Address,
    pub profit: U256,
    pub priority: u8,
}

impl BatchProcessor {
    pub fn new(batch_size: usize) -> Self {
        Self {
            batch_size,
            pending: RwLock::new(Vec::with_capacity(batch_size * 2)),
            processing: AtomicBool::new(false),
        }
    }

    #[inline(always)]
    pub fn add(&self, opp: PendingOpp) -> bool {
        let mut pending = self.pending.write();
        if pending.len() < self.batch_size * 2 {
            pending.push(opp);
            true
        } else {
            false // Drop if too many
        }
    }

    pub fn drain_batch(&self) -> Vec<PendingOpp> {
        if self
            .processing
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Vec::new(); // Another thread is processing
        }

        let mut pending = self.pending.write();
        let batch: Vec<_> = pending.drain(..).take(self.batch_size).collect();

        self.processing.store(false, Ordering::Release);
        batch
    }
}

// ============================================================================
// 4. HOT PATH OPTIMIZER - Skip unnecessary checks
// ============================================================================

pub struct HotPathOptimizer {
    // Known good pools (skip validation)
    trusted_pools: DashMap<Address, bool>,
    // Known bad tokens (skip immediately)
    blacklisted: DashMap<Address, bool>,
    // Minimum profit threshold (skip small opps)
    min_profit_wei: AtomicU64,
}

impl HotPathOptimizer {
    pub fn new(min_profit_eth: f64) -> Self {
        let min_wei = (min_profit_eth * 1e18) as u64;
        Self {
            trusted_pools: DashMap::with_capacity(5_000),
            blacklisted: DashMap::with_capacity(1_000),
            min_profit_wei: AtomicU64::new(min_wei),
        }
    }

    #[inline(always)]
    pub fn should_skip_pool(&self, pool: &Address) -> bool {
        // Fast path: if pool is trusted, don't skip
        if self.trusted_pools.contains_key(pool) {
            return false;
        }
        false // Unknown pools are evaluated
    }

    #[inline(always)]
    pub fn should_skip_token(&self, token: &Address) -> bool {
        self.blacklisted.contains_key(token)
    }

    #[inline(always)]
    pub fn is_profitable(&self, profit_wei: u64) -> bool {
        profit_wei >= self.min_profit_wei.load(Ordering::Relaxed)
    }

    pub fn trust_pool(&self, pool: Address) {
        self.trusted_pools.insert(pool, true);
    }

    pub fn blacklist_token(&self, token: Address) {
        self.blacklisted.insert(token, true);
    }
}

// ============================================================================
// 5. PARALLEL STRATEGY EXECUTOR
// ============================================================================

use tokio::sync::Semaphore;

pub struct ParallelExecutor {
    // Limit concurrent strategy evaluations
    semaphore: Arc<Semaphore>,
    // Track active strategies
    active_count: AtomicU64,
}

impl ParallelExecutor {
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            active_count: AtomicU64::new(0),
        }
    }

    pub async fn execute<F, T>(&self, f: F) -> Option<T>
    where
        F: std::future::Future<Output = T>,
    {
        // Try to acquire permit without blocking
        let permit = self.semaphore.try_acquire().ok()?;
        self.active_count.fetch_add(1, Ordering::Relaxed);

        let result = f.await;

        drop(permit);
        self.active_count.fetch_sub(1, Ordering::Relaxed);
        Some(result)
    }

    pub fn active_strategies(&self) -> u64 {
        self.active_count.load(Ordering::Relaxed)
    }
}

// ============================================================================
// 6. MEMORY POOL - Avoid heap allocations in hot path
// ============================================================================

pub struct MemoryPool<T: Default + Clone> {
    pool: RwLock<Vec<T>>,
    capacity: usize,
}

impl<T: Default + Clone> MemoryPool<T> {
    pub fn new(capacity: usize) -> Self {
        let mut pool = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            pool.push(T::default());
        }
        Self {
            pool: RwLock::new(pool),
            capacity,
        }
    }

    pub fn acquire(&self) -> Option<T> {
        self.pool.write().pop()
    }

    pub fn release(&self, item: T) {
        let mut pool = self.pool.write();
        if pool.len() < self.capacity {
            pool.push(item);
        }
    }
}

// ============================================================================
// 7. FAST HASH for pool lookups
// ============================================================================

use std::hash::{BuildHasherDefault, Hasher};

#[derive(Default)]
pub struct FastHasher(u64);

impl Hasher for FastHasher {
    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) {
        // FNV-1a hash - very fast for small keys
        for byte in bytes {
            self.0 ^= *byte as u64;
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }

    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0
    }
}

pub type FastBuildHasher = BuildHasherDefault<FastHasher>;

// ============================================================================
// 8. TIMING UTILITIES
// ============================================================================

use std::time::Instant;

pub struct LatencyTracker {
    start: Instant,
    checkpoints: RwLock<Vec<(&'static str, u64)>>,
}

impl LatencyTracker {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            checkpoints: RwLock::new(Vec::with_capacity(20)),
        }
    }

    #[inline(always)]
    pub fn checkpoint(&self, name: &'static str) {
        let elapsed = self.start.elapsed().as_micros() as u64;
        self.checkpoints.write().push((name, elapsed));
    }

    pub fn report(&self) -> Vec<(&'static str, u64)> {
        self.checkpoints.read().clone()
    }

    pub fn total_micros(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }
}

impl Default for LatencyTracker {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// 9. CPU AFFINITY HINT (for Linux deployments)
// ============================================================================

#[cfg(target_os = "linux")]
pub fn set_cpu_affinity(core_id: usize) -> Result<(), String> {
    use std::os::unix::io::AsRawFd;
    // Implementation would use libc::sched_setaffinity
    // For now, just a placeholder
    let _ = core_id;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn set_cpu_affinity(_core_id: usize) -> Result<(), String> {
    Ok(()) // No-op on Windows/Mac
}

// ============================================================================
// 10. SHARED GLOBAL INSTANCES
// ============================================================================

use once_cell::sync::Lazy;

pub static POOL_CACHE: Lazy<LockFreePoolCache> = Lazy::new(LockFreePoolCache::new);
pub static HOT_PATH: Lazy<HotPathOptimizer> = Lazy::new(|| HotPathOptimizer::new(0.001));
pub static PARALLEL_EXEC: Lazy<ParallelExecutor> = Lazy::new(|| ParallelExecutor::new(32));
pub static LATENCY: Lazy<LatencyTracker> = Lazy::new(LatencyTracker::new);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lock_free_cache() {
        let cache = LockFreePoolCache::new();
        let pool = Address::ZERO;
        cache.update_reserves(pool, 1000, 2000);
        assert_eq!(cache.get_reserves(&pool), Some((1000, 2000)));
    }

    #[test]
    fn test_hot_path() {
        let optimizer = HotPathOptimizer::new(0.01); // 0.01 ETH min
        assert!(!optimizer.is_profitable(1_000_000)); // 0.000001 ETH - not profitable
        assert!(optimizer.is_profitable(100_000_000_000_000_000)); // 0.1 ETH - profitable
    }

    #[test]
    fn test_batch_processor() {
        let processor = BatchProcessor::new(10);
        for i in 0..5 {
            processor.add(PendingOpp {
                pool: Address::ZERO,
                profit: U256::from(i),
                priority: i as u8,
            });
        }
        let batch = processor.drain_batch();
        assert_eq!(batch.len(), 5);
    }

    #[tokio::test]
    async fn test_parallel_executor() {
        let exec = ParallelExecutor::new(4);
        let result = exec.execute(async { 42 }).await;
        assert_eq!(result, Some(42));
    }
}
