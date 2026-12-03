use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Builder rejection reason classification
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum BuilderRejectionReason {
    /// Technical failure (network, timeout, etc)
    Technical(String),
    /// Bundle rejected by builder simulation
    SimulationFailed(String),
    /// Bundle reverted on-chain
    Reverted(String),
    /// Invalid bundle format
    InvalidFormat(String),
    /// Bundle expired (too late for target block)
    BundleExpired,
    /// Builder capacity full
    CapacityFull,
    /// Signature validation failed
    SignatureInvalid(String),
    /// Bundle too small (below minimum gas)
    BundleTooSmall,
    /// Bundle gas price too low
    GasPriceTooLow,
    /// Bundle MEV too low (not profitable for builder)
    MevTooLow(String),
    /// Unknown error
    Unknown(String),
}

impl BuilderRejectionReason {
    pub fn classify(error_msg: &str) -> Self {
        let lower = error_msg.to_lowercase();
        
        // Technical errors
        if lower.contains("transport=") || lower.contains("timeout") || lower.contains("connection") {
            return BuilderRejectionReason::Technical(error_msg.to_string());
        }
        if lower.contains("http_status") || lower.contains("connection refused") {
            return BuilderRejectionReason::Technical(error_msg.to_string());
        }
        
        // Signature errors
        if lower.contains("invalid signature") || lower.contains("signature") && lower.contains("invalid") {
            return BuilderRejectionReason::SignatureInvalid(error_msg.to_string());
        }
        
        // Simulation errors
        if lower.contains("simulation") || lower.contains("simulate") {
            return BuilderRejectionReason::SimulationFailed(error_msg.to_string());
        }
        if lower.contains("revert") || lower.contains("execution reverted") {
            return BuilderRejectionReason::Reverted(error_msg.to_string());
        }
        
        // Bundle format
        if lower.contains("invalid") && lower.contains("format") {
            return BuilderRejectionReason::InvalidFormat(error_msg.to_string());
        }
        
        // Bundle expired
        if lower.contains("expired") || lower.contains("too late") || lower.contains("block number") {
            return BuilderRejectionReason::BundleExpired;
        }
        
        // Capacity
        if lower.contains("capacity") || lower.contains("full") || lower.contains("queue") {
            return BuilderRejectionReason::CapacityFull;
        }
        
        // Gas price
        if lower.contains("gas") && (lower.contains("too low") || lower.contains("insufficient")) {
            return BuilderRejectionReason::GasPriceTooLow;
        }
        
        // MEV/Profitability
        if lower.contains("mev") || lower.contains("profit") || lower.contains("not profitable") {
            return BuilderRejectionReason::MevTooLow(error_msg.to_string());
        }
        
        // Bundle too small
        if lower.contains("too small") || lower.contains("minimum gas") {
            return BuilderRejectionReason::BundleTooSmall;
        }
        
        BuilderRejectionReason::Unknown(error_msg.to_string())
    }
    
    pub fn is_recoverable(&self) -> bool {
        match self {
            BuilderRejectionReason::Technical(_) => true,
            BuilderRejectionReason::BundleExpired => false,
            BuilderRejectionReason::CapacityFull => true,
            BuilderRejectionReason::MevTooLow(_) => false, // Would need higher bribe
            BuilderRejectionReason::GasPriceTooLow => false,
            BuilderRejectionReason::SignatureInvalid(_) => false, // Fix needed
            BuilderRejectionReason::SimulationFailed(_) => false,
            BuilderRejectionReason::Reverted(_) => false,
            BuilderRejectionReason::InvalidFormat(_) => false,
            BuilderRejectionReason::BundleTooSmall => false,
            BuilderRejectionReason::Unknown(_) => true,
        }
    }
}

/// Single builder submission result
#[derive(Debug, Clone)]
pub struct BuilderSubmissionAttempt {
    pub builder_name: String,
    pub builder_url: String,
    pub target_block: u64,
    pub submitted_at_secs: u64,  // Serialized version of Instant
    pub accepted: bool,
    pub bundle_hash: Option<String>,
    pub error: Option<String>,
    pub rejection_reason: Option<BuilderRejectionReason>,
    pub latency_ms: u64,
}

/// Aggregated statistics for a builder
#[derive(Debug, Clone, Default)]
pub struct BuilderStats {
    pub total_submitted: AtomicU64,
    pub total_accepted: AtomicU64,
    pub total_rejected: AtomicU64,
    pub technical_errors: AtomicU64,
    pub simulation_failures: AtomicU64,
    pub reverts: AtomicU64,
    pub signature_errors: AtomicU64,
    pub expired: AtomicU64,
    pub capacity_full: AtomicU64,
    pub mev_too_low: AtomicU64,
    pub gas_too_low: AtomicU64,
    pub unknown_errors: AtomicU64,
}

impl BuilderStats {
    pub fn record_submission(&self, accepted: bool, reason: &Option<BuilderRejectionReason>) {
        self.total_submitted.fetch_add(1, Ordering::Relaxed);
        if accepted {
            self.total_accepted.fetch_add(1, Ordering::Relaxed);
        } else {
            self.total_rejected.fetch_add(1, Ordering::Relaxed);
            if let Some(r) = reason {
                match r {
                    BuilderRejectionReason::Technical(_) => self.technical_errors.fetch_add(1, Ordering::Relaxed),
                    BuilderRejectionReason::SimulationFailed(_) => self.simulation_failures.fetch_add(1, Ordering::Relaxed),
                    BuilderRejectionReason::Reverted(_) => self.reverts.fetch_add(1, Ordering::Relaxed),
                    BuilderRejectionReason::SignatureInvalid(_) => self.signature_errors.fetch_add(1, Ordering::Relaxed),
                    BuilderRejectionReason::BundleExpired => self.expired.fetch_add(1, Ordering::Relaxed),
                    BuilderRejectionReason::CapacityFull => self.capacity_full.fetch_add(1, Ordering::Relaxed),
                    BuilderRejectionReason::MevTooLow(_) => self.mev_too_low.fetch_add(1, Ordering::Relaxed),
                    BuilderRejectionReason::GasPriceTooLow => self.gas_too_low.fetch_add(1, Ordering::Relaxed),
                    _ => self.unknown_errors.fetch_add(1, Ordering::Relaxed),
                }
            }
        }
    }
}

/// Global builder diagnostics tracker
pub struct BuilderDiagnostics {
    submissions: RwLock<Vec<BuilderSubmissionAttempt>>,
    builder_stats: RwLock<HashMap<String, Arc<BuilderStats>>>,
    total_bundles: AtomicU64,
    total_accepted: AtomicU64,
    total_rejected: AtomicU64,
}

impl BuilderDiagnostics {
    pub fn new() -> Self {
        Self {
            submissions: RwLock::new(Vec::new()),
            builder_stats: RwLock::new(HashMap::new()),
            total_bundles: AtomicU64::new(0),
            total_accepted: AtomicU64::new(0),
            total_rejected: AtomicU64::new(0),
        }
    }
    
    pub async fn record_submission(&self, attempt: BuilderSubmissionAttempt) {
        let accepted = attempt.accepted;
        let reason = attempt.rejection_reason.clone();
        
        // Update totals
        self.total_bundles.fetch_add(1, Ordering::Relaxed);
        if accepted {
            self.total_accepted.fetch_add(1, Ordering::Relaxed);
        } else {
            self.total_rejected.fetch_add(1, Ordering::Relaxed);
        }
        
        // Update builder-specific stats
        let stats = {
            let mut stats_map = self.builder_stats.write().await;
            stats_map.entry(attempt.builder_name.clone())
                .or_insert_with(|| Arc::new(BuilderStats::default()))
                .clone()
        };
        stats.record_submission(accepted, &reason);
        
        // Store submission
        let mut submissions = self.submissions.write().await;
        submissions.push(attempt);
        
        // Keep only last 1000
        if submissions.len() > 1000 {
            submissions.drain(0..500);
        }
    }
    
    pub async fn get_summary(&self) -> BuilderDiagnosticsSummary {
        let total = self.total_bundles.load(Ordering::Relaxed);
        let accepted = self.total_accepted.load(Ordering::Relaxed);
        let rejected = self.total_rejected.load(Ordering::Relaxed);
        
        let builder_stats = {
            let stats_map = self.builder_stats.read().await;
            stats_map.iter().map(|(name, stats)| {
                BuilderStatsSnapshot {
                    builder_name: name.clone(),
                    total_submitted: stats.total_submitted.load(Ordering::Relaxed),
                    total_accepted: stats.total_accepted.load(Ordering::Relaxed),
                    total_rejected: stats.total_rejected.load(Ordering::Relaxed),
                    technical_errors: stats.technical_errors.load(Ordering::Relaxed),
                    simulation_failures: stats.simulation_failures.load(Ordering::Relaxed),
                    reverts: stats.reverts.load(Ordering::Relaxed),
                    signature_errors: stats.signature_errors.load(Ordering::Relaxed),
                    expired: stats.expired.load(Ordering::Relaxed),
                    capacity_full: stats.capacity_full.load(Ordering::Relaxed),
                    mev_too_low: stats.mev_too_low.load(Ordering::Relaxed),
                    gas_too_low: stats.gas_too_low.load(Ordering::Relaxed),
                }
            }).collect()
        };
        
        BuilderDiagnosticsSummary {
            total_submissions: total,
            total_accepted,
            total_rejected,
            acceptance_rate: if total > 0 { (accepted as f64 / total as f64) * 100.0 } else { 0.0 },
            builder_stats,
        }
    }
    
    pub async fn get_recent_failures(&self, count: usize) -> Vec<BuilderSubmissionAttempt> {
        let submissions = self.submissions.read().await;
        submissions.iter()
            .rev()
            .filter(|s| !s.accepted)
            .take(count)
            .cloned()
            .collect()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BuilderDiagnosticsSummary {
    pub total_submissions: u64,
    pub total_accepted: u64,
    pub total_rejected: u64,
    pub acceptance_rate: f64,
    pub builder_stats: Vec<BuilderStatsSnapshot>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BuilderStatsSnapshot {
    pub builder_name: String,
    pub total_submitted: u64,
    pub total_accepted: u64,
    pub total_rejected: u64,
    pub technical_errors: u64,
    pub simulation_failures: u64,
    pub reverts: u64,
    pub signature_errors: u64,
    pub expired: u64,
    pub capacity_full: u64,
    pub mev_too_low: u64,
    pub gas_too_low: u64,
}