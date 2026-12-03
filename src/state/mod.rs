pub mod loader;
pub mod persistence;
pub mod pool;
pub mod discovery;
pub mod advanced_discovery;
pub mod ondemand;
pub mod multicall;
pub mod v3_reserve_refresher;
pub mod shadow;
pub mod v4_init_index;

use alloy::primitives::{Address, U256, B256};
use dashmap::DashMap;
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::Direction;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Instant, Duration};
use tokio::sync::RwLock;

use crate::state::pool::Pool;
use crate::pool_graph::TokenPoolGraph;
use self::shadow::ShadowPoolState;

/// Per-pool ordering watermark for canonical logs and end-of-block snapshots.
/// Snapshots use MAX indices because they represent the state after every log
/// in `block_number`; a late WS notification from that block must not be replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolStateVersion {
    pub block_number: u64,
    pub block_hash: Option<B256>,
    pub transaction_index: u64,
    pub log_index: u64,
}

impl PoolStateVersion {
    fn end_of_block(block_number: u64, block_hash: Option<B256>) -> Self {
        Self {
            block_number,
            block_hash,
            transaction_index: u64::MAX,
            log_index: u64::MAX,
        }
    }

    fn event(block_number: u64, block_hash: Option<B256>, tx: u64, log: u64) -> Self {
        Self {
            block_number,
            block_hash,
            transaction_index: tx,
            log_index: log,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolStateWriteResult {
    Applied,
    Stale,
    Reorg,
    UnknownPool,
    Unsupported,
}

#[derive(Debug, Clone, Copy)]
pub struct CanonicalHead {
    pub number: u64,
    pub hash: B256,
}

#[derive(Debug, Clone)]
pub struct CanonicalPoolState {
    pub pool: Pool,
    pub version: Option<PoolStateVersion>,
    pub version_is_canonical: bool,
    pub cursor_is_end_of_block: bool,
}

#[derive(Debug, Clone)]
pub struct CanonicalPoolSnapshot {
    pub head: Option<CanonicalHead>,
    pub history: BTreeMap<u64, B256>,
    pub pools: HashMap<Address, CanonicalPoolState>,
}

/// The Global State Manager
/// 
/// Central repository for all on-chain pool states, token mappings,
/// and the high-performance pool graph used by strategies.
#[derive(Clone)]
pub struct State {
    /// Chain identity for chain-specific discovery and durable metadata stores.
    pub chain_id: u64,
    /// Pool ID (B256) -> Current on-chain pool state
    pub pools: Arc<DashMap<B256, Pool>>,
    
    /// token address -> node index in petgraph
    pub graph: Arc<DashMap<Address, NodeIndex>>,
    
    /// Global pool graph for pathfinding (rebuilt periodically)
    pub pool_graph: Arc<parking_lot::RwLock<TokenPoolGraph>>,
    
    /// Shadow state overlay for pending tx prediction
    pub shadow: Arc<ShadowPoolState>,
    
    /// Phantom filter to temporarily ignore failing pools (DoS protection)
    pub phantom_filter: Arc<DashMap<B256, Instant>>,
    
    /// Current latest block height
    pub latest_block: Arc<std::sync::atomic::AtomicU64>,

    /// Pool version cursors are kept beside the runtime state (rather than in
    /// the serialized pool schema) so old caches remain readable. The lock
    /// makes the pool value and its cursor one atomic update across WS and RPC.
    pub pool_state_versions: Arc<DashMap<B256, PoolStateVersion>>,
    pub pool_state_update_lock: Arc<parking_lot::Mutex<()>>,
    /// Bounded canonical ancestry and its exact head, published while holding
    /// `pool_state_update_lock` so route readers can pin ancestry with pools.
    canonical_header_history: Arc<parking_lot::RwLock<(Option<CanonicalHead>, BTreeMap<u64, B256>)>>,
    /// Pools invalidated by a removed/unorderable log stay out of delta updates
    /// until an authoritative snapshot repairs them.
    pub invalid_pool_states: Arc<DashMap<B256, ()>>,

    /// V37: Start time of the current slot (for sniping)
    pub block_start_time: Arc<parking_lot::RwLock<Instant>>,

    /// Cache for on-demand checked pairs: (TokenA, TokenB) -> BlockNumber
    pub ondemand_checked: Arc<DashMap<(Address, Address), u64>>,

    /// Known-active pools (harvested from competitor txs / discovery) that MUST be
    /// refreshed every block regardless of liquidity rank. Without this, harvested
    /// long-tail pools fall outside the top-N per-block refresh, go stale, and get
    /// rejected by the strategies' freshness gates — so coverage we add becomes unusable.
    pub priority_pools: Arc<DashMap<B256, ()>>,

    /// V3 pools whose bounded quote failed. The next canonical head gives these
    /// pools first claim on the bounded exact-tick refresh budget; existing tick
    /// windows request deeper hydration in the failed swap direction.
    pub v3_tick_refresh_demand: Arc<DashMap<B256, (u64, bool, bool, bool, bool)>>,

    /// Optional append-only registry for pools discovered during this run.
    pub discovered_pool_registry: Option<crate::state::persistence::DiscoveredPoolRegistry>,
}

impl State {
    pub fn new() -> Self {
        Self::build(None, 1)
    }

    /// Create mainnet/runtime state with persistent storage for discovered pools.
    pub fn new_persistent(chain_id: u64) -> Self {
        let registry = crate::state::persistence::DiscoveredPoolRegistry::new(chain_id);
        let state = Self::build(Some(registry.clone()), chain_id);
        registry.load_into_state(&state);
        state
    }

    fn build(
        registry: Option<crate::state::persistence::DiscoveredPoolRegistry>,
        chain_id: u64,
    ) -> Self {
        Self {
            chain_id,
            pools: Arc::new(DashMap::with_capacity(50_000)),
            graph: Arc::new(DashMap::new()),
            pool_graph: Arc::new(parking_lot::RwLock::new(TokenPoolGraph::new())),
            shadow: Arc::new(ShadowPoolState::new()),
            phantom_filter: Arc::new(DashMap::new()),
            latest_block: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            pool_state_versions: Arc::new(DashMap::with_capacity(50_000)),
            pool_state_update_lock: Arc::new(parking_lot::Mutex::new(())),
            canonical_header_history: Arc::new(parking_lot::RwLock::new((None, BTreeMap::new()))),
            invalid_pool_states: Arc::new(DashMap::new()),
            block_start_time: Arc::new(parking_lot::RwLock::new(Instant::now())),
            ondemand_checked: Arc::new(DashMap::new()),
            priority_pools: Arc::new(DashMap::new()),
            v3_tick_refresh_demand: Arc::new(DashMap::new()),
            discovered_pool_registry: registry,
        }
    }

    /// Mark a pool as always-refresh (known-active, e.g. harvested from a competitor).
    pub fn mark_priority_pool(&self, id: B256) {
        self.priority_pools.insert(id, ());
    }

    /// Snapshot of all priority pool ids (for the per-block refresher to always include).
    pub fn priority_pool_ids(&self) -> Vec<B256> {
        self.priority_pools.iter().map(|e| *e.key()).collect()
    }

    /// Request a same-head initialized-tick refresh after a fail-closed V3 quote.
    pub fn request_v3_tick_refresh(
        &self,
        id: B256,
        block: u64,
        zero_for_one: bool,
        expand_past_nearest: bool,
    ) {
        self.v3_tick_refresh_demand
            .entry(id)
            .and_modify(|demand| {
                if block > demand.0 {
                    *demand = (
                        block,
                        zero_for_one,
                        !zero_for_one,
                        zero_for_one && expand_past_nearest,
                        !zero_for_one && expand_past_nearest,
                    );
                } else if block == demand.0 {
                    demand.1 |= zero_for_one;
                    demand.2 |= !zero_for_one;
                    demand.3 |= zero_for_one && expand_past_nearest;
                    demand.4 |= !zero_for_one && expand_past_nearest;
                }
            })
            .or_insert((
                block,
                zero_for_one,
                !zero_for_one,
                zero_for_one && expand_past_nearest,
                !zero_for_one && expand_past_nearest,
            ));
    }

    /// Return recently requested tick windows. A request is kept for the next
    /// head only; a repeated quote failure refreshes its request age naturally.
    pub fn v3_tick_refresh_demand_ids(&self, current_block: u64) -> Vec<B256> {
        let mut ids = Vec::new();
        let mut stale = Vec::new();
        for entry in self.v3_tick_refresh_demand.iter() {
            if entry.value().0 >= current_block.saturating_sub(1) {
                ids.push(*entry.key());
            } else {
                stale.push(*entry.key());
            }
        }
        for id in stale {
            self.v3_tick_refresh_demand.remove(&id);
        }
        ids.sort_unstable();
        ids
    }

    /// Which swap directions have requested deeper bitmap coverage recently.
    pub fn v3_tick_refresh_directions(
        &self,
        id: B256,
        current_block: u64,
    ) -> (bool, bool, bool, bool) {
        self.v3_tick_refresh_demand
            .get(&id)
            .filter(|demand| demand.0 >= current_block.saturating_sub(1))
            .map(|demand| (demand.1, demand.2, demand.3, demand.4))
            .unwrap_or((false, false, false, false))
    }

    pub fn clear_v3_tick_refresh_demand(&self, id: B256) {
        self.v3_tick_refresh_demand.remove(&id);
    }

    pub fn update_pool(&self, pool: Pool) {
        let _guard = self.pool_state_update_lock.lock();
        let id = pool.get_id();
        // A delayed discovery/cache write must not replace newer canonical
        // state. New pools and equal-height metadata refreshes remain allowed.
        if let Some(current) = self.pools.get(&id) {
            if pool.last_updated_block < current.last_updated_block {
                return;
            }
        }
        if let Some(version) = self.pool_state_versions.get(&id) {
            if version.block_number > pool.last_updated_block
                || (version.block_number == pool.last_updated_block
                    && (version.transaction_index, version.log_index) != (u64::MAX, u64::MAX))
            {
                // A generic discovery/cache write has no transaction/log
                // ordering metadata; it cannot safely replace an event-derived
                // value at the same block.
                return;
            }
        }
        self.pool_state_versions.insert(
            id,
            PoolStateVersion::end_of_block(pool.last_updated_block, None),
        );
        if pool.last_updated_block > 0 {
            self.invalid_pool_states.remove(&id);
        }
        self.pools.insert(id, pool);
    }

    /// Atomically apply one canonical log delta if it is newer than the pool's
    /// snapshot/log watermark. `removed` notifications invalidate the pool and
    /// force it through a later canonical refresh instead of replaying a delta.
    pub fn apply_pool_log<F>(
        &self,
        id: B256,
        block_number: u64,
        block_hash: Option<B256>,
        transaction_index: Option<u64>,
        log_index: Option<u64>,
        removed: bool,
        apply: F,
    ) -> PoolStateWriteResult
    where
        F: FnOnce(&mut Pool) -> bool,
    {
        let _guard = self.pool_state_update_lock.lock();
        let Some(mut pool) = self.pools.get_mut(&id) else {
            return PoolStateWriteResult::UnknownPool;
        };
        if self.invalid_pool_states.contains_key(&id) {
            return PoolStateWriteResult::Stale;
        }
        let current = self
            .pool_state_versions
            .get(&id)
            .map(|version| *version)
            .unwrap_or_else(|| PoolStateVersion::end_of_block(pool.last_updated_block, None));

        if removed {
            pool.last_updated_block = 0;
            self.pool_state_versions.remove(&id);
            self.invalid_pool_states.insert(id, ());
            return PoolStateWriteResult::Reorg;
        }
        let (Some(transaction_index), Some(log_index)) = (transaction_index, log_index) else {
            pool.last_updated_block = 0;
            self.pool_state_versions.remove(&id);
            self.invalid_pool_states.insert(id, ());
            return PoolStateWriteResult::Reorg;
        };

        if current.block_number > block_number {
            return PoolStateWriteResult::Stale;
        }

        if current.block_number == block_number {
            if matches!((current.block_hash, block_hash), (Some(old), Some(new)) if old != new) {
                // Same height, different canonical hash: don't try to apply a
                // delta to state from the orphaned branch.
                pool.last_updated_block = 0;
                self.pool_state_versions.remove(&id);
                self.invalid_pool_states.insert(id, ());
                return PoolStateWriteResult::Reorg;
            }

            let incoming_position = (transaction_index, log_index);
            let current_position = (current.transaction_index, current.log_index);
            if incoming_position <= current_position {
                return PoolStateWriteResult::Stale;
            }
        }

        if !apply(&mut pool) {
            return PoolStateWriteResult::Unsupported;
        }
        pool.last_updated_block = pool.last_updated_block.max(block_number);
        self.pool_state_versions.insert(
            id,
            PoolStateVersion::event(block_number, block_hash, transaction_index, log_index),
        );
        PoolStateWriteResult::Applied
    }

    /// Commit an RPC snapshot pinned to a concrete block hash. A newer log that
    /// landed while the RPC was in flight wins; otherwise the snapshot advances
    /// the watermark to end-of-block so delayed same-block logs are discarded.
    pub fn update_pool_from_snapshot<F>(
        &self,
        id: B256,
        block_number: u64,
        block_hash: B256,
        update: F,
    ) -> bool
    where
        F: FnOnce(&mut Pool),
    {
        let _guard = self.pool_state_update_lock.lock();
        let Some(mut pool) = self.pools.get_mut(&id) else {
            return false;
        };
        let current = self
            .pool_state_versions
            .get(&id)
            .map(|version| *version)
            .unwrap_or_else(|| PoolStateVersion::end_of_block(pool.last_updated_block, None));
        if pool.last_updated_block > block_number || current.block_number > block_number {
            return false;
        }

        update(&mut pool);
        pool.last_updated_block = block_number;
        self.pool_state_versions.insert(
            id,
            PoolStateVersion::end_of_block(block_number, Some(block_hash)),
        );
        self.invalid_pool_states.remove(&id);
        true
    }

    /// Returns true only when an RPC snapshot at or after `minimum_block` has
    /// closed the pool's log watermark. Event deltas alone are insufficient for
    /// pool fields that are not represented in the event payload.
    pub fn has_end_of_block_snapshot(&self, id: B256, minimum_block: u64) -> bool {
        if self.invalid_pool_states.contains_key(&id) {
            return false;
        }
        self.pool_state_versions.get(&id).is_some_and(|version| {
            version.block_number >= minimum_block
                && version.block_hash.is_some()
                && version.transaction_index == u64::MAX
                && version.log_index == u64::MAX
        })
    }

    /// Invalidate cached values touched at or after a reorg fork point. This is
    /// intentionally conservative: strategies must wait for pinned snapshots to
    /// repair these pools instead of simulating against an orphaned branch.
    pub fn invalidate_pool_states_from_block(&self, fork_block: u64) -> usize {
        let _guard = self.pool_state_update_lock.lock();
        let mut invalidated = Vec::new();
        for mut entry in self.pools.iter_mut() {
            if entry.last_updated_block >= fork_block && entry.last_updated_block > 0 {
                let id = *entry.key();
                entry.last_updated_block = 0;
                invalidated.push(id);
            }
        }
        for id in &invalidated {
            self.pool_state_versions.remove(id);
            self.invalid_pool_states.insert(*id, ());
        }
        invalidated.len()
    }

    pub fn invalid_pool_ids(&self) -> Vec<B256> {
        self.invalid_pool_states.iter().map(|entry| *entry.key()).collect()
    }

    /// Add a pool learned by a discovery or hydration path, persist the
    /// safely restorable subset, and prioritize it for bounded state refreshes.
    pub fn register_discovered_pool(&self, pool: Pool) {
        let id = pool.get_id();
        let persistable = matches!(
            &pool.variant,
            crate::state::pool::PoolVariant::UniswapV2(_)
                | crate::state::pool::PoolVariant::UniswapV3(_)
                | crate::state::pool::PoolVariant::UniswapV4(_)
        );
        self.update_pool(pool.clone());
        if persistable {
            self.persist_discovered_pool(&pool);
            // A newly hydrated pool has a current reserve snapshot and should
            // participate in route search immediately. Waiting for the periodic
            // full graph rebuild hid it for up to one shared-RPC refresh interval.
            if pool.last_updated_block > 0 {
                self.pool_graph
                    .write()
                    .upsert_pool(id, pool.token0, pool.token1);
            }
            // The refresher already bounds each RPC batch and rotates through
            // priority IDs, so a separate first-4,000-pools cutoff only starves
            // pools discovered later.
            self.mark_priority_pool(id);
        }
    }

    pub fn persist_discovered_pool(&self, pool: &Pool) {
        if let Some(registry) = &self.discovered_pool_registry {
            if let Err(error) = registry.persist(pool) {
                tracing::warn!("[POOL-REGISTRY] failed to persist pool {:?}: {}", pool.address, error);
            }
        }
    }

    pub fn get_pool_by_id(&self, id: &B256) -> Option<Pool> {
        self.pools.get(id).map(|p| p.clone())
    }

    pub fn get_pool(&self, address: &Address) -> Option<Pool> {
        // Fallback for V2/V3: convert address to B256
        let mut id_bytes = [0u8; 32];
        id_bytes[12..32].copy_from_slice(address.as_slice());
        let id = B256::from(id_bytes);
        self.pools.get(&id).map(|p| p.clone())
    }

    /// Clone all pools for one route while state writers that use the canonical
    /// update lock are excluded. A route assembled from these clones cannot mix
    /// pre-update and post-update values across its hops.
    pub fn snapshot_route_pools(&self, addresses: &[Address]) -> Option<Vec<Pool>> {
        let _guard = self.pool_state_update_lock.lock();
        addresses
            .iter()
            .map(|address| {
                let pool = self.get_pool(address)?;
                if self.invalid_pool_states.contains_key(&pool.get_id()) {
                    return None;
                }
                Some(pool)
            })
            .collect()
    }

    /// Replace the retained canonical ancestry after main has reconciled any
    /// reorg. Callers hold no state lock; this method serializes publication
    /// with pool writers and route snapshots.
    pub fn publish_canonical_headers(&self, head: CanonicalHead, history: &BTreeMap<u64, B256>) {
        let _guard = self.pool_state_update_lock.lock();
        let mut bounded = history.clone();
        while bounded.len() > 256 {
            if let Some(oldest) = bounded.keys().next().copied() {
                bounded.remove(&oldest);
            } else {
                break;
            }
        }
        if bounded.get(&head.number) != Some(&head.hash) {
            bounded.insert(head.number, head.hash);
        }
        while bounded.len() > 256 {
            if let Some(oldest) = bounded.keys().next().copied() {
                bounded.remove(&oldest);
            } else {
                break;
            }
        }
        *self.canonical_header_history.write() = (Some(head), bounded);
    }

    /// Pool values, version cursors, head, and canonical ancestry are captured
    /// under the same writer lock. A missing/unknown version is explicitly
    /// marked unprovable instead of being inferred from pool height.
    pub fn snapshot_canonical_pool_state(&self) -> CanonicalPoolSnapshot {
        let _guard = self.pool_state_update_lock.lock();
        let (head, history) = self.canonical_header_history.read().clone();
        let pools = self.pools.iter().filter_map(|entry| {
            let pool = entry.value().clone();
            if self.invalid_pool_states.contains_key(&pool.get_id()) {
                return None;
            }
            let version = self.pool_state_versions.get(&pool.get_id()).map(|v| *v);
            let version_is_canonical = version
                .and_then(|v| v.block_hash.map(|hash| (v.block_number, hash)))
                .is_some_and(|(number, hash)| history.get(&number) == Some(&hash));
            let cursor_is_end_of_block = version.is_some_and(|v| {
                v.transaction_index == u64::MAX && v.log_index == u64::MAX
            });
            Some((pool.address, CanonicalPoolState {
                pool,
                version,
                version_is_canonical,
                cursor_is_end_of_block,
            }))
        }).collect();
        CanonicalPoolSnapshot { head, history, pools }
    }

    pub fn canonical_head(&self) -> Option<CanonicalHead> {
        let _guard = self.pool_state_update_lock.lock();
        self.canonical_header_history.read().0
    }

    pub fn contains_pool(&self, address: &Address) -> bool {
        let mut id_bytes = [0u8; 32];
        id_bytes[12..32].copy_from_slice(address.as_slice());
        let id = B256::from(id_bytes);
        self.pools.contains_key(&id)
    }

    pub fn get_pool_shadowed(&self, id: &B256) -> Option<Pool> {
        self.shadow.get_pool_by_id_with_shadow(id, &self.pools)
    }

    pub fn get_pool_shadowed_address(&self, address: &Address) -> Option<Pool> {
        let mut id_bytes = [0u8; 32];
        id_bytes[12..32].copy_from_slice(address.as_slice());
        let id = B256::from(id_bytes);
        self.get_pool_shadowed(&id)
    }

    pub fn ensure_token_node(&self, token: Address) {
        // No-op for TokenPoolGraph
    }
    pub fn is_pool_blacklisted(&self, id: &B256) -> bool {
        if let Some(timestamp) = self.phantom_filter.get(id) {
            if timestamp.elapsed() < Duration::from_secs(60) {
                return true;
            } else {
                drop(timestamp);
                self.phantom_filter.remove(id);
            }
        }
        false
    }

    pub fn is_pool_blacklisted_address(&self, address: &Address) -> bool {
        let mut id_bytes = [0u8; 32];
        id_bytes[12..32].copy_from_slice(address.as_slice());
        let id = B256::from(id_bytes);
        self.is_pool_blacklisted(&id)
    }

    pub fn record_failure(&self, pools: &[B256], _block: u64) {
        let now = Instant::now();
        for id in pools {
            self.phantom_filter.insert(*id, now);
        }
    }

    pub fn record_hard_failure(&self, pools: &[B256], _block: u64) {
        let long_penalty = Instant::now() + Duration::from_secs(300);
        for id in pools {
            self.phantom_filter.insert(*id, long_penalty);
        }
    }

    pub fn find_all_pool_ids_for_pair(&self, token0: &Address, token1: &Address) -> Vec<B256> {
        self.pools
            .iter()
            .filter(|entry| {
                let p = entry.value();
                (p.token0 == *token0 && p.token1 == *token1) || (p.token0 == *token1 && p.token1 == *token0)
            })
            .map(|entry| *entry.key())
            .collect()
    }

    pub fn find_all_pool_ids_for_token(&self, token: &Address) -> Vec<B256> {
        self.pools
            .iter()
            .filter(|entry| {
                let p = entry.value();
                p.token0 == *token || p.token1 == *token
            })
            .map(|entry| *entry.key())
            .collect()
    }

    /// Legacy compat - returns addresses. Caution: ambiguous for V4/Balancer!
    pub fn find_all_pools_for_pair(&self, token0: &Address, token1: &Address) -> Vec<Address> {
        self.pools
            .iter()
            .filter(|entry| {
                let p = entry.value();
                (p.token0 == *token0 && p.token1 == *token1) || (p.token0 == *token1 && p.token1 == *token0)
            })
            .map(|entry| entry.value().address)
            .collect()
    }

    pub async fn rebuild_pool_graph(&self, block_number: u64) {
        let mut graph = self.pool_graph.write();
        graph.rebuild_from_fresh_pools(&self.pools, block_number);
    }
}

// Implement standard REVM DatabaseRef traits to allow State to be used directly in simulations
impl revm::DatabaseRef for State {
    type Error = std::convert::Infallible;

    fn basic_ref(
        &self,
        _address: revm::primitives::Address,
    ) -> Result<Option<revm::state::AccountInfo>, Self::Error> {
        Ok(None)
    }

    fn code_by_hash_ref(
        &self,
        _code_hash: revm::primitives::B256,
    ) -> Result<revm::bytecode::Bytecode, Self::Error> {
        Ok(revm::bytecode::Bytecode::default())
    }

    fn storage_ref(
        &self,
        _address: revm::primitives::Address,
        _index: revm::primitives::U256,
    ) -> Result<revm::primitives::U256, Self::Error> {
        Ok(revm::primitives::U256::ZERO)
    }

    fn block_hash_ref(&self, _number: u64) -> Result<revm::primitives::B256, Self::Error> {
        Ok(revm::primitives::B256::ZERO)
    }
}

#[cfg(test)]
mod v3_tick_refresh_demand_tests {
    use super::State;
    use alloy::primitives::B256;

    #[test]
    fn tick_refresh_demand_survives_one_head_then_expires_or_clears() {
        let state = State::new();
        let pool = B256::repeat_byte(7);
        state.request_v3_tick_refresh(pool, 40, true, false);

        assert_eq!(state.v3_tick_refresh_demand_ids(40), vec![pool]);
        assert_eq!(state.v3_tick_refresh_directions(pool, 40), (true, false, false, false));
        state.request_v3_tick_refresh(pool, 40, false, true);
        assert_eq!(state.v3_tick_refresh_directions(pool, 40), (true, true, false, true));
        assert_eq!(state.v3_tick_refresh_demand_ids(41), vec![pool]);
        assert!(state.v3_tick_refresh_demand_ids(42).is_empty());

        state.request_v3_tick_refresh(pool, 42, false, false);
        state.clear_v3_tick_refresh_demand(pool);
        assert!(state.v3_tick_refresh_demand_ids(42).is_empty());
    }
}
