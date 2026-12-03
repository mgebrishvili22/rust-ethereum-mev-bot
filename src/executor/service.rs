use super::{
    bundle::Bundle, nonce::NonceManager, relays::MultiRelayBroadcaster, signer::LocalSigner,
    tx_builder::TxBuilder, ultra_encoder::UltraContractEncoder, bundle_tracker::{BundleMetadata, BundleTracker},
    slippage_guard::SlippageGuard, gas_cache::GasEstimationCache,
    validation_cache::ValidationCache, opportunity_journal::{OpportunityJournal, OpportunityJournalRecord},
};
use crate::config::Config;
use crate::simulator::RevmSimulator;
use crate::simulator::sim_cache::{SimulationCache, CachedSimResult};
use crate::simulator::PendingTxPool;
use crate::state::State;
use alloy::primitives::{address, Address, B256, Bytes, TxHash, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::transports::http::{Client, Http};
use revm::primitives::hardfork::SpecId;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, error, info, warn};

const SWAP_FAILED_SELECTOR_HEX: &str = "0x81ceff30";
const MAX_TRACE_TARGETS: usize = 32;
const MAX_TRACE_CALLDATA_BYTES: usize = 16 * 1024;

pub struct ExecutorService {
    retry_queue: Arc<super::retry_queue::BundleRetryQueue>,
    bundle_tracker: Arc<BundleTracker>,
    tx_builder: TxBuilder,
    /// V69 Fix B: pool of executor sub-accounts. round-robin selected per
    /// opportunity so concurrent bundles never share a nonce queue. Single key
    /// fallback (Vec of length 1) preserves prior behaviour.
    signers: Vec<LocalSigner>,
    next_signer_idx: AtomicUsize,
    broadcaster: MultiRelayBroadcaster,
    nonce_manager: Arc<NonceManager>,
    config: Config,
    contract_address: Address,
    provider: Arc<RootProvider>,
    simulator: RevmSimulator,
    slippage_guard: SlippageGuard,
    pending_pool: Arc<PendingTxPool>,
    sim_cache: Arc<SimulationCache>,
    state: Arc<State>,
    pub gas_cache: Arc<GasEstimationCache>,
    validation_cache: Arc<ValidationCache>,
    usd_oracle: Arc<crate::pricing::oracle::UsdOracle>,
    bidding_manager: Arc<super::bidding::AdaptiveBiddingManager>,
}


/// Decode known contract revert data into human-readable string
fn decode_contract_revert(data: &[u8]) -> String {
    if data.len() < 4 {
        return format!("empty_revert({} bytes)", data.len());
    }
    let sel = &data[..4];
    match sel {
        // Error(string) - standard require() revert
        [0x08, 0xc3, 0x79, 0xa0] if data.len() >= 68 => {
            // ABI for Error(string):
            // [4 selector][32 offset][32 strlen][N bytes string][padding]
            let len_word = &data[36..68];
            // Keep parsing robust even when upper bytes are non-zero/garbled.
            let str_len = len_word
                .iter()
                .skip(24)
                .fold(0usize, |acc, b| (acc << 8) | (*b as usize));
            if str_len == 0 {
                return "require(<decode_error>)".to_string();
            }
            let start = 68usize;
            if start >= data.len() {
                return "require(<decode_error>)".to_string();
            }
            let end = start.saturating_add(str_len).min(data.len());
            if end <= start {
                return "require(<decode_error>)".to_string();
            }
            let mut s = String::from_utf8_lossy(&data[start..end]).to_string();
            if let Some(zero_idx) = s.find('\0') {
                s.truncate(zero_idx);
            }
            let s = s.trim().to_string();
            if s.is_empty() {
                "require(<decode_error>)".to_string()
            } else {
                format!("require(\"{}\")", s)
            }
        }
        // Panic(uint256) - assert/overflow
        [0x4e, 0x48, 0x7b, 0x71] if data.len() >= 36 => {
            let code = data[35]; // last byte of uint256
            let panic_name = match code {
                0x01 => "assert_fail",
                0x11 => "overflow",
                0x12 => "div_by_zero",
                0x21 => "enum_cast",
                0x22 => "storage_encoding",
                0x31 => "pop_empty",
                0x32 => "oob_index",
                0x41 => "oom",
                0x51 => "uninit_fn",
                _ => "unknown_panic",
            };
            format!("Panic(0x{:02x}={})", code, panic_name)
        }
        // CallFailed() - 0x3204506f from optimized contract assembly
        [0x32, 0x04, 0x50, 0x6f] => "CallFailed() - subcall failed in optimized executor".to_string(),
        // SwapFailed() - real keccak256("SwapFailed()") = 0x81ceff30
        [0x81, 0xce, 0xff, 0x30] => "SwapFailed() - swap subcall reverted (stale reserves/slippage)".to_string(),
        // TransferFailed()
        [0xa9, 0x05, 0x9c, 0xbb] => "TransferFailed() - ERC20 transfer failed".to_string(),
        // FlashLoanRepaymentFailed()
        [0x73, 0x3e, 0x42, 0x95] => "FlashLoanRepaymentFailed()".to_string(),
        // InsufficientRepayment()
        [0x11, 0x0f, 0xd5, 0x04] => "InsufficientRepayment() - final balance below flash repayment".to_string(),
        // V4UnlockFailed() - V2 NEW
        [0x87, 0x33, 0xa7, 0x48] => "V4UnlockFailed() - V4 PoolManager unlock/callback failed".to_string(),
        // LiquidationFailed() - V2 NEW
        [0x35, 0x6e, 0x8e, 0x23] => "LiquidationFailed() - Aave/Compound liquidation reverted".to_string(),
        // Unauthorized()
        [0x82, 0xb4, 0x29, 0x00] => "Unauthorized() - not owner".to_string(),
        _ => format!("sel=0x{:02x}{:02x}{:02x}{:02x}({}bytes)", sel[0], sel[1], sel[2], sel[3], data.len()),
    }
}

fn error_is_wrapped_swap_failure(error_text: &str, decoded: &str) -> bool {
    error_text.contains("SwapFailed()")
        || decoded.contains("SwapFailed()")
        || error_text.to_ascii_lowercase().contains(SWAP_FAILED_SELECTOR_HEX)
        || decoded.to_ascii_lowercase().contains(SWAP_FAILED_SELECTOR_HEX)
}

fn classify_trace_rpc_error(error_text: &str, rpc_code: Option<i64>) -> &'static str {
    let error_text = error_text.to_ascii_lowercase();
    if error_text.contains("insufficient funds") || error_text.contains("insufficient balance") {
        "insufficient_funds"
    } else if error_text.contains("out of gas")
        || error_text.contains("out-of-gas")
        || error_text.contains("gas exhausted")
    {
        "out_of_gas"
    } else if error_text.contains("tracer not available")
        || error_text.contains("tracer unavailable")
        || error_text.contains("tracer not found")
        || error_text.contains("unknown tracer")
        || error_text.contains("unsupported tracer")
        || (error_text.contains("tracer") && error_text.contains("not supported"))
        || error_text.contains("tracing is disabled")
        || error_text.contains("tracing disabled")
        || error_text.contains("tracing is not enabled")
        || error_text.contains("tracing not supported")
        || error_text.contains("tracing unsupported")
        || error_text.contains("trace api is disabled")
        || error_text.contains("trace api disabled")
        || error_text.contains("trace is disabled")
        || error_text.contains("trace not supported")
        || error_text.contains("trace unsupported")
    {
        "tracer_unavailable"
    } else if error_text.contains("missing trie")
        || error_text.contains("missing state")
        || error_text.contains("state unavailable")
        || error_text.contains("state is unavailable")
        || error_text.contains("state is not available")
        || error_text.contains("historical state unavailable")
        || error_text.contains("historical state is not available")
        || error_text.contains("pruned state")
    {
        "state_unavailable"
    } else if error_text.contains("unknown block")
        || error_text.contains("unknown header")
        || error_text.contains("header not found")
        || error_text.contains("block not found")
        || error_text.contains("block unavailable")
        || error_text.contains("block is not available")
        || error_text.contains("header unavailable")
    {
        "block_unavailable"
    } else if error_text.contains("execution reverted")
        || error_text.contains("vm execution error: revert")
        || error_text.contains("vm exception while processing transaction: revert")
    {
        "execution_reverted"
    } else if error_text.contains("internal server error")
        || error_text.contains("node internal error")
        || error_text.contains("internal error")
    {
        "node_internal_error"
    } else if error_text.contains("fee too low")
        || error_text.contains("underpriced")
        || error_text.contains("max fee per gas less than block base fee")
        || error_text.contains("fee cap less than block base fee")
    {
        "fee_too_low"
    } else if error_text.contains("exceeds block gas limit")
        || error_text.contains("gas limit exceeded")
        || error_text.contains("gas required exceeds allowance")
        || error_text.contains("intrinsic gas too low")
    {
        "gas_limit_rejected"
    } else if rpc_code == Some(-32602)
        || error_text.contains("invalid params")
        || error_text.contains("invalid parameter")
    {
        "invalid_params"
    } else if rpc_code == Some(-32601)
        || error_text.contains("method not found")
        || error_text.contains("method not supported")
    {
        "method_unavailable"
    } else if error_text.contains("unauthorized")
        || error_text.contains("forbidden")
        || error_text.contains("http 401")
        || error_text.contains("http 403")
    {
        "access_denied"
    } else if rpc_code == Some(-32600) || error_text.contains("invalid request") {
        "request_rejected"
    } else if error_text.contains("429") || error_text.contains("rate limit") {
        "rate_limited"
    } else {
        "provider_error"
    }
}

fn trace_rpc_error_code(error: &alloy::transports::TransportError) -> Option<i64> {
    match error {
        alloy::transports::RpcError::ErrorResp(error_response) => Some(error_response.code),
        _ => None,
    }
}

fn collect_executor_trace_failures(
    trace: &serde_json::Value,
    depth: usize,
    failures: &mut Vec<(usize, Address, String)>,
) {
    let Some(object) = trace.as_object() else {
        return;
    };
    let error = object
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let reason = object
        .get("revertReason")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();

    if (!error.is_empty() || !reason.is_empty()) && failures.len() < 24 {
        if let Some(target) = object
            .get("to")
            .and_then(serde_json::Value::as_str)
            .and_then(|value| value.parse::<Address>().ok())
        {
            let output = object
                .get("output")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let decoded_output = output
                .strip_prefix("0x")
                .and_then(|hex_data| hex::decode(hex_data).ok())
                .map(|bytes| decode_contract_revert(&bytes))
                .unwrap_or_default();
            failures.push((
                depth,
                target,
                format!("error={} reason={} decoded_output={}", error, reason, decoded_output),
            ));
        }
    }

    if let Some(calls) = object
        .get("calls")
        .and_then(serde_json::Value::as_array)
    {
        for child in calls {
            collect_executor_trace_failures(child, depth + 1, failures);
            if failures.len() >= 24 {
                break;
            }
        }
    }
}


/// Find the actual V2 pair addresses used by an execution plan. For helper-routed
/// V2 swaps, the pair is encoded as an argument and is not itself a call target.
fn helper_v2_pair_from_calldata(
    target: Address,
    payload: &[u8],
    helper: Address,
) -> Option<Address> {
    let selector = alloy::primitives::keccak256(b"v2SwapAllBalance(address,address,address)");
    if target != helper || payload.len() < 68 || payload[..4] != selector[..4] {
        return None;
    }
    // ABI layout: selector, tokenIn word, pair word, recipient word.
    Some(Address::from_slice(&payload[48..68]))
}

fn execution_v2_pools(state: &State, targets: &[Address], payloads: &[Bytes]) -> Vec<Address> {
    let helper = super::swap_encoder::arb_helper_address();
    let mut candidates = targets.to_vec();

    for (target, payload) in targets.iter().zip(payloads.iter()) {
        if let Some(pair) = helper_v2_pair_from_calldata(*target, payload, helper) {
            candidates.push(pair);
        }
    }

    let mut pools = Vec::new();
    for address in candidates {
        let Some(pool) = state.get_pool(&address) else {
            continue;
        };
        if matches!(&pool.variant, crate::state::pool::PoolVariant::UniswapV2(_))
            && !pools.contains(&pool.address)
        {
            pools.push(pool.address);
        }
    }
    pools
}

async fn validate_execution_v2_factories(
    provider: &RootProvider,
    state: &State,
    pools: &[Address],
) -> Result<(), String> {
    const FACTORY_SELECTOR: &[u8; 4] = &[0xc4, 0x5a, 0x01, 0x55];

    for pool in pools {
        let request = alloy::rpc::types::TransactionRequest::default()
            .to(*pool)
            .input(alloy::rpc::types::TransactionInput::new(Bytes::from_static(
                FACTORY_SELECTOR,
            )));
        let output = provider
            .call(request)
            .await
            .map_err(|error| format!("v2 factory lookup failed for {pool}: {error}"))?;
        if output.len() < 32 {
            return Err(format!("v2 factory lookup returned short output for {pool}"));
        }
        let factory = Address::from_slice(&output[12..32]);
        let Some(expected_fee) = crate::state::pool::supported_v2_factory_fee(factory) else {
            warn!(
                "[V2-FACTORY-GUARD] rejecting pool={} factory={} reason=unsupported_constant_product_factory",
                pool, factory
            );
            return Err(format!(
                "unsupported V2 factory {factory} for pool {pool}"
            ));
        };
        let Some(pool_state) = state.get_pool(pool) else {
            return Err(format!("V2 pool {pool} disappeared from state during factory validation"));
        };
        let crate::state::pool::PoolVariant::UniswapV2(v2) = pool_state.variant else {
            return Err(format!("pool {pool} is no longer classified as Uniswap V2"));
        };
        if v2.fee != expected_fee {
            warn!(
                "[V2-FACTORY-GUARD] rejecting pool={} factory={} stored_fee_bps={} expected_fee_bps={} reason=fee_metadata_mismatch",
                pool, factory, v2.fee, expected_fee
            );
            return Err(format!(
                "V2 fee metadata mismatch for pool {pool}: stored={} expected={}",
                v2.fee, expected_fee
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod route_pool_tests {
    use super::{
        classify_trace_rpc_error, collect_executor_trace_failures, error_is_wrapped_swap_failure,
        helper_v2_pair_from_calldata, mevshare_simulation_journal_record, trace_rpc_error_code,
        ExecutorService,
    };
    use alloy::primitives::{keccak256, Address, B256};

    #[test]
    fn helper_v2_pair_is_decoded_from_abi_argument() {
        let helper: Address = "0x000000000000000000000000000000000000b001"
            .parse()
            .unwrap();
        let pair: Address = "0x000000000000000000000000000000000000b002"
            .parse()
            .unwrap();
        let selector = keccak256(b"v2SwapAllBalance(address,address,address)");
        let mut calldata = vec![0u8; 100];
        calldata[..4].copy_from_slice(&selector[..4]);
        calldata[48..68].copy_from_slice(pair.as_slice());

        assert_eq!(helper_v2_pair_from_calldata(helper, &calldata, helper), Some(pair));
        assert_eq!(helper_v2_pair_from_calldata(pair, &calldata, helper), None);
    }

    #[test]
    fn wrapped_swap_failure_is_recognized_by_name_or_selector() {
        assert!(error_is_wrapped_swap_failure("SwapFailed()", ""));
        assert!(error_is_wrapped_swap_failure("revert data=0x81CEFF30", ""));
        assert!(!error_is_wrapped_swap_failure("TransferFailed()", ""));
    }

    #[test]
    fn trace_rpc_method_not_found_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("method not found", Some(-32601)),
            "method_unavailable"
        );
    }

    #[test]
    fn trace_rpc_access_denied_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("HTTP 403 forbidden", None),
            "access_denied"
        );
    }

    #[test]
    fn trace_rpc_invalid_request_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("invalid request", Some(-32600)),
            "request_rejected"
        );
    }

    #[test]
    fn trace_rpc_rate_limit_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("HTTP 429: too many requests", None),
            "rate_limited"
        );
    }

    #[test]
    fn trace_rpc_unknown_error_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("upstream node failed unexpectedly", None),
            "provider_error"
        );
    }

    #[test]
    fn trace_rpc_insufficient_funds_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("insufficient funds for gas", Some(-32000)),
            "insufficient_funds"
        );
    }

    #[test]
    fn trace_rpc_execution_revert_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("execution reverted", Some(-32000)),
            "execution_reverted"
        );
    }

    #[test]
    fn trace_rpc_node_internal_error_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("internal server error", Some(-32000)),
            "node_internal_error"
        );
    }

    #[test]
    fn trace_rpc_missing_trie_has_a_stable_state_class() {
        assert_eq!(
            classify_trace_rpc_error("missing trie node", Some(-32000)),
            "state_unavailable"
        );
    }

    #[test]
    fn trace_rpc_unknown_header_has_a_stable_block_class() {
        assert_eq!(
            classify_trace_rpc_error("unknown header", Some(-32000)),
            "block_unavailable"
        );
    }

    #[test]
    fn trace_rpc_disabled_tracing_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("tracing is disabled", Some(-32000)),
            "tracer_unavailable"
        );
        assert_eq!(
            classify_trace_rpc_error("trace unsupported", Some(-32000)),
            "tracer_unavailable"
        );
    }

    #[test]
    fn trace_rpc_out_of_gas_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("out of gas", Some(-32000)),
            "out_of_gas"
        );
    }

    #[test]
    fn trace_rpc_invalid_params_code_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("invalid input", Some(-32602)),
            "invalid_params"
        );
    }

    #[test]
    fn trace_rpc_unavailable_tracer_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("tracer 'callTracer' is not supported", Some(-32602)),
            "tracer_unavailable"
        );
        assert_eq!(
            classify_trace_rpc_error("tracer is not supported", Some(-32602)),
            "tracer_unavailable"
        );
    }

    #[test]
    fn trace_rpc_fee_too_low_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("max fee per gas less than block base fee", Some(-32000)),
            "fee_too_low"
        );
    }

    #[test]
    fn trace_rpc_gas_limit_rejected_has_a_stable_class() {
        assert_eq!(
            classify_trace_rpc_error("exceeds block gas limit", Some(-32000)),
            "gas_limit_rejected"
        );
    }

    #[test]
    fn trace_rpc_code_is_emitted_only_for_error_responses() {
        let parse_error = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        let rpc_error: alloy::transports::TransportError =
            alloy::transports::RpcError::deser_err(
                parse_error,
                r#"{"code":-32000,"message":"test"}"#,
            );
        let non_rpc_error: alloy::transports::TransportError =
            alloy::transports::RpcError::NullResp;

        assert_eq!(trace_rpc_error_code(&rpc_error), Some(-32000));
        assert_eq!(trace_rpc_error_code(&non_rpc_error), None);
    }

    #[test]
    fn call_trace_reports_the_nested_reverting_pool() {
        let executor: Address = "0x000000000000000000000000000000000000b001"
            .parse()
            .unwrap();
        let pair: Address = "0x000000000000000000000000000000000000b002"
            .parse()
            .unwrap();
        let trace = serde_json::json!({
            "to": executor,
            "error": "execution reverted",
            "calls": [{
                "to": pair,
                "error": "execution reverted",
                "revertReason": "UniswapV2: K"
            }]
        });
        let mut failures = Vec::new();

        collect_executor_trace_failures(&trace, 0, &mut failures);

        assert_eq!(failures.len(), 2);
        assert_eq!(failures[1].0, 1);
        assert_eq!(failures[1].1, pair);
        assert!(failures[1].2.contains("UniswapV2: K"));
    }

    #[test]
    fn contract_floor_is_retained_profit_while_gross_gate_covers_costs_and_bribe() {
        let gas_cost = alloy::primitives::U256::from(100u64);
        let retained_floor = alloy::primitives::U256::from(50u64);
        let gross_gate = ExecutorService::required_gross_profit_eth(
            gas_cost,
            retained_floor,
            50,
        );

        assert_eq!(ExecutorService::contract_retained_profit_floor_eth(retained_floor), retained_floor);
        assert_eq!(gross_gate, alloy::primitives::U256::from(300u64));
        assert!(gross_gate > retained_floor);
    }

    #[test]
    fn mevshare_simulation_record_carries_lifecycle_and_response_correlation() {
        let opportunity_id = B256::from([0x11; 32]);
        let scan_id = B256::from([0x22; 32]);
        let parent_hash = B256::from([0x33; 32]);
        let victim_hash = B256::from([0x44; 32]);
        let tx_hash = B256::from([0x55; 32]);
        let calldata_hash = B256::from([0x66; 32]);
        let result_hash = B256::from([0x77; 32]);
        let record = mevshare_simulation_journal_record(
            "passed_live_submission_disabled",
            "live_submission_disabled",
            opportunity_id,
            scan_id,
            Some(100),
            Some(parent_hash),
            victim_hash,
            "hint-1",
            101,
            "test-strategy",
            tx_hash,
            calldata_hash,
            Some(7),
            Some("response-7".to_string()),
            Some(result_hash),
            42,
        );

        let row = serde_json::to_value(record).unwrap();
        assert_eq!(row["stage"], "relay_simulation");
        assert_eq!(row["outcome"], "passed_live_submission_disabled");
        assert_eq!(row["opportunity_id"], format!("{opportunity_id:#x}"));
        assert_eq!(row["scan_id"], format!("{scan_id:#x}"));
        assert_eq!(row["parent_block"], 100);
        assert_eq!(row["parent_hash"], format!("{parent_hash:#x}"));
        assert_eq!(row["victim_tx_hash"], format!("{victim_hash:#x}"));
        assert_eq!(row["hint_reference"], "hint-1");
        assert_eq!(row["target_block"], 101);
        assert_eq!(row["strategy"], "test-strategy");
        assert_eq!(row["tx_hash"], format!("{tx_hash:#x}"));
        assert_eq!(row["calldata_hash"], format!("{calldata_hash:#x}"));
        assert_eq!(row["metrics"]["simulation_request_id"], "7");
        assert_eq!(row["metrics"]["simulation_response_id"], "response-7");
        assert_eq!(row["metrics"]["simulation_result_hash"], format!("{result_hash:#x}"));
        assert_eq!(row["metrics"]["simulation_rpc_ms"], 42);
        assert!(row["metrics"].get("result").is_none());
    }
}


fn mevshare_simulation_journal_record(
    outcome: &str,
    reason: &str,
    opportunity_id: B256,
    scan_id: B256,
    parent_block: Option<u64>,
    parent_hash: Option<B256>,
    victim_hash: TxHash,
    hint_reference: &str,
    target_block: u64,
    strategy: &str,
    tx_hash: TxHash,
    calldata_hash: B256,
    simulation_request_id: Option<u64>,
    simulation_response_id: Option<String>,
    simulation_result_hash: Option<B256>,
    simulation_rpc_ms: u64,
) -> OpportunityJournalRecord {
    let mut record = OpportunityJournalRecord::new("relay_simulation", outcome);
    record.reason = Some(reason.to_string());
    record.scan_id = Some(format!("{scan_id:#x}"));
    record.opportunity_id = Some(format!("{opportunity_id:#x}"));
    record.parent_block = parent_block;
    record.parent_hash = parent_hash.map(|hash| format!("{hash:#x}"));
    record.victim_tx_hash = Some(format!("{victim_hash:#x}"));
    record.hint_reference = Some(hint_reference.to_string());
    record.target_block = Some(target_block);
    record.strategy = Some(strategy.to_string());
    record.tx_hash = Some(format!("{tx_hash:#x}"));
    record.calldata_hash = Some(format!("{calldata_hash:#x}"));
    record.metrics = Some(serde_json::json!({
        "relay": "mev_share",
        "simulation_request_id": simulation_request_id.map(|id| id.to_string()),
        "simulation_response_id": simulation_response_id,
        "simulation_result_hash": simulation_result_hash.map(|hash| format!("{hash:#x}")),
        "simulation_rpc_ms": simulation_rpc_ms,
    }));
    record
}

async fn persist_mevshare_simulation_record(
    journal: OpportunityJournal,
    record: OpportunityJournalRecord,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || journal.record_durable(record))
        .await
        .map_err(|error| format!("journal writer task failed: {error}"))?
        .map_err(|error| format!("journal persistence failed: {error}"))
}

impl ExecutorService {
    pub fn new(
        provider: Arc<RootProvider>,
        signers: Vec<LocalSigner>,
        broadcaster: MultiRelayBroadcaster,
        config: Config,
        retry_queue: Arc<super::retry_queue::BundleRetryQueue>,
        bundle_tracker: Arc<BundleTracker>,
        state: Arc<State>,
        pending_pool: Arc<PendingTxPool>,
        usd_oracle: Arc<crate::pricing::oracle::UsdOracle>,
        bidding_manager: Arc<super::bidding::AdaptiveBiddingManager>,
        fork_state_cache: Arc<crate::simulator::fork_db::ForkStateReadCache>,
    ) -> Self {
        assert!(!signers.is_empty(), "ExecutorService requires at least one signer");
        let initial_block = state.latest_block.load(Ordering::Relaxed);
        let simulator = RevmSimulator::new_with_shared_cache(
            provider.clone(),
            initial_block,
            fork_state_cache,
        );
        let nonce_manager = Arc::new(NonceManager::new(provider.clone()));
        let tx_builder = TxBuilder::new(
            provider.clone(),
            nonce_manager.clone(),
            config.node.chain_id,
        );
        let slippage_guard = SlippageGuard::new(state.clone(), 500, false, provider.clone()); // 5% max slippage tolerance

        let contract_address = config
            .executor
            .contract_address
            .parse::<Address>()
            .unwrap_or_else(|e| {
                panic!(
                    "FATAL: Invalid contract address in config: {}. Check your config.toml",
                    e
                )
            });

        Self {
            retry_queue,
            bundle_tracker,
            tx_builder,
            signers,
            next_signer_idx: AtomicUsize::new(0),
            broadcaster,
            nonce_manager,
            config,
            contract_address,
            provider,
            simulator,
            slippage_guard,
            sim_cache: Arc::new(SimulationCache::new()),
            pending_pool,
            state,
            gas_cache: Arc::new(GasEstimationCache::new()),
            validation_cache: Arc::new(ValidationCache::new()),
            usd_oracle,
            bidding_manager,
        }
    }

    /// V69 Fix B: round-robin pick a signer. Caller MUST bind the result locally
    /// at the top of each execute path and use the same binding throughout
    /// — never re-call this within a single bundle, or two tx in the same
    /// bundle would be signed by different keys (nonce mismatch).
    pub fn pick_signer(&self) -> &LocalSigner {
        let n = self.signers.len();
        if n == 1 { return &self.signers[0]; }
        let idx = self.next_signer_idx.fetch_add(1, Ordering::Relaxed) % n;
        &self.signers[idx]
    }

    /// MEV-Share Stage 2: build a signed flash-arb backrun and submit it as an
    /// `mev_sendBundle` whose body is `[{hash: victim}, {tx: our_signed}]`. Because the
    /// relay executes our tx RIGHT AFTER the hinted victim tx, it runs against the victim's
    /// real post-swap state — so this channel is latency-immune by construction (no staleness
    /// race against the head). The main.rs handler honors the opt-out
    /// `ENABLE_MEVSHARE_BUNDLE` flag; dry-run and the global live-submission gate
    /// still control whether the signed bundle is sent. Failure is logged.
    pub async fn submit_mevshare_backrun(
        &self,
        hint_hash: TxHash,
        hint_observed_at: Instant,
        strategy: &str,
        flash_provider: Option<String>,
        flash_token: Address,
        flash_amount: U256,
        targets: Vec<Address>,
        payloads: Vec<Bytes>,
        values: Vec<U256>,
        token_path: Vec<Address>,
        min_profit: U256,
        bribe_pct: u8,
        target_block: u64,
        current_base_fee: u128,
        dry_run: bool,
        learning_metadata: Option<BundleMetadata>,
        journal: OpportunityJournal,
        opportunity_id: B256,
        scan_id: B256,
        candidate_parent_block: Option<u64>,
        candidate_parent_hash: Option<B256>,
        hint_reference: String,
    ) -> Result<Option<TxHash>, String> {
        use super::flashloan_router::{FlashLoanRouter, FlashKind};

        let privacy = crate::collector::mev_share::MevSharePrivacy::from_env()
            .map_err(|error| format!("invalid MEV-Share builder routing: {}", error))?;
        let signer = self.pick_signer();
        let sender = signer.address();

        if targets.iter().any(|t| *t == address!("000000000004444c5dc75cB358380D2e3dE08A90")) {
            return Err("V4 swap routes are not executable by the current flash-loan contract".to_string());
        }
        if min_profit.is_zero() {
            return Err("opportunity has no positive ETH-denominated profit estimate".to_string());
        }
        let max_sane_profit_eth = Self::env_f64("MAX_SANE_PROFIT_ETH", 10.0, 0.01, 1_000.0);
        if min_profit > U256::from((max_sane_profit_eth * 1e18) as u128) {
            return Err(format!("{} profit estimate exceeds MAX_SANE_PROFIT_ETH={:.2}", strategy, max_sane_profit_eth));
        }

        let v2_mode = Self::use_v2_contract();
        let flash_kind = match flash_provider.as_deref() {
            Some(name) => FlashKind::try_from_provider_name(name)
                .ok_or_else(|| format!("unknown flash provider: {}", name))?,
            None => FlashKind::Balancer,
        };
        if !v2_mode && !flash_kind.supported_by_v1() {
            return Err(format!(
                "flash provider {:?} requires the V2 executor contract",
                flash_provider.as_deref().unwrap_or("unknown")
            ));
        }
        if !v2_mode && flash_token != super::flashloan_router::WETH {
            return Err("the configured V1 contract only measures ETH/WETH profit; token-denominated flash loans require the V2 deployment".to_string());
        }
        let mut contract_bribe_pct = if v2_mode && flash_token == super::flashloan_router::WETH {
            bribe_pct.min(Self::max_builder_bribe_pct())
        } else {
            0
        };
        let latest_block = self.state.latest_block.load(Ordering::Relaxed);
        let target_block = target_block.max(latest_block.saturating_add(1));
        let parent_block = target_block.saturating_sub(1);
        self.gas_sanity_check(current_base_fee).await?;
        let projected_base_fee = Self::next_block_base_fee_bound(current_base_fee);
        let global_fee_cap = (self.config.executor.max_gas_price as u128)
            .saturating_mul(1_000_000_000);
        let priority_headroom = global_fee_cap.saturating_sub(projected_base_fee)
            / 1_000_000_000;
        let priority_floor_gwei = Self::env_u128(
            "MEVSHARE_PRIORITY_GWEI",
            (self.config.executor.priority_fee as u128).max(1),
        ).clamp(1, 50);
        let priority_cap_gwei = Self::env_u128("MEVSHARE_PRIORITY_MAX_GWEI", 20)
            .clamp(priority_floor_gwei, 50)
            .min(priority_headroom);
        if priority_cap_gwei < priority_floor_gwei {
            return Err("no priority-fee headroom remains under MAX_GAS_PRICE for the next block".to_string());
        }
        let gas_estimate = (300_000u64.saturating_add((targets.len() as u64).saturating_mul(180_000)))
            .clamp(300_000, 1_500_000);
        let gas_limit = gas_estimate.saturating_mul(125) / 100;
        let keep_wei = self.minimum_net_profit_eth_wei()?;
        let base_gas_cost_wei = U256::from(gas_estimate)
            .saturating_mul(U256::from(projected_base_fee));
        let available_bid_wei = min_profit
            .saturating_sub(base_gas_cost_wei)
            .saturating_sub(keep_wei);
        let margin_bid_pct = Self::margin_based_bribe_pct(min_profit, base_gas_cost_wei);
        let margin_bid_gwei = if gas_estimate == 0 {
            0
        } else {
            Self::u256_to_u128_saturating(
                available_bid_wei
                    .saturating_mul(U256::from(margin_bid_pct))
                    / U256::from(100u64)
                    / U256::from(gas_estimate)
                    / U256::from(1_000_000_000u64),
            )
        };
        // WETH routes already pay the builder through the contract. Other borrow
        // tokens use a priority bid sized from the modeled surplus, with an
        // operator-set ceiling and the same retained-profit gate below.
        let target_priority_gwei = if contract_bribe_pct > 0 {
            priority_floor_gwei
        } else {
            margin_bid_gwei.max(priority_floor_gwei)
        };
        let max_priority = target_priority_gwei
            .min(priority_cap_gwei)
            .saturating_mul(1_000_000_000);
        let max_fee = projected_base_fee.saturating_add(max_priority).min(global_fee_cap);
        let gas_price_bound = projected_base_fee.saturating_add(max_priority).min(max_fee);
        let gas_cost_wei = U256::from(gas_estimate)
            .saturating_mul(U256::from(gas_price_bound));
        if contract_bribe_pct > 0 {
            contract_bribe_pct = Self::margin_based_bribe_pct(min_profit, gas_cost_wei)
                .min(bribe_pct)
                .min(Self::max_builder_bribe_pct());
        }
        let required_profit_eth = Self::required_gross_profit_eth(gas_cost_wei, keep_wei, contract_bribe_pct);
        if min_profit <= required_profit_eth {
            return Err(format!(
                "{} estimated gross profit {} wei does not cover gas, builder payment, and minimum retained profit {} wei",
                strategy, min_profit, required_profit_eth
            ));
        }
        let contract_min_profit = self.eth_wei_to_token_units(
            Self::contract_retained_profit_floor_eth(keep_wei),
            flash_token,
        )?;
        let payloads_raw: Vec<Vec<u8>> = payloads.iter().map(|p| p.to_vec()).collect();
        let calldata = Bytes::from(FlashLoanRouter::build_flashloan_calldata(
            flash_kind,
            v2_mode,
            flash_token,
            flash_amount,
            targets.clone(),
            payloads_raw,
            values,
            contract_min_profit,
            contract_bribe_pct,
            &token_path,
        ).map_err(|error| error.to_string())?);
        let execution_calldata_hash = alloy::primitives::keccak256(&calldata);

        info!(
            "[MEVSHARE-GATE] {} expected_gross={:.6} ETH required_gross_gate={:.6} ETH contract_retained_floor={} token={} gas_est={} priority_gwei={} direct_bribe_pct={}",
            strategy,
            Self::u256_to_u128_saturating(min_profit) as f64 / 1e18,
            Self::u256_to_u128_saturating(required_profit_eth) as f64 / 1e18,
            contract_min_profit,
            flash_token,
            gas_estimate,
            max_priority / 1_000_000_000,
            contract_bribe_pct,
        );

        let nonce = self
            .nonce_manager
            .reserve_n_nonces(sender, 1)
            .await
            .map_err(|e| format!("nonce reservation failed: {}", e))?;

        let tx_request = self
            .tx_builder
            .build_arbitrage_tx(self.contract_address, calldata, gas_limit, max_fee, max_priority, sender, Some(nonce))
            .await
            .map_err(|e| {
                let nm = self.nonce_manager.clone();
                tokio::spawn(async move { nm.mark_failure(sender).await; });
                format!("build tx failed: {}", e)
            })?;

        let signed = match signer.sign_transaction(tx_request).await {
            Ok(signed) => signed,
            Err(error) => {
                self.nonce_manager.mark_failure(sender).await;
                return Err(format!("signing failed: {}", error));
            }
        };
        let raw_hex = format!("0x{}", hex::encode(signed.as_ref()));
        let tx_hash: TxHash = alloy::primitives::keccak256(signed.as_ref()).into();

        let bundle = crate::collector::mev_share::MevShareBundle {
            version: "v0.1".to_string(),
            inclusion: crate::collector::mev_share::Inclusion {
                block: format!("0x{:x}", target_block),
                max_block: Some(format!("0x{:x}", target_block)),
            },
            body: vec![
                crate::collector::mev_share::BundleItem::MevShareTx {
                    hash: format!("0x{}", hex::encode(hint_hash.as_slice())),
                },
                crate::collector::mev_share::BundleItem::SignedTx { tx: raw_hex, can_revert: false },
            ],
            privacy,
        };

        if dry_run {
            self.nonce_manager.mark_failure(sender).await;
            info!(
                "[SAFE-GATE] MEV-Share candidate prepared; relay_simulation=not_run live_submission_skipped=true dry_run=true target_block={}",
                target_block
            );
            return Ok(None);
        }

        let simulation_started = Instant::now();
        let simulation = crate::collector::mev_share::simulate_mev_share_bundle(
            bundle.clone(), signer.private_key_signer(), parent_block, target_block,
        ).await;
        let simulation_receipt = match simulation {
            Ok(receipt) => {
                info!(
                    "[MEVSHARE-LATENCY] stage=relay_simulation outcome=success hint_to_result_ms={} rpc_ms={} victim=0x{} target={} request_id={} response_id={:?} result_hash={:#x}",
                    hint_observed_at.elapsed().as_millis(),
                    simulation_started.elapsed().as_millis(),
                    hex::encode(hint_hash.as_slice()),
                    target_block,
                    receipt.request_id,
                    receipt.response_id,
                    receipt.result_hash,
                );
                info!("[MEVSHARE-SIM] victim=0x{} target={} request_id={} response_id={:?} result={}",
                    hex::encode(hint_hash.as_slice()), target_block, receipt.request_id, receipt.response_id, receipt.result);
                receipt
            }
            Err(e) => {
                let simulation_rpc_ms = simulation_started
                    .elapsed()
                    .as_millis()
                    .min(u64::MAX as u128) as u64;
                info!(
                    "[MEVSHARE-LATENCY] stage=relay_simulation outcome=rejected hint_to_result_ms={} rpc_ms={} victim=0x{} target={} error={}",
                    hint_observed_at.elapsed().as_millis(),
                    simulation_started.elapsed().as_millis(),
                    hex::encode(hint_hash.as_slice()),
                    target_block,
                    e,
                );
                if !self.live_submission_enabled() {
                    let record = mevshare_simulation_journal_record(
                        "rejected",
                        "relay_simulation_failed",
                        opportunity_id,
                        scan_id,
                        candidate_parent_block.or(Some(parent_block)),
                        candidate_parent_hash,
                        hint_hash,
                        &hint_reference,
                        target_block,
                        strategy,
                        tx_hash,
                        execution_calldata_hash,
                        None,
                        None,
                        None,
                        simulation_rpc_ms,
                    );
                    if let Err(journal_error) =
                        persist_mevshare_simulation_record(journal.clone(), record).await
                    {
                        warn!(
                            "[OPPORTUNITY-JOURNAL] MEV-Share simulation rejection not durable opportunity_id={:#x} error={}",
                            opportunity_id, journal_error
                        );
                    }
                }
                self.nonce_manager.mark_failure(sender).await;
                return Err(format!("victim-ordered MEV-Share simulation rejected: {}", e));
            }
        };

        let simulation_rpc_ms = simulation_started
            .elapsed()
            .as_millis()
            .min(u64::MAX as u128) as u64;
        if !self.live_submission_enabled() {
            self.nonce_manager.mark_failure(sender).await;
            let record = mevshare_simulation_journal_record(
                "passed_live_submission_disabled",
                "live_submission_disabled",
                opportunity_id,
                scan_id,
                candidate_parent_block.or(Some(parent_block)),
                candidate_parent_hash,
                hint_hash,
                &hint_reference,
                target_block,
                strategy,
                tx_hash,
                execution_calldata_hash,
                Some(simulation_receipt.request_id),
                simulation_receipt.response_id.clone(),
                Some(simulation_receipt.result_hash),
                simulation_rpc_ms,
            );
            if let Err(journal_error) =
                persist_mevshare_simulation_record(journal, record).await
            {
                warn!(
                    "[OPPORTUNITY-JOURNAL] MEV-Share simulation result not durable opportunity_id={:#x} error={}",
                    opportunity_id, journal_error
                );
            }
            info!("[SAFE-GATE] MEV-Share victim-ordered simulation passed; live submission skipped dry_run={} live_enabled={}",
                dry_run, self.live_submission_enabled());
            return Ok(None);
        }

        self.bundle_tracker.track(tx_hash, target_block).await;
        if !self.bundle_tracker.set_execution_evidence(
            tx_hash,
            execution_calldata_hash,
            Some(simulation_receipt.request_id.to_string()),
            simulation_receipt.response_id.clone(),
            Some(simulation_receipt.result_hash),
            None,
            None,
            None,
        ).await {
            self.nonce_manager.mark_failure(sender).await;
            return Err("MEV-Share transaction was not available for relay evidence tracking".to_string());
        }
        if let Some(metadata) = learning_metadata {
            self.bundle_tracker.set_metadata(tx_hash, metadata).await;
        }
        let submission_started = Instant::now();
        match crate::collector::mev_share::submit_mev_share_bundle(bundle, signer.private_key_signer()).await {
            Ok(submission_receipt) => {
                self.bundle_tracker.set_execution_evidence(
                    tx_hash,
                    execution_calldata_hash,
                    Some(simulation_receipt.request_id.to_string()),
                    simulation_receipt.response_id.clone(),
                    Some(simulation_receipt.result_hash),
                    Some(submission_receipt.request_id.to_string()),
                    submission_receipt.response_id.clone(),
                    Some(submission_receipt.bundle_hash),
                ).await;
                self.bundle_tracker.mark_broadcasted(tx_hash).await;
                info!(
                    "[MEVSHARE-BUNDLE] {} backrun accepted after 0x{} for block {} request_id={} response_id={:?} bundleHash={:?}",
                    strategy,
                    hex::encode(hint_hash.as_slice()),
                    target_block,
                    submission_receipt.request_id,
                    submission_receipt.response_id,
                    submission_receipt.bundle_hash
                );
                info!(
                    "[MEVSHARE-LATENCY] stage=relay_submission outcome=accepted hint_to_result_ms={} rpc_ms={} target={}",
                    hint_observed_at.elapsed().as_millis(),
                    submission_started.elapsed().as_millis(),
                    target_block,
                );
                Ok(Some(tx_hash))
            }
            Err(e) => {
                info!(
                    "[MEVSHARE-LATENCY] stage=relay_submission outcome=rejected hint_to_result_ms={} rpc_ms={} target={} error={}",
                    hint_observed_at.elapsed().as_millis(),
                    submission_started.elapsed().as_millis(),
                    target_block,
                    e,
                );
                self.bundle_tracker.mark_failed_with_reason(
                    tx_hash,
                    crate::executor::bundle_tracker::BundleFailureKind::BroadcastRejected,
                    e.to_string(),
                ).await;
                let nm = self.nonce_manager.clone();
                tokio::spawn(async move { nm.mark_failure(sender).await; });
                Err(format!("mev_sendBundle rejected: {}", e))
            }
        }
    }

    fn u256_to_u128_saturating(value: U256) -> u128 {
        match value.try_into() {
            Ok(v) => v,
            Err(_) => u128::MAX,
        }
    }

    /// Convert an ETH-denominated value into the borrowed token's raw units.
    /// Only assets with an explicit, trusted price/decimal policy are accepted.
    fn eth_wei_to_token_units(&self, eth_wei: U256, token: Address) -> Result<U256, String> {
        use super::flashloan_router::{DAI, USDC, USDT, WETH};

        if token == WETH {
            return Ok(eth_wei);
        }

        let eth_price = self.usd_oracle.get_eth_price_usd();
        if !eth_price.is_finite() || eth_price <= 0.0 {
            return Err("ETH/USD oracle is unavailable; refusing to guess token denomination".to_string());
        }
        let price_cents = (eth_price * 100.0).round();
        if price_cents < 1.0 || price_cents > u128::MAX as f64 {
            return Err(format!("invalid ETH/USD price: {}", eth_price));
        }
        let usd_cents = eth_wei.saturating_mul(U256::from(price_cents as u128));
        if token == USDC || token == USDT {
            // 6 decimal stablecoin units: wei * USD-cents / 1e14.
            Ok(usd_cents / U256::from(100_000_000_000_000u128))
        } else if token == DAI {
            // 18 decimal stablecoin units: wei * USD-cents / 100.
            Ok(usd_cents / U256::from(100u8))
        } else {
            Err(format!("unsupported profit denomination for borrow token {}", token))
        }
    }

    fn minimum_net_profit_eth_wei(&self) -> Result<U256, String> {
        let eth_price = self.usd_oracle.get_eth_price_usd();
        if !eth_price.is_finite() || eth_price <= 0.0 {
            return Err("ETH/USD oracle is unavailable; refusing to submit without a net-profit floor".to_string());
        }
        let min_usd = crate::pricing::profit::effective_min_net_profit_usd(
            self.config.strategies.min_profit_usd,
        );
        let min_wei = min_usd / eth_price * 1e18;
        if !min_wei.is_finite() || min_wei <= 0.0 || min_wei > u128::MAX as f64 {
            return Err(format!("invalid minimum net profit: ${:.2}", min_usd));
        }
        Ok(U256::from(min_wei.ceil() as u128))
    }

    fn max_builder_bribe_pct() -> u8 {
        Self::env_u128("MAX_BUILDER_BRIBE_PCT", 50).clamp(0, 90) as u8
    }

    fn required_gross_profit_eth(gas_cost_wei: U256, keep_wei: U256, bribe_pct: u8) -> U256 {
        let required_after_bribe = gas_cost_wei.saturating_add(keep_wei);
        let keep_pct = 100u64.saturating_sub(bribe_pct.min(90) as u64).max(1);
        let numerator = required_after_bribe.saturating_mul(U256::from(100u64));
        // Round up so the contract floor cannot be one wei short.
        (numerator + U256::from(keep_pct - 1)) / U256::from(keep_pct)
    }

    fn contract_retained_profit_floor_eth(keep_wei: U256) -> U256 {
        keep_wei
    }

    /// Pick a bounded bribe tier from the simulated gross margin over gas.
    /// The result is a bid policy, not a prediction of competitors' bids.
    fn margin_based_bribe_pct(gross_profit_wei: U256, gas_cost_wei: U256) -> u8 {
        let surplus = gross_profit_wei.saturating_sub(gas_cost_wei);
        let margin_bps = if gas_cost_wei.is_zero() {
            20_000
        } else {
            Self::u256_to_u128_saturating(
                surplus.saturating_mul(U256::from(10_000u64)) / gas_cost_wei,
            )
        };
        match margin_bps {
            m if m < 5_000 => 25,
            m if m < 20_000 => 40,
            _ => 50,
        }
    }

    #[inline]
    fn env_bool(name: &str, default: bool) -> bool {
        std::env::var(name)
            .ok()
            .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
            .unwrap_or(default)
    }

    #[inline]
    fn env_u128(name: &str, default: u128) -> u128 {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<u128>().ok())
            .unwrap_or(default)
    }

    #[inline]
    fn env_address(name: &str, default: Address) -> Address {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<Address>().ok())
            .unwrap_or(default)
    }

    #[inline]
    fn env_f64(name: &str, default: f64, min: f64, max: f64) -> f64 {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .map(|v| v.clamp(min, max))
            .unwrap_or(default)
    }

    /// Conservative EIP-1559 base-fee bound for the next block (maximum 12.5%
    /// increase, rounded up by one wei).
    #[inline]
    fn next_block_base_fee_bound(current_base_fee_wei: u128) -> u128 {
        current_base_fee_wei
            .saturating_add(current_base_fee_wei / 8)
            .saturating_add(1)
    }

    #[inline]
    fn should_skip_preflight_for_strategy(strategy_name: &str) -> bool {
        if !Self::env_bool("ENABLE_PREFLIGHT_SKIP", false) {
            return false;
        }
        let raw = std::env::var("SKIP_PREFLIGHT_FOR").unwrap_or_default();
        raw.split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .any(|prefix| strategy_name.starts_with(prefix))
    }

    #[inline]
    fn live_submission_enabled(&self) -> bool {
        Self::env_bool("ENABLE_REAL_SUBMISSION_IF_READY", false)
            && !Self::env_bool("PAPER_EXECUTION", false)
            && !self.config.dry_run
    }

    #[inline]
    fn private_bundle_mode() -> bool {
        Self::env_bool("PRIVATE_BUNDLE_MODE", true)
    }

    /// V69 Fix A: when true, encode flash-loan calldata for MevBotOmniV2
    /// (carries the bribe % byte in userData and pays `block.coinbase` in the
    /// same tx, eliminating the sweetener). Operator must also point
    /// CONTRACT_ADDRESS at the V2 deployment.
    #[inline]
    fn use_v2_contract() -> bool {
        Self::env_bool("USE_V2_CONTRACT", false)
    }

    #[inline]
    fn gas_limit_buffer_mult() -> f64 {
        Self::env_f64("GAS_LIMIT_BUFFER_MULT", 1.03, 1.00, 1.50)
    }

    fn bid_profile_scale() -> f64 {
        let profile = std::env::var("BUILDER_BID_PROFILE")
            .unwrap_or_else(|_| "balanced".to_string())
            .to_ascii_lowercase();
        match profile.as_str() {
            "aggressive" => 1.30,
            "conservative" => 0.80,
            _ => 1.00,
        }
    }

    fn maybe_prepend_permit_precall(
        targets: &mut Vec<Address>,
        payloads: &mut Vec<Bytes>,
        values: &mut Vec<U256>,
    ) {
        if !Self::env_bool("ENABLE_PERMIT_PRECALL", false) {
            return;
        }

        let target = match std::env::var("PERMIT_PRECALL_TARGET")
            .ok()
            .and_then(|s| s.parse::<Address>().ok())
        {
            Some(v) => v,
            None => {
                warn!("[PERMIT] ENABLE_PERMIT_PRECALL=true but PERMIT_PRECALL_TARGET is missing/invalid");
                return;
            }
        };

        let data_hex = match std::env::var("PERMIT_PRECALL_DATA_HEX") {
            Ok(v) if !v.trim().is_empty() => v,
            _ => {
                warn!("[PERMIT] ENABLE_PERMIT_PRECALL=true but PERMIT_PRECALL_DATA_HEX is missing");
                return;
            }
        };

        let cleaned = data_hex.trim().trim_start_matches("0x");
        let bytes = match hex::decode(cleaned) {
            Ok(v) if !v.is_empty() => v,
            _ => {
                warn!("[PERMIT] PERMIT_PRECALL_DATA_HEX is invalid hex");
                return;
            }
        };

        targets.insert(0, target);
        payloads.insert(0, Bytes::from(bytes));
        values.insert(0, U256::ZERO);
        info!(
            "[PERMIT] prepended precall target={} total_calls={}",
            target,
            targets.len()
        );
    }

    async fn erc20_balance_of(&self, token: Address, owner: Address) -> Option<U256> {
        use alloy::rpc::types::TransactionRequest;
        use alloy::sol;
        use alloy::sol_types::SolCall;
        sol! {
            function balanceOf(address account) external view returns (uint256);
        }
        let call_data = Bytes::from(balanceOfCall { account: owner }.abi_encode());
        let req = TransactionRequest::default()
            .to(token)
            .input(alloy::rpc::types::TransactionInput::new(call_data));
        match self.provider.call(req).await {
            Ok(out) if out.len() >= 32 => Some(U256::from_be_slice(&out[out.len() - 32..])),
            Ok(_) => None,
            Err(_) => None,
        }
    }

    async fn probe_flash_provider_compatibility(
        &self,
        flash_token: Address,
        flash_amount: U256,
        prefer_aave_for_non_weth: bool,
    ) -> Result<bool, String> {
        // V34: Check validation cache first (by token, not amount)
        let min_liq_bps = Self::env_u128("FLASH_PROVIDER_MIN_LIQUIDITY_BPS", 10_000).clamp(8_000, 20_000);
        let required = flash_amount
            .checked_mul(U256::from(min_liq_bps))
            .unwrap_or(U256::MAX)
            / U256::from(10_000u64);
        if let Some(use_aave) = self.validation_cache.get_flash_provider(flash_token, required) {
            debug!("[FLASH-PROBE] cache hit: use_aave={}", use_aave);
            return Ok(use_aave);
        }

        const BALANCER_VAULT_MAINNET: Address = address!("BA12222222228d8Ba445958a75a0704d566BF2C8");
        const AAVE_V3_POOL_MAINNET: Address = address!("87870Bca3F3fD6335C3f4ce8392D69350B4fA4E2");
        const WETH_MAINNET: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

        // FIX 27: Aave V3 holds underlying tokens in aToken contracts, NOT in the Pool.
        // Querying balanceOf(Pool) returns ~0 → aave_ok=false → bot never picks Aave.
        // Map known underlyings to their aToken addresses.
        const USDC_MAINNET: Address  = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        const USDT_MAINNET: Address  = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
        const DAI_MAINNET: Address   = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
        const WBTC_MAINNET: Address  = address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
        const AWETH_MAINNET: Address = address!("4d5F47FA6A74757f35C14fD3a6Ef8E3C9BC514E8");
        const AUSDC_MAINNET: Address = address!("98C23E9d8f34FEFb1B7BD6a91B7FF122F4e16F5c");
        const AUSDT_MAINNET: Address = address!("23878914EFE38d27C4D67Ab83ed1b93A74D4086a");
        const ADAI_MAINNET: Address  = address!("018008bfb33d285247A21d44E50697654f754e63");
        const AWBTC_MAINNET: Address = address!("5Ee5bf7ae06D1Be5997A1A72006FE6C607eC6DE8");
        let aave_liquidity_holder = match flash_token {
            t if t == WETH_MAINNET => AWETH_MAINNET,
            t if t == USDC_MAINNET => AUSDC_MAINNET,
            t if t == USDT_MAINNET => AUSDT_MAINNET,
            t if t == DAI_MAINNET  => ADAI_MAINNET,
            t if t == WBTC_MAINNET => AWBTC_MAINNET,
            _ => AAVE_V3_POOL_MAINNET, // unknown token: keep old behavior (will fail probe → caller filters)
        };

        let probe_enabled = Self::env_bool("ENABLE_FLASH_PROVIDER_PROBE", true);
        if !probe_enabled {
            return Ok(prefer_aave_for_non_weth && flash_token != WETH_MAINNET);
        }

        let strict_probe = Self::env_bool("FLASH_PROVIDER_PROBE_STRICT", true);
        let balancer_vault =
            Self::env_address("BALANCER_VAULT_ADDRESS", BALANCER_VAULT_MAINNET);
        let aave_pool = Self::env_address("AAVE_V3_POOL_ADDRESS", AAVE_V3_POOL_MAINNET);
        let min_liq_bps = Self::env_u128("FLASH_PROVIDER_MIN_LIQUIDITY_BPS", 10_000).clamp(8_000, 20_000);
        let required = flash_amount
            .checked_mul(U256::from(min_liq_bps))
            .unwrap_or(U256::MAX)
            / U256::from(10_000u64);

        // V35: Parallel balanceOf calls — 2 RPCs at once instead of sequential
        // FIX 27: query the aToken (or env override) for Aave liquidity, not the Pool contract.
        let aave_liquidity_holder = Self::env_address("AAVE_V3_LIQUIDITY_HOLDER", aave_liquidity_holder);
        let balancer_task = self.erc20_balance_of(flash_token, balancer_vault);
        let aave_task = self.erc20_balance_of(flash_token, aave_liquidity_holder);
        let _ = aave_pool; // silence unused (kept above for env-resolution legacy)
        let (balancer_liq, aave_liq) = tokio::join!(balancer_task, aave_task);
        let balancer_ok = balancer_liq.map(|v| v >= required).unwrap_or(false);
        let aave_ok = aave_liq.map(|v| v >= required).unwrap_or(false);

        info!(
            "[FLASH-PROBE] token={} amount_wei={} required_wei={} balancer_liq_wei={} balancer_ok={} aave_liq_wei={} aave_ok={} strict={}",
            flash_token,
            flash_amount,
            required,
            balancer_liq.unwrap_or(U256::ZERO),
            balancer_ok,
            aave_liq.unwrap_or(U256::ZERO),
            aave_ok,
            strict_probe
        );

        let preferred_aave = prefer_aave_for_non_weth && flash_token != WETH_MAINNET;
        let selected = if preferred_aave {
            if aave_ok {
                Some(true)
            } else if balancer_ok {
                Some(false)
            } else {
                None
            }
        } else if balancer_ok {
            Some(false)
        } else if aave_ok {
            Some(true)
        } else {
            None
        };

        match selected {
            Some(use_aave) => {
                self.validation_cache.set_flash_provider(
                    flash_token, use_aave,
                    balancer_liq.unwrap_or(U256::ZERO),
                    aave_liq.unwrap_or(U256::ZERO),
                );
                Ok(use_aave)
            }
            None if strict_probe => Err(format!(
                "flash_provider_probe_reject token={} amount={} balancer_ok={} aave_ok={}",
                flash_token, flash_amount, balancer_ok, aave_ok
            )),
            None => {
                let result = preferred_aave;
                self.validation_cache.set_flash_provider(
                    flash_token, result,
                    balancer_liq.unwrap_or(U256::ZERO),
                    aave_liq.unwrap_or(U256::ZERO),
                );
                Ok(result)
            }
        }
    }

    async fn estimate_gas_limit_with_buffer(
        &self,
        sender: Address,
        calldata: &Bytes,
        fallback_limit: u64,
        min_limit: u64,
        max_limit: u64,
    ) -> (u64, &'static str) {
        use alloy::rpc::types::TransactionRequest;

        let request = TransactionRequest::default()
            .from(sender)
            .to(self.contract_address)
            .input(alloy::rpc::types::TransactionInput::new(calldata.clone()))
            .gas_limit(max_limit);

        match self.provider.estimate_gas(request).await {
            Ok(raw) => {
                let buffered = ((raw as f64) * Self::gas_limit_buffer_mult()).ceil() as u64;
                (buffered.clamp(min_limit, max_limit), "exact_node_estimate")
            }
            Err(e) => {
                debug!("[GAS] estimate_gas failed, fallback heuristic: {}", e);
                (fallback_limit.clamp(min_limit, max_limit), "heuristic")
            }
        }
    }

    async fn fee_caps_for_submission(
        &self,
        current_base_fee_wei: u128,
        desired_priority_gwei: u128,
        sender: Address,
        gas_limit: u64,
    ) -> (u128, u128, &'static str) {
        let wallet_max_gwei = self.max_affordable_priority_gwei(sender, gas_limit).await;
        let scale = Self::bid_profile_scale();
        let scaled_priority = ((desired_priority_gwei as f64) * scale).round() as u128;
        let global_max_gwei = self.config.executor.max_gas_price as u128;
        let global_max_wei = global_max_gwei.saturating_mul(1_000_000_000u128);
        let minimum_next_block_buffer = Self::next_block_base_fee_bound(current_base_fee_wei)
            .saturating_sub(current_base_fee_wei);
        let configured_buffer = Self::env_u128(
            "PRIVATE_BASE_FEE_BUFFER_WEI",
            minimum_next_block_buffer,
        );
        let target_base_fee = current_base_fee_wei
            .saturating_add(configured_buffer.max(minimum_next_block_buffer));
        let priority_headroom_gwei = global_max_wei
            .saturating_sub(target_base_fee)
            / 1_000_000_000u128;

        if Self::private_bundle_mode() {
            let private_min_gwei = Self::env_u128("PRIVATE_MIN_PRIORITY_GWEI", 0);
            let private_max_gwei = Self::env_u128("PRIVATE_MAX_PRIORITY_GWEI", 8).min(global_max_gwei);
            let affordable_cap = wallet_max_gwei.saturating_sub(1);
            let priority_gwei = scaled_priority
                .max(private_min_gwei)
                .min(private_max_gwei)
                .min(affordable_cap)
                .min(priority_headroom_gwei);
            let priority_wei = priority_gwei.saturating_mul(1_000_000_000u128);
            let max_fee_wei = target_base_fee
                .saturating_add(priority_wei)
                .min(global_max_wei);
            (max_fee_wei, priority_wei, "private_bundle")
        } else {
            let base_priority_gwei = self.config.executor.priority_fee as u128;
            let affordable_cap = wallet_max_gwei.saturating_sub(1);
            let priority_gwei = scaled_priority
                .max(base_priority_gwei)
                .min(global_max_gwei)
                .min(affordable_cap)
                .min(priority_headroom_gwei);
            let priority_wei = priority_gwei.saturating_mul(1_000_000_000u128);
            // This cap covers the computed target-block projection. Widen that
            // projection if a future caller targets farther ahead or reuses a tx.
            let max_fee_wei = target_base_fee
                .saturating_add(priority_wei)
                .min(global_max_wei);
            (max_fee_wei, priority_wei, "eip1559_standard")
        }
    }

    async fn max_affordable_priority_gwei(&self, sender: Address, gas_limit: u64) -> u128 {
        if gas_limit == 0 {
            return 0;
        }

        // Conservative fallback if balance RPC fails.
        let fallback_balance_wei: u128 = 28_000_000_000_000_000u128;
        let wallet_balance_wei: u128 = match self.provider.get_balance(sender).await {
            Ok(balance) => match balance.try_into() {
                Ok(v) => v,
                Err(_) => {
                    warn!("[GAS-SAFETY] Wallet balance overflowed u128, using fallback budget");
                    fallback_balance_wei
                }
            },
            Err(e) => {
                warn!("[GAS-SAFETY] Failed to fetch wallet balance: {}. Using fallback budget", e);
                fallback_balance_wei
            }
        };

        // Keep 10% untouched for nonce-retries / base-fee spikes.
        let spendable_wei = wallet_balance_wei.saturating_mul(90) / 100;
        spendable_wei / (gas_limit as u128 * 1_000_000_000u128)
    }

    /// FIX #8: Check if current gas price is within acceptable bounds
    async fn gas_sanity_check(&self, current_base_fee: u128) -> Result<(), String> {
        let max_gas_wei = (self.config.executor.max_gas_price as u128) * 1_000_000_000;
        let projected_base_fee = Self::next_block_base_fee_bound(current_base_fee);
        if projected_base_fee > max_gas_wei {
            return Err(format!(
                "Gas price too high for next-block cap: base_fee={:.2} gwei, projected_base_fee={:.2} gwei, max={} gwei",
                current_base_fee as f64 / 1e9,
                projected_base_fee as f64 / 1e9,
                self.config.executor.max_gas_price
            ));
        }
        Ok(())
    }

    /// Simulate transaction before execution to verify profit

    /// Get reference to bundle tracker for inclusion monitoring
    pub fn bundle_tracker(&self) -> Arc<BundleTracker> {
        self.bundle_tracker.clone()
    }

    /// V17: Reset REVM simulator cache for new block - CRITICAL for state freshness
    pub fn reset_simulator_for_block(&self, block_number: u64) {
        self.simulator.reset_for_block(block_number);
        self.sim_cache.on_new_block(block_number);
        self.gas_cache.on_new_block(block_number);
        self.validation_cache.on_new_block(block_number);
        info!("[V17] REVM+SimCache+GasCache+ValidationCache reset for block {}", block_number);
    }


    pub fn simulate_arbitrage(
        &self,
        contract_address: Address,
        calldata: Bytes,
        executor_address: Address,
    ) -> Result<(bool, U256, u64), String> {
        match self.simulate_arbitrage_with_deltas(contract_address, calldata, executor_address) {
            Ok((success, profit, gas_used, _)) => Ok((success, profit, gas_used)),
            Err(e) => Err(e),
        }
    }

    pub fn simulate_arbitrage_with_deltas(
        &self,
        contract_address: Address,
        calldata: Bytes,
        executor_address: Address,
    ) -> Result<(bool, U256, u64, Vec<(Address, crate::simulator::PoolDelta)>), String> {
        use crate::types::PendingTransaction;
        use alloy::primitives::TxHash;

        let simulation_gas = crate::simulator::evm::EXECUTOR_SIMULATION_GAS_LIMIT;
        let simulation_gas_price = crate::simulator::evm::EXECUTOR_SIMULATION_GAS_PRICE;
        let simulated_reserve_wei = U256::from(simulation_gas)
            .saturating_mul(U256::from(simulation_gas_price));
        info!(
            "[EXEC-VALIDATION] stage=preflight_request purpose=non_broadcast from={} to={} value_wei=0 gas_limit={} gas_price_wei={} max_fee_per_gas=unset priority_fee_per_gas=unset nonce=0 chain_id=unset calldata_len={} calldata_hash={:#x} synthetic_balance_reserve_wei={}",
            executor_address,
            contract_address,
            simulation_gas,
            simulation_gas_price,
            calldata.len(),
            alloy::primitives::keccak256(&calldata),
            simulated_reserve_wei,
        );
        
        let pending_tx = PendingTransaction {
            detected_at: std::time::Instant::now(),
            hash: TxHash::ZERO,
            from: executor_address,
            to: Some(contract_address),
            value: U256::ZERO,
            input: calldata,
            gas: crate::simulator::evm::EXECUTOR_SIMULATION_GAS_LIMIT,
            gas_price: Some(U256::from(crate::simulator::evm::EXECUTOR_SIMULATION_GAS_PRICE)),
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            nonce: 0,
            decoded_intent: None,
            raw_tx: None,
        };
        
        let deltas = self.simulator.extract_pool_changes(&pending_tx);
        
        match self.simulator.simulate_transaction(&pending_tx) {
            Ok(result) => {
                if !result.success {
                    let revert_info = decode_contract_revert(&result.output);
                    let hex_err = hex::encode(&result.output);
                    warn!("[SIM REVERT] {} | hex={} | gas_used={}", revert_info, hex_err, result.gas_used);
                    return Err(format!("Simulation failed: {:?} | {} | hex={}", result.error, revert_info, hex_err));
                }
                info!(
                    "[EXEC-VALIDATION] stage=preflight_result status=passed method={} gas_used={} calldata_len={} calldata_hash={:#x}",
                    RevmSimulator::simulation_stage(&pending_tx.input),
                    result.gas_used,
                    pending_tx.input.len(),
                    alloy::primitives::keccak256(&pending_tx.input),
                );
                Ok((result.success, result.profit, result.gas_used, deltas))
            }
            Err(e) => {
                warn!(
                    "[EXEC-VALIDATION] stage=preflight_result status=failed method={} error={}",
                    RevmSimulator::simulation_stage(&pending_tx.input),
                    e,
                );
                Err(format!("Simulation error: {}", e))
            }
        }
    }

    async fn trace_executor_reverts(
        &self,
        contract_address: Address,
        calldata: Bytes,
        sender: Address,
    ) -> Vec<(usize, Address, String)> {
        let request = crate::simulator::evm::build_node_transaction_request(
            sender,
            Some(contract_address),
            U256::ZERO,
            calldata,
            crate::simulator::evm::EXECUTOR_SIMULATION_GAS_LIMIT,
            crate::simulator::evm::EXECUTOR_SIMULATION_GAS_PRICE as u128,
        );
        let trace_result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            self.provider.raw_request(
                "debug_traceCall".into(),
                (
                    request,
                    "pending",
                    serde_json::json!({ "tracer": "callTracer" }),
                ),
            ),
        )
        .await;

        let trace: serde_json::Value = match trace_result {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => {
                let rpc_code = trace_rpc_error_code(&error);
                let error_class = classify_trace_rpc_error(&error.to_string(), rpc_code);
                let rpc_code = rpc_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "none".to_string());
                warn!(
                    "[EXEC-CALL-TRACE] status=rpc_error class={} code={}",
                    error_class,
                    rpc_code
                );
                return Vec::new();
            }
            Err(_) => {
                warn!("[EXEC-CALL-TRACE] status=timeout timeout_seconds=2");
                return Vec::new();
            }
        };

        let mut failures = Vec::new();
        collect_executor_trace_failures(&trace, 0, &mut failures);
        info!(
            "[EXEC-CALL-TRACE] status=complete failure_frames={}",
            failures.len()
        );
        failures
    }

    /// Overlay-aware simulation with blockspace cache.
    /// Checks cache first; on miss, runs full EVM sim and caches result.
    pub fn simulate_arbitrage_with_overlay(
        &self,
        contract_address: Address,
        calldata: Bytes,
        executor_address: Address,
        route_pools: &[Address],
    ) -> Result<(bool, U256, u64, usize), String> {
        use crate::types::PendingTransaction;
        use alloy::primitives::TxHash;

        let pending_txs = self.pending_pool.get_relevant_txs(route_pools);
        let block = self.simulator.current_block();

        // Collect pending tx hashes for cache key
        let pending_hashes: Vec<alloy::primitives::B256> = pending_txs.iter()
            .map(|tx| alloy::primitives::B256::from(tx.hash))
            .collect();

        // === CACHE CHECK ===
        if let Some(cached) = self.sim_cache.get(contract_address, &calldata, block, &pending_hashes) {
            if cached.success {
                return Ok((true, cached.profit, cached.gas_used, cached.pending_count));
            } else {
                return Err(cached.error.unwrap_or_else(|| "Cached simulation failed".to_string()));
            }
        }

        let pending_tx = PendingTransaction {
            detected_at: std::time::Instant::now(),
            hash: TxHash::ZERO,
            from: executor_address,
            to: Some(contract_address),
            value: U256::ZERO,
            input: calldata.clone(),
            gas: crate::simulator::evm::EXECUTOR_SIMULATION_GAS_LIMIT,
            gas_price: Some(U256::from(
                crate::simulator::evm::EXECUTOR_SIMULATION_GAS_PRICE,
            )),
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            nonce: 0,
            decoded_intent: None,
            raw_tx: None,
        };

        let (success, profit, gas_used, pending_count) = if pending_txs.is_empty() {
            match self.simulator.simulate_transaction(&pending_tx) {
                Ok(result) => {
                    if !result.success {
                        // Cache failure too
                        self.sim_cache.insert(contract_address, &calldata, block, &pending_hashes,
                            CachedSimResult {
                                success: false, gas_used: result.gas_used,
                                profit: U256::ZERO, error: result.error.clone(),
                                cached_at: std::time::Instant::now(), pending_count: 0,
                            });
                        // Decode revert reason
                        let revert_info = decode_contract_revert(&result.output);
                        warn!("[SIM REVERT OVERLAY] {} | gas={}", revert_info, result.gas_used);
                        return Err(format!("Sim failed: {:?} | {}", result.error, revert_info));
                    }
                    (result.success, result.profit, result.gas_used, 0)
                }
                Err(e) => return Err(format!("Simulation error: {}", e))
            }
        } else {
            match self.simulator.simulate_with_pending_overlay(&pending_tx, &pending_txs) {
                Ok(result) => {
                    if !result.success {
                        self.sim_cache.insert(contract_address, &calldata, block, &pending_hashes,
                            CachedSimResult {
                                success: false, gas_used: result.gas_used,
                                profit: U256::ZERO, error: Some("Overlay sim failed".to_string()),
                                cached_at: std::time::Instant::now(), pending_count: pending_txs.len(),
                            });
                        return Err(format!("Overlay simulation failed: {:?}", result.error));
                    }
                    (result.success, result.profit, result.gas_used, pending_txs.len())
                }
                Err(e) => return Err(format!("Overlay simulation error: {}", e))
            }
        };

        // === CACHE INSERT ===
        self.sim_cache.insert(contract_address, &calldata, block, &pending_hashes,
            CachedSimResult {
                success, gas_used, profit,
                error: None,
                cached_at: std::time::Instant::now(),
                pending_count,
            });

        Ok((success, profit, gas_used, pending_count))
    }




    /// Pre-simulate bundle via REVM to get accurate gas estimate.
    /// Used by NetProfitEngine BEFORE the go/no-go decision.
    /// Returns Some(gas_used) on success, None on failure (falls back to heuristic).
    pub fn pre_simulate_gas(
        &self,
        targets: &[Address],
        payloads: &[Bytes],
        values: &[U256],
    ) -> Option<u64> {
        if targets.is_empty() {
            return None;
        }

        // V31: Check gas cache first — avoids expensive REVM simulation
        if let Some(cached_gas) = self.gas_cache.get(targets, payloads, values) {
            debug!("[PRE-SIM] Cache HIT: {} gas units", cached_gas);
            return Some(cached_gas);
        }

        let packed = match UltraContractEncoder::build_packed_calldata_safe(
            targets.to_vec(),
            payloads.to_vec(),
            values.to_vec(),
        ) {
            Ok(p) => p,
            Err(e) => {
                debug!("[PRE-SIM] Encode failed: {} - using heuristic gas", e);
                return None;
            }
        };

        // min_profit=0, bribe=0: we only care about gas consumption
        let calldata = UltraContractEncoder::encode_execute_ultra(
            packed,
            U256::ZERO,
            0,
        );

        let signer = self.pick_signer();
        let sender = signer.address();
        match self.simulate_arbitrage(self.contract_address, calldata, sender) {
            Ok((_success, _profit, gas)) => {
                // V31: Cache the result for 1 block
                self.gas_cache.insert(targets, payloads, values, gas);
                info!("[PRE-SIM] REVM gas estimate: {} units (cache miss)", gas);
                Some(gas)
            }
            Err(e) => {
                debug!("[PRE-SIM] Simulation failed: {} - using heuristic gas", e);
                None
            }
        }
    }

    /// Execute atomic arbitrage via MevBot.sol contract
    #[allow(unreachable_code)]
    pub async fn execute_atomic_arbitrage(
        &self,
        targets: Vec<Address>,
        payloads: Vec<Bytes>,
        values: Vec<U256>,
        min_profit: U256,
        bribe_percentage: u8,
        target_block: u64,
        current_base_fee: u128, // FIX #8: Pass current gas for sanity check
    ) -> Result<Option<TxHash>, String> {
        // --- 1. Safety Checks ---
        if self.config.dry_run {
            info!("[DRY RUN] Legacy atomic candidate received; no simulation or submission was performed:");
            info!("   Targets: {} swaps", targets.len());
            info!("   Bribe: {}%", bribe_percentage);
            info!("   MinProfit: {} wei", min_profit);
            return Ok(None);
        }

        return Err("legacy atomic executor is disabled: it encoded minProfit=0 and did not await relay acceptance; use execute_with_flash_loan".to_string());

        // FIX #8: Gas sanity check
        self.gas_sanity_check(current_base_fee).await?;

        // Validate bribe percentage bounds
        // Dynamic bribe engine handles optimal %, we just safety-check bounds
        if bribe_percentage < 5 {
            return Err(format!(
                "Safety: bribePercentage too low: {}% (min 5%)",
                bribe_percentage
            ));
        }
        if bribe_percentage > 100 {
            return Err(format!(
                "Safety: bribePercentage too high: {}",
                bribe_percentage
            ));
        }

        // FIX #1: Validate min_profit is non-zero
        // min_profit check removed: coinbase bribe uses 1 wei as contract minProfit

        // Optional Permit(2612/Permit2) pre-call, fully config-driven.
        Self::maybe_prepend_permit_precall(&mut targets, &mut payloads, &mut values);

        // FIX #19: Use safe encoder with error handling
        let packed_calls = match UltraContractEncoder::build_packed_calldata_safe(
            targets.clone(),
            payloads.clone(),
            values.clone(),
        ) {
            Ok(bytes) => bytes,
            Err(e) => return Err(format!("Failed to encode calldata: {}", e)),
        };

        // V2 NEW: V4 detection - use executeV4() if any target is V4 PoolManager
        let v4_pool_manager: Address = "000000000004444c5dc75cB358380D2e3dE08A90".parse().unwrap();
        let has_v4 = targets.iter().any(|t| *t == v4_pool_manager);
        let calldata = if has_v4 {
            info!("[V2-V4] Detected V4 pool in route, using executeV4()");
            UltraContractEncoder::encode_execute_v4(
                packed_calls,
                U256::ZERO, // V21: zero minProfit
                bribe_percentage,
            )
        } else {
            UltraContractEncoder::encode_execute_ultra(
                packed_calls,
                U256::ZERO, // V21: zero minProfit
                bribe_percentage,
            )
        };

        // Pool addresses for overlay and slippage guard
        let pool_addresses: Vec<Address> = targets.iter().copied().collect();

        // === V25: REVM SIMULATION ENABLED — fresh ForkDB per block ===
        // Previous versions skipped REVM due to stale CacheDB, but ForkDB
        // now creates a fresh fork each block. REVM gives us real on-chain
        // state without the 50-200ms eth_call RPC latency.
        let signer = self.pick_signer();
        let sender = signer.address();
        {
            use crate::simulator::fork_db::ForkDB;
            use revm::{
                context::TxEnv,
                context_interface::result::ExecutionResult,
                primitives::TxKind,
                Context, ExecuteEvm, MainBuilder, MainContext,
            };
            let current_block = self.simulator.current_block();
            let mut fork_db = ForkDB::new_shared(
                self.provider.clone(),
                Some(current_block),
                self.simulator.fork_state_cache(),
            );
            let mut tx_env = TxEnv::default();
            tx_env.caller = sender;
            tx_env.kind = TxKind::Call(self.contract_address);
            tx_env.data = calldata.clone();
            tx_env.gas_limit = 1_500_000;
            let mut evm = Context::mainnet()
                .modify_cfg_chained(|cfg| cfg.spec = SpecId::OSAKA)
                .with_db(&mut fork_db)
                .build_mainnet();
            match evm.transact(tx_env) {
                Ok(res) => match res.result {
                    ExecutionResult::Success { .. } => {
                        info!("[V25-REVM] simulation PASSED at block {}", current_block);
                    }
                    ExecutionResult::Revert { output, gas_used } => {
                        let hex = hex::encode(&output);
                        let decoded = if output.len() >= 4 {
                            decode_contract_revert(&output)
                        } else { "revert".to_string() };
                        warn!("[V25-REVM] REVERTED at block {}: {} (gas={}) hex={}", current_block, decoded, gas_used, hex);
                        return Err(format!("V25 REVM revert: {} (block {})", decoded, current_block));
                    }
                    _ => {
                        warn!("[V25-REVM] unexpected result at block {}", current_block);
                        return Err(format!("V25 REVM unexpected (block {})", current_block));
                    }
                },
                Err(e) => {
                    warn!("[V25-REVM] error at block {}: {:?} — falling back to eth_call", current_block, e);
                    // Fallback to eth_call
                    use alloy::providers::Provider;
                    use alloy::rpc::types::TransactionRequest;
                    let tx_req = TransactionRequest::default()
                        .from(sender)
                        .to(self.contract_address)
                        .input(alloy::rpc::types::TransactionInput::new(calldata.clone()))
                        .gas_limit(1_500_000);
                    if let Err(e) = self.provider.call(tx_req).await {
                        let err_str = format!("{:?}", e);
                        let short_err = format!("{}", e);
                        let revert_hex = if err_str.contains("0x") {
                            err_str.split("0x").nth(1).unwrap_or("").chars().take_while(|c| c.is_ascii_hexdigit()).collect::<String>()
                        } else {
                            "no_data".to_string()
                        };
                        let decoded = if revert_hex.len() >= 8 {
                            if let Ok(bytes) = hex::decode(&revert_hex) {
                                decode_contract_revert(&bytes)
                            } else { format!("hex_decode_fail") }
                        } else { format!("short_revert") };
                        warn!("[V25-FALLBACK] eth_call REVERTED: {} | {} - REJECTING", short_err, decoded);
                        return Err(format!("V25 FALLBACK: eth_call reverted: {}", decoded));
                    }
                }
            }
        }


        // === SLIPPAGE GUARD: Validate pool states are still fresh ===
        // V34: Use validation cache to avoid repeated state checks
        let pools_fresh = pool_addresses.iter().all(|addr| {
            if let Some(cached) = self.validation_cache.get_pool_fresh(addr) {
                return cached;
            }
            let fresh = match self.state.get_pool(addr) {
                Some(p) => {
                    let current_block = self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed);
                    current_block.checked_sub(p.last_updated_block)
                        .map(|age| age <= 2)
                        .unwrap_or(false)
                }
                None => true,
            };
            self.validation_cache.set_pool_fresh(*addr, fresh);
            fresh
        });
        if !pools_fresh {
            warn!("[V22-HARD] Slippage guard FAILED for atomic arb - REJECTING");
            return Err("V22 HARD: slippage guard failed - stale pool state".to_string());
        }
        info!("[V22] Slippage guard PASSED - pools fresh");

        info!(
            "Encoded MevBotUltra.executeUltra() call: {} bytes",
            calldata.len()
        );

        // --- 2. Build Transaction ---
        // Dynamic gas limit: use exact estimate when possible, fallback heuristic.
        let swap_count = targets.len() as u64;
        let heuristic_gas_limit = ((50_000 + 100_000 + swap_count * 150_000) as f64
            * Self::gas_limit_buffer_mult())
            .ceil() as u64;
        let (gas_limit, gas_source) = self
            .estimate_gas_limit_with_buffer(
                sender,
                &calldata,
                heuristic_gas_limit,
                220_000,
                1_500_000,
            )
            .await;
        // V37 ELITE: Aggressive profit-based bidding
        let bribe_pct = if min_profit > U256::from(500_000_000_000_000_000u128) {
            99u64 // 99% for high stakes (>0.5 ETH)
        } else if min_profit > U256::from(100_000_000_000_000_000u128) {
            95u64 // 95% for medium stakes
        } else {
            bribe_percentage as u64 // Use config (95%)
        };
        
        let bribe_wei_atomic = (min_profit * U256::from(bribe_pct)) / U256::from(100u64);
        let priority_per_gas_atomic = if gas_limit > 0 {
            bribe_wei_atomic / U256::from(gas_limit)
        } else { U256::ZERO };
        let priority_gwei_atomic =
            Self::u256_to_u128_saturating(priority_per_gas_atomic / U256::from(1_000_000_000u64));
        let base_priority_atomic = self.config.executor.priority_fee as u128;
        let target_priority_gwei = priority_gwei_atomic.max(base_priority_atomic);
        let (max_fee_per_gas, max_priority_fee, fee_mode) = self
            .fee_caps_for_submission(current_base_fee, target_priority_gwei, sender, gas_limit)
            .await;
        info!(
            "[V23-ATOMIC] gas_source={} fee_mode={} gas_limit={} target_priority_gwei={} final_priority_gwei={} max_fee_gwei={:.6}",
            gas_source,
            fee_mode,
            gas_limit,
            target_priority_gwei,
            max_priority_fee / 1_000_000_000u128,
            max_fee_per_gas as f64 / 1e9
        );

        let tx_request = self
            .tx_builder
            .build_arbitrage_tx(
                self.contract_address,
                calldata.clone(),
                gas_limit,
                max_fee_per_gas,
                max_priority_fee,
                sender,
                None,
            )
            .await
            .map_err(|e| {
                // FIX #9: Mark nonce failure for immediate resync
                let nm = self.nonce_manager.clone();
                tokio::spawn(async move { nm.mark_failure(sender).await; });
                format!("Failed to build tx: {}", e)
            })?;

        self.simulator.diagnose_final_transaction_request(&tx_request);
        // --- 3. Sign Transaction ---
        let signed_tx_bytes = match signer.sign_transaction(tx_request).await {
            Ok(signed) => signed,
            Err(error) => {
                self.nonce_manager.mark_failure(sender).await;
                return Err(format!("Signing failed: {}", error));
            }
        };

        let tx_hash: TxHash = alloy::primitives::keccak256(signed_tx_bytes.as_ref()).into();
        info!("Tx hash: 0x{}", hex::encode(tx_hash.as_slice()));

        // FIX #10: Track bundle for confirmation
        self.bundle_tracker.track(tx_hash, target_block).await;

        // --- 4. Broadcast Bundle ---
        info!("Broadcasting bundle to block {}", target_block);
        let broadcaster = self.broadcaster.clone();
        let tx_bytes = signed_tx_bytes.clone();
        let retry_queue = self.retry_queue.clone();
        let tracker = self.bundle_tracker.clone();
        let tx_hash_clone = tx_hash;
        let provider = self.provider.clone();
        let sender = signer.address();
        let contract_address = self.contract_address;
        let calldata = calldata.clone();
        let gas_limit = gas_limit;
        let max_fee_per_gas = max_fee_per_gas;
        let target_block = target_block;
        let nm_clone_outer = self.nonce_manager.clone();

        tokio::spawn(async move {
            let bundle = Bundle {
                transactions: vec![tx_bytes],
                gas_limits: vec![gas_limit],
                target_block,
                min_timestamp: None,
                max_timestamp: None,
                refund_percent: Some(90),
                refund_recipient: Some(sender),
                reverting_tx_hashes: Vec::new(),
            };

            // V67: fire-and-forget remote sim. Local REVM is the source of truth.
            {
                let bcaster = broadcaster.clone();
                let bundle_for_sim = bundle.clone();
                let nm = nm_clone_outer.clone();
                tokio::spawn(async move {
                    if let Err(e) = bcaster.simulate_bundle(&bundle_for_sim, target_block).await {
                        let err_msg = format!("{}", e);
                        warn!("[V67-PARSIM] async relay sim failed: {}", err_msg);
                        if err_msg.contains("nonce") {
                            tokio::spawn(async move { nm.mark_failure(sender).await; });
                        }
                    }
                });
            }

            // V50: Priority Escalation Ladder DISABLED due to scope issues
            // TODO: Fix properly if needed later
            /*
            let priority_steps = [5u128, 10u128, 20u128]; 
            let mut included = false;

            for (i, p_gwei) in priority_steps.iter().enumerate() {
                let p_wei = p_gwei.saturating_mul(1_000_000_000u128);
                
                let ladder_tx_req = match self.tx_builder.build_tx_with_nonce(
                    contract_address,
                    calldata.clone().into(),
                    gas_limit,
                    max_fee_per_gas.max(p_wei + 10_000_000_000u128),
                    p_wei,
                    sender,
                    self.nonce_manager.get_next_nonce(sender).await.unwrap_or(0)
                ).await {
                    Ok(req) => req,
                    Err(e) => {
                        warn!("[V50-LADDER] Failed to build ladder tx {}: {}", i + 1, e);
                        continue;
                    }
                };

                let ladder_signed_tx = match signer.sign_transaction(ladder_tx_req).await {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        warn!("[V50-LADDER] Failed to sign ladder tx {}: {}", i + 1, e);
                        continue;
                    }
                };

                let ladder_hash = alloy::primitives::keccak256(ladder_signed_tx.as_ref());
                let ladder_bundle = Bundle {
                    transactions: vec![ladder_signed_tx],
                    gas_limits: vec![gas_limit],
                    target_block,
                    min_timestamp: None,
                    max_timestamp: None,
                    refund_percent: Some(90),
                    refund_recipient: Some(sender),
                    reverting_tx_hashes: Vec::new(),
                };
                
                match broadcaster.broadcast_bundle(&ladder_bundle, target_block).await {
                    Ok(_) => {
                        info!("[V50-LADDER] Attempt {} PASSED ({} Gwei tip, hash: 0x{})", 
                              i + 1, p_gwei, hex::encode(ladder_hash.as_slice()));
                        tracker.mark_broadcasted(ladder_hash.into()).await;
                        included = true;
                    }
                    Err(e) => warn!("[V50-LADDER] Attempt {} failed: {}", i + 1, e),
                }
                
                if i < priority_steps.len() - 1 {
                    tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                }
            }

            if !included {
                retry_queue.enqueue(bundle, target_block).await;
            }
            */
        });

        Ok(Some(tx_hash))
    }


    /// Execute a backrun bundle: [victim_raw_tx, our_arb_tx] atomically
    /// This is the CRITICAL difference from regular execution:
    /// By including the victim's signed tx in our bundle, we guarantee
    /// our arb executes immediately after the victim's trade, before
    /// any other searcher can act on the same opportunity.
    #[allow(unreachable_code)]
    pub async fn execute_backrun_bundle(
        &self,
        victim_raw_tx: Bytes,
        targets: Vec<Address>,
        payloads: Vec<Bytes>,
        values: Vec<U256>,
        min_profit: U256,
        bribe_percentage: u8,
        target_block: u64,
        current_base_fee: u128,
    ) -> Result<Option<TxHash>, String> {
        // --- 1. Safety Checks ---
        if self.config.dry_run {
            info!("[DRY RUN] Legacy backrun candidate received; no bundle simulation or submission was performed:");
            info!("   Victim raw tx: {} bytes", victim_raw_tx.len());
            info!("   Our targets: {} swaps", targets.len());
            info!("   Bribe: {}%", bribe_percentage);
            info!("   MinProfit: {} wei", min_profit);
            return Ok(None);
        }

        return Err("legacy backrun executor is disabled: use execute_backrun_with_flash_loan, which simulates the exact victim-first bundle and enforces a profit floor".to_string());

        self.gas_sanity_check(current_base_fee).await?;

        if bribe_percentage < 5 {
            return Err(format!("Safety: bribePercentage too low: {}%", bribe_percentage));
        }
        if bribe_percentage > 100 {
            return Err(format!("Safety: bribePercentage too high: {}", bribe_percentage));
        }
        // min_profit check removed: coinbase bribe uses 1 wei as contract minProfit

        Self::maybe_prepend_permit_precall(&mut targets, &mut payloads, &mut values);

        // --- 2. Encode our arbitrage calldata ---
        let packed_calls = match UltraContractEncoder::build_packed_calldata_safe(
            targets.clone(), payloads.clone(), values.clone(),
        ) {
            Ok(bytes) => bytes,
            Err(e) => return Err(format!("Failed to encode calldata: {}", e)),
        };

        // V2 NEW: V4 detection for backrun
        let v4_pool_manager_br: Address = "000000000004444c5dc75cB358380D2e3dE08A90".parse().unwrap();
        let has_v4_br = targets.iter().any(|t| *t == v4_pool_manager_br);
        let calldata = if has_v4_br {
            info!("[V2-V4] Backrun: Detected V4 pool, using executeV4()");
            UltraContractEncoder::encode_execute_v4(
                packed_calls, U256::ZERO /* V21 */, bribe_percentage,
            )
        } else {
            UltraContractEncoder::encode_execute_ultra(
                packed_calls, U256::ZERO /* V21 */, bribe_percentage,
            )
        };

        // Pool addresses for overlay and slippage guard
        let pool_addresses: Vec<Address> = targets.iter().copied().collect();

        // --- V21: REVM sim SKIPPED (stale state causes false negatives) ---
        let signer = self.pick_signer();
        let sender = signer.address();
        info!("[V22] Backrun: eth_call pre-check (soft - victim impact not included)");
        // V22: eth_call for backrun (SOFT - our tx alone may fail without victim's price impact)
        {
            use alloy::providers::Provider;
            use alloy::rpc::types::TransactionRequest;
            let tx_req = TransactionRequest::default()
                .from(sender)
                .to(self.contract_address)
                .input(alloy::rpc::types::TransactionInput::new(calldata.clone()))
                .gas_limit(1_500_000);
            match self.provider.call(tx_req).await {
                Ok(_) => info!("[V22-BACKRUN] eth_call PASSED without victim - strong signal!"),
                Err(e) => info!("[V22-BACKRUN] eth_call failed without victim (expected): {}", e),
            }
        }

        // V22: Slippage guard HARD for backrun
        if !self.slippage_guard.validate_pools(&pool_addresses).await {
            warn!("[V22-HARD] Backrun slippage guard FAILED - REJECTING");
            return Err("V22 HARD: backrun slippage guard failed".to_string());
        }

        // --- 5. Build and sign our transaction ---
        let swap_count = targets.len() as u64;
        let heuristic_gas_limit = ((50_000 + 100_000 + swap_count * 150_000) as f64
            * Self::gas_limit_buffer_mult())
            .ceil() as u64;
        let (gas_limit, gas_source) = self
            .estimate_gas_limit_with_buffer(
                sender,
                &calldata,
                heuristic_gas_limit,
                220_000,
                1_500_000,
            )
            .await;
        // V22: Profit-based priority fee for backrun (instead of flat config value)
        let bribe_wei = (min_profit * U256::from(bribe_percentage)) / U256::from(100u64);
        let priority_per_gas = if gas_limit > 0 {
            bribe_wei / U256::from(gas_limit)
        } else { U256::ZERO };
        let priority_gwei =
            Self::u256_to_u128_saturating(priority_per_gas / U256::from(1_000_000_000u64));
        let base_priority = self.config.executor.priority_fee as u128;
        let target_priority_gwei = priority_gwei.max(base_priority);
        let (max_fee_per_gas, max_priority_fee, fee_mode) = self
            .fee_caps_for_submission(current_base_fee, target_priority_gwei, sender, gas_limit)
            .await;
        info!(
            "[V22-BACKRUN] gas_source={} fee_mode={} gas_limit={} target_priority_gwei={} final_priority_gwei={} max_fee_gwei={:.6}",
            gas_source,
            fee_mode,
            gas_limit,
            target_priority_gwei,
            max_priority_fee / 1_000_000_000u128,
            max_fee_per_gas as f64 / 1e9
        );

        let tx_request = self.tx_builder
            .build_arbitrage_tx(
                self.contract_address, calldata, gas_limit,
                max_fee_per_gas, max_priority_fee, sender, None,
            )
            .await
            .map_err(|e| {
                let nm = self.nonce_manager.clone();
                tokio::spawn(async move { nm.mark_failure(sender).await; });
                format!("Failed to build tx: {}", e)
            })?;

        let signed_tx_bytes = signer
            .sign_transaction(tx_request)
            .await
            .map_err(|e| format!("Signing failed: {}", e))?;

        let tx_hash: TxHash = alloy::primitives::keccak256(signed_tx_bytes.as_ref()).into();
        info!("[BACKRUN BUNDLE] Tx hash: 0x{}", hex::encode(tx_hash.as_slice()));

        self.bundle_tracker.track(tx_hash, target_block).await;

        // --- 6. Build BACKRUN BUNDLE: [victim_tx, our_tx] ---
        // This is the key difference: victim's raw signed tx goes FIRST
        let broadcaster = self.broadcaster.clone();
        let our_tx_bytes = signed_tx_bytes;
        let retry_queue = self.retry_queue.clone();
        let tracker = self.bundle_tracker.clone();
        let tx_hash_clone = tx_hash;

        tokio::spawn(async move {
            let mut bundle = Bundle::new(target_block);
            bundle.add_transaction(victim_raw_tx, 500_000);  // Victim tx FIRST (estimate)
            bundle.add_transaction(our_tx_bytes, gas_limit);    // Our arb tx SECOND

            info!("[BACKRUN BUNDLE] Broadcasting to block {}: {} txs (victim + arb)",
                target_block, bundle.transactions.len());

            {
                let bcaster = broadcaster.clone();
                let bundle_for_sim = bundle.clone();
                tokio::spawn(async move {
                    if let Err(e) = bcaster.simulate_bundle(&bundle_for_sim, target_block).await {
                        warn!("[V67-PARSIM][BACKRUN] async relay sim failed: {}", e);
                    }
                });
            }

            // Escalating bribe ladder (same as regular, but more aggressive)
            let escalation_steps = [0u8, 10u8, 20u8];
            let mut included = false;

            for (attempt, extra_pct) in escalation_steps.iter().enumerate() {
                let effective_bribe = bribe_percentage.saturating_add(*extra_pct).min(95);

                match broadcaster.broadcast_bundle(&bundle, target_block).await {
                    Ok(_) => {
                        if attempt > 0 {
                            info!("[BACKRUN] Bundle broadcast OK (escalated: {}% -> {}%)",
                                bribe_percentage, effective_bribe);
                        } else {
                            info!("[BACKRUN] Bundle broadcast initiated (bribe: {}%)", effective_bribe);
                        }
                        tracker.mark_broadcasted(tx_hash_clone).await;
                        included = true;
                        break;
                    }
                    Err(e) => {
                        if attempt < escalation_steps.len() - 1 {
                            warn!("[BACKRUN] Broadcast attempt {} failed (bribe {}%), escalating: {}",
                                attempt + 1, effective_bribe, e);
                            tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;
                        } else {
                            error!("[BACKRUN] Bundle broadcast failed after {} attempts: {}",
                                attempt + 1, e);
                        }
                    }
                }
            }

            if !included {
                tracker.mark_failed_with_kind(tx_hash_clone, crate::executor::bundle_tracker::BundleFailureKind::BroadcastRejected).await;
                retry_queue.enqueue(bundle, target_block).await;
            }
        });

        Ok(Some(tx_hash))
    }

    /// Execute arbitrage through the selected flash-loan provider.
    /// The provider-specific callback borrows tokens, runs the packed swaps,
    /// repays principal plus any provider fee, and enforces the profit floor.
    pub async fn execute_with_flash_loan(
        &self,
        strategy_name: &str,
        flash_provider: Option<String>,
        flash_token: Address,
        flash_amount: U256,
        mut targets: Vec<Address>,
        mut payloads: Vec<Bytes>,
        mut values: Vec<U256>,
        min_profit: U256,
        bribe_percentage: u8,
        target_block: u64,
        current_base_fee: u128,
        token_path: Vec<Address>,
        learning_metadata: Option<BundleMetadata>,
    ) -> Result<Option<TxHash>, String> {
        // --- 1. Safety Checks ---
        let dry_run_mode = self.config.dry_run;
        let skip_preflight_for_strategy = Self::should_skip_preflight_for_strategy(strategy_name);
        if dry_run_mode {
            info!("[DRY RUN] Candidate received; running local flash-loan preflight:");
            info!("   Strategy: {}", strategy_name);
            info!(
                "   Flash: {} raw token units (token={}) provider={} (requested; resolved before encoding)",
                flash_amount,
                flash_token,
                flash_provider.as_deref().unwrap_or("auto"),
            );
            info!("   Targets: {} swaps", targets.len());
            info!("   MinProfit: {} wei", min_profit);
        }

        if !dry_run_mode {
            self.gas_sanity_check(current_base_fee).await?;
        }

        if min_profit.is_zero() {
            return Ok(None);
        }
        Self::maybe_prepend_permit_precall(&mut targets, &mut payloads, &mut values);

        // --- 3. Encode flash loan calldata ---
        use super::flashloan_router::{FlashLoanRouter, FlashKind};
        // Resolve flash provider: explicit choice from strategy → use it; else probe Balancer vs Aave.
        let provider_was_explicit = flash_provider.is_some();
        let flash_kind = if let Some(provider_name) = &flash_provider {
            match FlashKind::try_from_provider_name(provider_name) {
                Some(kind) => kind,
                None => {
                    warn!("[FLASH-PROVIDER-GUARD] strategy={} unknown provider={}", strategy_name, provider_name);
                    return Ok(None);
                }
            }
        } else {
            let prefer_aave_for_non_weth = Self::env_bool("FLASH_NON_WETH_USE_AAVE", true);
            match self
                .probe_flash_provider_compatibility(
                    flash_token,
                    flash_amount,
                    prefer_aave_for_non_weth,
                )
                .await
            {
                Ok(true) => {
                    // Aave's premium is paid in the borrowed token and is not
                    // represented in the legacy strategies that leave the
                    // provider unset. Do not let a compatibility probe silently
                    // change a zero-fee profitability estimate into an Aave
                    // transaction; only strategies that explicitly selected
                    // Aave may use that provider.
                    if !provider_was_explicit {
                        warn!(
                            "[FLASH-PROVIDER-GUARD] strategy={} auto-selected Aave without provider-aware fee economics; skipping",
                            strategy_name
                        );
                        return Ok(None);
                    }
                    FlashKind::Aave
                }
                Ok(false) => FlashKind::Balancer,
                Err(e) => {
                    warn!(
                        "[FLASH-PROBE-REJECT] strategy={} token={} amount_wei={} reason={}",
                        strategy_name, flash_token, flash_amount, e
                    );
                    return Ok(None);
                }
            }
        };
        info!(
            "[FLASH-PROVIDER] strategy={} selected={:?} explicit={}",
            strategy_name, flash_kind, provider_was_explicit
        );
        let payloads_raw: Vec<Vec<u8>> = payloads.iter().map(|b| b.to_vec()).collect();
        let v2_mode = Self::use_v2_contract();
        if !v2_mode && !flash_kind.supported_by_v1() {
            warn!("[V1-FLASH-PROVIDER-GUARD] strategy={} provider={:?} requires the V2 contract", strategy_name, flash_provider);
            return Ok(None);
        }

        // V4 FREE-FLASH: borrow from the V4 PoolManager with zero fee inside
        // executeV4()'s unlock context instead of a Balancer/Aave flash loan. Saves
        // the flash callback round-trip + any provider fee (the competitor pattern).
        // Gated: only WETH borrows on the V2 contract, and only when the inner route
        // does NOT itself touch the V4 PoolManager (V4 swap hops need their own
        // settle/take, handled separately).
        let weth_addr: Address = "C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2".parse().unwrap();
        if !v2_mode && flash_token != weth_addr {
            warn!("[V1-TOKEN-GUARD] strategy={} borrow token {} needs V2 token-denominated profit accounting", strategy_name, flash_token);
            return Ok(None);
        }
        let v4_pm_addr: Address = "000000000004444c5dc75cB358380D2e3dE08A90".parse().unwrap();
        let universal_router: Address = "66a9893cC07D91D95644AEDD05D03f95e1dBA8Af".parse().unwrap();
        // Free-flash (executeV4 unlock) must NOT contain a UR call (UR opens its own
        // unlock → AlreadyUnlocked). So free-flash only for pure V2/V3 WETH routes.
        let v4_free_flash = Self::env_bool("ENABLE_V4_FREE_FLASH", false)
            && v2_mode
            && flash_token == weth_addr
            && !targets.iter().any(|t| *t == v4_pm_addr || *t == universal_router);
        let estimated_gas_for_bid = 160_000u64
            .saturating_add((targets.len() as u64).saturating_mul(110_000));
        let priority_floor = (self.config.executor.priority_fee as u128)
            .saturating_mul(1_000_000_000);
        let estimated_gas_price = Self::next_block_base_fee_bound(current_base_fee)
            .saturating_add(priority_floor);
        let estimated_gas_cost = U256::from(estimated_gas_for_bid)
            .saturating_mul(U256::from(estimated_gas_price));
        let contract_bribe_pct = if v2_mode && flash_token == weth_addr {
            Self::margin_based_bribe_pct(min_profit, estimated_gas_cost)
                .min(bribe_percentage)
                .min(Self::max_builder_bribe_pct())
        } else {
            0
        };
        let keep_wei = self.minimum_net_profit_eth_wei()?;
        let contract_min_profit = self.eth_wei_to_token_units(
            Self::contract_retained_profit_floor_eth(keep_wei),
            flash_token,
        )?;

        // V4 SWAP-VENUE GUARD: a route that swaps THROUGH a V4 pool emits a bare
        // PoolManager.swap() whose output is only known on-chain. Clearing V4's delta
        // requires take()-ing the exact dynamic amount, which the contract's opaque
        // packed-call executor cannot compute → such routes always revert (ManagerLocked
        // outside unlock, or CurrencyNotSettled inside). Skip them here to avoid burning
        // REVM cycles. (Executing V4 swap hops needs a contract-side v4SwapExactIn that
        // reads currencyDelta — a contract upgrade, tracked separately.)
        if !v4_free_flash && targets.iter().any(|t| *t == v4_pm_addr) {
            warn!(
                "[V4-VENUE-SKIP] strategy={} route swaps through a V4 pool — not executable until contract has a delta-aware V4 swap fn (skipping)",
                strategy_name
            );
            return Ok(None);
        }

        let calldata_bytes = if v4_free_flash {
            info!(
                "[V4-FREEFLASH] borrow=WETH amount_wei={} hops={} (zero-fee V4 take/settle)",
                flash_amount, targets.len()
            );
            let v4_data = crate::executor::swap_encoder::build_v4_freeflash_packed(
                flash_token,
                flash_amount,
                targets.clone(),
                payloads.clone(),
                values.clone(),
                self.contract_address,
                &token_path,
            ).map_err(|error| error.to_string())?;
            UltraContractEncoder::encode_execute_v4_freeflash(
                v4_data, contract_min_profit, contract_bribe_pct,
            ).to_vec()
        } else {
            FlashLoanRouter::build_flashloan_calldata(
                flash_kind, v2_mode,
                flash_token, flash_amount,
                targets.clone(), payloads_raw.clone(), values.clone(),
                contract_min_profit, contract_bribe_pct, &token_path,
            ).map_err(|error| error.to_string())?
        };
        // --- 3. V63: SNIPER SIMULATION WITH SLIPPAGE RETRY ---
        // Fast execution pre-flight to ensure success. The simulator selects
        // node eth_call for executor entrypoints and local REVM for other txs.
        // If K-error is detected, we try reducing the input by 10% once (Slippage Scaler).
        let mut current_flash_amount = flash_amount;
        let mut current_calldata = Bytes::from(calldata_bytes);
        let mut exact_gas_estimate: Option<u64> = None;
        let mut simulated_calldata_hash: Option<alloy::primitives::B256> = None;
        let mut expected_deltas: Option<Vec<(Address, crate::simulator::PoolDelta)>> = None;
        let signer = self.pick_signer();
        let sender = signer.address();
        let mut attempts = 0;
        let pool_addresses: Vec<Address> = targets.iter().copied().collect();
        let route_v2_pools = execution_v2_pools(self.state.as_ref(), &targets, &payloads);

        if let Err(error) =
            validate_execution_v2_factories(&self.provider, self.state.as_ref(), &route_v2_pools)
                .await
        {
            warn!(
                "[V2-FACTORY-GUARD] strategy={} preflight_skipped error={}",
                strategy_name, error
            );
            return Ok(None);
        }

        if let Some(pool) = route_v2_pools
            .iter()
            .copied()
            .find(|pool| super::pool_revert_cooldown::is_in_revert_cooldown(*pool))
        {
            warn!(
                "[POOL-COOLDOWN-SKIP] strategy={} pool={} reason=recent_v2_k_revert",
                strategy_name, pool
            );
            return Ok(None);
        }

        let trace_reverts_enabled =
            std::env::var("MEV_TRACE_REVERTS").is_ok_and(|value| value.eq_ignore_ascii_case("true"));
        let (target_summary, omitted_targets, route_v2_summary, omitted_v2_pools) =
            if trace_reverts_enabled {
                let target_summary = targets
                    .iter()
                    .zip(payloads.iter())
                    .enumerate()
                    .take(MAX_TRACE_TARGETS)
                    .map(|(index, (target, payload))| {
                        let selector = payload
                            .get(..4)
                            .map(hex::encode)
                            .unwrap_or_else(|| "".to_string());
                        format!("{}:{}:0x{}", index, target, selector)
                    })
                    .collect::<Vec<_>>()
                    .join(" | ");
                let route_v2_summary = route_v2_pools
                    .iter()
                    .take(MAX_TRACE_TARGETS)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                (
                    target_summary,
                    targets.len().saturating_sub(MAX_TRACE_TARGETS),
                    route_v2_summary,
                    route_v2_pools.len().saturating_sub(MAX_TRACE_TARGETS),
                )
            } else {
                (String::new(), 0, String::new(), 0)
            };
        if trace_reverts_enabled {
            info!(
                "[V63-TARGETS] strategy={} targets=[{}] omitted_targets={} v2_pools=[{}] omitted_v2_pools={}",
                strategy_name,
                target_summary,
                omitted_targets,
                route_v2_summary,
                omitted_v2_pools
            );
        }

        while attempts < 2 {
            let simulation_stage = RevmSimulator::simulation_stage(&current_calldata);
            let rpc_prestate_tag = if simulation_stage == "node_eth_call" {
                "pending"
            } else {
                "not_applicable"
            };
            info!(
                "[V63-SIM] stage={} rpc_prestate_tag={} simulator_head={} strategy={} attempt={} target_block={} flash_token={} flash_amount_raw={} calldata_len={}",
                simulation_stage,
                rpc_prestate_tag,
                self.simulator.current_block(),
                strategy_name,
                attempts + 1,
                target_block,
                flash_token,
                current_flash_amount,
                current_calldata.len()
            );

            match self.simulate_arbitrage_with_deltas(self.contract_address, current_calldata.clone(), sender) {
                Ok((_success, _profit, gas_used, deltas)) => {
                    let priority_floor = (self.config.executor.priority_fee as u128)
                        .saturating_mul(1_000_000_000);
                    let gas_cost_wei = U256::from(gas_used)
                        .saturating_mul(U256::from(
                            Self::next_block_base_fee_bound(current_base_fee)
                                .saturating_add(priority_floor),
                        ));
                    let required_profit_eth = Self::required_gross_profit_eth(
                        gas_cost_wei,
                        keep_wei,
                        contract_bribe_pct,
                    );
                    if min_profit <= required_profit_eth {
                        warn!("[PROFIT-FLOOR] strategy={} expected={:.6} ETH required_gross_gate={:.6} ETH; skipping",
                            strategy_name,
                            Self::u256_to_u128_saturating(min_profit) as f64 / 1e18,
                            Self::u256_to_u128_saturating(required_profit_eth) as f64 / 1e18);
                        return Ok(None);
                    }
                    exact_gas_estimate = Some(gas_used);
                    expected_deltas = if deltas.is_empty() { None } else { Some(deltas) };
                    simulated_calldata_hash = Some(alloy::primitives::keccak256(&current_calldata));
                    let simulation_stage = RevmSimulator::simulation_stage(&current_calldata);
                    info!("[V63-SIM] retained_floor stage={} PASSED - attempt={} gas={} contract_retained_floor={} token={} contract_bribe_pct={} calldata_hash={:#x}",
                        simulation_stage, attempts + 1, gas_used, contract_min_profit, flash_token, contract_bribe_pct, alloy::primitives::keccak256(&current_calldata));
                    break;
                }
                Err(e) => {
                    let short_err = format!("{}", e);
                    let decoded = if short_err.contains("require(\"") {
                        short_err.split("require(\"").nth(1).unwrap_or("").split('"').next().unwrap_or("unknown").to_string()
                    } else if short_err.contains(":") {
                        short_err.split(':').last().unwrap_or(&short_err).trim().to_string()
                    } else {
                        short_err.clone()
                    };

                    let is_k_error = short_err.contains("UniswapV2: K") || decoded.contains("UniswapV2: K");
                    // Executor contracts wrap nested pool errors in this custom error,
                    // so the inner `UniswapV2: K` reason is not always in REVM output.
                    let is_wrapped_swap_failure =
                        error_is_wrapped_swap_failure(&short_err, &decoded);
                    let is_transfer_failed = short_err.to_ascii_uppercase().contains("TRANSFER_FAILED")
                        || decoded.to_ascii_uppercase().contains("TRANSFER_FAILED");
                    let is_empty_revert = short_err.contains("empty_revert(0 bytes)")
                        || decoded.contains("empty_revert(0 bytes)");
                    let should_trace = trace_reverts_enabled
                        && (is_k_error
                            || is_wrapped_swap_failure
                            || is_transfer_failed
                            || is_empty_revert);
                    let trace_failures = if should_trace {
                        let simulation_stage = RevmSimulator::simulation_stage(&current_calldata);
                        let calldata = current_calldata.as_ref();
                        let logged_calldata_len = calldata.len().min(MAX_TRACE_CALLDATA_BYTES);
                        let calldata_hex = hex::encode(&calldata[..logged_calldata_len]);
                        let calldata_truncated = logged_calldata_len < calldata.len();
                        let calldata_hash = hex::encode(
                            alloy::primitives::keccak256(calldata).as_slice(),
                        );
                        warn!(
                            "[V63-REPLAY] stage={} rpc_prestate_tag={} trace_prestate_tag=pending simulator_head={} strategy={} attempt={} target_block={} flash_token={} flash_amount_raw={} targets=[{}] omitted_targets={} v2_pools=[{}] omitted_v2_pools={} calldata_len={} calldata_truncated={} calldata_hex=0x{} calldata_keccak=0x{}",
                            simulation_stage,
                            if simulation_stage == "node_eth_call" { "pending" } else { "not_applicable" },
                            self.simulator.current_block(),
                            strategy_name,
                            attempts + 1,
                            target_block,
                            flash_token,
                            current_flash_amount,
                            target_summary,
                            omitted_targets,
                            route_v2_summary,
                            omitted_v2_pools,
                            calldata.len(),
                            calldata_truncated,
                            calldata_hex,
                            calldata_hash
                        );
                        let failures = self
                            .trace_executor_reverts(
                                self.contract_address,
                                current_calldata.clone(),
                                sender,
                            )
                            .await;
                        for (depth, target, detail) in &failures {
                            warn!(
                                "[EXEC-CALL-TRACE] depth={} target={} route_v2={} {}",
                                depth,
                                target,
                                route_v2_pools.contains(target),
                                detail
                            );
                        }
                        failures
                    } else {
                        Vec::new()
                    };
                    let is_insufficient_repayment = short_err.contains("InsufficientRepayment") || decoded.contains("InsufficientRepayment");
                    if is_transfer_failed {
                        warn!(
                            "[TRANSFER-FAILURE] strategy={} route-level transfer failure; keeping token universe intact and cooling only route pools",
                            strategy_name
                        );
                    }
                    if is_insufficient_repayment {
                        warn!(
                            "[REPAYMENT-FAILURE] strategy={} simulated route failed repayment; keeping token universe intact",
                            strategy_name
                        );
                    }

                    if is_k_error && attempts == 0 {
                        warn!("[V63-RETRY] K-error detected - scaling down input by 10% for attempt 2");
                        current_flash_amount = (current_flash_amount * U256::from(90u64)) / U256::from(100u64);

                        // Re-encode with smaller amount via central dispatcher.
                        let calldata_bytes_retry = if v4_free_flash {
                            let v4_data = crate::executor::swap_encoder::build_v4_freeflash_packed(
                                flash_token, current_flash_amount, targets.clone(), payloads.clone(),
                                values.clone(), self.contract_address, &token_path,
                            ).map_err(|error| error.to_string())?;
                            UltraContractEncoder::encode_execute_v4_freeflash(
                                v4_data, contract_min_profit, contract_bribe_pct,
                            ).to_vec()
                        } else {
                            FlashLoanRouter::build_flashloan_calldata(
                                flash_kind, v2_mode,
                                flash_token, current_flash_amount,
                                targets.clone(),
                                payloads.iter().map(|b| b.to_vec()).collect(),
                                values.clone(),
                                contract_min_profit, contract_bribe_pct, &token_path,
                            ).map_err(|error| error.to_string())?
                        };
                        current_calldata = Bytes::from(calldata_bytes_retry);
                        attempts += 1;
                        continue;
                    }

                    if is_k_error || is_wrapped_swap_failure || is_transfer_failed {
                        // Swap subcall failures are ambiguous, so suppress only the V2
                        // pools in this route and only briefly. Do not blacklist tokens:
                        // stale state, transfer taxes, or amount estimates can all fail.
                        let exact_failed_v2_pool = trace_failures
                            .iter()
                            .rev()
                            .find(|(_, address, _)| route_v2_pools.contains(address))
                            .map(|(_, address, _)| *address);
                        // A wrapped SwapFailed() can originate from any venue or
                        // intermediate router. Cool only an exact traced V2 pool;
                        // use the route fallback only when the revert explicitly
                        // identifies the Uniswap V2 K invariant.
                        let pools_to_cool = if let Some(address) = exact_failed_v2_pool {
                            vec![address]
                        } else if is_k_error {
                            route_v2_pools.clone()
                        } else {
                            Vec::new()
                        };
                        let cooldown_secs =
                            super::pool_revert_cooldown::revert_cooldown_seconds();
                        let marked = super::pool_revert_cooldown::mark_failed_v2_pools(
                            &pools_to_cool,
                            std::time::Duration::from_secs(cooldown_secs),
                        );
                        if marked > 0 {
                            warn!(
                                "[POOL-COOLDOWN] strategy={} pools={} exact_failed_pool={} reason={} duration_secs={}",
                                strategy_name,
                                marked,
                                exact_failed_v2_pool
                                    .map(|address| address.to_string())
                                    .unwrap_or_else(|| "route_fallback".to_string()),
                                if is_k_error {
                                    "v2_k_revert"
                                } else if is_transfer_failed {
                                    "transfer_failed"
                                } else {
                                    "wrapped_swap_failed"
                                },
                                cooldown_secs
                            );
                        } else if !route_v2_pools.is_empty() && !is_k_error {
                            debug!(
                                "[POOL-COOLDOWN-SKIP] strategy={} reason=wrapped_revert_without_exact_v2_pool_trace",
                                strategy_name
                            );
                        }
                    }

                    warn!(
                        "[V63-FAIL] stage={} execution simulation failed: {} | attempt={}",
                        RevmSimulator::simulation_stage(&current_calldata),
                        decoded,
                        attempts + 1
                    );
                    return Err(format!("V63 execution simulation failed: {}", decoded));
                }
            }
        }

        let calldata = current_calldata;
        let flash_amount = current_flash_amount;

        // V22/V34: Slippage guard HARD for flash loan with validation cache
        let pools_fresh = pool_addresses.iter().all(|addr| {
            if let Some(cached) = self.validation_cache.get_pool_fresh(addr) {
                return cached;
            }
            let fresh = match self.state.get_pool(addr) {
                Some(p) => {
                    let current_block = self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed);
                    current_block.checked_sub(p.last_updated_block)
                        .map(|age| age <= 2)
                        .unwrap_or(false)
                }
                None => true,
            };
            self.validation_cache.set_pool_fresh(*addr, fresh);
            fresh
        });
        if !pools_fresh {
            if skip_preflight_for_strategy {
                warn!(
                    "[PREFLIGHT-SKIP] strategy={} gate=slippage_guard mode=temporary_skip_list",
                    strategy_name
                );
            } else {
                let mode = if dry_run_mode { "dry_run" } else { "live" };
                warn!(
                    "[PREFLIGHT-REJECT] strategy={} gate=slippage_guard mode={} reason=stale_pool_state",
                    strategy_name, mode
                );
                return Err("preflight slippage guard failed: stale pool state".to_string());
            }
        }

        info!(
            "[FLASH] Encoded provider={:?} calldata_bytes={} flash_amount_raw={}",
            flash_kind,
            calldata.len(),
            flash_amount
        );

        let heuristic_gas_limit = ((50_000 + 150_000 + (targets.len() as u64) * 80_000) as f64
            * Self::gas_limit_buffer_mult())
            .ceil() as u64;
        let gas_limit = exact_gas_estimate
            .map(|v| ((v as f64 * Self::gas_limit_buffer_mult()).ceil() as u64).clamp(220_000, 4_000_000))
            .unwrap_or(heuristic_gas_limit.min(4_000_000));
        let gas_source = if exact_gas_estimate.is_some() {
            "exact_node_estimate"
        } else {
            "heuristic"
        };
        info!(
            "[EXEC-VALIDATION] stage=gas_limit source={} estimated_gas_used={:?} buffer_multiplier={:.3} final_gas_limit={} minimum_gas_limit=220000 maximum_gas_limit=4000000",
            gas_source,
            exact_gas_estimate,
            Self::gas_limit_buffer_mult(),
            gas_limit,
        );
        // Cost is charged on gas USED, not the buffered tx ceiling — unused gas is
        // refunded (you only pay base_fee+priority on gas actually consumed). Charging
        // the buffered `gas_limit` over-stated every opportunity's cost by the buffer
        // factor. Use the exact REVM/node estimate (raw) for the profit gate.
        let gas_for_cost = exact_gas_estimate
            .map(|v| v.clamp(120_000, 4_000_000))
            .unwrap_or_else(|| (50_000 + 150_000 + (targets.len() as u64) * 80_000).min(4_000_000));

        let eth_price = self.usd_oracle.get_eth_price_usd();
        if !eth_price.is_finite() || eth_price <= 0.0 {
            return Err("ETH/USD oracle is unavailable for profit and gas accounting".to_string());
        }
        info!("[BUILDER-PAYMENT] contract_coinbase_pct={}%; remaining bid uses bounded priority fee", contract_bribe_pct);

        // --- 4. Pre-flight Profit Check ---
        let priority_fee_wei = (self.config.executor.priority_fee as u128).saturating_mul(1_000_000_000u128);
        let gas_price_wei = current_base_fee.saturating_add(priority_fee_wei);
        let arb_gas_cost = U256::from(gas_for_cost) * U256::from(gas_price_wei);
        let direct_bribe_cost = if contract_bribe_pct > 0 {
            min_profit.saturating_mul(U256::from(contract_bribe_pct)) / U256::from(100u64)
        } else {
            U256::ZERO
        };
        let total_cost_wei = arb_gas_cost + direct_bribe_cost;

        // --- 4a-pre. Phantom sanity cap. From a flash-funded position NO real arb nets
        // double-digit ETH — such a number means a pool was mispriced in the sim (stale/
        // corrupt state fooling REVM, e.g. the recurring ~236 ETH AtomicArb_6hop on SHIB).
        // It would revert at the builder's re-sim anyway ($0), but rejecting it here stops
        // the submission spam + misleading logs. DEFINITIVE, not a heuristic: real opps are
        // sub-ETH, so this can never drop a genuine opportunity. Env-tunable.
        let max_sane_profit_eth: f64 = std::env::var("MAX_SANE_PROFIT_ETH")
            .ok().and_then(|v| v.parse().ok()).unwrap_or(10.0);
        let max_sane_profit_wei = U256::from((max_sane_profit_eth * 1e18) as u128);
        if min_profit > max_sane_profit_wei {
            warn!("[PHANTOM-CAP] Rejected absurd profit {:.2} ETH (> {} ETH = mispriced pool/phantom) strategy={}",
                Self::u256_to_u128_saturating(min_profit) as f64 / 1e18, max_sane_profit_eth, strategy_name);
            return Ok(None);
        }

        // --- 4a. Strict profit gate: require net >= 1.05× gas cost to absorb base-fee variance ---
        // net_profit = min_profit - total_cost_wei; gate: net >= total_cost_wei * 0.05
        let net_profit_raw = if min_profit > total_cost_wei { min_profit - total_cost_wei } else { U256::ZERO };
        let min_net_threshold = (total_cost_wei * U256::from(5u64) / U256::from(100u64))
            .max(keep_wei);
        if net_profit_raw < min_net_threshold || min_profit <= total_cost_wei {
            warn!("[STRICT-GATE] Rejected: profit {:.6} ETH, cost {:.6} ETH, net {:.6} ETH < 1.05x threshold",
                Self::u256_to_u128_saturating(min_profit) as f64 / 1e18,
                Self::u256_to_u128_saturating(total_cost_wei) as f64 / 1e18,
                Self::u256_to_u128_saturating(net_profit_raw) as f64 / 1e18,
            );
            return Ok(None);
        }

        // --- 5. Build Transaction ---
        let net_profit = net_profit_raw;

        // --- Probabilistic bribe scaling: bid aggressively only when margin justifies it ---
        let margin_bps = if total_cost_wei > U256::ZERO {
            Self::u256_to_u128_saturating(net_profit * U256::from(10_000u64) / total_cost_wei)
        } else { 10_000u128 };
        
        let dynamic_bribe_pct: u64 = match margin_bps {
            m if m < 5_000  => 25,
            m if m < 20_000 => 40,
            _               => 50,
        };

        let bounded_bribe = self.bidding_manager.bound_margin_bribe_pct(
            dynamic_bribe_pct as u8,
            bribe_percentage.min(Self::max_builder_bribe_pct()),
        );
        let effective_bribe_pct = bounded_bribe as u64;
        let external_bribe_pct = if contract_bribe_pct > 0 { 0 } else { effective_bribe_pct };

        info!("[BOUNDED-BID] margin_bps={} margin_policy={} external={} contract_direct={}%",
            margin_bps, dynamic_bribe_pct, external_bribe_pct, contract_bribe_pct);

        let bid_budget = net_profit.saturating_sub(keep_wei);
        let bribe_wei = (bid_budget * U256::from(external_bribe_pct)) / U256::from(100u64);
        let priority_per_gas_wei = if gas_limit > 0 {
            bribe_wei / U256::from(gas_limit)
        } else {
            U256::ZERO
        };
        let floor_wei = U256::from(priority_fee_wei);
        let target_priority_wei = priority_per_gas_wei.max(floor_wei);
        let target_priority_gwei = Self::u256_to_u128_saturating(target_priority_wei / U256::from(1_000_000_000u64));
        
        let (max_fee_per_gas, max_priority_fee, fee_mode) = self
            .fee_caps_for_submission(current_base_fee, target_priority_gwei, sender, gas_limit)
            .await;
        info!(
            "[EXEC-VALIDATION] stage=fee_envelope mode={} target_block={} current_base_fee_wei={} target_priority_gwei={} max_fee_per_gas_wei={} max_priority_fee_per_gas_wei={} gas_limit={} max_gas_reserve_wei={} value_wei=0",
            fee_mode,
            target_block,
            current_base_fee,
            target_priority_gwei,
            max_fee_per_gas,
            max_priority_fee,
            gas_limit,
            U256::from(gas_limit).saturating_mul(U256::from(max_fee_per_gas)),
        );

        // Keep the on-chain retained-profit floor independent of gas and bid.
        // These costs stay in the off-chain gross-profit gate; they must not be
        // folded into the contract's post-repayment/post-bribe minProfit value.
        let actual_gas_price = Self::next_block_base_fee_bound(current_base_fee)
            .saturating_add(max_priority_fee)
            .min(max_fee_per_gas);
        let min_keep_wei = keep_wei;
        let required_profit_eth = Self::required_gross_profit_eth(
            U256::from(gas_for_cost).saturating_mul(U256::from(actual_gas_price)),
            min_keep_wei,
            contract_bribe_pct,
        );
        if min_profit <= required_profit_eth {
            warn!("[STRICT-FEE-GATE] strategy={} expected={:.6} ETH cannot cover final gas/bid gross floor={:.6} ETH",
                strategy_name,
                Self::u256_to_u128_saturating(min_profit) as f64 / 1e18,
                Self::u256_to_u128_saturating(required_profit_eth) as f64 / 1e18);
            return Ok(None);
        }
        if simulated_calldata_hash != Some(alloy::primitives::keccak256(&calldata)) {
            return Err("final dispatch calldata differs from the successful preflight calldata".to_string());
        }

        let actual_arb_gas_cost = U256::from(gas_for_cost) * U256::from(actual_gas_price);
        let actual_total_cost = actual_arb_gas_cost + direct_bribe_cost;
        let actual_net = min_profit.saturating_sub(actual_total_cost);
        if actual_net < min_keep_wei {
            warn!("[STRICT-FEE-GATE] strategy={} final priority={} gwei leaves {:.6} ETH below retained-profit threshold",
                strategy_name,
                max_priority_fee / 1_000_000_000,
                Self::u256_to_u128_saturating(actual_net) as f64 / 1e18);
            return Ok(None);
        }
        info!(
            "[FLASH] gas_source={} fee_mode={} gas_used_for_cost={} gas_limit={} net_profit_eth={:.6} target_priority_gwei={} final_priority_gwei={} max_fee_gwei={:.6}",
            gas_source,
            fee_mode,
            gas_for_cost,
            gas_limit,
            Self::u256_to_u128_saturating(net_profit) as f64 / 1e18,
            target_priority_gwei,
            max_priority_fee / 1_000_000_000u128,
            max_fee_per_gas as f64 / 1e9
        );
        let sender = signer.address();

        // The old V1 "sweetener" sent ETH to the dead address, so it consumed
        // value and a nonce without paying the builder. Use one transaction; the
        // bounded EIP-1559 priority bid is the only wallet-paid builder incentive.
        let arb_nonce = self.nonce_manager.reserve_n_nonces(sender, 1).await
            .map_err(|e| {
                format!("Nonce reservation failed: {}", e)
            })?;

        let tx_request = self
            .tx_builder
            .build_arbitrage_tx(
                self.contract_address,
                calldata.clone(),
                gas_limit,
                max_fee_per_gas,
                max_priority_fee,
                sender,
                Some(arb_nonce),
            )
            .await
            .map_err(|e| {
                let nm = self.nonce_manager.clone();
                tokio::spawn(async move { nm.mark_failure(sender).await; });
                format!("Failed to build tx: {}", e)
            })?;

        info!(
            "[EXEC-VALIDATION] stage=final_tx_built from={} to={:?} nonce={:?} chain_id={:?} value_wei={} gas_limit={:?} max_fee_per_gas_wei={:?} max_priority_fee_per_gas_wei={:?} calldata_len={} calldata_hash={:#x} expected_gas_used={} expected_gross_profit_wei={} expected_net_profit_wei={}",
            tx_request.from.unwrap_or_default(),
            tx_request.to,
            tx_request.nonce,
            tx_request.chain_id,
            tx_request.value.unwrap_or_default(),
            tx_request.gas,
            tx_request.max_fee_per_gas,
            tx_request.max_priority_fee_per_gas,
            calldata.len(),
            alloy::primitives::keccak256(&calldata),
            gas_for_cost,
            min_profit,
            actual_net,
        );

        self.simulator.diagnose_final_transaction_request(&tx_request);
        // --- 6b. Sign Arb Tx ---
        let signed_tx_bytes = match signer.sign_transaction(tx_request).await {
            Ok(signed) => signed,
            Err(error) => {
                self.nonce_manager.mark_failure(sender).await;
                return Err(format!("Signing failed: {}", error));
            }
        };

        let tx_hash: TxHash = alloy::primitives::keccak256(signed_tx_bytes.as_ref()).into();
        info!("[FLASH] Arb Tx hash: 0x{}", hex::encode(tx_hash.as_slice()));

        // --- 7. Build Bundle ---
        let mut bundle = Bundle::new(target_block);
        bundle.add_transaction(signed_tx_bytes, gas_limit);
        // Do not mark this as an allowed revert. A private bundle can still mine
        // an allowed revert, which would charge us gas despite making no profit.
        bundle.refund_percent = Some(90);
        bundle.refund_recipient = Some(sender);

        let live_submission_enabled = self.live_submission_enabled();
        if !live_submission_enabled {
            self.nonce_manager.mark_failure(sender).await;
            if dry_run_mode {
                info!(
                    "[DRY RUN] local_preflight_passed=true relay_simulation=not_run broadcast_skipped=true target_block={}",
                    target_block
                );
            }
            info!(
                "[SAFE-GATE] strategy={} target_block={} local_simulation_passed=true broadcast_skipped=true",
                strategy_name,
                target_block
            );
            return Ok(None);
        }

        // --- 8. Broadcast with Sniping Delay ---
        let block_start = *self.state.block_start_time.read();
        let sniping_delay_ms = self.bidding_manager.get_sniping_delay(block_start.elapsed().as_millis() as u64);
        
        info!("[FLASH] Sniping delay: {}ms (slot_elapsed={}ms)", 
            sniping_delay_ms, block_start.elapsed().as_millis());

        let bundle_for_send = bundle.clone();
        let bundle_fingerprint = hex::encode(alloy::primitives::keccak256(bundle.transactions[0].as_ref()).as_slice());
        if sniping_delay_ms > 0 {
            tokio::time::sleep(tokio::time::Duration::from_millis(sniping_delay_ms)).await;
        }

        info!(
            "[RELAY-SIM] stage=relay_bundle_simulation target_block={} tx_count={}",
            target_block,
            bundle_for_send.transactions.len()
        );
        if let Err(simulation_error) = self
            .broadcaster
            .simulate_bundle(&bundle_for_send, target_block)
            .await
        {
            self.nonce_manager.mark_failure(sender).await;
            warn!(
                "[RELAY-SIM] rejected finalized flash bundle target_block={}: {}",
                target_block, simulation_error
            );
            return Err(format!(
                "finalized flash bundle relay simulation rejected before broadcast: {}",
                simulation_error
            ));
        }
        info!(
            "[RELAY-SIM] passed target_block={} tx_count={}",
            target_block,
            bundle_for_send.transactions.len()
        );

        self.bundle_tracker.track(tx_hash, target_block).await;
        if let Some(calldata_hash) = simulated_calldata_hash {
            self.bundle_tracker
                .set_execution_calldata_hash(tx_hash, calldata_hash)
                .await;
        }
        if let Some(metadata) = learning_metadata {
            self.bundle_tracker.set_metadata(tx_hash, metadata).await;
        }
        if let Some(deltas) = expected_deltas {
            self.bundle_tracker.set_expected_deltas(tx_hash, deltas).await;
        }
        match self.broadcaster.broadcast_bundle(&bundle_for_send, target_block).await {
            Ok(()) => {
                self.bundle_tracker.mark_broadcasted(tx_hash).await;
                info!("[FLASH] Bundle accepted by at least one relay fp=0x{}", bundle_fingerprint);
                Ok(Some(tx_hash))
            }
            Err(e) => {
                self.nonce_manager.mark_failure(sender).await;
                self.bundle_tracker.mark_failed_with_kind(
                    tx_hash,
                    crate::executor::bundle_tracker::BundleFailureKind::BroadcastRejected,
                ).await;
                Err(format!("flash bundle was not accepted by any relay: {}", e))
            }
        }
    }

    /// Execute backrun bundle with Balancer flash loan
    /// Bundle: [victim_raw_tx, our_flash_loan_tx]
    pub async fn execute_backrun_with_flash_loan(
        &self,
        victim_raw_tx: Bytes,
        flash_provider: Option<String>,
        flash_token: Address,
        flash_amount: U256,
        mut targets: Vec<Address>,
        mut payloads: Vec<Bytes>,
        mut values: Vec<U256>,
        min_profit: U256,
        bribe_percentage: u8,
        target_block: u64,
        current_base_fee: u128,
        token_path: Vec<Address>,
        learning_metadata: Option<BundleMetadata>,
    ) -> Result<Option<TxHash>, String> {
        if self.config.dry_run {
            info!("[DRY RUN] Backrun candidate received; victim-first bundle simulation was not run:");
            info!("   Victim raw tx: {} bytes", victim_raw_tx.len());
            info!(
                "   Flash: {} raw token units (token={}) provider={} (requested; victim-first simulation is skipped in dry-run)",
                flash_amount,
                flash_token,
                flash_provider.as_deref().unwrap_or("auto"),
            );
            info!("   Targets: {} swaps", targets.len());
            info!("   MinProfit: {} wei", min_profit);
            return Ok(None);
        }

        self.gas_sanity_check(current_base_fee).await?;

        if victim_raw_tx.is_empty() || min_profit.is_zero() {
            return Err("backrun requires victim bytes and a positive ETH-denominated profit estimate".to_string());
        }
        Self::maybe_prepend_permit_precall(&mut targets, &mut payloads, &mut values);

        use super::flashloan_router::{FlashKind, FlashLoanRouter, WETH};
        let v4_pm: Address = address!("000000000004444c5dc75cB358380D2e3dE08A90");
        if targets.iter().any(|target| *target == v4_pm) {
            return Err("V4 swap routes are not executable by the current flash-loan contract".to_string());
        }
        let v2_mode = Self::use_v2_contract();
        let flash_kind = match flash_provider.as_deref() {
            Some(name) => FlashKind::try_from_provider_name(name)
                .ok_or_else(|| format!("unknown flash provider: {}", name))?,
            None => FlashKind::Balancer,
        };
        if !v2_mode && !flash_kind.supported_by_v1() {
            return Err(format!(
                "flash provider {:?} requires the V2 executor contract",
                flash_provider.as_deref().unwrap_or("unknown")
            ));
        }
        if !v2_mode && flash_token != WETH {
            return Err("the configured V1 contract only measures ETH/WETH profit; token-denominated backruns require the V2 deployment".to_string());
        }
        let mut contract_bribe_pct = if v2_mode && flash_token == WETH {
            bribe_percentage.min(Self::max_builder_bribe_pct())
        } else {
            0
        };
        let keep_wei = self.minimum_net_profit_eth_wei()?;
        let contract_min_profit = self.eth_wei_to_token_units(
            Self::contract_retained_profit_floor_eth(keep_wei),
            flash_token,
        )?;
        let payloads_raw: Vec<Vec<u8>> = payloads.iter().map(|b| b.to_vec()).collect();
        let mut calldata = Bytes::from(FlashLoanRouter::build_flashloan_calldata(
            flash_kind,
            v2_mode,
            flash_token,
            flash_amount,
            targets.clone(),
            payloads_raw.clone(),
            values.clone(),
            contract_min_profit,
            contract_bribe_pct,
            &token_path,
        ).map_err(|error| error.to_string())?);

        let pool_addresses: Vec<Address> = targets.iter().copied().collect();
        let route_v2_pools = execution_v2_pools(self.state.as_ref(), &targets, &payloads);
        if let Err(error) =
            validate_execution_v2_factories(&self.provider, self.state.as_ref(), &route_v2_pools)
                .await
        {
            warn!(
                "[V2-FACTORY-GUARD] backrun preflight_skipped error={}",
                error
            );
            return Ok(None);
        }

        // --- V21: REVM sim SKIPPED (stale state + flash loan complexity) ---
        let signer = self.pick_signer();
        let sender = signer.address();
        info!("[V22] Backrun+Flash: eth_call pre-check (soft - victim needed)");
        // V22: eth_call for backrun+flash (SOFT - needs victim impact)
        {
            use alloy::providers::Provider;
            use alloy::rpc::types::TransactionRequest;
            let tx_req = TransactionRequest::default()
                .from(sender)
                .to(self.contract_address)
                .input(alloy::rpc::types::TransactionInput::new(calldata.clone()))
                .gas_limit(8_000_000);
            match self.provider.call(tx_req).await {
                Ok(_) => info!("[V22-BACKRUN+FLASH] eth_call PASSED without victim - very strong!"),
                Err(e) => info!("[V22-BACKRUN+FLASH] eth_call failed without victim (expected): {}", e),
            }
        }

        // V22: Slippage guard HARD
        if !self.slippage_guard.validate_pools(&pool_addresses).await {
            warn!("[V22-HARD] Backrun+Flash slippage guard FAILED - REJECTING");
            return Err("V22 HARD: backrun+flash slippage guard failed".to_string());
        }

        // Build our flash loan transaction
        let swap_count = targets.len() as u64;
        let heuristic_gas_limit = ((50_000 + 200_000 + swap_count * 150_000) as f64
            * Self::gas_limit_buffer_mult())
            .ceil() as u64;
        let (gas_limit, gas_source) = self
            .estimate_gas_limit_with_buffer(
                sender,
                &calldata,
                heuristic_gas_limit,
                220_000,
                4_000_000,
            )
            .await;
        let target_block = target_block.max(self.state.latest_block.load(Ordering::Relaxed).saturating_add(1));
        let gas_for_cost = ((gas_limit as f64) / Self::gas_limit_buffer_mult().max(1.0)).ceil() as u64;
        let base_priority = (self.config.executor.priority_fee as u128).saturating_mul(1_000_000_000);
        let projected_base_fee = Self::next_block_base_fee_bound(current_base_fee);
        let preliminary_gas_cost = U256::from(gas_for_cost)
            .saturating_mul(U256::from(projected_base_fee.saturating_add(base_priority)));
        if contract_bribe_pct > 0 {
            contract_bribe_pct = Self::margin_based_bribe_pct(min_profit, preliminary_gas_cost)
                .min(bribe_percentage)
                .min(Self::max_builder_bribe_pct());
        }
        let base_gas_cost = U256::from(gas_for_cost)
            .saturating_mul(U256::from(
                projected_base_fee.saturating_add(base_priority),
            ));
        let base_required_profit = Self::required_gross_profit_eth(base_gas_cost, keep_wei, contract_bribe_pct);
        if min_profit <= base_required_profit {
            warn!("[BACKRUN-PROFIT-GATE] expected={:.6} ETH required={:.6} ETH; skipping victim bundle",
                Self::u256_to_u128_saturating(min_profit) as f64 / 1e18,
                Self::u256_to_u128_saturating(base_required_profit) as f64 / 1e18);
            return Ok(None);
        }
        let max_sane_profit_eth = Self::env_f64("MAX_SANE_PROFIT_ETH", 10.0, 0.01, 1_000.0);
        if min_profit > U256::from((max_sane_profit_eth * 1e18) as u128) {
            return Err(format!("backrun profit estimate exceeds MAX_SANE_PROFIT_ETH={:.2}", max_sane_profit_eth));
        }

        // WETH routes pay the builder once, directly in the contract. Other
        // borrow assets use a priority bid, bounded by the modeled retained profit.
        let external_bribe_pct = if contract_bribe_pct > 0 {
            0
        } else {
            bribe_percentage.min(Self::max_builder_bribe_pct())
        };
        let bid_budget = min_profit.saturating_sub(base_gas_cost).saturating_sub(keep_wei);
        let bribe_budget = bid_budget.saturating_mul(U256::from(external_bribe_pct)) / U256::from(100u64);
        let priority_per_gas = if gas_limit > 0 { bribe_budget / U256::from(gas_limit) } else { U256::ZERO };
        let priority_gwei = Self::u256_to_u128_saturating(priority_per_gas / U256::from(1_000_000_000u64));
        let target_priority_gwei = priority_gwei.max(self.config.executor.priority_fee as u128);
        let (max_fee_per_gas, max_priority_fee, fee_mode) = self
            .fee_caps_for_submission(current_base_fee, target_priority_gwei, sender, gas_limit)
            .await;

        let final_gas_cost = U256::from(gas_for_cost)
            .saturating_mul(U256::from(
                Self::next_block_base_fee_bound(current_base_fee)
                    .saturating_add(max_priority_fee)
                    .min(max_fee_per_gas),
            ));
        let required_profit_eth = Self::required_gross_profit_eth(final_gas_cost, keep_wei, contract_bribe_pct);
        if min_profit <= required_profit_eth {
            warn!("[BACKRUN-FEE-GATE] final fees require {:.6} ETH gross, estimate is {:.6} ETH",
                Self::u256_to_u128_saturating(required_profit_eth) as f64 / 1e18,
                Self::u256_to_u128_saturating(min_profit) as f64 / 1e18);
            return Ok(None);
        }
        calldata = Bytes::from(FlashLoanRouter::build_flashloan_calldata(
            flash_kind,
            v2_mode,
            flash_token,
            flash_amount,
            targets.clone(),
            payloads_raw,
            values.clone(),
            contract_min_profit,
            contract_bribe_pct,
            &token_path,
        ).map_err(|error| error.to_string())?);
        let execution_calldata_hash = alloy::primitives::keccak256(&calldata);
        info!(
            "[BACKRUN+FLASH] gas_source={} fee_mode={} gas_limit={} gas_cost_est={} contract_min_profit={} token={} direct_bribe_pct={} external_bribe_pct={} target_priority_gwei={} final_priority_gwei={} max_fee_gwei={:.6}",
            gas_source,
            fee_mode,
            gas_limit,
            gas_for_cost,
            contract_min_profit,
            flash_token,
            contract_bribe_pct,
            external_bribe_pct,
            target_priority_gwei,
            max_priority_fee / 1_000_000_000u128,
            max_fee_per_gas as f64 / 1e9
        );

        let tx_request = self.tx_builder
            .build_arbitrage_tx(
                self.contract_address, calldata, gas_limit,
                max_fee_per_gas, max_priority_fee, sender, None,
            ).await.map_err(|e| {
                let nm = self.nonce_manager.clone();
                tokio::spawn(async move { nm.mark_failure(sender).await; });
                format!("Failed to build tx: {}", e)
            })?;

        let signed_tx_bytes = match signer.sign_transaction(tx_request).await {
            Ok(signed) => signed,
            Err(error) => {
                self.nonce_manager.mark_failure(sender).await;
                return Err(format!("backrun signing failed: {}", error));
            }
        };

        let tx_hash: TxHash = alloy::primitives::keccak256(signed_tx_bytes.as_ref()).into();
        info!("[BACKRUN+FLASH] Tx hash: 0x{}", hex::encode(tx_hash.as_slice()));
        let mut bundle = Bundle::new(target_block);
        bundle.add_transaction(victim_raw_tx, 500_000);
        bundle.add_transaction(signed_tx_bytes, gas_limit);
        if let Err(e) = self.broadcaster.simulate_bundle(&bundle, target_block).await {
            self.nonce_manager.mark_failure(sender).await;
            return Err(format!("victim-first relay simulation rejected backrun bundle: {}", e));
        }
        if !self.live_submission_enabled() {
            self.nonce_manager.mark_failure(sender).await;
            info!("[SAFE-GATE] backrun strategy target_block={} exact_victim_bundle_simulation_passed=true broadcast_skipped=true",
                target_block);
            return Ok(None);
        }
        self.bundle_tracker.track(tx_hash, target_block).await;
        self.bundle_tracker
            .set_execution_calldata_hash(tx_hash, execution_calldata_hash)
            .await;
        if let Some(metadata) = learning_metadata {
            self.bundle_tracker.set_metadata(tx_hash, metadata).await;
        }
        match self.broadcaster.broadcast_bundle(&bundle, target_block).await {
            Ok(()) => {
                self.bundle_tracker.mark_broadcasted(tx_hash).await;
                info!("[BACKRUN+FLASH] bundle accepted by at least one relay; victim is ordered first");
                Ok(Some(tx_hash))
            }
            Err(e) => {
                self.nonce_manager.mark_failure(sender).await;
                self.bundle_tracker.mark_failed_with_kind(
                    tx_hash,
                    crate::executor::bundle_tracker::BundleFailureKind::BroadcastRejected,
                ).await;
                Err(format!("backrun bundle was not accepted by any relay: {}", e))
            }
        }
    }

    /// Get the contract address being used
    pub fn contract_address(&self) -> Address {
        self.contract_address
    }

    /// Get nonce manager reference (for external resync)
    pub fn nonce_manager(&self) -> Arc<NonceManager> {
        self.nonce_manager.clone()
    }

    /// Execute JIT Liquidity: 3-TX Flashbots bundle
    /// TX1: executeRaw(mint_packed) - mint narrow LP position (no profit check)
    /// TX2: victim's swap (passes through our liquidity, we earn fees)
    /// TX3: executeJitBurn(burn_packed) - decrease+collect+burn (with profit check)
    #[allow(unreachable_code)]
    pub async fn execute_jit_bundle(
        &self,
        victim_raw_tx: Bytes,
        mint_packed_calldata: Bytes,
        burn_packed_calldata: Bytes,
        min_profit: U256,
        bribe_percentage: u8,
        target_block: u64,
        current_base_fee: u128,
        estimated_gas: u64,
    ) -> Result<Option<TxHash>, String> {
        // --- 1. Safety Checks ---
        if self.config.dry_run {
            info!("[DRY RUN] JIT candidate received; bundle simulation and submission were not run:");
            info!("   Victim raw tx: {} bytes", victim_raw_tx.len());
            info!("   Mint calldata: {} bytes", mint_packed_calldata.len());
            info!("   Burn calldata: {} bytes", burn_packed_calldata.len());
            info!("   Bribe: {}%", bribe_percentage);
            info!("   MinProfit: {} wei", min_profit);
            return Ok(None);
        }

        return Err("legacy JIT submission is disabled until mint-victim-burn simulation and net-profit gas accounting are enforced".to_string());

        self.gas_sanity_check(current_base_fee).await?;

        if bribe_percentage < 5 {
            return Err(format!("Safety: bribePercentage too low: {}%", bribe_percentage));
        }
        if bribe_percentage > 80 {
            return Err(format!("Safety: bribePercentage too high for JIT: {}", bribe_percentage));
        }
        // min_profit check removed: coinbase bribe uses 1 wei as contract minProfit

        // --- 2. Read pre-JIT WETH balance from contract ---
        let pre_jit_balance = {
            alloy::sol! {
                function getBalance() external view returns (uint256);
            }
            use alloy::sol_types::SolCall;
            let call_data = getBalanceCall {}.abi_encode();
            let call_data_bytes = Bytes::from(call_data);

            use alloy::providers::Provider;
            let result = self.provider.call(
                alloy::rpc::types::TransactionRequest::default()
                    .to(self.contract_address)
                    .input(alloy::rpc::types::TransactionInput::new(call_data_bytes))
            ).await;

            match result {
                Ok(output) => {
                    if output.len() >= 32 {
                        U256::from_be_slice(&output[output.len()-32..])
                    } else {
                        warn!("[JIT] Could not read pre-JIT balance, using 0");
                        U256::ZERO
                    }
                }
                Err(e) => {
                    warn!("[JIT] Failed to read balance: {} - using 0", e);
                    U256::ZERO
                }
            }
        };

        info!("[JIT] Pre-JIT WETH balance: {} wei", pre_jit_balance);

        // --- 3. Encode TX1: executeRaw(mint_packed) ---
        let tx1_calldata = {
            alloy::sol! {
                function executeRaw(bytes calldata packedCalls) external;
            }
            use alloy::sol_types::SolCall;
            Bytes::from(executeRawCall { packedCalls: mint_packed_calldata.clone() }.abi_encode())
        };

        // --- 4. Encode TX3: executeJitBurn ---
        let tx3_calldata = {
            alloy::sol! {
                function executeJitBurn(
                    bytes calldata packedCalls,
                    uint256 minNetProfit,
                    uint8 bribePercentage,
                    uint256 preJitBalance
                ) external;
            }
            use alloy::sol_types::SolCall;
            Bytes::from(executeJitBurnCall {
                packedCalls: burn_packed_calldata.clone(),
                minNetProfit: min_profit,
                bribePercentage: bribe_percentage,
                preJitBalance: pre_jit_balance,
            }.abi_encode())
        };

        // --- 5. Build and sign BOTH our transactions ---
        let signer = self.pick_signer();
        let sender = signer.address();
        let total_gas_hint = estimated_gas.max(450_000);
        let bribe_wei = (min_profit * U256::from(bribe_percentage)) / U256::from(100u64);
        let priority_per_gas = if total_gas_hint > 0 {
            bribe_wei / U256::from(total_gas_hint)
        } else {
            U256::ZERO
        };
        let target_priority_gwei = Self::u256_to_u128_saturating(
            priority_per_gas / U256::from(1_000_000_000u64),
        )
        .max(self.config.executor.priority_fee as u128);

        // TX1: Mint
        let mint_heuristic = (estimated_gas * 60 / 100).max(350_000).min(800_000);
        let (mint_gas, mint_gas_source) = self
            .estimate_gas_limit_with_buffer(sender, &tx1_calldata, mint_heuristic, 250_000, 900_000)
            .await;

        // TX3: Burn+Collect
        let burn_heuristic = (estimated_gas * 50 / 100).max(250_000).min(600_000);
        let (burn_gas, burn_gas_source) = self
            .estimate_gas_limit_with_buffer(sender, &tx3_calldata, burn_heuristic, 220_000, 800_000)
            .await;

        let combined_gas = mint_gas.saturating_add(burn_gas).max(1);
        let (max_fee, max_priority, fee_mode) = self
            .fee_caps_for_submission(current_base_fee, target_priority_gwei, sender, combined_gas)
            .await;
        info!(
            "[JIT] fee_mode={} target_priority_gwei={} final_priority_gwei={} max_fee_gwei={:.6} mint_gas={}({}) burn_gas={}({})",
            fee_mode,
            target_priority_gwei,
            max_priority / 1_000_000_000u128,
            max_fee as f64 / 1e9,
            mint_gas,
            mint_gas_source,
            burn_gas,
            burn_gas_source
        );

        let tx1_req = self.tx_builder
            .build_arbitrage_tx(
                self.contract_address, tx1_calldata, mint_gas,
                max_fee, max_priority, sender, None,
            )
            .await
            .map_err(|e| {
                let nm = self.nonce_manager.clone();
                tokio::spawn(async move { nm.mark_failure(sender).await; });
                format!("Failed to build JIT mint tx: {}", e)
            })?;

        let signed_tx1 = signer
            .sign_transaction(tx1_req)
            .await
            .map_err(|e| format!("JIT mint signing failed: {}", e))?;

        let tx3_req = self.tx_builder
            .build_arbitrage_tx(
                self.contract_address, tx3_calldata, burn_gas,
                max_fee, max_priority, sender, None,
            )
            .await
            .map_err(|e| {
                let nm = self.nonce_manager.clone();
                tokio::spawn(async move { nm.mark_failure(sender).await; });
                format!("Failed to build JIT burn tx: {}", e)
            })?;

        let signed_tx3 = signer
            .sign_transaction(tx3_req)
            .await
            .map_err(|e| format!("JIT burn signing failed: {}", e))?;

        let tx1_hash: TxHash = alloy::primitives::keccak256(signed_tx1.as_ref()).into();
        let tx3_hash: TxHash = alloy::primitives::keccak256(signed_tx3.as_ref()).into();

        info!("[JIT BUNDLE] TX1 (mint): 0x{}", hex::encode(tx1_hash.as_slice()));
        info!("[JIT BUNDLE] TX3 (burn): 0x{}", hex::encode(tx3_hash.as_slice()));

        self.bundle_tracker.track(tx3_hash, target_block).await;

        // --- 6. Build 3-TX JIT BUNDLE ---
        let broadcaster = self.broadcaster.clone();
        let retry_queue = self.retry_queue.clone();
        let tracker = self.bundle_tracker.clone();
        let tx3_hash_clone = tx3_hash;

        tokio::spawn(async move {
            let mut bundle = Bundle::new(target_block);
            bundle.add_transaction(signed_tx1, 800_000);     // TX1: Mint position (estimate)
            bundle.add_transaction(victim_raw_tx, 500_000);   // TX2: Victim swap (estimate)
            bundle.add_transaction(signed_tx3, burn_gas);     // TX3: Burn + collect

            info!("[JIT BUNDLE] Broadcasting 3-TX bundle to block {}: mint -> victim -> burn",
                target_block);

            {
                let bcaster = broadcaster.clone();
                let bundle_for_sim = bundle.clone();
                tokio::spawn(async move {
                    if let Err(e) = bcaster.simulate_bundle(&bundle_for_sim, target_block).await {
                        warn!("[V67-PARSIM][JIT] async relay sim failed: {}", e);
                    }
                });
            }

            let escalation_steps = [0u8, 5u8, 10u8];
            let mut included = false;

            for (attempt, extra_pct) in escalation_steps.iter().enumerate() {
                let effective_bribe = bribe_percentage.saturating_add(*extra_pct).min(50);

                match broadcaster.broadcast_bundle(&bundle, target_block).await {
                    Ok(_) => {
                        if attempt > 0 {
                            info!("[JIT] Bundle broadcast OK (escalated: {}% -> {}%)",
                                bribe_percentage, effective_bribe);
                        } else {
                            info!("[JIT] Bundle broadcast initiated (bribe: {}%)", effective_bribe);
                        }
                        tracker.mark_broadcasted(tx3_hash_clone).await;
                        included = true;
                        break;
                    }
                    Err(e) => {
                        if attempt < escalation_steps.len() - 1 {
                            warn!("[JIT] Broadcast attempt {} failed (bribe {}%), escalating: {}",
                                attempt + 1, effective_bribe, e);
                            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                        } else {
                            error!("[JIT] Bundle broadcast failed after {} attempts: {}",
                                attempt + 1, e);
                        }
                    }
                }
            }

            if !included {
                tracker.mark_failed_with_kind(tx3_hash_clone, crate::executor::bundle_tracker::BundleFailureKind::BroadcastRejected).await;
                retry_queue.enqueue(bundle, target_block).await;
            }
        });

        Ok(Some(tx3_hash))
    }

    /// Prepare and sign JIT mint/burn TXs for POF-based JIT bundle
    /// Returns (signed_mint_bytes, signed_burn_bytes) for submission via PrivateBundleSubmitter
    #[allow(unreachable_code)]
    pub async fn prepare_jit_pof_txs(
        &self,
        mint_packed_calldata: Bytes,
        burn_packed_calldata: Bytes,
        min_profit: U256,
        bribe_percentage: u8,
        target_block: u64,
        current_base_fee: u128,
        estimated_gas: u64,
    ) -> Result<(Vec<u8>, Vec<u8>), String> {
        // --- 1. Safety Checks ---
        if self.config.dry_run {
            info!("[DRY RUN] Would prepare JIT POF TXs:");
            info!("   Mint calldata: {} bytes", mint_packed_calldata.len());
            info!("   Burn calldata: {} bytes", burn_packed_calldata.len());
            info!("   Bribe: {}%", bribe_percentage);
            info!("   MinProfit: {} wei", min_profit);
            return Err("DRY_RUN".to_string());
        }

        return Err("legacy POF JIT signer is disabled until it has victim-ordered simulation and a verified net-profit floor".to_string());

        self.gas_sanity_check(current_base_fee).await?;

        if bribe_percentage < 5 {
            return Err(format!("Safety: bribePercentage too low: {}%", bribe_percentage));
        }
        if bribe_percentage > 80 {
            return Err(format!("Safety: bribePercentage too high for JIT: {}", bribe_percentage));
        }
        // min_profit check removed: coinbase bribe uses 1 wei as contract minProfit

        // --- 2. Read pre-JIT WETH balance from contract ---
        let pre_jit_balance = {
            alloy::sol! {
                function getBalance() external view returns (uint256);
            }
            use alloy::sol_types::SolCall;
            let call_data = getBalanceCall {}.abi_encode();
            let call_data_bytes = Bytes::from(call_data);

            use alloy::providers::Provider;
            let result = self.provider.call(
                alloy::rpc::types::TransactionRequest::default()
                    .to(self.contract_address)
                    .input(alloy::rpc::types::TransactionInput::new(call_data_bytes))
            ).await;

            match result {
                Ok(output) => {
                    if output.len() >= 32 {
                        U256::from_be_slice(&output[output.len()-32..])
                    } else {
                        warn!("[JIT-POF] Could not read pre-JIT balance, using 0");
                        U256::ZERO
                    }
                }
                Err(e) => {
                    warn!("[JIT-POF] Failed to read balance: {} - using 0", e);
                    U256::ZERO
                }
            }
        };

        // --- 3. Encode TX1: executeRaw(mint_packed) ---
        let tx1_calldata = {
            alloy::sol! {
                function executeRaw(bytes calldata packedCalls) external;
            }
            use alloy::sol_types::SolCall;
            Bytes::from(executeRawCall { packedCalls: mint_packed_calldata }.abi_encode())
        };

        // --- 4. Encode TX3: executeJitBurn ---
        let tx3_calldata = {
            alloy::sol! {
                function executeJitBurn(
                    bytes calldata packedCalls,
                    uint256 minNetProfit,
                    uint8 bribePercentage,
                    uint256 preJitBalance
                ) external;
            }
            use alloy::sol_types::SolCall;
            Bytes::from(executeJitBurnCall {
                packedCalls: burn_packed_calldata,
                minNetProfit: min_profit,
                bribePercentage: bribe_percentage,
                preJitBalance: pre_jit_balance,
            }.abi_encode())
        };

        // --- 5. Build and sign BOTH transactions with ATOMIC nonce reservation ---
        let signer = self.pick_signer();
        let sender = signer.address();
        let total_gas_hint = estimated_gas.max(450_000);
        let bribe_wei = (min_profit * U256::from(bribe_percentage)) / U256::from(100u64);
        let priority_per_gas = if total_gas_hint > 0 {
            bribe_wei / U256::from(total_gas_hint)
        } else {
            U256::ZERO
        };
        let target_priority_gwei = Self::u256_to_u128_saturating(
            priority_per_gas / U256::from(1_000_000_000u64),
        )
        .max(self.config.executor.priority_fee as u128);

        let mint_heuristic = (estimated_gas * 60 / 100).max(350_000).min(800_000);
        let (mint_gas, mint_gas_source) = self
            .estimate_gas_limit_with_buffer(sender, &tx1_calldata, mint_heuristic, 250_000, 900_000)
            .await;
        let burn_heuristic = (estimated_gas * 50 / 100).max(250_000).min(600_000);
        let (burn_gas, burn_gas_source) = self
            .estimate_gas_limit_with_buffer(sender, &tx3_calldata, burn_heuristic, 220_000, 800_000)
            .await;
        let combined_gas = mint_gas.saturating_add(burn_gas).max(1);
        let (max_fee, max_priority, fee_mode) = self
            .fee_caps_for_submission(current_base_fee, target_priority_gwei, sender, combined_gas)
            .await;
        info!(
            "[JIT-POF] fee_mode={} target_priority_gwei={} final_priority_gwei={} max_fee_gwei={:.6} mint_gas={}({}) burn_gas={}({})",
            fee_mode,
            target_priority_gwei,
            max_priority / 1_000_000_000u128,
            max_fee as f64 / 1e9,
            mint_gas,
            mint_gas_source,
            burn_gas,
            burn_gas_source
        );

        // Reserve 2 consecutive nonces atomically to prevent interleaving
        let base_nonce = self.nonce_manager.reserve_n_nonces(sender, 2).await
            .map_err(|e| {
                let nm = self.nonce_manager.clone();
                tokio::spawn(async move { nm.mark_failure(sender).await; });
                format!("Failed to reserve nonces for JIT-POF: {}", e)
            })?;

        let tx1_req = self.tx_builder
            .build_tx_with_nonce(
                self.contract_address, tx1_calldata, mint_gas,
                max_fee, max_priority, sender, base_nonce,
            )
            .await
            .map_err(|e| format!("Failed to build JIT-POF mint tx: {}", e))?;

        let signed_tx1 = signer
            .sign_transaction(tx1_req)
            .await
            .map_err(|e| format!("JIT-POF mint signing failed: {}", e))?;

        let tx3_req = self.tx_builder
            .build_tx_with_nonce(
                self.contract_address, tx3_calldata, burn_gas,
                max_fee, max_priority, sender, base_nonce + 1,
            )
            .await
            .map_err(|e| format!("Failed to build JIT-POF burn tx: {}", e))?;

        let signed_tx3 = signer
            .sign_transaction(tx3_req)
            .await
            .map_err(|e| format!("JIT-POF burn signing failed: {}", e))?;

        info!("[JIT-POF] Signed mint ({} bytes) + burn ({} bytes)",
            signed_tx1.len(), signed_tx3.len());

        Ok((signed_tx1.to_vec(), signed_tx3.to_vec()))
    }

    /// Prepare a signed backrun transaction for POF (Private Order Flow) submission
    /// Returns raw signed tx bytes that can be submitted via PrivateBundleSubmitter
    #[allow(unreachable_code)]
    pub async fn prepare_pof_backrun_tx(
        &self,
        flash_token: Address,
        flash_amount: U256,
        targets: Vec<Address>,
        payloads: Vec<Bytes>,
        values: Vec<U256>,
        nonce: u64,
        current_base_fee: u128,
        expected_profit_wei: U256, // V24: for profit-based priority fee
    ) -> Result<Vec<u8>, String> {
        if self.config.dry_run {
            info!("[DRY RUN] Would prepare POF backrun TX");
            return Err("DRY_RUN".to_string());
        }

        return Err("legacy POF backrun signer is disabled: it used minProfit=0 and an unaudited sweetener path; use execute_backrun_with_flash_loan".to_string());

        self.gas_sanity_check(current_base_fee).await?;
        Self::maybe_prepend_permit_precall(&mut targets, &mut payloads, &mut values);

        // Build flash loan calldata
        use super::flashloan_router::FlashLoanRouter;
        let payloads_raw: Vec<Vec<u8>> = payloads.iter().map(|b| b.to_vec()).collect();
        let min_profit = U256::ZERO; // V21: zero minProfit
        let v2_mode = Self::use_v2_contract();
        // POF path: bribe handled below via separate sweetener tx; V2 in-tx bribe disabled here (set 0)
        let v2_bribe_pct: u8 = 0;
        let calldata_bytes = if v2_mode {
            FlashLoanRouter::build_balancer_flashloan_calldata_v2(
                flash_token, flash_amount,
                targets, payloads_raw, values, min_profit, v2_bribe_pct, &[],
            ).map_err(|error| error.to_string())?
        } else {
            FlashLoanRouter::build_balancer_flashloan_calldata(
                flash_token, flash_amount,
                targets, payloads_raw, values, min_profit,
            ).map_err(|error| error.to_string())?
        };
        let calldata = Bytes::from(calldata_bytes);

        // Build TX with specific nonce
        let signer = self.pick_signer();
        let sender = signer.address();
        let heuristic_gas_limit = 400_000u64;
        let (gas_limit, gas_source) = self
            .estimate_gas_limit_with_buffer(
                sender,
                &calldata,
                heuristic_gas_limit,
                220_000,
                900_000,
            )
            .await;
        // Aggressive POF priority fee - use net profit (after gas) for bribe calculation.
        // Flashbots bundles have zero downside on revert, so bribe = net_profit * pct.
        let bribe_pct = 99u64; // 99% of profit to builder for maximum competitiveness
        let est_gas_cost = U256::from(gas_limit.max(300_000)) * U256::from(current_base_fee);
        let net_after_gas = expected_profit_wei.saturating_sub(est_gas_cost);
        let bribe_wei = (net_after_gas * U256::from(bribe_pct)) / U256::from(100u64);
        let expected_gas_usage = gas_limit.max(300_000);
        let priority_per_gas_wei = if expected_gas_usage > 0 {
            bribe_wei / U256::from(expected_gas_usage)
        } else {
            U256::ZERO
        };
        let priority_gwei =
            Self::u256_to_u128_saturating(priority_per_gas_wei / U256::from(1_000_000_000u64));
        let base_priority = self.config.executor.priority_fee as u128;
        let target_priority_gwei = priority_gwei.max(base_priority);
        let (max_fee, max_priority, fee_mode) = self
            .fee_caps_for_submission(current_base_fee, target_priority_gwei, sender, gas_limit)
            .await;
        let effective_priority = max_priority / 1_000_000_000u128;
        info!("[POF-BACKRUN] Priority fee: {} gwei/gas (profit={:.6} ETH, bribe={}%)",
            effective_priority, Self::u256_to_u128_saturating(expected_profit_wei) as f64 / 1e18, bribe_pct);
        info!(
            "[POF-BACKRUN] gas_source={} fee_mode={} gas_limit={} max_fee_gwei={:.6} priority_gwei={}",
            gas_source,
            fee_mode,
            gas_limit,
            max_fee as f64 / 1e9,
            effective_priority
        );

        let tx_req = self.tx_builder
            .build_tx_with_nonce(
                self.contract_address, calldata, gas_limit,
                max_fee, max_priority, sender, nonce,
            )
            .await
            .map_err(|e| format!("Failed to build POF backrun tx: {}", e))?;

        let signed = signer
            .sign_transaction(tx_req)
            .await
            .map_err(|e| format!("POF backrun signing failed: {}", e))?;

        info!("[POF-BACKRUN] Signed tx: {} bytes, nonce={}, flash={:.4} ETH",
            signed.len(), nonce, Self::u256_to_u128_saturating(flash_amount) as f64 / 1e18);

        Ok(signed.to_vec())
    }

    /// Get primary signer address (for compat — first sub-account is canonical)
    pub fn signer_address(&self) -> Address {
        self.signers[0].address()
    }

    /// V69 Fix B: return all sub-account addresses (callers can pre-warm
    /// nonce cache or surface them in dashboards).
    pub fn signer_addresses(&self) -> Vec<Address> {
        self.signers.iter().map(|s| s.address()).collect()
    }

}
