//! Durable, chain-specific index of Uniswap V4 PoolManager Initialize logs.
//!
//! The archive cursor is intentionally independent of the active-pool discovery
//! cursor. Every decoded Initialize in the configured bounded range is journaled,
//! including pools with no current liquidity. Journal records are synced before a
//! cursor checkpoint is appended.

use alloy::primitives::{address, Address, B256};
use alloy::providers::{Provider, RootProvider};
use alloy::rpc::types::{BlockNumberOrTag, BlockTransactionsKind, Filter, Log};
use alloy::sol;
use alloy::sol_types::SolEvent;
use alloy::transports::http::{Client, Http};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, RwLock, Weak};
use tracing::{info, warn};

pub const V4_POOL_MANAGER: Address =
    address!("000000000004444c5dc75cb358380d2e3de08a90");
const V4_MAINNET_START_BLOCK: u64 = 21_690_000;
const DEFAULT_LOOKBACK_BLOCKS: u64 = 200_000;
const MAX_LOOKBACK_BLOCKS: u64 = 1_000_000;
const DEFAULT_CHUNK_BLOCKS: u64 = 10_000;
const MAX_CHUNK_BLOCKS: u64 = 10_000;
const DEFAULT_REORG_OVERLAP_BLOCKS: u64 = 128;
const MAX_REORG_OVERLAP_BLOCKS: u64 = 2_048;
const MAX_CURSOR_CHECKPOINTS: usize = 256;

static SHARED_INDEXES: LazyLock<Mutex<HashMap<u64, Weak<V4InitializeIndex>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

sol! {
    #[derive(Debug)]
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct V4InitializeMetadata {
    pub pool_id: B256,
    pub currency0: Address,
    pub currency1: Address,
    pub fee: u32,
    pub tick_spacing: i32,
    pub hooks: Address,
    pub block_number: u64,
    pub block_hash: B256,
    pub transaction_hash: B256,
    pub transaction_index: u64,
    pub log_index: u64,
}

impl V4InitializeMetadata {
    pub fn decode(log: &Log) -> Result<Self, String> {
        if log.address() != V4_POOL_MANAGER {
            return Err("v4_initialize_wrong_pool_manager".to_string());
        }
        let raw_log = alloy::primitives::Log {
            address: log.address(),
            data: alloy::primitives::LogData::new_unchecked(
                log.topics().to_vec(),
                log.data().data.clone(),
            ),
        };
        let event = Initialize::decode_log(&raw_log)
            .map_err(|error| format!("v4_initialize_decode_failed: {error}"))?;
        Ok(Self {
            pool_id: event.poolId,
            currency0: event.currency0,
            currency1: event.currency1,
            fee: event.fee.to::<u32>(),
            tick_spacing: event.tickSpacing.as_i32(),
            hooks: event.hooks,
            block_number: log
                .block_number
                .ok_or_else(|| "v4_initialize_missing_block_number".to_string())?,
            block_hash: log
                .block_hash
                .ok_or_else(|| "v4_initialize_missing_block_hash".to_string())?,
            transaction_hash: log
                .transaction_hash
                .ok_or_else(|| "v4_initialize_missing_transaction_hash".to_string())?,
            transaction_index: log
                .transaction_index
                .ok_or_else(|| "v4_initialize_missing_transaction_index".to_string())?,
            log_index: log
                .log_index
                .ok_or_else(|| "v4_initialize_missing_log_index".to_string())?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
enum JournalRecord {
    Upsert {
        chain_id: u64,
        metadata: V4InitializeMetadata,
    },
    Remove {
        chain_id: u64,
        pool_id: B256,
        block_hash: B256,
        transaction_hash: B256,
        transaction_index: u64,
        log_index: u64,
    },
    Rewind { chain_id: u64, from_block: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct V4IndexCursor {
    version: u8,
    chain_id: u64,
    pub coverage_start_block: u64,
    pub last_scanned_block: u64,
    pub last_scanned_block_hash: Option<B256>,
    journal_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct V4IndexCoverage {
    pub from_block: u64,
    pub through_block: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct V4IndexBackfillReport {
    pub from_block: u64,
    pub through_block: u64,
    pub log_requests: u64,
    pub header_requests: u64,
    pub metadata_entries: u64,
}

#[derive(Default)]
struct IndexState {
    entries: HashMap<B256, V4InitializeMetadata>,
    // Entries observed from the live feed or a direct canonical fallback query
    // remain usable beyond the last archive cursor. This is process-local; on
    // restart they must be revalidated by backfill before becoming hits.
    live_entries: HashMap<B256, V4InitializeMetadata>,
    cursor_history: VecDeque<V4IndexCursor>,
    cursor_verified: bool,
    verification_generation: u64,
}

pub struct V4InitializeIndex {
    chain_id: u64,
    journal_path: PathBuf,
    cursor_path: PathBuf,
    state: RwLock<IndexState>,
    io_lock: Mutex<()>,
    mutation_lock: Mutex<()>,
    backfill_lock: tokio::sync::Mutex<()>,
    verification_pending: tokio::sync::watch::Sender<bool>,
}

struct VerificationGuard<'a> {
    index: &'a V4InitializeIndex,
    generation: u64,
    verified: bool,
}

impl Drop for VerificationGuard<'_> {
    fn drop(&mut self) {
        self.index.finish_verification(self.generation, self.verified);
    }
}

impl V4InitializeIndex {
    /// Return the process-wide chain-specific index so the active collector,
    /// main event loop, and hydration workers share one journal and memory view.
    pub fn shared(chain_id: u64) -> Arc<Self> {
        let Ok(mut indexes) = SHARED_INDEXES.lock() else {
            return Arc::new(Self::open(chain_id));
        };
        if let Some(index) = indexes.get(&chain_id).and_then(Weak::upgrade) {
            return index;
        }
        let index = Arc::new(Self::open(chain_id));
        indexes.insert(chain_id, Arc::downgrade(&index));
        index
    }

    pub fn open(chain_id: u64) -> Self {
        let journal_path = PathBuf::from(format!(
            "data/v4_initialize_index_chain_{chain_id}.jsonl"
        ));
        let cursor_path = PathBuf::from(format!(
            "data/v4_initialize_index_cursor_chain_{chain_id}.jsonl"
        ));
        let mut state = IndexState::default();
        Self::load_journal(&journal_path, chain_id, &mut state.entries);
        Self::load_cursors(&cursor_path, chain_id, &mut state.cursor_history);

        let journal_len = std::fs::metadata(&journal_path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if state
            .cursor_history
            .back()
            .is_some_and(|cursor| cursor.journal_bytes > journal_len)
        {
            warn!(
                "[V4-INIT-INDEX] cursor is ahead of metadata journal for chain {}; replaying configured coverage",
                chain_id
            );
            state.cursor_history.clear();
        }
        info!(
            "[V4-INIT-INDEX] loaded chain={} entries={} cursor={:?}",
            chain_id,
            state.entries.len(),
            state.cursor_history.back().map(|cursor| (
                cursor.coverage_start_block,
                cursor.last_scanned_block
            ))
        );
        let (verification_pending, _) = tokio::sync::watch::channel(true);
        Self {
            chain_id,
            journal_path,
            cursor_path,
            state: RwLock::new(state),
            io_lock: Mutex::new(()),
            mutation_lock: Mutex::new(()),
            backfill_lock: tokio::sync::Mutex::new(()),
            verification_pending,
        }
    }

    pub fn lookup(&self, pool_id: B256) -> Option<V4InitializeMetadata> {
        let state = self.state.read().unwrap();
        let metadata = state.entries.get(&pool_id)?;
        let observed_live = state
            .live_entries
            .get(&pool_id)
            .is_some_and(|live| live == metadata);
        let covered = state.cursor_verified && state.cursor_history.back().is_some_and(|cursor| {
            metadata.block_number >= cursor.coverage_start_block
                && metadata.block_number <= cursor.last_scanned_block
        });
        (covered || observed_live).then(|| metadata.clone())
    }

    pub fn coverage(&self) -> Option<V4IndexCoverage> {
        let state = self.state.read().unwrap();
        if !state.cursor_verified {
            return None;
        }
        state.cursor_history.back().map(|cursor| V4IndexCoverage {
            from_block: cursor.coverage_start_block,
            through_block: cursor.last_scanned_block,
        })
    }

    /// Wait until startup/reorg reconciliation has either verified durable
    /// cursor coverage or failed closed so callers may use the bounded fallback.
    pub async fn wait_for_verification(&self) {
        let mut pending = self.verification_pending.subscribe();
        loop {
            if !*pending.borrow_and_update() {
                return;
            }
            if pending.changed().await.is_err() {
                return;
            }
        }
    }

    fn begin_verification(&self) -> u64 {
        let mut state = self.state.write().unwrap();
        state.verification_generation = state.verification_generation.wrapping_add(1);
        state.cursor_verified = false;
        self.verification_pending.send_replace(true);
        state.verification_generation
    }

    fn finish_verification(&self, generation: u64, verified: bool) {
        let mut state = self.state.write().unwrap();
        if state.verification_generation != generation {
            return;
        }
        state.cursor_verified = verified;
        self.verification_pending.send_replace(false);
    }

    /// True only when the durable cursor has scanned the complete requested
    /// range. A miss inside this range is authoritative and must not trigger the
    /// same expensive per-pool historical search again.
    pub fn covers_range(&self, from_block: u64, through_block: u64) -> bool {
        self.coverage().is_some_and(|coverage| {
            coverage.from_block <= from_block && coverage.through_block >= through_block
        })
    }

    pub fn contains_log(&self, metadata: &V4InitializeMetadata) -> bool {
        self.lookup(metadata.pool_id)
            .is_some_and(|indexed| indexed == *metadata)
    }

    /// Persist one Initialize observed on the live log stream. A newer canonical
    /// occurrence wins if a pool key was recreated after a reorg.
    pub fn insert_live(&self, metadata: V4InitializeMetadata) -> Result<(), String> {
        let _mutation = self
            .mutation_lock
            .lock()
            .map_err(|_| "v4_init_index_mutation_lock_poisoned".to_string())?;
        self.append_journal(&[JournalRecord::Upsert {
            chain_id: self.chain_id,
            metadata: metadata.clone(),
        }])?;
        let mut state = self.state.write().unwrap();
        // While restored coverage is unverified, the live feed is the only
        // trusted source. Do not let a stale journal row with a larger saved
        // transaction position suppress a current-process observation.
        if !state.cursor_verified {
            state.entries.insert(metadata.pool_id, metadata.clone());
            state.live_entries.insert(metadata.pool_id, metadata);
            return Ok(());
        }
        Self::apply_upsert(&mut state.entries, metadata.clone());
        if state
            .entries
            .get(&metadata.pool_id)
            .is_some_and(|current| current == &metadata)
        {
            state.live_entries.insert(metadata.pool_id, metadata);
        }
        Ok(())
    }

    /// Apply a removed Initialize log only if the stored entry is that exact log.
    pub fn remove_live(&self, metadata: &V4InitializeMetadata) -> Result<bool, String> {
        let _mutation = self
            .mutation_lock
            .lock()
            .map_err(|_| "v4_init_index_mutation_lock_poisoned".to_string())?;
        self.append_journal(&[JournalRecord::Remove {
            chain_id: self.chain_id,
            pool_id: metadata.pool_id,
            block_hash: metadata.block_hash,
            transaction_hash: metadata.transaction_hash,
            transaction_index: metadata.transaction_index,
            log_index: metadata.log_index,
        }])?;
        let mut state = self.state.write().unwrap();
        let is_same_log = state.entries.get(&metadata.pool_id).is_some_and(|entry| {
            entry.block_hash == metadata.block_hash
                && entry.transaction_hash == metadata.transaction_hash
                && entry.transaction_index == metadata.transaction_index
                && entry.log_index == metadata.log_index
        });
        if is_same_log {
            state.entries.remove(&metadata.pool_id);
        }
        if state
            .live_entries
            .get(&metadata.pool_id)
            .is_some_and(|entry| {
                entry.block_hash == metadata.block_hash
                    && entry.transaction_hash == metadata.transaction_hash
                    && entry.transaction_index == metadata.transaction_index
                    && entry.log_index == metadata.log_index
            })
        {
            state.live_entries.remove(&metadata.pool_id);
        }
        Ok(is_same_log)
    }

    /// Invalidate indexed metadata from a reorg boundary and rewind its separate
    /// cursor. The caller should run `backfill` immediately afterward.
    pub async fn rewind_from(&self, from_block: u64) -> Result<(), String> {
        // Invalidate trust before waiting on the backfill mutex so concurrent
        // hydration cannot continue using a cursor after a reorg was observed.
        self.begin_verification();
        let _backfill = self.backfill_lock.lock().await;
        let generation = self.begin_verification();
        let result = self.rewind_locked(from_block);
        if result.is_err() {
            self.finish_verification(generation, false);
        }
        result
    }

    /// Reconcile the bounded configured history using a cursor independent of
    /// active-pool discovery. The head is supplied by the caller to avoid an
    /// additional `eth_blockNumber` request.
    pub async fn backfill(
        &self,
        provider: Arc<RootProvider>,
        head: u64,
    ) -> Result<V4IndexBackfillReport, String> {
        let generation = self.begin_verification();
        let mut verification = VerificationGuard {
            index: self,
            generation,
            verified: false,
        };
        let _backfill = self.backfill_lock.lock().await;
        let (report, verified) = self.backfill_inner(provider, head).await?;
        verification.verified = verified;
        Ok(report)
    }

    async fn backfill_inner(
        &self,
        provider: Arc<RootProvider>,
        head: u64,
    ) -> Result<(V4IndexBackfillReport, bool), String> {
        let requested_start = configured_lookback_start(head, self.chain_id);
        let history: Vec<V4IndexCursor> = self
            .state
            .read()
            .unwrap()
            .cursor_history
            .iter()
            .cloned()
            .collect();
        let previous = history.last().cloned();
        let overlap = configured_reorg_overlap();

        let mut canonical_checkpoint = None;
        let mut header_requests = 0u64;
        if let Some(previous) = previous.as_ref() {
            for checkpoint in history.iter().rev().take(MAX_CURSOR_CHECKPOINTS) {
                if checkpoint.last_scanned_block_hash.is_none()
                    || checkpoint.last_scanned_block > head
                {
                    continue;
                }
                header_requests = header_requests.saturating_add(1);
                let block = provider
                    .get_block_by_number(
                        BlockNumberOrTag::Number(checkpoint.last_scanned_block),
                    )
                    .await
                    .map_err(|error| format!("v4_index_cursor_hash_check_failed: {error}"))?;
                if block
                    .as_ref()
                    .is_some_and(|block| Some(block.header.hash) == checkpoint.last_scanned_block_hash)
                {
                    canonical_checkpoint = Some(checkpoint.clone());
                    break;
                }
            }
            if canonical_checkpoint.is_none() {
                warn!(
                    "[V4-INIT-INDEX] no canonical cursor checkpoint matched; replaying configured range chain={} from={}",
                    self.chain_id, requested_start
                );
                // Old live observations outside the new verified range may
                // belong to a fork that no saved checkpoint can authenticate.
                // Drop their process-local trust before rebuilding this window.
                let _mutation = self
                    .mutation_lock
                    .lock()
                    .map_err(|_| "v4_init_index_mutation_lock_poisoned".to_string())?;
                let mut state = self.state.write().unwrap();
                state.live_entries.clear();
                // Fail closed even if the following durable rewind append
                // fails: no stale cursor can keep authorizing old journal hits.
                state.cursor_history.clear();
            } else if canonical_checkpoint.as_ref().is_some_and(|cursor| {
                cursor.last_scanned_block != previous.last_scanned_block
            }) {
                info!(
                    "[V4-INIT-INDEX] cursor reorg detected chain={} previous={} common_checkpoint={}; replaying overlap",
                    self.chain_id,
                    previous.last_scanned_block,
                    canonical_checkpoint.as_ref().map(|cursor| cursor.last_scanned_block).unwrap_or_default()
                );
            }
        }

        // Keep coverage contiguous and bounded. If the lookback was expanded,
        // or the last canonical checkpoint predates the current window, scan
        // from the requested boundary instead of claiming an unfilled prefix.
        let (coverage_start, scan_start) = if let Some(checkpoint) = canonical_checkpoint.as_ref() {
            if checkpoint.coverage_start_block > requested_start
                || checkpoint.last_scanned_block < requested_start
            {
                (requested_start, requested_start)
            } else {
                (
                    checkpoint.coverage_start_block,
                    requested_start.max(
                        checkpoint
                            .last_scanned_block
                            .saturating_add(1)
                            .saturating_sub(overlap),
                    ),
                )
            }
        } else {
            // When no saved canonical checkpoint matches, rebuild only the
            // configured range. Old entries may remain in the journal, but do
            // not treat anything outside this rebuilt window as covered.
            (requested_start, requested_start)
        };
        if scan_start > head {
            let latest_checkpoint_verified = canonical_checkpoint
                .as_ref()
                .zip(history.last())
                .is_some_and(|(canonical, latest)| {
                    canonical.last_scanned_block == latest.last_scanned_block
                        && canonical.last_scanned_block_hash == latest.last_scanned_block_hash
                });
            return Ok((V4IndexBackfillReport {
                from_block: scan_start,
                through_block: head,
                header_requests,
                ..Default::default()
            }, latest_checkpoint_verified));
        }

        // The rewind journal record is synced before the cursor is moved back.
        // A crash can therefore only cause redundant replay, never stale reuse.
        self.rewind_locked_with_coverage(scan_start, coverage_start)?;

        let chunk_size = configured_chunk_blocks();
        let mut from = scan_start;
        let mut report = V4IndexBackfillReport {
            from_block: scan_start,
            through_block: head,
            header_requests,
            ..Default::default()
        };
        while from <= head {
            let to = from
                .saturating_add(chunk_size.saturating_sub(1))
                .min(head);
            let before = provider
                .get_block_by_number(
                    BlockNumberOrTag::Number(to),
                )
                .await
                .map_err(|error| {
                    format!("v4_initialize_index_preflight_block_hash_failed_{to}: {error}")
                })?
                .ok_or_else(|| format!("v4_initialize_index_preflight_block_not_found_{to}"))?;
            report.header_requests = report.header_requests.saturating_add(1);
            let filter = Filter::new()
                .address(V4_POOL_MANAGER)
                .event_signature(Initialize::SIGNATURE_HASH)
                .from_block(from)
                .to_block(to);
            let logs = provider.get_logs(&filter).await.map_err(|error| {
                format!("v4_initialize_index_get_logs_failed_{from}_{to}: {error}")
            })?;
            report.log_requests = report.log_requests.saturating_add(1);

            let mut chunk_entries = Vec::with_capacity(logs.len());
            let mut removed_entries = Vec::new();
            for log in &logs {
                let metadata = V4InitializeMetadata::decode(log)?;
                if metadata.block_number < from || metadata.block_number > to {
                    return Err(format!(
                        "v4_initialize_index_log_outside_requested_range_{}_{}",
                        from, to
                    ));
                }
                if log.removed {
                    removed_entries.push(metadata);
                    continue;
                }
                chunk_entries.push(metadata);
            }
            report.metadata_entries = report
                .metadata_entries
                .saturating_add(chunk_entries.len() as u64);

            let marker = provider
                .get_block_by_number(
                    BlockNumberOrTag::Number(to),
                )
                .await
                .map_err(|error| {
                    format!("v4_initialize_index_block_hash_failed_{to}: {error}")
                })?
                .ok_or_else(|| format!("v4_initialize_index_block_not_found_{to}"))?;
            report.header_requests = report.header_requests.saturating_add(1);
            if before.header.hash != marker.header.hash {
                self.rewind_locked_with_coverage(from, coverage_start)?;
                return Err(format!(
                    "v4_initialize_index_reorg_during_log_range_{}_{}",
                    from, to
                ));
            }
            for metadata in &removed_entries {
                self.remove_live(metadata)?;
            }
            // The before/after boundary hashes agree, then metadata reaches
            // durable storage before the cursor checkpoint advances.
            self.upsert_many(&chunk_entries)?;
            self.persist_cursor(V4IndexCursor {
                version: 1,
                chain_id: self.chain_id,
                coverage_start_block: coverage_start,
                last_scanned_block: to,
                last_scanned_block_hash: Some(marker.header.hash),
                journal_bytes: 0,
            })?;
            from = to.saturating_add(1);
            if from == to {
                break;
            }
        }
        info!(
            "[V4-INIT-INDEX] backfill complete chain={} covered={}..={} log_requests={} header_requests={} entries_seen={} indexed_entries={}",
            self.chain_id,
            report.from_block,
            report.through_block,
            report.log_requests,
            report.header_requests,
            report.metadata_entries,
            self.entry_count()
        );
        let verified = canonical_checkpoint.is_some() || report.log_requests > 0;
        Ok((report, verified))
    }

    fn entry_count(&self) -> usize {
        self.state.read().unwrap().entries.len()
    }

    fn load_journal(path: &PathBuf, chain_id: u64, entries: &mut HashMap<B256, V4InitializeMetadata>) {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                warn!("[V4-INIT-INDEX] cannot read {}: {}", path.display(), error);
                return;
            }
        };
        for line in BufReader::new(file).lines() {
            let Ok(line) = line else { break };
            let Ok(record) = serde_json::from_str::<JournalRecord>(&line) else {
                continue;
            };
            match record {
                JournalRecord::Upsert { chain_id: record_chain, metadata }
                    if record_chain == chain_id =>
                {
                    Self::apply_upsert(entries, metadata);
                }
                JournalRecord::Remove {
                    chain_id: record_chain,
                    pool_id,
                    block_hash,
                    transaction_hash,
                    transaction_index,
                    log_index,
                } if record_chain == chain_id => {
                    let matches_removed = entries.get(&pool_id).is_some_and(|entry| {
                        entry.block_hash == block_hash
                            && entry.transaction_hash == transaction_hash
                            && entry.transaction_index == transaction_index
                            && entry.log_index == log_index
                    });
                    if matches_removed {
                        entries.remove(&pool_id);
                    }
                }
                JournalRecord::Rewind { chain_id: record_chain, from_block }
                    if record_chain == chain_id =>
                {
                    entries.retain(|_, entry| entry.block_number < from_block);
                }
                _ => {}
            }
        }
    }

    fn load_cursors(path: &PathBuf, chain_id: u64, history: &mut VecDeque<V4IndexCursor>) {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                warn!("[V4-INIT-INDEX] cannot read {}: {}", path.display(), error);
                return;
            }
        };
        for line in BufReader::new(file).lines() {
            let Ok(line) = line else { break };
            let Ok(cursor) = serde_json::from_str::<V4IndexCursor>(&line) else {
                continue;
            };
            if cursor.version == 1 && cursor.chain_id == chain_id {
                history.push_back(cursor);
                while history.len() > MAX_CURSOR_CHECKPOINTS {
                    history.pop_front();
                }
            }
        }
    }

    fn apply_upsert(entries: &mut HashMap<B256, V4InitializeMetadata>, metadata: V4InitializeMetadata) {
        let replace = entries
            .get(&metadata.pool_id)
            .map_or(true, |existing| {
                (metadata.block_number, metadata.transaction_index, metadata.log_index)
                    >= (existing.block_number, existing.transaction_index, existing.log_index)
            });
        if replace {
            entries.insert(metadata.pool_id, metadata);
        }
    }

    fn upsert_many(&self, metadata: &[V4InitializeMetadata]) -> Result<(), String> {
        if metadata.is_empty() {
            return Ok(());
        }
        let _mutation = self
            .mutation_lock
            .lock()
            .map_err(|_| "v4_init_index_mutation_lock_poisoned".to_string())?;
        let records: Vec<JournalRecord> = metadata
            .iter()
            .cloned()
            .map(|metadata| JournalRecord::Upsert {
                chain_id: self.chain_id,
                metadata,
            })
            .collect();
        self.append_journal(&records)?;
        let mut state = self.state.write().unwrap();
        for entry in metadata {
            Self::apply_upsert(&mut state.entries, entry.clone());
        }
        Ok(())
    }

    fn append_journal(&self, records: &[JournalRecord]) -> Result<(), String> {
        if records.is_empty() {
            return Ok(());
        }
        let _guard = self
            .io_lock
            .lock()
            .map_err(|_| "v4_init_index_io_lock_poisoned".to_string())?;
        if let Some(parent) = self.journal_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("v4_init_index_create_dir_failed: {error}"))?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.journal_path)
            .map_err(|error| format!("v4_init_index_open_journal_failed: {error}"))?;
        let length = file
            .metadata()
            .map_err(|error| format!("v4_init_index_journal_metadata_failed: {error}"))?
            .len();
        if length > 0 {
            file.seek(SeekFrom::End(-1))
                .map_err(|error| format!("v4_init_index_journal_seek_failed: {error}"))?;
            let mut last = [0u8; 1];
            file.read_exact(&mut last)
                .map_err(|error| format!("v4_init_index_journal_read_failed: {error}"))?;
            if last[0] != b'\n' {
                file.write_all(b"\n")
                    .map_err(|error| format!("v4_init_index_journal_newline_failed: {error}"))?;
            }
        }
        for record in records {
            let mut line = serde_json::to_vec(record)
                .map_err(|error| format!("v4_init_index_serialize_failed: {error}"))?;
            line.push(b'\n');
            file.write_all(&line)
                .map_err(|error| format!("v4_init_index_journal_write_failed: {error}"))?;
        }
        file.flush()
            .map_err(|error| format!("v4_init_index_journal_flush_failed: {error}"))?;
        file.sync_data()
            .map_err(|error| format!("v4_init_index_journal_sync_failed: {error}"))?;
        Ok(())
    }

    fn persist_cursor(&self, mut cursor: V4IndexCursor) -> Result<(), String> {
        let _guard = self
            .io_lock
            .lock()
            .map_err(|_| "v4_init_index_io_lock_poisoned".to_string())?;
        if let Some(parent) = self.cursor_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("v4_init_index_create_dir_failed: {error}"))?;
        }
        cursor.journal_bytes = std::fs::metadata(&self.journal_path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.cursor_path)
            .map_err(|error| format!("v4_init_index_open_cursor_failed: {error}"))?;
        let length = file
            .metadata()
            .map_err(|error| format!("v4_init_index_cursor_metadata_failed: {error}"))?
            .len();
        if length > 0 {
            file.seek(SeekFrom::End(-1))
                .map_err(|error| format!("v4_init_index_cursor_seek_failed: {error}"))?;
            let mut last = [0u8; 1];
            file.read_exact(&mut last)
                .map_err(|error| format!("v4_init_index_cursor_read_failed: {error}"))?;
            if last[0] != b'\n' {
                file.write_all(b"\n")
                    .map_err(|error| format!("v4_init_index_cursor_newline_failed: {error}"))?;
            }
        }
        let mut line = serde_json::to_vec(&cursor)
            .map_err(|error| format!("v4_init_index_cursor_serialize_failed: {error}"))?;
        line.push(b'\n');
        file.write_all(&line)
            .map_err(|error| format!("v4_init_index_cursor_write_failed: {error}"))?;
        file.flush()
            .map_err(|error| format!("v4_init_index_cursor_flush_failed: {error}"))?;
        file.sync_data()
            .map_err(|error| format!("v4_init_index_cursor_sync_failed: {error}"))?;
        let mut state = self.state.write().unwrap();
        state.cursor_history.push_back(cursor);
        while state.cursor_history.len() > MAX_CURSOR_CHECKPOINTS {
            state.cursor_history.pop_front();
        }
        Ok(())
    }

    fn rewind_locked(&self, from_block: u64) -> Result<(), String> {
        let coverage_start = self
            .state
            .read()
            .unwrap()
            .cursor_history
            .back()
            .map(|cursor| cursor.coverage_start_block)
            .unwrap_or(from_block);
        self.rewind_locked_with_coverage(from_block, coverage_start)
    }

    fn rewind_locked_with_coverage(
        &self,
        from_block: u64,
        coverage_start_block: u64,
    ) -> Result<(), String> {
        let _mutation = self
            .mutation_lock
            .lock()
            .map_err(|_| "v4_init_index_mutation_lock_poisoned".to_string())?;
        self.append_journal(&[JournalRecord::Rewind {
            chain_id: self.chain_id,
            from_block,
        }])?;
        {
            let mut state = self.state.write().unwrap();
            state
                .entries
                .retain(|_, metadata| metadata.block_number < from_block);
            state
                .live_entries
                .retain(|_, metadata| metadata.block_number < from_block);
        }
        self.persist_cursor(V4IndexCursor {
            version: 1,
            chain_id: self.chain_id,
            coverage_start_block,
            last_scanned_block: from_block.saturating_sub(1),
            last_scanned_block_hash: None,
            journal_bytes: 0,
        })
    }
}

fn configured_lookback_start(head: u64, chain_id: u64) -> u64 {
    let lookback = std::env::var("V4_INIT_INDEX_LOOKBACK_BLOCKS")
        .or_else(|_| std::env::var("V4_DISCOVERY_LOOKBACK"))
        .or_else(|_| std::env::var("V4_HYDRATION_LOOKBACK_BLOCKS"))
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| value.clamp(10_000, MAX_LOOKBACK_BLOCKS))
        .unwrap_or(DEFAULT_LOOKBACK_BLOCKS);
    let deployment_start = if chain_id == 1 {
        V4_MAINNET_START_BLOCK
    } else {
        1
    };
    head.saturating_sub(lookback).max(deployment_start)
}

fn configured_chunk_blocks() -> u64 {
    std::env::var("V4_INIT_INDEX_CHUNK_BLOCKS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| value.clamp(1_000, MAX_CHUNK_BLOCKS))
        .unwrap_or(DEFAULT_CHUNK_BLOCKS)
}

fn configured_reorg_overlap() -> u64 {
    std::env::var("ARCHIVE_DISCOVERY_REORG_OVERLAP_BLOCKS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| value.clamp(1, MAX_REORG_OVERLAP_BLOCKS))
        .unwrap_or(DEFAULT_REORG_OVERLAP_BLOCKS)
}
