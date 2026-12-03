//! WebSocket Relay Feed — Real-time MEV-Share & builder event streams
//!
//! Connects to MEV-Share SSE (Server-Sent Events) stream for:
//! - Private transaction hints (from Flashbots Protect users)
//! - Block template information
//! - Builder orderflow signals
//!
//! Architecture:
//! - SSE stream processed as async iterator with inactivity timeout
//! - Events parsed and forwarded to strategy engine via mpsc channel
//! - Auto-reconnect with exponential backoff + jitter
//! - Heartbeat monitoring for connection health (30s inactivity → reconnect)
//! - Buffer size cap to prevent memory leaks on malformed streams
//! - Connection duration tracking for reliability metrics

use anyhow::Result;
use futures_util::StreamExt;
use reqwest::Client;
use serde::Deserialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use super::types::MevShareEvent;

/// Maximum SSE buffer size (64 KB). If the buffer grows beyond this without
/// producing a complete event, we discard it and reconnect — likely a corrupted
/// or misbehaving stream.
const MAX_SSE_BUFFER_BYTES: usize = 65_536;

/// If no data (events OR heartbeats) arrives within this window, we treat the
/// connection as stale and force a reconnect. Flashbots sends heartbeats every
/// ~15 seconds, so 45s gives 3× margin.
const INACTIVITY_TIMEOUT_SECS: u64 = 45;

/// Configuration for the relay feed
#[derive(Debug, Clone)]
pub struct RelayFeedConfig {
    /// MEV-Share SSE endpoint
    pub mev_share_url: String,
    /// Reconnect on failure
    pub auto_reconnect: bool,
    /// Initial reconnect delay
    pub reconnect_delay: Duration,
    /// Max reconnect delay (exponential backoff cap)
    pub max_reconnect_delay: Duration,
    /// Connection timeout
    pub connect_timeout: Duration,
    /// Event processing timeout (drop stale events)
    pub event_staleness_ms: u64,
}

impl Default for RelayFeedConfig {
    fn default() -> Self {
        Self {
            mev_share_url: "https://mev-share.flashbots.net".to_string(),
            auto_reconnect: true,
            reconnect_delay: Duration::from_secs(1),
            max_reconnect_delay: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            event_staleness_ms: 2000,
        }
    }
}

/// Statistics for the relay feed
#[derive(Debug, Clone)]
pub struct RelayFeedStats {
    pub events_received: u64,
    pub events_processed: u64,
    pub events_dropped: u64,
    pub reconnect_count: u64,
    pub connected: bool,
    pub last_event_at: Option<Instant>,
    /// Total seconds the feed has been successfully connected (cumulative)
    pub uptime_secs: u64,
    /// Duration of the most recent connection session
    pub last_session_secs: u64,
}

/// MEV-Share SSE event stream listener
pub struct RelayFeed {
    config: RelayFeedConfig,
    client: Client,
    /// Channel to send parsed events to strategy engine
    event_tx: mpsc::UnboundedSender<RelayFeedEvent>,
    /// Stats
    events_received: Arc<AtomicU64>,
    events_processed: Arc<AtomicU64>,
    events_dropped: Arc<AtomicU64>,
    reconnect_count: Arc<AtomicU64>,
    connected: Arc<AtomicBool>,
    /// Cumulative uptime in seconds
    uptime_secs: Arc<AtomicU64>,
    /// Most recent session duration
    last_session_secs: Arc<AtomicU64>,
}

/// Events emitted by the relay feed
#[derive(Debug, Clone)]
pub enum RelayFeedEvent {
    /// Private transaction hint from MEV-Share
    MevShareHint(MevShareEvent),
    /// Connection status change
    ConnectionStatus { connected: bool, source: String },
    /// Heartbeat (connection alive confirmation)
    Heartbeat { source: String, latency_ms: u64 },
}

impl RelayFeed {
    pub fn new(config: RelayFeedConfig, event_tx: mpsc::UnboundedSender<RelayFeedEvent>) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(0)) // No timeout for SSE streams
            .connect_timeout(config.connect_timeout)
            .tcp_keepalive(Duration::from_secs(15))
            .tcp_nodelay(true)
            .pool_max_idle_per_host(2)
            .user_agent("mev-bot/2.0")
            .build()
            .expect("Failed to build HTTP client for relay feed");

        Self {
            config,
            client,
            event_tx,
            events_received: Arc::new(AtomicU64::new(0)),
            events_processed: Arc::new(AtomicU64::new(0)),
            events_dropped: Arc::new(AtomicU64::new(0)),
            reconnect_count: Arc::new(AtomicU64::new(0)),
            connected: Arc::new(AtomicBool::new(false)),
            uptime_secs: Arc::new(AtomicU64::new(0)),
            last_session_secs: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Start the SSE event stream listener.
    /// Runs forever with auto-reconnect + exponential backoff + jitter.
    pub async fn start(&self) -> Result<()> {
        let mut reconnect_delay = self.config.reconnect_delay;
        let mut consecutive_failures: u32 = 0;

        loop {
            info!(
                "[RELAY-FEED] Connecting to MEV-Share SSE: {} (attempt delay={}ms, failures={})",
                self.config.mev_share_url,
                reconnect_delay.as_millis(),
                consecutive_failures,
            );

            // Notify: connecting
            let _ = self.event_tx.send(RelayFeedEvent::ConnectionStatus {
                connected: false,
                source: "mev-share".to_string(),
            });

            let session_start = Instant::now();

            match self.connect_and_stream().await {
                Ok(()) => {
                    let session_secs = session_start.elapsed().as_secs();
                    self.uptime_secs.fetch_add(session_secs, Ordering::Relaxed);
                    self.last_session_secs.store(session_secs, Ordering::Relaxed);

                    if session_secs > 10 {
                        // Connection was healthy for a meaningful duration — reset backoff
                        info!(
                            "[RELAY-FEED] Stream ended after {}s (healthy session) — resetting backoff",
                            session_secs
                        );
                        reconnect_delay = self.config.reconnect_delay;
                        consecutive_failures = 0;
                    } else {
                        // Very short session — treat as soft failure
                        warn!(
                            "[RELAY-FEED] Stream ended after only {}s — possible server-side issue",
                            session_secs
                        );
                        consecutive_failures += 1;
                    }
                }
                Err(e) => {
                    let session_secs = session_start.elapsed().as_secs();
                    self.uptime_secs.fetch_add(session_secs, Ordering::Relaxed);
                    self.last_session_secs.store(session_secs, Ordering::Relaxed);
                    consecutive_failures += 1;
                    warn!(
                        "[RELAY-FEED] MEV-Share stream error after {}s: {} (failure #{})",
                        session_secs, e, consecutive_failures
                    );
                }
            }

            self.connected.store(false, Ordering::Relaxed);
            let _ = self.event_tx.send(RelayFeedEvent::ConnectionStatus {
                connected: false,
                source: "mev-share".to_string(),
            });

            if !self.config.auto_reconnect {
                break;
            }

            let count = self.reconnect_count.fetch_add(1, Ordering::Relaxed) + 1;

            // Add jitter: 0–25% random additional delay to avoid thundering herd
            let jitter_ms = (count * 37 + consecutive_failures as u64 * 113) % (reconnect_delay.as_millis() as u64 / 4 + 1);
            let total_delay = reconnect_delay + Duration::from_millis(jitter_ms);

            warn!(
                "[RELAY-FEED] Reconnecting in {}ms (attempt #{}, base={}ms, jitter={}ms)",
                total_delay.as_millis(),
                count,
                reconnect_delay.as_millis(),
                jitter_ms,
            );

            tokio::time::sleep(total_delay).await;

            // Exponential backoff (capped)
            reconnect_delay = (reconnect_delay * 2).min(self.config.max_reconnect_delay);
        }

        Ok(())
    }

    /// Connect to SSE stream and process events.
    /// Returns Ok(()) on clean stream end, Err on connection/parse failure.
    /// Forces reconnect if no data arrives within INACTIVITY_TIMEOUT_SECS.
    async fn connect_and_stream(&self) -> Result<()> {
        let resp = self
            .client
            .get(&self.config.mev_share_url)
            .header("Accept", "text/event-stream")
            .header("Cache-Control", "no-cache")
            .send()
            .await?;

        if !resp.status().is_success() {
            return Err(anyhow::anyhow!(
                "MEV-Share returned HTTP {}",
                resp.status()
            ));
        }

        info!(
            "[RELAY-FEED] Connected to MEV-Share SSE (HTTP {})",
            resp.status()
        );
        self.connected.store(true, Ordering::Relaxed);
        let _ = self.event_tx.send(RelayFeedEvent::ConnectionStatus {
            connected: true,
            source: "mev-share".to_string(),
        });

        let mut stream = resp.bytes_stream();
        let mut buffer = String::new();
        let mut last_activity = Instant::now();
        let inactivity_timeout = Duration::from_secs(INACTIVITY_TIMEOUT_SECS);

        loop {
            // Use tokio::time::timeout to detect stale connections.
            // If no bytes arrive within the inactivity window, we force-reconnect.
            let chunk_result = tokio::time::timeout(inactivity_timeout, stream.next()).await;

            match chunk_result {
                Err(_elapsed) => {
                    // Inactivity timeout — connection is stale
                    let idle_secs = last_activity.elapsed().as_secs();
                    return Err(anyhow::anyhow!(
                        "Inactivity timeout: no data for {}s (limit={}s)",
                        idle_secs,
                        INACTIVITY_TIMEOUT_SECS
                    ));
                }
                Ok(None) => {
                    // Stream ended (server closed connection)
                    return Ok(());
                }
                Ok(Some(Err(e))) => {
                    return Err(anyhow::anyhow!("SSE stream read error: {}", e));
                }
                Ok(Some(Ok(bytes))) => {
                    last_activity = Instant::now();
                    let text = String::from_utf8_lossy(&bytes);
                    buffer.push_str(&text);

                    // Buffer overflow protection: discard and reconnect
                    if buffer.len() > MAX_SSE_BUFFER_BYTES {
                        warn!(
                            "[RELAY-FEED] SSE buffer overflow ({}B > {}B) — discarding and reconnecting",
                            buffer.len(),
                            MAX_SSE_BUFFER_BYTES
                        );
                        return Err(anyhow::anyhow!(
                            "SSE buffer overflow: {}B",
                            buffer.len()
                        ));
                    }

                    // Process complete SSE events (delimited by double newline)
                    while let Some(event_end) = buffer.find("\n\n") {
                        let event_text = buffer[..event_end].to_string();
                        buffer = buffer[event_end + 2..].to_string();

                        self.events_received.fetch_add(1, Ordering::Relaxed);

                        // Parse SSE event
                        if let Some(data) = Self::extract_sse_data(&event_text) {
                            if data.is_empty() {
                                continue; // Empty data field, skip
                            }
                            match self.parse_mev_share_event(&data) {
                                Ok(event) => {
                                    self.events_processed.fetch_add(1, Ordering::Relaxed);
                                    let _ = self
                                        .event_tx
                                        .send(RelayFeedEvent::MevShareHint(event));
                                }
                                Err(e) => {
                                    debug!(
                                        "[RELAY-FEED] Event parse error: {} — data: {}",
                                        e,
                                        &data[..data.len().min(200)]
                                    );
                                    self.events_dropped.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        } else if event_text.starts_with(':') || event_text.contains("\n:") {
                            // SSE comment / heartbeat (lines starting with ':')
                            let heartbeat_interval = last_activity.elapsed().as_millis() as u64;
                            let _ =
                                self.event_tx.send(RelayFeedEvent::Heartbeat {
                                    source: "mev-share".to_string(),
                                    latency_ms: heartbeat_interval,
                                });
                        }
                    }
                }
            }
        }
    }

    /// Extract "data:" field from SSE event.
    /// Handles both `data:payload` and `data: payload` (with optional space).
    /// Supports multi-line data fields per SSE spec (concatenated with newlines).
    fn extract_sse_data(event_text: &str) -> Option<String> {
        let mut data_parts: Vec<&str> = Vec::new();
        for line in event_text.lines() {
            if let Some(rest) = line.strip_prefix("data:") {
                // Strip optional single leading space per SSE spec
                let value = rest.strip_prefix(' ').unwrap_or(rest);
                data_parts.push(value);
            }
        }
        if data_parts.is_empty() {
            None
        } else {
            Some(data_parts.join("\n"))
        }
    }

    /// Parse MEV-Share JSON event
    fn parse_mev_share_event(&self, data: &str) -> Result<MevShareEvent> {
        let event: MevShareEvent = serde_json::from_str(data)?;
        Ok(event)
    }

    /// Get current stats
    pub fn stats(&self) -> RelayFeedStats {
        RelayFeedStats {
            events_received: self.events_received.load(Ordering::Relaxed),
            events_processed: self.events_processed.load(Ordering::Relaxed),
            events_dropped: self.events_dropped.load(Ordering::Relaxed),
            reconnect_count: self.reconnect_count.load(Ordering::Relaxed),
            connected: self.connected.load(Ordering::Relaxed),
            last_event_at: None,
            uptime_secs: self.uptime_secs.load(Ordering::Relaxed),
            last_session_secs: self.last_session_secs.load(Ordering::Relaxed),
        }
    }
}

/// Start MEV-Share feed as a background task.
/// Returns the event receiver and a handle to the background task.
pub fn start_mev_share_feed(
    config: RelayFeedConfig,
) -> (
    mpsc::UnboundedReceiver<RelayFeedEvent>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let feed = RelayFeed::new(config, tx);

    let handle = tokio::spawn(async move {
        if let Err(e) = feed.start().await {
            error!("[RELAY-FEED] Fatal error: {}", e);
        }
    });

    (rx, handle)
}
