use crate::collector::{CollectorEvent, PoolEvent, PoolUpdate};
use crate::decoder::DeepDecoder;
use crate::types::PendingTransaction;
use alloy::primitives::{Address, TxHash, U256};
use alloy::eips::eip2718::Encodable2718;
use alloy::providers::{Provider, ProviderBuilder, RootProvider, WsConnect};
use alloy::pubsub::PubSubFrontend;
use alloy::rpc::types::{BlockNumberOrTag, BlockTransactionsKind, Filter, Log};
use alloy::sol_types::SolEvent;
use alloy::transports::http::{Client, Http};
use anyhow::Result;
use futures_util::StreamExt;
use std::collections::{HashSet, VecDeque};
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tracing::{debug, error, info, warn};

static UNKNOWN_SELECTOR_COUNT: AtomicU64 = AtomicU64::new(0);
static DROPPED_HASH_FETCHES_AT_CAPACITY: AtomicU64 = AtomicU64::new(0);

fn primary_mempool_stream_enabled_from(value: Option<&str>) -> bool {
    !matches!(
        value.map(|value| value.trim().to_ascii_lowercase()).as_deref(),
        Some("false" | "0" | "off" | "no")
    )
}

#[cfg(test)]
mod primary_mempool_stream_config_tests {
    use super::primary_mempool_stream_enabled_from;

    #[test]
    fn primary_mempool_stream_defaults_on_and_accepts_explicit_disable_values() {
        assert!(primary_mempool_stream_enabled_from(None));
        assert!(primary_mempool_stream_enabled_from(Some("true")));
        assert!(primary_mempool_stream_enabled_from(Some("unexpected")));
        for disabled in ["false", "0", "off", "no", " FALSE "] {
            assert!(!primary_mempool_stream_enabled_from(Some(disabled)));
        }
    }
}

fn primary_mempool_stream_enabled() -> bool {
    if crate::config::StrategyProfile::multi_hop_focus_enabled_from_env() {
        return false;
    }
    primary_mempool_stream_enabled_from(
        std::env::var("ENABLE_PRIMARY_MEMPOOL_STREAM")
            .ok()
            .as_deref(),
    )
}

struct UnknownSelectorLog {
    writer: Option<BufWriter<std::fs::File>>,
    bytes_written: u64,
    max_bytes: u64,
}

static UNKNOWN_SELECTOR_WRITER: LazyLock<Mutex<UnknownSelectorLog>> = LazyLock::new(|| {
    // The file is diagnostic only. Cap it so an unknown router selector cannot
    // turn a long-running collector into an unbounded disk writer.
    let max_bytes = std::env::var("UNKNOWN_SELECTOR_LOG_MAX_BYTES")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(4 * 1024 * 1024)
        .clamp(64 * 1024, 64 * 1024 * 1024);
    let bytes_written = std::fs::metadata("unknown_selectors.log")
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let writer = if bytes_written < max_bytes {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("unknown_selectors.log")
            .ok()
            .map(BufWriter::new)
    } else {
        None
    };
    Mutex::new(UnknownSelectorLog { writer, bytes_written, max_bytes })
});

/// Keep a small sample of undecoded selectors without opening and writing the
/// diagnostic file for every pending transaction on the collector hot path.
fn record_unknown_selector(to: Address, input: &[u8]) {
    if UNKNOWN_SELECTOR_COUNT.fetch_add(1, Ordering::Relaxed) % 256 != 0 {
        return;
    }
    let Ok(mut guard) = UNKNOWN_SELECTOR_WRITER.lock() else {
        return;
    };
    let bytes_written = guard.bytes_written;
    let max_bytes = guard.max_bytes;
    if bytes_written >= max_bytes {
        return;
    }
    let selector = hex::encode(&input[..4]);
    let line = format!("{:?},0x{},{}\n", to, selector, input.len());
    if bytes_written.saturating_add(line.len() as u64) > max_bytes {
        return;
    }
    let write_result = match guard.writer.as_mut() {
        Some(writer) => writer.write_all(line.as_bytes()),
        None => return,
    };
    if write_result.is_ok() {
        guard.bytes_written = bytes_written.saturating_add(line.len() as u64);
    } else {
        guard.writer = None;
    }
}

// ============================================================================
// ROUTER WHITELIST - Only process txs TO these addresses (DoS Protection)
// ============================================================================

static ROUTER_WHITELIST: LazyLock<HashSet<Address>> = LazyLock::new(|| {
    let addrs = vec![
        // === MAJOR DEX ROUTERS ===
        "0x7a250d5630B4cF539739dF2C5dAcb4c659F2488D", // Uniswap V2 Router
        "0xE592427A0AEce92De3Edee1F18E0157C05861564", // Uniswap V3 Router
        "0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45", // Uniswap V3 Router 2
        "0x3fC91A3afd70395Cd496C647d5a6CC9D4B2b7FAD", // Uniswap Universal Router
        "0xEf1c6E67703c7BD7107eed8303Fbe6EC2554BF6B", // Uniswap Universal Router (old)
        "0xd9e1cE17f2641f24aE83637ab66a2cca9C378B9F", // Sushiswap Router
        // === AGGREGATORS ===
        "0xDef1C0ded9bec7F1a1670819833240f027b25EfF", // 0x Exchange Proxy
        "0x1111111254EEB25477B68fb85Ed929f73A960582", // 1inch V5 Router
        "0x1111111254fb6c44bAC0beD2854e76F90643097d", // 1inch V4 Router
        "0xDef171Fe48CF0115B1d80b88dc8eAB59176FEe57", // Paraswap V5
        "0x216B4B4Ba9F3e719726886d34a177484278Bfcae", // Paraswap V6
        "0x6131B5fae19EA4f9D964eAc0408E4408b66337b5", // Kyber Aggregation Router
        "0x6352a56caadC4F1E25CD6c75970Fa768A3304e64", // OpenOcean Router
        "0x4752ba5dbc23f44d87826276bf6fd6b1c372ad24", // Odos Router
        "0xcF0feBd3f17CEf5b47b0cD257aCf6025c5BFf3b7", // ApeRouter
        "0x6131B5fae19EA4f9D964eAc0408E4408b66337b5", // Kyber Aggregation Router
        "0x52Aa899454998Be5b000Ad077a46Bbe360F4e497", // FluidDexLite (2026)
        "0xbBbBBBBbbBBBbbbBbbBbbbbBBbBbbbbBbBbbBBbB", // Magpie Router
        "0x6352a56caadC4F1E25CD6c75970Fa768A3304e64", // OpenOcean Exchange
        "0x80C7DD17B01855a6D2347444a0FCC36136a314de", // V3Utils (Position Management)
        "0x2f9EC37d6CcFFf1caB21733BdaDEdE11c823cCB0", // Sickle Factory
        // === LIQUIDITY PROTOCOLS ===
        "0xBA12222222228d8Ba445958a75a0704d566BF2C8", // Balancer Vault
        "0x9008D19f58AAbD9eD0D60971565AA8510560ab41", // CoW Protocol
        "0xbEbc44782C7dB0a1A60Cb6fe97d0b483032FF1C7", // Curve 3Pool
        "0xD51a44d3FaE010294C616388b506AcdA1bfAAE46", // Curve Tricrypto
        // === WALLET/META ===
        "0x881D40237659C251811CEC9c364ef91dC08D300C", // Metamask Swap Router
        "0x00000000000000ADc04C56Bf30aC9d3c0aAF14dC", // Seaport 1.5
        "0x00000000000001ad428e4906aE43D8F9852d0dD6", // Seaport 1.6
        "0x0000000000000068F116a894984e2DB1123eB395", // Seaport 1.7 (2026)
        // === MEV BOT TARGETS ===
        "0x3fC91A3afd70395Cd496C647d5a6CC9D4B2b7FAD", // Uniswap UniversalRouter V2
        "0x000000000004444c5dc75cB358380D2e3dE08A90", // Uniswap V4 Pool Manager
        "0x6000da47483062A0D734Ba3dc7576Ce6A0B645C4", // Morpho Blue
        "0xC13e21B648A5Ee794902342038FF3aDAB66BE987", // Spark Pool
        "0x3328F7f4A1D1C57c35df56bBf0c9dCAFCA309C49", // Banana Gun Router
        "0x80a64c6D7f12C47B7c66c5B4E20E72bc0f6D90a1", // Maestro Router
    ];

    addrs.into_iter().filter_map(|s| s.parse().ok()).collect()
});

// Define events using alloy::sol! for efficient decoding
alloy::sol! {
    #[derive(Debug)]
    event Sync(uint112 reserve0, uint112 reserve1);

    #[derive(Debug)]
    event Swap(
        address indexed sender,
        address indexed recipient,
        int256 amount0,
        int256 amount1,
        uint160 sqrtPriceX96,
        uint128 liquidity,
        int24 tick
    );

    #[derive(Debug)]
    event V3Mint(
        address sender,
        address indexed owner,
        int24 indexed tickLower,
        int24 indexed tickUpper,
        uint128 amount,
        uint256 amount0,
        uint256 amount1
    );

    #[derive(Debug)]
    event V3Burn(
        address indexed owner,
        int24 indexed tickLower,
        int24 indexed tickUpper,
        uint128 amount,
        uint256 amount0,
        uint256 amount1
    );

    #[derive(Debug)]
    event CurveSwap(
        address indexed buyer,
        int128 sold_id,
        uint256 tokens_sold,
        int128 bought_id,
        uint256 tokens_bought
    );

    #[derive(Debug)]
    event BalancerSwap(
        bytes32 indexed poolId,
        address indexed tokenIn,
        address indexed tokenOut,
        uint256 amountIn,
        uint256 amountOut
    );

    // Uniswap V4 PoolManager singleton Swap (different signature from V3).
    #[derive(Debug)]
    event UniswapV4Swap(
        bytes32 indexed id,
        address indexed sender,
        int128 amount0,
        int128 amount1,
        uint160 sqrtPriceX96,
        uint128 liquidity,
        int24 tick,
        uint24 fee
    );

    #[derive(Debug)]
    event UniswapV4ModifyLiquidity(
        bytes32 indexed id,
        address indexed sender,
        int24 tickLower,
        int24 tickUpper,
        int256 liquidityDelta,
        bytes32 salt
    );

    // Pool creation metadata. Keep the event name and indexed fields exact: its
    // topic is `Initialize(bytes32,address,address,uint24,int24,address,uint160,int24)`.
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

/// The Firehose: Ingests data from the node and pushes to the engine
pub struct Collector {
    ws_url: Option<String>,
    http_url: String,
    sender: crate::collector::EventSender,
}

impl Collector {
    pub fn new(ws_url: Option<String>, http_url: String, sender: crate::collector::EventSender) -> Self {
        Self { ws_url, http_url, sender }
    }

    /// Start all streams (Blocks, Logs, Mempool)
    pub async fn start(&self) -> Result<()> {
        // MEV-Share intake is started once by main via MevShareEliteListener.
        match self.try_start_ws().await {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(e) => {
                warn!("Collector WS startup failed: {e}");
            }
        }

        self.start_http_polling().await
    }

    async fn try_start_ws(&self) -> Result<bool> {
        let Some(ws_url) = self.ws_url.as_ref() else {
            warn!("No WebSocket URL configured (NETHERMIND_WS). Falling back to HTTP polling.");
            return Ok(false);
        };

        info!("Starting Collector via WebSocket: {}", ws_url);

        // Create a WS provider
        let ws = WsConnect::new(ws_url);
        let provider = match alloy::rpc::client::RpcClient::builder()
            .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::WebSocket))
            .ws(ws)
            .await
        {
            Ok(client) => ProviderBuilder::new()
                .disable_recommended_fillers()
                .connect_client(client),
            Err(e) => {
                // Common: WS url points to HTTP port -> handshake returns HTTP 200 OK
                warn!(
                    "WebSocket connect failed ({}). Hint: ensure your node exposes WS (often port 8546) and NETHERMIND_WS points to the WS endpoint.",
                    e
                );
                return Ok(false);
            }
        };
        let ws_url_owned = ws_url.clone();
        // A low-rate HTTP head check backs up WebSocket newHeads. Shared RPCs
        // sometimes leave a subscription open while silently missing updates.
        let initial_head = provider.get_block_number().await.unwrap_or(0);
        let last_head = Arc::new(AtomicU64::new(initial_head));
        let head_publish_lock = Arc::new(AsyncMutex::new(()));

        // 1. Spawn Block Stream
        let provider_block = provider.clone();
        let sender_block = self.sender.clone();
        let last_head_ws = last_head.clone();
        let head_publish_lock_ws = head_publish_lock.clone();
        let ws_url_block = ws_url_owned.clone();
        tokio::spawn(async move {
            let mut next_provider = Some(provider_block);
            loop {
                let active_provider = match next_provider.take() {
                    Some(provider) => provider,
                    None => match alloy::rpc::client::RpcClient::builder()
                        .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::WebSocket))
                        .ws(WsConnect::new(&ws_url_block))
                        .await
                    {
                        Ok(client) => ProviderBuilder::new()
                            .disable_recommended_fillers()
                            .connect_client(client),
                        Err(error) => {
                            warn!("[BLOCK-STREAM] reconnect failed: {}", error);
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                            continue;
                        }
                    },
                };
                match Self::stream_blocks(
                    active_provider,
                    sender_block.clone(),
                    last_head_ws.clone(),
                    head_publish_lock_ws.clone(),
                )
                .await
                {
                    Ok(()) => warn!("[BLOCK-STREAM] subscription ended; reconnecting"),
                    Err(error) => error!("[BLOCK-STREAM] failed: {}; reconnecting", error),
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        });

        let http_client = alloy::rpc::client::RpcClient::builder()
            .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::Http))
            .http(self.http_url.parse()?);
        let http_provider: RootProvider = ProviderBuilder::new()
            .disable_recommended_fillers()
            .connect_client(http_client);
        let http_provider_logs = http_provider.clone();
        let sender_head = self.sender.clone();
        let head_publish_lock_watchdog = head_publish_lock.clone();
        tokio::spawn(async move {
            Self::poll_head_watchdog(
                http_provider,
                sender_head,
                last_head,
                head_publish_lock_watchdog,
            )
            .await;
        });
        info!("[BLOCK-WATCHDOG] HTTP head backup active cadence=10s initial_head={}", initial_head);

        // 2. Spawn Log Stream (Pool Updates)
        let provider_logs = provider.clone();
        let sender_logs = self.sender.clone();
        let ws_url_logs = ws_url_owned.clone();
        let log_recovery_cursor = Arc::new(AtomicU64::new(initial_head));
        let log_stream_initialized = Arc::new(AtomicBool::new(false));
        let log_recovery_cursor_task = log_recovery_cursor.clone();
        let log_stream_initialized_task = log_stream_initialized.clone();
        tokio::spawn(async move {
            let mut next_provider = Some(provider_logs);
            loop {
                let active_provider = match next_provider.take() {
                    Some(provider) => provider,
                    None => match alloy::rpc::client::RpcClient::builder()
                        .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::WebSocket))
                        .ws(WsConnect::new(&ws_url_logs))
                        .await
                    {
                        Ok(client) => ProviderBuilder::new()
                            .disable_recommended_fillers()
                            .connect_client(client),
                        Err(error) => {
                            warn!("[POOL-LOG-STREAM] reconnect failed: {}", error);
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                            continue;
                        }
                    },
                };
                match Self::stream_logs(
                    active_provider,
                    http_provider_logs.clone(),
                    sender_logs.clone(),
                    log_recovery_cursor_task.clone(),
                    log_stream_initialized_task.clone(),
                )
                .await
                {
                    Ok(()) => warn!("[POOL-LOG-STREAM] subscription ended; reconnecting"),
                    Err(error) => error!("[POOL-LOG-STREAM] failed: {}; reconnecting", error),
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        });

        if primary_mempool_stream_enabled() {
            // 3. Spawn Mempool Stream — try full-tx subscription first, fall back to hash-fetch
            let provider_mempool = provider.clone();
            let sender_mempool = self.sender.clone();
            let ws_url_mempool = ws_url_owned;
            tokio::spawn(async move {
                let mut next_provider = Some(provider_mempool);
                let mut full_tx_supported = true;
                loop {
                    let active_provider = match next_provider.take() {
                        Some(provider) => provider,
                        None => match alloy::rpc::client::RpcClient::builder()
                            .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::WebSocket))
                            .ws(WsConnect::new(&ws_url_mempool))
                            .await
                        {
                            Ok(client) => ProviderBuilder::new()
                                .disable_recommended_fillers()
                                .connect_client(client),
                            Err(error) => {
                                warn!("[MEMPOOL-STREAM] reconnect failed: {}", error);
                                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                                continue;
                            }
                        },
                    };

                    if full_tx_supported {
                        match Self::stream_pending_txs_full(active_provider.clone(), sender_mempool.clone()).await {
                            Ok(()) => warn!("[MEMPOOL-STREAM] full-tx subscription ended; reconnecting"),
                            Err(error) => {
                                warn!("Full pending tx subscription unavailable ({}); switching to hash-fetch", error);
                                full_tx_supported = false;
                            }
                        }
                    } else {
                        match Self::stream_pending_txs(active_provider, sender_mempool.clone()).await {
                            Ok(()) => warn!("[MEMPOOL-STREAM] hash-fetch subscription ended; reconnecting"),
                            Err(error) => error!("[MEMPOOL-STREAM] hash-fetch failed: {}; reconnecting", error),
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            });
        } else {
            info!("[MEMPOOL-STREAM] primary pending subscription disabled by strategy profile or ENABLE_PRIMARY_MEMPOOL_STREAM=false");
        }

        info!("Collector WS streams started");
        Ok(true)
    }

    async fn start_http_polling(&self) -> Result<()> {
        info!("Starting Collector via HTTP polling: {}", self.http_url);

        let http_client = alloy::rpc::client::RpcClient::builder()
            .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::Http))
            .http(self.http_url.parse()?);
        let provider: RootProvider = ProviderBuilder::new()
            .disable_recommended_fillers()
            .connect_client(http_client);

        // Blocks
        let provider_block = provider.clone();
        let sender_block = self.sender.clone();
        tokio::spawn(async move {
            if let Err(e) = Self::poll_blocks_http(provider_block, sender_block).await {
                error!("HTTP block polling failed: {}", e);
            }
        });

        // Logs
        let provider_logs = provider.clone();
        let sender_logs = self.sender.clone();
        tokio::spawn(async move {
            if let Err(e) = Self::poll_logs_http(provider_logs, sender_logs).await {
                error!("HTTP log polling failed: {}", e);
            }
        });

        // Pending txs (best-effort; node-dependent)
        if primary_mempool_stream_enabled() {
            let provider_pending = provider.clone();
            let sender_pending = self.sender.clone();
            tokio::spawn(async move {
                if let Err(e) = Self::poll_pending_txs_http(provider_pending, sender_pending).await {
                    error!("HTTP pending-tx polling failed: {}", e);
                }
            });
            warn!("HTTP polling mode: pending-tx sampling enabled (best-effort)");
        } else {
            info!("[MEMPOOL-STREAM] primary pending polling disabled by strategy profile or ENABLE_PRIMARY_MEMPOOL_STREAM=false");
        }
        Ok(())
    }

    /// Stream 1: New Blocks (NewHeads)
    async fn stream_blocks(
        provider: RootProvider,
        sender: crate::collector::EventSender,
        last_head: Arc<AtomicU64>,
        head_publish_lock: Arc<AsyncMutex<()>>,
    ) -> Result<()> {
        let sub = provider.subscribe_blocks().await?;
        let mut stream = sub.into_stream();

        // Publish the current header immediately after subscribing. On a WS
        // reconnect this surfaces a same-height replacement even when no newer
        // height has arrived yet; main deduplicates it by hash.
        if let Some(block) = provider
            .get_block_by_number(
                BlockNumberOrTag::Latest)
            .await?
        {
            let header = block.header;
            let observed_at = Instant::now();
            let number = header.number;
            let _publish_guard = head_publish_lock.lock().await;
            if number >= last_head.load(Ordering::Relaxed) {
                sender
                    .send_priority_async_with_observation(
                        CollectorEvent::NewBlock(header),
                        observed_at,
                    )
                    .await
                    .map_err(|_| anyhow::anyhow!("collector event receiver closed"))?;
                last_head.fetch_max(number, Ordering::Relaxed);
            }
        }

        info!("Block stream active");

        while let Some(header) = stream.next().await {
            let observed_at = Instant::now();
            let block_number = header.number;
            let _publish_guard = head_publish_lock.lock().await;
            // NewHeads can report a replacement at the same height after a
            // shallow reorg. Main deduplicates by hash; height-only filtering
            // here hid that signal from state repair.
            if block_number < last_head.load(Ordering::Relaxed) {
                continue;
            }
            sender
                .send_priority_async_with_observation(
                    CollectorEvent::NewBlock(header),
                    observed_at,
                )
                .await
                .map_err(|_| anyhow::anyhow!("collector event receiver closed"))?;
            last_head.fetch_max(block_number, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Low-rate head recovery for a live WebSocket connection that has stopped
    /// delivering newHeads. Poll one cheap head number every ten seconds, then
    /// fetch only a small missed range (or the latest head after a longer gap).
    async fn poll_head_watchdog(
        provider: RootProvider,
        sender: crate::collector::EventSender,
        last_head: Arc<AtomicU64>,
        head_publish_lock: Arc<AsyncMutex<()>>,
    ) {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
        loop {
            interval.tick().await;
            let current_head = match provider.get_block_number().await {
                Ok(head) => head,
                Err(error) => {
                    debug!("[BLOCK-WATCHDOG] head query failed: {}", error);
                    continue;
                }
            };
            let last = last_head.load(Ordering::Relaxed);
            if current_head <= last {
                continue;
            }

            let gap = current_head.saturating_sub(last);
            let first_to_fetch = if gap <= 5 { last.saturating_add(1) } else { current_head };
            let mut recovered = 0u64;
            for number in first_to_fetch..=current_head {
                let block = match provider
                    .get_block_by_number(
                        BlockNumberOrTag::Number(number))
                    .await
                {
                    Ok(Some(block)) => block,
                    Ok(None) => break,
                    Err(error) => {
                        debug!("[BLOCK-WATCHDOG] block {} fetch failed: {}", number, error);
                        break;
                    }
                };
                let block_number = block.header.number;
                let observed_at = Instant::now();
                let _publish_guard = head_publish_lock.lock().await;
                if block_number <= last_head.load(Ordering::Relaxed) {
                    continue;
                }
                if sender
                    .send_priority_async_with_observation(
                        CollectorEvent::NewBlock(block.header),
                        observed_at,
                    )
                    .await
                    .is_err()
                {
                    warn!("[BLOCK-WATCHDOG] could not enqueue recovered block {}", block_number);
                    break;
                }
                last_head.fetch_max(block_number, Ordering::Relaxed);
                recovered = recovered.saturating_add(1);
            }

            if recovered > 0 {
                info!(
                    "[BLOCK-WATCHDOG] recovered {} new head(s) through block {} after WS gap={}",
                    recovered, current_head, gap
                );
            }
        }
    }

    /// Stream 2: Logs (Sync & Swap)
    /// Uses Bloom Filters for efficiency
    async fn stream_logs(
        provider: RootProvider,
        http_provider: RootProvider,
        sender: crate::collector::EventSender,
        recovery_cursor: Arc<AtomicU64>,
        stream_initialized: Arc<AtomicBool>,
    ) -> Result<()> {
        // Subscribe to state-changing swaps for all pool types the strategy graph
        // can quote. Balancer emits through its Vault and Curve through each pool.
        let filter = Filter::new().event_signature(vec![
            Sync::SIGNATURE_HASH,
            Swap::SIGNATURE_HASH,
            V3Mint::SIGNATURE_HASH,
            V3Burn::SIGNATURE_HASH,
            Initialize::SIGNATURE_HASH,
            UniswapV4Swap::SIGNATURE_HASH,
            UniswapV4ModifyLiquidity::SIGNATURE_HASH,
            BalancerSwap::SIGNATURE_HASH,
            CurveSwap::SIGNATURE_HASH,
        ]);

        let sub = provider.subscribe_logs(&filter).await?;
        let mut stream = sub.into_stream();

        let head = http_provider.get_block_number().await?;
        let cursor = recovery_cursor.load(Ordering::Acquire);
        let initialized = stream_initialized.load(Ordering::Acquire);
        let overlap = if initialized { 2 } else { 0 };
        let from_block = if initialized {
            cursor.saturating_sub(overlap).saturating_add(1).max(1)
        } else {
            cursor.saturating_add(1)
        };
        if from_block <= head {
            let (covered, recovered_logs) = Self::backfill_pool_logs(
                &http_provider,
                &filter,
                &sender,
                from_block,
                head,
            )
            .await?;
            recovery_cursor.fetch_max(covered, Ordering::AcqRel);
            stream_initialized.store(true, Ordering::Release);
            info!(
                "[POOL-LOG-RECOVERY] caught up from={} through={} logs={} overlap_blocks={}",
                from_block, covered, recovered_logs, overlap
            );
        } else {
            stream_initialized.store(true, Ordering::Release);
        }

        let reconcile_secs = std::env::var("POOL_LOG_RECONCILE_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(30)
            .clamp(10, 300);
        let mut reconcile = tokio::time::interval(std::time::Duration::from_secs(reconcile_secs));
        reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // interval() yields immediately the first time; consume that tick so
        // reconciliation starts after the configured cadence.
        reconcile.tick().await;

        info!("Log stream active (Sync/Swap + bounded HTTP gap recovery)");

        loop {
            tokio::select! {
                maybe_log = stream.next() => {
                    let Some(log) = maybe_log else { break; };
                    let observed_at = Instant::now();
                    if let Some(event) = Self::decode_log(&log) {
                        sender
                            .send_priority_async_with_observation(
                                CollectorEvent::PoolUpdate(event),
                                observed_at,
                            )
                            .await
                            .map_err(|_| anyhow::anyhow!("collector event receiver closed"))?;
                    }
                }
                _ = reconcile.tick() => {
                    let head = http_provider.get_block_number().await?;
                    // Leave the newest head out: its log set may still be arriving.
                    let through = head.saturating_sub(1);
                    if through == 0 {
                        continue;
                    }
                    let cursor = recovery_cursor.load(Ordering::Acquire);
                    let from = if through > cursor {
                        cursor.saturating_sub(1).saturating_add(1).max(1)
                    } else {
                        // Recheck the last two completed blocks periodically so a
                        // shallow reorg or silently missed WS notification is repaired.
                        through.saturating_sub(1).max(1)
                    };
                    if from <= through {
                        match Self::backfill_pool_logs(
                            &http_provider,
                            &filter,
                            &sender,
                            from,
                            through,
                        ).await {
                            Ok((covered, recovered_logs)) => {
                                recovery_cursor.fetch_max(covered, Ordering::AcqRel);
                                if recovered_logs > 0 {
                                    info!(
                                        "[POOL-LOG-RECONCILE] from={} through={} logs={}",
                                        from, covered, recovered_logs
                                    );
                                }
                            }
                            Err(error) => warn!(
                                "[POOL-LOG-RECONCILE] failed from={} through={}: {}; next cadence will retry",
                                from, through, error
                            ),
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Fetch bounded canonical log ranges after startup/WS interruption. Logs
    /// are ordered before they enter the same lossless queue used by WS events.
    async fn backfill_pool_logs(
        provider: &RootProvider,
        base_filter: &Filter,
        sender: &crate::collector::EventSender,
        from_block: u64,
        through_block: u64,
    ) -> Result<(u64, usize)> {
        if from_block > through_block {
            return Ok((through_block, 0));
        }
        let chunk_blocks = std::env::var("POOL_LOG_BACKFILL_CHUNK_BLOCKS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(16)
            .clamp(1, 128);
        let mut from = from_block;
        let mut emitted = 0usize;
        while from <= through_block {
            let to = from
                .saturating_add(chunk_blocks.saturating_sub(1))
                .min(through_block);
            let query = base_filter.clone().from_block(from).to_block(to);
            let mut logs = provider.get_logs(&query).await?;
            let observed_at = Instant::now();
            logs.sort_by_key(|log| {
                (
                    log.block_number.unwrap_or(u64::MAX),
                    log.transaction_index.unwrap_or(u64::MAX),
                    log.log_index.unwrap_or(u64::MAX),
                )
            });
            for log in logs {
                if let Some(update) = Self::decode_log(&log) {
                    sender
                        .send_priority_async_with_observation(
                            CollectorEvent::PoolUpdate(update),
                            observed_at,
                        )
                        .await
                        .map_err(|_| anyhow::anyhow!("collector event receiver closed"))?;
                    emitted = emitted.saturating_add(1);
                }
            }
            from = to.saturating_add(1);
        }
        Ok((through_block, emitted))
    }

    /// Stream 3: Pending Transactions
    async fn stream_pending_txs(
        provider: RootProvider,
        sender: crate::collector::EventSender,
    ) -> Result<()> {
        let sub = provider.subscribe_pending_transactions().await?;
        let mut stream = sub.into_stream();

        info!("Mempool stream active");
        let max_fetches = std::env::var("MEMPOOL_FETCH_CONCURRENCY")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(64)
            .clamp(8, 512);
        let semaphore = Arc::new(Semaphore::new(max_fetches));
        info!("Hash-only mempool fallback fetch concurrency capped at {}", max_fetches);
        let mut tx_count = 0;
        let mut last_log = std::time::Instant::now();

        while let Some(tx_hash) = stream.next().await {
            let observed_at = Instant::now();
            tx_count += 1;
            if last_log.elapsed().as_secs() >= 10 {
                info!("Mempool: {} txs/sec", tx_count / 10);

                tx_count = 0;
                last_log = std::time::Instant::now();
            }

            // Never queue one async task per announced hash. Acquire capacity
            // before spawning so RPC congestion cannot turn into an unbounded
            // backlog of tasks waiting for a semaphore permit.
            let permit = match semaphore.clone().try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    let dropped = DROPPED_HASH_FETCHES_AT_CAPACITY
                        .fetch_add(1, Ordering::Relaxed)
                        .saturating_add(1);
                    if dropped % 1000 == 0 {
                        warn!("[MEMPOOL] skipped {} hash fetches at concurrency cap", dropped);
                    }
                    continue;
                }
            };

            // STEP 1: Fetch transaction metadata first (lightweight RPC call)
            let provider_inner = provider.clone();
            let sender_inner = sender.clone();

            tokio::spawn(async move {
                let _permit = permit;

                match provider_inner.get_transaction_by_hash(tx_hash).await {
                    Ok(Some(tx)) => {
                        let (to, value, gas, gas_price, max_fee, max_priority, input, nonce) =
                            match &*tx.inner {
                                alloy::consensus::TxEnvelope::Legacy(t) => {
                                    let to_opt = match t.tx().to {
                                        alloy::primitives::TxKind::Call(addr) => Some(addr),
                                        alloy::primitives::TxKind::Create => None,
                                    };
                                    (
                                        to_opt,
                                        t.tx().value,
                                        t.tx().gas_limit,
                                        Some(U256::from(t.tx().gas_price)),
                                        None,
                                        None,
                                        t.tx().input.clone(),
                                        t.tx().nonce,
                                    )
                                }
                                alloy::consensus::TxEnvelope::Eip2930(t) => {
                                    let to_opt = match t.tx().to {
                                        alloy::primitives::TxKind::Call(addr) => Some(addr),
                                        alloy::primitives::TxKind::Create => None,
                                    };
                                    (
                                        to_opt,
                                        t.tx().value,
                                        t.tx().gas_limit,
                                        Some(U256::from(t.tx().gas_price)),
                                        None,
                                        None,
                                        t.tx().input.clone(),
                                        t.tx().nonce,
                                    )
                                }
                                alloy::consensus::TxEnvelope::Eip1559(t) => {
                                    let to_opt = match t.tx().to {
                                        alloy::primitives::TxKind::Call(addr) => Some(addr),
                                        alloy::primitives::TxKind::Create => None,
                                    };
                                    (
                                        to_opt,
                                        t.tx().value,
                                        t.tx().gas_limit,
                                        None,
                                        Some(U256::from(t.tx().max_fee_per_gas)),
                                        Some(U256::from(t.tx().max_priority_fee_per_gas)),
                                        t.tx().input.clone(),
                                        t.tx().nonce,
                                    )
                                }
                                alloy::consensus::TxEnvelope::Eip4844(t) => (
                                    Some(t.tx().tx().to),
                                    t.tx().tx().value,
                                    t.tx().tx().gas_limit,
                                    None,
                                    Some(U256::from(t.tx().tx().max_fee_per_gas)),
                                    Some(U256::from(t.tx().tx().max_priority_fee_per_gas)),
                                    t.tx().tx().input.clone(),
                                    t.tx().tx().nonce,
                                ),
                                _ => return,
                            };

                        if let Some(to_addr) = to {
                            // V2: Process ALL txs that have valid decoded intent
                            // The whitelist was too restrictive - we miss many opportunities
                            // by only accepting specific routers
                        } else {
                            return;
                        }

                        let decoded_intent = DeepDecoder::decode_with_context(&input, to, value);

                        // V2: Log ALL pending txs received
                        let has_intent = decoded_intent.is_some();
                        if has_intent {
                            info!("PendingTx decoded: {:?} has_intent={}", tx_hash, has_intent);
                        }

                        let pending_tx = PendingTransaction {
                            detected_at: observed_at,
                            hash: tx_hash,
                            from: tx.inner.signer(),
                            to,
                            value,
                            gas: gas as u128,
                            gas_price,
                            max_fee_per_gas: max_fee,
                            max_priority_fee_per_gas: max_priority,
                            input,
                            nonce,
                            decoded_intent,
                            raw_tx: Some(alloy::primitives::Bytes::from(tx.inner.encoded_2718())),
                        };

                        let _ = sender_inner.send_with_observation(
                            CollectorEvent::PendingTx(pending_tx),
                            observed_at,
                        );
                    }
                    Ok(None) => {}
                    Err(e) => {
                        debug!("Failed to fetch tx {}: {}", tx_hash, e);
                    }
                }
            });
        }
        Ok(())
    }

    /// Stream full pending transactions directly — eliminates get_transaction_by_hash roundtrip.
    async fn stream_pending_txs_full(
        provider: RootProvider,
        sender: crate::collector::EventSender,
    ) -> Result<()> {
        let sub = provider.subscribe_full_pending_transactions().await?;
        let mut stream = sub.into_stream();

        info!("Full pending tx stream active (no hash-fetch roundtrip)");
        let mut rx_count: u64 = 0;
        let mut routed_count: u64 = 0;
        let mut last_log = std::time::Instant::now();

        while let Some(tx) = stream.next().await {
            let observed_at = Instant::now();
            rx_count = rx_count.saturating_add(1);
            if Self::process_full_tx(&tx, &sender, observed_at) {
                routed_count = routed_count.saturating_add(1);
            }
            if last_log.elapsed().as_secs() >= 10 {
                info!("Full pending stream alive: recv={} routed={}", rx_count, routed_count);
                rx_count = 0;
                routed_count = 0;
                last_log = std::time::Instant::now();
            }
        }
        Ok(())
    }

    fn process_full_tx(
        tx: &alloy::rpc::types::Transaction,
        sender: &crate::collector::EventSender,
        observed_at: Instant,
    ) -> bool {
        let tx_hash = *tx.inner.tx_hash();
        let (to, value, gas, gas_price, max_fee, max_priority, input, nonce) = match &*tx.inner {
            alloy::consensus::TxEnvelope::Legacy(t) => {
                let to_opt = match t.tx().to {
                    alloy::primitives::TxKind::Call(addr) => Some(addr),
                    alloy::primitives::TxKind::Create => None,
                };
                (
                    to_opt,
                    t.tx().value,
                    t.tx().gas_limit,
                    Some(U256::from(t.tx().gas_price)),
                    None,
                    None,
                    t.tx().input.clone(),
                    t.tx().nonce,
                )
            }
            alloy::consensus::TxEnvelope::Eip2930(t) => {
                let to_opt = match t.tx().to {
                    alloy::primitives::TxKind::Call(addr) => Some(addr),
                    alloy::primitives::TxKind::Create => None,
                };
                (
                    to_opt,
                    t.tx().value,
                    t.tx().gas_limit,
                    Some(U256::from(t.tx().gas_price)),
                    None,
                    None,
                    t.tx().input.clone(),
                    t.tx().nonce,
                )
            }
            alloy::consensus::TxEnvelope::Eip1559(t) => {
                let to_opt = match t.tx().to {
                    alloy::primitives::TxKind::Call(addr) => Some(addr),
                    alloy::primitives::TxKind::Create => None,
                };
                (
                    to_opt,
                    t.tx().value,
                    t.tx().gas_limit,
                    None,
                    Some(U256::from(t.tx().max_fee_per_gas)),
                    Some(U256::from(t.tx().max_priority_fee_per_gas)),
                    t.tx().input.clone(),
                    t.tx().nonce,
                )
            }
            alloy::consensus::TxEnvelope::Eip4844(t) => (
                Some(t.tx().tx().to),
                t.tx().tx().value,
                t.tx().tx().gas_limit,
                None,
                Some(U256::from(t.tx().tx().max_fee_per_gas)),
                Some(U256::from(t.tx().tx().max_priority_fee_per_gas)),
                t.tx().tx().input.clone(),
                t.tx().tx().nonce,
            ),
            _ => return false,
        };

        let decoded_intent = DeepDecoder::decode_with_context(&input, to, value);
        
        // V37 AUDIT: Log unknown selectors to identify decoding bottlenecks
        if decoded_intent.is_none() && input.len() >= 4 {
            if let Some(to_addr) = to {
                record_unknown_selector(to_addr, &input);
            }
        }

        let raw_tx = alloy::primitives::Bytes::from(tx.inner.encoded_2718());
        let pending_tx = crate::types::PendingTransaction {
            detected_at: observed_at,
            hash: tx_hash,
            from: tx.inner.signer(),
            to,
            value,
            gas: gas as u128,
            gas_price,
            max_fee_per_gas: max_fee,
            max_priority_fee_per_gas: max_priority,
            input: input.clone(),
            nonce,
            decoded_intent,
            raw_tx: Some(raw_tx),
        };

        sender
            .send_with_observation(CollectorEvent::PendingTx(pending_tx), observed_at)
            .is_ok()
    }

    async fn poll_blocks_http(
        provider: RootProvider,
        sender: crate::collector::EventSender,
    ) -> Result<()> {
        let mut last_block = Self::initial_http_head(&provider, "block").await;
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(2));

        info!("HTTP block polling active (every 2s), starting from {}", last_block);

        loop {
            interval.tick().await;

            let current_block = match provider.get_block_number().await {
                Ok(b) => b,
                Err(e) => {
                    debug!("get_block_number failed: {}", e);
                    continue;
                }
            };

            if current_block <= last_block {
                continue;
            }

            for n in (last_block + 1)..=current_block {
                let block = provider
                    .get_block_by_number(BlockNumberOrTag::Number(n))
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Block {} not found", n))?;
                let observed_at = Instant::now();

                if sender
                    .send_with_observation(CollectorEvent::NewBlock(block.header), observed_at)
                    .is_err()
                {
                    return Ok(());
                }
            }

            last_block = current_block;
        }
    }

    async fn poll_logs_http(
        provider: RootProvider,
        sender: crate::collector::EventSender,
    ) -> Result<()> {
        let mut last_block = Self::initial_http_head(&provider, "log").await;
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(4));

        info!("HTTP log polling active (every 4s), starting from {}", last_block);

        loop {
            interval.tick().await;

            let current_block = match provider.get_block_number().await {
                Ok(b) => b,
                Err(e) => {
                    debug!("get_block_number failed: {}", e);
                    continue;
                }
            };

            if current_block <= last_block {
                continue;
            }

            // Keep ranges small to avoid heavy RPC responses.
            let to_block = std::cmp::min(current_block, last_block + 50);

            let filter = Filter::new()
                .from_block(last_block + 1)
                .to_block(to_block)
                .event_signature(vec![
                    Sync::SIGNATURE_HASH,
                    Swap::SIGNATURE_HASH,
                    V3Mint::SIGNATURE_HASH,
                    V3Burn::SIGNATURE_HASH,
                    Initialize::SIGNATURE_HASH,
                    UniswapV4Swap::SIGNATURE_HASH,
                    UniswapV4ModifyLiquidity::SIGNATURE_HASH,
                    BalancerSwap::SIGNATURE_HASH,
                    CurveSwap::SIGNATURE_HASH,
                ]);

            let logs = match provider.get_logs(&filter).await {
                Ok(l) => l,
                Err(e) => {
                    debug!("get_logs failed: {}", e);
                    continue;
                }
            };
            let observed_at = Instant::now();

            for log in logs {
                if let Some(event) = Self::decode_log(&log) {
                    if sender
                        .send_with_observation(CollectorEvent::PoolUpdate(event), observed_at)
                        .is_err()
                    {
                        return Ok(());
                    }
                }
            }

            last_block = to_block;
        }
    }

    /// Never turn an unavailable public RPC into a genesis backfill. HTTP fallback
    /// workers wait for a real head before polling any historical range.
    async fn initial_http_head(
        provider: &RootProvider,
        stream: &'static str,
    ) -> u64 {
        loop {
            match provider.get_block_number().await {
                Ok(block) => return block,
                Err(error) => {
                    warn!("[HTTP-COLLECTOR] waiting for initial {} head: {}", stream, error);
                    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                }
            }
        }
    }

    async fn poll_pending_txs_http(
        provider: RootProvider,
        sender: crate::collector::EventSender,
    ) -> Result<()> {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_millis(900));
        let semaphore = Arc::new(Semaphore::new(25));

        // Dedupe recently-seen hashes to avoid refetching the same txs.
        let mut seen: HashSet<TxHash> = HashSet::new();
        let mut order: VecDeque<TxHash> = VecDeque::new();
        let max_seen: usize = 50_000;

        let mut new_hashes: u64 = 0;
        let mut last_log = Instant::now();

        info!("HTTP pending-tx sampling active (pending block hashes; best-effort)");

        loop {
            interval.tick().await;

            let pending = match provider
                .get_block_by_number(BlockNumberOrTag::Pending)
                .await
            {
                Ok(Some(b)) => b,
                Ok(None) => continue,
                Err(e) => {
                    // Many nodes do not support pending-block queries over HTTP.
                    debug!("Pending block fetch failed (node may not support it): {}", e);
                    continue;
                }
            };
            let observed_at = Instant::now();

            let tx_hashes: Vec<TxHash> = match pending.transactions {
                alloy::rpc::types::BlockTransactions::Hashes(h) => h,
                _ => Vec::new(),
            };

            for tx_hash in tx_hashes {
                if !seen.insert(tx_hash) {
                    continue;
                }
                order.push_back(tx_hash);
                new_hashes += 1;

                if order.len() > max_seen {
                    if let Some(old) = order.pop_front() {
                        seen.remove(&old);
                    }
                }

                let provider_inner = provider.clone();
                let sender_inner = sender.clone();
                let sem = semaphore.clone();
                let tx_observed_at = observed_at;

                tokio::spawn(async move {
                    let _permit = match sem.acquire().await {
                        Ok(p) => p,
                        Err(e) => {
                            debug!("Semaphore acquire failed: {}", e);
                            return;
                        }
                    };

                    let tx = match provider_inner.get_transaction_by_hash(tx_hash).await {
                        Ok(Some(tx)) => tx,
                        Ok(None) => return,
                        Err(e) => {
                            debug!("Failed to fetch tx {}: {}", tx_hash, e);
                            return;
                        }
                    };

                    let (to, value, gas, gas_price, max_fee, max_priority, input, nonce) = match &*tx.inner {
                        alloy::consensus::TxEnvelope::Legacy(t) => {
                            let to_opt = match t.tx().to {
                                alloy::primitives::TxKind::Call(addr) => Some(addr),
                                alloy::primitives::TxKind::Create => None,
                            };
                            (
                                to_opt,
                                t.tx().value,
                                t.tx().gas_limit,
                                Some(U256::from(t.tx().gas_price)),
                                None,
                                None,
                                t.tx().input.clone(),
                                t.tx().nonce,
                            )
                        }
                        alloy::consensus::TxEnvelope::Eip2930(t) => {
                            let to_opt = match t.tx().to {
                                alloy::primitives::TxKind::Call(addr) => Some(addr),
                                alloy::primitives::TxKind::Create => None,
                            };
                            (
                                to_opt,
                                t.tx().value,
                                t.tx().gas_limit,
                                Some(U256::from(t.tx().gas_price)),
                                None,
                                None,
                                t.tx().input.clone(),
                                t.tx().nonce,
                            )
                        }
                        alloy::consensus::TxEnvelope::Eip1559(t) => {
                            let to_opt = match t.tx().to {
                                alloy::primitives::TxKind::Call(addr) => Some(addr),
                                alloy::primitives::TxKind::Create => None,
                            };
                            (
                                to_opt,
                                t.tx().value,
                                t.tx().gas_limit,
                                None,
                                Some(U256::from(t.tx().max_fee_per_gas)),
                                Some(U256::from(t.tx().max_priority_fee_per_gas)),
                                t.tx().input.clone(),
                                t.tx().nonce,
                            )
                        }
                        alloy::consensus::TxEnvelope::Eip4844(t) => (
                            Some(t.tx().tx().to),
                            t.tx().tx().value,
                            t.tx().tx().gas_limit,
                            None,
                            Some(U256::from(t.tx().tx().max_fee_per_gas)),
                            Some(U256::from(t.tx().tx().max_priority_fee_per_gas)),
                            t.tx().tx().input.clone(),
                            t.tx().tx().nonce,
                        ),
                        _ => return,
                    };

                    if let Some(to_addr) = to {
                        if !ROUTER_WHITELIST.contains(&to_addr) {
                            return;
                        }
                    } else {
                        return;
                    }

                    let decoded_intent = DeepDecoder::decode_with_context(&input, to, value);

                    let pending_tx = PendingTransaction {
                        detected_at: tx_observed_at,
                        hash: tx_hash,
                        from: tx.inner.signer(),
                        to,
                        value,
                        gas: gas as u128,
                        gas_price,
                        max_fee_per_gas: max_fee,
                        max_priority_fee_per_gas: max_priority,
                        input,
                        nonce,
                        decoded_intent,
                        raw_tx: Some(alloy::primitives::Bytes::from(tx.inner.encoded_2718())),
                    };

                    let _ = sender_inner.send_with_observation(
                        CollectorEvent::PendingTx(pending_tx),
                        tx_observed_at,
                    );
                });
            }

            if last_log.elapsed().as_secs() >= 10 {
                info!("HTTP pending sampling: {} new tx hashes / 10s", new_hashes);
                new_hashes = 0;
                last_log = Instant::now();
            }
        }
    }

    /// Efficiently decode logs into PoolEvents
    fn decode_log(log: &Log) -> Option<PoolUpdate> {
        let topic0 = log.topics().first()?;
        let address = log.address();

        // Convert alloy::rpc::types::Log to alloy_primitives::Log
        let prim_log = alloy::primitives::Log {
            address: log.address(),
            data: alloy::primitives::LogData::new_unchecked(
                log.topics().to_vec(),
                log.data().data.clone(),
            ),
        };

        if *topic0 == Sync::SIGNATURE_HASH {
            if let Ok(decoded) = Sync::decode_log(&prim_log) {
                return Some(PoolUpdate {
                    address,
                    pool_id: None,
                    block_number: log.block_number.unwrap_or(0),
                    block_hash: log.block_hash,
                    transaction_index: log.transaction_index,
                    log_index: log.log_index,
                    removed: log.removed,

                    event: PoolEvent::UniswapV2Sync {
                        reserve0: U256::from(decoded.reserve0),
                        reserve1: U256::from(decoded.reserve1),
                    },
                });
            }
        } else if *topic0 == Swap::SIGNATURE_HASH {
            if let Ok(decoded) = Swap::decode_log(&prim_log) {
                return Some(PoolUpdate {
                    address,
                    pool_id: None,
                    block_number: log.block_number.unwrap_or(0),
                    block_hash: log.block_hash,
                    transaction_index: log.transaction_index,
                    log_index: log.log_index,
                    removed: log.removed,

                    event: PoolEvent::UniswapV3Swap {
                        sqrt_price_x96: U256::from(decoded.sqrtPriceX96),
                        liquidity: decoded.liquidity,
                        tick: decoded.tick.as_i32(),
                    },
                });
            }
        } else if *topic0 == V3Mint::SIGNATURE_HASH {
            if let Ok(decoded) = V3Mint::decode_log(&prim_log) {
                let liquidity_delta = i128::try_from(decoded.amount).ok()?;
                return Some(PoolUpdate {
                    address,
                    pool_id: None,
                    block_number: log.block_number.unwrap_or(0),
                    block_hash: log.block_hash,
                    transaction_index: log.transaction_index,
                    log_index: log.log_index,
                    removed: log.removed,
                    event: PoolEvent::UniswapV3LiquidityChange {
                        tick_lower: decoded.tickLower.as_i32(),
                        tick_upper: decoded.tickUpper.as_i32(),
                        liquidity_delta,
                    },
                });
            }
        } else if *topic0 == V3Burn::SIGNATURE_HASH {
            if let Ok(decoded) = V3Burn::decode_log(&prim_log) {
                let liquidity_delta = i128::try_from(decoded.amount).ok()?.checked_neg()?;
                return Some(PoolUpdate {
                    address,
                    pool_id: None,
                    block_number: log.block_number.unwrap_or(0),
                    block_hash: log.block_hash,
                    transaction_index: log.transaction_index,
                    log_index: log.log_index,
                    removed: log.removed,
                    event: PoolEvent::UniswapV3LiquidityChange {
                        tick_lower: decoded.tickLower.as_i32(),
                        tick_upper: decoded.tickUpper.as_i32(),
                        liquidity_delta,
                    },
                });
            }
        } else if *topic0 == Initialize::SIGNATURE_HASH {
            if address != crate::state::v4_init_index::V4_POOL_MANAGER {
                return None;
            }
            let metadata = crate::state::v4_init_index::V4InitializeMetadata::decode(log).ok()?;
            return Some(PoolUpdate {
                address,
                pool_id: Some(metadata.pool_id),
                block_number: metadata.block_number,
                block_hash: Some(metadata.block_hash),
                transaction_index: Some(metadata.transaction_index),
                log_index: Some(metadata.log_index),
                removed: log.removed,
                event: PoolEvent::UniswapV4Initialize { metadata },
            });
        } else if *topic0 == UniswapV4Swap::SIGNATURE_HASH {
            // Uniswap V4: keyed by pool_id (the singleton PoolManager emits all pools).
            if let Ok(decoded) = UniswapV4Swap::decode_log(&prim_log) {
                return Some(PoolUpdate {
                    address, // PoolManager singleton address
                    pool_id: Some(decoded.id),
                    block_number: log.block_number.unwrap_or(0),
                    block_hash: log.block_hash,
                    transaction_index: log.transaction_index,
                    log_index: log.log_index,
                    removed: log.removed,
                    event: PoolEvent::UniswapV4Swap {
                        sqrt_price_x96: U256::from(decoded.sqrtPriceX96),
                        liquidity: decoded.liquidity,
                        tick: decoded.tick.as_i32(),
                    },
                });
            }
        } else if *topic0 == UniswapV4ModifyLiquidity::SIGNATURE_HASH {
            if let Ok(decoded) = UniswapV4ModifyLiquidity::decode_log(&prim_log) {
                let liquidity_delta = i128::try_from(decoded.liquidityDelta).ok()?;
                return Some(PoolUpdate {
                    address,
                    pool_id: Some(decoded.id),
                    block_number: log.block_number.unwrap_or(0),
                    block_hash: log.block_hash,
                    transaction_index: log.transaction_index,
                    log_index: log.log_index,
                    removed: log.removed,
                    event: PoolEvent::UniswapV4LiquidityChange {
                        tick_lower: decoded.tickLower.as_i32(),
                        tick_upper: decoded.tickUpper.as_i32(),
                        liquidity_delta,
                    },
                });
            }
        } else if *topic0 == BalancerSwap::SIGNATURE_HASH {
            if let Ok(decoded) = BalancerSwap::decode_log(&prim_log) {
                return Some(PoolUpdate {
                    address,
                    pool_id: Some(decoded.poolId),
                    block_number: log.block_number.unwrap_or(0),
                    block_hash: log.block_hash,
                    transaction_index: log.transaction_index,
                    log_index: log.log_index,
                    removed: log.removed,
                    event: PoolEvent::BalancerSwap {
                        token_in: decoded.tokenIn,
                        token_out: decoded.tokenOut,
                        amount_in: decoded.amountIn,
                        amount_out: decoded.amountOut,
                    },
                });
            }
        } else if *topic0 == CurveSwap::SIGNATURE_HASH {
            if let Ok(decoded) = CurveSwap::decode_log(&prim_log) {
                return Some(PoolUpdate {
                    address,
                    pool_id: None,
                    block_number: log.block_number.unwrap_or(0),
                    block_hash: log.block_hash,
                    transaction_index: log.transaction_index,
                    log_index: log.log_index,
                    removed: log.removed,
                    event: PoolEvent::CurveExchange {
                        sold_id: i32::try_from(decoded.sold_id).ok()?,
                        sold_amount: decoded.tokens_sold,
                        bought_id: i32::try_from(decoded.bought_id).ok()?,
                        bought_amount: decoded.tokens_bought,
                    },
                });
            }
        }

        None
    }
}


