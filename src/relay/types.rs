//! Relay Types — Shared data structures for builder/relay communication
//!
//! Production-grade types for MEV bundle submission across multiple builders.

use alloy::primitives::{Address, Bytes, TxHash, B256};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

// ============================================================================
// Builder Configuration
// ============================================================================

/// A block builder endpoint with metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuilderEndpoint {
    /// Human-readable name (e.g., "Titan", "Flashbots")
    pub name: String,
    /// RPC URL for eth_sendBundle
    pub url: String,
    /// Whether this builder supports mev_sendBundle (MEV-Share protocol)
    pub supports_mev_share: bool,
    /// Whether to use X-Flashbots-Signature header
    pub requires_signature: bool,
    /// Expected block share percentage (for prioritization)
    pub block_share_pct: f64,
    /// Custom timeout override (None = use global default)
    pub timeout_ms: Option<u64>,
    /// Whether this builder is currently enabled
    pub enabled: bool,
}

impl BuilderEndpoint {
    pub fn new(name: &str, url: &str) -> Self {
        Self {
            name: name.to_string(),
            url: url.to_string(),
            supports_mev_share: false,
            requires_signature: true,
            block_share_pct: 0.0,
            timeout_ms: None,
            enabled: true,
        }
    }

    pub fn with_block_share(mut self, pct: f64) -> Self {
        self.block_share_pct = pct;
        self
    }

    pub fn with_mev_share(mut self) -> Self {
        self.supports_mev_share = true;
        self
    }

    pub fn with_timeout(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }
}

// ============================================================================
// Bundle Submission Types
// ============================================================================

/// Bundle ready for submission to builders
#[derive(Debug, Clone)]
pub struct RelayBundle {
    /// Signed raw transactions (hex-encoded with 0x prefix)
    pub transactions: Vec<String>,
    /// Target block number
    pub target_block: u64,
    /// Optional: also target next block (block+1)
    pub target_next_block: bool,
    /// Minimum timestamp (optional)
    pub min_timestamp: Option<u64>,
    /// Maximum timestamp (optional)
    pub max_timestamp: Option<u64>,
    /// Transaction hashes that are allowed to revert
    pub reverting_tx_hashes: Vec<String>,
    /// Builder hint about expected bribe
    pub expected_profit_wei: Option<u128>,
    /// UUID for bundle replacement
    pub replacement_uuid: Option<String>,
    /// Privacy preferences for MEV-Share
    pub privacy: Option<BundlePrivacy>,
}

/// Privacy settings for MEV-Share bundles
#[derive(Debug, Clone)]
pub struct BundlePrivacy {
    /// Which builders to route to
    pub builders: Vec<String>,
    /// What hints to reveal (e.g., "calldata", "logs", "contract_address")
    pub hints: Vec<String>,
}

// ============================================================================
// Submission Results
// ============================================================================

/// Result from a single builder submission
#[derive(Debug, Clone)]
pub struct BuilderSubmissionResult {
    /// Builder name
    pub builder: String,
    /// Builder URL
    pub url: String,
    /// Whether the submission was accepted
    pub accepted: bool,
    /// Bundle hash (if accepted)
    pub bundle_hash: Option<String>,
    /// Error message (if rejected)
    pub error: Option<String>,
    /// Round-trip latency
    pub latency: Duration,
    /// Timestamp of submission
    pub submitted_at: Instant,
}

/// Aggregated result from multi-builder submission
#[derive(Debug, Clone)]
pub struct MultiBuilderResult {
    /// Individual builder results
    pub results: Vec<BuilderSubmissionResult>,
    /// How many builders accepted
    pub accepted_count: usize,
    /// Total builders attempted
    pub total_attempted: usize,
    /// Fastest accepting builder
    pub fastest_builder: Option<String>,
    /// Fastest round-trip latency
    pub fastest_latency: Duration,
    /// Total wall-clock time for parallel submission
    pub total_wall_time: Duration,
}

impl MultiBuilderResult {
    pub fn from_results(results: Vec<BuilderSubmissionResult>, wall_time: Duration) -> Self {
        let accepted_count = results.iter().filter(|r| r.accepted).count();
        let total_attempted = results.len();

        let (fastest_builder, fastest_latency) = results
            .iter()
            .filter(|r| r.accepted)
            .min_by_key(|r| r.latency)
            .map(|r| (Some(r.builder.clone()), r.latency))
            .unwrap_or((None, Duration::ZERO));

        Self {
            results,
            accepted_count,
            total_attempted,
            fastest_builder,
            fastest_latency,
            total_wall_time: wall_time,
        }
    }

    /// Whether at least one builder accepted
    pub fn any_accepted(&self) -> bool {
        self.accepted_count > 0
    }
}

// ============================================================================
// JSON-RPC Types (for builder communication)
// ============================================================================

#[derive(Debug, Serialize)]
pub struct JsonRpcRequest<T: Serialize> {
    pub jsonrpc: String,
    pub method: String,
    pub params: Vec<T>,
    pub id: u64,
}

impl<T: Serialize> JsonRpcRequest<T> {
    pub fn new(method: &str, params: Vec<T>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            method: method.to_string(),
            params,
            id: 1,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: u64,
    pub result: Option<serde_json::Value>,
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<serde_json::Value>,
}

// ============================================================================
// eth_sendBundle Parameters
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct EthSendBundleParams {
    pub txs: Vec<String>,
    #[serde(rename = "blockNumber")]
    pub block_number: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "minTimestamp")]
    pub min_timestamp: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "maxTimestamp")]
    pub max_timestamp: Option<u64>,
    #[serde(rename = "revertingTxHashes")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reverting_tx_hashes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builders: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "replacementUuid")]
    pub replacement_uuid: Option<String>,
}

// ============================================================================
// mev_sendBundle Parameters (MEV-Share / Matchmaker)
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct MevSendBundleParams {
    pub version: String,
    pub inclusion: MevShareInclusion,
    pub body: Vec<MevShareBody>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privacy: Option<MevSharePrivacyParams>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validity: Option<MevShareValidity>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MevShareInclusion {
    pub block: String,
    #[serde(rename = "maxBlock")]
    pub max_block: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum MevShareBody {
    Tx {
        tx: String,
        #[serde(rename = "canRevert")]
        can_revert: bool,
    },
    Hash {
        hash: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct MevSharePrivacyParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builders: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hints: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MevShareValidity {
    #[serde(rename = "refundConfig")]
    pub refund_config: Vec<RefundConfig>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RefundConfig {
    pub address: String,
    pub percent: u16,
}

// ============================================================================
// MEV-Share Event Stream Types
// ============================================================================

/// Event received from MEV-Share SSE stream
#[derive(Debug, Clone, Deserialize)]
pub struct MevShareEvent {
    /// Transaction hash
    pub hash: TxHash,
    /// Block number range
    #[serde(default)]
    pub logs: Option<Vec<MevShareLog>>,
    /// Transaction hints
    #[serde(default)]
    pub txs: Option<Vec<MevShareTxHint>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MevShareLog {
    pub address: Address,
    pub topics: Vec<B256>,
    pub data: Option<Bytes>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MevShareTxHint {
    pub to: Option<Address>,
    #[serde(rename = "functionSelector")]
    pub function_selector: Option<String>,
    #[serde(rename = "callData")]
    pub calldata: Option<String>,
}

// ============================================================================
// Health & Metrics
// ============================================================================

/// Health status of a builder
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BuilderHealth {
    /// Builder is healthy (responding, accepting bundles)
    Healthy,
    /// Builder is degraded (high latency or occasional errors)
    Degraded,
    /// Builder is unhealthy (not responding or consistently rejecting)
    Unhealthy,
    /// Builder is circuit-broken (temporarily disabled)
    CircuitBroken,
}

/// Latency statistics for a builder
#[derive(Debug, Clone)]
pub struct BuilderLatencyStats {
    pub builder_name: String,
    pub avg_latency_ms: f64,
    pub p50_latency_ms: f64,
    pub p95_latency_ms: f64,
    pub p99_latency_ms: f64,
    pub min_latency_ms: f64,
    pub max_latency_ms: f64,
    pub sample_count: u64,
    pub success_rate: f64,
    pub health: BuilderHealth,
    pub last_success: Option<Instant>,
    pub last_failure: Option<Instant>,
}
