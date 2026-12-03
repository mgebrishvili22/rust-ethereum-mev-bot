#![allow(dead_code, unused_imports, unused_variables)]

use anyhow::{anyhow, Result};
use alloy::providers::Provider;
use std::sync::atomic::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

mod ui;
mod timing;

use rust_ethereum_mev_bot::telemetry_audit::{TelemetryAudit, NtpMonitor};
use rust_ethereum_mev_bot::risk::{InclusionMonitor, InclusionRecommendation, UrgencyLevel};
use rust_ethereum_mev_bot::audit_integration::{initialize_audit_harness, record_opportunity_detected, record_bundle_constructed, record_bundle_submitted};
use rust_ethereum_mev_bot::collector::{Collector, CollectorEvent, PoolEvent};
use rust_ethereum_mev_bot::executor::{BundleRetryQueue, BundleTracker, ExecutorService, LocalSigner, MultiRelayBroadcaster};
use rust_ethereum_mev_bot::executor::balancer_fee::BalancerFlashFeeCache;
use rust_ethereum_mev_bot::executor::lending_flash_fee::LendingFlashPremiumCache;
use rust_ethereum_mev_bot::executor::bundle_tracker::BundleMetadata;
use rust_ethereum_mev_bot::executor::opportunity_journal::{OpportunityJournal, OpportunityJournalRecord};
use rust_ethereum_mev_bot::pricing::mev_learning::{ExecutionOutcome, LearnedParameters, MevLearner};
use rust_ethereum_mev_bot::simulator::{PendingTxPool, RevmSimulator, tax_checker::TaxChecker};
use rust_ethereum_mev_bot::types::{GasCostUnit, Opportunity, PoolState, StrategyType};
use rust_ethereum_mev_bot::config::{Config, StrategyProfile};
use rust_ethereum_mev_bot::state::{self, pool::{Pool, PoolVariant, MakerPSMPool}};
use rust_ethereum_mev_bot::pricing;
use rust_ethereum_mev_bot::strategies::{self, StrategyManager};
use rust_ethereum_mev_bot::diagnostics::FailureAnalyzer;

use alloy::primitives::{address, keccak256, Address, B256, Bytes, TxHash, U256};
use ui::UiEvent;

#[inline]
fn env_bool(name: &str, default: bool) -> bool {
    std::env::var(name)
        .ok()
        .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
        .unwrap_or(default)
}

fn collector_event_scan_id(event: &CollectorEvent) -> B256 {
    fn append(identity: &mut Vec<u8>, value: &[u8]) {
        identity.extend_from_slice(&(value.len() as u64).to_be_bytes());
        identity.extend_from_slice(value);
    }

    let mut identity = Vec::new();
    match event {
        CollectorEvent::NewBlock(header) => {
            identity.push(0);
            identity.extend_from_slice(&header.number.to_be_bytes());
            identity.extend_from_slice(header.hash.as_slice());
        }
        CollectorEvent::PoolUpdate(update) => {
            identity.push(1);
            identity.extend_from_slice(&update.block_number.to_be_bytes());
            identity.extend_from_slice(update.address.as_slice());
            if let Some(block_hash) = update.block_hash {
                identity.extend_from_slice(block_hash.as_slice());
            }
            identity.extend_from_slice(&update.transaction_index.unwrap_or_default().to_be_bytes());
            identity.extend_from_slice(&update.log_index.unwrap_or_default().to_be_bytes());
            if let Some(pool_id) = update.pool_id {
                identity.extend_from_slice(pool_id.as_slice());
            }
            append(&mut identity, format!("{:?}", update.event).as_bytes());
        }
        CollectorEvent::PendingTx(transaction) => {
            return pending_transaction_scan_id(transaction.hash);
        }
        CollectorEvent::MevShareHint(hint) => {
            return mevshare_hint_scan_id(&hint.id, hint.hash);
        }
    }
    keccak256(identity)
}

fn pending_transaction_scan_id(hash: TxHash) -> B256 {
    let mut identity = Vec::with_capacity(33);
    identity.push(2);
    identity.extend_from_slice(hash.as_slice());
    keccak256(identity)
}

fn mevshare_hint_scan_id(id: &str, hash: Option<TxHash>) -> B256 {
    let mut identity = Vec::with_capacity(42 + id.len());
    identity.push(3);
    identity.extend_from_slice(&(id.len() as u64).to_be_bytes());
    identity.extend_from_slice(id.as_bytes());
    if let Some(hash) = hash {
        identity.extend_from_slice(hash.as_slice());
    }
    keccak256(identity)
}

#[cfg(test)]
mod opportunity_identity_tests {
    use super::{mevshare_hint_scan_id, pending_transaction_scan_id};
    use alloy::primitives::TxHash;

    #[test]
    fn scan_ids_are_stable_and_domain_separated() {
        let hash = TxHash::from([7u8; 32]);

        assert_eq!(pending_transaction_scan_id(hash), pending_transaction_scan_id(hash));
        assert_ne!(
            pending_transaction_scan_id(hash),
            mevshare_hint_scan_id("", Some(hash))
        );
        assert_ne!(
            mevshare_hint_scan_id("hint-a", Some(hash)),
            mevshare_hint_scan_id("hint-b", Some(hash))
        );
    }
}

fn expected_contract_code_hash_from_env() -> Result<Option<B256>> {
    let raw = match std::env::var("EXPECTED_CONTRACT_CODE_HASH") {
        Ok(value) if !value.trim().is_empty() => value,
        Ok(_) | Err(std::env::VarError::NotPresent) => return Ok(None),
        Err(error) => {
            return Err(anyhow!("Could not read EXPECTED_CONTRACT_CODE_HASH: {error}"));
        }
    };
    raw.trim()
        .parse::<B256>()
        .map(Some)
        .map_err(|error| anyhow!("Invalid EXPECTED_CONTRACT_CODE_HASH: {error}"))
}

async fn validate_execution_contract_identity(
    provider: &alloy::providers::RootProvider,
    expected_chain_id: u64,
    contract_address: Address,
    expected_code_hash: Option<B256>,
    require_code_hash: bool,
) -> Result<(B256, usize)> {
    let actual_chain_id = provider
        .get_chain_id()
        .await
        .map_err(|error| anyhow!("Could not verify RPC chain ID: {error}"))?;
    if actual_chain_id != expected_chain_id {
        return Err(anyhow!(
            "RPC chain ID mismatch: configured={} rpc={}",
            expected_chain_id, actual_chain_id
        ));
    }

    let code = provider
        .get_code_at(contract_address)
        .await
        .map_err(|error| anyhow!("Could not read configured executor contract code: {error}"))?;
    if code.is_empty() {
        return Err(anyhow!(
            "Configured executor address has no deployed code: {contract_address:#x}"
        ));
    }

    let actual_code_hash = keccak256(code.as_ref());
    match expected_code_hash {
        Some(expected) if expected != actual_code_hash => {
            return Err(anyhow!(
                "Executor contract code hash mismatch at {contract_address:#x}: expected={expected:#x} actual={actual_code_hash:#x}"
            ));
        }
        Some(_) => {}
        None if require_code_hash => {
            return Err(anyhow!(
                "Live submission is blocked: EXPECTED_CONTRACT_CODE_HASH must pin the configured executor bytecode"
            ));
        }
        None => warn!(
            "[EXECUTOR-IDENTITY] expected code hash is not pinned; live submission remains blocked"
        ),
    }

    Ok((actual_code_hash, code.len()))
}

#[inline]
fn env_usize(name: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map(|v| v.clamp(min, max))
        .unwrap_or(default)
}

fn rotate_ids(ids: &[B256], limit: usize, cursor: &std::sync::atomic::AtomicU64) -> Vec<B256> {
    if ids.len() <= limit {
        return ids.to_vec();
    }
    let start = cursor.fetch_add(limit as u64, Ordering::Relaxed) as usize % ids.len();
    (0..limit)
        .map(|offset| ids[(start + offset) % ids.len()])
        .collect()
}

fn select_v3_demand_reserve_ids(
    demanded_ids: impl IntoIterator<Item = B256>,
    limit: usize,
    cursor: &std::sync::atomic::AtomicU64,
) -> Vec<B256> {
    if limit == 0 {
        return Vec::new();
    }
    let mut ids: Vec<B256> = demanded_ids.into_iter().collect();
    ids.sort_unstable();
    ids.dedup();
    rotate_ids(&ids, limit, cursor)
}

fn select_v3_tick_refresh_ids(
    candidates: impl IntoIterator<Item = (B256, u64, bool, bool, bool)>,
    current_block: u64,
    limit: usize,
    demand_cursor: &std::sync::atomic::AtomicU64,
    rotation_cursor: &std::sync::atomic::AtomicU64,
) -> (usize, Vec<B256>) {
    let mut eligible: Vec<(B256, bool)> = candidates
        .into_iter()
        .filter_map(|(id, last_updated_block, is_v3, needs_ticks, demanded)| {
            (is_v3 && (needs_ticks || demanded) && last_updated_block == current_block)
                .then_some((id, demanded))
        })
        .collect();
    eligible.sort_unstable_by_key(|(id, demanded)| (!*demanded, *id));
    let candidate_count = eligible.len();
    let mut demanded_ids: Vec<B256> = eligible
        .iter()
        .filter_map(|(id, demanded)| demanded.then_some(*id))
        .collect();
    let mut regular_ids: Vec<B256> = eligible
        .iter()
        .filter_map(|(id, demanded)| (!demanded).then_some(*id))
        .collect();
    demanded_ids.sort_unstable();
    regular_ids.sort_unstable();

    let selected_demand = rotate_ids(&demanded_ids, limit, demand_cursor);
    if selected_demand.len() >= limit {
        return (candidate_count, selected_demand);
    }
    let remaining = limit.saturating_sub(selected_demand.len());
    let mut selected = selected_demand;
    selected.extend(rotate_ids(&regular_ids, remaining, rotation_cursor));
    (candidate_count, selected)
}

#[cfg(test)]
mod v3_tick_refresh_selection_tests {
    use super::{select_v3_demand_reserve_ids, select_v3_tick_refresh_ids};
    use alloy::primitives::B256;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn selects_only_v3_pools_refreshed_at_the_pinned_head_and_rotates_bounded_set() {
        let first = B256::repeat_byte(1);
        let second = B256::repeat_byte(2);
        let stale = B256::repeat_byte(3);
        let v2 = B256::repeat_byte(4);
        let candidates = [
            (second, 42, true, true, false),
            (stale, 41, true, true, true),
            (v2, 42, false, true, true),
            (first, 42, true, true, false),
            (B256::repeat_byte(5), 42, true, false, false),
        ];
        let demand_cursor = AtomicU64::new(0);
        let rotation_cursor = AtomicU64::new(0);

        let (candidate_count, first_batch) = select_v3_tick_refresh_ids(
            candidates,
            42,
            1,
            &demand_cursor,
            &rotation_cursor,
        );
        let (_, second_batch) = select_v3_tick_refresh_ids(
            candidates,
            42,
            1,
            &demand_cursor,
            &rotation_cursor,
        );

        assert_eq!(candidate_count, 2);
        assert_eq!(first_batch, vec![first]);
        assert_eq!(second_batch, vec![second]);
    }

    #[test]
    fn demanded_route_pools_take_priority_over_rotating_background_pools() {
        let demanded = B256::repeat_byte(9);
        let background = [
            B256::repeat_byte(1),
            B256::repeat_byte(2),
            B256::repeat_byte(3),
        ];
        let candidates = [
            (background[0], 42, true, true, false),
            (background[1], 42, true, true, false),
            (background[2], 42, true, true, false),
            // A demanded route can have a non-empty but incomplete window;
            // rehydrate it even though the ordinary empty-window scan skips it.
            (demanded, 42, true, false, true),
        ];
        let demand_cursor = AtomicU64::new(0);
        let rotation_cursor = AtomicU64::new(0);

        let (_, selected) = select_v3_tick_refresh_ids(
            candidates,
            42,
            2,
            &demand_cursor,
            &rotation_cursor,
        );

        assert_eq!(selected, vec![demanded, background[0]]);
    }

    #[test]
    fn demanded_pools_get_a_bounded_fair_reserve_refresh_batch_before_tick_selection() {
        let ids = [
            B256::repeat_byte(4),
            B256::repeat_byte(1),
            B256::repeat_byte(3),
            B256::repeat_byte(2),
            B256::repeat_byte(1),
        ];
        let cursor = AtomicU64::new(0);

        let first = select_v3_demand_reserve_ids(ids, 2, &cursor);
        let second = select_v3_demand_reserve_ids(ids, 2, &cursor);

        assert_eq!(first, vec![B256::repeat_byte(1), B256::repeat_byte(2)]);
        assert_eq!(second, vec![B256::repeat_byte(3), B256::repeat_byte(4)]);
        assert!(select_v3_demand_reserve_ids(ids, 0, &cursor).is_empty());

        // These pools may not have appeared in the ordinary reserve-refresh
        // rotation. Once the bounded demand batch is explicitly reserve-refreshed,
        // the exact-tick selector admits them at this same pinned head.
        let demand_cursor = AtomicU64::new(0);
        let rotation_cursor = AtomicU64::new(0);
        let candidates = first
            .iter()
            .map(|id| (*id, 42, true, true, true))
            .collect::<Vec<_>>();
        let (_, tick_ids) = select_v3_tick_refresh_ids(
            candidates,
            42,
            2,
            &demand_cursor,
            &rotation_cursor,
        );
        assert_eq!(tick_ids, first);
    }
}

#[derive(Clone, Copy)]
struct RealizedPnl {
    borrow_token: Address,
    profit_before_bribe: U256,
    coinbase_bribe: U256,
    retained_profit: U256,
    profit_usd_before_gas: f64,
    gas_cost_usd: f64,
    net_profit_usd: f64,
}

/// Append-only receipt accounting. Amounts stay decimal strings so downstream
/// analysis does not lose uint256 precision in JSON/JavaScript consumers.
#[derive(serde::Serialize)]
struct RealizedPnlJournalEntry {
    schema_version: u8,
    timestamp_unix_s: u64,
    tx_hash: String,
    opportunity_id: Option<String>,
    execution_status: String,
    strategy: Option<String>,
    predicted_success_probability: Option<f64>,
    predicted_gross_profit_usd: Option<f64>,
    borrow_token: String,
    profit_before_bribe_raw: String,
    coinbase_bribe_raw: String,
    retained_profit_raw: String,
    gas_used: u128,
    effective_gas_price_wei: String,
    eth_price_usd: f64,
    profit_usd_before_gas: f64,
    gas_cost_usd: f64,
    net_profit_usd: f64,
}

static REALIZED_PNL_JOURNAL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn append_realized_pnl(entry: &RealizedPnlJournalEntry) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};

    let path = std::env::var_os("REALIZED_PNL_LOG_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("data/realized_pnl.jsonl"));
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let line = serde_json::to_vec(entry)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let _guard = REALIZED_PNL_JOURNAL_LOCK
        .lock()
        .map_err(|_| std::io::Error::other("realized PnL journal lock poisoned"))?;
    match std::fs::File::open(&path) {
        Ok(existing) => {
            let reader = std::io::BufReader::new(existing);
            for line in std::io::BufRead::lines(reader) {
                let line = line?;
                let Ok(row) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                if row
                    .get("tx_hash")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|tx_hash| tx_hash.eq_ignore_ascii_case(&entry.tx_hash))
                {
                    return Ok(());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path)?;
    let file_len = file.metadata()?.len();
    if file_len > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last_byte = [0_u8; 1];
        file.read_exact(&mut last_byte)?;
        if last_byte[0] != b'\n' {
            file.write_all(b"\n")?;
        }
    }
    file.write_all(&line)?;
    file.write_all(b"\n")?;
    file.sync_data()
}

async fn persist_lifecycle_record(
    journal: OpportunityJournal,
    record: OpportunityJournalRecord,
) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || journal.record_durable(record))
        .await
        .map_err(|error| std::io::Error::other(format!("journal writer task failed: {error}")))?
}

async fn persist_terminal_bundle_record(
    journal: &OpportunityJournal,
    tracker: &BundleTracker,
    tx_hash: TxHash,
    outcome: &str,
    reason: Option<&str>,
    metrics: serde_json::Value,
) {
    let tracked = tracker.get_bundle(tx_hash).await;
    let mut record = OpportunityJournalRecord::new("receipt", outcome);
    record.tx_hash = Some(format!("{tx_hash:#x}"));
    record.reason = reason.map(str::to_owned);
    record.opportunity_id = tracked
        .as_ref()
        .and_then(|bundle| bundle.opportunity_id.clone());
    record.target_block = tracked.as_ref().map(|bundle| bundle.target_block);
    record.metrics = Some(metrics);
    if let Err(error) = persist_lifecycle_record((*journal).clone(), record).await {
        warn!(
            "[OPPORTUNITY-JOURNAL] terminal receipt row not durable tx={:#x} outcome={} error={}",
            tx_hash, outcome, error
        );
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct MevLearnerSnapshot {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    saved_at: u64,
    #[serde(default)]
    outcomes: Vec<ExecutionOutcome>,
    #[serde(default)]
    parameters: LearnedParameters,
}

fn load_mev_learner(learner: &MevLearner) -> Result<()> {
    let path = std::path::Path::new("data/mev_learner.json");
    if !path.exists() {
        info!("[MEV-LEARNER] no saved model; starting with default parameters");
        return Ok(());
    }

    let bytes = std::fs::read(path)?;
    let snapshot: MevLearnerSnapshot = serde_json::from_slice(&bytes)?;
    if snapshot.version > 1 {
        return Err(anyhow!("unsupported MEV learner snapshot version {}", snapshot.version));
    }
    let sample_count = snapshot.outcomes.len();
    learner.restore(snapshot.outcomes, snapshot.parameters);
    info!(
        "[MEV-LEARNER] restored {} outcomes (saved_at={})",
        sample_count, snapshot.saved_at
    );
    Ok(())
}

fn save_mev_learner(learner: &MevLearner) -> Result<()> {
    let (outcomes, parameters) = learner.snapshot();
    let snapshot = MevLearnerSnapshot {
        version: 1,
        saved_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        outcomes,
        parameters,
    };
    let path = std::path::Path::new("data/mev_learner.json");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp_path = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec(&snapshot)?;
    let mut file = std::fs::File::create(&temp_path)?;
    use std::io::Write;
    file.write_all(&bytes)?;
    file.sync_all()?;
    std::fs::rename(&temp_path, path)?;
    Ok(())
}

fn start_mev_learner_persistence(learner: Arc<MevLearner>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        // Consume Tokio's immediate first tick so startup does not overwrite a
        // malformed snapshot before the operator can inspect it.
        interval.tick().await;
        loop {
            interval.tick().await;
            let snapshot_source = learner.clone();
            match tokio::task::spawn_blocking(move || save_mev_learner(&snapshot_source)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => warn!("[MEV-LEARNER] persistence failed: {}", error),
                Err(error) => warn!("[MEV-LEARNER] persistence task failed: {}", error),
            }
        }
    });
}

/// Read the V2 settlement event and calculate realized PnL after the actual
/// coinbase bribe and transaction gas charge. Older deployments without the event return None.
fn receipt_gas_cost_usd(
    receipt: &alloy::rpc::types::eth::TransactionReceipt,
    eth_price_usd: f64,
) -> Option<f64> {
    if !eth_price_usd.is_finite() || eth_price_usd <= 0.0 {
        return None;
    }
    let gas_cost_usd = receipt.gas_used as f64
        * receipt.effective_gas_price as f64
        / 1e18
        * eth_price_usd;
    gas_cost_usd.is_finite().then_some(gas_cost_usd)
}

fn realized_net_profit_usd(
    receipt: &alloy::rpc::types::eth::TransactionReceipt,
    contract: Address,
    eth_price_usd: f64,
) -> Option<RealizedPnl> {
    if !eth_price_usd.is_finite() || eth_price_usd <= 0.0 { return None; }
    let event_topic = keccak256("ArbitrageExecuted(address,uint256,uint256)");
    let weth = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    let usdc = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    let usdt = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
    let dai = address!("6B175474E89094C44Da98b954EedeAC495271d0F");

    for log in receipt.inner.logs() {
        let topics = log.topics();
        if log.address() != contract || topics.len() < 2 || topics[0] != event_topic {
            continue;
        }
        let data = &log.data().data;
        if data.len() < 64 { continue; }
        let borrow_token = Address::from_slice(&topics[1].as_slice()[12..]);
        // The event's `grossProfit` field is actually profit after flash-loan
        // repayment but before the coinbase bribe (see `_finalizeProfit`).
        let profit_before_bribe = U256::from_be_slice(&data[0..32]);
        let coinbase_bribe = U256::from_be_slice(&data[32..64]);
        let retained = profit_before_bribe.checked_sub(coinbase_bribe)?;
        let raw: u128 = retained.try_into().ok()?;
        let profit_usd_before_gas = if borrow_token == weth || borrow_token == Address::ZERO {
            raw as f64 / 1e18 * eth_price_usd
        } else if borrow_token == usdc || borrow_token == usdt {
            raw as f64 / 1e6
        } else if borrow_token == dai {
            raw as f64 / 1e18
        } else {
            return None;
        };
        let gas_cost_usd = receipt_gas_cost_usd(receipt, eth_price_usd)?;
        let net_profit_usd = profit_usd_before_gas - gas_cost_usd;
        if !profit_usd_before_gas.is_finite() || !gas_cost_usd.is_finite() || !net_profit_usd.is_finite() {
            return None;
        }
        return Some(RealizedPnl {
            borrow_token,
            profit_before_bribe,
            coinbase_bribe,
            retained_profit: retained,
            profit_usd_before_gas,
            gas_cost_usd,
            net_profit_usd,
        });
    }
    None
}

/// Apply only event deltas that match the cached pool type and token layout.
/// Callers advance `last_updated_block` only when this returns true.
fn apply_liquidity_delta(current: u128, delta: i128) -> Option<u128> {
    if delta >= 0 {
        current.checked_add(delta as u128)
    } else {
        current.checked_sub(delta.unsigned_abs())
    }
}

fn apply_pool_event_state(pool: &mut Pool, event: PoolEvent) -> bool {
    match event {
        PoolEvent::UniswapV2Sync { reserve0, reserve1 } => match &mut pool.variant {
            PoolVariant::UniswapV2(v2) => {
                v2.reserve0 = reserve0.to::<u128>();
                v2.reserve1 = reserve1.to::<u128>();
                true
            }
            PoolVariant::FluidDex(fluid) => {
                fluid.reserve0 = reserve0.to::<u128>();
                fluid.reserve1 = reserve1.to::<u128>();
                true
            }
            _ => false,
        },
        PoolEvent::UniswapV3Swap { sqrt_price_x96, liquidity, tick } => {
            if !matches!(&pool.variant, PoolVariant::UniswapV3(_)) {
                return false;
            }
            pool.update_v3_state(sqrt_price_x96, liquidity, tick);
            true
        }
        PoolEvent::UniswapV3LiquidityChange {
            tick_lower,
            tick_upper,
            liquidity_delta,
        } => {
            let PoolVariant::UniswapV3(v3) = &mut pool.variant else {
                return false;
            };
            if tick_lower >= tick_upper {
                return false;
            }
            if tick_lower <= v3.tick && v3.tick < tick_upper {
                let Some(liquidity) = apply_liquidity_delta(v3.liquidity, liquidity_delta) else {
                    return false;
                };
                v3.liquidity = liquidity;
            }
            // Mint/Burn changes initialized tick liquidity. The cached tick
            // window is no longer complete, so force exact pricing to reload it.
            v3.ticks.clear();
            true
        }
        PoolEvent::UniswapV4Swap { sqrt_price_x96, liquidity, tick } => {
            if !matches!(&pool.variant, PoolVariant::UniswapV4(_)) {
                return false;
            }
            pool.update_v4_state(sqrt_price_x96, liquidity, tick);
            true
        }
        PoolEvent::UniswapV4LiquidityChange {
            tick_lower,
            tick_upper,
            liquidity_delta,
        } => {
            let PoolVariant::UniswapV4(v4) = &mut pool.variant else {
                return false;
            };
            if tick_lower >= tick_upper {
                return false;
            }
            if tick_lower <= v4.tick && v4.tick < tick_upper {
                let Some(liquidity) = apply_liquidity_delta(v4.liquidity, liquidity_delta) else {
                    return false;
                };
                v4.liquidity = liquidity;
            }
            true
        }
        PoolEvent::BalancerSwap { token_in, token_out, amount_in, amount_out } => {
            let (Ok(amount_in), Ok(amount_out)) =
                (u128::try_from(amount_in), u128::try_from(amount_out))
            else {
                return false;
            };
            let PoolVariant::BalancerV2(balancer) = &mut pool.variant else {
                return false;
            };
            let Some(input_index) = balancer.tokens.iter().position(|token| *token == token_in) else {
                return false;
            };
            let Some(output_index) = balancer.tokens.iter().position(|token| *token == token_out) else {
                return false;
            };
            if input_index == output_index {
                return false;
            }
            let (Some(input_balance), Some(output_balance)) = (
                balancer.balances.get(input_index).copied(),
                balancer.balances.get(output_index).copied(),
            ) else {
                return false;
            };
            let Some(new_input_balance) = input_balance.checked_add(amount_in) else {
                return false;
            };
            let Some(new_output_balance) = output_balance.checked_sub(amount_out) else {
                return false;
            };
            balancer.balances[input_index] = new_input_balance;
            balancer.balances[output_index] = new_output_balance;
            true
        }
        PoolEvent::CurveExchange { sold_id, sold_amount, bought_id, bought_amount } => {
            let (Ok(sold_amount), Ok(bought_amount)) =
                (u128::try_from(sold_amount), u128::try_from(bought_amount))
            else {
                return false;
            };
            let (Ok(sold_index), Ok(bought_index)) =
                (usize::try_from(sold_id), usize::try_from(bought_id))
            else {
                return false;
            };
            let (coins, balances) = match &mut pool.variant {
                PoolVariant::Curve(curve) => (&curve.coins, &mut curve.balances),
                PoolVariant::CurveV2(curve) => (&curve.coins, &mut curve.balances),
                _ => return false,
            };
            if sold_index == bought_index
                || sold_index >= coins.len()
                || bought_index >= coins.len()
            {
                return false;
            }
            let (Some(sold_balance), Some(bought_balance)) = (
                balances.get(sold_index).copied(),
                balances.get(bought_index).copied(),
            ) else {
                return false;
            };
            let Some(new_sold_balance) = sold_balance.checked_add(sold_amount) else {
                return false;
            };
            let Some(new_bought_balance) = bought_balance.checked_sub(bought_amount) else {
                return false;
            };
            balances[sold_index] = new_sold_balance;
            balances[bought_index] = new_bought_balance;
            true
        }
        PoolEvent::UniswapV4Initialize { .. }
        | PoolEvent::MaverickSwap { .. }
        | PoolEvent::CowSwapTrade { .. } => false,
    }
}

/// Cheap pre-filter for the decoder-free backrun scan. The known-router list catches
/// only the major routers, so swaps through newer/smaller routers, aggregators, or
/// direct pool calls slip past (we were scanning just 2-4 of ~360 txs/block, wasting
/// 46/50 REVM slots). This flags ANY contract call that *could* be a swap — non-trivial
/// calldata or ETH-bearing — while skipping obvious non-swaps (plain ETH transfers and
/// ERC20 transfer/approve/transferFrom). `extract_pool_changes` then REVM-confirms: a
/// real swap yields pool deltas, a non-swap yields none (cheaply). Opens the channel
/// from the known-router subset to the whole swap-bearing mempool, bounded by budget.
#[inline]
fn looks_like_swap(tx: &rust_ethereum_mev_bot::types::PendingTransaction) -> bool {
    if tx.to.is_none() { return false; } // contract creation
    let data = &tx.input;
    if data.len() < 4 {
        return !tx.value.is_zero(); // bare ETH transfer: only interesting if it carries value
    }
    let sel = [data[0], data[1], data[2], data[3]];
    // ERC20 transfer / approve / transferFrom — never a DEX swap, skip the REVM cost.
    const TRANSFER: [u8; 4] = [0xa9, 0x05, 0x9c, 0xbb];
    const APPROVE: [u8; 4] = [0x09, 0x5e, 0xa7, 0xb3];
    const TRANSFER_FROM: [u8; 4] = [0x23, 0xb8, 0x72, 0xdd];
    if sel == TRANSFER || sel == APPROVE || sel == TRANSFER_FROM {
        return false;
    }
    // Non-trivial calldata (multi-arg call, e.g. a swap) or an ETH-in swap.
    data.len() >= 68 || !tx.value.is_zero()
}

#[inline]
fn token_decimals_hint(token: Address) -> u8 {
    if token == Address::ZERO {
        return 0;
    }
    if token == address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48")
        || token == address!("dAC17F958D2ee523a2206206994597C13D831ec7")
    {
        6
    } else if token == address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599") {
        8
    } else {
        18
    }
}

#[inline]
fn path_liquidity_snapshot(state: &state::State, targets: &[Address]) -> (usize, u128, u128) {
    let mut hits = 0usize;
    let mut min_liq = u128::MAX;
    let mut total_liq = 0u128;
    for target in targets {
        if let Some(pool) = state.get_pool(target) {
            let (r0, r1) = pool.get_virtual_reserves();
            let local_min = r0.min(r1);
            min_liq = min_liq.min(local_min);
            total_liq = total_liq.saturating_add(r0.saturating_add(r1));
            hits = hits.saturating_add(1);
        }
    }
    if hits == 0 {
        (0, 0, 0)
    } else {
        (hits, min_liq, total_liq)
    }
}

fn batch_flash_opportunities(opps: Vec<Opportunity>) -> Vec<Opportunity> {
    if !env_bool("ENABLE_FLASH_BATCH_MULTICALL", false) || opps.len() < 2 {
        return opps;
    }

    let max_batch = env_usize("MAX_BATCH_OPS", 2, 2, 6);
    let mut used = vec![false; opps.len()];
    let mut out: Vec<Opportunity> = Vec::with_capacity(opps.len());

    for i in 0..opps.len() {
        if used[i] {
            continue;
        }
        used[i] = true;
        let mut base = opps[i].clone();
        let Some(mut base_plan) = base.execution_plan.clone() else {
            out.push(base);
            continue;
        };

        if !base_plan.strategy_name.starts_with("FlashArb_") {
            out.push(base);
            continue;
        }

        let base_token = base_plan.flash_loan_token;
        let base_amount = base_plan.flash_loan_amount;
        let mut merged = 1usize;

        for j in (i + 1)..opps.len() {
            if used[j] || merged >= max_batch {
                continue;
            }
            let cand = &opps[j];
            let Some(cplan) = cand.execution_plan.as_ref() else {
                continue;
            };
            if !cplan.strategy_name.starts_with("FlashArb_")
                || cand.target_block != base.target_block
                || cplan.flash_loan_token != base_token
                || cplan.flash_loan_amount != base_amount
            {
                continue;
            }
            if cplan.targets.is_empty()
                || cplan.payloads.is_empty()
                || cplan.values.is_empty()
                || cplan.targets.len() != cplan.payloads.len()
                || cplan.targets.len() != cplan.values.len()
            {
                continue;
            }

            base_plan.targets.extend(cplan.targets.clone());
            base_plan.payloads.extend(cplan.payloads.clone());
            base_plan.values.extend(cplan.values.clone());
            base.expected_profit = base.expected_profit.saturating_add(cand.expected_profit);
            if base.gas_cost_unit == cand.gas_cost_unit {
                base.gas_cost = base.gas_cost.saturating_add(cand.gas_cost);
            }
            used[j] = true;
            merged = merged.saturating_add(1);
        }

        if merged > 1 {
            info!(
                "[BATCH] merged_flash_calls={} strategy={} target_block={}",
                merged,
                base_plan.strategy_name,
                base.target_block
            );
        }

        base.execution_plan = Some(base_plan);
        out.push(base);
    }

    out
}

#[derive(Clone)]
enum CandidateMode {
    Strategy,
    VictimBackrun { victim_raw_tx: Bytes },
    MevShareBackrun {
        victim_hash: TxHash,
        hint_id: String,
        hint_observed_at: Instant,
    },
}

#[derive(Clone)]
struct ExecutionCandidate {
    opportunity_id: B256,
    scan_id: B256,
    parent_block: Option<u64>,
    parent_hash: Option<B256>,
    opportunity: Opportunity,
    mode: CandidateMode,
}

impl CandidateMode {
    fn label(&self) -> &'static str {
        match self {
            Self::Strategy => "strategy",
            Self::VictimBackrun { .. } => "victim_backrun",
            Self::MevShareBackrun { .. } => "mevshare_backrun",
        }
    }
}

fn enqueue_candidate(
    sender: &mpsc::Sender<ExecutionCandidate>,
    journal: &OpportunityJournal,
    mut opportunity: Opportunity,
    mode: CandidateMode,
    latest_block: u64,
    scan_id: B256,
    parent_block: Option<u64>,
    parent_hash: Option<B256>,
) -> bool {
    if opportunity.execution_plan.is_none() {
        warn!(
            "[OPPORTUNITY-LIFECYCLE] scan_id={:#x} stage=candidate_queue outcome=rejected reason=missing_execution_plan",
            scan_id
        );
        let mut record = OpportunityJournalRecord::new("candidate_queue", "rejected");
        record.scan_id = Some(format!("{scan_id:#x}"));
        record.reason = Some("missing_execution_plan".to_string());
        record.parent_block = parent_block;
        record.parent_hash = parent_hash.map(|hash| format!("{hash:#x}"));
        journal.record(record);
        return false;
    }
    opportunity.target_block = opportunity
        .target_block
        .max(latest_block.saturating_add(1));
    let target_block = opportunity.target_block;
    let strategy = opportunity
        .execution_plan
        .as_ref()
        .map(|plan| plan.strategy_name.clone())
        .unwrap_or_else(|| "unknown".to_string());
    let source = mode.label();
    let mut candidate = ExecutionCandidate {
        opportunity_id: B256::ZERO,
        scan_id,
        parent_block,
        parent_hash,
        opportunity,
        mode,
    };
    candidate.opportunity_id = candidate_dedupe_key(&candidate);
    let opportunity_id = candidate.opportunity_id;
    let mut record = candidate_journal_record(&candidate, "candidate_queue", "queued", None);
    match sender.try_send(candidate) {
        Ok(()) => {
            info!(
                "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=candidate_queue outcome=queued strategy={} target={} source={}",
                opportunity_id, scan_id, strategy, target_block, source
            );
            journal.record(record);
            true
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            warn!(
                "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=candidate_queue outcome=rejected strategy={} target={} reason=queue_full",
                opportunity_id, scan_id, strategy, target_block
            );
            record.outcome = "rejected".to_string();
            record.reason = Some("queue_full".to_string());
            journal.record(record);
            false
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            warn!(
                "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=candidate_queue outcome=rejected strategy={} target={} reason=queue_closed",
                opportunity_id, scan_id, strategy, target_block
            );
            record.outcome = "rejected".to_string();
            record.reason = Some("queue_closed".to_string());
            journal.record(record);
            false
        }
    }
}

fn candidate_journal_record(
    candidate: &ExecutionCandidate,
    stage: &str,
    outcome: &str,
    reason: Option<&str>,
) -> OpportunityJournalRecord {
    let mut record = OpportunityJournalRecord::new(stage, outcome);
    record.scan_id = Some(format!("{:#x}", candidate.scan_id));
    record.opportunity_id = Some(format!("{:#x}", candidate.opportunity_id));
    record.parent_block = candidate.parent_block;
    record.parent_hash = candidate.parent_hash.map(|hash| format!("{hash:#x}"));
    record.target_block = Some(candidate.opportunity.target_block);
    record.reason = reason.map(str::to_owned);
    if let Some(plan) = candidate.opportunity.execution_plan.as_ref() {
        record.strategy = Some(plan.strategy_name.clone());
        record.route = Some(
            plan.token_path
                .iter()
                .map(|token| format!("{token:#x}"))
                .collect(),
        );
        record.amounts_raw = plan
            .flash_loan_amount
            .map(|amount| vec![amount.to_string()]);
    }
    record.victim_tx_hash = match &candidate.mode {
        CandidateMode::MevShareBackrun { victim_hash, .. } => Some(format!("{victim_hash:#x}")),
        CandidateMode::VictimBackrun { .. } => candidate
            .opportunity
            .transactions
            .first()
            .map(|victim| format!("{:#x}", victim.hash)),
        CandidateMode::Strategy => None,
    };
    if let CandidateMode::MevShareBackrun { hint_id, .. } = &candidate.mode {
        record.hint_reference = Some(hint_id.clone());
    }
    record
}

fn event_parent_context(event: &CollectorEvent) -> (Option<u64>, Option<B256>) {
    match event {
        CollectorEvent::NewBlock(header) => {
            (Some(header.number), Some(header.hash))
        }
        CollectorEvent::PoolUpdate(update) => (Some(update.block_number), update.block_hash),
        CollectorEvent::PendingTx(_) | CollectorEvent::MevShareHint(_) => (None, None),
    }
}

fn candidate_dedupe_key(candidate: &ExecutionCandidate) -> B256 {
    let mut identity = Vec::new();
    fn append_field(identity: &mut Vec<u8>, value: &[u8]) {
        identity.extend_from_slice(&(value.len() as u64).to_be_bytes());
        identity.extend_from_slice(value);
    }
    let Some(plan) = candidate.opportunity.execution_plan.as_ref() else {
        return B256::ZERO;
    };
    identity.extend_from_slice(&candidate.opportunity.target_block.to_be_bytes());
    append_field(&mut identity, plan.strategy_name.as_bytes());
    identity.extend_from_slice(plan.flash_loan_token.unwrap_or_default().as_slice());
    append_field(
        &mut identity,
        plan.flash_loan_provider.as_deref().unwrap_or_default().as_bytes(),
    );
    if let Some(amount) = plan.flash_loan_amount {
        append_field(&mut identity, amount.to_string().as_bytes());
    }
    identity.extend_from_slice(&(plan.targets.len() as u64).to_be_bytes());
    for (index, target) in plan.targets.iter().enumerate() {
        identity.extend_from_slice(target.as_slice());
        if let Some(payload) = plan.payloads.get(index) {
            append_field(&mut identity, payload.as_ref());
        }
        if let Some(value) = plan.values.get(index) {
            append_field(&mut identity, value.to_string().as_bytes());
        }
    }
    match &candidate.mode {
        CandidateMode::Strategy => identity.push(0),
        CandidateMode::VictimBackrun { victim_raw_tx } => {
            identity.push(1);
            identity.extend_from_slice(keccak256(victim_raw_tx.as_ref()).as_slice());
        }
        CandidateMode::MevShareBackrun { victim_hash, .. } => {
            identity.push(2);
            identity.extend_from_slice(victim_hash.as_slice());
        }
    }
    keccak256(identity.as_slice())
}

/// Stable execution identity without target block or victim hash. Used only to
/// cool down deterministic strategy routes after the contract REVM rejects them.
fn candidate_revert_key(candidate: &ExecutionCandidate) -> B256 {
    let Some(plan) = candidate.opportunity.execution_plan.as_ref() else {
        return B256::ZERO;
    };
    let mut identity = Vec::new();
    fn append_field(identity: &mut Vec<u8>, value: &[u8]) {
        identity.extend_from_slice(&(value.len() as u64).to_be_bytes());
        identity.extend_from_slice(value);
    }
    append_field(&mut identity, plan.strategy_name.as_bytes());
    identity.extend_from_slice(plan.flash_loan_token.unwrap_or_default().as_slice());
    append_field(
        &mut identity,
        plan.flash_loan_provider.as_deref().unwrap_or_default().as_bytes(),
    );
    if let Some(amount) = plan.flash_loan_amount {
        append_field(&mut identity, amount.to_string().as_bytes());
    }
    identity.extend_from_slice(&(plan.targets.len() as u64).to_be_bytes());
    for (index, target) in plan.targets.iter().enumerate() {
        identity.extend_from_slice(target.as_slice());
        if let Some(payload) = plan.payloads.get(index) {
            append_field(&mut identity, payload.as_ref());
        }
        if let Some(value) = plan.values.get(index) {
            append_field(&mut identity, value.to_string().as_bytes());
        }
    }
    keccak256(identity.as_slice())
}

enum DispatchOutcome {
    Accepted(Option<TxHash>),
    NotSubmitted,
}

async fn dispatch_candidate(
    executor: &ExecutorService,
    candidate: ExecutionCandidate,
    current_base_fee: u128,
    eth_price_usd: f64,
    dry_run: bool,
    journal: OpportunityJournal,
) -> Result<DispatchOutcome, String> {
    let ExecutionCandidate {
        opportunity_id,
        scan_id,
        parent_block,
        parent_hash,
        opportunity,
        mode,
    } = candidate;
    let Some(plan) = opportunity.execution_plan else {
        return Err("candidate has no execution plan".to_string());
    };
    let target_block = opportunity.target_block;
    let min_profit = opportunity.expected_profit;
    let flash_token = plan.flash_loan_token.unwrap_or_default();
    let flash_amount = plan.flash_loan_amount.unwrap_or_default();
    let metadata = opportunity
        .mev_success_probability
        .filter(|probability| probability.is_finite() && (0.0..=1.0).contains(probability))
        .and_then(|predicted_probability| {
            if !eth_price_usd.is_finite() || eth_price_usd <= 0.0 {
                return None;
            }
            let gross_profit_usd = wei_as_eth(opportunity.expected_profit) * eth_price_usd;
            if !gross_profit_usd.is_finite() {
                return None;
            }
            Some(BundleMetadata {
                strategy: plan.strategy_name.clone(),
                borrow_token: (flash_token != Address::ZERO).then_some(flash_token),
                predicted_probability,
                impact_pct: None,
                hops: plan.token_path.len().saturating_sub(1),
                base_fee_gwei: (current_base_fee / 1_000_000_000).min(u64::MAX as u128) as u64,
                gross_profit_usd,
            })
        });

    match mode {
        CandidateMode::Strategy => {
            let result = executor
                .execute_with_flash_loan(
                    &plan.strategy_name,
                    plan.flash_loan_provider,
                    flash_token,
                    flash_amount,
                    plan.targets,
                    plan.payloads,
                    plan.values,
                    min_profit,
                    90,
                    target_block,
                    current_base_fee,
                    plan.token_path,
                    metadata,
                )
                .await?;
            match result {
                Some(hash) => Ok(DispatchOutcome::Accepted(Some(hash))),
                None => Ok(DispatchOutcome::NotSubmitted),
            }
        }
        CandidateMode::VictimBackrun { victim_raw_tx } => {
            let result = executor
                .execute_backrun_with_flash_loan(
                    victim_raw_tx,
                    plan.flash_loan_provider,
                    flash_token,
                    flash_amount,
                    plan.targets,
                    plan.payloads,
                    plan.values,
                    min_profit,
                    50,
                    target_block,
                    current_base_fee,
                    plan.token_path,
                    metadata,
                )
                .await?;
            match result {
                Some(hash) => Ok(DispatchOutcome::Accepted(Some(hash))),
                None => Ok(DispatchOutcome::NotSubmitted),
            }
        }
        CandidateMode::MevShareBackrun {
            victim_hash,
            hint_observed_at,
            hint_id,
        } => {
            let result = executor
                .submit_mevshare_backrun(
                    victim_hash,
                    hint_observed_at,
                    &plan.strategy_name,
                    plan.flash_loan_provider,
                    flash_token,
                    flash_amount,
                    plan.targets,
                    plan.payloads,
                    plan.values,
                    plan.token_path,
                    min_profit,
                    50,
                    target_block,
                    current_base_fee,
                    dry_run,
                    metadata,
                    journal,
                    opportunity_id,
                    scan_id,
                    parent_block,
                    parent_hash,
                    hint_id,
                )
                .await?;
            match result {
                Some(hash) => Ok(DispatchOutcome::Accepted(Some(hash))),
                None => Ok(DispatchOutcome::NotSubmitted),
            }
        }
    }
}

async fn run_candidate_arbiter(
    mut receiver: mpsc::Receiver<ExecutionCandidate>,
    journal: OpportunityJournal,
    executor: Arc<ExecutorService>,
    gas_oracle: Arc<pricing::gas::GasOracle>,
    usd_oracle: Arc<pricing::oracle::UsdOracle>,
    mev_learner: Arc<MevLearner>,
    state: Arc<state::State>,
    max_fee_per_gas: u128,
    batch_window: Duration,
    dry_run: bool,
    state_refresh_ready: Arc<std::sync::atomic::AtomicBool>,
) {
    let mut waiting = Vec::new();
    let mut seen_candidates: HashMap<B256, u64> = HashMap::new();
    let mut failed_strategy_routes: HashMap<B256, u64> = HashMap::new();
    let mut submitted_blocks = HashSet::new();

    loop {
        if waiting.is_empty() {
            match receiver.recv().await {
                Some(candidate) => waiting.push(candidate),
                None => break,
            }
        }

        let collect = tokio::time::sleep(batch_window);
        tokio::pin!(collect);
        loop {
            tokio::select! {
                _ = &mut collect => break,
                candidate = receiver.recv() => match candidate {
                    Some(candidate) => waiting.push(candidate),
                    None => return,
                }
            }
        }

        let latest_block = state.latest_block.load(Ordering::Relaxed);
        if !state_refresh_ready.load(Ordering::Acquire) {
            for candidate in waiting.drain(..) {
                warn!(
                    "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=arbiter outcome=rejected target={} reason=canonical_refresh_not_ready",
                    candidate.opportunity_id,
                    candidate.scan_id,
                    candidate.opportunity.target_block
                );
                journal.record(candidate_journal_record(
                    &candidate,
                    "arbiter",
                    "rejected",
                    Some("canonical_refresh_not_ready"),
                ));
            }
            continue;
        }
        let mut not_expired = Vec::with_capacity(waiting.len());
        for candidate in waiting.drain(..) {
            if candidate.opportunity.target_block <= latest_block {
                info!(
                    "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=arbiter outcome=expired target={} reason=target_block_passed_before_batch",
                    candidate.opportunity_id,
                    candidate.scan_id,
                    candidate.opportunity.target_block
                );
                journal.record(candidate_journal_record(
                    &candidate,
                    "arbiter",
                    "expired",
                    Some("target_block_passed_before_batch"),
                ));
            } else {
                not_expired.push(candidate);
            }
        }
        waiting = not_expired;
        seen_candidates.retain(|_, target| *target > latest_block);
        failed_strategy_routes.retain(|_, retry_after| *retry_after > latest_block);
        submitted_blocks.retain(|target| *target > latest_block);
        if waiting.is_empty() {
            continue;
        }

        let target_block = waiting
            .iter()
            .map(|candidate| candidate.opportunity.target_block)
            .min()
            .unwrap_or_default();
        let mut batch = Vec::new();
        let mut later = Vec::new();
        for candidate in waiting.drain(..) {
            if candidate.opportunity.target_block == target_block {
                batch.push(candidate);
            } else {
                later.push(candidate);
            }
        }
        waiting = later;

        if submitted_blocks.contains(&target_block) {
            for candidate in batch {
                warn!(
                    "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=arbiter outcome=rejected target={} reason=target_block_already_submitted",
                    candidate.opportunity_id, candidate.scan_id, target_block
                );
                journal.record(candidate_journal_record(
                    &candidate,
                    "arbiter",
                    "rejected",
                    Some("target_block_already_submitted"),
                ));
            }
            continue;
        }
        let (base_fee, priority_fee) = gas_oracle.get_fees();
        let Some(gas_price_bound) =
            rust_ethereum_mev_bot::opportunity_scorer::next_block_gas_price_wei(
                base_fee,
                priority_fee,
                max_fee_per_gas,
            )
        else {
            for candidate in batch {
                warn!(
                    "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=arbiter outcome=rejected target={} reason=no_fee_headroom",
                    candidate.opportunity_id, candidate.scan_id, target_block
                );
                journal.record(candidate_journal_record(
                    &candidate,
                    "arbiter",
                    "rejected",
                    Some("no_fee_headroom"),
                ));
            }
            continue;
        };
        let mut scored_batch: Vec<_> = batch
            .into_iter()
            .map(|candidate| {
                let calibrated_probability = candidate
                    .opportunity
                    .mev_success_probability
                    .and_then(|probability| mev_learner.calibrate_probability(probability));
                let score = rust_ethereum_mev_bot::opportunity_scorer::risk_adjusted_net_profit_wei(
                    &candidate.opportunity,
                    gas_price_bound,
                    calibrated_probability,
                );
                (score, candidate)
            })
            .collect();
        scored_batch.sort_unstable_by(|(score_a, candidate_a), (score_b, candidate_b)| {
            score_b
                .cmp(score_a)
                .then_with(|| candidate_a.opportunity.target_block.cmp(&candidate_b.opportunity.target_block))
                .then_with(|| candidate_a.opportunity.gas_cost.cmp(&candidate_b.opportunity.gas_cost))
        });
        let mut scored_batch = VecDeque::from(scored_batch);

        while let Some((_, candidate)) = scored_batch.pop_front() {
            let opportunity_id = candidate.opportunity_id;
            let scan_id = candidate.scan_id;
            if !state_refresh_ready.load(Ordering::Acquire) {
                warn!(
                    "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=arbiter outcome=rejected target={} reason=canonical_refresh_not_ready",
                    opportunity_id, scan_id, target_block
                );
                journal.record(candidate_journal_record(
                    &candidate,
                    "arbiter",
                    "rejected",
                    Some("canonical_refresh_not_ready"),
                ));
                for (_, waiting_candidate) in scored_batch.drain(..) {
                    warn!(
                        "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=arbiter outcome=rejected target={} reason=canonical_refresh_not_ready",
                        waiting_candidate.opportunity_id,
                        waiting_candidate.scan_id,
                        target_block
                    );
                    journal.record(candidate_journal_record(
                        &waiting_candidate,
                        "arbiter",
                        "rejected",
                        Some("canonical_refresh_not_ready"),
                    ));
                }
                break;
            }
            let key = opportunity_id;
            if seen_candidates.contains_key(&key) {
                info!(
                    "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=arbiter outcome=deduplicated target={} reason=duplicate_candidate",
                    opportunity_id, scan_id, target_block
                );
                journal.record(candidate_journal_record(
                    &candidate,
                    "arbiter",
                    "deduplicated",
                    Some("duplicate_candidate"),
                ));
                continue;
            }
            seen_candidates.insert(key, target_block);
            let strategy_mode = matches!(&candidate.mode, CandidateMode::Strategy);
            let revert_key = candidate_revert_key(&candidate);
            if strategy_mode && failed_strategy_routes.contains_key(&revert_key) {
                info!(
                    "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=arbiter outcome=rejected target={} reason=recent_route_revert strategy_key={:?}",
                    opportunity_id, scan_id, target_block, revert_key
                );
                journal.record(candidate_journal_record(
                    &candidate,
                    "arbiter",
                    "rejected",
                    Some("recent_route_revert"),
                ));
                continue;
            }
            let net_profit = rust_ethereum_mev_bot::opportunity_scorer::net_profit_wei(
                &candidate.opportunity,
                gas_price_bound,
            );
            if net_profit.is_zero() {
                info!(
                    "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=arbiter outcome=rejected target={} reason=non_positive_net_after_gas",
                    opportunity_id, scan_id, target_block
                );
                journal.record(candidate_journal_record(
                    &candidate,
                    "arbiter",
                    "rejected",
                    Some("non_positive_net_after_gas"),
                ));
                continue;
            }
            if state.latest_block.load(Ordering::Relaxed) >= target_block {
                info!(
                    "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=arbiter outcome=expired target={} reason=target_block_passed",
                    opportunity_id, scan_id, target_block
                );
                journal.record(candidate_journal_record(
                    &candidate,
                    "arbiter",
                    "expired",
                    Some("target_block_passed"),
                ));
                for (_, waiting_candidate) in scored_batch.drain(..) {
                    info!(
                        "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=arbiter outcome=expired target={} reason=target_block_passed",
                        waiting_candidate.opportunity_id,
                        waiting_candidate.scan_id,
                        target_block
                    );
                    journal.record(candidate_journal_record(
                        &waiting_candidate,
                        "arbiter",
                        "expired",
                        Some("target_block_passed"),
                    ));
                }
                break;
            }

            let source = candidate.mode.label();
            let strategy = candidate
                .opportunity
                .execution_plan
                .as_ref()
                .map(|plan| plan.strategy_name.clone())
                .unwrap_or_else(|| "unknown".to_string());
            match dispatch_candidate(
                &executor,
                candidate.clone(),
                base_fee,
                usd_oracle.get_eth_price_usd(),
                dry_run,
                journal.clone(),
            )
            .await
            {
                Ok(DispatchOutcome::Accepted(tx_hash)) => {
                    info!(
                        "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=dispatch outcome=accepted target={} source={} strategy={} modeled_net_profit_wei={} tx={:?}",
                        opportunity_id, scan_id, target_block, source, strategy, net_profit, tx_hash
                    );
                    let mut record = candidate_journal_record(&candidate, "dispatch", "accepted", None);
                    record.tx_hash = tx_hash.map(|hash| format!("{hash:#x}"));
                    if let Some(tx_hash) = tx_hash {
                        if !executor
                            .bundle_tracker()
                            .set_opportunity_id(tx_hash, format!("{opportunity_id:#x}"))
                            .await
                        {
                            warn!(
                                "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} tx={:#x} stage=receipt_tracking outcome=unlinked reason=bundle_not_found",
                                opportunity_id, tx_hash
                            );
                        }
                        if let Some(tracked) = executor.bundle_tracker().get_bundle(tx_hash).await {
                            record.calldata_hash = tracked
                                .execution_calldata_hash
                                .map(|hash| format!("{hash:#x}"));
                            if tracked.relay_simulation_request_id.is_some()
                                || tracked.relay_submission_request_id.is_some()
                            {
                                record.metrics = Some(serde_json::json!({
                                    "relay": "mev_share",
                                    "simulation_request_id": tracked.relay_simulation_request_id,
                                    "simulation_response_id": tracked.relay_simulation_response_id,
                                    "simulation_result_hash": tracked.relay_simulation_result_hash.map(|hash| format!("{hash:#x}")),
                                    "submission_request_id": tracked.relay_submission_request_id,
                                    "submission_response_id": tracked.relay_submission_response_id,
                                    "submission_bundle_hash": tracked.relay_submission_bundle_hash.map(|hash| format!("{hash:#x}")),
                                }));
                            }
                        }
                    }
                    if let Err(error) = persist_lifecycle_record(journal.clone(), record).await {
                        error!(
                            "[OPPORTUNITY-JOURNAL] accepted dispatch row not durable opportunity_id={:#x} tx={:?} error={}",
                            opportunity_id, tx_hash, error
                        );
                    }
                    submitted_blocks.insert(target_block);
                for (_, waiting_candidate) in scored_batch.drain(..) {
                    info!(
                        "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=arbiter outcome=not_selected target={} reason=another_candidate_accepted_for_target",
                        waiting_candidate.opportunity_id,
                        waiting_candidate.scan_id,
                        target_block
                    );
                    journal.record(candidate_journal_record(
                        &waiting_candidate,
                        "arbiter",
                        "not_selected",
                        Some("another_candidate_accepted_for_target"),
                    ));
                }
                    break;
                }
                Ok(DispatchOutcome::NotSubmitted) => {
                    info!(
                        "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=dispatch outcome=not_submitted target={} source={} strategy={} reason=executor_returned_not_submitted",
                        opportunity_id, scan_id, target_block, source, strategy
                    );
                    journal.record(candidate_journal_record(
                        &candidate,
                        "dispatch",
                        "not_submitted",
                        Some("executor_returned_not_submitted"),
                    ));
                }
                Err(error) => {
                    if strategy_mode && error.contains("V63 REVM reverted") {
                        let retry_after = target_block.saturating_add(3);
                        failed_strategy_routes.insert(revert_key, retry_after);
                        warn!(
                            "[CANDIDATE-ARBITER] cooling strategy route after REVM revert until_block={} strategy={}",
                            retry_after, strategy
                        );
                    }
                    warn!(
                        "[OPPORTUNITY-LIFECYCLE] opportunity_id={:#x} scan_id={:#x} stage=dispatch outcome=rejected target={} source={} strategy={} reason=executor_error error={}",
                        opportunity_id, scan_id, target_block, source, strategy, error
                    );
                    journal.record(candidate_journal_record(
                        &candidate,
                        "dispatch",
                        "rejected",
                        Some("executor_error"),
                    ));
                }
            }
        }
    }
}

#[derive(Clone)]
struct StrategyEvalJob {
    event: CollectorEvent,
    collector_observed_at: Instant,
    main_loop_dequeued_at: Instant,
    queued_at: Instant,
    observed_block: u64,
}

static STRATEGY_EVAL_QUEUE_DROPS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static STRATEGY_EVAL_STALE_DROPS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn strategy_event_name(event: &CollectorEvent) -> &'static str {
    match event {
        CollectorEvent::NewBlock(_) => "new_block",
        CollectorEvent::PoolUpdate(_) => "pool_update",
        CollectorEvent::PendingTx(_) => "pending_tx",
        CollectorEvent::MevShareHint(_) => "mevshare_hint",
    }
}

/// PoolManager and Balancer logs are emitted by singleton contracts. Strategy
/// handlers need the resolved pool address while the original pool ID remains
/// available for state/index lookups.
fn normalize_strategy_event(event: &CollectorEvent, state: &state::State) -> CollectorEvent {
    let CollectorEvent::PoolUpdate(update) = event else {
        return event.clone();
    };
    let Some(pool_id) = update.pool_id else {
        return event.clone();
    };
    let Some(pool) = state.get_pool_by_id(&pool_id) else {
        return event.clone();
    };
    let mut normalized = update.clone();
    normalized.address = pool.address;
    CollectorEvent::PoolUpdate(normalized)
}

fn strategy_job_is_stale(
    job: &StrategyEvalJob,
    state: &state::State,
    max_queue_age: Duration,
) -> bool {
    let latest_block = state.latest_block.load(Ordering::Relaxed);
    match &job.event {
        // A newer block scan supersedes this global scan. The watch channel keeps
        // the newest head queued while workers are busy.
        CollectorEvent::NewBlock(header) => latest_block > header.number,
        CollectorEvent::PoolUpdate(update) => {
            job.collector_observed_at.elapsed() > max_queue_age
                || latest_block.saturating_sub(update.block_number) > 1
        }
        CollectorEvent::PendingTx(_) => {
            job.collector_observed_at.elapsed() > max_queue_age
                || latest_block.saturating_sub(job.observed_block) > 1
        }
        CollectorEvent::MevShareHint(_) => true,
    }
}

fn wei_as_eth(value: U256) -> f64 {
    value.to_string().parse::<f64>().unwrap_or(f64::INFINITY) / 1e18
}

async fn evaluate_strategy_job(
    job: StrategyEvalJob,
    journal: OpportunityJournal,
    ui_sender: mpsc::Sender<UiEvent>,
    strategy_manager: Arc<StrategyManager>,
    candidate_sender: mpsc::Sender<ExecutionCandidate>,
    gas_oracle: Arc<pricing::gas::GasOracle>,
    state: Arc<state::State>,
    max_fee_per_gas: u128,
    max_per_event: usize,
    max_queue_age: Duration,
    state_refresh_ready: Arc<std::sync::atomic::AtomicBool>,
) {
    let event_name = strategy_event_name(&job.event);
    let scan_id = collector_event_scan_id(&job.event);
    let (parent_block, parent_hash) = event_parent_context(&job.event);
    let queue_ms = job.queued_at.elapsed().as_millis();
    let observed_to_strategy_queue_ms = job
        .queued_at
        .saturating_duration_since(job.collector_observed_at)
        .as_millis();
    let collector_to_main_dequeue_ms = job
        .main_loop_dequeued_at
        .saturating_duration_since(job.collector_observed_at)
        .as_millis();
    let main_loop_processing_ms = job
        .queued_at
        .saturating_duration_since(job.main_loop_dequeued_at)
        .as_millis();
    let event_age_ms = job.collector_observed_at.elapsed().as_millis();
    if !state_refresh_ready.load(Ordering::Acquire) {
        debug!("[STRATEGY-EVAL] dropped job event={} reason=canonical_refresh_not_ready", event_name);
        return;
    }
    if strategy_job_is_stale(&job, &state, max_queue_age) {
        let dropped = STRATEGY_EVAL_STALE_DROPS
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if dropped == 1 || dropped % 100 == 0 {
            warn!(
                "[STRATEGY-EVAL] dropped stale jobs total={} event={} observed_to_strategy_queue_ms={} collector_to_main_dequeue_ms={} main_loop_processing_ms={} queue_ms={} event_age_ms={} head={}",
                dropped,
                event_name,
                observed_to_strategy_queue_ms,
                collector_to_main_dequeue_ms,
                main_loop_processing_ms,
                queue_ms,
                event_age_ms,
                state.latest_block.load(Ordering::Relaxed)
            );
        }
        return;
    }

    let started = Instant::now();
    let evaluation = match strategy_manager.evaluate_event_with_outcomes(&job.event).await {
        Ok(evaluation) => evaluation,
        Err(error) => {
            warn!(
                "[OPPORTUNITY-SCAN] scan_id={:#x} stage=strategy_eval outcome=failed event={} reason=strategy_error error={}",
                scan_id, event_name, error
            );
            let mut record = OpportunityJournalRecord::new("strategy_eval", "failed");
            record.scan_id = Some(format!("{scan_id:#x}"));
            record.parent_block = parent_block;
            record.parent_hash = parent_hash.map(|hash| format!("{hash:#x}"));
            record.reason = Some("strategy_error".to_string());
            journal.record(record);
            return;
        }
    };
    let candidates = evaluation.opportunities;
    let strategy_outcomes = evaluation.outcomes;
    let strategy_outcomes_json = serde_json::to_string(&strategy_outcomes)
        .unwrap_or_else(|_| "[]".to_string());
    let candidate_count = candidates.len();
    let non_positive_gross_rejected = candidates
        .iter()
        .filter(|opportunity| opportunity.expected_profit.is_zero())
        .count();
    let planless_strategy_outputs = candidates
        .iter()
        .filter(|opportunity| opportunity.execution_plan.is_none())
        .count();
    let mut opportunities = batch_flash_opportunities(candidates);
    let batched_count = opportunities.len();
    let planless_after_batch = opportunities
        .iter()
        .filter(|opportunity| opportunity.execution_plan.is_none())
        .count();
    opportunities.retain(|opportunity| opportunity.execution_plan.is_some());
    let plan_count = opportunities.len();
    let mut fee_headroom_rejected = 0usize;
    let mut non_positive_net_rejected = 0usize;
    let mut rank_cap_rejected = 0usize;
    let mut missing_victim_tx_rejected = 0usize;
    let mut candidate_queue_rejected = 0usize;

    let mut gas_price_bound = None;
    if !opportunities.is_empty() {
        let (base_fee, priority_fee) = gas_oracle.get_fees();
        gas_price_bound =
            rust_ethereum_mev_bot::opportunity_scorer::next_block_gas_price_wei(
                base_fee,
                priority_fee,
                max_fee_per_gas,
            );
        if let Some(gas_price_bound) = gas_price_bound {
            rust_ethereum_mev_bot::opportunity_scorer::sort_by_net_profit(
                &mut opportunities,
                gas_price_bound,
            );
            opportunities.retain(|opportunity| {
                let positive = !rust_ethereum_mev_bot::opportunity_scorer::net_profit_wei(
                    opportunity,
                    gas_price_bound,
                )
                .is_zero();
                if !positive {
                    non_positive_net_rejected += 1;
                }
                positive
            });
            rank_cap_rejected = opportunities.len().saturating_sub(max_per_event);
            opportunities.truncate(max_per_event);
        } else {
            fee_headroom_rejected = opportunities.len();
            warn!(
                "[OPPORTUNITY-SCAN] scan_id={:#x} stage=gas_rank outcome=all_rejected event={} reason=no_fee_headroom rejected={}",
                scan_id, event_name, opportunities.len()
            );
            opportunities.clear();
        }
    }

    let ranked_count = opportunities.len();
    let candidate_block = state.latest_block.load(Ordering::Relaxed);
    let mut queued_count = 0usize;
    let mut first_candidate_queue_ms = None;
    let mut last_candidate_queue_ms = None;
    for opportunity in opportunities {
        if !state_refresh_ready.load(Ordering::Acquire) {
            debug!("[STRATEGY-EVAL] stopped queuing candidates event={} reason=canonical_refresh_not_ready", event_name);
            break;
        }
        let Some(plan) = opportunity.execution_plan.as_ref() else {
            continue;
        };
        let score_after_gas = rust_ethereum_mev_bot::opportunity_scorer::net_profit_wei(
            &opportunity,
            gas_price_bound.unwrap_or_default(),
        );
        let route = if plan.token_path.is_empty() {
            "unspecified".to_string()
        } else {
            plan.token_path
                .iter()
                .map(|token| format!("{:#x}", token))
                .collect::<Vec<_>>()
                .join("->")
        };
        info!(
            "[OPPORTUNITY-RANK] stage=pre_REVM event={} strategy={} target={} gross_eth={:.8} score_after_gas_eth={:.8} borrow_token={:?} route={} gas_cost={} gas_cost_unit={:?}",
            event_name,
            plan.strategy_name,
            opportunity.target_block.max(candidate_block.saturating_add(1)),
            wei_as_eth(opportunity.expected_profit),
            wei_as_eth(score_after_gas),
            plan.flash_loan_token,
            route,
            opportunity.gas_cost,
            opportunity.gas_cost_unit
        );

        let mode = if opportunity.strategy == StrategyType::Backrun {
            match opportunity
                .transactions
                .first()
                .and_then(|victim| victim.raw_tx.clone())
            {
                Some(victim_raw_tx) => CandidateMode::VictimBackrun { victim_raw_tx },
                None => {
                    missing_victim_tx_rejected += 1;
                    warn!(
                        "[OPPORTUNITY-LIFECYCLE] scan_id={:#x} stage=candidate_build outcome=rejected reason=missing_signed_victim_tx",
                        scan_id
                    );
                    let mut record = OpportunityJournalRecord::new("candidate_build", "rejected");
                    record.scan_id = Some(format!("{scan_id:#x}"));
                    record.parent_block = parent_block;
                    record.parent_hash = parent_hash.map(|hash| format!("{hash:#x}"));
                    record.reason = Some("missing_signed_victim_tx".to_string());
                    journal.record(record);
                    continue;
                }
            }
        } else {
            CandidateMode::Strategy
        };
        if enqueue_candidate(
            &candidate_sender,
            &journal,
            opportunity,
            mode,
            candidate_block,
            scan_id,
            parent_block,
            parent_hash,
        ) {
            queued_count += 1;
            let candidate_queue_ms = job.collector_observed_at.elapsed().as_millis();
            first_candidate_queue_ms.get_or_insert(candidate_queue_ms);
            last_candidate_queue_ms = Some(candidate_queue_ms);
        } else {
            candidate_queue_rejected += 1;
        }
    }

    let elapsed_ms = started.elapsed().as_millis();
    info!(
        "[OPPORTUNITY-SCAN] scan_id={:#x} stage=pre_REVM event={} observed_to_strategy_queue_ms={} collector_to_main_dequeue_ms={} main_loop_processing_ms={} queue_ms={} eval_ms={} observed_to_first_candidate_queue_ms={:?} observed_to_last_candidate_queue_ms={:?} strategy_outputs={} non_positive_gross_rejected={} strategy_planless={} batched_outputs={} batched_planless={} executable_plans={} fee_headroom_rejected={} non_positive_net_rejected={} rank_cap_rejected={} missing_victim_tx_rejected={} ranked={} queued={} candidate_queue_rejected={} strategy_outcomes={}",
        scan_id,
        event_name,
        observed_to_strategy_queue_ms,
        collector_to_main_dequeue_ms,
        main_loop_processing_ms,
        queue_ms,
        elapsed_ms,
        first_candidate_queue_ms,
        last_candidate_queue_ms,
        candidate_count,
        non_positive_gross_rejected,
        planless_strategy_outputs,
        batched_count,
        planless_after_batch,
        plan_count,
        fee_headroom_rejected,
        non_positive_net_rejected,
        rank_cap_rejected,
        missing_victim_tx_rejected,
        ranked_count,
        queued_count,
        candidate_queue_rejected,
        strategy_outcomes_json
    );
    let mut record = OpportunityJournalRecord::new("strategy_eval", "completed");
    record.scan_id = Some(format!("{scan_id:#x}"));
    record.parent_block = parent_block;
    record.parent_hash = parent_hash.map(|hash| format!("{hash:#x}"));
    record.metrics = Some(serde_json::json!({
        "event": event_name,
        "strategy_outputs": candidate_count,
        "strategy_outcomes": strategy_outcomes,
        "non_positive_gross_rejected": non_positive_gross_rejected,
        "planless_strategy_outputs": planless_strategy_outputs,
        "batched_outputs": batched_count,
        "planless_after_batch": planless_after_batch,
        "executable_plans": plan_count,
        "fee_headroom_rejected": fee_headroom_rejected,
        "non_positive_net_rejected": non_positive_net_rejected,
        "rank_cap_rejected": rank_cap_rejected,
        "missing_victim_tx_rejected": missing_victim_tx_rejected,
        "ranked": ranked_count,
        "queued": queued_count,
        "candidate_queue_rejected": candidate_queue_rejected,
        "queue_ms": queue_ms,
        "eval_ms": elapsed_ms,
    }));
    journal.record(record);
    let _ = ui_sender.try_send(UiEvent::UpdateExecutableCandidates(queued_count as u64));
}

fn spawn_strategy_eval(
    tasks: &mut tokio::task::JoinSet<()>,
    job: StrategyEvalJob,
    journal: &OpportunityJournal,
    ui_sender: &mpsc::Sender<UiEvent>,
    strategy_manager: &Arc<StrategyManager>,
    candidate_sender: &mpsc::Sender<ExecutionCandidate>,
    gas_oracle: &Arc<pricing::gas::GasOracle>,
    state: &Arc<state::State>,
    max_fee_per_gas: u128,
    max_per_event: usize,
    max_queue_age: Duration,
    state_refresh_ready: &Arc<std::sync::atomic::AtomicBool>,
) {
    let strategy_manager = strategy_manager.clone();
    let journal = journal.clone();
    let ui_sender = ui_sender.clone();
    let candidate_sender = candidate_sender.clone();
    let gas_oracle = gas_oracle.clone();
    let state = state.clone();
    let state_refresh_ready = state_refresh_ready.clone();
    tasks.spawn(async move {
        evaluate_strategy_job(
            job,
            journal,
            ui_sender,
            strategy_manager,
            candidate_sender,
            gas_oracle,
            state,
            max_fee_per_gas,
            max_per_event,
            max_queue_age,
            state_refresh_ready,
        )
        .await;
    });
}

async fn run_strategy_eval_workers(
    mut latest_block_rx: tokio::sync::watch::Receiver<Option<StrategyEvalJob>>,
    mut pool_event_rx: mpsc::Receiver<StrategyEvalJob>,
    mut pending_event_rx: mpsc::Receiver<StrategyEvalJob>,
    journal: OpportunityJournal,
    ui_sender: mpsc::Sender<UiEvent>,
    strategy_manager: Arc<StrategyManager>,
    candidate_sender: mpsc::Sender<ExecutionCandidate>,
    gas_oracle: Arc<pricing::gas::GasOracle>,
    state: Arc<state::State>,
    max_fee_per_gas: u128,
    max_per_event: usize,
    max_queue_age: Duration,
    worker_count: usize,
    state_refresh_ready: Arc<std::sync::atomic::AtomicBool>,
) {
    let mut tasks = tokio::task::JoinSet::new();
    let mut latest_block_closed = false;
    let mut pool_queue_closed = false;
    let mut pending_queue_closed = false;
    let mut consecutive_pool_jobs = 0usize;
    const MAX_POOL_JOB_BURST: usize = 3;

    loop {
        if tasks.len() >= worker_count {
            if let Some(result) = tasks.join_next().await {
                if let Err(error) = result {
                    warn!("[STRATEGY-EVAL] worker task failed: {}", error);
                }
            }
            continue;
        }
        if latest_block_closed && pool_queue_closed && pending_queue_closed {
            break;
        }

        tokio::select! {
            biased;
            changed = latest_block_rx.changed(), if !latest_block_closed => {
                match changed {
                    Ok(()) => {
                        let job = latest_block_rx.borrow_and_update().clone();
                        if let Some(job) = job {
                            spawn_strategy_eval(
                                &mut tasks, job, &journal, &ui_sender, &strategy_manager, &candidate_sender,
                                &gas_oracle, &state, max_fee_per_gas, max_per_event, max_queue_age,
                                &state_refresh_ready,
                            );
                        }
                    }
                    Err(_) => latest_block_closed = true,
                }
            }
            maybe_job = pool_event_rx.recv(),
                if !pool_queue_closed
                    && (consecutive_pool_jobs < MAX_POOL_JOB_BURST || pending_event_rx.is_empty()) => {
                match maybe_job {
                    Some(job) => {
                        consecutive_pool_jobs = consecutive_pool_jobs.saturating_add(1);
                        spawn_strategy_eval(
                            &mut tasks, job, &journal, &ui_sender, &strategy_manager, &candidate_sender,
                            &gas_oracle, &state, max_fee_per_gas, max_per_event, max_queue_age,
                            &state_refresh_ready,
                        );
                    }
                    None => pool_queue_closed = true,
                }
            }
            maybe_job = pending_event_rx.recv(),
                if !pending_queue_closed
                    && (consecutive_pool_jobs >= MAX_POOL_JOB_BURST || pool_event_rx.is_empty()) => {
                match maybe_job {
                    Some(job) => {
                        consecutive_pool_jobs = 0;
                        spawn_strategy_eval(
                            &mut tasks, job, &journal, &ui_sender, &strategy_manager, &candidate_sender,
                            &gas_oracle, &state, max_fee_per_gas, max_per_event, max_queue_age,
                            &state_refresh_ready,
                        );
                    }
                    None => pending_queue_closed = true,
                }
            }
            joined = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(error)) = joined {
                    warn!("[STRATEGY-EVAL] worker task failed: {}", error);
                }
            }
        }
    }

    while let Some(result) = tasks.join_next().await {
        if let Err(error) = result {
            warn!("[STRATEGY-EVAL] worker task failed during shutdown: {}", error);
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_target(false)
        .finish();
    tracing::subscriber::set_global_default(subscriber)?;

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.tick().await;
        loop {
            interval.tick().await;
            rust_ethereum_mev_bot::rpc_audit::emit_window();
            state::ondemand::emit_v4_hydration_window();
        }
    });

    info!("Starting MEV Bot MEV Bot - GT3 RS Edition");

    // Phase 0: Initialize Telemetry Integrity
    let telemetry_audit = Arc::new(TelemetryAudit::new());
    let ntp_monitor_enabled = env_bool("ENABLE_NTP_MONITOR", true);
    if ntp_monitor_enabled {
        let ntp_monitor = Arc::new(NtpMonitor::new());
        ntp_monitor.start_monitoring().await;
    }
    let post_mortem_validator = Arc::new(rust_ethereum_mev_bot::simulator::integrity::PostMortemValidator::new());
    info!("[PHASE-0] Telemetry Integrity services started (Precision Timing; NTP monitor enabled={})", ntp_monitor_enabled);

    let mut config = Config::from_env()?;
    let strategy_profile =
        StrategyProfile::from_env().map_err(|error| anyhow!(error))?;
    let multi_hop_focus = strategy_profile.is_multi_hop_focus();
    if multi_hop_focus {
        // Keep pool-state maintenance and Multi-Hop's fee/tick inputs active, but
        // remove competing strategy work and victim-driven inputs from this run.
        config.strategies.enable_cyclic = false;
        config.strategies.enable_atomic_arb = false;
        config.strategies.enable_flash_loan_arb = false;
        config.strategies.enable_peg_arb = false;
        config.strategies.enable_sandwich = false;
        config.strategies.enable_backrun = false;
        config.strategies.enable_jit = false;
        config.strategies.enable_multi_hop = true;
        info!(
            "[STRATEGY-PROFILE] selected={} active_strategy=multi_hop pending_tx=false mev_share=false fanout=false pool_shock=false negative_cycle=false liquidation=false",
            strategy_profile.as_str()
        );
    } else {
        info!(
            "[STRATEGY-PROFILE] selected={} individual strategy and input flags are honored",
            strategy_profile.as_str()
        );
    }
    let journal = Arc::new(OpportunityJournal::open(config.node.chain_id)?);
    let recovered_dispatches = journal.recover_pending_dispatches()?;
    if !recovered_dispatches.is_empty() {
        info!(
            "[OPPORTUNITY-JOURNAL] recovered outstanding dispatches={} chain_id={}",
            recovered_dispatches.len(),
            config.node.chain_id
        );
    }
    let mut journal_start = OpportunityJournalRecord::new("runtime", "started");
    journal_start.metrics = Some(serde_json::json!({
        "journal_path": format!("data/opportunity_lifecycle_chain_{}.jsonl", config.node.chain_id)
    }));
    journal.record(journal_start);
    let live_submit_gate = env_bool("ENABLE_REAL_SUBMISSION_IF_READY", false);
    let paper_execution = env_bool("PAPER_EXECUTION", false);
    let effective_live_submission = live_submit_gate && !paper_execution && !config.dry_run;
    if config.dry_run {
        warn!("DRY RUN MODE ENABLED - no real submission will happen");
    } else if !live_submit_gate || paper_execution {
        warn!(
            "SIMULATION-ONLY MODE ENABLED - DRY_RUN=false but broadcasts are blocked (ENABLE_REAL_SUBMISSION_IF_READY={} PAPER_EXECUTION={})",
            live_submit_gate,
            paper_execution
        );
    } else {
        warn!("LIVE MODE ENABLED - submissions can happen");
    }

    let no_tui = std::env::var("NO_TUI")
        .ok()
        .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
        .unwrap_or(false);

    let (ui_tx, ui_rx) = mpsc::channel::<UiEvent>(1000);
    if !no_tui {
        tokio::spawn(async move {
            if let Err(e) = ui::run_tui(ui_rx).await {
                error!("TUI crashed: {}", e);
            }
        });
    } else {
        drop(ui_rx);
    }

    let state = Arc::new(state::State::new_persistent(config.node.chain_id));
    let pending_pool = Arc::new(PendingTxPool::new(1000));

    // Warm-start state from local cache
    let mut legacy_cache_pool_addresses = Vec::new();
    match std::fs::read_to_string("data/pools_cache_v2.json") {
        Ok(raw) => match serde_json::from_str::<Vec<state::pool::Pool>>(&raw) {
            Ok(pools) => {
                let registry_ids: HashSet<B256> = state.priority_pool_ids().into_iter().collect();
                let mut loaded = 0usize;
                let mut registry_preferred = 0usize;
                for pool in pools {
                    if matches!(
                        pool.variant,
                        state::pool::PoolVariant::UniswapV2(_)
                    ) {
                        warn!(
                            "[POOL-CACHE] skipping unverified legacy V2 cache entry address={}",
                            pool.address
                        );
                        legacy_cache_pool_addresses.push(pool.address);
                        continue;
                    }
                    // The append-only discovered registry was restored first and
                    // deliberately marks its entries stale. Do not overwrite those
                    // newer pool identities/state with the older snapshot cache.
                    if registry_ids.contains(&pool.get_id()) {
                        registry_preferred += 1;
                        continue;
                    }
                    if let state::pool::PoolVariant::UniswapV3(v3) = &pool.variant {
                        if v3
                            .factory
                            .map_or(true, |factory| !state::pool::supported_v3_factory(factory))
                        {
                            warn!(
                                "[POOL-CACHE] skipping unverified V3 cache entry address={} factory={:?}",
                                pool.address,
                                v3.factory
                            );
                            legacy_cache_pool_addresses.push(pool.address);
                            continue;
                        }
                    }
                    state.update_pool(pool);
                    loaded += 1;
                }
                info!("Loaded {} pools from data/pools_cache_v2.json; kept {} discovered-registry entries", loaded, registry_preferred);
            }
            Err(e) => warn!("Failed to parse data/pools_cache_v2.json: {}", e),
        },
        Err(_) => warn!("Pool cache not found: data/pools_cache_v2.json"),
    }

    // Seed Virtual Pools
    {
        let dai = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
        let usdc = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        let usdt = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
        
        state.update_pool(Pool {
            address: address!("89B78CfA322F6C573f8d5817B3f47eD0b8E14106"), 
            token0: dai, token1: usdc,
            last_updated_block: 1,
            variant: PoolVariant::MakerPSM(MakerPSMPool {
                base_token: dai, peg_token: usdc,
                fee_in_bps: 1, fee_out_bps: 1,
                limit: U256::from(100_000_000 * 10u128.pow(18)),
            }),
        });
        info!("[V37-ELITE] Virtual pools seeded (Maker PSM)");
    }

    let primary_rpc_client = alloy::rpc::client::RpcClient::builder()
        .layer(rust_ethereum_mev_bot::rpc_audit::layer(
            rust_ethereum_mev_bot::rpc_audit::RpcTransport::Http,
        ))
        .http(config.node.http_url.parse()?);
    let provider = Arc::new(
        alloy::providers::ProviderBuilder::new()
            .disable_recommended_fillers()
            .connect_client(primary_rpc_client),
    );
    let contract_address: Address = config.executor.contract_address.parse()?;
    let expected_contract_code_hash = expected_contract_code_hash_from_env()?;
    let (contract_code_hash, contract_code_bytes) = validate_execution_contract_identity(
        provider.as_ref(),
        config.node.chain_id,
        contract_address,
        expected_contract_code_hash,
        effective_live_submission,
    )
    .await?;
    let contract_identity_status = if expected_contract_code_hash.is_some() {
        "hash_verified"
    } else {
        "code_present_unpinned"
    };
    info!(
        "[EXECUTOR-IDENTITY] status={} chain_id={} address={:#x} code_bytes={} code_hash={:#x} expected_hash_configured={} live_submission={}",
        contract_identity_status,
        config.node.chain_id,
        contract_address,
        contract_code_bytes,
        contract_code_hash,
        expected_contract_code_hash.is_some(),
        effective_live_submission
    );
    let balancer_flash_fee_cache = BalancerFlashFeeCache::default();
    let lending_flash_premium_cache = LendingFlashPremiumCache::default();
    let enable_pool_shock = !multi_hop_focus && env_bool("ENABLE_POOL_SHOCK", true);
    let enable_negative_cycle = !multi_hop_focus && env_bool("ENABLE_NEGATIVE_CYCLE", true);
    let v4_init_index = state::v4_init_index::V4InitializeIndex::shared(config.node.chain_id);
    let fork_state_cache = Arc::new(
        rust_ethereum_mev_bot::simulator::fork_db::ForkStateReadCache::default(),
    );
    let fork_cache_audit = fork_state_cache.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.tick().await;
        loop {
            interval.tick().await;
            let metrics = fork_cache_audit.take_metrics();
            info!(
                "[FORK-STATE-CACHE] window_secs=60 account_hits={} account_misses={} account_coalesced={} storage_hits={} storage_misses={} storage_coalesced={} account_unshared_fallbacks={} storage_unshared_fallbacks={} unshared_fallbacks={} miss_lock_acquisitions={} miss_lock_wait_total_us={} miss_lock_wait_max_us={}",
                metrics.account_hits,
                metrics.account_misses,
                metrics.account_coalesced,
                metrics.storage_hits,
                metrics.storage_misses,
                metrics.storage_coalesced,
                metrics.account_unshared_fallbacks,
                metrics.storage_unshared_fallbacks,
                metrics.unshared_fallbacks,
                metrics.miss_lock_acquisitions,
                metrics.miss_lock_wait_ns_total / 1_000,
                metrics.miss_lock_wait_ns_max / 1_000,
            );
        }
    });
    // Recover V4 pools first observed after the one-time archive scan. This is
    // demand-driven and deduplicated by pool ID, so unknown singleton log events
    // do not force another full Initialize-history scan.
    let hydration_queue = state::ondemand::HydrationQueue::new(provider.clone(), state.clone());
    let legacy_cache_hydration_cap =
        env_usize("LEGACY_CACHE_HYDRATION_MAX", 256, 1, 5_000);
    let mut legacy_cache_hydrated = 0usize;
    for pool in legacy_cache_pool_addresses
        .into_iter()
        .take(legacy_cache_hydration_cap)
    {
        if hydration_queue.enqueue_pool(pool, "legacy_cache_provenance") {
            legacy_cache_hydrated += 1;
        }
    }
    if legacy_cache_hydrated > 0 {
        info!(
            "[POOL-CACHE] queued {} legacy pool entries for bounded on-chain provenance validation cap={}",
            legacy_cache_hydrated,
            legacy_cache_hydration_cap
        );
    }

    let initial_block = match alloy::providers::Provider::get_block_number(provider.as_ref()).await {
        Ok(block_num) => {
            state.latest_block.store(block_num, Ordering::Relaxed);
            pending_pool.on_new_block(block_num);
            info!("Seeded latest block: {}", block_num);
            Some(block_num)
        }
        Err(error) => {
            warn!("Could not seed latest block before graph construction: {}", error);
            None
        }
    };
    if config.strategies.enable_flash_loan_arb
        || config.strategies.enable_multi_hop
        || enable_pool_shock
        || enable_negative_cycle
    {
        balancer_flash_fee_cache.start_refresh(state.clone(), provider.clone());
    }
    if config.strategies.enable_flash_loan_arb {
        lending_flash_premium_cache.start_refresh(state.clone(), provider.clone());
    }
    if let Some(initial_block) = initial_block {
        if multi_hop_focus {
            info!("[V4-INIT-INDEX] startup history backfill skipped by multihop_focus; V4 is outside the active executor route set");
        } else {
            let index = v4_init_index.clone();
            let index_provider = provider.clone();
            tokio::spawn(async move {
                match index.backfill(index_provider, initial_block).await {
                    Ok(report) => info!(
                        "[V4-INIT-INDEX] startup range={}..={} logs={} headers={} metadata={}",
                        report.from_block,
                        report.through_block,
                        report.log_requests,
                        report.header_requests,
                        report.metadata_entries
                    ),
                    Err(error) => warn!("[V4-INIT-INDEX] startup backfill failed: {}", error),
                }
            });
        }
        // Build the initial graph against the real head. Building it at block 0
        // made cached pools with old nonzero block numbers pass the saturating-age
        // check and enter the route search as if they were fresh.
        let mut graph = state.pool_graph.write();
        graph.rebuild_from_fresh_pools(&state.pools, initial_block);
        info!(
            "Rebuilt token graph at block {}: tokens={} pools={}",
            initial_block,
            graph.token_count(),
            graph.pool_count()
        );
    }

    let gas_oracle = {
        let mut oracle = pricing::gas::GasOracle::new(config.executor.priority_fee)
            .with_provider(provider.clone());
        if let Ok(url) = std::env::var("MAINNET_RPC_URL") {
            if let Ok(u) = url.parse() {
                let gas_rpc_client = alloy::rpc::client::RpcClient::builder()
                    .layer(rust_ethereum_mev_bot::rpc_audit::layer(
                        rust_ethereum_mev_bot::rpc_audit::RpcTransport::Http,
                    ))
                    .http(u);
                let gas_provider = Arc::new(
                    alloy::providers::ProviderBuilder::new()
                        .disable_recommended_fillers()
                        .connect_client(gas_rpc_client),
                );
                oracle = oracle.with_fallback_provider(gas_provider);
            }
        }
        Arc::new(oracle)
    };
    let _ = gas_oracle.seed_prices().await;

    let usd_oracle = Arc::new(pricing::oracle::UsdOracle::new().with_provider(provider.clone()));
    if let Err(error) = usd_oracle.seed_from_onchain(state.latest_block.load(Ordering::Relaxed)).await {
        warn!("[USD-ORACLE] startup seed failed: {}", error);
    }
    {
        let oracle = usd_oracle.clone();
        let state_for_oracle = state.clone();
        tokio::spawn(async move {
            let mut refresh = tokio::time::interval(Duration::from_secs(60));
            refresh.tick().await;
            loop {
                refresh.tick().await;
                if let Err(error) = oracle.seed_from_onchain(
                    state_for_oracle.latest_block.load(Ordering::Relaxed),
                ).await {
                    warn!("[USD-ORACLE] periodic refresh failed: {}", error);
                }
            }
        });
    }

    // Per-block V3/V4 reserve refresher (slot0 + liquidity via multicall).
    // Never let a stale LOW_RATE_RPC_MODE=false override the provider URL:
    // shared PublicNode endpoints always use the conservative profile. Private
    // endpoints can opt into that profile with LOW_RATE_RPC_MODE=true.
    let low_rate_rpc = config.node.http_url.to_ascii_lowercase().contains("publicnode")
        || env_bool("LOW_RATE_RPC_MODE", false);
    let v3_refresher = Arc::new(state::v3_reserve_refresher::V3ReserveRefresher::new_with_multi_hop_focus(
        state.clone(),
        provider.clone(),
        low_rate_rpc,
        multi_hop_focus,
    ));
    if low_rate_rpc {
        info!("[RPC-PROFILE] low-rate shared RPC: pool_cap={} per venue per refresh; cadence={} blocks", v3_refresher.max_pools_per_refresh(), v3_refresher.refresh_interval_blocks());
    } else if multi_hop_focus {
        info!("[RPC-PROFILE] multihop_focus anti_entropy_pool_cap={} per venue per head; cadence={} block(s); setting=MULTIHOP_FOCUS_DEXREFRESH_MAX_POOLS_PER_KIND", v3_refresher.max_pools_per_refresh(), v3_refresher.refresh_interval_blocks());
    }

    // Windowed V3/V4 factory-event scans need receipts for the configured lookback.
    // Local snap nodes can serve a recent receipt window without being full archive
    // nodes; keep the configured range inside that window. Full genesis history still
    // requires an archive RPC. Shared public endpoints should leave these scans off.
    let enable_archive_discovery = env_bool("ENABLE_ARCHIVE_DISCOVERY", false);

    // Startup V4 discovery: the cache holds 0 V4 pools, so seed them from the
    // PoolManager Initialize events, then rebuild the graph so V4 enters pathfinding.
    if enable_archive_discovery && !multi_hop_focus {
        let http_url = config.node.http_url.clone();
        let state_v4 = state.clone();
        tokio::spawn(async move {
            let mut disc = state::discovery::PoolDiscovery::new(http_url, (*state_v4).clone());
            match disc.discover_v4_only().await {
                Ok(n) => {
                    info!("[V4-DISCOVERY] Seeded {} Uniswap V4 pools at startup", n);
                    let block = state_v4.latest_block.load(Ordering::Relaxed);
                    state_v4.pool_graph.write().rebuild_from_fresh_pools(&state_v4.pools, block);
                }
                Err(e) => warn!("[V4-DISCOVERY] failed: {}", e),
            }
        });
    } else if multi_hop_focus {
        info!("[V4-DISCOVERY] startup scan skipped by multihop_focus; active executor route set excludes V4");
    }

    // FULL V3 coverage: discover every liquid V3 pool via PoolCreated events (the cache
    // had only ~337 hub-pair V3 pools; V3 is in ~72% of top arbs). Seeds + marks priority,
    // then rebuilds the graph so the long-tail V3 universe enters pathfinding/backrun.
    if enable_archive_discovery {
        let http_url = config.node.http_url.clone();
        let state_v3 = state.clone();
        tokio::spawn(async move {
            let disc = state::discovery::PoolDiscovery::new(http_url, (*state_v3).clone());
            match disc.discover_v3_all().await {
                Ok(n) if n > 0 => {
                    let block = state_v3.latest_block.load(Ordering::Relaxed);
                    state_v3.pool_graph.write().rebuild_from_fresh_pools(&state_v3.pools, block);
                    info!("[V3-DISCOVERY] graph rebuilt with {} new V3 pools", n);
                }
                Ok(_) => {}
                Err(e) => warn!("[V3-DISCOVERY] failed: {}", e),
            }
        });
    }
    if !enable_archive_discovery {
        info!("[DISCOVERY] V3/V4 creation-event scans disabled; enable ENABLE_ARCHIVE_DISCOVERY only when receipts are available for the configured lookback");
    }

    // Optional historical catch-up. The persistent registry and per-block
    // competitor monitor cover future discoveries; replaying old competitor
    // receipts on every restart can generate one RPC read per matching tx.
    if env_bool("ENABLE_COMPETITOR_HARVEST", false) {
        let http_url = config.node.http_url.clone();
        let state_h = state.clone();
        let mut competitors: Vec<Address> = vec![
            address!("1f2F10D1C40777AE1Da742455c65828FF36Df387"),
        ];
        if let Ok(extra) = std::env::var("COMPETITOR_BOTS") {
            for s in extra.split(',') {
                if let Ok(a) = s.trim().parse::<Address>() { competitors.push(a); }
            }
        }
        let lookback = env_usize("COMPETITOR_HARVEST_LOOKBACK", 300, 50, 5000) as u64;
        tokio::spawn(async move {
            let disc = state::discovery::PoolDiscovery::new(http_url, (*state_h).clone());
            match disc.harvest_competitor_pools(&competitors, lookback).await {
                Ok(n) if n > 0 => {
                    let block = state_h.latest_block.load(Ordering::Relaxed);
                    state_h.pool_graph.write().rebuild_from_fresh_pools(&state_h.pools, block);
                    info!("[HARVEST] coverage expanded by {} pools; graph rebuilt", n);
                }
                Ok(_) => info!("[HARVEST] no new competitor pools found"),
                Err(e) => warn!("[HARVEST] failed: {}", e),
            }
        });
    } else {
        info!("[HARVEST] startup history scan disabled by ENABLE_COMPETITOR_HARVEST=false (default)");
    }

    // Curve V2 (CryptoSwap) coverage: seed major TriCrypto pools with full gamma
    // params so the verified CryptoSwap math can price them. The biggest arbs run
    // through Curve, which we previously could not price (filtered as phantom).
    let enable_curve_factory_discovery = env_bool("ENABLE_CURVE_FACTORY_DISCOVERY", false);
    {
        let http_url = config.node.http_url.clone();
        let state_cv2 = state.clone();
        tokio::spawn(async move {
            let disc = state::discovery::PoolDiscovery::new(http_url, (*state_cv2).clone());
            let core = disc.discover_curve_v2_pools().await.unwrap_or(0);
            // The long-tail factory scan makes many direct calls per candidate and
            // is optional; the eight known deep pools above remain available by default.
            let swept = if enable_curve_factory_discovery {
                disc.discover_curve_factories().await.unwrap_or(0)
            } else {
                info!("[CURVE-FACTORY] long-tail scan disabled by ENABLE_CURVE_FACTORY_DISCOVERY=false (default)");
                0
            };
            if core + swept > 0 {
                let block = state_cv2.latest_block.load(Ordering::Relaxed);
                state_cv2.pool_graph.write().rebuild_from_fresh_pools(&state_cv2.pools, block);
                info!("[CURVE-V2] {} core + {} factory CryptoSwap pools seeded; graph rebuilt", core, swept);
            }
        });
    }

    let signers: Vec<LocalSigner> = std::env::var("EXECUTOR_KEYS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(LocalSigner::new)
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec![LocalSigner::new(&config.executor.private_key).expect("Invalid PK")]);

    let bundle_signer: alloy::signers::local::PrivateKeySigner = config.executor.bundle_signer_key.parse()?;
    let broadcaster = MultiRelayBroadcaster::new(bundle_signer)?;
    let bidding_manager = Arc::new(rust_ethereum_mev_bot::executor::bidding::AdaptiveBiddingManager::new(contract_address));
    let mev_learner = Arc::new(MevLearner::new(2_000));
    let learner_persistence_ready = match load_mev_learner(&mev_learner) {
        Ok(()) => true,
        Err(error) => {
            warn!("[MEV-LEARNER] snapshot could not be loaded; persistence disabled to preserve it: {}", error);
            false
        }
    };
    if learner_persistence_ready {
        start_mev_learner_persistence(mev_learner.clone());
    }
    let bundle_tracker = Arc::new(BundleTracker::new().with_learner(mev_learner.clone()));
    for recovered in recovered_dispatches {
        let tx_hash = match recovered.tx_hash.parse::<TxHash>() {
            Ok(tx_hash) => tx_hash,
            Err(error) => {
                warn!(
                    "[OPPORTUNITY-JOURNAL] skipped invalid recovered tx hash={} error={}",
                    recovered.tx_hash, error
                );
                continue;
            }
        };
        if bundle_tracker
            .restore_broadcasted(
                tx_hash,
                recovered.target_block,
                recovered.opportunity_id.clone(),
            )
            .await
        {
            info!(
                "[OPPORTUNITY-JOURNAL] restored receipt tracking opportunity_id={:?} tx={:#x} target={}",
                recovered.opportunity_id, tx_hash, recovered.target_block
            );
        }
    }

    let executor_service = Arc::new(ExecutorService::new(
        provider.clone(),
        signers,
        broadcaster,
        config.clone(),
        Arc::new(BundleRetryQueue::new()),
        bundle_tracker,
        state.clone(),
        pending_pool.clone(),
        usd_oracle.clone(),
        bidding_manager.clone(),
        fork_state_cache.clone(),
    ));

    let tax_checker = Arc::new(TaxChecker::new_with_shared_cache(
        provider.clone(),
        state.latest_block.load(Ordering::Relaxed),
        fork_state_cache.clone(),
    ));
    let revm_sim = Arc::new(RevmSimulator::new_with_shared_cache(
        provider.clone(),
        state.latest_block.load(Ordering::Relaxed),
        fork_state_cache.clone(),
    ));
    let executor_address = executor_service.pick_signer().address();

    let mut strategy_manager = StrategyManager::new();
    if config.strategies.enable_cyclic {
        strategy_manager.register(Box::new(strategies::CyclicArbitrage::new(config.strategies.min_profit_usd, state.clone(), usd_oracle.clone(), contract_address).with_balancer_fee_cache(balancer_flash_fee_cache.clone())));
        strategy_manager.register(Box::new(strategies::CyclicUltra::new(state.clone(), usd_oracle.clone(), contract_address).with_gas_oracle(gas_oracle.clone()).with_balancer_fee_cache(balancer_flash_fee_cache.clone())));
    }
    if config.strategies.enable_atomic_arb {
        strategy_manager.register(Box::new(strategies::AtomicArbStrategy::new(config.strategies.min_profit_usd, state.clone(), gas_oracle.clone(), usd_oracle.clone(), contract_address).with_balancer_fee_cache(balancer_flash_fee_cache.clone())));
    }
    let flash_arb_shared = if config.strategies.enable_flash_loan_arb {
        let fa = Arc::new(strategies::FlashLoanArbStrategy::new(config.strategies.min_profit_usd, state.clone(), gas_oracle.clone(), usd_oracle.clone(), provider.clone(), contract_address, executor_address, revm_sim.clone(), tax_checker.clone())
            .with_balancer_fee_cache(balancer_flash_fee_cache.clone())
            .with_lending_flash_premium_cache(lending_flash_premium_cache.clone()));
        strategy_manager.register(Box::new(strategies::flash_loan_arb::FlashArbHandle(fa.clone())));
        Some(fa)
    } else { None };
    // Keep a handle for MEV-Share hint-driven backruns (the GhostBackrun registration
    // below consumes flash_arb_shared).
    let flash_arb_for_hints = flash_arb_shared.clone();

    // MEV-Share backruns use a victim-hash anchored bundle and require relay-side
    // simulation. Actual submission remains behind ENABLE_REAL_SUBMISSION_IF_READY.
    let enable_mevshare_bundle: bool = !multi_hop_focus && std::env::var("ENABLE_MEVSHARE_BUNDLE")
        .ok()
        .map(|v| v == "true" || v == "1")
        .unwrap_or(true);

    if config.strategies.enable_peg_arb {
        strategy_manager.register(Box::new(strategies::PegArbStrategy::new(
            config.strategies.min_profit_usd,
            state.clone(),
            config.node.http_url.clone(),
            contract_address,
            gas_oracle.clone(),
            usd_oracle.clone(),
        )));
    }
    if config.strategies.enable_sandwich {
        warn!("[STRATEGY] ENABLE_SANDWICH is set, but Sandwich is disabled by policy and will not be registered");
    }
    if config.strategies.enable_backrun {
        // These legacy strategy outputs are dispatched as standalone strategy
        // transactions; they do not carry the victim transaction atomically.
        // The dedicated PendingTx path below emits CandidateMode::VictimBackrun
        // with the signed victim first, so keep speculative legacy routes off by
        // default until they use that same ordered-bundle mode.
        if env_bool("ENABLE_LEGACY_UNBUNDLED_BACKRUN", false) {
            strategy_manager.register(Box::new(strategies::BackrunEngine::new(state.clone(), gas_oracle.clone(), usd_oracle.clone(), provider.clone(), contract_address, config.strategies.min_profit_usd, revm_sim.clone(), executor_address)));
            if let Some(fa) = flash_arb_shared {
                strategy_manager.register(Box::new(strategies::GhostBackrunStrategy::new(state.clone(), revm_sim.clone(), fa, usd_oracle.clone(), config.strategies.min_profit_usd)));
            }
        } else {
            info!("[BACKRUN] legacy unbundled strategies disabled; ordered victim-bundle path remains enabled");
        }
    }
    if config.strategies.enable_jit {
        strategy_manager.register(Box::new(strategies::RealJitLiquidityStrategy::new(config.strategies.min_profit_usd, state.clone(), gas_oracle.clone(), usd_oracle.clone(), contract_address)));
    }
    if config.strategies.enable_multi_hop {
        strategy_manager.register(Box::new(
            strategies::MultiHopStrategy::new(
                state.clone(),
                usd_oracle.clone(),
                config.strategies.min_profit_usd,
            )
            .with_gas_oracle(gas_oracle.clone())
            .with_contract_address(contract_address)
            .with_v3_refresher(v3_refresher.clone())
            .with_balancer_fee_cache(balancer_flash_fee_cache.clone()),
        ));
    }

    // Pool-shock consensus uses a distinct discovery trigger: only inspect a pair
    // after a fresh pool diverges from the multi-venue peer median. Disable with
    // ENABLE_POOL_SHOCK=false.
    if enable_pool_shock {
        strategy_manager.register(Box::new(strategies::PoolShockStrategy::new(
            config.strategies.min_profit_usd,
            state.clone(),
            gas_oracle.clone(),
            usd_oracle.clone(),
            contract_address,
        ).with_balancer_fee_cache(balancer_flash_fee_cache.clone())));
    }

    // Global Negative-Cycle Engine — Bellman-Ford/SPFA arbitrage over the whole multi-venue
    // graph (unconstrained hops). The "brain over speed" strategy: finds the long, obscure
    // cross-venue cycles that latency-optimised shallow searchers never reach. On by default
    // (ENABLE_NEGATIVE_CYCLE=false to disable).
    if enable_negative_cycle {
        let neg_engine = Arc::new(strategies::NegativeCycleEngine::new(
            state.clone(), usd_oracle.clone(), gas_oracle.clone(), contract_address, config.strategies.min_profit_usd,
        ).with_balancer_fee_cache(balancer_flash_fee_cache.clone()));
        { let e = neg_engine.clone(); tokio::spawn(async move { e.run_scanner().await; }); }
        strategy_manager.register(Box::new(strategies::NegCycleHandle(neg_engine)));
        info!("[NEG-CYCLE] Global Negative-Cycle Engine registered (background scanner, unconstrained-hop)");
    }

    // This scanner can issue thousands of view calls per sweep. Respect the
    // documented opt-in; ENABLE_LIQUIDATIONS=false must keep it off completely.
    if !multi_hop_focus && env_bool("ENABLE_LIQUIDATIONS", false) {
        let liq_hunter = Arc::new(strategies::InstitutionalLiquidationHunter::new(
            config.strategies.min_profit_usd, state.clone(), gas_oracle.clone(), usd_oracle.clone(), contract_address, provider.clone(),
        ));
        let monitor = liq_hunter.clone();
        tokio::spawn(async move { monitor.run_monitor().await; });
        strategy_manager.register(Box::new(strategies::LiqHandle(liq_hunter)));
        info!("[LIQ-MONITOR] enabled by ENABLE_LIQUIDATIONS=true");
    } else if multi_hop_focus {
        info!("[LIQ-MONITOR] disabled by multihop_focus strategy profile");
    } else {
        info!("[LIQ-MONITOR] disabled by ENABLE_LIQUIDATIONS=false (default)");
    }
    
    let registered_strategy_names = strategy_manager.registered_names();
    if ui_tx
        .try_send(UiEvent::UpdateStrategies(registered_strategy_names.clone()))
        .is_err()
    {
        warn!("[TUI] could not publish active strategy registration snapshot");
    }
    info!("[STRATEGY] active registrations={:?}", registered_strategy_names);
    let strategy_manager = Arc::new(strategy_manager);
    let recon_engine = Arc::new(rust_ethereum_mev_bot::collector::mev_share_elite::HintReconEngine::new(state.clone()));

    let (candidate_tx, candidate_rx) = mpsc::channel(512);
    // High-rate inline pool refreshes must finish before strategy results can
    // enter execution. Low-rate mode leaves this gate open because its refresh
    // intentionally runs in the background and follows a separate policy.
    let state_refresh_ready = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let arbiter_max_fee = (config.executor.max_gas_price as u128)
        .saturating_mul(1_000_000_000);
    let arbiter_batch_window = Duration::from_millis(env_usize(
        "CANDIDATE_ARBITER_BATCH_MS",
        5,
        1,
        50,
    ) as u64);
    tokio::spawn(run_candidate_arbiter(
        candidate_rx,
        journal.as_ref().clone(),
        executor_service.clone(),
        gas_oracle.clone(),
        usd_oracle.clone(),
        mev_learner.clone(),
        state.clone(),
        arbiter_max_fee,
        arbiter_batch_window,
        config.dry_run,
        state_refresh_ready.clone(),
    ));
    info!(
        "[CANDIDATE-ARBITER] global dispatch queue started capacity=512 batch_window={}ms",
        arbiter_batch_window.as_millis()
    );

    // Strategy scoring never runs on the collector task. Keep only the newest
    // global block scan; split the bounded per-event capacity between pool updates
    // and pending transactions so either class cannot consume the whole queue.
    let strategy_eval_workers = env_usize("STRATEGY_EVAL_WORKERS", 2, 1, 8);
    let strategy_eval_capacity = env_usize("STRATEGY_EVAL_QUEUE_CAPACITY", 128, 8, 4096);
    let strategy_eval_max_age = Duration::from_millis(env_usize(
        "STRATEGY_EVAL_MAX_AGE_MS",
        1200,
        100,
        30_000,
    ) as u64);
    let max_opportunities_per_event = env_usize("MAX_OPPORTUNITIES_PER_EVENT", 2, 1, 8);
    let pool_eval_capacity = (strategy_eval_capacity / 2).max(1);
    let pending_eval_capacity = strategy_eval_capacity.saturating_sub(pool_eval_capacity).max(1);
    let (latest_block_eval_tx, latest_block_eval_rx) =
        tokio::sync::watch::channel::<Option<StrategyEvalJob>>(None);
    let (pool_eval_tx, pool_eval_rx) = mpsc::channel(pool_eval_capacity);
    let (pending_eval_tx, pending_eval_rx) = mpsc::channel(pending_eval_capacity);
    tokio::spawn(run_strategy_eval_workers(
        latest_block_eval_rx,
        pool_eval_rx,
        pending_eval_rx,
        journal.as_ref().clone(),
        ui_tx.clone(),
        strategy_manager.clone(),
        candidate_tx.clone(),
        gas_oracle.clone(),
        state.clone(),
        arbiter_max_fee,
        max_opportunities_per_event,
        strategy_eval_max_age,
        strategy_eval_workers,
        state_refresh_ready.clone(),
    ));
    info!(
        "[STRATEGY-EVAL] async workers started workers={} pool_queue_capacity={} pending_queue_capacity={} block_scans=latest_only max_age_ms={}",
        strategy_eval_workers,
        pool_eval_capacity,
        pending_eval_capacity,
        strategy_eval_max_age.as_millis()
    );
    
    let (tx, mut rx, mut pending_rx) = rust_ethereum_mev_bot::collector::event_channel(8192, 4096);
    let event_queue_telemetry = tx.telemetry_handle();
    let event_queue_reporter = event_queue_telemetry.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        loop {
            interval.tick().await;
            event_queue_reporter.log_window();
        }
    });
    let mevshare_hint_capture = if multi_hop_focus {
        None
    } else {
        rust_ethereum_mev_bot::collector::mev_share_capture::MevShareHintCapture::from_env()
    };
    
    // MEV-Share hint intake is independently switchable from bundle submission.
    // This lets low-rate RPC smoke tests exercise L1 pool updates without opening
    // an unrelated high-volume hint stream.
    if !multi_hop_focus && env_bool("ENABLE_MEVSHARE_LISTENER", true) {
        let mev_share_elite = rust_ethereum_mev_bot::collector::mev_share_elite::MevShareEliteListener::new(tx.clone());
        tokio::spawn(async move { let _ = mev_share_elite.start().await; });
    } else {
        info!("[MEV-SHARE] listener disabled by strategy profile or ENABLE_MEVSHARE_LISTENER=false");
    }

    // Phase 9 cleanup: Remove hardcoded public RPCs to eliminate noise.
    // We only use the local node and optional private endpoints from config.
    let mut fanout_endpoints = Vec::new();
    if let Some(ws) = config.node.ws_url.clone() {
        fanout_endpoints.push(ws);
    }
    
    // Add extra private nodes only if configured in ENV
    if let Ok(extra_nodes) = std::env::var("EXTRA_RPC_NODES") {
        for url in extra_nodes.split(',') {
            if !url.trim().is_empty() {
                fanout_endpoints.push(url.trim().to_string());
            }
        }
    }

    let enable_mempool_fanout = !multi_hop_focus && env_bool("ENABLE_MEMPOOL_FANOUT", false);
    if !enable_mempool_fanout {
        info!("[FANOUT] disabled by strategy profile or ENABLE_MEMPOOL_FANOUT=false; primary Collector remains active");
    } else if fanout_endpoints.is_empty() {
        warn!("[RPC-SAFETY] No WebSocket endpoints configured. Fanout service will not start.");
    } else {
        let fanout_service = rust_ethereum_mev_bot::collector::mempool_fanout::MempoolFanoutService::new(fanout_endpoints, tx.clone());
        tokio::spawn(async move { let _ = fanout_service.start().await; });
    }

    let collector = Collector::new(config.node.ws_url.clone(), config.node.http_url.clone(), tx);
    tokio::spawn(async move { let _ = collector.start().await; });

    let inclusion_monitor = InclusionMonitor::new();
    let failure_analyzer = Arc::new(FailureAnalyzer::new());

    info!("Bot event loop started. Waiting for opportunities...");

    // Compare finalized multi-pool swap receipts against our live pool set. This measures
    // pool coverage only; it does not classify profitability or label missed arbitrage.
    let enable_competitor_monitor = std::env::var("ENABLE_COMPETITOR_MONITOR").ok().map(|v| v == "true" || v == "1").unwrap_or(true);
    let competitor_monitor = enable_competitor_monitor.then(|| Arc::new(
        rust_ethereum_mev_bot::competitor_monitor::CompetitorMonitor::new(
            state.clone(), provider.clone(),
        ),
    ));
    // EXACT V3 pricing: load nearby ticks for the hottest pools each block so the
    // fork-verified tick-crossing math (v3_exact) replaces the single-tick approximation.
    let enable_v3_exact = std::env::var("ENABLE_V3_EXACT").ok().map(|v| v == "true" || v == "1").unwrap_or(true);
    let configured_v3_tick_pools = env_usize(
        "V3_EXACT_TICK_POOLS",
        if low_rate_rpc { 8 } else { 80 },
        1,
        2000,
    );
    // Each selected pool expands to three tickBitmap reads and up to eight
    // initialized-tick reads on the shared endpoint. Keep a hard public-RPC
    // ceiling even if a machine-level .env was tuned for a private node.
    let v3_tick_pools = if low_rate_rpc {
        configured_v3_tick_pools.min(8)
    } else {
        configured_v3_tick_pools
    };
    // Failed-route demand can bypass the rotating reserve cohort, but keep its
    // extra reserve reads bounded independently from a larger exact-tick cap.
    let v3_demand_reserve_pools = v3_tick_pools.min(32);
    let v3_tick_cursor = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let v3_tick_demand_cursor = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let pre_scan_pool_cursor = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let pre_scan_priority_pool_cap =
        env_usize("PRE_SCAN_MAX_PRIORITY_POOLS", 512, 1, 20_000);
    let high_rate_refresh_deadline = Duration::from_millis(
        env_usize("HIGH_RATE_REFRESH_DEADLINE_MS", 7_000, 500, 10_000) as u64,
    );
    info!(
        "[PRE-SCAN-REFRESH] priority pool cap={} (env PRE_SCAN_MAX_PRIORITY_POOLS)",
        pre_scan_priority_pool_cap
    );
    info!(
        "[HEAD-STATE-REFRESH] inline_deadline_ms={} env=HIGH_RATE_REFRESH_DEADLINE_MS",
        high_rate_refresh_deadline.as_millis()
    );

    // Per-event eval throttle: running the full multi-hop search on EVERY mempool tx
    // saturates the event loop (~100-300 tx/block) and forces the bot to work on stale
    // state. We always evaluate NewBlock (global scan) + MevShareHint (high value), but
    // cap heavy per-tx/per-pool-update evaluations per block to stay realtime.
    let max_evals_per_block = env_usize("MAX_STRATEGY_EVALS_PER_BLOCK", 16, 1, 1_000_000);
    // Keep pending strategy scans from consuming the full shared admission
    // budget. The direct pending-backrun path has its own per-block budget.
    let max_pending_evals_per_block = (max_evals_per_block / 4
        + usize::from(max_evals_per_block % 4 != 0))
    .min(max_evals_per_block.saturating_sub(1));
    info!(
        "[STRATEGY-EVAL] per_block_admission total_cap={} pending_cap={} pool_can_use_remaining=true",
        max_evals_per_block,
        max_pending_evals_per_block
    );
    let mut evals_this_block = 0usize;
    let mut pool_evals_this_block = 0usize;
    let mut pending_evals_this_block = 0usize;
    let mut skipped_this_block = 0usize;
    let mut skipped_pool_evals_this_block = 0usize;
    let mut skipped_pending_evals_this_block = 0usize;
    let mut pool_eval_dedup_block = 0u64;
    let mut pool_eval_dedup = HashSet::<B256>::new();
    let mut duplicate_pool_evals_this_block = 0usize;
    // Primary WS and fanout sources can announce the same hash. Keep one
    // backrun/evaluation per transaction per block instead of spending the
    // bounded REVM worker slots on duplicate copies.
    let mut pending_hashes_this_block = HashSet::<TxHash>::with_capacity(8192);
    let mut duplicate_pending_txs_this_block = 0usize;

    // Decoder-free mempool backrun budget: ~90% of DEX swaps go through ROUTERS
    // (tx.to = router, not a pool), so extract_touched_pools misses them. For each
    // router/pool-targeted pending tx we REVM-predict the pools it moves and fire a
    // flash arb on the post-swap state — the core of how grinder bots earn. Separate
    // budget from the heavy multi-hop throttle (this path is a cheap per-tx REVM sim).
    // Widened candidate filter (looks_like_swap) now surfaces the whole swap-bearing
    // mempool, not just known routers — so lift the per-block scan budget to actually
    // use the headroom (we were burning 2-4 of 50). Each scan is a cheap per-tx REVM
    // sim, arriving at mempool rate (~30/s), so this stays amortized. Env-tunable if a
    // slower node needs it dialed back.
    let max_backruns_per_block = env_usize("MAX_BACKRUNS_PER_BLOCK", 150, 1, 1_000_000);
    let mut backruns_this_block = 0usize;
    // Router-backrun funnel telemetry (per block): how many swaps we REVM-scanned, how many
    // yielded pool deltas, and how many of those moved pools we actually track. Pinpoints
    // where the backrun pipeline dies (not-a-swap vs V4-invisible vs coverage gap).
    let mut bk_scanned = 0usize;
    let bk_changes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let bk_in_graph = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let bk_hydration_queued = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let backrun_scan_semaphore = Arc::new(tokio::sync::Semaphore::new(24));
    let bundle_receipt_poll_semaphore = Arc::new(tokio::sync::Semaphore::new(1));
    // Broad mempool scan (looks_like_swap over unknown routers/aggregators) is OFF by
    // default: a live test yielded 0 backruns from it while it burned REVM on non-swap
    // noise. The proven channel is known-router / known-pool swaps (always scanned). Flip
    // ENABLE_BROAD_BACKRUN_SCAN=true to re-enable the wide net once coverage makes it pay.
    let enable_broad_scan = std::env::var("ENABLE_BROAD_BACKRUN_SCAN")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);
    let known_routers: std::collections::HashSet<Address> = [
        address!("3fC91A3afd70395Cd496C647d5a6CC9D4B2b7FAD"), // Universal Router
        address!("66a9893cC07D91D95644AEDD05D03f95e1dBA8Af"), // Universal Router (V4)
        address!("E592427A0AEce92De3Edee1F18E0157C05861564"), // Uniswap V3 SwapRouter
        address!("68b3465833fb72A70ecDF485E0e4C7bD8665Fc45"), // Uniswap V3 SwapRouter02
        address!("7a250d5630B4cF539739dF2C5dAcb4c659F2488D"), // Uniswap V2 Router
        address!("1111111254EEB25477B68fb85Ed929f73A960582"), // 1inch v5
        address!("111111125421cA6dc452d289314280a0f8842A65"), // 1inch v6
        address!("Def1C0ded9bec7F1a1670819833240f027b25EfF"), // 0x Exchange Proxy
        address!("881D40237659C251811CEC9c364ef91dC08D300C"), // Metamask Swap Router
    ].into_iter().collect();

    const CANONICAL_HEADER_HISTORY: usize = 256;
    const REORG_ANCESTRY_MAX_DEPTH: u64 = CANONICAL_HEADER_HISTORY as u64;
    let mut last_observed_head: Option<(u64, B256)> = None;
    let mut observed_header_hashes: BTreeMap<u64, B256> = BTreeMap::new();
    loop {
        let maybe_event = tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            maybe_event = rx.recv() => maybe_event,
            maybe_event = pending_rx.recv() => maybe_event,
        };
        let Some(queued_event) = maybe_event else { break; };
        let main_loop_dequeued_at = Instant::now();
        let (event, collector_observed_at) = queued_event.into_parts();
        event_queue_telemetry.record_dequeued(&event, collector_observed_at.elapsed());
        let _event_handler_guard = event_queue_telemetry.start_handler(&event);

        let mut force_pool_refresh = false;
        // WS and the HTTP watchdog may publish the same head concurrently. Keep
        // the canonical observed height monotonic, but still admit same-height
        // replacement headers so a reorg cannot be hidden by height-only dedup.
        if let CollectorEvent::NewBlock(header) = &event {
            if let Some((previous_number, previous_hash)) = last_observed_head {
                if header.number < previous_number {
                    debug!(
                        "[BLOCK-INGEST] ignored out-of-order head={} latest_observed={}",
                        header.number, previous_number
                    );
                    continue;
                }
                let same_head = header.number == previous_number && header.hash == previous_hash;
                if same_head {
                    debug!("[BLOCK-INGEST] skipped duplicate head={}", header.number);
                    continue;
                }
                let height_gap = header.number > previous_number.saturating_add(1);
                let parent_mismatch = header.number == previous_number.saturating_add(1)
                    && header.parent_hash != previous_hash;
                let same_height_replacement = header.number == previous_number
                    && header.hash != previous_hash;
                if height_gap || parent_mismatch || same_height_replacement {
                    force_pool_refresh = true;

                    // Reconcile the new branch against a bounded ring of hashes
                    // observed by this process. Walk by parent hash so a normal
                    // missed-head gap can be distinguished from a real reorg.
                    // This path runs only on discontinuities; ordinary block
                    // progression does not add RPC calls.
                    let oldest_known = observed_header_hashes.keys().next().copied();
                    let ancestry_deadline = tokio::time::Instant::now()
                        + Duration::from_secs(3);
                    let mut ancestor_number = header.number.saturating_sub(1);
                    let mut ancestor_hash = header.parent_hash;
                    let mut common_ancestor = None;
                    let mut recovered_headers = Vec::new();
                    let mut ancestry_error: Option<String> = None;

                    for _ in 0..REORG_ANCESTRY_MAX_DEPTH {
                        if observed_header_hashes.get(&ancestor_number) == Some(&ancestor_hash) {
                            common_ancestor = Some((ancestor_number, ancestor_hash));
                            break;
                        }
                        if oldest_known
                            .map(|oldest| ancestor_number <= oldest)
                            .unwrap_or(true)
                        {
                            break;
                        }
                        let now = tokio::time::Instant::now();
                        if now >= ancestry_deadline {
                            ancestry_error = Some("ancestry lookup exceeded 3s deadline".to_string());
                            break;
                        }
                        match tokio::time::timeout_at(
                            ancestry_deadline,
                            provider.get_block_by_hash(ancestor_hash),
                        )
                        .await
                        {
                            Ok(Ok(Some(block))) => {
                                if block.header.number != ancestor_number
                                    || block.header.hash != ancestor_hash
                                {
                                    ancestry_error = Some(format!(
                                        "provider returned unexpected ancestor number={} hash={:#x} expected_number={} expected_hash={:#x}",
                                        block.header.number,
                                        block.header.hash,
                                        ancestor_number,
                                        ancestor_hash
                                    ));
                                    break;
                                }
                                recovered_headers.push((block.header.number, block.header.hash));
                                ancestor_number = block.header.number.saturating_sub(1);
                                ancestor_hash = block.header.parent_hash;
                            }
                            Ok(Ok(None)) => {
                                ancestry_error = Some(format!(
                                    "provider has no header for ancestor hash {:#x}",
                                    ancestor_hash
                                ));
                                break;
                            }
                            Ok(Err(error)) => {
                                ancestry_error = Some(format!("ancestor lookup failed: {error}"));
                                break;
                            }
                            Err(_) => {
                                ancestry_error = Some("ancestry lookup exceeded 3s deadline".to_string());
                                break;
                            }
                        }
                    }

                    let (fork_block, reconciliation) = match common_ancestor {
                        Some((ancestor_number, ancestor_hash))
                            if ancestor_number == previous_number
                                && ancestor_hash == previous_hash
                                && header.number > previous_number =>
                        {
                            // The old head is still an ancestor. We missed
                            // notifications, but the known canonical prefix did
                            // not change; the collector's log recovery and the
                            // pinned refresh repair any missed deltas.
                            for (number, hash) in recovered_headers.into_iter().rev() {
                                observed_header_hashes.insert(number, hash);
                            }
                            info!(
                                "[CHAIN-HEAD-GAP] head={} previous_head={} missed_blocks={} ancestry_depth={} preserving_canonical_state=true forcing_pinned_refresh=true",
                                header.number,
                                previous_number,
                                header.number.saturating_sub(previous_number).saturating_sub(1),
                                header.number.saturating_sub(ancestor_number)
                            );
                            (None, "continuous_gap")
                        }
                        Some((ancestor_number, ancestor_hash)) => {
                            let fork_block = ancestor_number.saturating_add(1);
                            observed_header_hashes.retain(|number, _| *number <= ancestor_number);
                            for (number, hash) in recovered_headers.into_iter().rev() {
                                if number > ancestor_number {
                                    observed_header_hashes.insert(number, hash);
                                }
                            }
                            info!(
                                "[CHAIN-REORG-ANCESTOR] head={} previous_head={} common_ancestor={} hash={:#x} fork_block={} depth={} bounded_history={}",
                                header.number,
                                previous_number,
                                ancestor_number,
                                ancestor_hash,
                                fork_block,
                                previous_number.saturating_sub(ancestor_number),
                                CANONICAL_HEADER_HISTORY
                            );
                            (Some(fork_block), "reorg")
                        }
                        None => {
                            // If ancestry is unavailable or the common ancestor
                            // predates retained history, no cached pool is safe
                            // to treat as canonical. Clear all nonzero snapshots.
                            let oldest = oldest_known.unwrap_or(0);
                            warn!(
                                "[CHAIN-REORG-UNCERTAIN] head={} previous_head={} oldest_retained={} max_depth={} error={}; invalidating_all_pool_state=true",
                                header.number,
                                previous_number,
                                oldest,
                                REORG_ANCESTRY_MAX_DEPTH,
                                ancestry_error.as_deref().unwrap_or("no common ancestor within retained history")
                            );
                            observed_header_hashes.clear();
                            (Some(0), "unresolved")
                        }
                    };

                    if let Some(fork_block) = fork_block {
                        let invalidated = state.invalidate_pool_states_from_block(fork_block);
                        fork_state_cache.invalidate_from(fork_block);
                        hydration_queue.invalidate_v4_negative_cache();
                        let index = v4_init_index.clone();
                        let index_provider = provider.clone();
                        let index_head = header.number;
                        tokio::spawn(async move {
                            if let Err(error) = index.rewind_from(fork_block).await {
                                warn!("[V4-INIT-INDEX] reorg rewind failed from={} error={}", fork_block, error);
                                return;
                            }
                            match index.backfill(index_provider, index_head).await {
                                Ok(report) => info!(
                                    "[V4-INIT-INDEX] reorg replay range={}..={} logs={} headers={}",
                                    report.from_block,
                                    report.through_block,
                                    report.log_requests,
                                    report.header_requests
                                ),
                                Err(error) => warn!("[V4-INIT-INDEX] reorg replay failed: {}", error),
                            }
                        });
                        warn!(
                            "[CHAIN-REORG-GAP] head={} previous_head={} parent_mismatch={} height_gap={} status={} invalidated_pools={} scan_from={} forcing_pinned_refresh=true",
                            header.number,
                            previous_number,
                            parent_mismatch,
                            height_gap,
                            reconciliation,
                            invalidated,
                            fork_block
                        );
                    }
                }
            }
            fork_state_cache.record_header(
                header.number,
                header.hash,
                header.parent_hash,
            );
            observed_header_hashes.insert(header.number.saturating_sub(1), header.parent_hash);
            observed_header_hashes.insert(header.number, header.hash);
            let oldest_retained = header
                .number
                .saturating_sub(REORG_ANCESTRY_MAX_DEPTH);
            observed_header_hashes.retain(|number, _| *number >= oldest_retained);
            state.publish_canonical_headers(
                crate::state::CanonicalHead {
                    number: header.number,
                    hash: header.hash,
                },
                &observed_header_hashes,
            );
            last_observed_head = Some((header.number, header.hash));
            let previous = state.latest_block.fetch_max(header.number, Ordering::Relaxed);
            if header.number <= previous && !force_pool_refresh {
                debug!(
                    "[BLOCK-INGEST] skipped duplicate/stale head={} latest={}",
                    header.number, previous
                );
                continue;
            }
        }

        if let CollectorEvent::PendingTx(tx) = &event {
            if !pending_hashes_this_block.insert(tx.hash) {
                duplicate_pending_txs_this_block += 1;
                continue;
            }
        }

                match &event {
                    CollectorEvent::NewBlock(header) => {
                        let block = header.number;
                        let block_id = alloy::rpc::types::BlockId::hash_canonical(header.hash);
                        if let Some(base_fee) = header.base_fee_per_gas {
                            gas_oracle.update_from_block(base_fee as u128);
                            let _ = ui_tx.try_send(UiEvent::UpdateGas(base_fee as u128));
                        }
                        if block > pool_eval_dedup_block {
                            pool_eval_dedup_block = block;
                            pool_eval_dedup.clear();
                        }
                        if duplicate_pool_evals_this_block > 0 {
                            debug!(
                                "[POOL-EVAL-DEDUP] block={} repeated_pool_updates={}",
                                block, duplicate_pool_evals_this_block
                            );
                        }
                        if duplicate_pending_txs_this_block > 0 {
                            debug!(
                                "[PENDING-DEDUP] block={} duplicate_hash_events={}",
                                block, duplicate_pending_txs_this_block
                            );
                        }
                        if skipped_this_block > 0 {
                            info!("[EVAL-THROTTLE] block={} admitted={} pool_admitted={} pending_admitted={} pending_cap={} pool_throttle_skips={} pending_throttle_skips={} duplicate_pool_updates={} total_cap={}", block, evals_this_block, pool_evals_this_block, pending_evals_this_block, max_pending_evals_per_block, skipped_pool_evals_this_block, skipped_pending_evals_this_block, duplicate_pool_evals_this_block, max_evals_per_block);
                        }
                        if bk_scanned > 0 {
                            info!("[BACKRUN-FUNNEL] scanned={} → pool_deltas={} → in_our_graph={} → hydration_queued={} (broad={}) last block", bk_scanned, bk_changes.load(Ordering::Relaxed), bk_in_graph.load(Ordering::Relaxed), bk_hydration_queued.load(Ordering::Relaxed), backruns_this_block);
                            let te = rust_ethereum_mev_bot::strategies::flash_loan_arb::backrun_eval_telem();
                            let calls = te.calls.load(Ordering::Relaxed);
                            if calls > 0 {
                                info!("[BACKRUN-EVAL] cumulative: arb_evals={} had_route={} profitable={} (had_route≈0 ⇒ pairing/coverage bug; high had_route + profitable=0 ⇒ edges too small)",
                                    calls, te.had_route.load(Ordering::Relaxed), te.profitable.load(Ordering::Relaxed));
                            }
                        }
                        evals_this_block = 0;
                        pool_evals_this_block = 0;
                        pending_evals_this_block = 0;
                        skipped_this_block = 0;
                        skipped_pool_evals_this_block = 0;
                        skipped_pending_evals_this_block = 0;
                        duplicate_pool_evals_this_block = 0;
                        duplicate_pending_txs_this_block = 0;
                        pending_hashes_this_block.clear();
                        backruns_this_block = 0;
                        bk_scanned = 0;
                        bk_changes.store(0, Ordering::Relaxed);
                        bk_in_graph.store(0, Ordering::Relaxed);
                        bk_hydration_queued.store(0, Ordering::Relaxed);
                        *state.block_start_time.write() = std::time::Instant::now(); // V37: Update slot start time
                        revm_sim.reset_for_block(block);
                        executor_service.reset_simulator_for_block(block);
                        tax_checker.reset_for_block(block);
                        pending_pool.on_new_block(block);

                        // Close the feedback loop: relay acceptance is not inclusion.
                        // Reconcile every accepted transaction against chain receipts
                        // so inclusion and competitive-loss rates reflect real outcomes.
                        {
                            if let Ok(receipt_poll_permit) =
                                bundle_receipt_poll_semaphore.clone().try_acquire_owned()
                            {
                                let tracker = executor_service.bundle_tracker();
                                let receipt_provider = provider.clone();
                                let executor_contract = executor_service.contract_address();
                                let pnl_oracle = usd_oracle.clone();
                                let lifecycle_journal = journal.clone();
                                tokio::spawn(async move {
                                let _receipt_poll_permit = receipt_poll_permit;
                                use alloy::providers::Provider;
                                let pending = tracker.pending_bundles().await;
                                for tx_hash in pending {
                                    match receipt_provider.get_transaction_receipt(tx_hash).await {
                                        Ok(Some(receipt)) if receipt.status() => {
                                            tracker.mark_included(tx_hash).await;
                                            let eth_price_usd = pnl_oracle.get_eth_price_usd();
                                            let mut pnl_journal_written = false;
                                            let mut settlement_event_found = false;
                                            if let Some(pnl) = realized_net_profit_usd(
                                                &receipt,
                                                executor_contract,
                                                eth_price_usd,
                                            ) {
                                                settlement_event_found = true;
                                                tracker
                                                    .set_realized_net_profit_usd(tx_hash, pnl.net_profit_usd)
                                                    .await;
                                                let tracked_bundle = tracker.get_bundle(tx_hash).await;
                                                let opportunity_id = tracked_bundle
                                                    .as_ref()
                                                    .and_then(|bundle| bundle.opportunity_id.clone());
                                                let metadata = tracked_bundle.and_then(|bundle| bundle.metadata);
                                                let timestamp_unix_s = std::time::SystemTime::now()
                                                    .duration_since(std::time::UNIX_EPOCH)
                                                    .unwrap_or_default()
                                                    .as_secs();
                                                let entry = RealizedPnlJournalEntry {
                                                    schema_version: 1,
                                                    timestamp_unix_s,
                                                    tx_hash: format!("0x{}", hex::encode(tx_hash.as_slice())),
                                                    opportunity_id,
                                                    execution_status: "success".to_string(),
                                                    strategy: metadata.as_ref().map(|meta| meta.strategy.clone()),
                                                    predicted_success_probability: metadata
                                                        .as_ref()
                                                        .map(|meta| meta.predicted_probability),
                                                    predicted_gross_profit_usd: metadata
                                                        .as_ref()
                                                        .map(|meta| meta.gross_profit_usd),
                                                    borrow_token: format!("{:#x}", pnl.borrow_token),
                                                    profit_before_bribe_raw: pnl.profit_before_bribe.to_string(),
                                                    coinbase_bribe_raw: pnl.coinbase_bribe.to_string(),
                                                    retained_profit_raw: pnl.retained_profit.to_string(),
                                                    gas_used: receipt.gas_used as u128,
                                                    effective_gas_price_wei: receipt.effective_gas_price.to_string(),
                                                    eth_price_usd,
                                                    profit_usd_before_gas: pnl.profit_usd_before_gas,
                                                    gas_cost_usd: pnl.gas_cost_usd,
                                                    net_profit_usd: pnl.net_profit_usd,
                                                };
                                                match tokio::task::spawn_blocking(move || append_realized_pnl(&entry)).await {
                                                    Ok(Ok(())) => pnl_journal_written = true,
                                                    Ok(Err(error)) => warn!("[REALIZED-PNL] journal write failed: {}", error),
                                                    Err(error) => warn!("[REALIZED-PNL] journal writer task failed: {}", error),
                                                }
                                                info!(
                                                    "[REALIZED-PNL] tx={:?} token={} profit_before_bribe={} coinbase_bribe={} gas_usd={:.4} net_usd={:.4}",
                                                    tx_hash,
                                                    pnl.borrow_token,
                                                    pnl.profit_before_bribe,
                                                    pnl.coinbase_bribe,
                                                    pnl.gas_cost_usd,
                                                    pnl.net_profit_usd
                                                );
                                            } else {
                                                debug!(
                                                    "[REALIZED-PNL] receipt has no supported executor settlement event for {:?}",
                                                    tx_hash
                                                );
                                            }
                                            if !settlement_event_found || pnl_journal_written {
                                                persist_terminal_bundle_record(
                                                    &lifecycle_journal,
                                                    &tracker,
                                                    tx_hash,
                                                    "included_success",
                                                    None,
                                                    serde_json::json!({
                                                        "settlement_event_found": settlement_event_found,
                                                        "pnl_journal_written": pnl_journal_written
                                                    }),
                                                )
                                                .await;
                                            } else {
                                                warn!(
                                                    "[OPPORTUNITY-JOURNAL] leaving tx open for receipt-ledger recovery tx={:#x} reason=pnl_write_failed",
                                                    tx_hash
                                                );
                                            }
                                        }
                                        Ok(Some(receipt)) => {
                                            tracker.mark_failed_with_kind(
                                                tx_hash,
                                                rust_ethereum_mev_bot::executor::bundle_tracker::BundleFailureKind::IncludedReverted,
                                            ).await;
                                            let eth_price_usd = pnl_oracle.get_eth_price_usd();
                                            let mut pnl_journal_written = false;
                                            if let Some(gas_cost_usd) =
                                                receipt_gas_cost_usd(&receipt, eth_price_usd)
                                            {
                                                let net_profit_usd = -gas_cost_usd;
                                                tracker
                                                    .set_realized_net_profit_usd(tx_hash, net_profit_usd)
                                                    .await;
                                                let tracked_bundle = tracker.get_bundle(tx_hash).await;
                                                let opportunity_id = tracked_bundle
                                                    .as_ref()
                                                    .and_then(|bundle| bundle.opportunity_id.clone());
                                                let metadata = tracked_bundle.and_then(|bundle| bundle.metadata);
                                                let timestamp_unix_s = std::time::SystemTime::now()
                                                    .duration_since(std::time::UNIX_EPOCH)
                                                    .unwrap_or_default()
                                                    .as_secs();
                                                let entry = RealizedPnlJournalEntry {
                                                    schema_version: 1,
                                                    timestamp_unix_s,
                                                    tx_hash: format!("0x{}", hex::encode(tx_hash.as_slice())),
                                                    opportunity_id,
                                                    execution_status: "reverted".to_string(),
                                                    strategy: metadata.as_ref().map(|meta| meta.strategy.clone()),
                                                    predicted_success_probability: metadata
                                                        .as_ref()
                                                        .map(|meta| meta.predicted_probability),
                                                    predicted_gross_profit_usd: metadata
                                                        .as_ref()
                                                        .map(|meta| meta.gross_profit_usd),
                                                    borrow_token: metadata
                                                        .as_ref()
                                                        .and_then(|meta| meta.borrow_token)
                                                        .map(|token| format!("{token:#x}"))
                                                        .unwrap_or_else(|| "unknown".to_string()),
                                                    profit_before_bribe_raw: "0".to_string(),
                                                    coinbase_bribe_raw: "0".to_string(),
                                                    retained_profit_raw: "0".to_string(),
                                                    gas_used: receipt.gas_used as u128,
                                                    effective_gas_price_wei: receipt.effective_gas_price.to_string(),
                                                    eth_price_usd,
                                                    profit_usd_before_gas: 0.0,
                                                    gas_cost_usd,
                                                    net_profit_usd,
                                                };
                                                match tokio::task::spawn_blocking(move || append_realized_pnl(&entry)).await {
                                                    Ok(Ok(())) => pnl_journal_written = true,
                                                    Ok(Err(error)) => warn!("[REALIZED-PNL] revert journal write failed: {}", error),
                                                    Err(error) => warn!("[REALIZED-PNL] revert journal task failed: {}", error),
                                                }
                                                info!(
                                                    "[REALIZED-PNL] reverted tx={:?} gas_usd={:.4} net_usd={:.4}",
                                                    tx_hash, gas_cost_usd, net_profit_usd
                                                );
                                            }
                                            if pnl_journal_written {
                                                persist_terminal_bundle_record(
                                                    &lifecycle_journal,
                                                    &tracker,
                                                    tx_hash,
                                                    "included_reverted",
                                                    Some("receipt_status_zero"),
                                                    serde_json::json!({
                                                        "gas_cost_accounted": true,
                                                        "pnl_journal_written": true
                                                    }),
                                                )
                                                .await;
                                            } else {
                                                warn!(
                                                    "[OPPORTUNITY-JOURNAL] leaving reverted tx open for receipt-ledger recovery tx={:#x}",
                                                    tx_hash
                                                );
                                            }
                                        }
                                        Ok(None) => {
                                            if tracker.check_inclusion(tx_hash, block).await == Some(false) {
                                                tracker.mark_expired(tx_hash).await;
                                                persist_terminal_bundle_record(
                                                    &lifecycle_journal,
                                                    &tracker,
                                                    tx_hash,
                                                    "expired",
                                                    Some("target_block_plus_two_passed_without_receipt"),
                                                    serde_json::json!({ "receipt_found": false }),
                                                )
                                                .await;
                                            }
                                        }
                                        Err(e) => debug!("[INCLUSION] receipt lookup failed for {:?}: {}", tx_hash, e),
                                    }
                                }
                                let _ = tracker.cleanup().await;
                                });
                            } else {
                                debug!(
                                    "[INCLUSION] skipped receipt poll for head={} because prior poll is still running",
                                    block
                                );
                            }
                        }

                        // Bound the inline high-rate refresh as one cancelable bundle.
                        // On timeout, the main event loop resumes with candidates gated
                        // until a later head completes this same canonical refresh path.
                        if !low_rate_rpc {
                            let refresh_started_at = Instant::now();
                            let mut refresh_stage = "priority_pool_refresh";
                            let refresh_result = tokio::time::timeout(
                                high_rate_refresh_deadline,
                                async {
                                    let mut pri = state.priority_pool_ids();
                                    pri.sort_unstable();
                                    if !pri.is_empty() {
                                        let selected_pri = rotate_ids(
                                            &pri,
                                            pre_scan_priority_pool_cap,
                                            &pre_scan_pool_cursor,
                                        );
                                        let hot_refresh_started_at = Instant::now();
                                        let n = v3_refresher
                                            .refresh_pool_ids(
                                                &selected_pri,
                                                block,
                                                block_id,
                                                header.hash,
                                            )
                                            .await;
                                        let hot_refresh_ms = hot_refresh_started_at.elapsed().as_millis();
                                        info!(
                                            "[PRE-SCAN-REFRESH] block={} priority_ids={} selected_priority_ids={} hot_updated={} hot_refresh_ms={}",
                                            block,
                                            pri.len(),
                                            selected_pri.len(),
                                            n,
                                            hot_refresh_ms
                                        );
                                        debug!("[FRESH-SCAN] sync-refreshed {} hot pools before scan (priority={})", n, state.priority_pools.len());
                                    }

                                    let refresher = v3_refresher.clone();
                                    let state_refresh = state.clone();
                                    let refresh_block_id = block_id;
                                    let refresh_block_hash = header.hash;
                                    let force_refresh = force_pool_refresh;
                                    refresh_stage = "reserve_refresh";
                                    let reserve_refresh_ok = refresher
                                        .refresh_reserves(block, refresh_block_id, refresh_block_hash, force_refresh)
                                        .await;

                                    // Refresh tick windows only after every slot0/liquidity
                                    // snapshot for this head has been committed. Those state
                                    // writes invalidate cached ticks, so hydrating earlier in
                                    // the bundle can leave the route scanner with an empty
                                    // window even though the same pinned block has initialized
                                    // ticks available.
                                    if reserve_refresh_ok && enable_v3_exact {
                                        let demanded_ids = state_refresh
                                            .v3_tick_refresh_demand_ids(block);
                                        let demanded_reserve_ids = select_v3_demand_reserve_ids(
                                            demanded_ids.iter().copied(),
                                            v3_demand_reserve_pools,
                                            &v3_tick_demand_cursor,
                                        );
                                        let demanded_reserve_refresh_ids: Vec<B256> =
                                            demanded_reserve_ids
                                                .iter()
                                                .copied()
                                                .filter(|id| {
                                                    state_refresh.pools.get(id).is_some_and(|entry| {
                                                        entry.value().last_updated_block != block
                                                            && matches!(
                                                                &entry.value().variant,
                                                                PoolVariant::UniswapV3(_)
                                                            )
                                                    })
                                                })
                                                .collect();
                                        let demand_reserve_updated = refresher
                                            .refresh_pool_ids(
                                                &demanded_reserve_refresh_ids,
                                                block,
                                                refresh_block_id,
                                                refresh_block_hash,
                                            )
                                            .await;
                                        let demanded_tick_ids: HashSet<B256> =
                                            demanded_reserve_ids.iter().copied().collect();
                                        if !demanded_ids.is_empty() {
                                            info!(
                                                "[V3-DEMAND-RESERVE] block={} block_hash={:#x} pending={} selected={} reserve_refresh_needed={} reserve_updated={}",
                                                block,
                                                refresh_block_hash,
                                                demanded_ids.len(),
                                                demanded_reserve_ids.len(),
                                                demanded_reserve_refresh_ids.len(),
                                                demand_reserve_updated,
                                            );
                                        }
                                        let (candidate_count, tick_ids) = select_v3_tick_refresh_ids(
                                            state_refresh.pools.iter().map(|entry| {
                                                (
                                                    *entry.key(),
                                                    entry.value().last_updated_block,
                                                    matches!(
                                                        &entry.value().variant,
                                                        PoolVariant::UniswapV3(_)
                                                    ),
                                                    matches!(
                                                        &entry.value().variant,
                                                        PoolVariant::UniswapV3(v3) if v3.ticks.is_empty()
                                                    ),
                                                    demanded_tick_ids.contains(entry.key()),
                                                )
                                            }),
                                            block,
                                            v3_tick_pools,
                                            &v3_tick_demand_cursor,
                                            &v3_tick_cursor,
                                        );
                                        refresh_stage = "priority_tick_refresh";
                                        let exact_tick_started_at = Instant::now();
                                        let exact_tick_updated = refresher
                                            .refresh_v3_ticks(
                                                &tick_ids,
                                                block,
                                                refresh_block_id,
                                                refresh_block_hash,
                                            )
                                            .await;
                                        for id in &tick_ids {
                                            if state_refresh.pools.get(id).is_some_and(|entry| {
                                                matches!(
                                                    &entry.value().variant,
                                                    PoolVariant::UniswapV3(v3) if !v3.ticks.is_empty()
                                                )
                                            }) {
                                                state_refresh.clear_v3_tick_refresh_demand(*id);
                                            }
                                        }
                                        info!(
                                            "[V3-EXACT] block={} block_hash={:#x} refreshed_v3_candidates={} selected={} tick_loaded={} max_ticks_per_pool={}",
                                            block,
                                            refresh_block_hash,
                                            candidate_count,
                                            tick_ids.len(),
                                            exact_tick_updated,
                                            if low_rate_rpc { 8 } else { 256 },
                                        );
                                        debug!(
                                            "[V3-EXACT] block={} tick_refresh_ms={}",
                                            block,
                                            exact_tick_started_at.elapsed().as_millis(),
                                        );
                                    }
                                    refresh_stage = "pool_graph_rebuild";
                                    state_refresh.pool_graph.write().rebuild_from_fresh_pools(&state_refresh.pools, block);
                                    reserve_refresh_ok
                                },
                            )
                            .await;
                            let elapsed_ms = refresh_started_at.elapsed().as_millis();
                            match refresh_result {
                                Ok(true) => {
                                    state_refresh_ready.store(true, Ordering::Release);
                                    info!("[HEAD-STATE-REFRESH] status=ready block={} stage=complete elapsed_ms={} deadline_ms={}", block, elapsed_ms, high_rate_refresh_deadline.as_millis());
                                }
                                Ok(false) => {
                                    state_refresh_ready.store(false, Ordering::Release);
                                    latest_block_eval_tx.send_replace(None);
                                    warn!("[HEAD-STATE-REFRESH] status=not_ready block={} stage=reserve_refresh elapsed_ms={} deadline_ms={} reason=refresh_rejected", block, elapsed_ms, high_rate_refresh_deadline.as_millis());
                                }
                                Err(_) => {
                                    state_refresh_ready.store(false, Ordering::Release);
                                    latest_block_eval_tx.send_replace(None);
                                    warn!("[HEAD-STATE-REFRESH] status=not_ready block={} stage={} elapsed_ms={} timeout_ms={} reason=deadline_exceeded; canceled_pending_refresh=true strategy_eval_skipped=true", block, refresh_stage, elapsed_ms, high_rate_refresh_deadline.as_millis());
                                }
                            }
                        } else {
                            // Preserve the existing low-rate background refresh policy.
                            let refresher = v3_refresher.clone();
                            let state_refresh = state.clone();
                            let demanded_tick_candidates = state
                                .v3_tick_refresh_demand_ids(block);
                            let refresh_due = force_pool_refresh
                                || refresher.should_refresh(block)
                                || (enable_v3_exact && !demanded_tick_candidates.is_empty());
                            let refresh_exact_ticks = enable_v3_exact && refresh_due;
                            let tick_cursor = v3_tick_cursor.clone();
                            let tick_demand_cursor = v3_tick_demand_cursor.clone();
                            let refresh_block_id = block_id;
                            let refresh_block_hash = header.hash;
                            let force_refresh = force_pool_refresh;
                            tokio::spawn(async move {
                                if !force_refresh {
                                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                                }
                                let reserve_refresh_ok = refresher
                                    .refresh_reserves(block, refresh_block_id, refresh_block_hash, force_refresh)
                                    .await;
                                if refresh_exact_ticks && reserve_refresh_ok {
                                    let demanded_reserve_ids = select_v3_demand_reserve_ids(
                                        demanded_tick_candidates.iter().copied(),
                                        v3_demand_reserve_pools,
                                        &tick_demand_cursor,
                                    );
                                    let demanded_reserve_refresh_ids: Vec<B256> =
                                        demanded_reserve_ids
                                            .iter()
                                            .copied()
                                            .filter(|id| {
                                                state_refresh.pools.get(id).is_some_and(|entry| {
                                                    entry.value().last_updated_block != block
                                                        && matches!(
                                                            &entry.value().variant,
                                                            crate::state::pool::PoolVariant::UniswapV3(_)
                                                        )
                                                })
                                            })
                                            .collect();
                                    let demand_reserve_updated = refresher
                                        .refresh_pool_ids(
                                            &demanded_reserve_refresh_ids,
                                            block,
                                            refresh_block_id,
                                            refresh_block_hash,
                                        )
                                        .await;
                                    let demanded_tick_ids: HashSet<B256> =
                                        demanded_reserve_ids.iter().copied().collect();
                                    if !demanded_tick_candidates.is_empty() {
                                        info!(
                                            "[V3-DEMAND-RESERVE] block={} block_hash={:#x} pending={} selected={} reserve_refresh_needed={} reserve_updated={}",
                                            block,
                                            refresh_block_hash,
                                            demanded_tick_candidates.len(),
                                            demanded_reserve_ids.len(),
                                            demanded_reserve_refresh_ids.len(),
                                            demand_reserve_updated,
                                        );
                                    }
                                    let refreshed_v3_ids: Vec<(B256, u64, bool, bool, bool)> = state_refresh
                                        .pools
                                        .iter()
                                        .filter(|entry| {
                                            entry.value().last_updated_block == block
                                                && matches!(&entry.value().variant, crate::state::pool::PoolVariant::UniswapV3(_))
                                        })
                                        .map(|entry| {
                                            (
                                                *entry.key(),
                                                entry.value().last_updated_block,
                                                true,
                                                matches!(
                                                    &entry.value().variant,
                                                    crate::state::pool::PoolVariant::UniswapV3(v3) if v3.ticks.is_empty()
                                                ),
                                                demanded_tick_ids.contains(entry.key()),
                                            )
                                        })
                                        .collect();
                                    let (_, tick_ids) = select_v3_tick_refresh_ids(
                                        refreshed_v3_ids,
                                        block,
                                        v3_tick_pools,
                                        &tick_demand_cursor,
                                        &tick_cursor,
                                    );
                                    let updated = refresher
                                        .refresh_v3_ticks(&tick_ids, block, refresh_block_id, refresh_block_hash)
                                        .await;
                                    for id in &tick_ids {
                                        if state_refresh.pools.get(id).is_some_and(|entry| {
                                            matches!(
                                                &entry.value().variant,
                                                crate::state::pool::PoolVariant::UniswapV3(v3) if !v3.ticks.is_empty()
                                            )
                                        }) {
                                            state_refresh.clear_v3_tick_refresh_demand(*id);
                                        }
                                    }
                                    debug!("[V3-EXACT] low-rate block={} block_hash={:#x} tick refresh selected={} updated={} max_ticks_per_pool=8", block, refresh_block_hash, tick_ids.len(), updated);
                                } else if refresh_exact_ticks {
                                    debug!("[V3-EXACT] skipped tick refresh because reserve refresh was not accepted");
                                }
                                state_refresh.pool_graph.write().rebuild_from_fresh_pools(&state_refresh.pools, block);
                            });
                        }

                        // Live competitor-arb monitor: scan the just-finalized block (head-1,
                        // so receipts exist) for landed arbs and compare to our coverage.
                        if block > 0 {
                            if let Some(cm) = competitor_monitor.as_ref() {
                                let cm = cm.clone();
                                tokio::spawn(async move { cm.scan_block(block - 1).await; });
                            }
                        }

                        // Phase 1: Post-Mortem Validation
                        let bt_pm = executor_service.bundle_tracker();
                        let p_pm = provider.clone();
                        let v_pm = post_mortem_validator.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            let bundles = bt_pm.get_included_bundles_for_block(block).await;
                            for b in bundles {
                                if let Some(ed) = b.expected_deltas {
                                    use alloy::providers::Provider;
                                    if let Ok(Some(r)) = p_pm.get_transaction_receipt(b.tx_hash).await {
                                        let actual = v_pm.extract_deltas_from_logs(r.inner.logs());
                                        let reports = v_pm.validate_execution(&ed, &actual);
                                        if !reports.is_empty() {
                                            warn!("[INTEGRITY-PM] Drift block {} tx {:?}: {} reports", block, b.tx_hash, reports.len());
                                            bt_pm.set_drift_reports(b.tx_hash, reports).await;
                                        }
                                    }
                                }
                            }
                        });
                    }
                    CollectorEvent::PoolUpdate(update) => {
                        if let PoolEvent::UniswapV4Initialize { metadata } = &update.event {
                            hydration_queue.invalidate_v4_negative_cache();
                            if update.removed {
                                match v4_init_index.remove_live(metadata) {
                                    Ok(removed) => info!(
                                        "[V4-INIT-INDEX] removed_log pool_id={:?} block={} matched_entry={}",
                                        metadata.pool_id, metadata.block_number, removed
                                    ),
                                    Err(error) => warn!("[V4-INIT-INDEX] removed-log journal failed: {}", error),
                                }
                            } else if let Err(error) = v4_init_index.insert_live(metadata.clone()) {
                                warn!("[V4-INIT-INDEX] live Initialize journal failed pool_id={:?}: {}", metadata.pool_id, error);
                            }
                            // Initialize records metadata only. Current state is
                            // hydrated on demand when a later V4 state-changing
                            // log references this pool ID.
                            continue;
                        }
                        let pool_id = update.pool_id.unwrap_or_else(|| {
                            let mut id = [0u8; 32];
                            id[12..32].copy_from_slice(update.address.as_slice());
                            alloy::primitives::B256::from(id)
                        });
                        let write_result = state.apply_pool_log(
                            pool_id,
                            update.block_number,
                            update.block_hash,
                            update.transaction_index,
                            update.log_index,
                            update.removed,
                            |pool| apply_pool_event_state(pool, update.event.clone()),
                        );
                        match write_result {
                            state::PoolStateWriteResult::Applied => {}
                            state::PoolStateWriteResult::Stale => {
                                debug!(
                                    "[POOL-STATE] ignored duplicate/out-of-order log pool={} block={} tx_index={:?} log_index={:?}",
                                    update.address, update.block_number, update.transaction_index, update.log_index
                                );
                                continue;
                            }
                            state::PoolStateWriteResult::Reorg => {
                                warn!(
                                    "[POOL-STATE] invalidated pool after removed/reorged log pool={} block={} hash={:?}; waiting for canonical refresh",
                                    update.address, update.block_number, update.block_hash
                                );
                                continue;
                            }
                            state::PoolStateWriteResult::UnknownPool => {
                                if matches!(
                                    &update.event,
                                    PoolEvent::UniswapV2Sync { .. }
                                        | PoolEvent::UniswapV3Swap { .. }
                                        | PoolEvent::UniswapV3LiquidityChange { .. }
                                ) {
                                    if hydration_queue.enqueue_pool(
                                        update.address,
                                        "unknown_v2_v3_pool_state_log",
                                    ) {
                                        info!(
                                            "[POOL-STATE] queued unknown V2/V3 pool for bounded on-demand hydration pool={} block={}",
                                            update.address,
                                            update.block_number
                                        );
                                    }
                                } else if matches!(
                                    &update.event,
                                    PoolEvent::UniswapV4Swap { .. }
                                        | PoolEvent::UniswapV4LiquidityChange { .. }
                                ) {
                                    if let Some(v4_pool_id) = update.pool_id {
                                        if hydration_queue.enqueue_v4_pool_id(
                                            v4_pool_id,
                                            "unknown_v4_pool_log",
                                        ) {
                                            info!(
                                                "[POOL-STATE] queued unknown V4 pool for bounded on-demand hydration pool_id={:?} block={}",
                                                v4_pool_id,
                                                update.block_number
                                            );
                                        }
                                    }
                                }
                            }
                            state::PoolStateWriteResult::Unsupported => {
                                debug!(
                                    "[POOL-STATE] ignored unsupported/mismatched update pool={} block={}",
                                    update.address, update.block_number
                                );
                            }
                        }
                    }
                    CollectorEvent::PendingTx(tx) => {
                        let touched = PendingTxPool::extract_touched_pools(tx, &state);
                        let touched_known_pool = !touched.is_empty();
                        if touched_known_pool { pending_pool.add_tx(tx.clone(), touched); }

                        // Decoder-free backrun: if this tx targets a known router (or a
                        // pool directly), REVM-predict which pools it moves and fire a
                        // flash arb on the post-swap state. Catches the router swaps that
                        // extract_touched_pools / the dead decoder miss.
                        // Known routers / known-pool touches are the HIGH-SIGNAL channel
                        // (a DEX swap we can almost certainly map to a cycle) — always scan
                        // them. The broad `looks_like_swap` net (unknown routers/aggregators)
                        // is lower-signal noise, so it only spends LEFTOVER budget and never
                        // crowds out a known-router swap (that crowding zeroed our yield).
                        let is_known_swap = tx.to.map(|t| known_routers.contains(&t)).unwrap_or(false)
                            || touched_known_pool;
                        let is_broad_swap = enable_broad_scan && !is_known_swap && looks_like_swap(tx);
                        let refresh_ready = state_refresh_ready.load(Ordering::Acquire);
                        let scan_this = refresh_ready
                            && (is_known_swap
                                || (is_broad_swap && backruns_this_block < max_backruns_per_block));
                        if !refresh_ready && (is_known_swap || is_broad_swap) {
                            debug!("[ROUTER-BACKRUN] skipped victim={:?} reason=canonical_refresh_not_ready", tx.hash);
                        }
                        if scan_this {
                            if let Some(fa) = &flash_arb_for_hints {
                                if is_broad_swap { backruns_this_block += 1; }
                                bk_scanned += 1;
                                let Some(victim_raw_tx) = tx.raw_tx.clone() else {
                                    debug!("[ROUTER-BACKRUN] skipped {:?}: pending source did not provide signed raw transaction", tx.hash);
                                    continue;
                                };
                                let Ok(scan_permit) = backrun_scan_semaphore.clone().try_acquire_owned() else {
                                    debug!("[ROUTER-BACKRUN] skipped {:?}: bounded simulation workers are busy", tx.hash);
                                    continue;
                                };
                                let fa2 = fa.clone();
                                let candidate_sender = candidate_tx.clone();
                                let journal = journal.clone();
                                let refresh_ready = state_refresh_ready.clone();
                                let simulator = revm_sim.clone();
                                let state_snapshot = state.clone();
                                let eth_price = usd_oracle.get_eth_price_usd();
                                let current_block = state.latest_block.load(Ordering::Relaxed);
                                let changes_counter = bk_changes.clone();
                                let graph_counter = bk_in_graph.clone();
                                let hydration_counter = bk_hydration_queued.clone();
                                let pending = tx.clone();
                                tokio::spawn(async move {
                                    let _scan_permit = scan_permit;
                                    // Run the fork simulation off the collector loop. The
                                    // resulting post-swap pools remain local to this victim.
                                    let changes = simulator.extract_pool_changes_all(&pending);
                                    if changes.is_empty() { return; }
                                    changes_counter.fetch_add(changes.len() as u64, Ordering::Relaxed);
                                    let mut overlay = HashMap::new();
                                    let mut triggers = Vec::new();
                                    for (pool_id, delta) in changes {
                                        let Some(mut pool) = state_snapshot.get_pool_by_id(&pool_id) else {
                                            let pool_address = match &delta {
                                                rust_ethereum_mev_bot::simulator::evm::PoolDelta::V2 { .. }
                                                | rust_ethereum_mev_bot::simulator::evm::PoolDelta::V3 { .. } => {
                                                    Some(Address::from_slice(&pool_id.as_slice()[12..]))
                                                }
                                                rust_ethereum_mev_bot::simulator::evm::PoolDelta::V4 { .. } => None,
                                            };
                                            if let Some(pool_address) = pool_address {
                                                if fa2.enqueue_unknown_pool_hydration(
                                                    pool_address,
                                                    "pending_tx_revm_pool_delta",
                                                ) {
                                                    hydration_counter.fetch_add(1, Ordering::Relaxed);
                                                    info!(
                                                        "[BACKRUN-COVERAGE-HYDRATE] queued pool={:?} victim={:?} block={}",
                                                        pool_address, pending.hash, current_block
                                                    );
                                                }
                                            }
                                            continue;
                                        };
                                        match delta {
                                            rust_ethereum_mev_bot::simulator::evm::PoolDelta::V2 { reserve0, reserve1 } => pool.update_v2_reserves(reserve0, reserve1),
                                            rust_ethereum_mev_bot::simulator::evm::PoolDelta::V3 { sqrt_price_x96, liquidity, tick } => pool.update_v3_state(sqrt_price_x96, liquidity, tick),
                                            rust_ethereum_mev_bot::simulator::evm::PoolDelta::V4 { sqrt_price_x96, liquidity, tick } => pool.update_v4_state(sqrt_price_x96, liquidity, tick),
                                        }
                                        pool.last_updated_block = current_block;
                                        overlay.insert(pool_id, pool);
                                        triggers.push(pool_id);
                                        graph_counter.fetch_add(1, Ordering::Relaxed);
                                    }
                                    if overlay.is_empty() { return; }

                                    let mut best: Option<Opportunity> = None;
                                    for pool_id in triggers {
                                        if let Some(candidate) = fa2.evaluate_flash_opportunities_with_overlay(
                                        pool_id, eth_price, &overlay,
                                        ).await {
                                            if best.as_ref().map(|b| candidate.expected_profit > b.expected_profit).unwrap_or(true) {
                                                best = Some(candidate);
                                            }
                                        }
                                    }
                                    let Some(opp) = best else { return; };
                                    if !refresh_ready.load(Ordering::Acquire) {
                                        debug!("[ROUTER-BACKRUN] dropped victim={:?} reason=canonical_refresh_not_ready", pending.hash);
                                        return;
                                    }
                                    let target_block = opp.target_block.max(current_block.saturating_add(1));
                                    info!("[ROUTER-BACKRUN] victim={:?} profit_eth_wei={} pools={}", pending.hash, opp.expected_profit, overlay.len());
                                    let mut opp = opp;
                                    opp.target_block = target_block;
                                    let _ = enqueue_candidate(
                                        &candidate_sender,
                                        &journal,
                                        opp,
                                        CandidateMode::VictimBackrun { victim_raw_tx },
                                        current_block,
                                        pending_transaction_scan_id(pending.hash),
                                        Some(current_block),
                                        None,
                                    );
                                });
                            }
                        }
                    }
                    CollectorEvent::MevShareHint(hint) => {
                        // Keep private hint state isolated and only submit an opportunity
                        // when the victim hash can anchor the ordered MEV-Share bundle.
                        let victim_hash = hint.hash;
                        let hint_scan_id = mevshare_hint_scan_id(&hint.id, victim_hash);
                        let hint_id = hint.id.clone();
                        let hint_observed_at = hint.observed_at;
                        let state_head = state.latest_block.load(Ordering::Relaxed);
                        let parent = last_observed_head
                            .filter(|(number, _)| *number == state_head);
                        let parent_hash = parent.map(|(_, hash)| hash);
                        let touched = recon_engine.process_hint(hint);
                        let mut hint_record = OpportunityJournalRecord::new("hint_reconstruction", "completed");
                        hint_record.scan_id = Some(format!("{hint_scan_id:#x}"));
                        hint_record.parent_block = Some(state_head);
                        hint_record.parent_hash = parent_hash.map(|hash| format!("{hash:#x}"));
                        hint_record.victim_tx_hash = victim_hash.map(|hash| format!("{hash:#x}"));
                        hint_record.hint_reference = Some(hint_id.clone());
                        hint_record.metrics = Some(serde_json::json!({
                            "hint_id": hint_id.clone(),
                            "touched_pools": touched.len(),
                        }));
                        journal.record(hint_record);
                        if let Some(fa) = &flash_arb_for_hints {
                            let untracked = recon_engine.untracked_swap_pool_addresses(hint);
                            if !untracked.is_empty() {
                                let queued = untracked
                                    .iter()
                                    .filter(|address| {
                                        fa.enqueue_unknown_pool_hydration(
                                            **address,
                                            "mevshare_hint_swap_log",
                                        )
                                    })
                                    .count();
                                info!(
                                    "[MEVSHARE-COVERAGE-HYDRATE] untracked_swap_pools={} queued={}",
                                    untracked.len(),
                                    queued
                                );
                            }
                        }
                        if let Some(capture) = mevshare_hint_capture.as_ref() {
                            capture.record(
                                hint,
                                parent,
                                touched.iter().map(|(pool_id, _)| *pool_id).collect(),
                                state.as_ref(),
                            );
                        }
                        let received_to_handler_ms = hint_observed_at.elapsed().as_millis();
                        if !touched.is_empty() {
                            info!(
                                "[MEVSHARE-LATENCY] stage=hint_reconstructed received_to_handler_ms={} touched_pools={} victim_hash_present={}",
                                received_to_handler_ms,
                                touched.len(),
                                victim_hash.is_some(),
                            );
                        }
                        if !state_refresh_ready.load(Ordering::Acquire) {
                            if !touched.is_empty() {
                                info!("[MEVSHARE-BACKRUN] skipped hinted pools={} reason=canonical_refresh_not_ready received_to_handler_ms={}", touched.len(), received_to_handler_ms);
                            }
                        } else if let Some(fa) = &flash_arb_for_hints {
                            if !touched.is_empty() {
                                if !enable_mevshare_bundle || victim_hash.is_none() {
                                    info!("[MEVSHARE-BACKRUN] {} hinted pools, but no victim-anchored bundle is available; skipping standalone execution received_to_handler_ms={}", touched.len(), received_to_handler_ms);
                                    continue;
                                }
                                let eth_price = usd_oracle.get_eth_price_usd();
                                let current_block = state.latest_block.load(Ordering::Relaxed);
                                let mut overlay = HashMap::new();
                                let mut triggers = Vec::new();
                                for (pool_id, mut pool) in touched {
                                    pool.last_updated_block = current_block;
                                    triggers.push(pool_id);
                                    overlay.insert(pool_id, pool);
                                }
                                let fa2 = fa.clone();
                                let candidate_sender = candidate_tx.clone();
                                let journal = journal.clone();
                                let refresh_ready = state_refresh_ready.clone();
                                let scan_touched_pools = triggers.len();
                                let vh = victim_hash.unwrap();
                                let Ok(scan_permit) = backrun_scan_semaphore.clone().try_acquire_owned() else {
                                    info!("[MEVSHARE-BACKRUN] skipped victim {:?}: bounded simulation workers are busy received_to_handler_ms={} touched_pools={}", vh, received_to_handler_ms, scan_touched_pools);
                                    continue;
                                };
                                tokio::spawn(async move {
                                    let _scan_permit = scan_permit;
                                    let scan_started = Instant::now();
                                    let mut best: Option<Opportunity> = None;
                                    for pool_id in triggers {
                                        if let Some(candidate) = fa2.evaluate_flash_opportunities_with_overlay(
                                            pool_id, eth_price, &overlay,
                                        ).await {
                                            if best.as_ref().map(|b| candidate.expected_profit > b.expected_profit).unwrap_or(true) {
                                                best = Some(candidate);
                                            }
                                        }
                                    }
                                    let scan_ms = scan_started.elapsed().as_millis();
                                    let Some(opp) = best else {
                                        info!(
                                            "[OPPORTUNITY-LIFECYCLE] scan_id={:#x} stage=route_scan outcome=no_candidate reason=no_executable_route received_to_handler_ms={} route_scan_ms={} touched_pools={}",
                                            hint_scan_id,
                                            hint_observed_at.elapsed().as_millis(),
                                            scan_ms,
                                            scan_touched_pools,
                                        );
                                        let mut record = OpportunityJournalRecord::new("route_scan", "no_candidate");
                                        record.scan_id = Some(format!("{hint_scan_id:#x}"));
                                        record.parent_block = Some(current_block);
                                        record.parent_hash = parent_hash.map(|hash| format!("{hash:#x}"));
                                        record.victim_tx_hash = Some(format!("{vh:#x}"));
                                        record.hint_reference = Some(hint_id.clone());
                                        record.reason = Some("no_executable_route".to_string());
                                        record.metrics = Some(serde_json::json!({"touched_pools": scan_touched_pools, "route_scan_ms": scan_ms}));
                                        journal.record(record);
                                        return;
                                    };
                                    if !refresh_ready.load(Ordering::Acquire) {
                                        info!("[OPPORTUNITY-LIFECYCLE] scan_id={:#x} stage=candidate_build outcome=rejected victim={:?} reason=canonical_refresh_not_ready received_to_candidate_ms={} route_scan_ms={}", hint_scan_id, vh, hint_observed_at.elapsed().as_millis(), scan_ms);
                                        let mut record = OpportunityJournalRecord::new("candidate_build", "rejected");
                                        record.scan_id = Some(format!("{hint_scan_id:#x}"));
                                        record.parent_block = Some(current_block);
                                        record.parent_hash = parent_hash.map(|hash| format!("{hash:#x}"));
                                        record.victim_tx_hash = Some(format!("{vh:#x}"));
                                        record.hint_reference = Some(hint_id.clone());
                                        record.reason = Some("canonical_refresh_not_ready".to_string());
                                        journal.record(record);
                                        return;
                                    }
                                    let target_block = opp.target_block.max(current_block.saturating_add(1));
                                    let expected_profit = opp.expected_profit;
                                    let mut opp = opp;
                                    opp.target_block = target_block;
                                    let queued = enqueue_candidate(
                                        &candidate_sender,
                                        &journal,
                                        opp,
                                        CandidateMode::MevShareBackrun {
                                            victim_hash: vh,
                                            hint_id,
                                            hint_observed_at,
                                        },
                                        current_block,
                                        hint_scan_id,
                                        Some(current_block),
                                        parent_hash,
                                    );
                                    info!(
                                        "[MEVSHARE-LATENCY] stage=candidate_queue outcome={} received_to_queue_ms={} route_scan_ms={} touched_pools={} expected_profit_wei={} target_block={}",
                                        if queued { "queued" } else { "dropped" },
                                        hint_observed_at.elapsed().as_millis(),
                                        scan_ms,
                                        scan_touched_pools,
                                        expected_profit,
                                        target_block,
                                    );
                                });
                            }
                        }
                    }
                }

                // MEV-Share hints were handled above by the victim-anchored path.
                // NewBlock scans always run; PendingTx / PoolUpdate work is bounded.
                let duplicate_pool_update = match &event {
                    CollectorEvent::PoolUpdate(update) => {
                        if update.block_number > pool_eval_dedup_block {
                            pool_eval_dedup_block = update.block_number;
                            pool_eval_dedup.clear();
                        }
                        let pool_id = update.pool_id.unwrap_or_else(|| {
                            let mut id = [0u8; 32];
                            id[12..32].copy_from_slice(update.address.as_slice());
                            B256::from(id)
                        });
                        update.block_number < pool_eval_dedup_block
                            || !pool_eval_dedup.insert(pool_id)
                    }
                    _ => false,
                };
                if duplicate_pool_update {
                    duplicate_pool_evals_this_block += 1;
                }

                // CurveV2 swap logs carry coin deltas but omit price_scale.
                // Defer those event-triggered scans until the pinned block
                // refresh has replaced the full pool state.
                let curve_pool_update_without_snapshot = match &event {
                    CollectorEvent::PoolUpdate(update) => state
                        .get_pool(&update.address)
                        .is_some_and(|pool| {
                            matches!(&pool.variant, PoolVariant::CurveV2(_))
                                && !state.has_end_of_block_snapshot(
                                    pool.get_id(),
                                    update.block_number,
                                )
                        }),
                    _ => false,
                };

                let do_eval = if curve_pool_update_without_snapshot {
                    skipped_this_block += 1;
                    false
                } else if !state_refresh_ready.load(Ordering::Acquire) {
                    skipped_this_block += 1;
                    false
                } else if duplicate_pool_update {
                    skipped_this_block += 1;
                    false
                } else {
                    match &event {
                    CollectorEvent::NewBlock(_) => true,
                    CollectorEvent::MevShareHint(_) => false,
                    CollectorEvent::PoolUpdate(_) => {
                        if evals_this_block < max_evals_per_block {
                            evals_this_block += 1;
                            pool_evals_this_block += 1;
                            true
                        } else {
                            skipped_this_block += 1;
                            skipped_pool_evals_this_block += 1;
                            false
                        }
                    }
                    CollectorEvent::PendingTx(_) => {
                        if evals_this_block < max_evals_per_block
                            && pending_evals_this_block < max_pending_evals_per_block
                        {
                            evals_this_block += 1;
                            pending_evals_this_block += 1;
                            true
                        } else {
                            skipped_this_block += 1;
                            skipped_pending_evals_this_block += 1;
                            false
                        }
                    }
                    }
                };

                if do_eval {
                    let observed_block = state.latest_block.load(Ordering::Relaxed);
                    let job = StrategyEvalJob {
                        event: normalize_strategy_event(&event, &state),
                        collector_observed_at,
                        main_loop_dequeued_at,
                        queued_at: Instant::now(),
                        observed_block,
                    };
                    if matches!(&event, CollectorEvent::NewBlock(_)) {
                        latest_block_eval_tx.send_replace(Some(job));
                    } else {
                        let is_pool_update = matches!(&event, CollectorEvent::PoolUpdate(_));
                        let queue_type = if is_pool_update {
                            "pool_update"
                        } else {
                            "pending_tx"
                        };
                        let queue_capacity = if is_pool_update {
                            pool_eval_capacity
                        } else {
                            pending_eval_capacity
                        };
                        let queued = if is_pool_update {
                            pool_eval_tx.try_send(job)
                        } else {
                            pending_eval_tx.try_send(job)
                        };
                        match queued {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                let dropped = STRATEGY_EVAL_QUEUE_DROPS
                                    .fetch_add(1, Ordering::Relaxed)
                                    .saturating_add(1);
                                if dropped == 1 || dropped % 100 == 0 {
                                    warn!(
                                        "[STRATEGY-EVAL] bounded {} queue full; dropped per-event jobs total={} capacity={}",
                                        queue_type,
                                        dropped,
                                        queue_capacity
                                    );
                                }
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                warn!("[STRATEGY-EVAL] {} worker queue closed; dropping event={}", queue_type, strategy_event_name(&event));
                            }
                        }
                    }
                }
    }
    Ok(())
}
