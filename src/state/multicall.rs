//! Multicall Utility for Batch RPC Calls
//!
//! Aggregates multiple contract calls into single RPC request
//! for 10-50x speedup in pool discovery

use alloy::primitives::{address, Address, Bytes};
use alloy::providers::RootProvider;
use alloy::rpc::types::BlockId;
use alloy::sol;
use alloy::transports::http::{Client, Http};
use futures_util::StreamExt;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tracing::{info, warn};

// Hydration, reserve refresh, and tick discovery each create their own batcher.
// On a shared public endpoint, a per-batcher limit still lets those callers burst
// concurrently, so pace their aggregate3 requests through one process-wide gate.
static SHARED_RPC_MULTICALL_GATE: OnceLock<tokio::sync::Mutex<Option<Instant>>> = OnceLock::new();
static MULTICALL_CONCURRENCY_GATE: OnceLock<Arc<Semaphore>> = OnceLock::new();
static MULTICALL_MAX_CONCURRENCY: OnceLock<usize> = OnceLock::new();
const DEFAULT_MULTICALL_MAX_CONCURRENCY: usize = 4;
const MAX_MULTICALL_MAX_CONCURRENCY: usize = 16;

fn multicall_max_concurrency() -> usize {
    *MULTICALL_MAX_CONCURRENCY.get_or_init(|| {
        let configured = std::env::var("MEV_MULTICALL_MAX_CONCURRENCY")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok());
        let concurrency = configured
            .unwrap_or(DEFAULT_MULTICALL_MAX_CONCURRENCY)
            .clamp(1, MAX_MULTICALL_MAX_CONCURRENCY);
        info!(
            "[MULTICALL-CONCURRENCY] active={} source={}",
            concurrency,
            if configured.is_some() { "environment" } else { "default" }
        );
        concurrency
    })
}

// Multicall3 contract (deployed on all major chains)
const MULTICALL3: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");

sol! {
    #[sol(rpc)]
    interface IMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }

        struct Result {
            bool success;
            bytes returnData;
        }

        function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
    }
}

pub struct MulticallBatcher {
    provider: Arc<RootProvider>,
    max_batch_size: usize,
    low_rate_rpc: bool,
}

impl MulticallBatcher {
    pub fn new(provider: Arc<RootProvider>) -> Self {
        let shared_rpc = std::env::var("NETHERMIND_HTTP")
            .map(|url| url.to_ascii_lowercase().contains("publicnode"))
            .unwrap_or(false)
            || std::env::var("LOW_RATE_RPC_MODE")
                .map(|value| value.eq_ignore_ascii_case("true") || value == "1")
                .unwrap_or(false);
        Self {
            provider,
            max_batch_size: 1000, // V53: Increased to refresh all pools faster
            low_rate_rpc: shared_rpc,
        }
    }

    async fn pace_shared_rpc(low_rate_rpc: bool) {
        if !low_rate_rpc {
            return;
        }
        let gate = SHARED_RPC_MULTICALL_GATE
            .get_or_init(|| tokio::sync::Mutex::new(None));
        let mut last_request = gate.lock().await;
        if let Some(previous) = *last_request {
            let elapsed = previous.elapsed();
            // The shared public endpoint returned 429s for three sequential
            // pool hydrations spaced 200ms apart. Non-critical hydration can
            // wait; leave room for block and receipt reads on the same endpoint.
            let minimum_spacing = Duration::from_millis(1_000);
            if elapsed < minimum_spacing {
                tokio::time::sleep(minimum_spacing - elapsed).await;
            }
        }
        *last_request = Some(Instant::now());
    }

    /// Execute a batch against `latest` and return results.
    pub async fn execute_batch(&self, calls: Vec<(Address, Bytes)>) -> Vec<Option<Bytes>> {
        self.execute_batch_inner(calls, None).await
    }

    /// Execute all chunks against one canonical block hash. State snapshots
    /// should use this so parallel chunks cannot observe different block heads.
    pub async fn execute_batch_at(
        &self,
        calls: Vec<(Address, Bytes)>,
        block_id: BlockId,
    ) -> Vec<Option<Bytes>> {
        self.execute_batch_inner(calls, Some(block_id)).await
    }

    async fn execute_batch_inner(
        &self,
        calls: Vec<(Address, Bytes)>,
        block_id: Option<BlockId>,
    ) -> Vec<Option<Bytes>> {
        if calls.is_empty() {
            return vec![];
        }

        let chunk_size = self.max_batch_size;
        let chunk_count = calls.len().div_ceil(chunk_size);
        let mut ordered_results: Vec<Option<Vec<Option<Bytes>>>> =
            std::iter::repeat_with(|| None).take(chunk_count).collect();

        let mut calls = calls.into_iter();
        let mut chunks = Vec::with_capacity(chunk_count);
        loop {
            let chunk: Vec<_> = calls.by_ref().take(chunk_size).collect();
            if chunk.is_empty() {
                break;
            }
            chunks.push(chunk);
        }
        let provider = self.provider.clone();
        let low_rate_rpc = self.low_rate_rpc;

        // Keep the RPC fan-out bounded across all MulticallBatcher instances.
        // Low-rate endpoints are additionally serialized by `pace_shared_rpc`.
        let chunk_results = futures_util::stream::iter(chunks.into_iter().enumerate().map(
            |(index, chunk)| {
                let provider = provider.clone();
                async move {
                    (
                        index,
                        Self::execute_chunk(provider, low_rate_rpc, chunk, block_id).await,
                    )
                }
            },
        ))
        .buffer_unordered(multicall_max_concurrency())
        .collect::<Vec<_>>()
        .await;

        for (index, result) in chunk_results {
            ordered_results[index] = Some(result);
        }

        ordered_results
            .into_iter()
            .flat_map(|result| result.unwrap_or_default())
            .collect()
    }

    async fn execute_chunk(
        provider: Arc<RootProvider>,
        low_rate_rpc: bool,
        chunk: Vec<(Address, Bytes)>,
        block_id: Option<BlockId>,
    ) -> Vec<Option<Bytes>> {
        let semaphore = MULTICALL_CONCURRENCY_GATE
            .get_or_init(|| Arc::new(Semaphore::new(multicall_max_concurrency())))
            .clone();
        let _permit = match semaphore.acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => return vec![None; chunk.len()],
        };
        let multicall = IMulticall3::new(MULTICALL3, provider);
        let mut retry_attempt = 0u8;

        loop {
            Self::pace_shared_rpc(low_rate_rpc).await;
            let multicall_calls: Vec<IMulticall3::Call3> = chunk
                .iter()
                .map(|(target, data)| IMulticall3::Call3 {
                    target: *target,
                    allowFailure: true,
                    callData: data.clone(),
                })
                .collect();

            let mut request = multicall.aggregate3(multicall_calls);
            if let Some(block_id) = block_id {
                request = request.block(block_id);
            }

            match request.call().await {
                Ok(results) => {
                    return results
                        .into_iter()
                        .map(|result| result.success.then_some(result.returnData))
                        .collect();
                }
                Err(error) => {
                    let error_text = format!("{error:?}").to_ascii_lowercase();
                    let rate_limited = error_text.contains("429")
                        || error_text.contains("rate limit exceeded");
                    if low_rate_rpc && rate_limited && retry_attempt < 2 {
                        let cooldown = if retry_attempt == 0 { 10 } else { 30 };
                        retry_attempt += 1;
                        warn!(
                            "Multicall3 aggregate3 rate-limited calls={} retry={}/2 cooldown_secs={}",
                            chunk.len(), retry_attempt, cooldown
                        );
                        tokio::time::sleep(Duration::from_secs(cooldown)).await;
                        continue;
                    }

                    warn!("Multicall3 aggregate3 failed calls={}: {:?}", chunk.len(), error);
                    // The caller applies the longer block-level backoff.
                    return vec![None; chunk.len()];
                }
            }
        }
    }

    /// Helper to encode ERC20 balanceOf call
    pub fn encode_balance_of(account: Address) -> Bytes {
        // balanceOf(address) = 0x70a08231
        let mut data = vec![0x70, 0xa0, 0x82, 0x31];
        data.extend_from_slice(&[0u8; 12]); // padding
        data.extend_from_slice(account.as_slice());
        Bytes::from(data)
    }

    /// Helper to encode UniswapV2 getReserves call
    pub fn encode_get_reserves() -> Bytes {
        // getReserves() = 0x0902f1ac
        Bytes::from(vec![0x09, 0x02, 0xf1, 0xac])
    }

    /// Helper to encode token0() call
    pub fn encode_token0() -> Bytes {
        // token0() = 0x0dfe1681
        Bytes::from(vec![0x0d, 0xfe, 0x16, 0x81])
    }

    /// Helper to encode token1() call
    pub fn encode_token1() -> Bytes {
        // token1() = 0xd21220a7
        Bytes::from(vec![0xd2, 0x12, 0x20, 0xa7])
    }

    /// Helper to encode UniswapV3 slot0() call
    pub fn encode_slot0() -> Bytes {
        // slot0() = 0x3850c7bd
        Bytes::from(vec![0x38, 0x50, 0xc7, 0xbd])
    }

    /// Helper to encode UniswapV3 liquidity() call
    pub fn encode_liquidity() -> Bytes {
        // liquidity() = 0x1a686502
        Bytes::from(vec![0x1a, 0x68, 0x65, 0x02])
    }

    /// Helper to encode UniswapV4 getSlot0(bytes32 poolId) call
    pub fn encode_v4_slot0(pool_id: [u8; 32]) -> Bytes {
        // StateView.getSlot0(bytes32) — selector verified via keccak (web3_sha3).
        // (The old 0x25a9544c was a placeholder and reverted on every call.)
        let mut data = vec![0xc8, 0x15, 0x64, 0x1c];
        data.extend_from_slice(&pool_id);
        Bytes::from(data)
    }

    /// Helper to encode UniswapV4 StateView.getLiquidity(bytes32 poolId) call
    pub fn encode_v4_liquidity(pool_id: [u8; 32]) -> Bytes {
        // StateView.getLiquidity(bytes32) — selector verified via keccak (web3_sha3).
        // (The old 0x6878b6de was a placeholder and reverted on every call.)
        let mut data = vec![0xfa, 0x67, 0x93, 0xd5];
        data.extend_from_slice(&pool_id);
        Bytes::from(data)
    }
}




