//! RPC Fanout Race System
//!
//! Races multiple RPC endpoints in parallel and returns the first successful response.
//! Automatically ranks RPCs by latency and deactivates unhealthy endpoints.
//!
//! Goal: Block detection latency < 300ms

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use alloy::primitives::Address;
use dashmap::DashMap;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use tracing::info;

// ============================================================================
// RPC ENDPOINT CONFIGURATION
// ============================================================================

const RPC_ENDPOINTS: &[&str] = &[
    "https://public-eth.nownodes.io",
    "https://ethereum-rpc.polkachu.com",
    "https://eth.llama.fi",
    "https://rpc.ankr.com/eth",
    "https://ethereum.publicnode.com",
    "https://1rpc.io/eth",
];

// ============================================================================
// HEALTH MONITORING
// ============================================================================

#[derive(Clone, Debug)]
pub struct RpcHealthStats {
    pub url: String,
    pub total_requests: Arc<AtomicU64>,
    pub successful_requests: Arc<AtomicU64>,
    pub failed_requests: Arc<AtomicU64>,
    pub timeout_errors: Arc<AtomicU64>,
    pub is_active: Arc<AtomicBool>,
}

impl RpcHealthStats {
    pub fn new(url: String) -> Self {
        Self {
            url,
            total_requests: Arc::new(AtomicU64::new(0)),
            successful_requests: Arc::new(AtomicU64::new(0)),
            failed_requests: Arc::new(AtomicU64::new(0)),
            timeout_errors: Arc::new(AtomicU64::new(0)),
            is_active: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn record_success(&self) {
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        self.successful_requests.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_failure(&self, is_timeout: bool) {
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        self.failed_requests.fetch_add(1, Ordering::Relaxed);
        if is_timeout {
            self.timeout_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn get_error_rate(&self) -> f64 {
        let total = self.total_requests.load(Ordering::Relaxed);
        if total == 0 {
            0.0
        } else {
            let failed = self.failed_requests.load(Ordering::Relaxed);
            (failed as f64 / total as f64) * 100.0
        }
    }

    pub fn get_success_rate(&self) -> f64 {
        100.0 - self.get_error_rate()
    }

    pub fn check_health(&self) -> bool {
        let error_rate = self.get_error_rate();
        let timeout_count = self.timeout_errors.load(Ordering::Relaxed);

        // Deactivate if error rate > 10%
        if error_rate > 10.0 {
            info!("[RPC_HEALTH] {} deactivated: error_rate={:.1}% > 10%", self.url, error_rate);
            self.is_active.store(false, Ordering::Relaxed);
            return false;
        }

        // Deactivate if too many timeouts
        if timeout_count > 5 {
            info!("[RPC_HEALTH] {} deactivated: timeout_count={} > 5", self.url, timeout_count);
            self.is_active.store(false, Ordering::Relaxed);
            return false;
        }

        true
    }
}

// ============================================================================
// LATENCY TRACKING
// ============================================================================

#[derive(Clone, Debug)]
pub struct RpcLatencyStats {
    pub url: String,
    pub latencies: Arc<DashMap<u64, u64>>, // timestamp -> latency_ms
    pub last_latency: Arc<AtomicU64>,
    pub total_measurements: Arc<AtomicU64>,
}

impl RpcLatencyStats {
    pub fn new(url: String) -> Self {
        Self {
            url,
            latencies: Arc::new(DashMap::new()),
            last_latency: Arc::new(AtomicU64::new(0)),
            total_measurements: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn record_latency(&self, latency_ms: u64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        self.latencies.insert(now, latency_ms);
        self.last_latency.store(latency_ms, Ordering::Relaxed);
        self.total_measurements.fetch_add(1, Ordering::Relaxed);

        // Keep only last 100 measurements (rolling window)
        if self.latencies.len() > 100 {
            let oldest = self.latencies.iter().map(|r| *r.key()).min().unwrap_or(now);
            self.latencies.remove(&oldest);
        }
    }

    pub fn get_average_latency(&self) -> f64 {
        let values: Vec<u64> = self.latencies.iter().map(|r| *r.value()).collect();
        if values.is_empty() {
            0.0
        } else {
            let sum: u64 = values.iter().sum();
            (sum as f64) / (values.len() as f64)
        }
    }

    pub fn get_min_latency(&self) -> u64 {
        self.latencies
            .iter()
            .map(|r| *r.value())
            .min()
            .unwrap_or(u64::MAX)
    }

    pub fn get_max_latency(&self) -> u64 {
        self.latencies
            .iter()
            .map(|r| *r.value())
            .max()
            .unwrap_or(0)
    }
}

// ============================================================================
// RPC FANOUT POOL
// ============================================================================

#[derive(Clone)]
pub struct RpcFanoutPool {
    pub endpoints: Vec<String>,
    pub local_node_url: String,
    pub health_stats: Arc<DashMap<String, RpcHealthStats>>,
    pub latency_stats: Arc<DashMap<String, RpcLatencyStats>>,
    pub metrics: Arc<RpcMetrics>,
}

impl RpcFanoutPool {
    pub fn new(local_node_url: String) -> Self {
        let health_stats = Arc::new(DashMap::new());
        let latency_stats = Arc::new(DashMap::new());

        // Initialize stats for all endpoints
        for endpoint in RPC_ENDPOINTS {
            health_stats.insert(endpoint.to_string(), RpcHealthStats::new(endpoint.to_string()));
            latency_stats.insert(endpoint.to_string(), RpcLatencyStats::new(endpoint.to_string()));
        }

        // Also track local node
        health_stats.insert(local_node_url.clone(), RpcHealthStats::new(local_node_url.clone()));
        latency_stats.insert(local_node_url.clone(), RpcLatencyStats::new(local_node_url.clone()));

        Self {
            endpoints: RPC_ENDPOINTS.iter().map(|s| s.to_string()).collect(),
            local_node_url,
            health_stats,
            latency_stats,
            metrics: Arc::new(RpcMetrics::new()),
        }
    }

    /// Get the fastest RPC endpoint based on rolling average latency
    pub fn get_fastest_rpc(&self) -> String {
        // Prefer local node if it's active and has low latency
        if let Some(stats) = self.health_stats.get(&self.local_node_url) {
            if stats.is_active.load(Ordering::Relaxed) {
                if let Some(latency) = self.latency_stats.get(&self.local_node_url) {
                    let avg_latency = latency.get_average_latency();
                    if avg_latency < 50.0 {
                        return self.local_node_url.clone();
                    }
                }
            }
        }

        // Otherwise find fastest active RPC
        let mut fastest_rpc = self.local_node_url.clone();
        let mut fastest_latency = f64::MAX;

        for endpoint in &self.endpoints {
            if let Some(health) = self.health_stats.get(endpoint) {
                if !health.is_active.load(Ordering::Relaxed) {
                    continue;
                }

                if let Some(latency) = self.latency_stats.get(endpoint) {
                    let avg_latency = latency.get_average_latency();
                    if avg_latency < fastest_latency {
                        fastest_latency = avg_latency;
                        fastest_rpc = endpoint.clone();
                    }
                }
            }
        }

        fastest_rpc
    }

    /// Measure latency for all active RPCs (for ranking)
    pub fn update_health_status(&self) {
        for endpoint in &self.endpoints {
            if let Some(stats) = self.health_stats.get(endpoint) {
                stats.check_health();
            }
        }

        // Also check local node
        if let Some(stats) = self.health_stats.get(&self.local_node_url) {
            stats.check_health();
        }
    }

    /// Get statistics for all RPCs
    pub fn get_stats(&self) -> RpcPoolStats {
        let mut rpc_stats = Vec::new();

        for endpoint in &self.endpoints {
            if let (Some(health), Some(latency)) = (
                self.health_stats.get(endpoint),
                self.latency_stats.get(endpoint),
            ) {
                rpc_stats.push(SingleRpcStats {
                    url: endpoint.clone(),
                    total_requests: health.total_requests.load(Ordering::Relaxed),
                    success_rate: health.get_success_rate(),
                    avg_latency_ms: latency.get_average_latency() as u64,
                    min_latency_ms: latency.get_min_latency(),
                    max_latency_ms: latency.get_max_latency(),
                    is_active: health.is_active.load(Ordering::Relaxed),
                });
            }
        }

        let fastest_rpc = self.get_fastest_rpc();
        let avg_latency = if !rpc_stats.is_empty() {
            let sum: u64 = rpc_stats.iter().map(|s| s.avg_latency_ms).sum();
            (sum / rpc_stats.len() as u64) as f64
        } else {
            0.0
        };

        RpcPoolStats {
            rpc_count: rpc_stats.len() as u64,
            active_rpc_count: rpc_stats.iter().filter(|s| s.is_active).count() as u64,
            fastest_rpc: fastest_rpc.clone(),
            avg_latency_ms: avg_latency,
            block_detection_latency: self.metrics.block_detection_latency.load(Ordering::Relaxed),
            rpc_stats,
        }
    }

    /// Log RPC statistics
    pub fn log_stats(&self) {
        let stats = self.get_stats();
        info!(
            "[RPC_STATS] rpc_count={} active={} fastest={} avg_latency={:.0}ms block_detection_latency={}ms",
            stats.rpc_count,
            stats.active_rpc_count,
            stats.fastest_rpc,
            stats.avg_latency_ms,
            stats.block_detection_latency
        );

        // Log individual RPC stats
        for rpc in &stats.rpc_stats {
            if rpc.total_requests > 0 {
                info!(
                    "[RPC_ENDPOINT] url={} requests={} success_rate={:.1}% avg_latency={}ms active={}",
                    rpc.url, rpc.total_requests, rpc.success_rate, rpc.avg_latency_ms, rpc.is_active
                );
            }
        }
    }
}

// ============================================================================
// METRICS
// ============================================================================

#[derive(Clone, Debug)]
pub struct RpcMetrics {
    pub block_detection_latency: Arc<AtomicU64>,
    pub fastest_block_latency: Arc<AtomicU64>,
    pub total_rpc_calls: Arc<AtomicU64>,
    pub successful_calls: Arc<AtomicU64>,
    pub failed_calls: Arc<AtomicU64>,
}

impl RpcMetrics {
    pub fn new() -> Self {
        Self {
            block_detection_latency: Arc::new(AtomicU64::new(0)),
            fastest_block_latency: Arc::new(AtomicU64::new(0)),
            total_rpc_calls: Arc::new(AtomicU64::new(0)),
            successful_calls: Arc::new(AtomicU64::new(0)),
            failed_calls: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn record_call_latency(&self, latency_ms: u64, success: bool) {
        self.total_rpc_calls.fetch_add(1, Ordering::Relaxed);
        if success {
            self.successful_calls.fetch_add(1, Ordering::Relaxed);
            self.fastest_block_latency.store(latency_ms, Ordering::Relaxed);
        } else {
            self.failed_calls.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn set_block_detection_latency(&self, latency_ms: u64) {
        self.block_detection_latency.store(latency_ms, Ordering::Relaxed);
    }
}

// ============================================================================
// STATISTICS STRUCTS
// ============================================================================

#[derive(Clone, Debug)]
pub struct SingleRpcStats {
    pub url: String,
    pub total_requests: u64,
    pub success_rate: f64,
    pub avg_latency_ms: u64,
    pub min_latency_ms: u64,
    pub max_latency_ms: u64,
    pub is_active: bool,
}

#[derive(Clone, Debug)]
pub struct RpcPoolStats {
    pub rpc_count: u64,
    pub active_rpc_count: u64,
    pub fastest_rpc: String,
    pub avg_latency_ms: f64,
    pub block_detection_latency: u64,
    pub rpc_stats: Vec<SingleRpcStats>,
}

// ============================================================================
// FANOUT EXECUTION (Parallel RPC Calls)
// ============================================================================

/// Execute getBlockByNumber on multiple RPCs in parallel, return first successful response
pub async fn get_block_fastest(
    pool: &RpcFanoutPool,
    _block_number: u64,
) -> Result<(String, String, u64), String> {
    let start = Instant::now();
    let mut futures = FuturesUnordered::new();

    // Queue all endpoint calls
    for endpoint in &pool.endpoints {
        if let Some(health) = pool.health_stats.get(endpoint) {
            if !health.is_active.load(Ordering::Relaxed) {
                continue; // Skip inactive endpoints
            }
        }

        let endpoint = endpoint.clone();

        futures.push(async move {
            let call_start = Instant::now();
            match call_rpc_get_block(&endpoint, 0).await {
                Ok(_block_data) => {
                    let latency_ms = call_start.elapsed().as_millis() as u64;
                    (Ok((endpoint.clone(), endpoint.clone(), latency_ms)), endpoint.clone(), latency_ms, true)
                }
                Err(e) => {
                    let latency_ms = call_start.elapsed().as_millis() as u64;
                    (Err(e), endpoint.clone(), latency_ms, false)
                }
            }
        });
    }

    // Also try local node with priority
    let local_endpoint = pool.local_node_url.clone();
    if let Some(health) = pool.health_stats.get(&local_endpoint) {
        if health.is_active.load(Ordering::Relaxed) {
            let call_start = Instant::now();
            match call_rpc_get_block(&local_endpoint, 0).await {
                Ok(_block_data) => {
                    let latency_ms = call_start.elapsed().as_millis() as u64;
                    info!(
                        "[RPC_LATENCY] url={} latency_ms={} block_number={}",
                        local_endpoint, latency_ms, 0
                    );

                    if let Some(stats) = pool.latency_stats.get(&local_endpoint) {
                        stats.record_latency(latency_ms);
                    }
                    if let Some(stats) = pool.health_stats.get(&local_endpoint) {
                        stats.record_success();
                    }

                    let total_latency = start.elapsed().as_millis() as u64;
                    pool.metrics.record_call_latency(total_latency, true);
                    pool.metrics.set_block_detection_latency(total_latency);

                    return Ok((String::new(), local_endpoint, latency_ms));
                }
                Err(_e) => {
                    let latency_ms = call_start.elapsed().as_millis() as u64;
                    if let Some(stats) = pool.health_stats.get(&local_endpoint) {
                        stats.record_failure(latency_ms > 2000);
                    }
                }
            }
        }
    }

    // Wait for first successful response
    while let Some((result, endpoint, latency_ms, success)) = futures.next().await {
        info!(
            "[RPC_LATENCY] url={} latency_ms={} block_number={} success={}",
            endpoint, latency_ms, 0, success
        );

        if let Some(stats) = pool.latency_stats.get(&endpoint) {
            stats.record_latency(latency_ms);
        }
        if let Some(stats) = pool.health_stats.get(&endpoint) {
            if success {
                stats.record_success();
            } else {
                stats.record_failure(latency_ms > 2000);
            }
        }

        if let Ok((block_data, endpoint, latency_ms)) = result {
            let total_latency = start.elapsed().as_millis() as u64;
            pool.metrics.record_call_latency(total_latency, true);
            pool.metrics.set_block_detection_latency(total_latency);

            info!(
                "[RPC_FASTEST] block_number={} fastest_rpc={} latency_ms={} total_latency_ms={}",
                0, endpoint, latency_ms, total_latency
            );

            return Ok((block_data, endpoint, latency_ms));
        }
    }

    // All calls failed
    pool.metrics.record_call_latency(start.elapsed().as_millis() as u64, false);
    Err("All RPC endpoints failed for getBlockByNumber".to_string())
}

// ============================================================================
// RPC CALL IMPLEMENTATIONS (Simplified for Alloy)
// ============================================================================

/// Placeholder implementation for getBlockByNumber
/// In production, integrate with actual alloy HTTP client
async fn call_rpc_get_block(rpc_url: &str, _block_number: u64) -> Result<String, String> {
    // TODO: Implement actual HTTP call to RPC endpoint
    // For now, return mock for testing infrastructure
    
    // Simulate network latency
    let latency_ms = ((rpc_url.len() % 50) + 20) as u64;
    tokio::time::sleep(std::time::Duration::from_millis(latency_ms)).await;
    
    // In production: use reqwest or alloy's HTTP client to call:
    // POST rpc_url
    // {"jsonrpc":"2.0","method":"eth_getBlockByNumber","params":["0x...",false],"id":1}
    
    Err("Block RPC not implemented - use mock data".to_string())
}

/// Get logs from specified RPC endpoint
pub async fn get_logs_fastest(
    pool: &RpcFanoutPool,
    from_block: u64,
    to_block: u64,
) -> Result<(Vec<String>, String, u64), String> {
    let start = Instant::now();
    let fastest_rpc = pool.get_fastest_rpc();

    let call_start = Instant::now();
    match call_rpc_get_logs(&fastest_rpc, from_block, to_block).await {
        Ok(logs) => {
            let latency_ms = call_start.elapsed().as_millis() as u64;
            info!(
                "[RPC_LATENCY] url={} latency_ms={} from_block={} to_block={}",
                fastest_rpc, latency_ms, from_block, to_block
            );

            if let Some(stats) = pool.latency_stats.get(&fastest_rpc) {
                stats.record_latency(latency_ms);
            }
            if let Some(stats) = pool.health_stats.get(&fastest_rpc) {
                stats.record_success();
            }

            let total_latency = start.elapsed().as_millis() as u64;
            pool.metrics.record_call_latency(total_latency, true);

            Ok((logs, fastest_rpc, latency_ms))
        }
        Err(e) => {
            let latency_ms = call_start.elapsed().as_millis() as u64;
            if let Some(stats) = pool.health_stats.get(&fastest_rpc) {
                stats.record_failure(latency_ms > 2000);
            }
            Err(e)
        }
    }
}

/// Execute eth_call on fastest RPC
pub async fn eth_call_fastest(
    pool: &RpcFanoutPool,
    to: Address,
    data: Vec<u8>,
) -> Result<(Vec<u8>, String, u64), String> {
    let start = Instant::now();
    let fastest_rpc = pool.get_fastest_rpc();

    let call_start = Instant::now();
    match call_rpc_eth_call(&fastest_rpc, to, data).await {
        Ok(result) => {
            let latency_ms = call_start.elapsed().as_millis() as u64;
            info!(
                "[RPC_LATENCY] url={} latency_ms={} method=eth_call to={}",
                fastest_rpc, latency_ms, to
            );

            if let Some(stats) = pool.latency_stats.get(&fastest_rpc) {
                stats.record_latency(latency_ms);
            }
            if let Some(stats) = pool.health_stats.get(&fastest_rpc) {
                stats.record_success();
            }

            let total_latency = start.elapsed().as_millis() as u64;
            pool.metrics.record_call_latency(total_latency, true);

            Ok((result, fastest_rpc, latency_ms))
        }
        Err(e) => {
            let latency_ms = call_start.elapsed().as_millis() as u64;
            if let Some(stats) = pool.health_stats.get(&fastest_rpc) {
                stats.record_failure(latency_ms > 2000);
            }
            Err(e)
        }
    }
}

async fn call_rpc_get_logs(
    rpc_url: &str,
    _from_block: u64,
    _to_block: u64,
) -> Result<Vec<String>, String> {
    // Simulate RPC call with varied latency
    let latency_ms = ((rpc_url.len() % 80) + 30) as u64;
    tokio::time::sleep(std::time::Duration::from_millis(latency_ms)).await;
    
    // TODO: Implement actual JSON-RPC call to eth_getLogs
    Ok(vec![])
}

async fn call_rpc_eth_call(
    rpc_url: &str,
    _to: Address,
    _data: Vec<u8>,
) -> Result<Vec<u8>, String> {
    // Simulate RPC call with varied latency
    let latency_ms = ((rpc_url.len() % 60) + 20) as u64;
    tokio::time::sleep(std::time::Duration::from_millis(latency_ms)).await;
    
    // TODO: Implement actual JSON-RPC call to eth_call
    Ok(vec![])
}
