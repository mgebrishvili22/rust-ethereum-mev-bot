//! Connection Pool Manager — Persistent HTTP connections with TLS session reuse
//!
//! KEY OPTIMIZATION: Eliminates per-request TLS handshake overhead (50-100ms savings).
//! Uses reqwest's connection pooling with aggressive keep-alive to maintain
//! persistent connections to each builder endpoint.
//!
//! Architecture:
//! - One reqwest::Client per builder (dedicated connection pool)
//! - TLS session tickets reused across requests
//! - TCP keep-alive prevents connection drops
//! - Pre-warmed connections on startup

use reqwest::{Client, ClientBuilder};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

use super::types::BuilderEndpoint;

/// Configuration for the connection pool
#[derive(Debug, Clone)]
pub struct ConnectionPoolConfig {
    /// Default request timeout
    pub default_timeout: Duration,
    /// TCP keep-alive interval
    pub tcp_keepalive: Duration,
    /// Maximum idle connections per host
    pub pool_max_idle_per_host: usize,
    /// Idle connection timeout
    pub pool_idle_timeout: Duration,
    /// Whether to use HTTP/2 (lowers latency via multiplexing)
    pub use_http2: bool,
    /// Connect timeout (TCP + TLS handshake)
    pub connect_timeout: Duration,
}

impl Default for ConnectionPoolConfig {
    fn default() -> Self {
        Self {
            default_timeout: Duration::from_millis(1200),
            tcp_keepalive: Duration::from_secs(15),
            pool_max_idle_per_host: 4,
            pool_idle_timeout: Duration::from_secs(90),
            use_http2: false, // HTTP/1.1 is faster for single request/response
            connect_timeout: Duration::from_millis(3000),
        }
    }
}

/// Connection pool entry for a single builder
#[derive(Debug)]
struct PoolEntry {
    /// Persistent HTTP client
    client: Client,
    /// Builder metadata
    endpoint: BuilderEndpoint,
    /// Connection warmup status
    warmed: bool,
}

/// Manages persistent HTTP connections to all builder endpoints
pub struct ConnectionPool {
    /// Per-builder connection pools
    pools: Arc<RwLock<HashMap<String, PoolEntry>>>,
    /// Shared config
    config: ConnectionPoolConfig,
}

impl ConnectionPool {
    pub fn new(config: ConnectionPoolConfig) -> Self {
        Self {
            pools: Arc::new(RwLock::new(HashMap::new())),
            config,
        }
    }

    /// Create an optimized reqwest::Client for a specific builder
    fn create_client(&self, endpoint: &BuilderEndpoint) -> Client {
        let timeout = endpoint
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(self.config.default_timeout);

        let mut builder = ClientBuilder::new()
            .timeout(timeout)
            .connect_timeout(self.config.connect_timeout)
            .pool_max_idle_per_host(self.config.pool_max_idle_per_host)
            .pool_idle_timeout(self.config.pool_idle_timeout)
            .tcp_keepalive(self.config.tcp_keepalive)
            .tcp_nodelay(true) // Disable Nagle's algorithm for lower latency
            .user_agent("mev-bot/1.0") // Required by some CDN/WAF
            ;

        // HTTP/2 can help with multiplexing but adds overhead for single requests
        // In practice, HTTP/1.1 with keep-alive is faster for MEV bundle submission
        if self.config.use_http2 {
            builder = builder.http2_prior_knowledge();
        }

        builder.build().expect("Failed to build HTTP client")
    }

    /// Register a builder endpoint and create its connection pool
    pub async fn register(&self, endpoint: BuilderEndpoint) {
        let client = self.create_client(&endpoint);
        let name = endpoint.name.clone();

        let mut pools = self.pools.write().await;
        pools.insert(
            name.clone(),
            PoolEntry {
                client,
                endpoint,
                warmed: false,
            },
        );

        debug!("[POOL] Registered builder: {}", name);
    }

    /// Pre-warm connections to all builders by sending a lightweight request
    /// This establishes TCP + TLS so the first real bundle doesn't pay handshake cost
    pub async fn warmup_all(&self) {
        let pools = self.pools.read().await;
        let builders: Vec<(String, Client, String)> = pools
            .iter()
            .filter(|(_, entry)| entry.endpoint.enabled && !entry.warmed)
            .map(|(name, entry)| {
                (
                    name.clone(),
                    entry.client.clone(),
                    entry.endpoint.url.clone(),
                )
            })
            .collect();
        drop(pools);

        if builders.is_empty() {
            return;
        }

        info!("[POOL] Warming up {} builder connections...", builders.len());

        let warmup_futures: Vec<_> = builders
            .iter()
            .map(|(name, client, url)| {
                let name = name.clone();
                let client = client.clone();
                let url = url.clone();
                tokio::spawn(async move {
                    // Send a minimal JSON-RPC request to establish the connection
                    let warmup_body = r#"{"jsonrpc":"2.0","method":"eth_chainId","params":[],"id":0}"#;
                    let start = std::time::Instant::now();
                    // Use generous 10s timeout for warmup — initial TLS handshake
                    // to US-based builders from remote locations can take 2-5s
                    match client
                        .post(&url)
                        .header("Content-Type", "application/json")
                        .header("User-Agent", "mev-bot/1.0")
                        .timeout(Duration::from_secs(10))
                        .body(warmup_body)
                        .send()
                        .await
                    {
                        Ok(resp) => {
                            let latency = start.elapsed().as_millis();
                            let status = resp.status();
                            // ANY HTTP response means TCP+TLS established
                            // (400/405 = server reached, method unsupported, but connection is warm)
                            info!(
                                "[POOL] ✅ {} warmed: {}ms (HTTP {})",
                                name, latency, status
                            );
                            true
                        }
                        Err(e) => {
                            warn!("[POOL] ❌ {} warmup failed: {}", name, e);
                            false
                        }
                    }
                })
            })
            .collect();

        let results = futures::future::join_all(warmup_futures).await;

        // Mark warmed
        let mut pools = self.pools.write().await;
        for ((name, _, _), result) in builders.iter().zip(results.iter()) {
            if let Ok(true) = result {
                if let Some(entry) = pools.get_mut(name) {
                    entry.warmed = true;
                }
            }
        }

        let warmed_count = pools.values().filter(|e| e.warmed).count();
        info!(
            "[POOL] Connection warmup complete: {}/{} builders ready",
            warmed_count,
            pools.len()
        );
    }

    /// Get the HTTP client for a specific builder
    pub async fn get_client(&self, builder: &str) -> Option<Client> {
        let pools = self.pools.read().await;
        pools
            .get(builder)
            .filter(|entry| entry.endpoint.enabled)
            .map(|entry| entry.client.clone())
    }

    /// Get all enabled builder endpoints
    pub async fn get_enabled_builders(&self) -> Vec<(String, Client, BuilderEndpoint)> {
        let pools = self.pools.read().await;
        pools
            .iter()
            .filter(|(_, entry)| entry.endpoint.enabled)
            .map(|(name, entry)| {
                (
                    name.clone(),
                    entry.client.clone(),
                    entry.endpoint.clone(),
                )
            })
            .collect()
    }

    /// Disable a builder (e.g., after circuit break)
    pub async fn disable_builder(&self, builder: &str) {
        let mut pools = self.pools.write().await;
        if let Some(entry) = pools.get_mut(builder) {
            entry.endpoint.enabled = false;
            warn!("[POOL] Disabled builder: {}", builder);
        }
    }

    /// Re-enable a builder
    pub async fn enable_builder(&self, builder: &str) {
        let mut pools = self.pools.write().await;
        if let Some(entry) = pools.get_mut(builder) {
            entry.endpoint.enabled = true;
            info!("[POOL] Re-enabled builder: {}", builder);
        }
    }

    /// Get connection pool status summary
    pub async fn status_summary(&self) -> String {
        let pools = self.pools.read().await;
        let total = pools.len();
        let enabled = pools.values().filter(|e| e.endpoint.enabled).count();
        let warmed = pools.values().filter(|e| e.warmed).count();
        format!(
            "ConnectionPool: {}/{} enabled, {}/{} warmed",
            enabled, total, warmed, total
        )
    }
}
