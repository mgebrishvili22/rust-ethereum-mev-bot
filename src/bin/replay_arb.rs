//! Replay a landed multi-pool transaction against the pool state immediately
//! before its transaction index. Parent-block state is overlaid with earlier
//! AMM events from the same block; this avoids treating block N-1 as the exact
//! pre-state when earlier transactions in N already moved those pools.
//!
//! V2 Sync and V3/V4 Swap state is replayed from logs. V3 quotes are limited to
//! the active tick interval and standard fee tiers. V4 state is reconstructed,
//! but V4 is excluded from profit quotes because hook behavior and tick spacing
//! are not modeled here. Any reported cycle is a local diagnostic estimate, not
//! realized PnL or proof that the competitor's exact route was capturable.
//!
//! Usage: cargo run --release --bin replay_arb -- <included-tx-hash> [captured-parent-number captured-parent-hash]

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::str::FromStr;

use alloy::primitives::{address, keccak256, Address, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use anyhow::{anyhow, Context, Result};
use futures::future::join_all;
use serde_json::{json, Value};
use tokio::time::{timeout, Duration};

use rust_ethereum_mev_bot::pricing::impact::compute_pool_impact;
use rust_ethereum_mev_bot::pricing::fee_calculator::detect_dex_fee;
use rust_ethereum_mev_bot::state::pool::{
    supported_v3_factory, Pool, PoolVariant, UniswapV2Pool, UniswapV3Pool, UniswapV4Pool,
};

const V2_SWAP: &str = "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822";
const V3_SWAP: &str = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67";
const V4_POOL_MANAGER: Address = address!("000000000004444c5dc75cB358380D2e3dE08A90");
const V4_STATE_VIEW: Address = address!("7ffe42c4a5deea5b0fec41c94c136cf115597227");
const ETH_USD_FEED: Address = address!("5f4eC3Df9cbd43714FE2740f5E3616155c5b8419");
const V4_MAINNET_START_BLOCK: u64 = 21_690_000;
const LOG_CHUNK: u64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PoolKind {
    V2,
    V3,
    V4,
}

#[derive(Clone, Copy, Debug)]
struct PoolMeta {
    address: Address,
    kind: PoolKind,
    pool_id: Option<B256>,
}

#[derive(Clone, Debug)]
struct ReplayLog {
    address: Address,
    topics: Vec<B256>,
    data: String,
    block_hash: B256,
    tx_index: u64,
    log_index: u64,
}

#[derive(Default)]
struct AppliedEvents {
    v2_sync: usize,
    v3_swap: usize,
    v3_liquidity: usize,
    v4_swap: usize,
    v4_liquidity: usize,
}

fn event_topic(signature: &str) -> B256 {
    keccak256(signature.as_bytes())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReceiptLogClassification {
    class: &'static str,
    reason: &'static str,
    supported_swap: bool,
}

fn classify_receipt_log(
    topic0: Option<B256>,
    topic_count: usize,
    data_bytes: Option<usize>,
    emitter: Address,
) -> ReceiptLogClassification {
    let Some(topic0) = topic0 else {
        return ReceiptLogClassification {
            class: "malformed",
            reason: "missing_topic0",
            supported_swap: false,
        };
    };
    let v2 = B256::from_str(V2_SWAP).expect("constant V2 topic");
    let v3 = B256::from_str(V3_SWAP).expect("constant V3 topic");
    let v4 = event_topic("Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)");
    let (class, expected_topics, expected_data) = if topic0 == v2 {
        ("v2_swap", 3, 128)
    } else if topic0 == v3 {
        ("v3_swap", 3, 160)
    } else if topic0 == v4 {
        if emitter != V4_POOL_MANAGER {
            return ReceiptLogClassification {
                class: "malformed",
                reason: "v4_swap_wrong_emitter",
                supported_swap: false,
            };
        }
        ("v4_swap", 3, 192)
    } else {
        return ReceiptLogClassification {
            class: "unsupported",
            reason: "unsupported_topic",
            supported_swap: false,
        };
    };
    if topic_count != expected_topics || data_bytes != Some(expected_data) {
        return ReceiptLogClassification {
            class: "malformed",
            reason: "swap_shape_mismatch",
            supported_swap: false,
        };
    }
    ReceiptLogClassification {
        class,
        reason: "supported_swap_event",
        supported_swap: true,
    }
}

fn pool_registration_result(
    classification: ReceiptLogClassification,
    emitter: Address,
    topic1: Option<B256>,
    registered_addresses: Option<&HashSet<Address>>,
    registered_v4_ids: &HashMap<B256, Pool>,
    registry_available: bool,
) -> &'static str {
    if !classification.supported_swap {
        return "not_applicable";
    }
    if classification.class == "v4_swap" {
        return match topic1 {
            Some(pool_id) if registered_v4_ids.contains_key(&pool_id) => "registered",
            Some(_) if registry_available => "unregistered",
            Some(_) => "registry_unavailable",
            None => "missing_pool_id",
        };
    }
    match registered_addresses {
        Some(addresses) if addresses.contains(&emitter) => "registered",
        Some(_) => "unregistered",
        None => "registry_unavailable",
    }
}

fn data_byte_len(value: Option<&Value>) -> Option<usize> {
    let data = value?.as_str()?.strip_prefix("0x")?;
    (data.len() % 2 == 0).then_some(data.len() / 2)
}

fn parse_hex_u64(input: &str) -> Option<u64> {
    u64::from_str_radix(input.trim_start_matches("0x"), 16).ok()
}

fn parse_block_number(input: &str) -> Option<u64> {
    if input.starts_with("0x") {
        parse_hex_u64(input)
    } else {
        input.parse().ok()
    }
}

fn parse_u256(input: &str) -> Option<U256> {
    U256::from_str_radix(input.trim_start_matches("0x"), 16).ok()
}

fn word(input: &str, index: usize) -> U256 {
    let data = input.trim_start_matches("0x");
    let start = index.saturating_mul(64);
    if data.len() < start + 64 {
        return U256::ZERO;
    }
    U256::from_str_radix(&data[start..start + 64], 16).unwrap_or(U256::ZERO)
}

fn addr_from_word(input: &str, index: usize) -> Address {
    let data = input.trim_start_matches("0x");
    let start = index.saturating_mul(64);
    if data.len() < start + 64 {
        return Address::ZERO;
    }
    let bytes = hex::decode(&data[start + 24..start + 64]).unwrap_or_default();
    if bytes.len() == 20 {
        Address::from_slice(&bytes)
    } else {
        Address::ZERO
    }
}

fn parse_address(input: &str) -> Option<Address> {
    input.parse().ok()
}

fn parse_b256(input: &str) -> Option<B256> {
    input.parse().ok()
}

fn address_from_topic(input: &str) -> Option<Address> {
    let hex = input.trim_start_matches("0x");
    if hex.len() < 40 {
        return None;
    }
    format!("0x{}", &hex[hex.len() - 40..]).parse().ok()
}

fn signed_i24(value: U256) -> i32 {
    let low = (value & U256::from(0x00ff_ffffu32)).to::<u32>() as i32;
    if low >= 0x0080_0000 {
        low - 0x0100_0000
    } else {
        low
    }
}

fn signed_i128(value: U256) -> i128 {
    let mask = (U256::from(1u8) << 128usize) - U256::from(1u8);
    (value & mask).to::<u128>() as i128
}

fn signed_i256_parts(value: U256) -> (bool, U256) {
    let sign_bit = U256::from(1u8) << 255usize;
    if value & sign_bit != U256::ZERO {
        (true, U256::MAX - value + U256::from(1u8))
    } else {
        (false, value)
    }
}

fn print_pre_tx_pool_states(pools: &[Pool], quoteable_v2: &HashSet<Address>) {
    println!("reconstructed pre-transaction pool states:");
    for pool in pools {
        match &pool.variant {
            PoolVariant::UniswapV2(v2) => println!(
                "  V2 pool={:#x} token0={:#x} token1={:#x} reserve0={} reserve1={} fee_bps={} fee_source={}",
                pool.address, pool.token0, pool.token1, v2.reserve0, v2.reserve1, v2.fee,
                if quoteable_v2.contains(&pool.address) { "recognized_factory" } else { "fallback_only_not_quoted" }
            ),
            PoolVariant::UniswapV3(v3) => println!(
                "  V3 pool={:#x} token0={:#x} token1={:#x} sqrtPriceX96={} tick={} liquidity={} fee={} factory={:?} cached_initialized_ticks={}",
                pool.address, pool.token0, pool.token1, v3.sqrt_price_x96, v3.tick,
                v3.liquidity, v3.fee, v3.factory, v3.ticks.len()
            ),
            PoolVariant::UniswapV4(v4) => println!(
                "  V4 pool_id={:#x} token0={:#x} token1={:#x} sqrtPriceX96={} tick={} liquidity={} fee={} hook={:?}",
                B256::from(v4.pool_id), pool.token0, pool.token1, v4.sqrt_price_x96,
                v4.tick, v4.liquidity, v4.fee, v4.hook_address
            ),
            _ => println!("  unsupported pool variant at {:#x}", pool.address),
        }
    }
}

fn print_target_swap_sequence(
    pools: &[Pool],
    logs: &[ReplayLog],
    tx_index: u64,
) -> Option<(Address, U256)> {
    let v2_swap = event_topic("Swap(address,uint256,uint256,uint256,uint256,address)");
    let v3_swap = event_topic("Swap(address,address,int256,int256,uint160,uint128,int24)");
    let v4_swap = event_topic("Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)");
    let contains_v4 = logs.iter().any(|log| {
        log.tx_index == tx_index && topic0(log) == Some(v4_swap) && log.address == V4_POOL_MANAGER
    });
    let mut step = 0usize;
    let mut flows = Vec::<(Address, Address)>::new();
    let mut first_input = None;
    let mut closed_cycle_shape = false;

    println!("included transaction swap-event order (receipt logIndex; raw token units):");
    for log in logs.iter().filter(|log| {
        log.tx_index == tx_index
            && matches!(topic0(log), Some(topic) if topic == v2_swap || topic == v3_swap || topic == v4_swap)
    }) {
        let Some(topic) = topic0(log) else { continue };
        let pool = if topic == v4_swap {
            log.topics.get(1).and_then(|id| {
                pools.iter().find(|pool| matches!(
                    &pool.variant,
                    PoolVariant::UniswapV4(v4) if B256::from(v4.pool_id) == *id
                ))
            })
        } else {
            pools.iter().find(|pool| pool.address == log.address)
        };
        let Some(pool) = pool else {
            println!(
                "  step={} log={} venue=unknown emitter={:#x}; pool metadata unavailable",
                step, log.log_index, log.address
            );
            step += 1;
            continue;
        };

        match (&pool.variant, topic) {
            (PoolVariant::UniswapV2(_), topic) if topic == v2_swap => {
                let amount0_in = word(&log.data, 0);
                let amount1_in = word(&log.data, 1);
                let amount0_out = word(&log.data, 2);
                let amount1_out = word(&log.data, 3);
                let flow = if !amount0_in.is_zero() && !amount1_out.is_zero() {
                    flows.push((pool.token0, pool.token1));
                    first_input.get_or_insert((pool.token0, amount0_in));
                    format!("token_in={:#x} amount_in={} token_out={:#x} amount_out={}",
                        pool.token0, amount0_in, pool.token1, amount1_out)
                } else if !amount1_in.is_zero() && !amount0_out.is_zero() {
                    flows.push((pool.token1, pool.token0));
                    first_input.get_or_insert((pool.token1, amount1_in));
                    format!("token_in={:#x} amount_in={} token_out={:#x} amount_out={}",
                        pool.token1, amount1_in, pool.token0, amount0_out)
                } else {
                    format!("amount0_in={} amount1_in={} amount0_out={} amount1_out={}",
                        amount0_in, amount1_in, amount0_out, amount1_out)
                };
                println!("  step={} log={} venue=V2 pool={:#x} {}", step, log.log_index, pool.address, flow);
            }
            (PoolVariant::UniswapV3(_), topic) if topic == v3_swap => {
                let (amount0_negative, amount0) = signed_i256_parts(word(&log.data, 0));
                let (amount1_negative, amount1) = signed_i256_parts(word(&log.data, 1));
                let flow = if !amount0_negative && amount1_negative {
                    flows.push((pool.token0, pool.token1));
                    first_input.get_or_insert((pool.token0, amount0));
                    format!("token_in={:#x} amount_in={} token_out={:#x} amount_out={}",
                        pool.token0, amount0, pool.token1, amount1)
                } else if !amount1_negative && amount0_negative {
                    flows.push((pool.token1, pool.token0));
                    first_input.get_or_insert((pool.token1, amount1));
                    format!("token_in={:#x} amount_in={} token_out={:#x} amount_out={}",
                        pool.token1, amount1, pool.token0, amount0)
                } else {
                    format!("amount0_negative={} amount0={} amount1_negative={} amount1={}",
                        amount0_negative, amount0, amount1_negative, amount1)
                };
                println!("  step={} log={} venue=V3 pool={:#x} {} post_tick={} post_liquidity={}",
                    step, log.log_index, pool.address, flow,
                    signed_i24(word(&log.data, 4)), word(&log.data, 3));
            }
            (PoolVariant::UniswapV4(v4), topic) if topic == v4_swap => {
                let amount0 = signed_i128(word(&log.data, 0));
                let amount1 = signed_i128(word(&log.data, 1));
                let flow = if amount0 > 0 && amount1 < 0 {
                    flows.push((pool.token0, pool.token1));
                    first_input.get_or_insert((pool.token0, U256::from(amount0 as u128)));
                    format!("token_in={:#x} amount_in={} token_out={:#x} amount_out={}",
                        pool.token0, amount0, pool.token1, amount1.unsigned_abs())
                } else if amount1 > 0 && amount0 < 0 {
                    flows.push((pool.token1, pool.token0));
                    first_input.get_or_insert((pool.token1, U256::from(amount1 as u128)));
                    format!("token_in={:#x} amount_in={} token_out={:#x} amount_out={}",
                        pool.token1, amount1, pool.token0, amount0.unsigned_abs())
                } else {
                    format!("amount0_signed={} amount1_signed={}", amount0, amount1)
                };
                println!("  step={} log={} venue=V4 pool_id={:#x} {} post_tick={} liquidity={} fee={}",
                    step, log.log_index, B256::from(v4.pool_id), flow,
                    signed_i24(word(&log.data, 4)), word(&log.data, 3), word(&log.data, 5));
            }
            _ => println!(
                "  step={} log={} venue/topic mismatch pool={:#x} topic={:#x}",
                step, log.log_index, pool.address, topic
            ),
        }
        step += 1;
    }
    if step == 0 {
        println!("  no swap events from the reconstructed target pools were found in this transaction");
    } else if flows.len() >= 2 {
        let contiguous = flows.windows(2).all(|pair| pair[0].1 == pair[1].0);
        closed_cycle_shape = contiguous && flows.first().unwrap().0 == flows.last().unwrap().1;
        println!(
            "  event-order route shape: hops={} contiguous={} closed_cycle_shape={} (shape only; not a profitability verdict)",
            flows.len(), contiguous, closed_cycle_shape
        );
    }
    if closed_cycle_shape && !contains_v4 {
        first_input
    } else {
        None
    }
}

fn u256_to_f64(value: U256) -> f64 {
    value.to_string().parse::<f64>().unwrap_or(f64::INFINITY)
}

fn pow10(decimals: u32) -> Option<U256> {
    if decimals > 36 {
        return None;
    }
    let mut value = U256::from(1u8);
    for _ in 0..decimals {
        value = value.checked_mul(U256::from(10u8))?;
    }
    Some(value)
}

fn topic0(log: &ReplayLog) -> Option<B256> {
    log.topics.first().copied()
}

fn parse_replay_log(value: &Value) -> Option<ReplayLog> {
    let address = parse_address(value.get("address")?.as_str()?)?;
    let topics = value
        .get("topics")?
        .as_array()?
        .iter()
        .filter_map(|topic| topic.as_str().and_then(parse_b256))
        .collect::<Vec<_>>();
    let block_hash = value.get("blockHash")?.as_str().and_then(parse_b256)?;
    let tx_index = parse_hex_u64(value.get("transactionIndex")?.as_str()?)?;
    let log_index = parse_hex_u64(value.get("logIndex")?.as_str()?)?;
    Some(ReplayLog {
        address,
        topics,
        data: value.get("data")?.as_str()?.to_string(),
        block_hash,
        tx_index,
        log_index,
    })
}

async fn call_at<P: Provider>(
    provider: &P,
    to: Address,
    data: &str,
    block_hash: B256,
) -> Option<String> {
    let call = json!({ "to": format!("{to:#x}"), "data": data });
    let block_selector = json!({
        "blockHash": format!("{block_hash:#x}"),
        "requireCanonical": true
    });
    provider
        .client()
        .request("eth_call", (call, block_selector))
        .await
        .ok()
}

async fn require_historical_state<P: Provider>(
    provider: &P,
    probe_contract: Address,
    block_hash: B256,
) -> Result<()> {
    let block_selector = json!({
        "blockHash": format!("{block_hash:#x}"),
        "requireCanonical": true
    });
    let code: String = provider
        .client()
        .request(
            "eth_getCode",
            (format!("{probe_contract:#x}"), block_selector),
        )
        .await
        .context("historical parent state is unavailable for hash-pinned eth_getCode")?;
    if code == "0x" || code == "0x0" {
        return Err(anyhow!(
            "historical parent state probe returned no code: contract={probe_contract:#x} block_hash={block_hash:#x}"
        ));
    }
    Ok(())
}

fn signed_selector_calldata(selector: &str, value: i32) -> String {
    let word = if value < 0 {
        U256::MAX - U256::from(value.unsigned_abs()) + U256::from(1u8)
    } else {
        U256::from(value as u32)
    };
    format!("0x{selector}{word:064x}")
}

async fn load_v3_ticks<P: Provider>(
    provider: &P,
    pool: Address,
    current_tick: i32,
    fee: u32,
    block_hash: B256,
) -> Vec<(i32, i128)> {
    const WORD_RADIUS: i32 = 2;
    const MAX_NEARBY_TICKS: usize = 64;

    let spacing = rust_ethereum_mev_bot::pricing::tick_math::tick_spacing(fee).max(1);
    let current_word = current_tick.div_euclid(spacing) >> 8;
    let mut candidates = Vec::new();
    for word_position in (current_word - WORD_RADIUS)..=(current_word + WORD_RADIUS) {
        let bitmap_call = signed_selector_calldata("5339c296", word_position);
        let Some(bitmap) = call_at(provider, pool, &bitmap_call, block_hash).await else {
            continue;
        };
        let bits = word(&bitmap, 0);
        for bit in 0..256u32 {
            if (bits >> bit) & U256::from(1u8) == U256::from(1u8) {
                let compressed_tick = (word_position as i64) * 256 + bit as i64;
                let tick = compressed_tick * spacing as i64;
                if let Ok(tick) = i32::try_from(tick) {
                    candidates.push(tick);
                }
            }
        }
    }
    candidates.sort_by_key(|tick| tick.abs_diff(current_tick));
    candidates.dedup();
    candidates.truncate(MAX_NEARBY_TICKS);

    let reads = candidates.into_iter().map(|tick| async move {
        let tick_call = signed_selector_calldata("f30dba93", tick);
        (tick, call_at(provider, pool, &tick_call, block_hash).await)
    });
    let mut ticks = Vec::new();
    for (tick, result) in join_all(reads).await {
        let Some(data) = result else { continue };
        if word(&data, 0).is_zero() {
            continue;
        }
        ticks.push((tick, signed_i128(word(&data, 1))));
    }
    ticks.sort_by_key(|(tick, _)| *tick);
    ticks
}

async fn get_logs<P: Provider>(provider: &P, filter: Value) -> Result<Vec<Value>> {
    provider
        .client()
        .request("eth_getLogs", (filter,))
        .await
        .context("eth_getLogs failed")
}

fn block_filter(address: Address, block_hash: B256) -> Value {
    json!({ "address": format!("{address:#x}"), "blockHash": format!("{block_hash:#x}") })
}

async fn find_v4_initialize<P: Provider>(
    provider: &P,
    pool_id: B256,
    before_block: u64,
) -> Result<Option<Value>> {
    let configured_lookback = std::env::var("REPLAY_V4_LOOKBACK")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(200_000)
        .clamp(LOG_CHUNK, 1_000_000);
    let start = before_block
        .saturating_sub(configured_lookback)
        .max(V4_MAINNET_START_BLOCK);
    let initialize_topic =
        event_topic("Initialize(bytes32,address,address,uint24,int24,address,uint160,int24)");
    let mut end = before_block;
    let mut any_range_succeeded = false;
    let mut last_error = None;
    loop {
        let mut ranges = Vec::with_capacity(4);
        let mut cursor = end;
        for _ in 0..4 {
            let begin = cursor.saturating_sub(LOG_CHUNK - 1).max(start);
            ranges.push((begin, cursor));
            if begin == start {
                break;
            }
            cursor = begin - 1;
        }

        let requests = ranges.iter().map(|(begin, end)| async move {
            let filter = json!({
                "address": format!("{V4_POOL_MANAGER:#x}"),
                "fromBlock": format!("0x{begin:x}"),
                "toBlock": format!("0x{end:x}"),
                "topics": [format!("{initialize_topic:#x}"), format!("{pool_id:#x}")]
            });
            timeout(Duration::from_secs(10), get_logs(provider, filter)).await
        });
        for result in join_all(requests).await {
            match result {
                Ok(Ok(mut logs)) => {
                    any_range_succeeded = true;
                    if let Some(found) = logs.pop() {
                        return Ok(Some(found));
                    }
                }
                Ok(Err(error)) => last_error = Some(error),
                Err(_) => last_error = Some(anyhow!("V4 Initialize log range timed out")),
            }
        }

        let Some((oldest_begin, _)) = ranges.last().copied() else {
            break;
        };
        if oldest_begin == start {
            break;
        }
        end = oldest_begin - 1;
    }

    if any_range_succeeded {
        Ok(None)
    } else if let Some(error) = last_error {
        Err(error).context("V4 Initialize lookup failed for every bounded range")
    } else {
        Ok(None)
    }
}

async fn token_decimals<P: Provider>(
    provider: &P,
    token: Address,
    block_hash: B256,
) -> Option<u32> {
    let result = call_at(provider, token, "0x313ce567", block_hash).await?;
    let decimals = word(&result, 0).try_into().ok()?;
    (decimals <= 36).then_some(decimals)
}

async fn eth_usd_at_block<P: Provider>(
    provider: &P,
    block_hash: B256,
    block_timestamp: u64,
) -> Option<f64> {
    let latest_round = call_at(provider, ETH_USD_FEED, "0xfeaf968c", block_hash).await?;
    let decimals_result = call_at(provider, ETH_USD_FEED, "0x313ce567", block_hash).await?;
    let answer = word(&latest_round, 1);
    let updated_at: u64 = word(&latest_round, 3).try_into().ok()?;
    let decimals: u32 = word(&decimals_result, 0).try_into().ok()?;
    if answer.is_zero()
        || decimals > 18
        || updated_at > block_timestamp
        || block_timestamp.saturating_sub(updated_at) > 86_400
    {
        return None;
    }
    let scale = 10f64.powi(decimals as i32);
    let price = u256_to_f64(answer) / scale;
    (price.is_finite() && price > 0.0).then_some(price)
}

fn load_v4_registry() -> HashMap<B256, Pool> {
    let Ok(file) = File::open("data/discovered_pools_chain_1.jsonl") else {
        return HashMap::new();
    };
    let mut pools = HashMap::new();
    for line in BufReader::new(file).lines().flatten() {
        let Ok(pool) = serde_json::from_str::<Pool>(&line) else {
            continue;
        };
        if matches!(&pool.variant, PoolVariant::UniswapV4(_)) {
            pools.insert(pool.get_id(), pool);
        }
    }
    pools
}

fn load_registered_pool_addresses() -> Option<HashSet<Address>> {
    let file = File::open("data/discovered_pools_chain_1.jsonl").ok()?;
    let mut addresses = HashSet::new();
    for line in BufReader::new(file).lines().flatten() {
        let Ok(pool) = serde_json::from_str::<Pool>(&line) else {
            continue;
        };
        addresses.insert(pool.address);
    }
    Some(addresses)
}

fn address_topic(address: Address) -> String {
    format!("{:064x}", U256::from_be_slice(address.as_slice()))
}

fn i24_abi_word(value: i32) -> U256 {
    if value < 0 {
        U256::MAX - U256::from(value.unsigned_abs()) + U256::from(1u8)
    } else {
        U256::from(value as u32)
    }
}

async fn build_v4_pool<P: Provider>(
    provider: &P,
    pool_id: B256,
    block_number: u64,
    parent_block: u64,
    parent_block_hash: B256,
    target_tx_index: u64,
    block_logs: &[ReplayLog],
    registry: &HashMap<B256, Pool>,
) -> Result<Option<Pool>> {
    let initialize_topic =
        event_topic("Initialize(bytes32,address,address,uint24,int24,address,uint160,int24)");
    let same_block_initialize = block_logs.iter().find(|log| {
        topic0(log) == Some(initialize_topic)
            && log.topics.get(1).copied() == Some(pool_id)
            && log.tx_index < target_tx_index
    });

    let initialize_value = if let Some(log) = same_block_initialize {
        Some(json!({
            "topics": log.topics.iter().map(|topic| format!("{topic:#x}")).collect::<Vec<_>>(),
            "data": log.data,
            "blockNumber": format!("0x{block_number:x}"),
            "transactionIndex": format!("0x{:x}", log.tx_index)
        }))
    } else if let Some(pool) = registry.get(&pool_id) {
        if let PoolVariant::UniswapV4(v4) = &pool.variant {
            // The registry supplies immutable Initialize metadata. StateView
            // below still reads the pool's price and active liquidity at N-1.
            let topics = [
                format!("{initialize_topic:#x}"),
                format!("{pool_id:#x}"),
                format!("0x{}", address_topic(pool.token0)),
                format!("0x{}", address_topic(pool.token1)),
            ];
            let data = format!(
                "0x{:064x}{:064x}{:064x}{:064x}{:064x}",
                U256::from(v4.fee),
                i24_abi_word(v4.tick_spacing),
                U256::from_be_slice(v4.hook_address.unwrap_or(Address::ZERO).as_slice()),
                v4.sqrt_price_x96,
                i24_abi_word(v4.tick),
            );
            Some(json!({
                "topics": topics,
                "data": data,
                "blockNumber": "0x0",
                "transactionIndex": "0x0"
            }))
        } else {
            None
        }
    } else {
        find_v4_initialize(provider, pool_id, parent_block).await?
    };
    let Some(initialize_value) = initialize_value else {
        let id_word = U256::from_be_slice(pool_id.as_slice());
        let slot0_selector = hex::encode(&keccak256(b"getSlot0(bytes32)")[..4]);
        let liquidity_selector = hex::encode(&keccak256(b"getLiquidity(bytes32)")[..4]);
        let slot0_data = format!("0x{slot0_selector}{id_word:064x}");
        let liquidity_data = format!("0x{liquidity_selector}{id_word:064x}");
        let (slot0, liquidity) = tokio::join!(
            call_at(provider, V4_STATE_VIEW, &slot0_data, parent_block_hash),
            call_at(provider, V4_STATE_VIEW, &liquidity_data, parent_block_hash)
        );
        if let (Some(slot0), Some(liquidity)) = (slot0, liquidity) {
            println!(
                "  V4 {pool_id:#x}: StateView parent snapshot exists (sqrtPriceX96={} tick={} liquidity={} lpFee={}); Initialize metadata is missing, so token order/route cannot be reconstructed",
                word(&slot0, 0),
                signed_i24(word(&slot0, 1)),
                word(&liquidity, 0),
                word(&slot0, 3)
            );
        } else {
            println!(
                "  V4 {pool_id:#x}: Initialize metadata and parent StateView snapshot unavailable"
            );
        }
        return Ok(None);
    };

    let init_block = initialize_value
        .get("blockNumber")
        .and_then(Value::as_str)
        .and_then(parse_hex_u64)
        .unwrap_or(parent_block);
    let init_topics = initialize_value
        .get("topics")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let currency0 = init_topics
        .get(2)
        .and_then(Value::as_str)
        .and_then(address_from_topic)
        .unwrap_or(Address::ZERO);
    let currency1 = init_topics
        .get(3)
        .and_then(Value::as_str)
        .and_then(address_from_topic)
        .unwrap_or(Address::ZERO);
    let init_data = initialize_value
        .get("data")
        .and_then(Value::as_str)
        .unwrap_or("0x");
    let configured_fee: u32 = word(init_data, 0).try_into().unwrap_or(0);
    let tick_spacing = signed_i24(word(init_data, 1));
    let hooks = addr_from_word(init_data, 2);

    if currency0 == Address::ZERO || currency1 == Address::ZERO || tick_spacing <= 0 {
        println!("  V4 {pool_id:#x}: invalid Initialize metadata; excluded");
        return Ok(None);
    }

    let (sqrt_price_x96, tick, liquidity, fee) = if init_block == block_number {
        // The pool was initialized earlier in the same block. Its pre-target
        // liquidity is rebuilt from earlier ModifyLiquidity events below.
        (
            word(init_data, 3),
            signed_i24(word(init_data, 4)),
            0u128,
            configured_fee,
        )
    } else {
        let id_word = U256::from_be_slice(pool_id.as_slice());
        let slot0_selector = hex::encode(&keccak256(b"getSlot0(bytes32)")[..4]);
        let liquidity_selector = hex::encode(&keccak256(b"getLiquidity(bytes32)")[..4]);
        let slot0_data = format!("0x{slot0_selector}{id_word:064x}");
        let liquidity_data = format!("0x{liquidity_selector}{id_word:064x}");
        let (slot0, liquidity_result) = tokio::join!(
            call_at(provider, V4_STATE_VIEW, &slot0_data, parent_block_hash),
            call_at(provider, V4_STATE_VIEW, &liquidity_data, parent_block_hash)
        );
        let (Some(slot0), Some(liquidity_result)) = (slot0, liquidity_result) else {
            println!("  V4 {pool_id:#x}: StateView lookup failed; excluded");
            return Ok(None);
        };
        let sqrt = word(&slot0, 0);
        let tick = signed_i24(word(&slot0, 1));
        let liquidity = word(&liquidity_result, 0).try_into().unwrap_or(0);
        let fee = if configured_fee == 0x80_0000 {
            word(&slot0, 3).try_into().unwrap_or(0)
        } else {
            configured_fee
        };
        (sqrt, tick, liquidity, fee)
    };

    if sqrt_price_x96.is_zero() {
        println!("  V4 {pool_id:#x}: no initialized price before target; excluded");
        return Ok(None);
    }

    Ok(Some(Pool {
        address: V4_POOL_MANAGER,
        token0: currency0,
        token1: currency1,
        last_updated_block: parent_block,
        variant: PoolVariant::UniswapV4(UniswapV4Pool {
            pool_id: pool_id.0,
            sqrt_price_x96,
            liquidity,
            tick,
            fee,
            hook_address: (hooks != Address::ZERO).then_some(hooks),
            tick_spacing,
        }),
    }))
}

fn apply_prior_logs(pools: &mut [Pool], logs: &[ReplayLog], target_tx_index: u64) -> AppliedEvents {
    let mut applied = AppliedEvents::default();
    let v2_sync = event_topic("Sync(uint112,uint112)");
    let v3_swap = event_topic("Swap(address,address,int256,int256,uint160,uint128,int24)");
    let v3_mint = event_topic("Mint(address,address,int24,int24,uint128,uint256,uint256)");
    let v3_burn = event_topic("Burn(address,int24,int24,uint128,uint256,uint256)");
    let v4_swap = event_topic("Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)");
    let v4_modify = event_topic("ModifyLiquidity(bytes32,address,int24,int24,int256,bytes32)");

    for log in logs.iter().filter(|log| log.tx_index < target_tx_index) {
        let Some(event) = topic0(log) else { continue };
        for pool in pools.iter_mut() {
            match &mut pool.variant {
                PoolVariant::UniswapV2(v2) if pool.address == log.address && event == v2_sync => {
                    let reserve0: u128 = word(&log.data, 0).try_into().unwrap_or(0);
                    let reserve1: u128 = word(&log.data, 1).try_into().unwrap_or(0);
                    if reserve0 > 0 && reserve1 > 0 {
                        v2.reserve0 = reserve0;
                        v2.reserve1 = reserve1;
                        applied.v2_sync += 1;
                    }
                }
                PoolVariant::UniswapV3(v3) if pool.address == log.address => {
                    if event == v3_swap {
                        let sqrt = word(&log.data, 2);
                        let liquidity: u128 = word(&log.data, 3).try_into().unwrap_or(0);
                        let tick = signed_i24(word(&log.data, 4));
                        if !sqrt.is_zero() {
                            v3.sqrt_price_x96 = sqrt;
                            v3.liquidity = liquidity;
                            v3.tick = tick;
                            v3.ticks.clear();
                            applied.v3_swap += 1;
                        }
                    } else if event == v3_mint || event == v3_burn {
                        let lower = signed_i24(word(&log.data, 0));
                        let upper = signed_i24(word(&log.data, 1));
                        let amount: u128 = word(&log.data, 2).try_into().unwrap_or(0);
                        if lower <= v3.tick && v3.tick < upper {
                            if event == v3_mint {
                                v3.liquidity = v3.liquidity.saturating_add(amount);
                            } else {
                                v3.liquidity = v3.liquidity.saturating_sub(amount);
                            }
                            applied.v3_liquidity += 1;
                        }
                    }
                }
                PoolVariant::UniswapV4(v4) if log.address == V4_POOL_MANAGER => {
                    let id = B256::from(v4.pool_id);
                    if log.topics.get(1).copied() != Some(id) {
                        continue;
                    }
                    if event == v4_swap {
                        let sqrt = word(&log.data, 2);
                        let liquidity: u128 = word(&log.data, 3).try_into().unwrap_or(0);
                        let tick = signed_i24(word(&log.data, 4));
                        if !sqrt.is_zero() {
                            v4.sqrt_price_x96 = sqrt;
                            v4.liquidity = liquidity;
                            v4.tick = tick;
                            v4.fee = word(&log.data, 5).try_into().unwrap_or(v4.fee);
                            applied.v4_swap += 1;
                        }
                    } else if event == v4_modify {
                        let lower = signed_i24(word(&log.data, 0));
                        let upper = signed_i24(word(&log.data, 1));
                        let delta = signed_i128(word(&log.data, 2));
                        if lower <= v4.tick && v4.tick < upper {
                            v4.liquidity = if delta >= 0 {
                                v4.liquidity.saturating_add(delta as u128)
                            } else {
                                v4.liquidity.saturating_sub(delta.unsigned_abs())
                            };
                            applied.v4_liquidity += 1;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    applied
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 1 && args.len() != 3 {
        return Err(anyhow!(
            "usage: replay_arb <included-tx-hash> [captured-parent-number captured-parent-hash]"
        ));
    }
    let expected_parent = if args.len() == 3 {
        let number = parse_block_number(&args[1])
            .ok_or_else(|| anyhow!("invalid captured parent block number"))?;
        let hash = args[2]
            .parse::<B256>()
            .context("invalid captured parent block hash")?;
        Some((number, hash))
    } else {
        None
    };
    let http = std::env::var("NETHERMIND_HTTP").unwrap_or_else(|_| "https://your-rpc-endpoint.example".into());
    let provider = ProviderBuilder::new().connect_http(http.parse()?);
    let v4_registry = load_v4_registry();
    let tx_hash: B256 = args[0].parse().context("invalid transaction hash")?;
    let receipt = provider
        .get_transaction_receipt(tx_hash)
        .await?
        .ok_or_else(|| anyhow!("transaction receipt not found"))?;
    let block_number = receipt
        .block_number
        .ok_or_else(|| anyhow!("transaction is not included"))?;
    let parent_block = block_number
        .checked_sub(1)
        .ok_or_else(|| anyhow!("cannot replay a transaction in genesis block"))?;

    let tx_info: Value = provider
        .client()
        .request("eth_getTransactionByHash", (format!("{tx_hash:#x}"),))
        .await
        .context("eth_getTransactionByHash failed")?;
    let tx_block_number = tx_info
        .get("blockNumber")
        .and_then(Value::as_str)
        .and_then(parse_hex_u64)
        .ok_or_else(|| anyhow!("included transaction has no blockNumber"))?;
    if tx_block_number != block_number {
        return Err(anyhow!(
            "receipt/transaction block mismatch: receipt={block_number} transaction={tx_block_number}"
        ));
    }
    let tx_block_hash = tx_info
        .get("blockHash")
        .and_then(Value::as_str)
        .and_then(parse_b256)
        .ok_or_else(|| anyhow!("included transaction has no blockHash"))?;
    let target_header: Value = provider
        .client()
        .request(
            "eth_getBlockByNumber",
            (format!("0x{block_number:x}"), false),
        )
        .await
        .context("failed to load canonical target block header")?;
    let canonical_target_hash = target_header
        .get("hash")
        .and_then(Value::as_str)
        .and_then(parse_b256)
        .ok_or_else(|| anyhow!("target block header has no hash"))?;
    if canonical_target_hash != tx_block_hash {
        return Err(anyhow!(
            "target transaction is no longer on the canonical block: tx_block_hash={tx_block_hash:#x} canonical_hash={canonical_target_hash:#x}"
        ));
    }
    let parent_header: Value = provider
        .client()
        .request(
            "eth_getBlockByNumber",
            (format!("0x{parent_block:x}"), false),
        )
        .await
        .context("failed to load canonical parent block header")?;
    let parent_block_hash = parent_header
        .get("hash")
        .and_then(Value::as_str)
        .and_then(parse_b256)
        .ok_or_else(|| anyhow!("parent block header has no hash"))?;
    if let Some((expected_number, expected_hash)) = expected_parent {
        if parent_block != expected_number || parent_block_hash != expected_hash {
            return Err(anyhow!(
                "captured parent mismatch: expected number={expected_number} hash={expected_hash:#x}; receipt parent number={parent_block} hash={parent_block_hash:#x}"
            ));
        }
        println!("captured parent matched: block={parent_block} hash={parent_block_hash:#x}");
    }
    let target_parent_hash = target_header
        .get("parentHash")
        .and_then(Value::as_str)
        .and_then(parse_b256)
        .ok_or_else(|| anyhow!("target block header has no parentHash"))?;
    if target_parent_hash != parent_block_hash {
        return Err(anyhow!(
            "target/parent headers are not linked: target_parent={target_parent_hash:#x} parent_hash={parent_block_hash:#x}"
        ));
    }
    require_historical_state(&provider, ETH_USD_FEED, parent_block_hash)
        .await
        .with_context(|| {
            format!(
                "cannot replay against parent block {parent_block} ({parent_block_hash:#x})"
            )
        })?;
    let parent_timestamp = parent_header
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_hex_u64)
        .unwrap_or(0);
    let tx_index = tx_info
        .get("transactionIndex")
        .and_then(Value::as_str)
        .and_then(parse_hex_u64)
        .ok_or_else(|| anyhow!("included transaction has no transactionIndex"))?;
    // Reuse this receipt response below for transfer and gas accounting. Keeping
    // the full raw logs also lets the early no-swap path retain useful evidence.
    let receipt_json: Value = provider
        .client()
        .request("eth_getTransactionReceipt", (format!("{tx_hash:#x}"),))
        .await
        .context("eth_getTransactionReceipt failed")?;
    let registered_addresses = load_registered_pool_addresses();
    let registry_available = registered_addresses.is_some();
    if let Some(logs) = receipt_json.get("logs").and_then(Value::as_array) {
        for (receipt_ordinal, raw_log) in logs.iter().enumerate() {
            let topic_values = raw_log.get("topics").and_then(Value::as_array);
            let topic_count = topic_values.map_or(0, Vec::len);
            let topic0 = topic_values
                .and_then(|topics| topics.first())
                .and_then(Value::as_str)
                .and_then(parse_b256);
            let topic1 = topic_values
                .and_then(|topics| topics.get(1))
                .and_then(Value::as_str)
                .and_then(parse_b256);
            let emitter = raw_log
                .get("address")
                .and_then(Value::as_str)
                .and_then(parse_address)
                .unwrap_or(Address::ZERO);
            let classification = classify_receipt_log(
                topic0,
                topic_count,
                data_byte_len(raw_log.get("data")),
                emitter,
            );
            let registration = pool_registration_result(
                classification,
                emitter,
                topic1,
                registered_addresses.as_ref(),
                &v4_registry,
                registry_available,
            );
            println!(
                "[REPLAY-LOG] {}",
                json!({
                    "transaction_hash": format!("{tx_hash:#x}"),
                    "transaction_index": tx_index,
                    "receipt_ordinal": receipt_ordinal,
                    "log_index": raw_log.get("logIndex").cloned().unwrap_or(Value::Null),
                    "address": raw_log.get("address").cloned().unwrap_or(Value::Null),
                    "topic0": topic0.map(|topic| format!("{topic:#x}")),
                    "topic_count": topic_count,
                    "data_bytes": data_byte_len(raw_log.get("data")),
                    "decoder_classification": classification.class,
                    "decoder_reason": classification.reason,
                    "pool_registration_result": registration,
                })
            );
        }
    }
    let tx_to = tx_info
        .get("to")
        .and_then(Value::as_str)
        .and_then(parse_address);
    let tx_from = tx_info
        .get("from")
        .and_then(Value::as_str)
        .and_then(parse_address);

    let v2_topic = B256::from_str(V2_SWAP)?;
    let v3_topic = B256::from_str(V3_SWAP)?;
    let v4_topic = event_topic("Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)");
    let mut metas = Vec::<PoolMeta>::new();
    let mut push_meta = |meta: PoolMeta| {
        if !metas.iter().any(|existing| {
            existing.address == meta.address
                && existing.kind == meta.kind
                && existing.pool_id == meta.pool_id
        }) {
            metas.push(meta);
        }
    };
    for log in receipt.inner.logs() {
        let Some(signature) = log.topics().first().copied() else {
            continue;
        };
        if signature == v2_topic {
            push_meta(PoolMeta {
                address: log.address(),
                kind: PoolKind::V2,
                pool_id: None,
            });
        } else if signature == v3_topic {
            push_meta(PoolMeta {
                address: log.address(),
                kind: PoolKind::V3,
                pool_id: None,
            });
        } else if signature == v4_topic && log.address() == V4_POOL_MANAGER {
            if let Some(pool_id) = log.topics().get(1).copied() {
                push_meta(PoolMeta {
                    address: V4_POOL_MANAGER,
                    kind: PoolKind::V4,
                    pool_id: Some(pool_id),
                });
            }
        }
    }

    if metas.is_empty() {
        println!(
            "[REPLAY-OUTCOME] {}",
            json!({
                "stage": "receipt_event_discovery",
                "reason": "no_supported_swap_event",
                "transaction_hash": format!("{tx_hash:#x}"),
                "transaction_index": tx_index,
            })
        );
        println!("RESULT: no recognized V2/V3/V4 Swap events in transaction receipt");
        return Ok(());
    }

    println!(
        "tx={tx_hash:#x} block={block_number} tx_index={tx_index} target={}",
        tx_to
            .map(|address| format!("{address:#x}"))
            .unwrap_or_else(|| "contract_creation/unknown".into())
    );
    println!(
        "canonical block verified: target={canonical_target_hash:#x} parent={parent_block_hash:#x}"
    );
    println!(
        "target receipt pools: V2={} V3={} V4={}",
        metas
            .iter()
            .filter(|meta| meta.kind == PoolKind::V2)
            .count(),
        metas
            .iter()
            .filter(|meta| meta.kind == PoolKind::V3)
            .count(),
        metas
            .iter()
            .filter(|meta| meta.kind == PoolKind::V4)
            .count(),
    );

    let mut raw_block_logs = Vec::<Value>::new();
    let mut queried_addresses = HashSet::<Address>::new();
    for meta in &metas {
        if queried_addresses.insert(meta.address) {
            raw_block_logs
                .extend(get_logs(&provider, block_filter(meta.address, canonical_target_hash)).await?);
        }
    }
    if raw_block_logs.iter().any(|log| {
        log.get("blockHash")
            .and_then(Value::as_str)
            .and_then(parse_b256)
            != Some(canonical_target_hash)
    }) {
        return Err(anyhow!("block log response contains a non-canonical target-block hash"));
    }
    let mut block_logs = raw_block_logs
        .iter()
        .filter_map(parse_replay_log)
        .collect::<Vec<_>>();
    if block_logs.len() != raw_block_logs.len() {
        return Err(anyhow!("one or more target-block logs could not be decoded"));
    }
    if block_logs
        .iter()
        .any(|log| log.block_hash != canonical_target_hash)
    {
        return Err(anyhow!("decoded target-block logs do not match the canonical hash"));
    }
    block_logs.sort_by_key(|log| (log.tx_index, log.log_index));

    let mut built = Vec::<Pool>::new();
    let mut quoteable_v2 = HashSet::<Address>::new();
    for meta in metas.iter().filter(|meta| meta.kind != PoolKind::V4) {
        let token0_result = call_at(&provider, meta.address, "0x0dfe1681", parent_block_hash).await;
        let token1_result = call_at(&provider, meta.address, "0xd21220a7", parent_block_hash).await;
        let (Some(token0_raw), Some(token1_raw)) = (token0_result, token1_result) else {
            println!(
                "  {:?} {:#x}: token metadata fetch failed",
                meta.kind, meta.address
            );
            continue;
        };
        let token0 = addr_from_word(&token0_raw, 0);
        let token1 = addr_from_word(&token1_raw, 0);
        if token0 == Address::ZERO || token1 == Address::ZERO {
            println!(
                "  {:?} {:#x}: invalid token metadata",
                meta.kind, meta.address
            );
            continue;
        }

        match meta.kind {
            PoolKind::V2 => {
                let factory = call_at(&provider, meta.address, "0xc45a0155", parent_block_hash)
                    .await
                    .map(|raw| addr_from_word(&raw, 0));
                let uniswap_v2_factory = address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f");
                let sushi_factory = address!("C0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac");
                let pancake_v2_factory = address!("1097053Fd2ea711dad45caCcc45EfF7548fCB362");
                let (fee, fee_is_known) = match factory {
                    Some(factory) if factory == pancake_v2_factory => (25, true),
                    Some(factory) if factory == uniswap_v2_factory || factory == sushi_factory => {
                        (30, true)
                    }
                    _ => (30, false),
                };
                if let Some(reserves) =
                    call_at(&provider, meta.address, "0x0902f1ac", parent_block_hash).await
                {
                    let reserve0: u128 = word(&reserves, 0).try_into().unwrap_or(0);
                    let reserve1: u128 = word(&reserves, 1).try_into().unwrap_or(0);
                    if reserve0 > 0 && reserve1 > 0 {
                        built.push(Pool {
                            address: meta.address,
                            token0,
                            token1,
                            last_updated_block: parent_block,
                            variant: PoolVariant::UniswapV2(UniswapV2Pool {
                                reserve0,
                                reserve1,
                                fee,
                            }),
                        });
                        if fee_is_known {
                            quoteable_v2.insert(meta.address);
                        } else {
                            println!("  V2 {:#x}: state reconstructed; unknown factory fee, excluded from quote", meta.address);
                        }
                    }
                }
            }
            PoolKind::V3 => {
                let (slot0, liquidity, fee, factory) = tokio::join!(
                    call_at(&provider, meta.address, "0x3850c7bd", parent_block_hash),
                    call_at(&provider, meta.address, "0x1a686502", parent_block_hash),
                    call_at(&provider, meta.address, "0xddca3f43", parent_block_hash),
                    call_at(&provider, meta.address, "0xc45a0155", parent_block_hash)
                );
                if let (Some(slot0), Some(liquidity)) = (slot0, liquidity) {
                    let sqrt_price_x96 = word(&slot0, 0);
                    let tick = signed_i24(word(&slot0, 1));
                    let liquidity: u128 = word(&liquidity, 0).try_into().unwrap_or(0);
                    let Some(fee) = fee
                        .as_deref()
                        .and_then(|raw| word(raw, 0).try_into().ok())
                    else {
                        println!(
                            "  V3 {:#x}: fee() unavailable or malformed; excluded from quote",
                            meta.address
                        );
                        continue;
                    };
                    let factory = factory
                        .as_deref()
                        .map(|raw| addr_from_word(raw, 0))
                        .filter(|address| *address != Address::ZERO);
                    if factory.map_or(true, |address| !supported_v3_factory(address)) {
                        println!(
                            "  V3 {:#x}: factory={:?} is not allowlisted; excluded from quote",
                            meta.address, factory
                        );
                    }
                    if !sqrt_price_x96.is_zero() && liquidity > 0 {
                        let ticks = if factory.map_or(false, supported_v3_factory) {
                            load_v3_ticks(
                                &provider,
                                meta.address,
                                tick,
                                fee,
                                parent_block_hash,
                            )
                            .await
                        } else {
                            Vec::new()
                        };
                        built.push(Pool {
                            address: meta.address,
                            token0,
                            token1,
                            last_updated_block: parent_block,
                            variant: PoolVariant::UniswapV3(UniswapV3Pool {
                                sqrt_price_x96,
                                liquidity,
                                tick,
                                fee,
                                factory,
                                real_reserve0: None,
                                real_reserve1: None,
                                ticks,
                            }),
                        });
                    }
                }
            }
            PoolKind::V4 => unreachable!(),
        }
    }

    for meta in metas.iter().filter(|meta| meta.kind == PoolKind::V4) {
        let Some(pool_id) = meta.pool_id else {
            continue;
        };
        if let Some(pool) = build_v4_pool(
            &provider,
            pool_id,
            block_number,
            parent_block,
            parent_block_hash,
            tx_index,
            &block_logs,
            &v4_registry,
        )
        .await?
        {
            built.push(pool);
        }
    }

    let applied = apply_prior_logs(&mut built, &block_logs, tx_index);
    println!(
        "pre-tx state source: parent block {parent_block} + prior block-{block_number} logs; applied V2 Sync={} V3 Swap={} Mint/Burn={} V4 Swap={} ModifyLiquidity={}",
        applied.v2_sync, applied.v3_swap, applied.v3_liquidity, applied.v4_swap, applied.v4_liquidity
    );
    println!("reconstructed {}/{} target pools", built.len(), metas.len());
    print_pre_tx_pool_states(&built, &quoteable_v2);
    let observed_first_input =
        print_target_swap_sequence(&built, &block_logs, tx_index);

    // Receipt facts are exact even when the local route model is incomplete.
    // ERC20 transfer deltas for the transaction participants help distinguish
    // a cyclic arb from an aggregator swap. These are receipt facts, not a full
    // wallet PnL calculation (native internal calls, rebasing tokens and prices
    // for arbitrary assets still require separate accounting).
    let transfer_topic = event_topic("Transfer(address,address,uint256)");
    let mut transfer_deltas = HashMap::<(Address, Address), (U256, U256)>::new();
    if let Some(logs) = receipt_json.get("logs").and_then(Value::as_array) {
        for log in logs {
            let Some(topics) = log.get("topics").and_then(Value::as_array) else {
                continue;
            };
            if topics.len() < 3 || topics[0].as_str().and_then(parse_b256) != Some(transfer_topic) {
                continue;
            }
            let Some(token) = log
                .get("address")
                .and_then(Value::as_str)
                .and_then(parse_address)
            else {
                continue;
            };
            let (Some(from), Some(to), Some(amount)) = (
                topics[1].as_str().and_then(address_from_topic),
                topics[2].as_str().and_then(address_from_topic),
                log.get("data").and_then(Value::as_str).and_then(parse_u256),
            ) else {
                continue;
            };
            let from_entry = transfer_deltas
                .entry((token, from))
                .or_insert((U256::ZERO, U256::ZERO));
            from_entry.1 = from_entry.1.saturating_add(amount);
            let to_entry = transfer_deltas
                .entry((token, to))
                .or_insert((U256::ZERO, U256::ZERO));
            to_entry.0 = to_entry.0.saturating_add(amount);
        }
    }
    let participant_deltas = transfer_deltas
        .into_iter()
        .filter_map(|((token, address), (received, sent))| {
            if Some(address) != tx_from && Some(address) != tx_to {
                return None;
            }
            if received == sent {
                return None;
            }
            let (sign, magnitude) = if received > sent {
                ("+", received - sent)
            } else {
                ("-", sent - received)
            };
            Some((token, address, sign, magnitude))
        })
        .collect::<Vec<_>>();
    if !participant_deltas.is_empty() {
        println!("receipt ERC20 transfer deltas for tx.from/tx.to (raw units; not valued PnL):");
        for (token, address, sign, amount) in participant_deltas {
            println!("  account={address:#x} token={token:#x} net={sign}{amount}");
        }
    } else {
        println!("receipt ERC20 transfer deltas: none for tx.from or tx.to");
    }

    let gas_used = receipt_json
        .get("gasUsed")
        .and_then(Value::as_str)
        .and_then(parse_hex_u64);
    let effective_gas_price = receipt_json
        .get("effectiveGasPrice")
        .and_then(Value::as_str)
        .and_then(parse_u256);
    if let (Some(gas_used), Some(effective_gas_price)) = (gas_used, effective_gas_price) {
        let gas_eth = gas_used as f64 * u256_to_f64(effective_gas_price) / 1e18;
        let eth_usd = eth_usd_at_block(&provider, parent_block_hash, parent_timestamp).await;
        if let Some(eth_usd) = eth_usd {
            println!("actual receipt gas: {gas_used} × {} wei/gas = {:.8} ETH (~${:.2} at block price ${:.2}/ETH)", effective_gas_price, gas_eth, gas_eth * eth_usd, eth_usd);
        } else {
            println!("actual receipt gas: {gas_used} × {} wei/gas = {:.8} ETH; historical ETH/USD oracle unavailable or stale", effective_gas_price, gas_eth);
        }
    } else {
        println!("actual receipt gas: gasUsed/effectiveGasPrice unavailable from this RPC");
    }

    let weth = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    let usdc = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    let usdt = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
    let dai = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
    let hubs = [weth, usdc, usdt, dai];
    let mut hub_decimals = Vec::new();
    for token in hubs {
        if let Some(decimals) = token_decimals(&provider, token, parent_block_hash).await {
            hub_decimals.push((token, decimals));
        }
    }
    let eth_usd = eth_usd_at_block(&provider, parent_block_hash, parent_timestamp).await;

    // V4 is reconstructed for coverage and ordering diagnostics, but it is not
    // included in the quote graph until hooks/tick spacing are modeled exactly.
    let quote_pools = built
        .iter()
        .filter(|pool| match &pool.variant {
            PoolVariant::UniswapV2(_) => quoteable_v2.contains(&pool.address),
            PoolVariant::UniswapV3(v3) => {
                matches!(v3.fee, 100 | 500 | 3000 | 10_000)
                    && v3.factory.map_or(false, supported_v3_factory)
            }
            PoolVariant::UniswapV4(_) => false,
            _ => false,
        })
        .cloned()
        .collect::<Vec<_>>();

    fn dfs(
        pools: &[Pool],
        used: &mut [bool],
        current_token: Address,
        current_amount: U256,
        start_token: Address,
        depth: usize,
        best_output: &mut U256,
    ) {
        if depth >= 2 && current_token == start_token {
            if current_amount > *best_output {
                *best_output = current_amount;
            }
            return;
        }
        if depth >= pools.len() {
            return;
        }
        for index in 0..pools.len() {
            if used[index] {
                continue;
            }
            let pool = &pools[index];
            let next_token = if pool.token0 == current_token {
                pool.token1
            } else if pool.token1 == current_token {
                pool.token0
            } else {
                continue;
            };
            let fee_bps = detect_dex_fee(pool).basis_points();
            if let Some(quote) =
                compute_pool_impact(pool, current_amount, current_token, fee_bps)
            {
                if quote.amount_out.is_zero() {
                    continue;
                }
                used[index] = true;
                dfs(
                    pools,
                    used,
                    next_token,
                    quote.amount_out,
                    start_token,
                    depth + 1,
                    best_output,
                );
                used[index] = false;
            }
        }
    }

    let mut best_usd = f64::NEG_INFINITY;
    let mut best_label = "";
    let mut best_size = 0.0f64;
    for (borrow, decimals) in hub_decimals {
        if !quote_pools
            .iter()
            .any(|pool| pool.token0 == borrow || pool.token1 == borrow)
        {
            continue;
        }
        let token_usd = if borrow == weth {
            let Some(price) = eth_usd else { continue };
            price
        } else {
            // Stablecoin parity is an explicit diagnostic assumption, not an oracle quote.
            1.0
        };
        let Some(unit) = pow10(decimals) else {
            continue;
        };
        let unit_f = u256_to_f64(unit);
        let mut sizes = Vec::with_capacity(16);
        for divisor in [10_000u64, 3_000, 1_000, 300, 100, 30, 10, 3] {
            let amount_in = unit / U256::from(divisor);
            if !amount_in.is_zero() {
                sizes.push(amount_in);
            }
        }
        for multiplier in [1u64, 3, 10, 30, 100, 300, 1_000] {
            if let Some(amount_in) = unit.checked_mul(U256::from(multiplier)) {
                sizes.push(amount_in);
            }
        }
        if let Some((observed_token, observed_amount)) = observed_first_input {
            if observed_token == borrow && !observed_amount.is_zero() {
                sizes.push(observed_amount);
            }
        }
        sizes.sort_unstable();
        sizes.dedup();
        for amount_in in sizes {
            let mut used = vec![false; quote_pools.len()];
            let mut output = U256::ZERO;
            dfs(
                &quote_pools,
                &mut used,
                borrow,
                amount_in,
                borrow,
                0,
                &mut output,
            );
            if output > amount_in {
                let profit_token = u256_to_f64(output - amount_in) / unit_f;
                let profit_usd = profit_token * token_usd;
                if profit_usd > best_usd {
                    best_usd = profit_usd;
                    best_label = if borrow == weth {
                        "WETH"
                    } else if borrow == usdc {
                        "USDC"
                    } else if borrow == usdt {
                        "USDT"
                    } else {
                        "DAI"
                    };
                    best_size = u256_to_f64(amount_in) / unit_f;
                }
            }
        }
    }

    println!(
        "quote scope: {} V2/V3 pools; V4 excluded; V3 limited to standard fee tiers and active-tick interval",
        quote_pools.len()
    );
    if best_usd.is_finite() {
        println!(
            "best local cycle estimate: gross=${best_usd:.4} borrow={best_label} size≈{best_size:.8} token units"
        );
        println!("VERDICT: diagnostic estimate only; it does not reproduce the competitor's exact route or establish capturable net PnL.");
    } else {
        println!(
            "best local cycle estimate: none across reconstructed supported pools and tested sizes"
        );
        println!("VERDICT: inconclusive if target pools are missing, V4/hooks are involved, or route sizing differs from this bounded sweep.");
    }
    println!("stablecoin USD conversion assumes $1; WETH uses the historical Chainlink ETH/USD answer at parent-block state.");
    println!(
        "builder payment and realized token PnL are not inferred from this pool-cycle estimate."
    );
    println!(
        "[REPLAY-OUTCOME] {}",
        json!({
            "stage": "bounded_cycle_estimate",
            "reason": if best_usd.is_finite() {
                "bounded_cycle_estimate_found"
            } else {
                "no_cycle_in_bounded_sweep"
            },
            "transaction_hash": format!("{tx_hash:#x}"),
            "transaction_index": tx_index,
            "reconstructed_pools": built.len(),
            "quoteable_pools": quote_pools.len(),
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify(signature: &str, topic_count: usize, data_bytes: usize, emitter: Address) -> ReceiptLogClassification {
        classify_receipt_log(
            Some(event_topic(signature)),
            topic_count,
            Some(data_bytes),
            emitter,
        )
    }

    #[test]
    fn classifies_known_v2_v3_and_v4_swap_shapes() {
        assert_eq!(
            classify(
                "Swap(address,uint256,uint256,uint256,uint256,address)",
                3,
                128,
                address!("0000000000000000000000000000000000000001"),
            ),
            ReceiptLogClassification {
                class: "v2_swap",
                reason: "supported_swap_event",
                supported_swap: true,
            }
        );
        assert_eq!(
            classify(
                "Swap(address,address,int256,int256,uint160,uint128,int24)",
                3,
                160,
                address!("0000000000000000000000000000000000000001"),
            )
            .class,
            "v3_swap"
        );
        assert_eq!(
            classify(
                "Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)",
                3,
                192,
                V4_POOL_MANAGER,
            )
            .class,
            "v4_swap"
        );
    }

    #[test]
    fn rejects_malformed_shape_and_wrong_v4_emitter() {
        let malformed = classify(
            "Swap(address,uint256,uint256,uint256,uint256,address)",
            2,
            128,
            address!("0000000000000000000000000000000000000001"),
        );
        assert_eq!(malformed.reason, "swap_shape_mismatch");
        assert!(!malformed.supported_swap);

        let wrong_emitter = classify(
            "Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)",
            3,
            192,
            address!("0000000000000000000000000000000000000001"),
        );
        assert_eq!(wrong_emitter.reason, "v4_swap_wrong_emitter");
        assert!(!wrong_emitter.supported_swap);
    }

    #[test]
    fn labels_unknown_topics_and_pool_registration() {
        let unknown = classify_receipt_log(
            Some(event_topic("Unrecognized(uint256)")),
            1,
            Some(32),
            address!("0000000000000000000000000000000000000001"),
        );
        assert_eq!(unknown.reason, "unsupported_topic");

        let supported = classify(
            "Swap(address,uint256,uint256,uint256,uint256,address)",
            3,
            128,
            address!("0000000000000000000000000000000000000001"),
        );
        let registered_address = address!("0000000000000000000000000000000000000001");
        let registered = HashSet::from([registered_address]);
        let empty_v4 = HashMap::new();
        assert_eq!(
            pool_registration_result(
                supported,
                registered_address,
                None,
                Some(&registered),
                &empty_v4,
                true,
            ),
            "registered"
        );
        assert_eq!(
            pool_registration_result(
                supported,
                address!("0000000000000000000000000000000000000002"),
                None,
                Some(&registered),
                &empty_v4,
                true,
            ),
            "unregistered"
        );
    }
}
