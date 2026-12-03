use alloy::providers::{Provider, ProviderBuilder, WsConnect, RootProvider};
use alloy::pubsub::PubSubFrontend;
use alloy::rpc::types::{Filter, Log};
use alloy::sol_types::SolEvent;
use alloy::primitives::U256;
use alloy::eips::eip2718::Encodable2718;
use anyhow::Result;
use futures_util::StreamExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Semaphore;
use tracing::{error, info, debug, warn};
use crate::collector::{CollectorEvent, PoolEvent, PoolUpdate};
use crate::types::PendingTransaction;
use crate::decoder::DeepDecoder;

static DROPPED_HASH_FETCHES_AT_CAPACITY: AtomicU64 = AtomicU64::new(0);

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
    event CurveSwap(
        address indexed buyer,
        int128 sold_id,
        uint256 tokens_sold,
        int128 bought_id,
        uint256 tokens_bought
    );

    #[derive(Debug)]
    event MaverickSwap(
        address indexed sender,
        uint256 amountIn,
        uint256 amountOut,
        bool poolIn,
        int256 binDelta,
        int24 activeTick
    );

    #[derive(Debug)]
    event BalancerSwap(
        bytes32 indexed poolId,
        address indexed tokenIn,
        address indexed tokenOut,
        uint256 amountIn,
        uint256 amountOut
    );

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
    event CowSwapTrade(
        address indexed owner,
        address sellToken,
        address buyToken,
        uint256 sellAmount,
        uint256 buyAmount,
        uint256 feeAmount,
        bytes orderUid
    );
}

/// The Firehose: Ingests data from the node and pushes to the engine
pub struct Collector {
    ws_url: String,
    sender: crate::collector::EventSender,
}

impl Collector {
    pub fn new(ws_url: String, sender: crate::collector::EventSender) -> Self {
        Self { ws_url, sender }
    }

    /// Start all streams (Blocks, Logs, Mempool)
    pub async fn start(&self) -> Result<()> {
        info!("🔥 Starting Collector Firehose connected to {}", self.ws_url);

        // Create a provider
        let ws = WsConnect::new(&self.ws_url);
        let provider = ProviderBuilder::new().disable_recommended_fillers().connect_ws(ws).await?;
        
        // 1. Spawn Block Stream
        let provider_block = provider.clone();
        let sender_block = self.sender.clone();
        tokio::spawn(async move {
            if let Err(e) = Self::stream_blocks(provider_block, sender_block).await {
                error!("Block stream failed: {}", e);
            }
        });

        // 2. Spawn Log Stream (Pool Updates)
        let provider_logs = provider.clone();
        let sender_logs = self.sender.clone();
        tokio::spawn(async move {
            if let Err(e) = Self::stream_logs(provider_logs, sender_logs).await {
                error!("Log stream failed: {}", e);
            }
        });

        // 3. Spawn Mempool Stream (Pending Txs)
        let provider_mempool = provider.clone();
        let sender_mempool = self.sender.clone();
        tokio::spawn(async move {
            match Self::stream_pending_txs_full(provider_mempool.clone(), sender_mempool.clone()).await {
                Ok(()) => {}
                Err(e) => {
                    warn!("Full pending tx sub not supported ({}), using hash-fetch fallback", e);
                    if let Err(e2) = Self::stream_pending_txs(provider_mempool, sender_mempool).await {
                        error!("Mempool stream failed: {}", e2);
                    }
                }
            }
        });

        // 4. Optional extra mempool WS sources
        let sender_extra = self.sender.clone();
        tokio::spawn(async move {
            Self::connect_extra_ws_mempools(sender_extra).await;
        });
        
        Ok(())
    }

    /// Stream 1: New Blocks (NewHeads)
    async fn stream_blocks(provider: RootProvider, sender: crate::collector::EventSender) -> Result<()> {
        let sub = provider.subscribe_blocks().await?;
        let mut stream = sub.into_stream();

        info!("🧱 Block stream active");

        while let Some(header) = stream.next().await {
            debug!("New block: {}", header.number);
            if let Err(e) = sender.send(CollectorEvent::NewBlock(header)) {
                error!("Failed to send block event: {}", e);
                break;
            }
        }
        Ok(())
    }

    /// Stream 2: Logs (Sync & Swap)
    /// Uses Bloom Filters for efficiency
    async fn stream_logs(provider: RootProvider, sender: crate::collector::EventSender) -> Result<()> {
        // Create filter for Sync, Swap, and other DEX events
        let filter = Filter::new()
            .event_signature(vec![
                Sync::SIGNATURE_HASH,
                Swap::SIGNATURE_HASH,
                CurveSwap::SIGNATURE_HASH,
                MaverickSwap::SIGNATURE_HASH,
                BalancerSwap::SIGNATURE_HASH,
                CowSwapTrade::SIGNATURE_HASH,
            ]);

        let sub = provider.subscribe_logs(&filter).await?;
        let mut stream = sub.into_stream();

        info!("🌊 Log stream active (Uni/Balancer/Curve/Maverick)");

        while let Some(log) = stream.next().await {
            if let Some(mut event) = Self::decode_log(&log) {
                event.block_number = log.block_number.unwrap_or_default();
                sender
                    .send_priority_async(CollectorEvent::PoolUpdate(event))
                    .await
                    .map_err(|error| anyhow::anyhow!("failed to send pool update: {}", error))?;
            }
        }
        Ok(())
    }

    /// Stream 3: Pending Transactions
    async fn stream_pending_txs(provider: RootProvider, sender: crate::collector::EventSender) -> Result<()> {
        let sub = provider.subscribe_pending_transactions().await?;
        let mut stream = sub.into_stream();
        let max_fetches = std::env::var("MEMPOOL_FETCH_CONCURRENCY")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(64)
            .clamp(8, 512);
        let fetch_slots = Arc::new(Semaphore::new(max_fetches));
        info!("Hash-only mempool fallback fetch concurrency capped at {}", max_fetches);

        info!("🔮 Mempool stream active");
        let mut tx_count = 0;
        let mut last_log = std::time::Instant::now();

        while let Some(tx_hash) = stream.next().await {
            tx_count += 1;
            if last_log.elapsed().as_secs() >= 10 {
                info!("Pending Tx stream alive: {} txs/sec", tx_count / 10);
                tx_count = 0;
                last_log = std::time::Instant::now();
            }

            // Optimization: Spawn a separate task to fetch the full tx
            // This prevents blocking the stream loop
            let fetch_permit = match fetch_slots.clone().try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    let dropped = DROPPED_HASH_FETCHES_AT_CAPACITY.fetch_add(1, Ordering::Relaxed) + 1;
                    if dropped % 1000 == 0 {
                        warn!("[MEMPOOL] skipped {} hash fetches at concurrency cap", dropped);
                    }
                    continue;
                }
            };
            let provider_inner = provider.clone();
            let sender_inner = sender.clone();
            
            tokio::spawn(async move {
                let _fetch_permit = fetch_permit;
                // Fetch full transaction
                // Note: In a real high-freq setup, we'd use IPC or `subscribe_full_pending_transactions`
                // if supported by the node to avoid this round-trip.
                match provider_inner.get_transaction_by_hash(tx_hash).await {
                    Ok(Some(tx)) => {
                        // Extract fields from the transaction
                        // tx.inner is TxEnvelope which is an enum, we need to extract common fields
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
                            },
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
                            },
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
                            },
                            alloy::consensus::TxEnvelope::Eip4844(t) => (
                                Some(t.tx().tx().to), // Eip4844 has a direct Address field
                                t.tx().tx().value,
                                t.tx().tx().gas_limit,
                                None,
                                Some(U256::from(t.tx().tx().max_fee_per_gas)),
                                Some(U256::from(t.tx().tx().max_priority_fee_per_gas)),
                                t.tx().tx().input.clone(),
                                t.tx().tx().nonce,
                            ),
                            _ => return, // Unsupported envelope type
                        };

                        // Decode the intent using DeepDecoder
                        let decoded_intent = DeepDecoder::decode_with_context(&input, to, value);

                        let pending_tx = PendingTransaction {
                            detected_at: std::time::Instant::now(),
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
                        
                        let _ = sender_inner.send(CollectorEvent::PendingTx(pending_tx));
                    }
                    Ok(None) => {
                        // Tx might have been dropped or confirmed already
                    }
                    Err(e) => {
                        debug!("Failed to fetch tx {}: {}", tx_hash, e);
                    }
                }
            });
        }
        Ok(())
    }

    /// Stream full pending transactions directly (no hash-fetch roundtrip).
    async fn stream_pending_txs_full(
        provider: RootProvider,
        sender: crate::collector::EventSender,
    ) -> Result<()> {
        let sub = provider.subscribe_full_pending_transactions().await?;
        let mut stream = sub.into_stream();

        info!("ðŸ”® Full pending tx stream active");
        let mut rx_count: u64 = 0;
        let mut routed_count: u64 = 0;
        let mut last_log = std::time::Instant::now();

        while let Some(tx) = stream.next().await {
            rx_count = rx_count.saturating_add(1);
            if Self::process_full_tx(&tx, &sender) {
                routed_count = routed_count.saturating_add(1);
            }
            if last_log.elapsed().as_secs() >= 10 {
                info!(
                    "Full pending stream alive: recv={} routed={}",
                    rx_count, routed_count
                );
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

        let pending_tx = PendingTransaction {
            detected_at: std::time::Instant::now(),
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
            decoded_intent: DeepDecoder::decode_with_context(&input, to, value),
            raw_tx: Some(alloy::primitives::Bytes::from(tx.inner.encoded_2718())),
        };

        sender.send(CollectorEvent::PendingTx(pending_tx)).is_ok()
    }

    async fn connect_extra_ws_mempools(sender: crate::collector::EventSender) {
        let extra_urls = match std::env::var("EXTRA_WS_URLS") {
            Ok(urls) if !urls.trim().is_empty() => urls,
            _ => return,
        };

        let urls: Vec<String> = extra_urls
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        if urls.is_empty() {
            return;
        }

        info!("Connecting to {} extra mempool WS sources", urls.len());
        for url in urls {
            let sender_clone = sender.clone();
            tokio::spawn(async move {
                loop {
                    Self::single_ws_mempool_stream(&url, sender_clone.clone()).await;
                    warn!(
                        "Extra mempool {} disconnected, reconnecting in 8s...",
                        &url[..url.len().min(50)]
                    );
                    tokio::time::sleep(tokio::time::Duration::from_secs(8)).await;
                }
            });
        }
    }

    async fn single_ws_mempool_stream(ws_url: &str, sender: crate::collector::EventSender) {
        let ws = WsConnect::new(ws_url);
        let provider = match ProviderBuilder::new().disable_recommended_fillers().connect_ws(ws).await {
            Ok(p) => p,
            Err(e) => {
                warn!("Extra WS connect failed ({}): {}", ws_url, e);
                return;
            }
        };

        // Prefer full pending objects.
        if let Ok(sub) = provider.subscribe_full_pending_transactions().await {
            let mut stream = sub.into_stream();
            info!("Extra mempool (full-tx) connected: {}", ws_url);
            while let Some(tx) = stream.next().await {
                let _ = Self::process_full_tx(&tx, &sender);
            }
            return;
        }

        // Fallback: hash stream + fetch.
        match provider.subscribe_pending_transactions().await {
            Ok(sub) => {
                let mut stream = sub.into_stream();
                let sem = Arc::new(Semaphore::new(24));
                info!("Extra mempool (hash-fetch) connected: {}", ws_url);
                while let Some(tx_hash) = stream.next().await {
                    let provider_inner = provider.clone();
                    let sender_inner = sender.clone();
                    let sem_inner = sem.clone();
                    tokio::spawn(async move {
                        let _permit = match sem_inner.acquire().await {
                            Ok(p) => p,
                            Err(_) => return,
                        };
                        if let Ok(Some(tx)) = provider_inner.get_transaction_by_hash(tx_hash).await {
                            let _ = Self::process_full_tx(&tx, &sender_inner);
                        }
                    });
                }
            }
            Err(e) => {
                warn!("Extra WS pending subscription failed ({}): {}", ws_url, e);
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
            // Uniswap V2 Sync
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
            // Uniswap V3 Swap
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
        } else if *topic0 == UniswapV4Swap::SIGNATURE_HASH {
            // Uniswap V4 Swap
            if let Ok(decoded) = UniswapV4Swap::decode_log(&prim_log) {
                return Some(PoolUpdate {
                    address: address, // This is PoolManager singleton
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
        } else if *topic0 == BalancerSwap::SIGNATURE_HASH {
            // Balancer Swap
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
        }
 else if *topic0 == CurveSwap::SIGNATURE_HASH {
            // Curve TokenExchange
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
        } else if *topic0 == MaverickSwap::SIGNATURE_HASH {
            // Maverick Swap
            if let Ok(decoded) = MaverickSwap::decode_log(&prim_log) {
                // Approximate sqrtPrice from tick: sqrtPrice = 1.0001^tick
                // Maverick uses 64.64 fixed point
                let tick_i32 = decoded.activeTick.as_i32();
                return Some(PoolUpdate {
                    address,
                    pool_id: None,
                    block_number: log.block_number.unwrap_or(0),
                    block_hash: log.block_hash,
                    transaction_index: log.transaction_index,
                    log_index: log.log_index,
                    removed: log.removed,
                    event: PoolEvent::MaverickSwap {
                        sqrt_price_64x64: U256::from(tick_i32), // Placeholder or calculated
                        liquidity: 0,
                    },
                });
            }
        } else if *topic0 == CowSwapTrade::SIGNATURE_HASH {
            // CowSwap Trade
            if let Ok(decoded) = CowSwapTrade::decode_log(&prim_log) {
                return Some(PoolUpdate {
                    address,
                    pool_id: None,
                    block_number: log.block_number.unwrap_or(0),
                    block_hash: log.block_hash,
                    transaction_index: log.transaction_index,
                    log_index: log.log_index,
                    removed: log.removed,
                    event: PoolEvent::CowSwapTrade {
                        sell_token: decoded.sellToken,
                        buy_token: decoded.buyToken,
                        sell_amount: decoded.sellAmount,
                        buy_amount: decoded.buyAmount,
                    },
                });
            }
        }

        None
    }
}
