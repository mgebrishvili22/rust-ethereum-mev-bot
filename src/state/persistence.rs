//! State Persistence Module
//!
//! Saves and loads pool discovery data to/from disk.
//! This eliminates the need for full re-discovery on every restart.
//!
//! PERFORMANCE IMPACT:
//! - Without cache: ~2 minutes startup (full discovery)
//! - With cache: <2 seconds startup (load from disk + incremental update)

use crate::state::pool::{supported_v3_factory, Pool, PoolVariant};
use alloy::primitives::{Address, B256};
use anyhow::{Context, Result};
use dashmap::DashSet;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, error, info, warn};

// ============================================================================
// CACHE STRUCTURE
// ============================================================================

/// Cached state data persisted to disk
#[derive(Debug, Serialize, Deserialize)]
pub struct PoolCache {
    /// Version for cache format compatibility
    pub version: u32,
    /// Block number when cache was saved
    pub last_block: u64,
    /// Timestamp when cache was saved
    pub saved_at: u64,
    /// Chain ID for safety
    pub chain_id: u64,
    /// Pool data keyed by the canonical 32-byte pool ID (address for V2/V3, poolId for V4).
    pub pools: HashMap<B256, Pool>,
    /// Statistics
    pub stats: CacheStats,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CacheStats {
    pub total_pools: usize,
    pub v2_pools: usize,
    pub v3_pools: usize,
    pub other_pools: usize,
}

impl PoolCache {
    /// Current cache format version
    const CURRENT_VERSION: u32 = 1;

    /// Create a new cache from current state
    pub fn new(pools: HashMap<B256, Pool>, last_block: u64, chain_id: u64) -> Self {
        let mut stats = CacheStats {
            total_pools: pools.len(),
            ..Default::default()
        };

        for pool in pools.values() {
            match &pool.variant {
                crate::state::pool::PoolVariant::UniswapV2(_) => stats.v2_pools += 1,
                crate::state::pool::PoolVariant::UniswapV3(_) => stats.v3_pools += 1,
                _ => stats.other_pools += 1,
            }
        }

        let saved_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        Self {
            version: Self::CURRENT_VERSION,
            last_block,
            saved_at,
            chain_id,
            pools,
            stats,
        }
    }

    /// Check if cache is valid for the given chain
    pub fn is_valid_for_chain(&self, chain_id: u64) -> bool {
        self.chain_id == chain_id && self.version == Self::CURRENT_VERSION
    }

    /// Check if cache is stale (older than max_age_secs)
    pub fn is_stale(&self, max_age_secs: u64) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        now - self.saved_at > max_age_secs
    }

    /// Get cache age in seconds
    pub fn age_secs(&self) -> u64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        now - self.saved_at
    }

    /// Get cache age formatted as human-readable string
    pub fn age_formatted(&self) -> String {
        let age = self.age_secs();
        if age < 60 {
            format!("{}s", age)
        } else if age < 3600 {
            format!("{}m", age / 60)
        } else if age < 86400 {
            format!("{}h", age / 3600)
        } else {
            format!("{}d", age / 86400)
        }
    }
}

// ============================================================================
// PERSISTENCE MANAGER
// ============================================================================

/// Handles saving and loading pool state from disk
pub struct StatePersistence {
    /// Directory for cache files
    cache_dir: String,
    /// Cache file name
    cache_file: String,
    /// Chain ID for validation
    chain_id: u64,
}

impl StatePersistence {
    /// Default cache directory
    pub const DEFAULT_CACHE_DIR: &'static str = "./data";
    /// Default cache file name
    pub const DEFAULT_CACHE_FILE: &'static str = "pools_cache.json";
    /// Maximum cache age before forcing full refresh (24 hours)
    pub const MAX_CACHE_AGE_SECS: u64 = 86400;

    /// Create a new persistence manager
    pub fn new(cache_dir: &str, chain_id: u64) -> Self {
        Self {
            cache_dir: cache_dir.to_string(),
            cache_file: Self::DEFAULT_CACHE_FILE.to_string(),
            chain_id,
        }
    }

    /// Get full path to cache file
    fn cache_path(&self) -> String {
        format!("{}/{}", self.cache_dir, self.cache_file)
    }

    /// Ensure cache directory exists
    fn ensure_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.cache_dir).context("Failed to create cache directory")?;
        Ok(())
    }

    // ========================================================================
    // SAVE METHODS
    // ========================================================================

    /// Save pools to disk (JSON format for debugging)
    pub fn save_pools(
        &self,
        pools: &dashmap::DashMap<B256, Pool>,
        last_block: u64,
    ) -> Result<()> {
        self.ensure_dir()?;

        let start = std::time::Instant::now();

        // Convert DashMap to HashMap for serialization
        let pools_map: HashMap<B256, Pool> = pools
            .iter()
            .map(|entry| (*entry.key(), entry.value().clone()))
            .collect();

        let cache = PoolCache::new(pools_map, last_block, self.chain_id);

        // Write to temp file first, then rename (atomic write)
        let temp_path = format!("{}.tmp", self.cache_path());
        let file = File::create(&temp_path).context("Failed to create temp cache file")?;
        let writer = BufWriter::new(file);

        serde_json::to_writer_pretty(writer, &cache).context("Failed to serialize cache")?;

        // Atomic rename
        fs::rename(&temp_path, self.cache_path()).context("Failed to rename temp cache file")?;

        let elapsed = start.elapsed();
        info!(
            " Saved {} pools to cache in {:?} (block {})",
            cache.stats.total_pools, elapsed, last_block
        );
        debug!(
            "   V2: {} | V3: {} | Other: {}",
            cache.stats.v2_pools, cache.stats.v3_pools, cache.stats.other_pools
        );

        Ok(())
    }

    /// Save pools using bincode (faster, smaller, but not human-readable)
    #[allow(dead_code)]
    pub fn save_pools_bincode(
        &self,
        pools: &dashmap::DashMap<B256, Pool>,
        last_block: u64,
    ) -> Result<()> {
        self.ensure_dir()?;

        let pools_map: HashMap<B256, Pool> = pools
            .iter()
            .map(|entry| (*entry.key(), entry.value().clone()))
            .collect();

        let cache = PoolCache::new(pools_map, last_block, self.chain_id);

        let bincode_path = format!("{}/pools_cache.bin", self.cache_dir);
        let temp_path = format!("{}.tmp", bincode_path);

        let file = File::create(&temp_path)?;
        let writer = BufWriter::new(file);

        bincode::serialize_into(writer, &cache)
            .context("Failed to serialize cache with bincode")?;

        fs::rename(&temp_path, &bincode_path)?;

        info!(" Saved {} pools to bincode cache", cache.stats.total_pools);

        Ok(())
    }

    // ========================================================================
    // LOAD METHODS
    // ========================================================================

    /// Load pools from disk
    pub fn load_pools(&self) -> Result<Option<PoolCache>> {
        let path = self.cache_path();

        if !Path::new(&path).exists() {
            info!(" No cache file found at {}", path);
            return Ok(None);
        }

        let start = std::time::Instant::now();

        let file = File::open(&path).context("Failed to open cache file")?;
        let reader = BufReader::new(file);

        let cache: PoolCache =
            serde_json::from_reader(reader).context("Failed to deserialize cache")?;

        // Validate cache
        if !cache.is_valid_for_chain(self.chain_id) {
            warn!(
                " Cache invalid: chain_id mismatch (cache: {}, expected: {}) or version mismatch",
                cache.chain_id, self.chain_id
            );
            return Ok(None);
        }

        let elapsed = start.elapsed();
        info!(
            " Loaded {} pools from cache in {:?}",
            cache.stats.total_pools, elapsed
        );
        info!(
            "   Cache age: {} | Last block: {}",
            cache.age_formatted(),
            cache.last_block
        );
        debug!(
            "   V2: {} | V3: {} | Other: {}",
            cache.stats.v2_pools, cache.stats.v3_pools, cache.stats.other_pools
        );

        if cache.is_stale(Self::MAX_CACHE_AGE_SECS) {
            warn!(" Cache is stale (>24h old). Full refresh recommended.");
        }

        Ok(Some(cache))
    }

    /// Load pools from bincode format (faster)
    #[allow(dead_code)]
    pub fn load_pools_bincode(&self) -> Result<Option<PoolCache>> {
        let path = format!("{}/pools_cache.bin", self.cache_dir);

        if !Path::new(&path).exists() {
            return Ok(None);
        }

        let file = File::open(&path)?;
        let reader = BufReader::new(file);

        let cache: PoolCache =
            bincode::deserialize_from(reader).context("Failed to deserialize bincode cache")?;

        if !cache.is_valid_for_chain(self.chain_id) {
            return Ok(None);
        }

        info!(
            " Loaded {} pools from bincode cache",
            cache.stats.total_pools
        );

        Ok(Some(cache))
    }

    // ========================================================================
    // UTILITY METHODS
    // ========================================================================

    /// Check if cache exists
    pub fn cache_exists(&self) -> bool {
        Path::new(&self.cache_path()).exists()
    }

    /// Delete cache file
    pub fn clear_cache(&self) -> Result<()> {
        let path = self.cache_path();
        if Path::new(&path).exists() {
            fs::remove_file(&path)?;
            info!(" Cleared cache file");
        }
        Ok(())
    }

    /// Get cache file size in bytes
    pub fn cache_size(&self) -> Option<u64> {
        fs::metadata(self.cache_path()).ok().map(|m| m.len())
    }
}

// ============================================================================
// STATE INTEGRATION
// ============================================================================

impl crate::state::State {
    /// Save current state to disk
    pub fn save_to_disk(&self, persistence: &StatePersistence, last_block: u64) -> Result<()> {
        persistence.save_pools(&self.pools, last_block)
    }

    /// Load state from disk cache
    /// Returns the last block number from cache (for incremental discovery)
    pub fn load_from_disk(&self, persistence: &StatePersistence) -> Result<Option<u64>> {
        match persistence.load_pools()? {
            Some(cache) => {
                let last_block = cache.last_block;

                // Load pools into DashMap - mark all as needing refresh (V53 fix)
                for (pool_id, mut pool) in cache.pools {
                    pool.last_updated_block = 0; // Force refresh on startup
                    self.pools.insert(pool_id, pool);
                }

                info!(" State loaded from cache: {} pools", self.pools.len());
                Ok(Some(last_block))
            }
            None => Ok(None),
        }
    }
}

// ============================================================================
// GRACEFUL SHUTDOWN HOOK
// ============================================================================

/// Shutdown handler that saves state on graceful exit
pub struct ShutdownHandler {
    persistence: StatePersistence,
    state: crate::state::State,
}

impl ShutdownHandler {
    pub fn new(persistence: StatePersistence, state: crate::state::State) -> Self {
        Self { persistence, state }
    }

    /// Save state and perform cleanup
    pub async fn shutdown(&self, current_block: u64) {
        info!(" Graceful shutdown initiated...");

        match self.state.save_to_disk(&self.persistence, current_block) {
            Ok(_) => info!(" State saved successfully"),
            Err(e) => error!(" Failed to save state: {}", e),
        }
    }
}

/// Durable append-only registry for pools discovered while the bot is running.
/// The main pool snapshot can be rebuilt or replaced independently; this registry
/// preserves newly hydrated V2/V3/V4 pool identities across bot restarts.
#[derive(Clone)]
pub struct DiscoveredPoolRegistry {
    path: PathBuf,
    known_ids: Arc<DashSet<B256>>,
    write_lock: Arc<std::sync::Mutex<()>>,
}

impl DiscoveredPoolRegistry {
    pub fn new(chain_id: u64) -> Self {
        Self::with_path(
            chain_id,
            PathBuf::from(format!("data/discovered_pools_chain_{}.jsonl", chain_id)),
        )
    }

    fn with_path(_chain_id: u64, path: PathBuf) -> Self {
        Self {
            path,
            known_ids: Arc::new(DashSet::new()),
            write_lock: Arc::new(std::sync::Mutex::new(())),
        }
    }

    /// Restore discovered pools and mark them as priority pools so their state is
    /// refreshed after startup instead of aging out of the active route graph.
    pub fn load_into_state(&self, state: &crate::state::State) -> usize {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return 0,
            Err(error) => {
                warn!("[POOL-REGISTRY] unable to open {}: {}", self.path.display(), error);
                return 0;
            }
        };

        let mut loaded = 0usize;
        for (line_no, line) in BufReader::new(file).lines().enumerate() {
            let line = match line {
                Ok(line) if !line.trim().is_empty() => line,
                Ok(_) => continue,
                Err(error) => {
                    warn!("[POOL-REGISTRY] read error at line {}: {}", line_no + 1, error);
                    continue;
                }
            };
            let mut pool: crate::state::pool::Pool = match serde_json::from_str(&line) {
                Ok(pool) => pool,
                Err(error) => {
                    warn!("[POOL-REGISTRY] ignoring malformed line {}: {}", line_no + 1, error);
                    continue;
                }
            };

            // Legacy discovered-pool records do not persist the factory or
            // implementation fingerprint. A V2-shaped entry can therefore be
            // a Solidly/stable pair misclassified as constant-product V2.
            // Rehydrate V2 pools through on-chain factory validation instead
            // of allowing an unverified cache record into the route graph.
            if matches!(
                pool.variant,
                PoolVariant::UniswapV2(_)
            ) {
                warn!(
                    "[POOL-REGISTRY] skipping unverified legacy V2 cache entry line={} address={}",
                    line_no + 1,
                    pool.address
                );
                continue;
            }
            if let PoolVariant::UniswapV3(v3) = &pool.variant {
                if v3
                    .factory
                    .map_or(true, |factory| !supported_v3_factory(factory))
                {
                    warn!(
                        "[POOL-REGISTRY] skipping unverified V3 cache entry line={} address={} factory={:?}",
                        line_no + 1,
                        pool.address,
                        v3.factory
                    );
                    continue;
                }
            }

            let id = pool.get_id();
            if !self.known_ids.insert(id) {
                continue;
            }
            pool.last_updated_block = 0;
            state.update_pool(pool);
            // Restored pools start stale but remain in the rotating refresh set;
            // otherwise entries beyond an arbitrary prefix never become usable.
            state.mark_priority_pool(id);
            loaded += 1;
        }

        if loaded > 0 {
            info!("[POOL-REGISTRY] restored {} discovered pools from {}", loaded, self.path.display());
        }
        loaded
    }

    /// Append a newly discovered pool once. sync_data ensures the registry survives
    /// a process restart even when shutdown is abrupt.
    pub fn persist(&self, pool: &crate::state::pool::Pool) -> Result<bool> {
        use crate::state::pool::PoolVariant;

        // The current persisted Pool schema does not retain the V2 factory.
        // Persisting a validated V2 pool would therefore create a record that
        // cannot be safely restored after restart.
        if !matches!(
            &pool.variant,
            PoolVariant::UniswapV3(_) | PoolVariant::UniswapV4(_)
        ) {
            return Ok(false);
        }
        let id = pool.get_id();
        if !self.known_ids.insert(id) {
            return Ok(false);
        }

        let result = (|| -> Result<()> {
            let _guard = self.write_lock.lock().map_err(|_| anyhow::anyhow!("pool registry writer lock poisoned"))?;
            if let Some(parent) = self.path.parent() {
                fs::create_dir_all(parent).context("create discovered-pool registry directory")?;
            }
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .with_context(|| format!("open {}", self.path.display()))?;
            serde_json::to_writer(&mut file, pool).context("serialize discovered pool")?;
            file.write_all(b"\n").context("append discovered-pool delimiter")?;
            file.sync_data().context("sync discovered-pool registry")?;
            Ok(())
        })();

        if let Err(error) = result {
            self.known_ids.remove(&id);
            return Err(error);
        }

        info!("[POOL-REGISTRY] persisted new pool_id={:?} address={:?} kind={}", id, pool.address, match &pool.variant {
            PoolVariant::UniswapV2(_) => "v2",
            PoolVariant::UniswapV3(_) => "v3",
            PoolVariant::UniswapV4(_) => "v4",
            _ => "unsupported",
        });
        Ok(true)
    }
}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::pool::{PoolVariant, UniswapV2Pool};
    use alloy::primitives::address;

    #[test]
    fn test_cache_age_formatting() {
        let mut cache = PoolCache::new(HashMap::new(), 0, 1);

        // Fresh cache
        assert!(cache.age_formatted().ends_with('s'));

        // 5 minutes ago
        cache.saved_at -= 300;
        assert!(cache.age_formatted().ends_with('m'));

        // 2 hours ago
        cache.saved_at -= 7200;
        assert!(cache.age_formatted().ends_with('h'));

        // 2 days ago
        cache.saved_at -= 172800;
        assert!(cache.age_formatted().ends_with('d'));
    }

    #[test]
    fn test_cache_staleness() {
        let mut cache = PoolCache::new(HashMap::new(), 0, 1);

        assert!(!cache.is_stale(86400)); // Not stale if max age is 24h

        cache.saved_at -= 86500; // 24h + 100s ago
        assert!(cache.is_stale(86400)); // Now stale
    }

    #[test]
    fn test_cache_chain_validation() {
        let cache = PoolCache::new(HashMap::new(), 0, 1); // Chain ID 1

        assert!(cache.is_valid_for_chain(1)); // Mainnet
        assert!(!cache.is_valid_for_chain(5)); // Goerli
    }

    #[test]
    fn test_cache_stats() {
        let mut pools = HashMap::new();

        // Add a V2 pool
        let pool = Pool {
                address: address!("0000000000000000000000000000000000000001"),
                token0: address!("0000000000000000000000000000000000000002"),
                token1: address!("0000000000000000000000000000000000000003"),
                variant: PoolVariant::UniswapV2(UniswapV2Pool {
                    reserve0: 1000,
                    reserve1: 1000,
                    fee: 30,
                }),
                last_updated_block: 0,
            };
        pools.insert(pool.get_id(), pool);

        let cache = PoolCache::new(pools, 12345, 1);

        assert_eq!(cache.stats.total_pools, 1);
        assert_eq!(cache.stats.v2_pools, 1);
        assert_eq!(cache.stats.v3_pools, 0);
    }

    #[test]
    fn discovered_pool_registry_skips_unverified_legacy_v2_state() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("mev-pool-registry-{unique}.jsonl"));
        let registry = DiscoveredPoolRegistry::with_path(1, path.clone());
        let pool = Pool {
            address: address!("0000000000000000000000000000000000000001"),
            token0: address!("0000000000000000000000000000000000000002"),
            token1: address!("0000000000000000000000000000000000000003"),
            variant: PoolVariant::UniswapV2(UniswapV2Pool {
                reserve0: 1_000_000,
                reserve1: 2_000_000,
                fee: 30,
            }),
            last_updated_block: 123,
        };

        assert_eq!(registry.persist(&pool).unwrap(), false);
        assert_eq!(registry.persist(&pool).unwrap(), false);

        let restored_state = crate::state::State::new();
        let restored_registry = DiscoveredPoolRegistry::with_path(1, path.clone());
        assert_eq!(restored_registry.load_into_state(&restored_state), 0);
        assert!(restored_state.get_pool(&pool.address).is_none());
        assert!(!restored_state.priority_pools.contains_key(&pool.get_id()));

        let _ = fs::remove_file(path);
    }
}
