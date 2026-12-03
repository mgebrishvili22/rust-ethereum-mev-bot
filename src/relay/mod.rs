//! Relay Module — Low-latency builder communication layer
//!
//! This module replaces high-latency public P2P block propagation with
//! direct persistent connections to block builders.
//!
//! Architecture Overview:
//! ┌──────────────────────────────────────────────────────────────────┐
//! │                        relay module                              │
//! │                                                                  │
//! │  ┌──────────────────┐   ┌──────────────────┐                    │
//! │  │  ConnectionPool  │   │  LatencyTracker   │                    │
//! │  │  (TLS reuse,     │   │  (EWMA, p50/p95,  │                    │
//! │  │   keep-alive,    │   │   circuit-break)  │                    │
//! │  │   TCP_NODELAY)   │   │                    │                    │
//! │  └────────┬─────────┘   └────────┬───────────┘                    │
//! │           │                      │                                │
//! │  ┌────────┴──────────────────────┴───────────┐                    │
//! │  │            BuilderClient                   │                    │
//! │  │  (EIP-191 signing, eth_sendBundle,         │                    │
//! │  │   mev_sendBundle, per-builder HTTP)        │                    │
//! │  └────────────────────┬───────────────────────┘                    │
//! │                       │                                           │
//! │  ┌────────────────────┴───────────────────────┐                    │
//! │  │         MultiBuilderSubmitter               │                    │
//! │  │  (parallel submission, multi-block,         │                    │
//! │  │   failover, latency reporting)              │                    │
//! │  └────────────────────────────────────────────┘                    │
//! │                                                                    │
//! │  ┌────────────────────────────────────────────┐                    │
//! │  │            RelayFeed (WS/SSE)               │                    │
//! │  │  (MEV-Share hints, private tx signals,      │                    │
//! │  │   auto-reconnect, heartbeat monitoring)     │                    │
//! │  └────────────────────────────────────────────┘                    │
//! └──────────────────────────────────────────────────────────────────┘
//!
//! Usage:
//! ```rust
//! // 1. Create config (or load from env)
//! let config = MultiBuilderConfig::default();
//!
//! // 2. Initialize the submitter
//! let submitter = MultiBuilderSubmitter::new(config, &signer_key).await?;
//!
//! // 3. Warm up connections (TLS handshake happens here, not at bundle time)
//! submitter.warmup().await;
//!
//! // 4. Submit bundles (parallel, persistent connections)
//! let result = submitter.submit_bundle(&bundle).await;
//! ```

pub mod types;
pub mod connection_pool;
pub mod latency_tracker;
pub mod builder_client;
pub mod multi_builder;
pub mod ws_feed;
pub mod builder_diagnostics;

// Re-exports for convenience
pub use types::{
    BuilderEndpoint, RelayBundle, BundlePrivacy,
    MultiBuilderResult, BuilderSubmissionResult,
    BuilderHealth, BuilderLatencyStats,
};
pub use connection_pool::{ConnectionPool, ConnectionPoolConfig};
pub use latency_tracker::{LatencyTracker, LatencyTrackerConfig};
pub use builder_client::BuilderClient;
pub use multi_builder::{MultiBuilderSubmitter, MultiBuilderConfig, default_builder_endpoints};
pub use ws_feed::{RelayFeed, RelayFeedConfig, RelayFeedEvent, start_mev_share_feed};
pub use builder_diagnostics::{
    BuilderDiagnostics, BuilderRejectionReason, BuilderDiagnosticsSummary,
    BuilderSubmissionAttempt, BuilderStats, BuilderStatsSnapshot,
};
