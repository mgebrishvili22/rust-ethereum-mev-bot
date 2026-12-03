//! On-Demand Pool Discovery
//!
//! When the backrun pipeline encounters a token pair NOT in the pool cache,
//! this module queries V3/V2 factories via multicall to find and fetch pools
//! in real-time. Turns no_pool into pool_hit.

use alloy::primitives::{address, Address, Bytes, B256, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::rpc::types::Filter;
use alloy::sol;
use alloy::sol_types::SolEvent;
use alloy::transports::http::{Client, Http};
use dashmap::{DashMap, DashSet};
use once_cell::sync::Lazy;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Semaphore};
use tokio::time::{sleep, timeout, Duration};
use tracing::{debug, info, warn};

use crate::state::multicall::MulticallBatcher;
use crate::state::pool::{
    supported_v2_factory_fee, supported_v3_factory, Pool, PoolVariant, UniswapV2Pool,
    UniswapV3Pool, UniswapV4Pool,
};
use crate::state::v4_init_index::{V4InitializeIndex, V4InitializeMetadata};
use crate::state::State;

const UNI_V3_FACTORY: Address = address!("1F98431c8aD98523631AE4a59f267346ea31F984");
const PANCAKE_V3_FACTORY: Address = address!("0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865");
const UNI_V2_FACTORY: Address = address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f");
const SUSHI_FACTORY: Address = address!("C0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac");
const PANCAKE_V2_FACTORY: Address = address!("1097053Fd2ea711dad45caCcc45EfF7548fCB362");
const SHIBA_FACTORY: Address = address!("115934131916C8b307965F16adfe49B120912333");
const FRAX_FACTORY: Address = address!("3C351E1af44bF0538Da5738765D9B0E020216960");
const SAFEMOON_FACTORY: Address = address!("1097053Fd2de334bdC51199ad61c0408f72244AF"); // PSV2 Clone
const V4_POOL_MANAGER: Address = address!("000000000004444c5dc75cB358380D2e3dE08A90");
const V4_STATE_VIEW: Address = address!("7ffe42c4a5deea5b0fec41c94c136cf115597227");
const V4_MAINNET_START_BLOCK: u64 = 21_690_000;
// Keep the per-pool repair window aligned with startup V4 discovery. A 10k
// default silently missed older pools even when V4_DISCOVERY_LOOKBACK was
// configured to 200k blocks.
const V4_HYDRATION_LOOKBACK_BLOCKS: u64 = 200_000;
// Nethermind's configured Receipt.MaxBlockDepth caps each getLogs request at
// 10k blocks. The poolId topic keeps these fallback ranges selective.
const V4_HYDRATION_LOG_CHUNK: u64 = 10_000;
const V4_HYDRATION_RETRY_BLOCKS: u64 = 256;
const V4_HYDRATION_MAX_PENDING: usize = 32;
const V4_HYDRATION_TIMEOUT_SECS: u64 = 60;
const V4_NEGATIVE_LOOKUP_CACHE_MAX: usize = 10_000;

sol! {
    #[sol(rpc)]
    interface IUniswapV4HydrationEvents {
        event Initialize(
            bytes32 indexed poolId,
            address indexed currency0,
            address indexed currency1,
            uint24 fee,
            int24 tickSpacing,
            address hooks,
            uint160 sqrtPriceX96,
            int24 tick
        );
    }

    #[sol(rpc)]
    interface IUniswapV4StateView {
        function getSlot0(bytes32 poolId) external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint24 protocolFee,
            uint24 lpFee
        );
        function getLiquidity(bytes32 poolId) external view returns (uint128 liquidity);
    }
}

const V3_FEES: [u32; 4] = [100, 500, 3000, 10000];
const V2_FACTORIES: [(Address, u32); 6] = [
    (UNI_V2_FACTORY, 30),
    (SUSHI_FACTORY, 30),
    (PANCAKE_V2_FACTORY, 25),
    (SHIBA_FACTORY, 30),
    (FRAX_FACTORY, 30),
    (SAFEMOON_FACTORY, 30),
];

/// How many blocks before a negative on-demand cache entry expires
const ONDEMAND_CACHE_TTL_BLOCKS: u64 = 500;
const NONRETRYABLE_POOL_COOLDOWN_SECS: u64 = 180;

static NONRETRYABLE_POOL_COOLDOWN: Lazy<DashMap<Address, std::time::Instant>> =
    Lazy::new(DashMap::new);

#[derive(Default)]
struct V4HydrationMetrics {
    accepted: AtomicU64,
    started: AtomicU64,
    index_hit: AtomicU64,
    covered_miss: AtomicU64,
    tail_fallback: AtomicU64,
    outside_fallback: AtomicU64,
    full_range_getlogs_dispatched: AtomicU64,
    chunked_getlogs_dispatched: AtomicU64,
    full_range_getlogs_failures: AtomicU64,
    chunked_getlogs_failures: AtomicU64,
    fallback_found: AtomicU64,
    fallback_nohit: AtomicU64,
    fallback_search_errors: AtomicU64,
    stateview_eth_call_dispatched: AtomicU64,
    stateview_rpc_failures: AtomicU64,
    hydration_succeeded: AtomicU64,
    hydration_failed: AtomicU64,
    timeouts: AtomicU64,
}

static V4_HYDRATION_METRICS: Lazy<V4HydrationMetrics> =
    Lazy::new(V4HydrationMetrics::default);

/// Emit source attribution for the same 60-second window as the global RPC
/// request counter. These counters classify V4 hydration paths; they are not a
/// second count of provider-level JSON-RPC requests.
pub fn emit_v4_hydration_window() {
    let metrics = &*V4_HYDRATION_METRICS;
    let take = |counter: &AtomicU64| counter.swap(0, Ordering::Relaxed);
    info!(
        "[V4-HYDRATION] window_secs=60 accepted={} started={} index_hit={} covered_miss={} tail_fallback={} outside_fallback={} full_range_getlogs_dispatched={} chunked_getlogs_dispatched={} full_range_getlogs_failures={} chunked_getlogs_failures={} fallback_found={} fallback_nohit={} fallback_search_errors={} stateview_eth_call_dispatched={} stateview_rpc_failures={} hydration_succeeded={} hydration_failed={} timeouts={}",
        take(&metrics.accepted),
        take(&metrics.started),
        take(&metrics.index_hit),
        take(&metrics.covered_miss),
        take(&metrics.tail_fallback),
        take(&metrics.outside_fallback),
        take(&metrics.full_range_getlogs_dispatched),
        take(&metrics.chunked_getlogs_dispatched),
        take(&metrics.full_range_getlogs_failures),
        take(&metrics.chunked_getlogs_failures),
        take(&metrics.fallback_found),
        take(&metrics.fallback_nohit),
        take(&metrics.fallback_search_errors),
        take(&metrics.stateview_eth_call_dispatched),
        take(&metrics.stateview_rpc_failures),
        take(&metrics.hydration_succeeded),
        take(&metrics.hydration_failed),
        take(&metrics.timeouts),
    );
}
const HYDRATION_TIMEOUT_MS_DEFAULT: u64 = 2000;
const HYDRATION_MAX_RETRIES_DEFAULT: u8 = 5;
const HYDRATION_RETRY_BACKOFF_MS_DEFAULT: u64 = 100;
const HYDRATION_WORKERS_DEFAULT: usize = 8;
const HYDRATION_MAX_PENDING_POOLS_DEFAULT: usize = 256;

#[inline]
fn hydration_timeout_ms() -> u64 {
    std::env::var("HYDRATION_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|v| v.clamp(400, 5_000))
        .unwrap_or(HYDRATION_TIMEOUT_MS_DEFAULT)
}

#[inline]
fn hydration_max_retries() -> u8 {
    std::env::var("HYDRATION_MAX_RETRIES")
        .ok()
        .and_then(|v| v.parse::<u8>().ok())
        .map(|v| v.clamp(1, 8))
        .unwrap_or(HYDRATION_MAX_RETRIES_DEFAULT)
}

#[inline]
fn hydration_retry_backoff_ms() -> u64 {
    std::env::var("HYDRATION_RETRY_BACKOFF_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|v| v.clamp(50, 2_000))
        .unwrap_or(HYDRATION_RETRY_BACKOFF_MS_DEFAULT)
}

#[inline]
fn hydration_workers() -> usize {
    let low_rate_shared_rpc = std::env::var("NETHERMIND_HTTP")
        .map(|url| url.to_ascii_lowercase().contains("publicnode"))
        .unwrap_or(false)
        || std::env::var("LOW_RATE_RPC_MODE")
            .map(|value| value.eq_ignore_ascii_case("true") || value == "1")
            .unwrap_or(false);
    if low_rate_shared_rpc {
        return 1;
    }
    std::env::var("HYDRATION_WORKERS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map(|v| v.clamp(1, 8))
        .unwrap_or(HYDRATION_WORKERS_DEFAULT)
}

#[inline]
fn hydration_max_pending_pools() -> usize {
    std::env::var("HYDRATION_MAX_PENDING_POOLS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| value.clamp(16, 4_096))
        .unwrap_or(HYDRATION_MAX_PENDING_POOLS_DEFAULT)
}

#[inline]
fn hydration_timeout_for_attempt(attempt: u8) -> u64 {
    let base = hydration_timeout_ms();
    let attempt_scale = 100u64.saturating_add(u64::from(attempt.saturating_sub(1)) * 35);
    base.saturating_mul(attempt_scale)
        .checked_div(100)
        .unwrap_or(base)
        .clamp(400, 10_000)
}

#[inline]
fn non_retryable_pool_reason(reason: &str) -> bool {
    matches!(
        reason,
        "token_decode_failed"
            | "invalid_pool_tokens"
            | "unsupported_pool_interface"
            | "unsupported_v2_factory"
            | "invalid_v2_token_order"
            | "v3_decode_failed"
            | "v3_fee_unavailable_or_invalid"
            | "invalid_v3_state"
            | "v3_zero_sqrt_price"
            | "v3_zero_liquidity"
    )
}

pub struct OnDemandTelemetry {
    pub requests: AtomicU64,
    pub cache_hit: AtomicU64,
    pub rpc_calls: AtomicU64,
    pub pools_found: AtomicU64,
    pub pairs_no_pool: AtomicU64,
}

impl OnDemandTelemetry {
    pub fn new() -> Self {
        Self {
            requests: AtomicU64::new(0),
            cache_hit: AtomicU64::new(0),
            rpc_calls: AtomicU64::new(0),
            pools_found: AtomicU64::new(0),
            pairs_no_pool: AtomicU64::new(0),
        }
    }

    pub fn log_and_reset(&self, _block: u64) -> (u64, u64, u64, u64, u64) {
        let req = self.requests.swap(0, Ordering::Relaxed);
        let hit = self.cache_hit.swap(0, Ordering::Relaxed);
        let rpc = self.rpc_calls.swap(0, Ordering::Relaxed);
        let found = self.pools_found.swap(0, Ordering::Relaxed);
        let miss = self.pairs_no_pool.swap(0, Ordering::Relaxed);
        (req, hit, rpc, found, miss)
    }
}

enum HydrationRequest {
    Pair {
        token_a: Address,
        token_b: Address,
        reason: String,
        attempt: u8,
    },
    Pool {
        pool: Address,
        reason: String,
        attempt: u8,
    },
}

#[derive(Clone)]
pub struct HydrationQueue {
    sender: mpsc::UnboundedSender<HydrationRequest>,
    pending_pairs: Arc<DashSet<(Address, Address)>>,
    pending_pools: Arc<DashSet<Address>>,
    pending_v4_pool_ids: Arc<DashSet<B256>>,
    v4_last_attempt_block: Arc<DashMap<B256, u64>>,
    v4_negative_lookups: Arc<DashSet<B256>>,
    v4_semaphore: Arc<Semaphore>,
    pub state: Arc<State>,
    pub provider: Arc<RootProvider>,
    pub v4_init_index: Arc<V4InitializeIndex>,
}

impl HydrationQueue {
    pub fn new(provider: Arc<RootProvider>, state: Arc<State>) -> Self {
        let v4_init_index = V4InitializeIndex::shared(state.chain_id);
        let (sender, receiver) = mpsc::unbounded_channel();
        let pending_pairs = Arc::new(DashSet::new());
        let pending_pools = Arc::new(DashSet::new());
        let pending_v4_pool_ids = Arc::new(DashSet::new());
        let v4_last_attempt_block = Arc::new(DashMap::new());
        let v4_negative_lookups = Arc::new(DashSet::new());
        let v4_semaphore = Arc::new(Semaphore::new(2));
        let worker_count = hydration_workers();
        let receiver = Arc::new(tokio::sync::Mutex::new(receiver));
        for worker_id in 0..worker_count {
            spawn_hydration_worker(
                provider.clone(),
                state.clone(),
                receiver.clone(),
                sender.clone(),
                pending_pairs.clone(),
                pending_pools.clone(),
                worker_id,
            );
        }
        Self {
            sender,
            pending_pairs,
            pending_pools,
            pending_v4_pool_ids,
            v4_last_attempt_block,
            v4_negative_lookups,
            v4_semaphore,
            state,
            provider,
            v4_init_index,
        }
    }

    pub fn enqueue_pair(&self, token_a: Address, token_b: Address, reason: &str) {
        if token_a == Address::ZERO || token_b == Address::ZERO || token_a == token_b {
            return;
        }
        let pair = normalize_pair(token_a, token_b);
        if count_pools_for_pair(pair.0, pair.1, &self.state) >= 2 {
            return;
        }
        let current_block = self.state.latest_block.load(Ordering::Relaxed);
        if let Some(checked_block) = self.state.ondemand_checked.get(&pair) {
            if current_block < *checked_block + ONDEMAND_CACHE_TTL_BLOCKS {
                return;
            }
        }
        if !self.pending_pairs.insert(pair) {
            return;
        }
        let request = HydrationRequest::Pair {
            token_a: pair.0,
            token_b: pair.1,
            reason: reason.to_string(),
            attempt: 1,
        };
        let _ = self.sender.send(request);
    }

    pub fn enqueue_pool(&self, pool: Address, reason: &str) -> bool {
        if pool == Address::ZERO || self.state.contains_pool(&pool) {
            return false;
        }
        if let Some(last_fail) = NONRETRYABLE_POOL_COOLDOWN.get(&pool) {
            if last_fail.elapsed().as_secs() < NONRETRYABLE_POOL_COOLDOWN_SECS {
                return false;
            }
            NONRETRYABLE_POOL_COOLDOWN.remove(&pool);
        }
        if !self.pending_pools.insert(pool) {
            return false;
        }
        // Pool-address hydration is fed by logs and competitor observations.
        // Keep the pending/retry set bounded so a burst of unknown pools cannot
        // grow an unbounded queue while RPC workers are busy.
        if self.pending_pools.len() > hydration_max_pending_pools() {
            self.pending_pools.remove(&pool);
            return false;
        }
        let request = HydrationRequest::Pool {
            pool,
            reason: reason.to_string(),
            attempt: 1,
        };
        if self.sender.send(request).is_err() {
            self.pending_pools.remove(&pool);
            return false;
        }
        true
    }

    /// Clear cached V4 misses when a new Initialize arrives or the canonical
    /// index range is rewound after a reorg.
    pub fn invalidate_v4_negative_cache(&self) {
        self.v4_negative_lookups.clear();
        self.v4_last_attempt_block.clear();
    }

    /// Resolve an unknown Uniswap V4 poolId from its indexed Initialize log,
    /// then fetch current state from StateView and register it in the graph.
    /// PoolIds are not addresses, so the V2/V3 address hydrator cannot handle them.
    /// A completed empty Initialize search is cached for this process because a
    /// fixed lookback window only moves forward and will never find older logs.
    pub fn enqueue_v4_pool_id(&self, pool_id: B256, reason: &str) -> bool {
        if self.state.pools.contains_key(&pool_id)
            || self.v4_negative_lookups.contains(&pool_id)
            || self.pending_v4_pool_ids.len() >= V4_HYDRATION_MAX_PENDING
            || !self.pending_v4_pool_ids.insert(pool_id)
        {
            return false;
        }
        let current_block = self.state.latest_block.load(Ordering::Relaxed);
        if let Some(last_attempt) = self.v4_last_attempt_block.get(&pool_id) {
            if current_block.saturating_sub(*last_attempt) < V4_HYDRATION_RETRY_BLOCKS {
                self.pending_v4_pool_ids.remove(&pool_id);
                return false;
            }
        }
        V4_HYDRATION_METRICS
            .accepted
            .fetch_add(1, Ordering::Relaxed);

        let provider = self.provider.clone();
        let state = self.state.clone();
        let init_index = self.v4_init_index.clone();
        let pending = self.pending_v4_pool_ids.clone();
        let negative_lookups = self.v4_negative_lookups.clone();
        let last_attempt_block = self.v4_last_attempt_block.clone();
        let semaphore = self.v4_semaphore.clone();
        let reason = reason.to_string();
        tokio::spawn(async move {
            // Do not hold scarce hydration capacity or consume the retry
            // cooldown while startup/reorg cursor verification is in progress.
            init_index.wait_for_verification().await;
            let result = match semaphore.acquire_owned().await {
                Ok(_permit) => {
                    // A reorg may begin while this request is waiting for a
                    // permit; verify readiness again before starting timed work.
                    init_index.wait_for_verification().await;
                    let current_block = state.latest_block.load(Ordering::Relaxed);
                    last_attempt_block.insert(pool_id, current_block);
                    V4_HYDRATION_METRICS
                        .started
                        .fetch_add(1, Ordering::Relaxed);
                    match timeout(
                        Duration::from_secs(V4_HYDRATION_TIMEOUT_SECS),
                        hydrate_v4_pool_id_ondemand(&provider, &state, &init_index, pool_id),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => {
                            V4_HYDRATION_METRICS
                                .timeouts
                                .fetch_add(1, Ordering::Relaxed);
                            Err("v4_hydration_timeout".to_string())
                        }
                    }
                }
                Err(_) => Err("v4_hydration_queue_closed".to_string()),
            };
            match result {
                Ok((token0, token1)) => {
                    V4_HYDRATION_METRICS
                        .hydration_succeeded
                        .fetch_add(1, Ordering::Relaxed);
                    info!(
                        "[ONDEMAND-HYDRATE] v4_pool_id={:?} tokens={:?}/{:?} reason={}",
                        pool_id, token0, token1, reason
                    );
                }
                Err(error) => {
                    V4_HYDRATION_METRICS
                        .hydration_failed
                        .fetch_add(1, Ordering::Relaxed);
                    if error.starts_with("v4_initialize_not_found_from_block_")
                        && negative_lookups.len() < V4_NEGATIVE_LOOKUP_CACHE_MAX
                        && negative_lookups.insert(pool_id)
                    {
                        info!(
                            "[V4-NEGATIVE-CACHE] pool_id={:?} no Initialize in configured history; retry disabled until restart/lookback change",
                            pool_id
                        );
                    }
                    warn!(
                        "[ONDEMAND-HYDRATE] v4_pool_id={:?} failed reason={} error={}",
                        pool_id, reason, error
                    );
                }
            }
            pending.remove(&pool_id);
        });
        true
    }
}

async fn hydrate_v4_pool_id_ondemand(
    provider: &Arc<RootProvider>,
    state: &State,
    index: &V4InitializeIndex,
    pool_id: B256,
) -> Result<(Address, Address), String> {
    if state.pools.contains_key(&pool_id) {
        let pool = state
            .get_pool_by_id(&pool_id)
            .ok_or_else(|| "v4_pool_disappeared_during_hydration".to_string())?;
        return Ok((pool.token0, pool.token1));
    }

    // The main event loop seeds this from full headers. Avoid an
    // eth_blockNumber request for every unknown V4 pool; use RPC only before
    // the first header has been observed.
    let mut head = state.latest_block.load(Ordering::Relaxed);
    if head == 0 {
        head = provider
            .get_block_number()
            .await
            .map_err(|error| format!("v4_head_lookup_failed: {error}"))?;
    }
    // Keep per-ID repair bounded and align it with startup discovery. The poolId
    // topic keeps each query selective even when the local node searches a broad
    // retained-history range.
    let lookback = std::env::var("V4_HYDRATION_LOOKBACK_BLOCKS")
        .or_else(|_| std::env::var("V4_DISCOVERY_LOOKBACK"))
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| value.clamp(V4_HYDRATION_LOG_CHUNK, 1_000_000))
        .unwrap_or(V4_HYDRATION_LOOKBACK_BLOCKS);
    let deployment_start = if state.chain_id == 1 {
        V4_MAINNET_START_BLOCK
    } else {
        0
    };
    let start_block = head.saturating_sub(lookback).max(deployment_start);
    if start_block > head {
        return Err("v4_initialize_search_range_empty".to_string());
    }

    if let Some(metadata) = index.lookup(pool_id) {
        V4_HYDRATION_METRICS
            .index_hit
            .fetch_add(1, Ordering::Relaxed);
        info!(
            "[V4-INIT-INDEX] hit pool_id={:?} initialized_block={} block_hash={:?} log_index={}",
            pool_id, metadata.block_number, metadata.block_hash, metadata.log_index
        );
        return hydrate_v4_state_from_metadata(provider, state, pool_id, &metadata, head).await;
    }

    // Search only the tail not yet covered by the durable cursor. An absent ID
    // in a completely indexed configured range is authoritative, so do not
    // repeat the same broad history query once per candidate pool.
    let coverage = index.coverage();
    let fallback_start = match coverage {
        Some(coverage) if coverage.from_block <= start_block => {
            if coverage.through_block >= head {
                V4_HYDRATION_METRICS
                    .covered_miss
                    .fetch_add(1, Ordering::Relaxed);
                info!(
                    "[V4-INIT-INDEX] miss pool_id={:?} covered={}..={} historical_fallback=false",
                    pool_id, coverage.from_block, coverage.through_block
                );
                return Err(format!(
                    "v4_initialize_not_found_from_block_{}_index_covered",
                    start_block
                ));
            }
            coverage.through_block.saturating_add(1).max(start_block)
        }
        _ => start_block,
    };
    let is_tail_fallback = coverage.is_some_and(|covered| {
        covered.from_block <= start_block
            && covered.through_block >= start_block
            && covered.through_block < head
    });
    if is_tail_fallback {
        V4_HYDRATION_METRICS
            .tail_fallback
            .fetch_add(1, Ordering::Relaxed);
    } else {
        V4_HYDRATION_METRICS
            .outside_fallback
            .fetch_add(1, Ordering::Relaxed);
    }
    if fallback_start > start_block {
        info!(
            "[V4-INIT-INDEX] miss pool_id={:?} covered_through={:?} fallback_range={}..={} reason=unindexed_tail",
            pool_id,
            coverage.map(|covered| covered.through_block),
            fallback_start,
            head
        );
    } else {
        info!(
            "[V4-INIT-INDEX] miss pool_id={:?} fallback_range={}..={} reason=outside_index_coverage",
            pool_id, fallback_start, head
        );
    }

    // Keep the existing bounded selective repair for uncovered history. The
    // indexed prefix is excluded, so the usual case is only the short live tail.
    let low_rate_rpc = std::env::var("LOW_RATE_RPC_MODE")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
        || ["NETHERMIND_HTTP", "MAINNET_RPC_URL"]
            .iter()
            .filter_map(|key| std::env::var(key).ok())
            .any(|url| url.to_ascii_lowercase().contains("publicnode"));
    let range_parallelism = if low_rate_rpc { 1 } else { 4 };
    let mut to_block = head;
    let range = V4_HYDRATION_LOG_CHUNK;
    let mut initialized: Option<V4InitializeMetadata> = None;
    if head.saturating_sub(fallback_start) < range {
        let full_range_filter = Filter::new()
            .address(V4_POOL_MANAGER)
            .event_signature(IUniswapV4HydrationEvents::Initialize::SIGNATURE_HASH)
            .topic1(pool_id)
            .from_block(fallback_start)
            .to_block(head);
        V4_HYDRATION_METRICS
            .full_range_getlogs_dispatched
            .fetch_add(1, Ordering::Relaxed);
        match provider.get_logs(&full_range_filter).await {
            Ok(logs) => {
                for log in logs {
                    if let Ok(metadata) = V4InitializeMetadata::decode(&log) {
                        if metadata.pool_id == pool_id {
                            index.insert_live(metadata.clone())?;
                            initialized = Some(metadata);
                            break;
                        }
                    }
                }
                if initialized.is_none() {
                    V4_HYDRATION_METRICS
                        .fallback_nohit
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(format!(
                        "v4_initialize_not_found_from_block_{}",
                        fallback_start
                    ));
                }
            }
            // Some RPC configurations reject or prune the single range. Retry
            // in selective 10k-block chunks below only when the query fails.
            Err(_) => {
                V4_HYDRATION_METRICS
                    .full_range_getlogs_failures
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    while initialized.is_none() {
        let mut ranges = Vec::with_capacity(range_parallelism);
        let mut cursor = to_block;
        for _ in 0..range_parallelism {
            let from_block = cursor
                .saturating_sub(range.saturating_sub(1))
                .max(fallback_start);
            ranges.push((from_block, cursor));
            if from_block == fallback_start {
                break;
            }
            cursor = from_block - 1;
        }

        let requests = ranges.iter().map(|(from_block, to_block)| async move {
            let filter = Filter::new()
                .address(V4_POOL_MANAGER)
                .event_signature(IUniswapV4HydrationEvents::Initialize::SIGNATURE_HASH)
                .topic1(pool_id)
                .from_block(*from_block)
                .to_block(*to_block);
            V4_HYDRATION_METRICS
                .chunked_getlogs_dispatched
                .fetch_add(1, Ordering::Relaxed);
            let result = provider.get_logs(&filter).await;
            if result.is_err() {
                V4_HYDRATION_METRICS
                    .chunked_getlogs_failures
                    .fetch_add(1, Ordering::Relaxed);
            }
            result
        });
        let mut range_error = None;
        for result in futures::future::join_all(requests).await {
            match result {
                Ok(logs) => {
                    for log in logs {
                        if let Ok(metadata) = V4InitializeMetadata::decode(&log) {
                            if metadata.pool_id == pool_id {
                                index.insert_live(metadata.clone())?;
                                initialized = Some(metadata);
                                break;
                            }
                        }
                    }
                    if initialized.is_some() {
                        break;
                    }
                }
                Err(error) => {
                    range_error.get_or_insert(error);
                }
            }
        }

        if initialized.is_some() {
            break;
        }
        if let Some(error) = range_error {
            V4_HYDRATION_METRICS
                .fallback_search_errors
                .fetch_add(1, Ordering::Relaxed);
            return Err(format!("v4_initialize_log_lookup_failed: {error}"));
        }
        let Some((oldest_from, _)) = ranges.last().copied() else {
            break;
        };
        if oldest_from == fallback_start {
            break;
        }
        to_block = oldest_from - 1;
    }

    let metadata = match initialized {
        Some(metadata) => {
            V4_HYDRATION_METRICS
                .fallback_found
                .fetch_add(1, Ordering::Relaxed);
            metadata
        }
        None => {
            V4_HYDRATION_METRICS
                .fallback_nohit
                .fetch_add(1, Ordering::Relaxed);
            return Err(format!(
                "v4_initialize_not_found_from_block_{}",
                fallback_start
            ));
        }
    };
    hydrate_v4_state_from_metadata(provider, state, pool_id, &metadata, head).await
}

async fn hydrate_v4_state_from_metadata(
    provider: &Arc<RootProvider>,
    state: &State,
    pool_id: B256,
    metadata: &V4InitializeMetadata,
    head: u64,
) -> Result<(Address, Address), String> {
    let state_view = IUniswapV4StateView::new(V4_STATE_VIEW, provider.clone());
    let slot0_call = state_view.getSlot0(pool_id);
    let liquidity_call = state_view.getLiquidity(pool_id);
    V4_HYDRATION_METRICS
        .stateview_eth_call_dispatched
        .fetch_add(2, Ordering::Relaxed);
    let (slot0, liquidity) = tokio::join!(slot0_call.call(), liquidity_call.call());
    if slot0.is_err() {
        V4_HYDRATION_METRICS
            .stateview_rpc_failures
            .fetch_add(1, Ordering::Relaxed);
    }
    if liquidity.is_err() {
        V4_HYDRATION_METRICS
            .stateview_rpc_failures
            .fetch_add(1, Ordering::Relaxed);
    }
    let slot0 = slot0.map_err(|error| format!("v4_stateview_slot0_failed: {error}"))?;
    let liquidity = liquidity
        .map_err(|error| format!("v4_stateview_liquidity_failed: {error}"))?
;
    let sqrt_price_x96 = U256::from(slot0.sqrtPriceX96);
    if sqrt_price_x96.is_zero() || liquidity == 0 {
        return Err("v4_pool_has_no_current_price_or_liquidity".to_string());
    }

    // Dynamic-fee pools expose the current LP fee in StateView.slot0. For static
    // pools the fee is part of Initialize and remains authoritative.
    let configured_fee = metadata.fee;
    let fee = if configured_fee == 0x80_0000 {
        slot0.lpFee.to::<u32>()
    } else {
        configured_fee
    };
    let hook_address = (metadata.hooks != Address::ZERO).then_some(metadata.hooks);
    let token0 = metadata.currency0;
    let token1 = metadata.currency1;
    state.register_discovered_pool(Pool {
        address: V4_POOL_MANAGER,
        token0,
        token1,
        variant: PoolVariant::UniswapV4(UniswapV4Pool {
            pool_id: pool_id.0,
            sqrt_price_x96,
            liquidity,
            tick: slot0.tick.as_i32(),
            fee,
            hook_address,
            tick_spacing: metadata.tick_spacing,
        }),
        last_updated_block: head,
    });

    info!(
        "[V4-INIT-INDEX] stateview_hydrated pool_id={:?} source_block={} block_hash={:?} head={}",
        pool_id, metadata.block_number, metadata.block_hash, head
    );
    Ok((token0, token1))
}

fn spawn_hydration_worker(
    provider: Arc<RootProvider>,
    state: Arc<State>,
    receiver: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<HydrationRequest>>>,
    sender: mpsc::UnboundedSender<HydrationRequest>,
    pending_pairs: Arc<DashSet<(Address, Address)>>,
    pending_pools: Arc<DashSet<Address>>,
    worker_id: usize,
) {
    tokio::spawn(async move {
        let telemetry = OnDemandTelemetry::new();
        loop {
            let request = {
                let mut rx = receiver.lock().await;
                rx.recv().await
            };
            let Some(request) = request else { break };
            match request {
                HydrationRequest::Pair {
                    token_a,
                    token_b,
                    reason,
                    attempt,
                } => {
                    if count_pools_for_pair(token_a, token_b, &state) >= 2 {
                        pending_pairs.remove(&(token_a, token_b));
                        continue;
                    }
                    let timeout_ms = hydration_timeout_for_attempt(attempt);
                    if let Ok(added) = timeout(
                        Duration::from_millis(timeout_ms),
                        discover_pair_ondemand(&provider, &state, token_a, token_b, &telemetry),
                    )
                    .await
                    {
                        if added > 0 {
                            pending_pairs.remove(&(token_a, token_b));
                        } else {
                            schedule_pair_retry_or_fail(
                                sender.clone(),
                                pending_pairs.clone(),
                                token_a,
                                token_b,
                                reason,
                                attempt,
                                "no_pool_found",
                            );
                        }
                    } else {
                        schedule_pair_retry_or_fail(
                            sender.clone(),
                            pending_pairs.clone(),
                            token_a,
                            token_b,
                            reason,
                            attempt,
                            "timeout",
                        );
                    }
                }
                HydrationRequest::Pool {
                    pool,
                    reason,
                    attempt,
                } => {
                    if state.contains_pool(&pool) {
                        pending_pools.remove(&pool);
                        continue;
                    }
                    let timeout_ms = hydration_timeout_for_attempt(attempt);
                    if let Ok(res) = timeout(
                        Duration::from_millis(timeout_ms),
                        hydrate_pool_ondemand(&provider, &state, pool),
                    )
                    .await
                    {
                        match res {
                            Ok(kind) => {
                                pending_pools.remove(&pool);
                                info!("[ONDEMAND-HYDRATE] pool={:?} kind={}", pool, kind);
                            }
                            Err(err) => {
                                schedule_pool_retry_or_fail(
                                    sender.clone(),
                                    pending_pools.clone(),
                                    pool,
                                    reason,
                                    attempt,
                                    err,
                                );
                            }
                        }
                    } else {
                        schedule_pool_retry_or_fail(
                            sender.clone(),
                            pending_pools.clone(),
                            pool,
                            reason,
                            attempt,
                            "timeout".to_string(),
                        );
                    }
                }
            }
        }
    });
}

fn schedule_pair_retry_or_fail(
    sender: mpsc::UnboundedSender<HydrationRequest>,
    pending_pairs: Arc<DashSet<(Address, Address)>>,
    token_a: Address,
    token_b: Address,
    reason: String,
    attempt: u8,
    fail_reason: &str,
) {
    let max = hydration_max_retries();
    if attempt < max {
        let backoff = hydration_retry_backoff_ms() * u64::from(attempt);
        tokio::spawn(async move {
            sleep(Duration::from_millis(backoff)).await;
            let _ = sender.send(HydrationRequest::Pair {
                token_a,
                token_b,
                reason,
                attempt: attempt + 1,
            });
        });
    } else {
        pending_pairs.remove(&(token_a, token_b));
    }
}

fn schedule_pool_retry_or_fail(
    sender: mpsc::UnboundedSender<HydrationRequest>,
    pending_pools: Arc<DashSet<Address>>,
    pool: Address,
    reason: String,
    attempt: u8,
    fail_reason: String,
) {
    let max = hydration_max_retries();
    if non_retryable_pool_reason(&fail_reason) {
        pending_pools.remove(&pool);
        NONRETRYABLE_POOL_COOLDOWN.insert(pool, std::time::Instant::now());
        return;
    }
    if attempt < max {
        let backoff = hydration_retry_backoff_ms() * u64::from(attempt);
        tokio::spawn(async move {
            sleep(Duration::from_millis(backoff)).await;
            let _ = sender.send(HydrationRequest::Pool {
                pool,
                reason,
                attempt: attempt + 1,
            });
        });
    } else {
        pending_pools.remove(&pool);
    }
}

#[inline]
fn normalize_pair(a: Address, b: Address) -> (Address, Address) {
    if a < b {
        (a, b)
    } else {
        (b, a)
    }
}

fn count_pools_for_pair(token_a: Address, token_b: Address, state: &State) -> usize {
    state.find_all_pool_ids_for_pair(&token_a, &token_b).len()
}

pub async fn discover_pools_for_path(
    provider: &Arc<RootProvider>,
    state: &State,
    path: &[Address],
    telemetry: &OnDemandTelemetry,
) -> usize {
    if path.len() < 2 {
        return 0;
    }
    let mut total = 0;
    for window in path.windows(2) {
        let (tok_a, tok_b) = (window[0], window[1]);
        telemetry.requests.fetch_add(1, Ordering::Relaxed);
        if count_pools_for_pair(tok_a, tok_b, state) >= 2 {
            telemetry.cache_hit.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let key = normalize_pair(tok_a, tok_b);
        let current = state.latest_block.load(Ordering::Relaxed);
        if let Some(chk) = state.ondemand_checked.get(&key) {
            if current < *chk + ONDEMAND_CACHE_TTL_BLOCKS {
                telemetry.cache_hit.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        }
        total += discover_pair_ondemand(provider, state, tok_a, tok_b, telemetry).await;
    }
    total
}

async fn discover_pair_ondemand(
    provider: &Arc<RootProvider>,
    state: &State,
    token_a: Address,
    token_b: Address,
    telemetry: &OnDemandTelemetry,
) -> usize {
    let key = normalize_pair(token_a, token_b);
    let current = state.latest_block.load(Ordering::Relaxed);
    state.ondemand_checked.insert(key, current);
    let batcher = MulticallBatcher::new(provider.clone());
    let mut calls = Vec::new();
    for &fee in &V3_FEES {
        calls.push((UNI_V3_FACTORY, encode_get_pool(token_a, token_b, fee)));
    }
    for &fee in &V3_FEES {
        calls.push((PANCAKE_V3_FACTORY, encode_get_pool(token_a, token_b, fee)));
    }
    for &(factory, _) in &V2_FACTORIES {
        calls.push((factory, encode_get_pair(token_a, token_b)));
    }
    telemetry.rpc_calls.fetch_add(1, Ordering::Relaxed);
    let results = batcher.execute_batch(calls).await;
    let mut found = Vec::new();
    for (i, res) in results.iter().take(8).enumerate() {
        if let Some(d) = res {
            if d.len() >= 32 {
                let a = Address::from_slice(&d[12..32]);
                if !a.is_zero() && !state.contains_pool(&a) {
                    found.push(FoundPool::V3 {
                        addr: a,
                        fee: V3_FEES[i % 4],
                        factory: if i < 4 { UNI_V3_FACTORY } else { PANCAKE_V3_FACTORY },
                    });
                }
            }
        }
    }
    for (i, res) in results.iter().skip(8).enumerate() {
        if let Some(d) = res {
            if d.len() >= 32 {
                let a = Address::from_slice(&d[12..32]);
                if !a.is_zero() && !state.contains_pool(&a) {
                    found.push(FoundPool::V2 {
                        addr: a,
                        factory: V2_FACTORIES[i].0,
                        fee: V2_FACTORIES[i].1,
                    });
                }
            }
        }
    }
    if found.is_empty() {
        telemetry.pairs_no_pool.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    let mut details = Vec::new();
    let mut layouts = Vec::with_capacity(found.len());
    for fp in &found {
        match fp {
            FoundPool::V3 { addr, .. } => {
                let token0 = details.len();
                details.push((*addr, MulticallBatcher::encode_token0()));
                let token1 = details.len();
                details.push((*addr, MulticallBatcher::encode_token1()));
                let slot0 = details.len();
                details.push((*addr, MulticallBatcher::encode_slot0()));
                let liquidity = details.len();
                details.push((*addr, MulticallBatcher::encode_liquidity()));
                let fee = details.len();
                details.push((*addr, encode_v3_fee()));
                let factory = details.len();
                details.push((*addr, encode_v2_factory()));
                layouts.push(DetailLayout::V3 {
                    token0,
                    token1,
                    slot0,
                    liquidity,
                    fee,
                    factory,
                });
            }
            FoundPool::V2 { addr, .. } => {
                let token0 = details.len();
                details.push((*addr, MulticallBatcher::encode_token0()));
                let token1 = details.len();
                details.push((*addr, MulticallBatcher::encode_token1()));
                let reserves = details.len();
                details.push((*addr, MulticallBatcher::encode_get_reserves()));
                let factory = details.len();
                details.push((*addr, encode_v2_factory()));
                layouts.push(DetailLayout::V2 {
                    token0,
                    token1,
                    reserves,
                    factory,
                });
            }
        }
    }
    telemetry.rpc_calls.fetch_add(1, Ordering::Relaxed);
    let detail_res = batcher.execute_batch(details).await;
    let mut added = 0;
    for (i, fp) in found.iter().enumerate() {
        match fp {
            FoundPool::V3 { addr, fee, factory } => {
                let DetailLayout::V3 {
                    token0,
                    token1,
                    slot0,
                    liquidity,
                    fee: fee_idx,
                    factory: factory_idx,
                } = layouts[i]
                else {
                    continue;
                };
                let token0_data = match detail_res.get(token0).and_then(|r| r.as_ref()) {
                    Some(d) if d.len() >= 32 => d,
                    _ => continue,
                };
                let token1_data = match detail_res.get(token1).and_then(|r| r.as_ref()) {
                    Some(d) if d.len() >= 32 => d,
                    _ => continue,
                };
                let actual_token0 = Address::from_slice(&token0_data[12..32]);
                let actual_token1 = Address::from_slice(&token1_data[12..32]);
                if actual_token0 != token_a.min(token_b)
                    || actual_token1 != token_a.max(token_b)
                {
                    continue;
                }
                let actual_fee = match detail_res.get(fee_idx).and_then(|r| r.as_ref()) {
                    Some(d) if d.len() >= 32 => u32::from_be_bytes(d[28..32].try_into().unwrap()),
                    _ => continue,
                };
                if actual_fee != *fee || actual_fee == 0 || actual_fee > 1_000_000 {
                    continue;
                }
                let actual_factory = match detail_res
                    .get(factory_idx)
                    .and_then(|r| r.as_ref())
                    .filter(|data| data.len() >= 32)
                {
                    Some(data) => Address::from_slice(&data[12..32]),
                    None => continue,
                };
                if actual_factory != *factory {
                    continue;
                }
                let s0 = match detail_res.get(slot0).and_then(|r| r.as_ref()) {
                    Some(d) if d.len() >= 64 => d,
                    _ => continue,
                };
                let lq = match detail_res.get(liquidity).and_then(|r| r.as_ref()) {
                    Some(d) if d.len() >= 32 => d,
                    _ => continue,
                };
                let sqrt = U256::from_be_slice(&s0[0..32]);
                let tick = i32::from_be_bytes(s0[60..64].try_into().unwrap());
                let liq = u128::from_be_bytes(lq[16..32].try_into().unwrap());
                if sqrt.is_zero() || liq == 0 {
                    continue;
                }
                state.register_discovered_pool(Pool {
                    address: *addr,
                    token0: token_a.min(token_b),
                    token1: token_a.max(token_b),
                    variant: PoolVariant::UniswapV3(UniswapV3Pool {
                        sqrt_price_x96: sqrt,
                        liquidity: liq,
                        tick,
                        fee: *fee,
                        factory: Some(*factory),
                        real_reserve0: None,
                        real_reserve1: None,
                        ticks: Vec::new(),
                    }),
                    last_updated_block: current,
                });
                added += 1;
            }
            FoundPool::V2 {
                addr,
                factory,
                fee,
            } => {
                let DetailLayout::V2 {
                    token0,
                    token1,
                    reserves,
                    factory: factory_idx,
                } = layouts[i]
                else {
                    continue;
                };
                let t0d = match detail_res.get(token0).and_then(|r| r.as_ref()) {
                    Some(d) if d.len() >= 32 => d,
                    _ => continue,
                };
                let t1d = match detail_res.get(token1).and_then(|r| r.as_ref()) {
                    Some(d) if d.len() >= 32 => d,
                    _ => continue,
                };
                let rsd = match detail_res.get(reserves).and_then(|r| r.as_ref()) {
                    Some(d) if d.len() >= 96 => d,
                    _ => continue,
                };
                let t0 = Address::from_slice(&t0d[12..32]);
                let t1 = Address::from_slice(&t1d[12..32]);
                if t0 != token_a.min(token_b)
                    || t1 != token_a.max(token_b)
                    || detail_res
                        .get(factory_idx)
                        .and_then(|r| r.as_ref())
                        .filter(|data| data.len() >= 32)
                        .map(|data| Address::from_slice(&data[12..32]))
                        != Some(*factory)
                {
                    continue;
                }
                let r0 = u128::from_be_bytes(rsd[16..32].try_into().unwrap());
                let r1 = u128::from_be_bytes(rsd[48..64].try_into().unwrap());
                if r0 == 0 || r1 == 0 {
                    continue;
                }
                state.register_discovered_pool(Pool {
                    address: *addr,
                    token0: t0,
                    token1: t1,
                    variant: PoolVariant::UniswapV2(UniswapV2Pool {
                        reserve0: r0,
                        reserve1: r1,
                        fee: *fee,
                    }),
                    last_updated_block: current,
                });
                added += 1;
            }
        }
    }
    if added > 0 {
        telemetry
            .pools_found
            .fetch_add(added as u64, Ordering::Relaxed);
    } else {
        telemetry.pairs_no_pool.fetch_add(1, Ordering::Relaxed);
    }
    added
}

pub async fn hydrate_pool_ondemand(
    provider: &Arc<RootProvider>,
    state: &State,
    pool_addr: Address,
) -> Result<&'static str, String> {
    if state.contains_pool(&pool_addr) {
        return Ok("cached");
    }
    let batcher = MulticallBatcher::new(provider.clone());
    let calls = vec![
        (pool_addr, MulticallBatcher::encode_token0()),
        (pool_addr, MulticallBatcher::encode_token1()),
        (pool_addr, MulticallBatcher::encode_get_reserves()),
        (pool_addr, MulticallBatcher::encode_slot0()),
        (pool_addr, MulticallBatcher::encode_liquidity()),
        (pool_addr, encode_v3_fee()),
        (pool_addr, encode_v2_factory()),
    ];
    let results = batcher.execute_batch(calls).await;
    let t0d = results.get(0).and_then(|r| r.as_ref()).ok_or("t0_fail")?;
    let t1d = results.get(1).and_then(|r| r.as_ref()).ok_or("t1_fail")?;
    if t0d.len() < 32 || t1d.len() < 32 {
        return Err("decode_fail".into());
    }
    let t0 = Address::from_slice(&t0d[12..32]);
    let t1 = Address::from_slice(&t1d[12..32]);
    if t0.is_zero() || t1.is_zero() || t0 == t1 {
        return Err("invalid_pool_tokens".into());
    }
    let cur = state.latest_block.load(Ordering::Relaxed);
    if let Some(rsd) = results.get(2).and_then(|r| r.as_ref()) {
        if rsd.len() >= 96 {
            let r0 = U256::from_be_slice(&rsd[0..32]).to::<u128>();
            let r1 = U256::from_be_slice(&rsd[32..64]).to::<u128>();
            if r0 > 0 && r1 > 0 {
                let factory = results
                    .get(6)
                    .and_then(|r| r.as_ref())
                    .filter(|data| data.len() >= 32)
                    .map(|data| Address::from_slice(&data[12..32]))
                    .unwrap_or(Address::ZERO);
                let Some(fee) = supported_v2_factory_fee(factory) else {
                    return Err("unsupported_v2_factory".into());
                };
                if t0 >= t1 {
                    return Err("invalid_v2_token_order".into());
                }
                state.register_discovered_pool(Pool {
                    address: pool_addr,
                    token0: t0,
                    token1: t1,
                    variant: PoolVariant::UniswapV2(UniswapV2Pool {
                        reserve0: r0,
                        reserve1: r1,
                        fee,
                    }),
                    last_updated_block: cur,
                });
                return Ok("v2");
            }
        }
    }
    let s0d = results.get(3).and_then(|r| r.as_ref()).ok_or("s0_fail")?;
    let lqd = results.get(4).and_then(|r| r.as_ref()).ok_or("lq_fail")?;
    if s0d.len() < 64 || lqd.len() < 32 {
        return Err("v3_decode_fail".into());
    }
    let sqrt = U256::from_be_slice(&s0d[0..32]);
    let tick = i32::from_be_bytes(s0d[60..64].try_into().unwrap());
    let liq = u128::from_be_bytes(lqd[16..32].try_into().unwrap());
    if sqrt.is_zero() || liq == 0 || t0 >= t1 {
        return Err("invalid_v3_state".into());
    }
    let fee = results
        .get(5)
        .and_then(|r| r.as_ref())
        .filter(|d| d.len() >= 32)
        .map(|d| u32::from_be_bytes(d[28..32].try_into().unwrap()))
        .filter(|fee| *fee > 0 && *fee <= 1_000_000)
        .ok_or("v3_fee_unavailable_or_invalid")?;
    let factory = results
        .get(6)
        .and_then(|r| r.as_ref())
        .filter(|data| data.len() >= 32)
        .map(|data| Address::from_slice(&data[12..32]))
        .filter(|factory| supported_v3_factory(*factory))
        .ok_or("unsupported_v3_factory")?;
    state.register_discovered_pool(Pool {
        address: pool_addr,
        token0: t0,
        token1: t1,
        variant: PoolVariant::UniswapV3(UniswapV3Pool {
            sqrt_price_x96: sqrt,
            liquidity: liq,
            tick,
            fee,
            factory: Some(factory),
            real_reserve0: None,
            real_reserve1: None,
            ticks: Vec::new(),
        }),
        last_updated_block: cur,
    });
    Ok("v3")
}

fn encode_get_pool(t0: Address, t1: Address, fee: u32) -> Bytes {
    let mut d = vec![0x16, 0x98, 0xee, 0x82];
    d.extend_from_slice(&[0u8; 12]);
    d.extend_from_slice(t0.as_slice());
    d.extend_from_slice(&[0u8; 12]);
    d.extend_from_slice(t1.as_slice());
    d.extend_from_slice(&[0u8; 28]);
    d.extend_from_slice(&fee.to_be_bytes());
    d.into()
}

fn encode_get_pair(t0: Address, t1: Address) -> Bytes {
    let mut d = vec![0xe6, 0xa4, 0x39, 0x05];
    d.extend_from_slice(&[0u8; 12]);
    d.extend_from_slice(t0.as_slice());
    d.extend_from_slice(&[0u8; 12]);
    d.extend_from_slice(t1.as_slice());
    d.into()
}

fn encode_v3_fee() -> Bytes {
    Bytes::from_static(&[0xdd, 0xca, 0x3f, 0x43])
}
fn encode_v2_factory() -> Bytes {
    Bytes::from_static(&[0xc4, 0x5a, 0x01, 0x55])
}

#[derive(Clone, Copy)]
enum FoundPool {
    V3 {
        addr: Address,
        fee: u32,
        factory: Address,
    },
    V2 {
        addr: Address,
        factory: Address,
        fee: u32,
    },
}

#[derive(Clone, Copy)]
enum DetailLayout {
    V3 {
        token0: usize,
        token1: usize,
        slot0: usize,
        liquidity: usize,
        fee: usize,
        factory: usize,
    },
    V2 {
        token0: usize,
        token1: usize,
        reserves: usize,
        factory: usize,
    },
}
