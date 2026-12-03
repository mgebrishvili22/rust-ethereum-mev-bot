//! Multi-Builder Orchestrator — Parallel bundle submission across all builders
//!
//! This is the CORE component that replaces the old relay-based submission.
//!
//! Architecture:
//! ┌─────────────────────────────────────────────────────┐
//! │              MultiBuilderSubmitter                   │
//! │                                                     │
//! │  ┌─────────┐  ┌──────────┐  ┌──────────┐           │
//! │  │ Titan   │  │ Flashbots│  │ Beaver   │  ...      │
//! │  │ (48%bs) │  │ (33%bs)  │  │ (14%bs)  │           │
//! │  └────┬────┘  └────┬─────┘  └────┬─────┘           │
//! │       │             │             │                  │
//! │       └─────────────┼─────────────┘                  │
//! │                     │                                │
//! │            tokio::join_all(parallel)                 │
//! │                     │                                │
//! │            ┌────────┴────────┐                       │
//! │            │ MultiBuilderResult │                    │
//! │            └─────────────────┘                       │
//! └─────────────────────────────────────────────────────┘
//!
//! Features:
//! - Parallel submission to ALL healthy builders simultaneously
//! - Per-builder latency tracking with EWMA
//! - Circuit breaker for failed builders
//! - Dual submission: eth_sendBundle + mev_sendBundle (MEV-Share)
//! - Multi-block targeting (block N and N+1)
//! - Latency report logging every N blocks

use anyhow::Result;
use alloy::signers::local::PrivateKeySigner;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use super::builder_client::BuilderClient;
use super::connection_pool::{ConnectionPool, ConnectionPoolConfig};
use super::latency_tracker::{LatencyTracker, LatencyTrackerConfig};
use super::types::*;

/// Default builder endpoints (2026 production configuration - Optimized for Latency)
pub fn default_builder_endpoints() -> Vec<BuilderEndpoint> {
    vec![
        // Titan — major builder, very fast (~30%)
        BuilderEndpoint::new("Titan", "https://rpc.titanrelay.xyz")
            .with_block_share(30.0)
            .with_timeout(2000),
        // beaverbuild — top-tier builder, fastest in test (~30%)
        BuilderEndpoint::new("beaverbuild", "https://builder.beaverbuild.org")
            .with_block_share(30.0)
            .with_timeout(2000),
        // bloXroute — reliable and fast relay (~15%)
        BuilderEndpoint::new("bloXroute", "https://bloxroute.max-profit.blxrbdn.com")
            .with_block_share(15.0)
            .with_timeout(3000),
        // Lightspeed — reliable builder (~10%)
        BuilderEndpoint::new("Lightspeed", "https://rpc.lightspeedbuilder.info")
            .with_block_share(10.0)
            .with_timeout(3000),
        // Aestus — stable relay (~10%)
        BuilderEndpoint::new("Aestus", "https://aestus.live")
            .with_block_share(10.0)
            .with_timeout(3000),
        // Agnostic-relay — functional fallback (~5%)
        BuilderEndpoint::new("Agnostic", "https://agnostic-relay.net")
            .with_block_share(5.0)
            .with_timeout(3000),
    ]
}

/// Configuration for the multi-builder submitter
#[derive(Debug, Clone)]
pub struct MultiBuilderConfig {
    /// Builder endpoints
    pub builders: Vec<BuilderEndpoint>,
    /// Connection pool config
    pub pool_config: ConnectionPoolConfig,
    /// Latency tracker config
    pub latency_config: LatencyTrackerConfig,
    /// Whether to submit to block N+1 as well
    pub multi_block: bool,
    /// Whether to submit via mev_sendBundle to MEV-Share capable builders
    pub use_mev_share: bool,
    /// Log latency report every N submissions
    pub report_interval: u64,
    /// Trusted builder names for Flashbots routing (builders param)
    pub trusted_builder_names: Vec<String>,
}

impl Default for MultiBuilderConfig {
    fn default() -> Self {
        Self {
            builders: default_builder_endpoints(),
            pool_config: ConnectionPoolConfig::default(),
            latency_config: LatencyTrackerConfig::default(),
            multi_block: true,
            use_mev_share: true,
            report_interval: 50,
            trusted_builder_names: vec![
                "flashbots".to_string(),
                "beaverbuild.org".to_string(),
                "Titan".to_string(),
                "BuilderNet".to_string(),
                "bloXroute".to_string(),
                "Lightspeed".to_string(),
            ],
        }
    }
}

/// Multi-builder bundle submitter
/// Thread-safe, shareable across tasks via Arc
pub struct MultiBuilderSubmitter {
    /// Builder client (handles signing + HTTP)
    client: BuilderClient,
    /// Connection pool
    pool: Arc<ConnectionPool>,
    /// Latency tracker
    latency: Arc<LatencyTracker>,
    /// Configuration
    config: MultiBuilderConfig,
    /// Total bundles submitted
    total_submissions: AtomicU64,
    /// Total acceptances
    total_accepted: AtomicU64,
    /// FIX BUG14: Pre-parsed signer for cloning into parallel tasks
    /// Avoids re-parsing the private key string on every spawned submission.
    cached_signer: PrivateKeySigner,
    /// Builder diagnostics tracker
    diagnostics: super::builder_diagnostics::BuilderDiagnostics,
}

impl MultiBuilderSubmitter {
    /// Create a new multi-builder submitter
    pub async fn new(config: MultiBuilderConfig, signer_key: &str) -> Result<Self> {
        // Create connection pool
        let pool = Arc::new(ConnectionPool::new(config.pool_config.clone()));

        // Create latency tracker
        let latency = Arc::new(LatencyTracker::new(config.latency_config.clone()));

        // Register all builders
        for builder in &config.builders {
            pool.register(builder.clone()).await;
            latency.register_builder(&builder.name).await;
        }

        // Create builder client using from_key (stores key for parallel cloning)
        let signer: PrivateKeySigner = signer_key.parse()
            .map_err(|e| anyhow::anyhow!("Failed to parse signer key: {}", e))?;
        let client = BuilderClient::from_signer(pool.clone(), latency.clone(), signer.clone());

        info!(
            "[MULTI-BUILDER] Initialized with {} builders",
            config.builders.len()
        );

        Ok(Self {
            client,
            pool,
            latency,
            config,
            total_submissions: AtomicU64::new(0),
            total_accepted: AtomicU64::new(0),
            cached_signer: signer,
            diagnostics: super::builder_diagnostics::BuilderDiagnostics::new(),
        })
    }

    /// Warm up all builder connections (call once at startup)
    pub async fn warmup(&self) {
        info!("[MULTI-BUILDER] Warming up builder connections...");
        self.pool.warmup_all().await;
        info!("[MULTI-BUILDER] {}", self.pool.status_summary().await);
    }

    /// Submit a bundle to ALL healthy builders simultaneously
    ///
    /// This is the main entry point for bundle submission.
    /// Returns aggregated results from all builders.
    pub async fn submit_bundle(&self, bundle: &RelayBundle) -> MultiBuilderResult {
        let wall_start = Instant::now();
        let submission_id = self.total_submissions.fetch_add(1, Ordering::Relaxed) + 1;

        // Get all enabled builders
        let builders = self.pool.get_enabled_builders().await;

        // Filter by latency tracker (skip circuit-broken builders)
        let mut available_builders: Vec<(String, BuilderEndpoint)> = Vec::new();
        for (name, _, endpoint) in &builders {
            if self.latency.is_available(name).await {
                available_builders.push((name.clone(), endpoint.clone()));
            } else {
                debug!(
                    "[MULTI-BUILDER] Skipping {} (circuit broken)",
                    name
                );
            }
        }

        if available_builders.is_empty() {
            warn!("[MULTI-BUILDER] No healthy builders available!");
            return MultiBuilderResult::from_results(vec![], wall_start.elapsed());
        }

        info!(
            "[MULTI-BUILDER] #{}: Submitting to {} builders for block 0x{:x}",
            submission_id,
            available_builders.len(),
            bundle.target_block
        );

        // Build futures for parallel submission
        let mut futures = Vec::new();

        for (name, endpoint) in &available_builders {
            // 1. eth_sendBundle to this builder (block N)
            let name_n = name.clone();
            let bundle_n = bundle.clone();
            let pool_c = self.pool.clone();
            let lat_c = self.latency.clone();
            // FIX BUG14: Clone pre-parsed signer instead of re-parsing key string per task
            let signer_c = self.cached_signer.clone();
            futures.push(tokio::spawn(async move {
                let client = BuilderClient::from_signer(pool_c, lat_c, signer_c);
                client.send_bundle(&name_n, &bundle_n).await
            }));

            // 2. Multi-block: also submit for block N+1
            if self.config.multi_block {
                let name_n1 = name.clone();
                let mut bundle_n1 = bundle.clone();
                bundle_n1.target_block += 1;
                let pool_c = self.pool.clone();
                let lat_c = self.latency.clone();
                let signer_c = self.cached_signer.clone();
                futures.push(tokio::spawn(async move {
                    let client = BuilderClient::from_signer(pool_c, lat_c, signer_c);
                    client.send_bundle(&name_n1, &bundle_n1).await
                }));
            }

            // 3. MEV-Share (mev_sendBundle) for MEV-Share capable builders
            if self.config.use_mev_share && endpoint.supports_mev_share {
                let name_ms = name.clone();
                let bundle_ms = bundle.clone();
                let pool_c = self.pool.clone();
                let lat_c = self.latency.clone();
                let signer_c = self.cached_signer.clone();
                futures.push(tokio::spawn(async move {
                    let client = BuilderClient::from_signer(pool_c, lat_c, signer_c);
                    client.send_mev_share_bundle(&name_ms, &bundle_ms).await
                }));
            }
        }

        let total_requests = futures.len();

        // FIX AUDIT-R1: Collect results as they arrive using JoinSet instead of join_all.
        // Previously, if ONE builder hung past 3s, join_all timeout discarded ALL results —
        // including responses from fast builders that already succeed. Now we collect
        // partial results up to the deadline.
        let mut join_set = tokio::task::JoinSet::new();
        for f in futures {
            // Wrap each spawned JoinHandle in the JoinSet
            join_set.spawn(async move { f.await });
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut results: Vec<BuilderSubmissionResult> = Vec::with_capacity(total_requests);
        loop {
            match tokio::time::timeout_at(deadline, join_set.join_next()).await {
                Ok(Some(Ok(Ok(result)))) => {
                    results.push(result);
                }
                Ok(Some(Ok(Err(_join_err)))) => {
                    // Spawned task panicked — skip
                }
                Ok(Some(Err(_join_err))) => {
                    // JoinSet task panicked — skip
                }
                Ok(None) => {
                    // All futures completed before deadline
                    break;
                }
                Err(_elapsed) => {
                    // Deadline reached — keep whatever results we collected so far
                    let remaining = join_set.len();
                    if remaining > 0 {
                        warn!("[MULTI-BUILDER] #{}: DEADLINE (3s) — {} builders still pending, collected {} results",
                            submission_id, remaining, results.len());
                    }
                    join_set.abort_all();
                    break;
                }
            }
        }

        let wall_time = wall_start.elapsed();
        let multi_result = MultiBuilderResult::from_results(results, wall_time);

        // Update stats
        if multi_result.any_accepted() {
            self.total_accepted.fetch_add(1, Ordering::Relaxed);
        }

        // Log results
        let accepted_names: Vec<String> = multi_result
            .results
            .iter()
            .filter(|r| r.accepted)
            .map(|r| format!("{}({:.0}ms)", r.builder, r.latency.as_secs_f64() * 1000.0))
            .collect();

        let rejected_names: Vec<String> = multi_result
            .results
            .iter()
            .filter(|r| !r.accepted)
            .map(|r| {
                format!(
                    "{}({})",
                    r.builder,
                    r.error.as_deref().unwrap_or("?")[..r.error.as_deref().unwrap_or("?").len().min(40)].to_string()
                )
            })
            .collect();

        info!(
            "[MULTI-BUILDER] #{}: {}/{} accepted in {:.0}ms | fastest={} | OK=[{}] | FAIL=[{}]",
            submission_id,
            multi_result.accepted_count,
            total_requests,
            wall_time.as_secs_f64() * 1000.0,
            multi_result
                .fastest_builder
                .as_deref()
                .unwrap_or("none"),
            accepted_names.join(", "),
            rejected_names.join(", "),
        );

        // Record diagnostics for each builder result
        for result in &multi_result.results {
            let rejection_reason = if result.accepted {
                None
            } else {
                result.error.as_ref().map(|e| super::builder_diagnostics::BuilderRejectionReason::classify(e))
            };
            
            let attempt = super::builder_diagnostics::BuilderSubmissionAttempt {
                builder_name: result.builder.clone(),
                builder_url: result.url.clone(),
                target_block: bundle.target_block,
                submitted_at_secs: result.submitted_at.elapsed().as_secs(),
                accepted: result.accepted,
                bundle_hash: result.bundle_hash.clone(),
                error: result.error.clone(),
                rejection_reason,
                latency_ms: result.latency.as_millis() as u64,
            };
            
            self.diagnostics.record_submission(attempt).await;
        }

        // Periodic latency report
        if submission_id % self.config.report_interval == 0 {
            self.latency.log_report().await;
        }

        multi_result
    }



    /// Get latency stats for all builders
    pub async fn get_latency_stats(&self) -> Vec<BuilderLatencyStats> {
        self.latency.get_all_stats().await
    }

    /// Get list of healthy builders (fastest first)
    pub async fn get_healthy_builders(&self) -> Vec<String> {
        self.latency.get_healthy_builders().await
    }

    /// Get overall submission stats
    pub fn submission_stats(&self) -> (u64, u64) {
        (
            self.total_submissions.load(Ordering::Relaxed),
            self.total_accepted.load(Ordering::Relaxed),
        )
    }

    /// Log full latency report
    pub async fn log_latency_report(&self) {
        self.latency.log_report().await;
    }

    /// Get reference to diagnostics tracker
    pub fn diagnostics(&self) -> &super::builder_diagnostics::BuilderDiagnostics {
        &self.diagnostics
    }

    /// Get builder diagnostics summary
    pub async fn get_diagnostics_summary(&self) -> super::builder_diagnostics::BuilderDiagnosticsSummary {
        self.diagnostics.get_summary().await
    }

    /// Log current diagnostics summary (for debugging)
    pub async fn log_diagnostics(&self) {
        let summary = self.diagnostics.get_summary().await;
        info!(
            "[BUILDER-DIAGNOSTICS] submissions={} accepted={} rejected={} rate={:.1}%",
            summary.total_submissions,
            summary.total_accepted,
            summary.total_rejected,
            summary.acceptance_rate
        );
        for stats in &summary.builder_stats {
            if stats.total_submitted > 0 {
                info!(
                    "  {}: submitted={} accepted={} rejected={} | technical={} sim_fail={} sig_err={} mev_low={}",
                    stats.builder_name,
                    stats.total_submitted,
                    stats.total_accepted,
                    stats.total_rejected,
                    stats.technical_errors,
                    stats.simulation_failures,
                    stats.signature_errors,
                    stats.mev_too_low
                );
            }
        }
    }

    /// Get reference to the latency tracker (for external monitoring)
    pub fn latency_tracker(&self) -> &Arc<LatencyTracker> {
        &self.latency
    }
    
    /// Get reference to the connection pool
    pub fn connection_pool(&self) -> &Arc<ConnectionPool> {
        &self.pool
    }
}
