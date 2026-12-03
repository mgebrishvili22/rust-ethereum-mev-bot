use alloy::primitives::{Address, Bytes, B256, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::transports::http::{Client, Http};
use anyhow::Result;
use revm::{
    context::BlockEnv,
    context_interface::block::BlobExcessGasAndPrice,
    context::TxEnv,
    context_interface::result::{ExecutionResult, Output},
    database::CacheDB,
    inspector::{InspectEvm, Inspector},
    interpreter::{CallInputs, CallOutcome},
    primitives::{
        eip4844::{BLOB_BASE_FEE_UPDATE_FRACTION_PRAGUE, GAS_PER_BLOB},
        eip7918::BLOB_BASE_COST,
        hardfork::SpecId,
        Address as RevmAddress,
        TxKind,
        U256 as RevmU256,
    },
    Context, ExecuteCommitEvm, ExecuteEvm, MainBuilder, MainContext,
};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::task::block_in_place;
use tracing::{debug, error, info, warn};

use crate::types::{PendingTransaction, SimulationResult};
use super::fork_db::{ForkDB, ForkStateReadCache};

const PANIC_SELECTOR: [u8; 4] = [0x4e, 0x48, 0x7b, 0x71];
const SAME_BLOCK_DIAGNOSTIC_FLAG: &str = "MEV_DIAGNOSTIC_REVM_NODE_COMPARE";
const FUSAKA_MAINNET_ACTIVATION_TIMESTAMP: u64 = 1_764_798_551;
const SAME_BLOCK_HEADER_TIMEOUT: Duration = Duration::from_secs(2);
const SAME_BLOCK_NODE_CALL_TIMEOUT: Duration = Duration::from_secs(4);

pub(crate) const EXECUTOR_SIMULATION_GAS_LIMIT: u128 = 4_000_000;
// This is a bounded preflight-call ceiling matching the final builder's maximum,
// not a gas estimate or a transaction reservation. Preliminary eth_call does
// not pay gas, so keep its legacy gas price at zero; the final request is checked
// separately with its real EIP-1559 fees.
pub(crate) const EXECUTOR_SIMULATION_GAS_PRICE: u64 = 0;

pub(crate) fn build_node_transaction_request(
    from: Address,
    to: Option<Address>,
    value: U256,
    input: Bytes,
    gas: u128,
    gas_price: u128,
) -> alloy::rpc::types::TransactionRequest {
    let mut request = alloy::rpc::types::TransactionRequest::default()
        .from(from)
        .value(value)
        .input(alloy::rpc::types::TransactionInput::new(input))
        .gas_limit(gas as u64);
    request.gas_price = Some(gas_price);
    if let Some(to) = to {
        request = request.to(to);
    }
    request
}

fn final_request_to_revm_env(
    request: &alloy::rpc::types::TransactionRequest,
) -> Result<TxEnv, &'static str> {
    if request.max_fee_per_blob_gas.is_some()
        || request.blob_versioned_hashes.is_some()
        || request.sidecar.is_some()
        || request.authorization_list.is_some()
    {
        return Err("unsupported_blob_or_authorization_fields");
    }

    let caller = request.from.ok_or("missing_sender")?;
    let gas_limit = request.gas.ok_or("missing_gas_limit")?;
    let nonce = request.nonce.ok_or("missing_nonce")?;
    let input = request
        .input
        .clone()
        .try_into_unique_input()
        .map_err(|_| "conflicting_input_and_data")?
        .unwrap_or_default();

    let has_legacy_fee = request.gas_price.is_some();
    let has_max_fee = request.max_fee_per_gas.is_some();
    let has_priority_fee = request.max_priority_fee_per_gas.is_some();
    if has_legacy_fee && (has_max_fee || has_priority_fee) {
        return Err("conflicting_legacy_and_eip1559_fees");
    }
    if has_max_fee != has_priority_fee {
        return Err("incomplete_eip1559_fee_fields");
    }
    if !has_legacy_fee && !has_max_fee {
        return Err("missing_fee_fields");
    }

    let inferred_type = if has_max_fee {
        2
    } else if request.access_list.is_some() {
        1
    } else {
        0
    };
    let tx_type = request.transaction_type.unwrap_or(inferred_type);
    if tx_type > 2 {
        return Err("unsupported_transaction_type");
    }
    if tx_type != inferred_type {
        return Err("transaction_type_fee_or_access_list_mismatch");
    }

    let mut env = TxEnv::default();
    env.tx_type = tx_type;
    env.caller = RevmAddress::from_slice(caller.as_slice());
    env.kind = match request.to {
        Some(alloy::primitives::TxKind::Call(to)) => {
            TxKind::Call(RevmAddress::from_slice(to.as_slice()))
        }
        Some(alloy::primitives::TxKind::Create) | None => TxKind::Create,
    };
    env.data = revm::primitives::Bytes::copy_from_slice(input.as_ref());
    env.value = RevmU256::from_limbs(request.value.unwrap_or_default().into_limbs());
    env.gas_limit = gas_limit;
    env.nonce = nonce;
    env.chain_id = request.chain_id;
    env.gas_price = request.max_fee_per_gas.or(request.gas_price).unwrap_or_default();
    env.gas_priority_fee = request.max_priority_fee_per_gas;
    env.access_list = request.access_list.clone().unwrap_or_default();
    Ok(env)
}

fn diagnostic_request_fingerprint(request: &alloy::rpc::types::TransactionRequest) -> B256 {
    // This is an in-process dedupe key only. The request contains transaction
    // fields, calldata, and access lists, but no signer secret material.
    alloy::primitives::keccak256(format!("{request:?}").as_bytes())
}

struct PanicTracer {
    pub panicking_contract: Option<revm::primitives::Address>,
}

impl PanicTracer {
    fn new() -> Self {
        Self { panicking_contract: None }
    }
}

impl<CTX> Inspector<CTX> for PanicTracer {
    fn call_end(
        &mut self,
        _context: &mut CTX,
        inputs: &CallInputs,
        outcome: &mut CallOutcome,
    ) {
        let output = outcome.output();
        if output.len() >= 4 && output[..4] == PANIC_SELECTOR && self.panicking_contract.is_none() {
            warn!(
                "[PANIC-TRACER] Panic(0x11) emitted by contract {:?} (called from {:?})",
                inputs.target_address,
                inputs.bytecode_address,
            );
            self.panicking_contract = Some(inputs.target_address);
        }
    }
}

fn is_aave_calldata(input: &Bytes) -> bool {
    if input.len() < 4 { return false; }
    use alloy::primitives::keccak256;
    let sel = keccak256(b"requestAaveFlashLoan(address[],uint256[],bytes)");
    input[..4] == sel[..4]
}

fn same_block_diagnostics_enabled() -> bool {
    std::env::var(SAME_BLOCK_DIAGNOSTIC_FLAG)
        .is_ok_and(|value| value.eq_ignore_ascii_case("true"))
}

fn active_diagnostic_spec(chain_id: u64, timestamp: u64) -> Option<SpecId> {
    // Fusaka (REVM's Osaka spec) is the latest mapped Ethereum mainnet fork.
    // Unknown chains and pre-activation blocks stay unresolved until their
    // activation schedule is explicitly added here.
    (chain_id == 1 && timestamp >= FUSAKA_MAINNET_ACTIVATION_TIMESTAMP)
        .then_some(SpecId::OSAKA)
}

fn block_env_from_header(
    header: &alloy::rpc::types::Header,
) -> Result<BlockEnv, String> {
    let inner = &header.inner;
    let basefee = inner
        .base_fee_per_gas
        .ok_or_else(|| "header has no baseFeePerGas".to_string())?;
    let excess_blob_gas = inner
        .excess_blob_gas
        .ok_or_else(|| "Osaka header has no excessBlobGas".to_string())?;

    let regular_blob_price = BlobExcessGasAndPrice::new(
        excess_blob_gas,
        BLOB_BASE_FEE_UPDATE_FRACTION_PRAGUE,
    )
    .blob_gasprice;
    let osaka_blob_floor = (u128::from(BLOB_BASE_COST) * u128::from(basefee))
        .saturating_add(u128::from(GAS_PER_BLOB) - 1)
        / u128::from(GAS_PER_BLOB);

    let mut block = BlockEnv::default();
    block.number = RevmU256::from(inner.number);
    block.timestamp = RevmU256::from(inner.timestamp);
    block.gas_limit = inner.gas_limit;
    block.basefee = basefee;
    block.beneficiary = RevmAddress::from_slice(inner.beneficiary.as_slice());
    block.difficulty = RevmU256::from_be_bytes(inner.difficulty.to_be_bytes::<32>());
    block.prevrandao = Some(revm::primitives::B256::from_slice(inner.mix_hash.as_slice()));
    block.blob_excess_gas_and_price = Some(BlobExcessGasAndPrice {
        excess_blob_gas,
        blob_gasprice: regular_blob_price.max(osaka_blob_floor),
    });
    Ok(block)
}

/// Execute calls to the bot's flash/packed-call entrypoints on the RPC node.
/// Reconstructing their full state through one RPC request per storage slot is
/// prohibitively slow for V4 PoolManager routes and can stall strategy workers.
fn is_rpc_execution_calldata(input: &Bytes) -> bool {
    if input.len() < 4 {
        return false;
    }
    use alloy::primitives::keccak256;
    const SIGNATURES: &[&[u8]] = &[
        b"requestBalancerFlashLoan(address[],uint256[],bytes)",
        b"requestAaveFlashLoan(address[],uint256[],bytes)",
        b"requestSparkFlashLoan(address[],uint256[],bytes)",
        b"requestUniV3Flash(address,address,address,uint24,uint256,uint256,uint256,uint8,bytes)",
        b"requestUniV2Flash(address,uint256,uint256,bool,uint256,uint8,bytes)",
        b"requestMakerFlash(uint256,uint256,uint8,bytes)",
        b"requestMorphoFlash(address,uint256,uint256,uint8,bytes)",
        b"executeV4(bytes,uint256,uint8)",
        b"executeUltra(bytes,uint256,uint8)",
    ];
    SIGNATURES
        .iter()
        .any(|signature| input[..4] == keccak256(signature)[..4])
}

fn extract_revert_from_error_str(err: &str) -> Bytes {
    if let Some(pos) = err.find("\"0x") {
        let start = pos + 1;
        if let Some(end_offset) = err[start..].find('"') {
            let hex_str = &err[start..start + end_offset];
            if let Ok(bytes) = hex::decode(hex_str.strip_prefix("0x").unwrap_or(hex_str)) {
                if !bytes.is_empty() {
                    return Bytes::from(bytes);
                }
            }
        }
    }
    Bytes::new()
}

fn classify_node_eth_call_error(error_text: &str, has_revert_data: bool) -> &'static str {
    let error_text = error_text.to_ascii_lowercase();
    if has_revert_data
        || error_text.contains("execution reverted")
        || error_text.contains("vm execution error: revert")
        || error_text.contains("vm exception while processing transaction: revert")
    {
        "execution_revert"
    } else if error_text.contains("insufficient funds")
        || error_text.contains("insufficient balance")
        || (error_text.contains("supplied gas")
            && error_text.contains("have ")
            && error_text.contains(" want "))
    {
        "insufficient_sender_balance"
    } else if error_text.contains("timeout") || error_text.contains("timed out") {
        "timeout"
    } else {
        "rpc_error"
    }
}

fn collect_call_trace_errors(
    trace: &serde_json::Value,
    depth: usize,
    errors: &mut Vec<String>,
) {
    if let Some(object) = trace.as_object() {
        let error = object.get("error").and_then(serde_json::Value::as_str);
        let reason = object
            .get("revertReason")
            .and_then(serde_json::Value::as_str);
        if error.is_some() || reason.is_some() {
            let to = object
                .get("to")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            let from = object
                .get("from")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            let input = object
                .get("input")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("0x");
            let output = object
                .get("output")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("0x");
            let selector = input.get(..10).unwrap_or(input);
            let revert_data = output.get(..42).unwrap_or(output);
            errors.push(format!(
                "depth={} from={} to={} selector={} error={} reason={} output={}",
                depth,
                from,
                to,
                selector,
                error.unwrap_or(""),
                reason.unwrap_or(""),
                revert_data,
            ));
        }

        if let Some(calls) = object
            .get("calls")
            .and_then(serde_json::Value::as_array)
        {
            for child in calls {
                collect_call_trace_errors(child, depth + 1, errors);
                if errors.len() >= 12 {
                    return;
                }
            }
        }
    }
}

type NormalizedStateDiff = BTreeMap<String, (String, String)>;

fn trace_call_block_hash_param(block_hash: B256) -> String {
    format!("{block_hash:#x}")
}

fn normalize_state_quantity(value: &str) -> Result<String, &'static str> {
    let digits = value.strip_prefix("0x").ok_or("quantity_missing_hex_prefix")?;
    if digits.is_empty() {
        return Ok("0x0".to_string());
    }
    let value = RevmU256::from_str_radix(digits, 16).map_err(|_| "invalid_quantity")?;
    Ok(format!("{value:#x}"))
}

fn state_diff_value_delta(
    value: &serde_json::Value,
    legacy_before_after: bool,
) -> Result<Option<(String, String)>, &'static str> {
    let object = value.as_object().ok_or("delta_not_object")?;
    if let Some(delta) = object.get("*") {
        let delta = delta.as_object().ok_or("wildcard_delta_not_object")?;
        let (from_key, to_key) = if legacy_before_after {
            ("before", "after")
        } else {
            ("from", "to")
        };
        let from = delta.get(from_key).and_then(serde_json::Value::as_str)
            .ok_or("delta_before_missing")?;
        let to = delta.get(to_key).and_then(serde_json::Value::as_str)
            .ok_or("delta_after_missing")?;
        return Ok(Some((from.to_string(), to.to_string())));
    }
    if let Some(value) = object.get("+").and_then(serde_json::Value::as_str) {
        return Ok(Some(("0x0".to_string(), value.to_string())));
    }
    if let Some(value) = object.get("-").and_then(serde_json::Value::as_str) {
        return Ok(Some((value.to_string(), "0x0".to_string())));
    }
    let (from_key, to_key) = if legacy_before_after {
        ("before", "after")
    } else {
        ("from", "to")
    };
    let from = object.get(from_key).and_then(serde_json::Value::as_str)
        .ok_or("delta_before_missing")?;
    let to = object.get(to_key).and_then(serde_json::Value::as_str)
        .ok_or("delta_after_missing")?;
    Ok(Some((from.to_string(), to.to_string())))
}

fn normalize_trace_state_diff(response: &serde_json::Value) -> Result<NormalizedStateDiff, &'static str> {
    let (state_diff, legacy_before_after) = match response.get("stateDiff") {
        Some(state_diff) => (state_diff, false),
        None => match response.get("stateChanges") {
            Some(state_changes) => (state_changes, true),
            None => return Err("state_diff_missing"),
        },
    };
    let accounts = state_diff.as_object().ok_or("state_diff_not_object")?;
    let mut normalized = NormalizedStateDiff::new();
    for (address, account) in accounts {
        let address: Address = address.parse().map_err(|_| "invalid_account_address")?;
        let address = format!("{address:#x}");
        let fields = account.as_object().ok_or("account_diff_not_object")?;
        for field in ["balance", "nonce"] {
            if let Some(value) = fields.get(field) {
                if let Some((from, to)) = state_diff_value_delta(value, legacy_before_after)? {
                    let from = normalize_state_quantity(&from)?;
                    let to = normalize_state_quantity(&to)?;
                    if from != to {
                        normalized.insert(format!("{address}.{field}"), (from, to));
                    }
                }
            }
        }
        if let Some(value) = fields.get("code") {
            if let Some((from, to)) = state_diff_value_delta(value, legacy_before_after)? {
                let from = normalize_code_hash(&from)?;
                let to = normalize_code_hash(&to)?;
                if from != to {
                    normalized.insert(format!("{address}.code"), (from, to));
                }
            }
        }
        if let Some(storage) = fields.get("storage") {
            let storage = storage.as_object().ok_or("storage_diff_not_object")?;
            for (slot, value) in storage {
                let slot: B256 = slot.parse().map_err(|_| "invalid_storage_slot")?;
                if let Some((from, to)) = state_diff_value_delta(value, legacy_before_after)? {
                    let from = normalize_state_quantity(&from)?;
                    let to = normalize_state_quantity(&to)?;
                    if from != to {
                        normalized.insert(
                            format!("{address}.storage.{slot:#x}"),
                            (from, to),
                        );
                    }
                }
            }
        }
    }
    Ok(normalized)
}

fn normalize_code_hash(code: &str) -> Result<String, &'static str> {
    let bytes = hex::decode(code.strip_prefix("0x").ok_or("code_missing_hex_prefix")?)
        .map_err(|_| "invalid_code_hex")?;
    Ok(format!("{:#x}", alloy::primitives::keccak256(bytes)))
}

fn normalize_revm_state_diff(
    state: &revm::state::EvmState,
    before: &std::collections::HashMap<RevmAddress, revm::state::AccountInfo>,
) -> NormalizedStateDiff {
    let mut normalized = NormalizedStateDiff::new();
    let empty_code_hash = alloy::primitives::keccak256(b"");
    for (address, account) in state {
        let address_text = format!("{address:#x}");
        let previous = before.get(address);
        let before_balance = previous.map(|info| info.balance).unwrap_or_default();
        let before_nonce = previous.map(|info| info.nonce).unwrap_or_default();
        let before_code = previous.map(|info| info.code_hash).unwrap_or(empty_code_hash);
        let after_code = if account.is_selfdestructed() { empty_code_hash } else { account.info.code_hash };
        if before_balance != account.info.balance {
            normalized.insert(
                format!("{address_text}.balance"),
                (format!("{before_balance:#x}"), format!("{:#x}", account.info.balance)),
            );
        }
        if before_nonce != account.info.nonce {
            normalized.insert(
                format!("{address_text}.nonce"),
                (format!("0x{before_nonce:x}"), format!("0x{:x}", account.info.nonce)),
            );
        }
        if before_code != after_code {
            normalized.insert(
                format!("{address_text}.code"),
                (format!("{before_code:#x}"), format!("{after_code:#x}")),
            );
        }
        for (slot, change) in &account.storage {
            if change.original_value != change.present_value {
                normalized.insert(
                    format!("{address_text}.storage.{slot:#x}"),
                    (
                        format!("{:#x}", change.original_value),
                        format!("{:#x}", change.present_value),
                    ),
                );
            }
        }
    }
    normalized
}

fn compare_normalized_state_diffs(
    revm: &NormalizedStateDiff,
    node: &NormalizedStateDiff,
) -> (&'static str, Vec<String>) {
    let mut mismatches = Vec::new();
    for (key, revm_delta) in revm {
        if node.get(key) != Some(revm_delta) {
            mismatches.push(key.clone());
        }
    }
    for key in node.keys() {
        if !revm.contains_key(key) {
            mismatches.push(key.clone());
        }
    }
    mismatches.sort();
    mismatches.dedup();
    if mismatches.is_empty() {
        ("match", mismatches)
    } else {
        ("mismatch", mismatches)
    }
}

fn classify_trace_call_error(error_text: &str) -> &'static str {
    let error_text = error_text.to_ascii_lowercase();
    if error_text.contains("method not found")
        || error_text.contains("unknown method")
        || error_text.contains("unsupported method")
        || error_text.contains("-32601")
    {
        "trace_call_unsupported"
    } else if error_text.contains("timeout") || error_text.contains("timed out") {
        "trace_call_timeout"
    } else {
        "trace_call_rpc_error"
    }
}

#[derive(Debug, Clone)]
pub struct BackrunPnlResult {
    pub victim_success: bool,
    pub pnl_wei: i128,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub enum PoolDelta {
    V2 { reserve0: u128, reserve1: u128 },
    V3 { sqrt_price_x96: U256, liquidity: u128, tick: i32 },
    V4 { sqrt_price_x96: U256, liquidity: u128, tick: i32 },
}

pub struct RevmSimulator {
    provider: Arc<RootProvider>,
    fork_block: AtomicU64,
    fork_state_cache: Arc<ForkStateReadCache>,
    diagnostic_in_flight: AtomicBool,
    last_diagnostic_request: Mutex<Option<(u64, B256, B256)>>,
}

struct DiagnosticFlight<'a>(&'a AtomicBool);

impl Drop for DiagnosticFlight<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl RevmSimulator {
    const TX_BASE_INTRINSIC_GAS: u64 = 21_000;
    const TX_CREATE_EXTRA_GAS: u64 = 32_000;
    const TX_DATA_ZERO_BYTE_GAS: u64 = 4;
    const TX_DATA_NON_ZERO_BYTE_GAS: u64 = 16;

    #[inline]
    fn calldata_intrinsic_gas(data: &Bytes) -> u64 {
        data.iter().fold(0u64, |acc, b| {
            acc.saturating_add(if *b == 0 { Self::TX_DATA_ZERO_BYTE_GAS } else { Self::TX_DATA_NON_ZERO_BYTE_GAS })
        })
    }

    #[inline]
    fn intrinsic_tx_gas(tx: &PendingTransaction) -> u64 {
        let create_extra = if tx.to.is_none() { Self::TX_CREATE_EXTRA_GAS } else { 0 };
        Self::TX_BASE_INTRINSIC_GAS.saturating_add(create_extra).saturating_add(Self::calldata_intrinsic_gas(&tx.input))
    }

    #[inline]
    fn total_gas_with_intrinsic(_tx: &PendingTransaction, execution_gas: u64) -> u64 {
        // REVM's ExecutionResult::gas_used ALREADY includes the 21k base + calldata
        // intrinsic gas. Adding intrinsic_tx_gas again double-counts (~46k inflation),
        // which over-charged every opportunity's cost. Return REVM's exact number as-is.
        execution_gas
    }

    pub fn new(provider: Arc<RootProvider>, fork_block: u64) -> Self {
        Self::new_with_shared_cache(provider, fork_block, Arc::new(ForkStateReadCache::default()))
    }

    pub fn new_with_shared_cache(
        provider: Arc<RootProvider>,
        fork_block: u64,
        fork_state_cache: Arc<ForkStateReadCache>,
    ) -> Self {
        info!("🔧 Initializing REVM simulator at block {}", fork_block);
        Self {
            provider,
            fork_block: AtomicU64::new(fork_block),
            fork_state_cache,
            diagnostic_in_flight: AtomicBool::new(false),
            last_diagnostic_request: Mutex::new(None),
        }
    }

    pub fn fork_state_cache(&self) -> Arc<ForkStateReadCache> {
        self.fork_state_cache.clone()
    }

    pub fn reset_for_block(&self, block_number: u64) {
        debug!("Resetting simulator to block {}", block_number);
        self.fork_block.store(block_number, Ordering::Relaxed);
    }

    pub fn current_block(&self) -> u64 {
        self.fork_block.load(Ordering::Relaxed)
    }

    fn run_same_block_diagnostic(
        &self,
        request: &alloy::rpc::types::TransactionRequest,
        eth_call_nonce: Option<u64>,
    ) {
        // eth_call preflights omit the nonce field and use a zero gas price.
        // Match call semantics in REVM by supplying the candidate's synthetic
        // nonce while disabling nonce and base-fee transaction validation.
        // Final signed requests keep their explicit fields and normal checks.
        let mut revm_request = request.clone();
        if let Some(nonce) = eth_call_nonce {
            revm_request.nonce = Some(nonce);
        }
        let diagnostic_tx_env = match final_request_to_revm_env(&revm_request) {
            Ok(tx_env) => tx_env,
            Err(reason) => {
                warn!(
                    "[REVM-NODE-DIAG] stage=skipped reason=request_unrepresentable detail={}",
                    reason
                );
                return;
            }
        };
        let request_fingerprint = diagnostic_request_fingerprint(request);
        info!(
            "[REVM-NODE-DIAG] stage=start request_fingerprint={:#x} from={} to={:?} nonce={} chain_id={:?} value_wei={} gas_limit={} gas_price_wei={:?} max_fee_per_gas_wei={:?} priority_fee_per_gas_wei={:?} calldata_len={} calldata_hash={:#x}",
            request_fingerprint,
            request.from.unwrap_or_default(),
            request.to,
            diagnostic_tx_env.nonce,
            diagnostic_tx_env.chain_id,
            request.value.unwrap_or_default(),
            request.gas.unwrap_or_default(),
            request.gas_price,
            request.max_fee_per_gas,
            request.max_priority_fee_per_gas,
            diagnostic_tx_env.data.len(),
            alloy::primitives::keccak256(diagnostic_tx_env.data.as_ref()),
        );
        if self
            .diagnostic_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            debug!("[REVM-NODE-DIAG] stage=skipped reason=another_diagnostic_in_flight");
            return;
        }
        let _flight = DiagnosticFlight(&self.diagnostic_in_flight);

        let block_number = self.current_block();
        let Some(block_hash) = self.fork_state_cache.hash_for_number(block_number) else {
            let mut last = self.last_diagnostic_request.lock().unwrap();
            if *last == Some((block_number, B256::ZERO, request_fingerprint)) {
                return;
            }
            *last = Some((block_number, B256::ZERO, request_fingerprint));
            warn!(
                "[REVM-NODE-DIAG] stage=skipped reason=canonical_hash_unavailable block={} request_fingerprint={:#x} spec_id=unresolved",
                block_number, request_fingerprint
            );
            return;
        };
        {
            let mut last = self.last_diagnostic_request.lock().unwrap();
            if *last == Some((block_number, block_hash, request_fingerprint)) {
                debug!(
                    "[REVM-NODE-DIAG] stage=skipped reason=request_already_attempted block={} hash={:#x} request_fingerprint={:#x}",
                    block_number, block_hash, request_fingerprint
                );
                return;
            }
            *last = Some((block_number, block_hash, request_fingerprint));
        }

        let provider = self.provider.clone();
        let chain_id = match self.run_rpc(async move {
            tokio::time::timeout(SAME_BLOCK_HEADER_TIMEOUT, provider.get_chain_id()).await
        }) {
            Ok(Ok(chain_id)) => chain_id,
            Ok(Err(error)) => {
                warn!(
                    "[REVM-NODE-DIAG] stage=skipped reason=chain_id_unavailable block={} hash={:#x} error={}",
                    block_number, block_hash, error
                );
                return;
            }
            Err(_) => {
                warn!(
                    "[REVM-NODE-DIAG] stage=skipped reason=chain_id_timeout block={} hash={:#x}",
                    block_number, block_hash
                );
                return;
            }
        };
        if request.chain_id.is_some_and(|request_chain_id| request_chain_id != chain_id) {
            warn!(
                "[REVM-NODE-DIAG] stage=skipped reason=request_chain_id_mismatch block={} hash={:#x} provider_chain_id={} request_chain_id={}",
                block_number,
                block_hash,
                chain_id,
                request.chain_id.unwrap_or_default()
            );
            return;
        }

        let provider = self.provider.clone();
        let block = match self.run_rpc(async move {
            tokio::time::timeout(
                SAME_BLOCK_HEADER_TIMEOUT,
                provider.get_block_by_hash(block_hash),
            )
            .await
        }) {
            Ok(Ok(Some(block))) => block,
            Ok(Ok(None)) => {
                warn!(
                    "[REVM-NODE-DIAG] stage=skipped reason=header_by_hash_missing block={} hash={:#x} chain_id={} spec_id=unresolved",
                    block_number, block_hash, chain_id
                );
                return;
            }
            Ok(Err(error)) => {
                warn!(
                    "[REVM-NODE-DIAG] stage=skipped reason=header_by_hash_unavailable block={} hash={:#x} chain_id={} spec_id=unresolved error={}",
                    block_number, block_hash, chain_id, error
                );
                return;
            }
            Err(_) => {
                warn!(
                    "[REVM-NODE-DIAG] stage=skipped reason=header_by_hash_timeout block={} hash={:#x} chain_id={} spec_id=unresolved",
                    block_number, block_hash, chain_id
                );
                return;
            }
        };
        let header = block.header;
        if header.hash != block_hash || header.inner.number != block_number {
            warn!(
                "[REVM-NODE-DIAG] stage=skipped reason=header_identity_mismatch requested_block={} requested_hash={:#x} returned_block={} returned_hash={:#x} chain_id={} spec_id=unresolved",
                block_number, block_hash, header.inner.number, header.hash, chain_id
            );
            return;
        }
        if self.fork_state_cache.hash_for_number(block_number) != Some(block_hash) {
            warn!(
                "[REVM-NODE-DIAG] stage=skipped reason=canonical_hash_changed block={} hash={:#x} chain_id={} spec_id=unresolved",
                block_number, block_hash, chain_id
            );
            return;
        }

        let Some(spec_id) = active_diagnostic_spec(chain_id, header.inner.timestamp) else {
            warn!(
                "[REVM-NODE-DIAG] stage=fork_unresolved block={} hash={:#x} chain_id={} timestamp={} spec_id=unresolved",
                block_number, block_hash, chain_id, header.inner.timestamp
            );
            return;
        };
        let block_env = match block_env_from_header(&header) {
            Ok(block_env) => block_env,
            Err(reason) => {
                warn!(
                    "[REVM-NODE-DIAG] stage=skipped reason=header_context_incomplete block={} hash={:#x} chain_id={} spec_id={:?} detail={}",
                    block_number, block_hash, chain_id, spec_id, reason
                );
                return;
            }
        };

        let fork_db = match ForkDB::new_hash_pinned(
            self.provider.clone(),
            block_number,
            block_hash,
            self.fork_state_cache.clone(),
        ) {
            Ok(fork_db) => fork_db,
            Err(error) => {
                warn!(
                    "[REVM-NODE-DIAG] stage=skipped reason=hash_pin_unavailable block={} hash={:#x} chain_id={} spec_id={:?} error={}",
                    block_number, block_hash, chain_id, spec_id, error
                );
                return;
            }
        };
        let mut cache_db = CacheDB::new(fork_db);
        let mut evm = Context::mainnet()
            .modify_cfg_chained(|cfg| {
                cfg.chain_id = chain_id;
                cfg.spec = spec_id;
                cfg.disable_nonce_check = eth_call_nonce.is_some();
                cfg.disable_base_fee = eth_call_nonce.is_some();
            })
            .with_block(block_env)
            .with_db(&mut cache_db)
            .build_mainnet();
        let (local_result, local_state) = match evm.transact(diagnostic_tx_env) {
            Ok(result) => (result.result, result.state),
            Err(error) => {
                warn!(
                    "[REVM-NODE-DIAG] stage=skipped reason=local_revm_error block={} hash={:#x} chain_id={} spec_id={:?} error={}",
                    block_number, block_hash, chain_id, spec_id, error
                );
                return;
            }
        };
        drop(evm);
        let before_state: std::collections::HashMap<RevmAddress, revm::state::AccountInfo> =
            cache_db.cache.accounts.iter()
                .filter_map(|(address, account)| account.info().map(|info| (*address, info)))
                .collect();
        let local_state_diff = normalize_revm_state_diff(&local_state, &before_state);
        let (local_outcome, local_success, local_output, local_gas_used) = match local_result {
            ExecutionResult::Success { gas_used, output, .. } => {
                let bytes = match output {
                    Output::Call(bytes) | Output::Create(bytes, _) => Bytes::from(bytes),
                };
                ("success", true, bytes, gas_used)
            }
            ExecutionResult::Revert { gas_used, output } => {
                ("revert", false, Bytes::from(output), gas_used)
            }
            ExecutionResult::Halt { gas_used, .. } => ("halt", false, Bytes::new(), gas_used),
        };

        let provider = self.provider.clone();
        let node_request = request.clone();
        let node_result = self.run_rpc(async move {
            tokio::time::timeout(
                SAME_BLOCK_NODE_CALL_TIMEOUT,
                provider
                    .call(node_request)
                    .block(alloy::rpc::types::BlockId::hash_canonical(block_hash)),
            )
            .await
        });
        let (node_outcome, node_success, node_output) = match node_result {
            Ok(Ok(output)) => ("success", true, output),
            Ok(Err(error)) => {
                let error_text = error.to_string();
                let output = extract_revert_from_error_str(&error_text);
                let is_execution_revert = error_text
                    .to_ascii_lowercase()
                    .contains("execution reverted");
                if output.is_empty() && !is_execution_revert {
                    warn!(
                        "[REVM-NODE-DIAG] stage=skipped reason=node_call_unavailable block={} hash={:#x} chain_id={} spec_id={:?} error={}",
                        block_number, block_hash, chain_id, spec_id, error_text
                    );
                    return;
                }
                ("revert", false, output)
            }
            Err(_) => {
                warn!(
                    "[REVM-NODE-DIAG] stage=skipped reason=node_call_timeout block={} hash={:#x} chain_id={} spec_id={:?}",
                    block_number, block_hash, chain_id, spec_id
                );
                return;
            }
        };

        let trace_provider = self.provider.clone();
        let trace_request = request.clone();
        let trace_block_hash = trace_call_block_hash_param(block_hash);
        let trace_result = self.run_rpc(async move {
            tokio::time::timeout(
                SAME_BLOCK_NODE_CALL_TIMEOUT,
                trace_provider.raw_request(
                    "trace_call".into(),
                    (trace_request, ["stateDiff"], trace_block_hash),
                ),
            )
            .await
        });
        match trace_result {
            Ok(Ok(trace_response)) => match normalize_trace_state_diff(&trace_response) {
                Ok(node_state_diff) => {
                    let (comparison, mismatches) =
                        compare_normalized_state_diffs(&local_state_diff, &node_state_diff);
                    info!(
                        "[REVM-NODE-DIAG] stage=state_diff_comparison mode=diagnostic_only block={} hash={:#x} request_fingerprint={:#x} comparison={} reason={} revm_entries={} node_entries={} mismatch_count={} mismatch_keys={:?}",
                        block_number,
                        block_hash,
                        request_fingerprint,
                        comparison,
                        if comparison == "match" { "none" } else { "delta_mismatch" },
                        local_state_diff.len(),
                        node_state_diff.len(),
                        mismatches.len(),
                        mismatches.iter().take(8).collect::<Vec<_>>(),
                    );
                }
                Err(reason) => warn!(
                    "[REVM-NODE-DIAG] stage=state_diff_comparison mode=diagnostic_only status=malformed reason={} block={} hash={:#x} request_fingerprint={:#x}",
                    reason, block_number, block_hash, request_fingerprint
                ),
            },
            Ok(Err(error)) => {
                let reason = classify_trace_call_error(&error.to_string());
                warn!(
                    "[REVM-NODE-DIAG] stage=state_diff_comparison mode=diagnostic_only status=unavailable reason={} block={} hash={:#x} request_fingerprint={:#x}",
                    reason, block_number, block_hash, request_fingerprint
                );
            }
            Err(_) => warn!(
                "[REVM-NODE-DIAG] stage=state_diff_comparison mode=diagnostic_only status=unavailable reason=trace_call_timeout block={} hash={:#x} request_fingerprint={:#x}",
                block_number, block_hash, request_fingerprint
            ),
        }

        let matched = local_success == node_success && local_output == node_output;
        let estimate_provider = self.provider.clone();
        let estimate_request = request.clone();
        let node_gas_estimate = self.run_rpc(async move {
            tokio::time::timeout(
                SAME_BLOCK_NODE_CALL_TIMEOUT,
                estimate_provider
                    .estimate_gas(estimate_request)
                    .block(alloy::rpc::types::BlockId::hash_canonical(block_hash)),
            )
            .await
        });
        let node_gas_estimate = match node_gas_estimate {
            Ok(Ok(gas)) => Some(gas),
            Ok(Err(error)) => {
                debug!("[REVM-NODE-DIAG] stage=node_gas_estimate status=unavailable error={}", error);
                None
            }
            Err(_) => {
                debug!("[REVM-NODE-DIAG] stage=node_gas_estimate status=timeout");
                None
            }
        };
        info!(
            "[REVM-NODE-DIAG] stage=diagnostic_only block={} hash={:#x} chain_id={} spec_id={:?} nonce_check={} base_fee_check={} local_outcome={} local_gas_used={} node_outcome={} node_gas_estimate={:?} request_gas_limit={} local_output_hash={:#x} node_output_hash={:#x} comparison={}",
            block_number,
            block_hash,
            chain_id,
            spec_id,
            if eth_call_nonce.is_some() { "disabled_eth_call" } else { "enabled_final_tx" },
            if eth_call_nonce.is_some() { "disabled_eth_call" } else { "enabled_final_tx" },
            local_outcome,
            local_gas_used,
            node_outcome,
            node_gas_estimate,
            request.gas.unwrap_or_default(),
            alloy::primitives::keccak256(&local_output),
            alloy::primitives::keccak256(&node_output),
            if matched { "match" } else { "mismatch" },
        );
    }

    pub(crate) fn diagnose_final_transaction_request(
        &self,
        request: &alloy::rpc::types::TransactionRequest,
    ) {
        if same_block_diagnostics_enabled() {
            self.run_same_block_diagnostic(request, None);
        } else {
            info!("[REVM-NODE-DIAG] stage=skipped reason=diagnostic_disabled");
        }
    }

    pub(crate) fn diagnose_executor_preflight_request(
        &self,
        request: &alloy::rpc::types::TransactionRequest,
        nonce: u64,
    ) {
        if same_block_diagnostics_enabled() {
            self.run_same_block_diagnostic(request, Some(nonce));
        }
    }

    /// Report the execution engine selected for this transaction shape.
    /// Flash-executor entrypoints are simulated by the node's eth_call path;
    /// ordinary pending transactions use local REVM against ForkDB.
    pub fn simulation_stage(input: &Bytes) -> &'static str {
        if is_rpc_execution_calldata(input) {
            "node_eth_call"
        } else {
            "local_revm"
        }
    }

    pub fn simulate_transaction(&self, tx: &PendingTransaction) -> Result<SimulationResult> {
        if Self::simulation_stage(&tx.input) == "node_eth_call" {
            info!(
                "[SIM-STAGE] method=node_eth_call prestate_tag=pending input_len={} selector=0x{}",
                tx.input.len(),
                hex::encode(&tx.input[..4])
            );
            return self.simulate_via_eth_call(tx);
        }

        // A full/pruning node can briefly fail to serve state for the bleeding-edge block
        // (header announced over WS before state is committed, or pruning/compaction under
        // load). Forking REVM at that block then errors with "No state available" and the
        // whole sim returns gas_used=0 → the simulator goes blind. Overnight this produced
        // 8000+ such failures and 0 REVM passes. Fall back to head-1, head-2 so a transient
        // node hiccup doesn't blind us; for a backrun the 1-2 block lag is immaterial.
        let head = self.current_block();
        let mut candidates: Vec<u64> = vec![head, head.saturating_sub(1), head.saturating_sub(2)];
        candidates.dedup();
        let mut last_no_state: Option<String> = None;
        for fork_block in candidates {
            match self.run_sim_at_fork_block(tx, fork_block)? {
                Some(sim) => return Ok(sim),
                None => { last_no_state = Some(format!("No state available at/around block {}", fork_block)); }
            }
        }
        Ok(SimulationResult {
            success: false, gas_used: 0, output: Bytes::new(), profit: U256::ZERO,
            error: Some(last_no_state.unwrap_or_else(|| "No state available".to_string())),
        })
    }

    /// Run one REVM sim forked at `fork_block`. Returns `Ok(None)` ONLY when the node
    /// can't serve state for that block (caller retries an older block); `Ok(Some(..))`
    /// for any real execution outcome (success / revert / halt / non-state error).
    fn run_sim_at_fork_block(&self, tx: &PendingTransaction, fork_block: u64) -> Result<Option<SimulationResult>> {
        let fork_db = ForkDB::new_shared(
            self.provider.clone(),
            Some(fork_block),
            self.fork_state_cache.clone(),
        );
        let mut cache_db = CacheDB::new(fork_db);

        let caller_addr = self.convert_address(tx.from);

        let mut evm = Context::mainnet()
            .modify_cfg_chained(|cfg| cfg.spec = SpecId::OSAKA)
            .with_db(&mut cache_db)
            .modify_block_chained(|block| block.number = RevmU256::from(fork_block))
            .build_mainnet_with_inspector(PanicTracer::new());

        let mut tx_env = TxEnv::default();
        tx_env.caller = caller_addr;
        tx_env.kind = tx.to.map(|a| TxKind::Call(self.convert_address(a))).unwrap_or(TxKind::Create);
        tx_env.value = self.convert_u256(tx.value);
        tx_env.data = self.convert_bytes(&tx.input);
        tx_env.gas_limit = tx.gas as u64;
        tx_env.nonce = tx.nonce;
        tx_env.gas_price = tx.max_fee_per_gas.or(tx.gas_price)
            .map(|price| price.try_into().unwrap_or(u128::MAX))
            .unwrap_or_default();
        tx_env.gas_priority_fee = tx.max_priority_fee_per_gas
            .map(|price| price.try_into().unwrap_or(u128::MAX));

        let result = match evm.inspect_tx(tx_env) {
            Ok(r) => r.result,
            Err(e) => {
                let msg = format!("{:?}", e);
                // Retry-able: node lacks state for this block. Anything else is a real
                // EVM-level error we surface as-is (no retry).
                if msg.contains("No state available") || msg.contains("missing trie node") || msg.contains("MissingTrieNode") {
                    return Ok(None);
                }
                return Ok(Some(SimulationResult { success: false, gas_used: 0, output: Bytes::new(), profit: U256::ZERO, error: Some(msg) }));
            }
        };

        Ok(Some(match result {
            ExecutionResult::Success { gas_used, output, .. } => {
                let bytes = match output { Output::Call(b) | Output::Create(b, _) => b };
                SimulationResult { success: true, gas_used: Self::total_gas_with_intrinsic(tx, gas_used), output: Bytes::from(bytes.to_vec()), profit: U256::ZERO, error: None }
            }
            ExecutionResult::Revert { gas_used, output } => {
                error!("[DIAGNOSTIC-REVERT] gas_used={} output={}", gas_used, hex::encode(&output));
                SimulationResult { success: false, gas_used: Self::total_gas_with_intrinsic(tx, gas_used), output: Bytes::from(output.to_vec()), profit: U256::ZERO, error: Some(format!("Revert: {}", hex::encode(&output))) }
            }
            ExecutionResult::Halt { reason, gas_used } => {
                error!("[DIAGNOSTIC-HALT] reason={:?}", reason);
                SimulationResult { success: false, gas_used: Self::total_gas_with_intrinsic(tx, gas_used), output: Bytes::new(), profit: U256::ZERO, error: Some(format!("Halted: {:?}", reason)) }
            }
        }))
    }

    pub fn simulate_ghost_bundle(&self, pending_tx: &PendingTransaction, our_tx: &PendingTransaction) -> Result<SimulationResult> {
        let fork_db = ForkDB::new_shared(
            self.provider.clone(),
            Some(self.current_block()),
            self.fork_state_cache.clone(),
        );
        let mut cache_db = CacheDB::new(fork_db);
        let mut evm = Context::mainnet()
            .modify_cfg_chained(|cfg| cfg.spec = SpecId::OSAKA)
            .with_db(&mut cache_db)
            .build_mainnet();

        evm.transact_commit(self.convert_to_env(pending_tx))
            .map_err(|e| anyhow::anyhow!("Ghost commit failed: {:?}", e))?;

        let result = evm
            .transact(self.convert_to_env(our_tx))
            .map_err(|e| anyhow::anyhow!("Arbitrage exec failed: {:?}", e))?
            .result;

        match result {
            ExecutionResult::Success { gas_used, output, .. } => {
                let bytes = match output { Output::Call(b) | Output::Create(b, _) => b };
                Ok(SimulationResult { success: true, gas_used, output: Bytes::from(bytes.to_vec()), profit: U256::ZERO, error: None })
            }
            ExecutionResult::Revert { gas_used, output } => {
                error!("[DIAGNOSTIC-GHOST-REVERT] gas_used={} output={}", gas_used, hex::encode(&output));
                Ok(SimulationResult { success: false, gas_used: Self::total_gas_with_intrinsic(our_tx, gas_used), output: Bytes::from(output.to_vec()), profit: U256::ZERO, error: Some(format!("Revert: {}", hex::encode(&output))) })
            }
            ExecutionResult::Halt { reason, gas_used } => {
                error!("[DIAGNOSTIC-GHOST-HALT] reason={:?}", reason);
                Ok(SimulationResult { success: false, gas_used: Self::total_gas_with_intrinsic(our_tx, gas_used), output: Bytes::new(), profit: U256::ZERO, error: Some(format!("Halted: {:?}", reason)) })
            }
        }
    }

    pub fn simulate_with_pending_overlay(&self, tx: &PendingTransaction, _pending_txs: &[PendingTransaction]) -> Result<SimulationResult> {
        self.simulate_transaction(tx)
    }

    pub fn simulate_backrun_pnl(&self, pending_tx: &PendingTransaction, caller: Address, calls: &[(Address, Bytes)], _amount: U256) -> BackrunPnlResult {
        let Some((target, payload)) = calls.first() else {
            return BackrunPnlResult { victim_success: false, pnl_wei: 0, error: Some("empty call set".to_string()) };
        };
        let bot_tx = PendingTransaction { detected_at: std::time::Instant::now(), hash: B256::ZERO, from: caller, to: Some(*target), value: U256::ZERO, gas: 800_000, gas_price: pending_tx.gas_price.or(pending_tx.max_fee_per_gas), max_fee_per_gas: pending_tx.max_fee_per_gas, max_priority_fee_per_gas: pending_tx.max_priority_fee_per_gas, input: payload.clone(), nonce: pending_tx.nonce, decoded_intent: None, raw_tx: None };
        match self.simulate_ghost_bundle(pending_tx, &bot_tx) {
            Ok(result) => BackrunPnlResult { victim_success: true, pnl_wei: 0, error: if result.success { None } else { result.error.or_else(|| Some("backrun call reverted".to_string())) } },
            Err(err) => {
                let victim_ok = self.simulate_transaction(pending_tx).map(|r| r.success).unwrap_or(false);
                BackrunPnlResult { victim_success: victim_ok, pnl_wei: 0, error: Some(format!("ghost simulation failed: {}", err)) }
            }
        }
    }

    pub fn extract_pool_changes(&self, tx: &PendingTransaction) -> Vec<(Address, PoolDelta)> {
        if is_rpc_execution_calldata(&tx.input) { return Vec::new(); }
        let fork_db = ForkDB::new_shared(
            self.provider.clone(),
            Some(self.current_block()),
            self.fork_state_cache.clone(),
        );
        let mut cache_db = CacheDB::new(fork_db);
        let mut evm = Context::mainnet()
            .modify_cfg_chained(|cfg| cfg.spec = SpecId::OSAKA)
            .with_db(&mut cache_db)
            .build_mainnet();
        let mut tx_env = TxEnv::default();
        tx_env.caller = self.convert_address(tx.from);
        tx_env.kind = tx.to.map(|a| TxKind::Call(self.convert_address(a))).unwrap_or(TxKind::Create);
        tx_env.value = self.convert_u256(tx.value);
        tx_env.data = self.convert_bytes(&tx.input);
        tx_env.gas_limit = tx.gas as u64;
        tx_env.nonce = tx.nonce;
        let result = match evm.transact(tx_env) { Ok(r) => r.result, Err(_) => return Vec::new() };
        let logs = match result { ExecutionResult::Success { logs, .. } => logs, _ => return Vec::new() };
        
        const V2_SYNC_TOPIC: [u8; 32] = [0x1c, 0x41, 0x1e, 0x9a, 0x96, 0xe0, 0x71, 0x24, 0x1c, 0x2f, 0x21, 0xf7, 0x72, 0x6b, 0x17, 0xae, 0x89, 0xe3, 0xca, 0xb4, 0xc7, 0x8b, 0xe5, 0x0e, 0x06, 0x2b, 0x03, 0xa9, 0xff, 0xfb, 0xba, 0xd1];
        const V3_SWAP_TOPIC: [u8; 32] = [0xc4, 0x20, 0x79, 0xf9, 0x4a, 0x63, 0x50, 0xd7, 0xe6, 0x23, 0x5f, 0x29, 0x17, 0x49, 0x24, 0xf9, 0x28, 0xcc, 0x2a, 0xc8, 0x18, 0xeb, 0x64, 0xfe, 0xd8, 0x00, 0x4e, 0x11, 0x5f, 0xbc, 0xca, 0x67];

        let mut out = Vec::new();
        for log in logs.iter() {
            let topic0 = match log.topics().first() { Some(t) => t.0, None => continue };
            let pool_addr = Address::from_slice(log.address.as_slice());
            let data = log.data.data.as_ref();
            if topic0 == V2_SYNC_TOPIC && data.len() >= 64 {
                let r0 = u128::from_be_bytes(<[u8; 16]>::try_from(&data[16..32]).unwrap_or_default());
                let r1 = u128::from_be_bytes(<[u8; 16]>::try_from(&data[48..64]).unwrap_or_default());
                out.push((pool_addr, PoolDelta::V2 { reserve0: r0, reserve1: r1 }));
            } else if topic0 == V3_SWAP_TOPIC && data.len() >= 160 {
                let sqrt = U256::from_be_slice(&data[64..96]);
                let liq = u128::from_be_bytes(<[u8; 16]>::try_from(&data[112..128]).unwrap_or_default());
                let mut tick_bytes = [0u8; 4]; tick_bytes[1..4].copy_from_slice(&data[157..160]);
                let mut tick = i32::from_be_bytes(tick_bytes);
                if data[157] & 0x80 != 0 { tick |= 0xFF << 24; }
                out.push((pool_addr, PoolDelta::V3 { sqrt_price_x96: sqrt, liquidity: liq, tick }));
            }
        }
        out
    }

    /// Like `extract_pool_changes` but keyed by pool ID (B256) and ALSO detects Uniswap V4
    /// swaps (PoolManager singleton `Swap`, pool identified by poolId in topic1). V2/V3 are
    /// keyed by their address left-padded to B256 (matching state.pools keys); V4 by poolId.
    /// The router-backrun path uses this so V4 order flow is no longer invisible — the old
    /// extract_pool_changes is V2/V3-only and can't even represent a V4 pool (all V4 pools
    /// share the PoolManager address, so an Address key is ambiguous).
    pub fn extract_pool_changes_all(&self, tx: &PendingTransaction) -> Vec<(alloy::primitives::B256, PoolDelta)> {
        use alloy::primitives::{B256, keccak256};
        if is_aave_calldata(&tx.input) { return Vec::new(); }
        let fork_db = ForkDB::new_shared(
            self.provider.clone(),
            Some(self.current_block()),
            self.fork_state_cache.clone(),
        );
        let mut cache_db = CacheDB::new(fork_db);
        let mut evm = Context::mainnet()
            .modify_cfg_chained(|cfg| cfg.spec = SpecId::OSAKA)
            .with_db(&mut cache_db)
            .build_mainnet();
        let mut tx_env = TxEnv::default();
        tx_env.caller = self.convert_address(tx.from);
        tx_env.kind = tx.to.map(|a| TxKind::Call(self.convert_address(a))).unwrap_or(TxKind::Create);
        tx_env.value = self.convert_u256(tx.value);
        tx_env.data = self.convert_bytes(&tx.input);
        tx_env.gas_limit = tx.gas as u64;
        tx_env.nonce = tx.nonce;
        let result = match evm.transact(tx_env) { Ok(r) => r.result, Err(_) => return Vec::new() };
        let logs = match result { ExecutionResult::Success { logs, .. } => logs, _ => return Vec::new() };

        const V2_SYNC_TOPIC: [u8; 32] = [0x1c, 0x41, 0x1e, 0x9a, 0x96, 0xe0, 0x71, 0x24, 0x1c, 0x2f, 0x21, 0xf7, 0x72, 0x6b, 0x17, 0xae, 0x89, 0xe3, 0xca, 0xb4, 0xc7, 0x8b, 0xe5, 0x0e, 0x06, 0x2b, 0x03, 0xa9, 0xff, 0xfb, 0xba, 0xd1];
        const V3_SWAP_TOPIC: [u8; 32] = [0xc4, 0x20, 0x79, 0xf9, 0x4a, 0x63, 0x50, 0xd7, 0xe6, 0x23, 0x5f, 0x29, 0x17, 0x49, 0x24, 0xf9, 0x28, 0xcc, 0x2a, 0xc8, 0x18, 0xeb, 0x64, 0xfe, 0xd8, 0x00, 0x4e, 0x11, 0x5f, 0xbc, 0xca, 0x67];
        // V4 PoolManager Swap(bytes32 id, address sender, int128 amount0, int128 amount1,
        // uint160 sqrtPriceX96, uint128 liquidity, int24 tick, uint24 fee). Computed, not
        // hardcoded, to stay correct if the ABI is ever touched.
        let v4_swap_topic = keccak256("Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)").0;

        let mut out = Vec::new();
        for log in logs.iter() {
            let topics = log.topics();
            let topic0 = match topics.first() { Some(t) => t.0, None => continue };
            let data = log.data.data.as_ref();
            if topic0 == V2_SYNC_TOPIC && data.len() >= 64 {
                let r0 = u128::from_be_bytes(<[u8; 16]>::try_from(&data[16..32]).unwrap_or_default());
                let r1 = u128::from_be_bytes(<[u8; 16]>::try_from(&data[48..64]).unwrap_or_default());
                let mut idb = [0u8; 32]; idb[12..32].copy_from_slice(log.address.as_slice());
                out.push((B256::from(idb), PoolDelta::V2 { reserve0: r0, reserve1: r1 }));
            } else if topic0 == V3_SWAP_TOPIC && data.len() >= 160 {
                let sqrt = U256::from_be_slice(&data[64..96]);
                let liq = u128::from_be_bytes(<[u8; 16]>::try_from(&data[112..128]).unwrap_or_default());
                let mut tick_bytes = [0u8; 4]; tick_bytes[1..4].copy_from_slice(&data[157..160]);
                let mut tick = i32::from_be_bytes(tick_bytes);
                if data[157] & 0x80 != 0 { tick |= 0xFF << 24; }
                let mut idb = [0u8; 32]; idb[12..32].copy_from_slice(log.address.as_slice());
                out.push((B256::from(idb), PoolDelta::V3 { sqrt_price_x96: sqrt, liquidity: liq, tick }));
            } else if topic0 == v4_swap_topic && data.len() >= 192 && topics.len() >= 2 {
                let pool_id = B256::from(topics[1].0);
                let sqrt = U256::from_be_slice(&data[64..96]);
                let liq = u128::from_be_bytes(<[u8; 16]>::try_from(&data[112..128]).unwrap_or_default());
                let mut tick_bytes = [0u8; 4]; tick_bytes[1..4].copy_from_slice(&data[157..160]);
                let mut tick = i32::from_be_bytes(tick_bytes);
                if data[157] & 0x80 != 0 { tick |= 0xFF << 24; }
                out.push((pool_id, PoolDelta::V4 { sqrt_price_x96: sqrt, liquidity: liq, tick }));
            }
        }
        out
    }

    fn convert_to_env(&self, tx: &PendingTransaction) -> TxEnv {
        let mut env = TxEnv::default();
        env.caller = self.convert_address(tx.from);
        env.kind = tx.to.map(|a| TxKind::Call(self.convert_address(a))).unwrap_or(TxKind::Create);
        env.data = self.convert_bytes(&tx.input);
        env.value = self.convert_u256(tx.value);
        env.gas_limit = tx.gas as u64;
        env.nonce = tx.nonce;
        env.gas_price = tx.max_fee_per_gas.or(tx.gas_price)
            .map(|price| price.try_into().unwrap_or(u128::MAX))
            .unwrap_or_default();
        env.gas_priority_fee = tx.max_priority_fee_per_gas
            .map(|price| price.try_into().unwrap_or(u128::MAX));
        env
    }

    fn run_rpc<F, T>(&self, fut: F) -> T where F: std::future::Future<Output = T> {
        if let Ok(handle) = Handle::try_current() { block_in_place(|| handle.block_on(fut)) }
        else { tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(fut) }
    }

    fn simulate_via_eth_call(&self, tx: &PendingTransaction) -> Result<SimulationResult> {
        let tx_req = build_node_transaction_request(
            tx.from,
            tx.to,
            tx.value,
            tx.input.clone(),
            tx.gas,
            tx.gas_price.map(|price| price.to::<u128>()).unwrap_or_default(),
        );
        self.diagnose_executor_preflight_request(&tx_req, tx.nonce);
        info!(
            "[SIM-STAGE] method=node_eth_call prestate_tag=pending purpose=non_broadcast_preflight from={} to={:?} value_wei={} gas_limit={} gas_price_wei={} nonce={} input_len={} selector=0x{}",
            tx.from,
            tx.to,
            tx.value,
            tx.gas,
            tx.gas_price.unwrap_or_default(),
            tx.nonce,
            tx.input.len(),
            hex::encode(&tx.input[..tx.input.len().min(4)]),
        );
        let provider = self.provider.clone();
        let call_req = tx_req.clone();
        match self.run_rpc(async move {
            tokio::time::timeout(
                std::time::Duration::from_secs(4),
                provider
                    .call(call_req)
                    .block(alloy::rpc::types::BlockNumberOrTag::Pending.into()),
            )
            .await
        }) {
            Ok(Ok(output)) => {
                // Real gas: ask the node to binary-search the exact consumption rather
                // than reporting back the 1.5M ceiling we passed in (that ceiling was
                // over-charging every Aave-routed opportunity's cost). Fall back to the
                // ceiling only if the estimate itself fails.
                let provider2 = self.provider.clone();
                let est_req = tx_req.clone();
                let (gas_used, estimate_source) = match self.run_rpc(async move {
                    tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        provider2
                            .estimate_gas(est_req)
                            .block(alloy::rpc::types::BlockNumberOrTag::Pending.into()),
                    )
                    .await
                }) {
                    Ok(Ok(g)) => (g as u64, "eth_estimateGas"),
                    Err(_) => (tx.gas as u64, "gas_limit_timeout_fallback"),
                    Ok(Err(_)) => (tx.gas as u64, "gas_limit_error_fallback"),
                };
                info!(
                    "[NODE-CALL] status=success method=eth_call estimate_source={} gas_used={} gas_limit={} gas_price_wei={} value_wei={} input_len={} input_hash={:#x}",
                    estimate_source,
                    gas_used,
                    tx.gas,
                    tx.gas_price.unwrap_or_default(),
                    tx.value,
                    tx.input.len(),
                    alloy::primitives::keccak256(&tx.input),
                );
                Ok(SimulationResult { success: true, gas_used, output, profit: U256::ZERO, error: None })
            }
            Ok(Err(e)) => {
                let error_text = format!("{}", e);
                let output = extract_revert_from_error_str(&error_text);
                let error_kind = classify_node_eth_call_error(&error_text, !output.is_empty());
                if error_kind != "execution_revert" {
                    warn!("[NODE-CALL] status=rpc_error kind={}", error_kind);
                    return Err(anyhow::anyhow!("node_eth_call_rpc_error kind={}", error_kind));
                }
                if std::env::var("MEV_TRACE_REVERTS")
                    .is_ok_and(|value| value.eq_ignore_ascii_case("true"))
                {
                    // The executor's target loop wraps nested swap failures in
                    // SwapFailed(). Opt-in callTracer diagnostics can identify the
                    // failing pool; keep them off the default candidate hot path.
                    let trace_provider = self.provider.clone();
                    let trace_req = tx_req.clone();
                    let trace_result = self.run_rpc(async move {
                        tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            trace_provider.raw_request(
                                "debug_traceCall".into(),
                                (
                                    trace_req,
                                    "pending",
                                    serde_json::json!({"tracer": "callTracer"}),
                                ),
                            ),
                        )
                        .await
                    });
                    match trace_result {
                        Ok(Ok(trace)) => {
                            let mut call_errors = Vec::new();
                            collect_call_trace_errors(&trace, 0, &mut call_errors);
                            if call_errors.is_empty() {
                                warn!("[RPC-CALL-TRACE] no nested error detail; trace={}", trace);
                            } else {
                                warn!("[RPC-CALL-TRACE] {}", call_errors.join(" | "));
                            }
                        }
                        Ok(Err(trace_error)) => {
                            debug!("[RPC-CALL-TRACE] unavailable: {}", trace_error);
                        }
                        Err(_) => debug!("[RPC-CALL-TRACE] timed out"),
                    }
                } else {
                    debug!("[RPC-CALL-TRACE] skipped: MEV_TRACE_REVERTS is disabled");
                }
                Ok(SimulationResult { success: false, gas_used: 0, output, profit: U256::ZERO, error: Some(error_text) })
            }
            Err(_) => {
                warn!("[NODE-CALL] status=timeout");
                Err(anyhow::anyhow!("node_eth_call_timeout"))
            }
        }
    }

    fn convert_address(&self, addr: Address) -> revm::primitives::Address { revm::primitives::Address::from_slice(addr.as_slice()) }
    fn convert_u256(&self, val: U256) -> RevmU256 { RevmU256::from_limbs(val.into_limbs()) }
    fn convert_bytes(&self, bytes: &Bytes) -> revm::primitives::Bytes { revm::primitives::Bytes::copy_from_slice(bytes.as_ref()) }
}

#[cfg(test)]
mod final_request_diagnostic_tests {
    use super::{
        classify_trace_call_error, compare_normalized_state_diffs,
        diagnostic_request_fingerprint, final_request_to_revm_env,
        normalize_trace_state_diff, trace_call_block_hash_param,
        EXECUTOR_SIMULATION_GAS_LIMIT,
        EXECUTOR_SIMULATION_GAS_PRICE,
    };
    use alloy::primitives::{Address, B256, Bytes, U256};
    use alloy::rpc::types::{AccessList, AccessListItem, TransactionInput, TransactionRequest};

    #[test]
    fn executor_preflight_has_a_bounded_nonpaying_gas_envelope() {
        assert_eq!(EXECUTOR_SIMULATION_GAS_LIMIT, 4_000_000);
        assert_eq!(EXECUTOR_SIMULATION_GAS_PRICE, 0);
        let synthetic_reserve = U256::from(EXECUTOR_SIMULATION_GAS_LIMIT)
            * U256::from(EXECUTOR_SIMULATION_GAS_PRICE);
        assert_eq!(synthetic_reserve, U256::ZERO);
    }

    #[test]
    fn eip1559_request_fields_and_access_list_are_preserved() {
        let from: Address = "0x000000000000000000000000000000000000b001"
            .parse()
            .unwrap();
        let to: Address = "0x000000000000000000000000000000000000b002"
            .parse()
            .unwrap();
        let access_list = AccessList(vec![AccessListItem {
            address: to,
            storage_keys: vec![B256::from([0x5a; 32])],
        }]);
        let mut request = TransactionRequest::default()
            .from(from)
            .to(to)
            .value(U256::from(7))
            .input(TransactionInput::new(Bytes::from(vec![0x12, 0x34])))
            .gas_limit(420_000)
            .nonce(19)
            .max_fee_per_gas(42)
            .max_priority_fee_per_gas(3)
            .access_list(access_list.clone());
        request.chain_id = Some(1);

        let env = final_request_to_revm_env(&request).unwrap();

        assert_eq!(env.tx_type, 2);
        assert_eq!(env.caller, revm::primitives::Address::from_slice(from.as_slice()));
        assert_eq!(
            env.kind,
            revm::primitives::TxKind::Call(revm::primitives::Address::from_slice(to.as_slice()))
        );
        assert_eq!(env.value, revm::primitives::U256::from(7));
        assert_eq!(env.data.as_ref(), &[0x12, 0x34]);
        assert_eq!(env.gas_limit, 420_000);
        assert_eq!(env.nonce, 19);
        assert_eq!(env.chain_id, Some(1));
        assert_eq!(env.gas_price, 42);
        assert_eq!(env.gas_priority_fee, Some(3));
        assert_eq!(env.access_list, access_list);
    }

    #[test]
    fn final_request_without_required_identity_fields_is_skipped() {
        assert_eq!(
            final_request_to_revm_env(&TransactionRequest::default()).unwrap_err(),
            "missing_sender"
        );
    }

    #[test]
    fn diagnostic_fingerprint_distinguishes_nonce_and_fee_changes() {
        let from: Address = "0x000000000000000000000000000000000000b001"
            .parse()
            .unwrap();
        let to: Address = "0x000000000000000000000000000000000000b002"
            .parse()
            .unwrap();
        let mut first = TransactionRequest::default()
            .from(from)
            .to(to)
            .input(TransactionInput::new(Bytes::from_static(&[1, 2, 3, 4])))
            .value(U256::ZERO)
            .nonce(7)
            .gas_limit(300_000)
            .max_fee_per_gas(42)
            .max_priority_fee_per_gas(3);
        first.chain_id = Some(1);

        let mut changed_nonce = first.clone();
        changed_nonce.nonce = Some(8);
        let mut changed_fee = first.clone();
        changed_fee.max_fee_per_gas = Some(43);

        let fingerprint = diagnostic_request_fingerprint(&first);
        assert_eq!(fingerprint, diagnostic_request_fingerprint(&first));
        assert_ne!(fingerprint, diagnostic_request_fingerprint(&changed_nonce));
        assert_ne!(fingerprint, diagnostic_request_fingerprint(&changed_fee));
    }

    #[test]
    fn trace_state_diff_normalization_is_order_independent_and_detects_mismatch() {
        let first = serde_json::json!({"stateDiff": {
            "0x000000000000000000000000000000000000b001": {
                "balance": {"*": {"from": "0x01", "to": "0x02"}},
                "nonce": {"*": {"from": "0x0", "to": "0x1"}},
                "code": {"*": {"from": "0x", "to": "0x6000"}},
                "storage": {
                    "0x1111111111111111111111111111111111111111111111111111111111111111": {"*": {"from": "0x0", "to": "0x05"}}
                }
            }
        }});
        let reordered = serde_json::json!({"stateDiff": {
            "0x000000000000000000000000000000000000b001": {
                "storage": {
                    "0x1111111111111111111111111111111111111111111111111111111111111111": {"*": {"to": "0x5", "from": "0x00"}}
                },
                "code": {"*": {"to": "0x6000", "from": "0x"}},
                "nonce": {"*": {"to": "0x01", "from": "0x00"}},
                "balance": {"*": {"to": "0x2", "from": "0x1"}}
            }
        }});

        let normalized_first = normalize_trace_state_diff(&first).unwrap();
        let normalized_reordered = normalize_trace_state_diff(&reordered).unwrap();
        assert_eq!(normalized_first, normalized_reordered);
        assert_eq!(compare_normalized_state_diffs(&normalized_first, &normalized_reordered).0, "match");

        let mut changed = normalized_reordered;
        changed.insert(
            "0x000000000000000000000000000000000000b001.balance".to_string(),
            ("0x1".to_string(), "0x3".to_string()),
        );
        assert_eq!(compare_normalized_state_diffs(&normalized_first, &changed).0, "mismatch");
    }

    #[test]
    fn trace_state_diff_reports_unsupported_and_malformed_responses() {
        assert_eq!(classify_trace_call_error("RPC method not found: trace_call"), "trace_call_unsupported");
        assert_eq!(classify_trace_call_error("request timed out"), "trace_call_timeout");
        assert_eq!(normalize_trace_state_diff(&serde_json::json!({"result": {}})).unwrap_err(), "state_diff_missing");
        assert_eq!(normalize_trace_state_diff(&serde_json::json!({"stateDiff": []})).unwrap_err(), "state_diff_not_object");
        assert_eq!(
            normalize_trace_state_diff(&serde_json::json!({"stateDiff": {
                "0x000000000000000000000000000000000000b001": {
                    "balance": {"*": {"from": "0xnot-hex", "to": "0x1"}}
                }
            }})).unwrap_err(),
            "invalid_quantity"
        );
    }

    #[test]
    fn legacy_state_changes_before_after_matches_current_state_diff() {
        let state_diff = serde_json::json!({"stateDiff": {
            "0x000000000000000000000000000000000000b001": {
                "balance": {"*": {"from": "0x01", "to": "0x02"}},
                "nonce": {"*": {"from": "0x0", "to": "0x1"}},
                "code": {"*": {"from": "0x", "to": "0x6000"}},
                "storage": {
                    "0x1111111111111111111111111111111111111111111111111111111111111111": {
                        "*": {"from": "0x0", "to": "0x05"}
                    }
                }
            }
        }});
        let legacy_state_changes = serde_json::json!({"stateChanges": {
            "0x000000000000000000000000000000000000b001": {
                "balance": {"before": "0x1", "after": "0x2"},
                "nonce": {"before": "0x0", "after": "0x1"},
                "code": {"before": "0x", "after": "0x6000"},
                "storage": {
                    "0x1111111111111111111111111111111111111111111111111111111111111111": {
                        "before": "0x0", "after": "0x5"
                    }
                }
            }
        }});

        let current = normalize_trace_state_diff(&state_diff).unwrap();
        let legacy = normalize_trace_state_diff(&legacy_state_changes).unwrap();
        assert_eq!(current, legacy);
        assert_eq!(compare_normalized_state_diffs(&current, &legacy).0, "match");
    }

    #[test]
    fn trace_call_block_hash_is_serialized_as_a_string() {
        let hash = B256::from([0x5a; 32]);
        let parameter = trace_call_block_hash_param(hash);
        assert_eq!(parameter, format!("{hash:#x}"));
        assert_eq!(serde_json::to_string(&parameter).unwrap(), format!("\"{hash:#x}\""));
    }
}
