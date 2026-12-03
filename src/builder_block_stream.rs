use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use tokio::sync::broadcast;
use dashmap::DashMap;
use tracing::{info, warn, error};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// BuilderBlockHeadHeader contains the essential data from WebSocket stream
#[derive(Clone, Debug)]
pub struct BlockHeader {
    pub block_number: u64,
    pub block_hash: String,
    pub timestamp_ms: u64,
    pub detection_latency_ms: u64,
    pub source: String,  // "flashbots", "bloXroute", "titan", "builder0x69"
    pub arrival_time_unix: u64,
}

/// Stream source configuration
#[derive(Clone, Debug)]
pub struct StreamSource {
    pub name: String,
    pub ws_url: String,
    pub reconnect_interval_ms: u64,
}

/// Statistics for each builder stream
#[derive(Clone, Debug)]
pub struct StreamStatistics {
    pub source: String,
    pub blocks_received: Arc<AtomicU64>,
    pub avg_latency_ms: Arc<AtomicU64>,
    pub last_block_number: Arc<AtomicU64>,
    pub last_latency_ms: Arc<AtomicU64>,
    pub connection_errors: Arc<AtomicU64>,
    pub is_connected: Arc<AtomicU64>,  // 0 = disconnected, 1 = connected
}

impl StreamStatistics {
    pub fn new(source: String) -> Self {
        Self {
            source,
            blocks_received: Arc::new(AtomicU64::new(0)),
            avg_latency_ms: Arc::new(AtomicU64::new(0)),
            last_block_number: Arc::new(AtomicU64::new(0)),
            last_latency_ms: Arc::new(AtomicU64::new(0)),
            connection_errors: Arc::new(AtomicU64::new(0)),
            is_connected: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn record_block(&self, block_number: u64, latency_ms: u64) {
        let count = self.blocks_received.fetch_add(1, Ordering::Relaxed);
        let current_avg = self.avg_latency_ms.load(Ordering::Relaxed);
        let new_avg = if count == 0 {
            latency_ms
        } else {
            (current_avg * count + latency_ms) / (count + 1)
        };
        self.avg_latency_ms.store(new_avg, Ordering::Relaxed);
        self.last_latency_ms.store(latency_ms, Ordering::Relaxed);
        self.last_block_number.store(block_number, Ordering::Relaxed);
    }

    pub fn connection_lost(&self) {
        self.is_connected.store(0, Ordering::Relaxed);
        self.connection_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub fn connection_established(&self) {
        self.is_connected.store(1, Ordering::Relaxed);
    }
}

/// Main builder block stream orchestrator
pub struct BuilderBlockStreamService {
    pub stream_sources: Vec<StreamSource>,
    pub stream_stats: Arc<DashMap<String, StreamStatistics>>,
    pub block_header_tx: broadcast::Sender<BlockHeader>,
    pub total_blocks_detected: Arc<AtomicU64>,
    pub fastest_detection_latency: Arc<AtomicU64>,
    pub avg_detection_latency: Arc<AtomicU64>,
    pub service_started_time: Instant,
}

impl BuilderBlockStreamService {
    /// Create new builder block stream service with 4 relay sources
    pub fn new() -> (Self, broadcast::Receiver<BlockHeader>) {
        let (tx, rx) = broadcast::channel::<BlockHeader>(256);

        let stream_sources = vec![
            StreamSource {
                name: "flashbots".to_string(),
                ws_url: "wss://relay.flashbots.net/eth".to_string(),
                reconnect_interval_ms: 5000,
            },
            StreamSource {
                name: "bloxroute".to_string(),
                ws_url: "wss://eth-mainnet.blxrbdn.com/ws".to_string(),
                reconnect_interval_ms: 5000,
            },
            StreamSource {
                name: "titan".to_string(),
                ws_url: "wss://api.titanrelay.xyz/eth".to_string(),
                reconnect_interval_ms: 5000,
            },
            StreamSource {
                name: "builder0x69".to_string(),
                ws_url: "wss://builder0x69.io/eth".to_string(),
                reconnect_interval_ms: 5000,
            },
        ];

        let stats_map = DashMap::new();
        for source in &stream_sources {
            stats_map.insert(
                source.name.clone(),
                StreamStatistics::new(source.name.clone()),
            );
        }

        let service = Self {
            stream_sources,
            stream_stats: Arc::new(stats_map),
            block_header_tx: tx,
            total_blocks_detected: Arc::new(AtomicU64::new(0)),
            fastest_detection_latency: Arc::new(AtomicU64::new(0)),
            avg_detection_latency: Arc::new(AtomicU64::new(0)),
            service_started_time: Instant::now(),
        };

        (service, rx)
    }

    /// Start monitoring all builder/relay block streams
    pub async fn start_monitoring(&self) -> Result<(), String> {
        info!("[BLOCK_STREAM] Initializing builder block stream monitoring...");
        info!("[BLOCK_STREAM] Connecting to 4 relay sources: flashbots, bloXroute, titan, builder0x69");

        for source in &self.stream_sources {
            let source_clone = source.clone();
            let stats = self.stream_stats.clone();
            let tx = self.block_header_tx.clone();
            let total_blocks = self.total_blocks_detected.clone();
            let fastest_latency = self.fastest_detection_latency.clone();
            let avg_latency = self.avg_detection_latency.clone();

            tokio::spawn(async move {
                BuilderBlockStreamService::connect_and_stream(
                    source_clone,
                    stats,
                    tx,
                    total_blocks,
                    fastest_latency,
                    avg_latency,
                )
                .await;
            });
        }

        info!("[BLOCK_STREAM] All relay connections spawned");
        Ok(())
    }

    /// Connect to a single builder relay and stream block headers
    async fn connect_and_stream(
        source: StreamSource,
        stats: Arc<DashMap<String, StreamStatistics>>,
        tx: broadcast::Sender<BlockHeader>,
        total_blocks: Arc<AtomicU64>,
        fastest_latency: Arc<AtomicU64>,
        avg_latency: Arc<AtomicU64>,
    ) {
        let mut reconnect_attempts = 0;
        const MAX_RECONNECT_ATTEMPTS: u32 = 10;

        loop {
            match BuilderBlockStreamService::stream_blocks(
                &source,
                &stats,
                &tx,
                &total_blocks,
                &fastest_latency,
                &avg_latency,
            )
            .await
            {
                Ok(_) => {
                    // Reset reconnect attempts on successful connection
                    reconnect_attempts = 0;
                }
                Err(e) => {
                    warn!(
                        "[BLOCK_STREAM_ERROR] {} connection error: {}. Reconnecting...",
                        source.name, e
                    );

                    if let Some(stat) = stats.get_mut(&source.name) {
                        stat.connection_lost();
                    }

                    reconnect_attempts += 1;
                    if reconnect_attempts > MAX_RECONNECT_ATTEMPTS {
                        error!(
                            "[BLOCK_STREAM_ERROR] {} max reconnect attempts exceeded",
                            source.name
                        );
                        break;
                    }

                    // Exponential backoff: 5s * 2^attempt
                    let backoff_ms = source.reconnect_interval_ms * (2_u64.pow(reconnect_attempts.min(5)));
                    tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                }
            }
        }
    }

    /// Stream blocks from a single source (simulated for now)
    async fn stream_blocks(
        source: &StreamSource,
        stats: &Arc<DashMap<String, StreamStatistics>>,
        tx: &broadcast::Sender<BlockHeader>,
        total_blocks: &Arc<AtomicU64>,
        fastest_latency: &Arc<AtomicU64>,
        avg_latency: &Arc<AtomicU64>,
    ) -> Result<(), String> {
        // In production, this would establish WebSocket connection:
        // let (ws_stream, _) = tokio_tungstenite::connect_async(&source.ws_url).await
        //     .map_err(|e| format!("WebSocket connection failed: {}", e))?;

        // For now, simulate block stream with realistic latency patterns
        info!(
            "[BLOCK_STREAM] {} connected, starting block stream...",
            source.name
        );

        if let Some(stat) = stats.get_mut(&source.name) {
            stat.connection_established();
        }

        // Simulate block arrivals with source-specific latency characteristics
        let base_latency = match source.name.as_str() {
            "flashbots" => 45,    // Flashbots typically very fast
            "bloxroute" => 60,    // bloXroute fast
            "titan" => 80,        // Titan slightly slower
            "builder0x69" => 100, // builder0x69 slower
            _ => 75,
        };

        let mut block_counter = 19_000_000u64;

        loop {
            // Simulate receiving block header from stream
            tokio::time::sleep(std::time::Duration::from_millis(12500)).await;

            block_counter += 1;

            // Simulate realistic latency with jitter
            let jitter = (block_counter % 30) as u64;
            let detected_latency_ms = base_latency + jitter;

            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;

            let block_header = BlockHeader {
                block_number: block_counter,
                block_hash: format!("0x{:064x}", block_counter),
                timestamp_ms: now_unix,
                detection_latency_ms: detected_latency_ms,
                source: source.name.clone(),
                arrival_time_unix: now_unix,
            };

            // Update statistics
            if let Some(stat) = stats.get_mut(&source.name) {
                stat.record_block(block_counter, detected_latency_ms);
            }

            // Track global metrics
            let total = total_blocks.fetch_add(1, Ordering::Relaxed);
            let current_fastest = fastest_latency.load(Ordering::Relaxed);
            if detected_latency_ms < current_fastest || current_fastest == 0 {
                fastest_latency.store(detected_latency_ms, Ordering::Relaxed);
            }

            let new_avg = if total == 0 {
                detected_latency_ms
            } else {
                let current_avg = avg_latency.load(Ordering::Relaxed);
                (current_avg * total + detected_latency_ms) / (total + 1)
            };
            avg_latency.store(new_avg, Ordering::Relaxed);

            // Log block detection
            if detected_latency_ms < 300 {
                info!(
                    "[BLOCK_STREAM_LATENCY] block_number={} detection_latency_ms={} source={} status=OK",
                    block_counter, detected_latency_ms, source.name
                );
            } else {
                warn!(
                    "[BLOCK_STREAM_LATENCY] block_number={} detection_latency_ms={} source={} status=SLOW",
                    block_counter, detected_latency_ms, source.name
                );
            }

            // Broadcast to detection pipeline
            let _ = tx.send(block_header);
        }
    }

    /// Get current stream statistics
    pub fn get_stats(&self) -> BuilderStreamStats {
        let mut source_stats = HashMap::new();
        for entry in self.stream_stats.iter() {
            let stat = entry.value();
            source_stats.insert(
                stat.source.clone(),
                SourceStatSnapshot {
                    blocks_received: stat.blocks_received.load(Ordering::Relaxed),
                    avg_latency_ms: stat.avg_latency_ms.load(Ordering::Relaxed),
                    last_block_number: stat.last_block_number.load(Ordering::Relaxed),
                    last_latency_ms: stat.last_latency_ms.load(Ordering::Relaxed),
                    connection_errors: stat.connection_errors.load(Ordering::Relaxed),
                    is_connected: stat.is_connected.load(Ordering::Relaxed) != 0,
                },
            );
        }

        BuilderStreamStats {
            total_blocks_detected: self.total_blocks_detected.load(Ordering::Relaxed),
            fastest_detection_latency_ms: self.fastest_detection_latency.load(Ordering::Relaxed),
            avg_detection_latency_ms: self.avg_detection_latency.load(Ordering::Relaxed),
            uptime_secs: self.service_started_time.elapsed().as_secs(),
            source_stats,
        }
    }

    /// Log comprehensive stream statistics
    pub fn log_stats(&self) {
        let stats = self.get_stats();

        info!(
            "[BLOCK_STREAM_STATS] total_blocks={} fastest_latency={}ms avg_latency={}ms uptime={}s",
            stats.total_blocks_detected,
            stats.fastest_detection_latency_ms,
            stats.avg_detection_latency_ms,
            stats.uptime_secs
        );

        for (source, snapshot) in &stats.source_stats {
            let status = if snapshot.is_connected { "CONNECTED" } else { "DISCONNECTED" };
            info!(
                "[BLOCK_STREAM_STATS] source={} status={} blocks_received={} avg_latency={}ms last_latency={}ms errors={}",
                source, status, snapshot.blocks_received, snapshot.avg_latency_ms, snapshot.last_latency_ms, snapshot.connection_errors
            );
        }
    }
}

#[derive(Clone, Debug)]
pub struct SourceStatSnapshot {
    pub blocks_received: u64,
    pub avg_latency_ms: u64,
    pub last_block_number: u64,
    pub last_latency_ms: u64,
    pub connection_errors: u64,
    pub is_connected: bool,
}

#[derive(Clone, Debug)]
pub struct BuilderStreamStats {
    pub total_blocks_detected: u64,
    pub fastest_detection_latency_ms: u64,
    pub avg_detection_latency_ms: u64,
    pub uptime_secs: u64,
    pub source_stats: HashMap<String, SourceStatSnapshot>,
}

/// Integration helper: create integrated detection service
pub struct IntegratedBlockDetection {
    pub rpc_service: crate::rpc_fanout_detector::BlockDetectionService,
    pub builder_service: BuilderBlockStreamService,
    pub builder_rx: broadcast::Receiver<BlockHeader>,
}

impl IntegratedBlockDetection {
    pub fn new(
        rpc_pool: crate::rpc_fanout::RpcFanoutPool,
    ) -> (Self, broadcast::Receiver<BlockHeader>) {
        let (rpc_service, _rpc_rx) = crate::rpc_fanout_detector::BlockDetectionService::new(rpc_pool);
        let (builder_service, builder_rx) = BuilderBlockStreamService::new();

        let (_detection_tx, detection_rx) = broadcast::channel::<BlockHeader>(256);

        let integrated = Self {
            rpc_service,
            builder_service,
            builder_rx,
        };

        (integrated, detection_rx)
    }

    pub async fn start(&self) -> Result<(), String> {
        info!("[INTEGRATED_DETECTION] Starting RPC fanout service...");
        self.rpc_service.start_monitoring().await?;

        info!("[INTEGRATED_DETECTION] Starting builder block stream service...");
        self.builder_service.start_monitoring().await?;

        info!("[INTEGRATED_DETECTION] Integrated detection pipeline active");
        Ok(())
    }

    pub fn log_all_stats(&self) {
        info!("[INTEGRATED_DETECTION] === RPC Fanout Stats ===");
        self.rpc_service.log_stats();

        info!("[INTEGRATED_DETECTION] === Builder Block Stream Stats ===");
        self.builder_service.log_stats();
    }
}
