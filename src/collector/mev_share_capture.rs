//! Bounded, opt-in persistence for MEV-Share hints used by pinned-block replay.

use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alloy::primitives::{address, Address, B256, TxHash};
use serde::Serialize;
use tracing::{error, info, warn};

use crate::collector::mev_share::MevShareHint;

const CHANNEL_CAPACITY: usize = 256;
const MAX_PARENT_STATE_CAPTURES: usize = 256;
const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAINNET_UNISWAP_V4_POOL_MANAGER: Address =
    address!("000000000004444c5dc75cb358380d2e3de08a90");

#[derive(Serialize)]
struct HintCaptureRecord {
    schema_version: u8,
    received_at_unix_ms: u128,
    handled_at_unix_ms: u128,
    parent_block_number: Option<u64>,
    parent_block_hash: Option<B256>,
    event_hash: Option<TxHash>,
    event_hash_scope: &'static str,
    source_txs: Vec<crate::collector::mev_share::MevShareTxHint>,
    touched_pool_ids: Vec<B256>,
    parent_state_capture_truncated: bool,
    parent_pool_states: Vec<ParentPoolStateCapture>,
    hint: MevShareHint,
}

#[derive(Serialize)]
struct ParentPoolStateCapture {
    pool_id: B256,
    expected_block_number: Option<u64>,
    expected_block_hash: Option<B256>,
    observed_block_number: Option<u64>,
    observed_block_hash: Option<B256>,
    observed_transaction_index: Option<u64>,
    observed_log_index: Option<u64>,
    observed_pool_last_updated_block: Option<u64>,
    state_status: &'static str,
    pool: Option<crate::state::pool::Pool>,
}

pub struct MevShareHintCapture {
    sender: SyncSender<HintCaptureRecord>,
    dropped_queue_full: AtomicU64,
}

impl MevShareHintCapture {
    /// Start capture only when the operator supplies a path. File writing runs
    /// on one bounded background thread; capture failures do not stop scanning.
    pub fn from_env() -> Option<Self> {
        let path = std::env::var_os("MEVSHARE_HINT_CAPTURE_PATH")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())?;
        let max_bytes = std::env::var("MEVSHARE_HINT_CAPTURE_MAX_MB")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(DEFAULT_MAX_BYTES / (1024 * 1024))
            .clamp(1, 1024)
            .saturating_mul(1024 * 1024);
        let (sender, receiver) = sync_channel(CHANNEL_CAPACITY);
        let writer_path = path.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("mevshare-hint-capture".to_string())
            .spawn(move || write_records(receiver, writer_path, max_bytes))
        {
            warn!("[MEVSHARE-CAPTURE] disabled reason=writer_start_failed error={}", error);
            return None;
        }
        info!(
            "[MEVSHARE-CAPTURE] enabled path={} max_bytes={} queue_capacity={}",
            path.display(),
            max_bytes,
            CHANNEL_CAPACITY
        );
        Some(Self {
            sender,
            dropped_queue_full: AtomicU64::new(0),
        })
    }

    pub fn record(
        &self,
        hint: &MevShareHint,
        parent: Option<(u64, B256)>,
        mut touched_pool_ids: Vec<B256>,
        state: &crate::state::State,
    ) {
        touched_pool_ids.sort_unstable();
        touched_pool_ids.dedup();
        let mut parent_state_ids = touched_pool_ids.clone();
        parent_state_ids.extend(hinted_pool_ids(hint, state.chain_id));
        parent_state_ids.sort_unstable();
        parent_state_ids.dedup();
        let parent_state_capture_truncated = parent_state_ids.len() > MAX_PARENT_STATE_CAPTURES;
        parent_state_ids.truncate(MAX_PARENT_STATE_CAPTURES);
        let parent_pool_states = capture_parent_pool_states(state, parent, &parent_state_ids);
        let handled_at = SystemTime::now();
        let handled_at_unix_ms = handled_at
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let elapsed_since_receive = Instant::now()
            .checked_duration_since(hint.observed_at)
            .unwrap_or_default();
        let received_at_unix_ms = handled_at
            .checked_sub(elapsed_since_receive)
            .unwrap_or(UNIX_EPOCH)
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let record = HintCaptureRecord {
            schema_version: 3,
            received_at_unix_ms,
            handled_at_unix_ms,
            parent_block_number: parent.map(|(number, _)| number),
            parent_block_hash: parent.map(|(_, hash)| hash),
            event_hash: hint.hash,
            event_hash_scope: match hint.source_txs.len() {
                0 => "hash_only_or_unknown",
                1 => "single_tx_or_bundle",
                _ => "multi_tx_event",
            },
            source_txs: hint.source_txs.clone(),
            touched_pool_ids,
            parent_state_capture_truncated,
            parent_pool_states,
            hint: hint.clone(),
        };

        if let Err(TrySendError::Full(_)) = self.sender.try_send(record) {
            let dropped = self.dropped_queue_full.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped == 1 || dropped % 100 == 0 {
                warn!(
                    "[MEVSHARE-CAPTURE] dropped_queue_full_total={}",
                    dropped
                );
            }
        }
    }
}

fn hinted_pool_ids(hint: &MevShareHint, chain_id: u64) -> Vec<B256> {
    let v2_sync = alloy::primitives::keccak256("Sync(uint112,uint112)");
    let v2_swap = alloy::primitives::keccak256(
        "Swap(address,uint256,uint256,uint256,uint256,address)",
    );
    let v3_swap = alloy::primitives::keccak256(
        "Swap(address,address,int256,int256,uint160,uint128,int24)",
    );
    let v3_mint = alloy::primitives::keccak256(
        "Mint(address,address,int24,int24,uint128,uint256,uint256)",
    );
    let v3_burn = alloy::primitives::keccak256(
        "Burn(address,int24,int24,uint128,uint256,uint256)",
    );
    let v4_swap = alloy::primitives::keccak256(
        "Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)",
    );
    let v4_modify_liquidity = alloy::primitives::keccak256(
        "ModifyLiquidity(bytes32,address,int24,int24,int256,bytes32)",
    );
    let v4_initialize = alloy::primitives::keccak256(
        "Initialize(bytes32,address,address,uint24,int24,address,uint160,int24)",
    );
    let mut pool_ids = Vec::new();

    for item in &hint.hints {
        let crate::collector::mev_share::Hint::Logs { logs } = item else {
            continue;
        };
        for log in logs {
            let Some(topic0) = log.topics.first().copied().map(B256::from) else {
                continue;
            };
            if topic0 == v2_sync
                || topic0 == v2_swap
                || topic0 == v3_swap
                || topic0 == v3_mint
                || topic0 == v3_burn
            {
                let mut pool_id = [0u8; 32];
                pool_id[12..].copy_from_slice(log.address.as_slice());
                pool_ids.push(B256::from(pool_id));
            } else if chain_id == 1
                && log.address == MAINNET_UNISWAP_V4_POOL_MANAGER
                && (topic0 == v4_swap
                    || topic0 == v4_modify_liquidity
                    || topic0 == v4_initialize)
                && log.topics.len() >= 2
            {
                pool_ids.push(B256::from(log.topics[1]));
            }
        }
    }

    pool_ids
}

fn capture_parent_pool_states(
    state: &crate::state::State,
    parent: Option<(u64, B256)>,
    pool_ids: &[B256],
) -> Vec<ParentPoolStateCapture> {
    let _guard = state.pool_state_update_lock.lock();

    pool_ids
        .iter()
        .map(|pool_id| {
            let version = state
                .pool_state_versions
                .get(pool_id)
                .map(|version| *version);
            let pool = state.pools.get(pool_id).map(|pool| pool.value().clone());
            let invalidated = state.invalid_pool_states.contains_key(pool_id);

            let state_status = match (parent, pool.as_ref(), version) {
                (None, _, _) => "parent_unavailable",
                (Some(_), _, _) if invalidated => "pool_invalidated",
                (Some(_), None, _) => "pool_missing",
                (Some(_), Some(_), None) => "version_missing",
                (Some((block_number, _)), Some(_), Some(version))
                    if version.block_number != block_number =>
                {
                    "block_number_mismatch"
                }
                (Some((_, block_hash)), Some(_), Some(version))
                    if version.block_hash != Some(block_hash) =>
                {
                    "block_hash_mismatch"
                }
                (Some(_), Some(_), Some(version))
                    if version.transaction_index != u64::MAX
                        || version.log_index != u64::MAX =>
                {
                    "not_end_of_block"
                }
                (Some((block_number, _)), Some(pool), Some(_))
                    if pool.last_updated_block != block_number =>
                {
                    "pool_height_mismatch"
                }
                _ => "matched_parent_snapshot",
            };
            let exact_parent_snapshot = state_status == "matched_parent_snapshot";

            ParentPoolStateCapture {
                pool_id: *pool_id,
                expected_block_number: parent.map(|(number, _)| number),
                expected_block_hash: parent.map(|(_, hash)| hash),
                observed_block_number: version.map(|version| version.block_number),
                observed_block_hash: version.and_then(|version| version.block_hash),
                observed_transaction_index: version.map(|version| version.transaction_index),
                observed_log_index: version.map(|version| version.log_index),
                observed_pool_last_updated_block: pool
                    .as_ref()
                    .map(|pool| pool.last_updated_block),
                state_status,
                pool: exact_parent_snapshot.then_some(pool).flatten(),
            }
        })
        .collect()
}

fn write_records(receiver: Receiver<HintCaptureRecord>, path: PathBuf, max_bytes: u64) {
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        if let Err(error) = fs::create_dir_all(parent) {
            error!("[MEVSHARE-CAPTURE] disabled reason=create_dir_failed error={}", error);
            return;
        }
    }
    let file = match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => file,
        Err(error) => {
            error!("[MEVSHARE-CAPTURE] disabled reason=open_failed error={}", error);
            return;
        }
    };
    let mut bytes_written = match file.metadata() {
        Ok(metadata) => metadata.len(),
        Err(error) => {
            error!("[MEVSHARE-CAPTURE] disabled reason=metadata_failed error={}", error);
            return;
        }
    };
    let mut writer = BufWriter::new(file);
    let mut size_limit_reported = false;

    loop {
        match receiver.recv_timeout(Duration::from_secs(1)) {
            Ok(record) => {
                let line = match serde_json::to_vec(&record) {
                    Ok(line) => line,
                    Err(error) => {
                        warn!("[MEVSHARE-CAPTURE] skipped reason=serialize_failed error={}", error);
                        continue;
                    }
                };
                let line_bytes = line.len() as u64 + 1;
                if bytes_written.saturating_add(line_bytes) > max_bytes {
                    if !size_limit_reported {
                        warn!(
                            "[MEVSHARE-CAPTURE] stopped reason=max_bytes_reached bytes_written={} max_bytes={}",
                            bytes_written, max_bytes
                        );
                        size_limit_reported = true;
                    }
                    continue;
                }
                if let Err(error) = writer.write_all(&line).and_then(|_| writer.write_all(b"\n")) {
                    error!("[MEVSHARE-CAPTURE] writer_failed error={}", error);
                    return;
                }
                bytes_written = bytes_written.saturating_add(line_bytes);
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Err(error) = writer.flush() {
                    error!("[MEVSHARE-CAPTURE] flush_failed error={}", error);
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    if let Err(error) = writer.flush() {
        error!("[MEVSHARE-CAPTURE] final_flush_failed error={}", error);
    }
}
