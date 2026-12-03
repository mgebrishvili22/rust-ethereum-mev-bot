use alloy::primitives::{Address, B256, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::rpc::types::{BlockId, BlockTransactionsKind};
use alloy::transports::http::{Client, Http};
use revm::bytecode::Bytecode;
use revm::primitives::{Address as RevmAddress, B256 as RevmB256, U256 as RevmU256};
use revm::state::AccountInfo;
use revm::{Database, DatabaseRef};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::task::block_in_place;

const MAX_CACHED_BLOCKS: usize = 4;
const MAX_ACCOUNTS_PER_BLOCK: usize = 512;
const MAX_STORAGE_SLOTS_PER_BLOCK: usize = 8_192;
const MAX_BLOCK_HASH_HISTORY: u64 = 8;
const READ_MISS_LOCK_STRIPES: usize = 256;
const PINNED_DIAGNOSTIC_MAX_RPC_REQUESTS: usize = 256;
const PINNED_DIAGNOSTIC_MAX_DURATION: Duration = Duration::from_secs(6);
const PINNED_DIAGNOSTIC_RPC_TIMEOUT: Duration = Duration::from_secs(2);

fn use_eth_get_proof_for_account_reads() -> bool {
    std::env::var("FORKDB_USE_ETH_GETPROOF")
        .ok()
        .is_some_and(|value| value.eq_ignore_ascii_case("true") || value == "1")
}

#[derive(Debug)]
pub struct ForkDbError(String);

impl std::fmt::Display for ForkDbError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ForkDbError {}

impl revm::database_interface::DBErrorMarker for ForkDbError {}

struct BlockReadCache {
    block_number: u64,
    accounts: RwLock<BoundedMap<Address, AccountInfo>>,
    storage: RwLock<BoundedMap<(Address, U256), U256>>,
}

struct BoundedMap<K, V> {
    entries: HashMap<K, V>,
    insertion_order: VecDeque<K>,
    capacity: usize,
}

impl<K, V> BoundedMap<K, V>
where
    K: Clone + Eq + std::hash::Hash,
{
    fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            insertion_order: VecDeque::new(),
            capacity,
        }
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key)
    }

    fn insert(&mut self, key: K, value: V) {
        if self.entries.contains_key(&key) {
            self.entries.insert(key, value);
            return;
        }
        while self.entries.len() >= self.capacity {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        if self.capacity == 0 {
            return;
        }
        self.insertion_order.push_back(key.clone());
        self.entries.insert(key, value);
    }
}

impl BlockReadCache {
    fn new(block_number: u64) -> Self {
        Self {
            block_number,
            accounts: RwLock::new(BoundedMap::with_capacity(MAX_ACCOUNTS_PER_BLOCK)),
            storage: RwLock::new(BoundedMap::with_capacity(MAX_STORAGE_SLOTS_PER_BLOCK)),
        }
    }
}

#[derive(Default)]
struct ForkStateReadCacheInner {
    blocks: HashMap<B256, Arc<BlockReadCache>>,
    block_order: VecDeque<B256>,
    canonical_hash_by_number: BTreeMap<u64, B256>,
}

/// Immutable RPC state shared by REVM forks. Each simulated EVM still owns its
/// own `CacheDB`, so writes made by a victim or candidate never enter this cache.
/// Entries are keyed by canonical block hash and evicted with bounded FIFO limits.
pub struct ForkStateReadCache {
    inner: RwLock<ForkStateReadCacheInner>,
    miss_lock_stripes: [Mutex<()>; READ_MISS_LOCK_STRIPES],
    account_hits: AtomicU64,
    account_misses: AtomicU64,
    account_coalesced: AtomicU64,
    storage_hits: AtomicU64,
    storage_misses: AtomicU64,
    storage_coalesced: AtomicU64,
    account_unshared_fallbacks: AtomicU64,
    storage_unshared_fallbacks: AtomicU64,
    miss_lock_acquisitions: AtomicU64,
    miss_lock_wait_ns_total: AtomicU64,
    miss_lock_wait_ns_max: AtomicU64,
}

impl Default for ForkStateReadCache {
    fn default() -> Self {
        Self {
            inner: RwLock::default(),
            miss_lock_stripes: std::array::from_fn(|_| Mutex::new(())),
            account_hits: AtomicU64::default(),
            account_misses: AtomicU64::default(),
            account_coalesced: AtomicU64::default(),
            storage_hits: AtomicU64::default(),
            storage_misses: AtomicU64::default(),
            storage_coalesced: AtomicU64::default(),
            account_unshared_fallbacks: AtomicU64::default(),
            storage_unshared_fallbacks: AtomicU64::default(),
            miss_lock_acquisitions: AtomicU64::default(),
            miss_lock_wait_ns_total: AtomicU64::default(),
            miss_lock_wait_ns_max: AtomicU64::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ForkStateReadCacheMetrics {
    pub account_hits: u64,
    pub account_misses: u64,
    /// Lookups that missed initially, waited on a stripe, then reused a fill.
    pub account_coalesced: u64,
    pub storage_hits: u64,
    pub storage_misses: u64,
    /// Lookups that missed initially, waited on a stripe, then reused a fill.
    pub storage_coalesced: u64,
    pub account_unshared_fallbacks: u64,
    pub storage_unshared_fallbacks: u64,
    pub unshared_fallbacks: u64,
    /// All per-key miss-stripe lock acquisitions in the reporting window.
    pub miss_lock_acquisitions: u64,
    pub miss_lock_wait_ns_total: u64,
    pub miss_lock_wait_ns_max: u64,
}

impl ForkStateReadCache {
    /// Record a node-observed header. The supplied parent hash anchors the
    /// previous height without another per-candidate `eth_getBlockByNumber`.
    pub fn record_header(&self, number: u64, hash: B256, parent_hash: B256) {
        let mut inner = self.inner.write().unwrap();
        if let Some(previous_number) = number.checked_sub(1) {
            if inner
                .canonical_hash_by_number
                .get(&previous_number)
                .is_some_and(|known_parent| *known_parent != parent_hash)
            {
                // The observed parent disagrees with our height map. Drop the
                // uncertain suffix; the new header supplies only its own hash
                // and the exact parent identity.
                inner
                    .canonical_hash_by_number
                    .retain(|height, _| *height < previous_number);
            }
            inner
                .canonical_hash_by_number
                .insert(previous_number, parent_hash);
        }
        inner.canonical_hash_by_number.insert(number, hash);
        let oldest_kept = number.saturating_sub(MAX_BLOCK_HASH_HISTORY);
        inner
            .canonical_hash_by_number
            .retain(|height, _| *height >= oldest_kept);
    }

    /// Invalidate cache snapshots and height mappings at or after a known
    /// reorg/gap boundary. Older immutable snapshots remain reusable.
    pub fn invalidate_from(&self, first_invalid_block: u64) {
        let mut inner = self.inner.write().unwrap();
        inner
            .canonical_hash_by_number
            .retain(|height, _| *height < first_invalid_block);
        let invalid_hashes: Vec<B256> = inner
            .blocks
            .iter()
            .filter_map(|(hash, cache)| {
                (cache.block_number >= first_invalid_block).then_some(*hash)
            })
            .collect();
        for hash in &invalid_hashes {
            inner.blocks.remove(hash);
        }
        inner
            .block_order
            .retain(|hash| !invalid_hashes.contains(hash));
    }

    pub(crate) fn hash_for_number(&self, number: u64) -> Option<B256> {
        self.inner
            .read()
            .unwrap()
            .canonical_hash_by_number
            .get(&number)
            .copied()
    }

    fn block_cache(&self, block_hash: B256, block_number: u64) -> Arc<BlockReadCache> {
        {
            let inner = self.inner.read().unwrap();
            if let Some(cache) = inner.blocks.get(&block_hash).cloned() {
                return cache;
            }
        }

        let mut inner = self.inner.write().unwrap();
        if let Some(cache) = inner.blocks.get(&block_hash).cloned() {
            return cache;
        }
        let cache = Arc::new(BlockReadCache::new(block_number));
        inner.blocks.insert(block_hash, cache.clone());
        inner.block_order.push_back(block_hash);
        while inner.blocks.len() > MAX_CACHED_BLOCKS {
            let Some(oldest) = inner.block_order.pop_front() else {
                break;
            };
            inner.blocks.remove(&oldest);
        }
        cache
    }

    fn account(&self, block_hash: B256, block_number: u64, address: Address) -> Option<AccountInfo> {
        let cache = self.block_cache(block_hash, block_number);
        let account = cache.accounts.read().unwrap().get(&address).cloned();
        account
    }

    fn account_hit(&self) {
        self.account_hits.fetch_add(1, Ordering::Relaxed);
    }

    fn account_remote_fetch(&self) {
        self.account_misses.fetch_add(1, Ordering::Relaxed);
    }

    fn account_coalesced(&self) {
        self.account_coalesced.fetch_add(1, Ordering::Relaxed);
    }

    fn account_unshared_fallback(&self) {
        self.account_unshared_fallbacks
            .fetch_add(1, Ordering::Relaxed);
    }

    fn insert_account(
        &self,
        block_hash: B256,
        block_number: u64,
        address: Address,
        account: AccountInfo,
    ) {
        let cache = self.block_cache(block_hash, block_number);
        cache.accounts.write().unwrap().insert(address, account);
    }

    fn storage(
        &self,
        block_hash: B256,
        block_number: u64,
        address: Address,
        slot: U256,
    ) -> Option<U256> {
        let cache = self.block_cache(block_hash, block_number);
        let value = cache
            .storage
            .read()
            .unwrap()
            .get(&(address, slot))
            .copied();
        value
    }

    fn storage_hit(&self) {
        self.storage_hits.fetch_add(1, Ordering::Relaxed);
    }

    fn storage_remote_fetch(&self) {
        self.storage_misses.fetch_add(1, Ordering::Relaxed);
    }

    fn storage_coalesced(&self) {
        self.storage_coalesced.fetch_add(1, Ordering::Relaxed);
    }

    fn storage_unshared_fallback(&self) {
        self.storage_unshared_fallbacks
            .fetch_add(1, Ordering::Relaxed);
    }

    fn miss_stripe(&self, key: impl Hash) -> std::sync::MutexGuard<'_, ()> {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        let index = hasher.finish() as usize % READ_MISS_LOCK_STRIPES;
        let started = Instant::now();
        let guard = self.miss_lock_stripes[index].lock().unwrap();
        let wait_ns = started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        self.miss_lock_acquisitions
            .fetch_add(1, Ordering::Relaxed);
        self.miss_lock_wait_ns_total
            .fetch_add(wait_ns, Ordering::Relaxed);
        self.miss_lock_wait_ns_max
            .fetch_max(wait_ns, Ordering::Relaxed);
        guard
    }

    fn insert_storage(
        &self,
        block_hash: B256,
        block_number: u64,
        address: Address,
        slot: U256,
        value: U256,
    ) {
        let cache = self.block_cache(block_hash, block_number);
        cache
            .storage
            .write()
            .unwrap()
            .insert((address, slot), value);
    }

    pub fn take_metrics(&self) -> ForkStateReadCacheMetrics {
        let account_unshared_fallbacks = self
            .account_unshared_fallbacks
            .swap(0, Ordering::Relaxed);
        let storage_unshared_fallbacks = self
            .storage_unshared_fallbacks
            .swap(0, Ordering::Relaxed);
        ForkStateReadCacheMetrics {
            account_hits: self.account_hits.swap(0, Ordering::Relaxed),
            account_misses: self.account_misses.swap(0, Ordering::Relaxed),
            account_coalesced: self.account_coalesced.swap(0, Ordering::Relaxed),
            storage_hits: self.storage_hits.swap(0, Ordering::Relaxed),
            storage_misses: self.storage_misses.swap(0, Ordering::Relaxed),
            storage_coalesced: self.storage_coalesced.swap(0, Ordering::Relaxed),
            account_unshared_fallbacks,
            storage_unshared_fallbacks,
            unshared_fallbacks: account_unshared_fallbacks + storage_unshared_fallbacks,
            miss_lock_acquisitions: self
                .miss_lock_acquisitions
                .swap(0, Ordering::Relaxed),
            miss_lock_wait_ns_total: self
                .miss_lock_wait_ns_total
                .swap(0, Ordering::Relaxed),
            miss_lock_wait_ns_max: self.miss_lock_wait_ns_max.swap(0, Ordering::Relaxed),
        }
    }
}

/// A database that forks from a specific block using an RPC provider.
/// Per-simulation state is isolated; only immutable remote reads may be shared.
#[derive(Clone)]
pub struct ForkDB {
    provider: Arc<RootProvider>,
    block_id: Option<u64>,
    block_hash: Option<B256>,
    strict_hash_pin: bool,
    shared_cache: Option<Arc<ForkStateReadCache>>,
    diagnostic_deadline: Option<Instant>,
    diagnostic_rpc_budget: Option<Arc<AtomicUsize>>,
    cache_accounts: Arc<RwLock<HashMap<Address, AccountInfo>>>,
    cache_storage: Arc<RwLock<HashMap<Address, HashMap<U256, U256>>>>,
    cache_block_hashes: Arc<RwLock<HashMap<u64, B256>>>,
}

impl ForkDB {
    pub fn new(provider: Arc<RootProvider>, block_id: Option<u64>) -> Self {
        Self::build(provider, block_id, None, None, false, None, None)
    }

    /// Construct a fork that can reuse immutable reads from a shared cache.
    /// If no header hash is known for this height, it deliberately falls back
    /// to the existing per-instance number-pinned reads.
    pub fn new_shared(
        provider: Arc<RootProvider>,
        block_id: Option<u64>,
        shared_cache: Arc<ForkStateReadCache>,
    ) -> Self {
        let block_hash = block_id.and_then(|number| shared_cache.hash_for_number(number));
        Self::build(provider, block_id, block_hash, Some(shared_cache), false, None, None)
    }

    /// Construct a strictly hash-pinned fork for bounded diagnostic execution.
    /// It fails if the retained canonical header map no longer identifies this
    /// hash at the requested height; all account and storage RPCs use that hash.
    pub fn new_hash_pinned(
        provider: Arc<RootProvider>,
        block_number: u64,
        block_hash: B256,
        shared_cache: Arc<ForkStateReadCache>,
    ) -> Result<Self, ForkDbError> {
        if shared_cache.hash_for_number(block_number) != Some(block_hash) {
            return Err(ForkDbError(format!(
                "canonical hash changed or unavailable at block {block_number}"
            )));
        }
        Ok(Self::build(
            provider,
            Some(block_number),
            Some(block_hash),
            Some(shared_cache),
            true,
            Some(Instant::now() + PINNED_DIAGNOSTIC_MAX_DURATION),
            Some(Arc::new(AtomicUsize::new(PINNED_DIAGNOSTIC_MAX_RPC_REQUESTS))),
        ))
    }

    fn build(
        provider: Arc<RootProvider>,
        block_id: Option<u64>,
        block_hash: Option<B256>,
        shared_cache: Option<Arc<ForkStateReadCache>>,
        strict_hash_pin: bool,
        diagnostic_deadline: Option<Instant>,
        diagnostic_rpc_budget: Option<Arc<AtomicUsize>>,
    ) -> Self {
        Self {
            provider,
            block_id,
            block_hash,
            strict_hash_pin,
            shared_cache,
            diagnostic_deadline,
            diagnostic_rpc_budget,
            cache_accounts: Arc::new(RwLock::new(HashMap::new())),
            cache_storage: Arc::new(RwLock::new(HashMap::new())),
            cache_block_hashes: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    fn rpc_block_id(&self) -> BlockId {
        if let Some(hash) = self.block_hash {
            BlockId::hash_canonical(hash)
        } else {
            self.block_id
                .map(BlockId::from)
                .unwrap_or_default()
        }
    }

    fn shared_block_context(&self) -> Option<(Arc<ForkStateReadCache>, B256, u64)> {
        let cache = self.shared_cache.as_ref()?.clone();
        let hash = self.block_hash?;
        let number = self.block_id?;
        Some((cache, hash, number))
    }

    fn claim_diagnostic_requests(&self, request_count: usize) -> Result<(), ForkDbError> {
        if !self.strict_hash_pin {
            return Ok(());
        }
        if self
            .diagnostic_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(ForkDbError("diagnostic state read deadline exceeded".into()));
        }
        let Some(budget) = &self.diagnostic_rpc_budget else {
            return Err(ForkDbError("diagnostic state read budget unavailable".into()));
        };
        budget
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                remaining.checked_sub(request_count)
            })
            .map(|_| ())
            .map_err(|_| ForkDbError("diagnostic state RPC budget exhausted".into()))
    }

    fn diagnostic_timeout(&self) -> Result<Duration, ForkDbError> {
        if !self.strict_hash_pin {
            return Ok(PINNED_DIAGNOSTIC_RPC_TIMEOUT);
        }
        let remaining = self
            .diagnostic_deadline
            .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
            .ok_or_else(|| ForkDbError("diagnostic state read deadline exceeded".into()))?;
        Ok(remaining.min(PINNED_DIAGNOSTIC_RPC_TIMEOUT))
    }

    fn block_on_rpc<F>(&self, future: F) -> Result<F::Output, ForkDbError>
    where
        F: std::future::Future,
    {
        if !self.strict_hash_pin {
            return Ok(self.block_on(future));
        }
        let timeout = self.diagnostic_timeout()?;
        self.block_on(async move { tokio::time::timeout(timeout, future).await })
            .map_err(|_| ForkDbError("diagnostic state RPC timed out".into()))
    }

    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        if let Ok(handle) = Handle::try_current() {
            // We may be inside an async task; move blocking RPC wait to a blocking section.
            return block_in_place(|| handle.block_on(future));
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to create temporary tokio runtime for ForkDB")
            .block_on(future)
    }

    fn read_account_info(
        &self,
        address: Address,
        block_id: BlockId,
    ) -> Result<AccountInfo, ForkDbError> {
        if !use_eth_get_proof_for_account_reads() {
            self.claim_diagnostic_requests(3)?;
            let provider = self.provider.clone();
            let (balance, nonce, code) = self.block_on_rpc(async move {
                tokio::join!(
                    provider.get_balance(address).block_id(block_id.clone()),
                    provider
                        .get_transaction_count(address)
                        .block_id(block_id.clone()),
                    provider.get_code_at(address).block_id(block_id),
                )
            })?;
            let balance = balance.map_err(|e| ForkDbError(e.to_string()))?;
            let nonce = nonce.map_err(|e| ForkDbError(e.to_string()))?;
            let code = code.map_err(|e| ForkDbError(e.to_string()))?;
            let bytecode =
                Bytecode::new_raw(revm::primitives::Bytes::copy_from_slice(code.as_ref()));
            let code_hash = bytecode.hash_slow();
            return Ok(AccountInfo {
                balance: RevmU256::from_be_bytes(balance.to_be_bytes::<32>()),
                nonce,
                code_hash,
                code: Some(bytecode),
            });
        }

        // EIP-1186 combines nonce and balance at the same pinned block. The
        // separately fetched code is checked against the proof's code hash.
        self.claim_diagnostic_requests(2)?;
        let provider = self.provider.clone();
        let proof_block_id = block_id.clone();
        let code_block_id = block_id.clone();
        let (proof, code) = self.block_on_rpc(async move {
            tokio::join!(
                provider
                    .get_proof(address, vec![])
                    .block_id(proof_block_id),
                provider.get_code_at(address).block_id(code_block_id),
            )
        })?;
        let code = code.map_err(|e| ForkDbError(e.to_string()))?;
        let bytecode = Bytecode::new_raw(revm::primitives::Bytes::copy_from_slice(code.as_ref()));
        let code_hash = bytecode.hash_slow();

        match proof {
            Ok(proof) => {
                let proof_code_hash = RevmB256::from_slice(proof.code_hash.as_slice());
                if proof.address != address || proof_code_hash != code_hash {
                    return Err(ForkDbError(
                        "eth_getProof account or code hash did not match pinned code read".into(),
                    ));
                }
                Ok(AccountInfo {
                    balance: RevmU256::from_be_bytes(proof.balance.to_be_bytes::<32>()),
                    nonce: proof.nonce,
                    code_hash,
                    code: Some(bytecode),
                })
            }
            Err(_) => {
                // Some endpoints do not implement EIP-1186 or its block selector.
                // Preserve the same block ID when falling back to the legacy reads.
                self.claim_diagnostic_requests(2)?;
                let provider = self.provider.clone();
                let (balance, nonce) = self.block_on_rpc(async move {
                    tokio::join!(
                        provider.get_balance(address).block_id(block_id.clone()),
                        provider.get_transaction_count(address).block_id(block_id),
                    )
                })?;
                let balance = balance.map_err(|e| ForkDbError(e.to_string()))?;
                let nonce = nonce.map_err(|e| ForkDbError(e.to_string()))?;
                Ok(AccountInfo {
                    balance: RevmU256::from_be_bytes(balance.to_be_bytes::<32>()),
                    nonce,
                    code_hash,
                    code: Some(bytecode),
                })
            }
        }
    }
}

impl DatabaseRef for ForkDB {
    type Error = ForkDbError;

    fn basic_ref(&self, address: RevmAddress) -> Result<Option<AccountInfo>, Self::Error> {
        let address = Address::from_slice(address.as_slice());
        if let Some(info) = self.cache_accounts.read().unwrap().get(&address) {
            return Ok(Some(info.clone()));
        }

        let shared_context = self.shared_block_context();
        if let Some((cache, block_hash, block_number)) = &shared_context {
            if let Some(info) = cache.account(*block_hash, *block_number, address) {
                cache.account_hit();
                self.cache_accounts
                    .write()
                    .unwrap()
                    .insert(address, info.clone());
                return Ok(Some(info));
            }
            let _miss_guard = cache.miss_stripe((0u8, *block_hash, address));
            if let Some(info) = cache.account(*block_hash, *block_number, address) {
                cache.account_hit();
                cache.account_coalesced();
                self.cache_accounts
                    .write()
                    .unwrap()
                    .insert(address, info.clone());
                return Ok(Some(info));
            }
            // Misses count actual remote account fetches, not requests that
            // were coalesced behind another caller's in-flight fetch.
            cache.account_remote_fetch();
            let info = self.read_account_info(address, self.rpc_block_id())?;

            self.cache_accounts
                .write()
                .unwrap()
                .insert(address, info.clone());
            cache.insert_account(*block_hash, *block_number, address, info.clone());
            return Ok(Some(info));
        } else if let Some(cache) = &self.shared_cache {
            cache.account_unshared_fallback();
        }

        let info = self.read_account_info(address, self.rpc_block_id())?;

        self.cache_accounts
            .write()
            .unwrap()
            .insert(address, info.clone());
        if let Some((cache, block_hash, block_number)) = shared_context {
            cache.insert_account(block_hash, block_number, address, info.clone());
        }
        Ok(Some(info))
    }

    fn code_by_hash_ref(&self, _code_hash: RevmB256) -> Result<Bytecode, Self::Error> {
        Err(ForkDbError("code_by_hash not implemented for ForkDB".to_string()))
    }

    fn storage_ref(&self, address: RevmAddress, index: RevmU256) -> Result<RevmU256, Self::Error> {
        let address = Address::from_slice(address.as_slice());
        let index = U256::from_be_bytes(index.to_be_bytes::<32>());
        if let Some(storage) = self.cache_storage.read().unwrap().get(&address) {
            if let Some(value) = storage.get(&index) {
                return Ok(RevmU256::from_be_bytes(value.to_be_bytes::<32>()));
            }
        }

        let shared_context = self.shared_block_context();
        if let Some((cache, block_hash, block_number)) = &shared_context {
            if let Some(value) = cache.storage(*block_hash, *block_number, address, index) {
                cache.storage_hit();
                self.cache_storage
                    .write()
                    .unwrap()
                    .entry(address)
                    .or_default()
                    .insert(index, value);
                return Ok(RevmU256::from_be_bytes(value.to_be_bytes::<32>()));
            }
            let _miss_guard = cache.miss_stripe((1u8, *block_hash, address, index));
            if let Some(value) = cache.storage(*block_hash, *block_number, address, index) {
                cache.storage_hit();
                cache.storage_coalesced();
                self.cache_storage
                    .write()
                    .unwrap()
                    .entry(address)
                    .or_default()
                    .insert(index, value);
                return Ok(value);
            }
            // Storage misses count actual remote fetches; coalesced waiters are
            // tracked independently above.
            cache.storage_remote_fetch();
            self.claim_diagnostic_requests(1)?;

            let block_id = self.rpc_block_id();
            let provider = self.provider.clone();
            let value = self
                .block_on_rpc(async move {
                    provider.get_storage_at(address, index).block_id(block_id).await
                })?
                .map_err(|e| ForkDbError(e.to_string()))?;

            self.cache_storage
                .write()
                .unwrap()
                .entry(address)
                .or_default()
                .insert(index, value);
            cache.insert_storage(*block_hash, *block_number, address, index, value);
            return Ok(value);
        } else if let Some(cache) = &self.shared_cache {
            cache.storage_unshared_fallback();
        }

        let block_id = self.rpc_block_id();
        self.claim_diagnostic_requests(1)?;
        let provider = self.provider.clone();
        let value = self
            .block_on_rpc(async move {
                provider.get_storage_at(address, index).block_id(block_id).await
            })?
            .map_err(|e| ForkDbError(e.to_string()))?;

        self.cache_storage
            .write()
            .unwrap()
            .entry(address)
            .or_default()
            .insert(index, value);
        if let Some((cache, block_hash, block_number)) = shared_context {
            cache.insert_storage(block_hash, block_number, address, index, value);
        }
        Ok(RevmU256::from_be_bytes(value.to_be_bytes::<32>()))
    }

    fn block_hash_ref(&self, number: u64) -> Result<RevmB256, Self::Error> {
        if let Some(hash) = self.cache_block_hashes.read().unwrap().get(&number) {
            return Ok(RevmB256::from_slice(hash.as_slice()));
        }
        if let Some(hash) = self
            .shared_cache
            .as_ref()
            .and_then(|cache| cache.hash_for_number(number))
        {
            self.cache_block_hashes
                .write()
                .unwrap()
                .insert(number, hash);
            return Ok(RevmB256::from_slice(hash.as_slice()));
        }

        if self.strict_hash_pin {
            return Err(ForkDbError(format!(
                "canonical block hash unavailable for diagnostic BLOCKHASH({number})"
            )));
        }

        let provider = self.provider.clone();
        let block = self.block_on(async move {
            provider
                .get_block_by_number(
                    alloy::rpc::types::BlockNumberOrTag::Number(number),
                )
                .await
        })
        .map_err(|e| ForkDbError(e.to_string()))?
        .ok_or_else(|| ForkDbError(format!("Block {} not found", number)))?;

        let hash = block.header.hash;
        self.cache_block_hashes
            .write()
            .unwrap()
            .insert(number, hash);
        Ok(RevmB256::from_slice(hash.as_slice()))
    }
}

impl Database for ForkDB {
    type Error = ForkDbError;

    fn basic(&mut self, address: RevmAddress) -> Result<Option<AccountInfo>, Self::Error> {
        self.basic_ref(address)
    }

    fn code_by_hash(&mut self, code_hash: RevmB256) -> Result<Bytecode, Self::Error> {
        self.code_by_hash_ref(code_hash)
    }

    fn storage(&mut self, address: RevmAddress, index: RevmU256) -> Result<RevmU256, Self::Error> {
        self.storage_ref(address, index)
    }

    fn block_hash(&mut self, number: u64) -> Result<RevmB256, Self::Error> {
        self.block_hash_ref(number)
    }
}
