use alloy::primitives::TxHash;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tracing::{info, warn, debug};
use crate::pricing::mev_learning::{ExecutionOutcome, MevOutcomeObserver};
use std::time::{SystemTime, UNIX_EPOCH};
use serde::Serialize;
use crate::simulator::integrity::DriftReport;
use crate::simulator::PoolDelta;
use alloy::primitives::Address;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BundleStatus {
    Pending,
    Broadcasted,
    Included,
    Failed,
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleFailureKind {
    /// Relay/builder rejected or upstream dropped before inclusion
    BroadcastRejected,
    /// Included on-chain but reverted
    IncludedReverted,
    /// Not included within target window
    Expired,
    /// Someone else took the opportunity (detected after block)
    CompetitiveLoss,
    /// On-chain state changed before our bundle (slippage/frontrun)
    PriceMovement,
    /// Discrepancy between off-chain and on-chain simulation
    SimulationMismatch,
    /// Unknown failure
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleTerminalOutcome {
    IncludedSuccess,
    Failed(BundleFailureKind),
}

#[derive(Debug, Clone)]
pub struct BundleMetadata {
    pub strategy: String,
    pub borrow_token: Option<Address>,
    pub predicted_probability: f64,
    pub impact_pct: Option<f64>,
    pub hops: usize,
    pub base_fee_gwei: u64,
    pub gross_profit_usd: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CalibrationPrediction {
    pub obs_id: String,
    pub strategy: String,
    pub predicted_ev_wei: i128,
    pub predicted_net_wei: i128,
    pub predicted_gross_profit_wei: i128,
    pub predicted_slippage_loss_wei: i128,
    pub predicted_gas_used: u64,
    pub predicted_base_fee_wei: u128,
    pub predicted_priority_fee_wei: u128,
    pub inclusion_prob_bps: u16,
    pub balance_before_wei: Option<u128>,
}

#[derive(Debug, Clone)]
pub struct TrackedBundle {
    pub tx_hash: TxHash,
    /// Stable opportunity identity assigned before executor dispatch.
    pub opportunity_id: Option<String>,
    /// Keccak hash of the exact executor calldata in the signed transaction.
    pub execution_calldata_hash: Option<alloy::primitives::B256>,
    /// MEV-Share JSON-RPC correlation and accepted bundle response, when used.
    pub relay_simulation_request_id: Option<String>,
    pub relay_simulation_response_id: Option<String>,
    pub relay_simulation_result_hash: Option<alloy::primitives::B256>,
    pub relay_submission_request_id: Option<String>,
    pub relay_submission_response_id: Option<String>,
    pub relay_submission_bundle_hash: Option<alloy::primitives::B256>,
    pub target_block: u64,
    pub status: BundleStatus,
    pub created_at: Instant,
    pub broadcasted_at: Option<Instant>,
    pub included_at: Option<Instant>,
    pub failure_kind: Option<BundleFailureKind>,
    pub failure_reason: Option<String>, // Detailed text description
    pub accounted: bool,
    pub calibration: Option<CalibrationPrediction>,
    pub calibration_logged: bool,
    // Phase 1: Post-Mortem Integrity
    pub expected_deltas: Option<Vec<(Address, PoolDelta)>>,
    pub drift_reports: Option<Vec<DriftReport>>,
    /// Receipt-derived net PnL in USD, when the deployed executor emits its
    /// settlement event and the borrowed token has a supported price policy.
    pub realized_net_profit_usd: Option<f64>,
    // MEV learning metadata
    pub metadata: Option<BundleMetadata>,
}

impl TrackedBundle {
    fn new(tx_hash: TxHash, target_block: u64) -> Self {
        Self {
            tx_hash,
            opportunity_id: None,
            execution_calldata_hash: None,
            relay_simulation_request_id: None,
            relay_simulation_response_id: None,
            relay_simulation_result_hash: None,
            relay_submission_request_id: None,
            relay_submission_response_id: None,
            relay_submission_bundle_hash: None,
            target_block,
            status: BundleStatus::Pending,
            created_at: Instant::now(),
            broadcasted_at: None,
            included_at: None,
            failure_kind: None,
            failure_reason: None,
            accounted: false,
            calibration: None,
            calibration_logged: false,
            expected_deltas: None,
            drift_reports: None,
            realized_net_profit_usd: None,
            metadata: None,
        }
    }

    fn is_expired(&self) -> bool {
        self.created_at.elapsed() > Duration::from_secs(120) // 10 blocks
    }
}

use crate::analytics::failed_bundle_db::{FailedBundleDB, FailedBundleEnvironment, RelayResponse};

/// FIX #10: Bundle tracker with proper inclusion monitoring
pub struct BundleTracker {
    bundles: Arc<RwLock<HashMap<TxHash, TrackedBundle>>>,
    stats: Arc<RwLock<(u64, u64, u64)>>,
    learner: Option<Arc<dyn MevOutcomeObserver>>,
    failed_bundle_db: Arc<FailedBundleDB>,
}

impl BundleTracker {
    pub fn new() -> Self {
        Self {
            bundles: Arc::new(RwLock::new(HashMap::new())),
            stats: Arc::new(RwLock::new((0, 0, 0))),
            learner: None,
            failed_bundle_db: Arc::new(FailedBundleDB::new()),
        }
    }

    pub fn with_learner(mut self, learner: Arc<dyn MevOutcomeObserver>) -> Self {
        self.learner = Some(learner);
        self
    }

    /// Track a new bundle with optional metadata for learning
    pub async fn track(&self, tx_hash: TxHash, target_block: u64) {
        let mut bundles = self.bundles.write().await;
        bundles.insert(tx_hash, TrackedBundle::new(tx_hash, target_block));
        
        let mut stats = self.stats.write().await;
        stats.0 += 1; // Increment total
        
        debug!(" Tracking bundle: {:?} for block {}", tx_hash, target_block);
    }

    /// Restore a durably journaled in-flight transaction after process restart.
    /// It is treated as broadcasted so the normal receipt poller can reconcile it.
    pub async fn restore_broadcasted(
        &self,
        tx_hash: TxHash,
        target_block: u64,
        opportunity_id: Option<String>,
    ) -> bool {
        let mut bundles = self.bundles.write().await;
        if bundles.contains_key(&tx_hash) {
            return false;
        }
        let mut bundle = TrackedBundle::new(tx_hash, target_block);
        bundle.opportunity_id = opportunity_id;
        bundle.status = BundleStatus::Broadcasted;
        bundle.broadcasted_at = Some(Instant::now());
        bundles.insert(tx_hash, bundle);
        drop(bundles);

        let mut stats = self.stats.write().await;
        stats.0 = stats.0.saturating_add(1);
        true
    }

    pub async fn analyze_rejection(&self, tx_hash: TxHash) -> String {
        let bundles = self.bundles.read().await;
        if let Some(bundle) = bundles.get(&tx_hash) {
            match (&bundle.failure_kind, &bundle.failure_reason) {
                (Some(BundleFailureKind::BroadcastRejected), Some(reason)) => {
                    if reason.contains("profit_vs_gas") || reason.contains("bribe") {
                        "SUGGESTION: Bribe too low for competition, increase BRIBE_PERCENT in .env".to_string()
                    } else if reason.contains("K-error") || reason.contains("revert") {
                        "SUGGESTION: Strategy math mismatch. Check pool fees or increase slippage tolerance".to_string()
                    } else if reason.contains("pre_submit_simulation_reject") {
                        "SUGGESTION: Relay state drift. Ensure high-frequency pool refreshes".to_string()
                    } else {
                        format!("REJECTED: {}", reason)
                    }
                }
                (Some(BundleFailureKind::CompetitiveLoss), _) => "REJECTED: Competitive loss - someone else was faster (increase gas/bribe)".to_string(),
                (Some(BundleFailureKind::PriceMovement), _) => "REJECTED: Pool reserves drifted (increase slippage margin)".to_string(),
                (None, _) => "Status: Still pending inclusion...".to_string(),
                _ => "Unknown rejection reason".to_string(),
            }
        } else {
            "Bundle not found in tracker".to_string()
        }
    }

    pub async fn set_calibration(&self, tx_hash: TxHash, pred: CalibrationPrediction) {
        let mut bundles = self.bundles.write().await;
        if let Some(bundle) = bundles.get_mut(&tx_hash) {
            bundle.calibration = Some(pred);
            bundle.calibration_logged = false;
        }
    }

    pub async fn set_expected_deltas(&self, tx_hash: TxHash, deltas: Vec<(Address, PoolDelta)>) {
        let mut bundles = self.bundles.write().await;
        if let Some(bundle) = bundles.get_mut(&tx_hash) {
            bundle.expected_deltas = Some(deltas);
        }
    }

    pub async fn get_bundle(&self, tx_hash: TxHash) -> Option<TrackedBundle> {
        let bundles = self.bundles.read().await;
        bundles.get(&tx_hash).cloned()
    }

    pub async fn set_drift_reports(&self, tx_hash: TxHash, reports: Vec<DriftReport>) {
        let mut bundles = self.bundles.write().await;
        if let Some(bundle) = bundles.get_mut(&tx_hash) {
            bundle.drift_reports = Some(reports);
        }
    }

    pub async fn set_realized_net_profit_usd(&self, tx_hash: TxHash, net_profit_usd: f64) {
        if !net_profit_usd.is_finite() {
            return;
        }
        let mut bundles = self.bundles.write().await;
        if let Some(bundle) = bundles.get_mut(&tx_hash) {
            bundle.realized_net_profit_usd = Some(net_profit_usd);
        }
    }

    /// Associate a dispatched transaction with the opportunity that created it.
    pub async fn set_opportunity_id(&self, tx_hash: TxHash, opportunity_id: String) -> bool {
        let mut bundles = self.bundles.write().await;
        let Some(bundle) = bundles.get_mut(&tx_hash) else {
            return false;
        };
        bundle.opportunity_id = Some(opportunity_id);
        true
    }

    /// Attach the exact executor calldata and MEV-Share relay correlation to a
    /// tracked transaction before its accepted dispatch is journaled.
    pub async fn set_execution_evidence(
        &self,
        tx_hash: TxHash,
        calldata_hash: alloy::primitives::B256,
        simulation_request_id: Option<String>,
        simulation_response_id: Option<String>,
        simulation_result_hash: Option<alloy::primitives::B256>,
        submission_request_id: Option<String>,
        submission_response_id: Option<String>,
        submission_bundle_hash: Option<alloy::primitives::B256>,
    ) -> bool {
        let mut bundles = self.bundles.write().await;
        let Some(bundle) = bundles.get_mut(&tx_hash) else {
            return false;
        };
        bundle.execution_calldata_hash = Some(calldata_hash);
        bundle.relay_simulation_request_id = simulation_request_id;
        bundle.relay_simulation_response_id = simulation_response_id;
        bundle.relay_simulation_result_hash = simulation_result_hash;
        bundle.relay_submission_request_id = submission_request_id;
        bundle.relay_submission_response_id = submission_response_id;
        bundle.relay_submission_bundle_hash = submission_bundle_hash;
        true
    }

    /// Attach the final successful-preflight calldata hash for non-MEV-Share
    /// execution paths that do not expose structured relay response IDs.
    pub async fn set_execution_calldata_hash(
        &self,
        tx_hash: TxHash,
        calldata_hash: alloy::primitives::B256,
    ) -> bool {
        let mut bundles = self.bundles.write().await;
        let Some(bundle) = bundles.get_mut(&tx_hash) else {
            return false;
        };
        bundle.execution_calldata_hash = Some(calldata_hash);
        true
    }

    /// Attach only finite, meaningful predictor metadata to a tracked attempt.
    pub async fn set_metadata(&self, tx_hash: TxHash, mut metadata: BundleMetadata) -> bool {
        if !metadata.predicted_probability.is_finite()
            || !(0.0..=1.0).contains(&metadata.predicted_probability)
            || !metadata.gross_profit_usd.is_finite()
            || metadata
                .impact_pct
                .is_some_and(|impact| !impact.is_finite() || impact < 0.0)
        {
            return false;
        }
        metadata.strategy = metadata.strategy.trim().to_string();
        if metadata.strategy.is_empty() {
            return false;
        }
        let mut bundles = self.bundles.write().await;
        let Some(bundle) = bundles.get_mut(&tx_hash) else {
            return false;
        };
        bundle.metadata = Some(metadata);
        true
    }

    pub async fn take_unlogged_calibration(&self, tx_hash: TxHash) -> Option<CalibrationPrediction> {
        let mut bundles = self.bundles.write().await;
        let bundle = bundles.get_mut(&tx_hash)?;
        if bundle.calibration_logged {
            return None;
        }
        let pred = bundle.calibration.clone()?;
        bundle.calibration_logged = true;
        Some(pred)
    }
    /// Mark bundle as broadcasted
    pub async fn mark_broadcasted(&self, tx_hash: TxHash) {
        let mut bundles = self.bundles.write().await;
        if let Some(bundle) = bundles.get_mut(&tx_hash) {
            bundle.status = BundleStatus::Broadcasted;
            bundle.broadcasted_at = Some(Instant::now());
        }
    }

    /// Mark bundle as included (successful)
    pub async fn mark_included(&self, tx_hash: TxHash) {
        let mut bundles = self.bundles.write().await;
        if let Some(bundle) = bundles.get_mut(&tx_hash) {
            if bundle.status == BundleStatus::Included {
                return;
            }
            bundle.status = BundleStatus::Included;
            bundle.included_at = Some(Instant::now());
            bundle.failure_kind = None;
            bundle.accounted = false;
            
            let mut stats = self.stats.write().await;
            stats.1 += 1; // Increment included
            
            info!(" Bundle included! {:?}", tx_hash);
            
            // Log success to learner
            if let (Some(learner), Some(metadata)) = (&self.learner, &bundle.metadata) {
                let outcome = ExecutionOutcome {
                    timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
                    strategy: metadata.strategy.clone(),
                    predicted_probability: metadata.predicted_probability,
                    actual_success: true,
                    impact_pct: metadata.impact_pct,
                    hops: metadata.hops,
                    base_fee_gwei: metadata.base_fee_gwei,
                    gross_profit_usd: metadata.gross_profit_usd,
                };
                learner.record_outcome(outcome);
                debug!(" Logged success to MEV learner");
            }
        }
    }

    /// Mark bundle as failed (default kind = Unknown)
    pub async fn mark_failed(&self, tx_hash: TxHash) {
        self.mark_failed_with_kind(tx_hash, BundleFailureKind::Unknown).await;
    }

    pub async fn mark_failed_with_reason(&self, tx_hash: TxHash, kind: BundleFailureKind, reason: String) {
        let mut bundles = self.bundles.write().await;
        if let Some(bundle) = bundles.get_mut(&tx_hash) {
            if matches!(
                bundle.status,
                BundleStatus::Included | BundleStatus::Failed | BundleStatus::Expired
            ) {
                return;
            }
            bundle.status = BundleStatus::Failed;
            bundle.failure_kind = Some(kind);
            bundle.failure_reason = Some(reason.clone());
            bundle.accounted = false;
            
            let mut stats = self.stats.write().await;
            stats.2 += 1;
            
            warn!("[BUNDLE-FAILURE] hash={:?} kind={:?} reason=\"{}\"", tx_hash, kind, reason);

            // Phase 2: Failed Bundle Intelligence
            let env = FailedBundleEnvironment {
                timestamp: FailedBundleDB::current_timestamp(),
                block_number: bundle.target_block,
                tx_hash,
                strategy_name: bundle.metadata.as_ref().map(|m| m.strategy.clone())
                    .unwrap_or_else(|| "Unknown".to_string()),
                mempool_density: 0, 
                competitor_count: 0,
                gas_price_gwei: 0.0,
                base_fee_gwei: bundle
                    .metadata
                    .as_ref()
                    .map(|m| m.base_fee_gwei as f64)
                    .unwrap_or(0.0),
                failure_reason: format!("{:?}: {}", kind, reason),
                relay_responses: vec![],
                state_hash: alloy::primitives::B256::ZERO,
                reorg_probability: 0.0,
            };
            self.failed_bundle_db.record_failure(env);
            
            if let (Some(learner), Some(metadata)) = (&self.learner, &bundle.metadata) {
                let outcome = ExecutionOutcome {
                    timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
                    strategy: metadata.strategy.clone(),
                    predicted_probability: metadata.predicted_probability,
                    actual_success: false,
                    impact_pct: metadata.impact_pct,
                    hops: metadata.hops,
                    base_fee_gwei: metadata.base_fee_gwei,
                    gross_profit_usd: metadata.gross_profit_usd,
                };
                learner.record_outcome(outcome);
            }
        }
    }

    pub async fn mark_failed_with_kind(&self, tx_hash: TxHash, kind: BundleFailureKind) {
        self.mark_failed_with_reason(tx_hash, kind, "No detailed reason provided".to_string()).await;
    }

    pub async fn mark_expired(&self, tx_hash: TxHash) {
        let mut bundles = self.bundles.write().await;
        if let Some(bundle) = bundles.get_mut(&tx_hash) {
            if matches!(
                bundle.status,
                BundleStatus::Included | BundleStatus::Failed | BundleStatus::Expired
            ) {
                return;
            }
            bundle.status = BundleStatus::Expired;
            bundle.failure_kind = Some(BundleFailureKind::Expired);
            bundle.failure_reason = Some("Bundle expired before inclusion window".to_string());
            bundle.accounted = false;
            warn!(" Bundle expired without inclusion: {:?}", tx_hash);

            if let (Some(learner), Some(metadata)) = (&self.learner, &bundle.metadata) {
                learner.record_outcome(ExecutionOutcome {
                    timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
                    strategy: metadata.strategy.clone(),
                    predicted_probability: metadata.predicted_probability,
                    actual_success: false,
                    impact_pct: metadata.impact_pct,
                    hops: metadata.hops,
                    base_fee_gwei: metadata.base_fee_gwei,
                    gross_profit_usd: metadata.gross_profit_usd,
                });
            }
        }
    }
    /// Check if a bundle was included by querying the chain
    pub async fn check_inclusion(&self, tx_hash: TxHash, current_block: u64) -> Option<bool> {
        let bundles = self.bundles.read().await;
        if let Some(bundle) = bundles.get(&tx_hash) {
            if bundle.status == BundleStatus::Included {
                return Some(true);
            }
            if bundle.status == BundleStatus::Failed {
                return Some(false);
            }
            // If we're past target block + 2, consider it failed
            if current_block > bundle.target_block + 2 {
                return Some(false);
            }
        }
        None // Unknown
    }

    /// Drain terminal outcomes that have not yet been accounted into off-chain estimators.
    /// Returns each terminal outcome exactly once (per process lifetime).
    pub async fn take_unaccounted_outcomes(&self) -> Vec<(TxHash, BundleTerminalOutcome)> {
        let mut bundles = self.bundles.write().await;
        let mut out = Vec::new();
        for (h, b) in bundles.iter_mut() {
            if b.accounted {
                continue;
            }
            match b.status {
                BundleStatus::Included => {
                    b.accounted = true;
                    out.push((*h, BundleTerminalOutcome::IncludedSuccess));
                }
                BundleStatus::Failed => {
                    b.accounted = true;
                    let kind = b.failure_kind.unwrap_or(BundleFailureKind::Unknown);
                    out.push((*h, BundleTerminalOutcome::Failed(kind)));
                }
                BundleStatus::Expired => {
                    b.accounted = true;
                    out.push((*h, BundleTerminalOutcome::Failed(BundleFailureKind::Expired)));
                }
                _ => {}
            }
        }
        out
    }
    /// Get all pending bundles that need inclusion check
    pub async fn pending_bundles(&self) -> Vec<TxHash> {
        let bundles = self.bundles.read().await;
        bundles
            .iter()
            .filter(|(_, b)| b.status == BundleStatus::Broadcasted)
            .map(|(h, _)| *h)
            .collect()
    }

    /// Clean up old bundles and return stats
    pub async fn cleanup(&self) -> (usize, usize) {
        let mut bundles = self.bundles.write().await;
        let before = bundles.len();
        
        // Mark expired bundles
        let expired_hashes: Vec<TxHash> = bundles
            .iter()
            .filter(|(_, b)| b.is_expired() && b.status != BundleStatus::Included)
            .map(|(h, _)| *h)
            .collect();
        
        for hash in &expired_hashes {
            if let Some(bundle) = bundles.get_mut(hash) {
                if bundle.status == BundleStatus::Broadcasted {
                    bundle.status = BundleStatus::Failed;
                    bundle.failure_kind = Some(BundleFailureKind::CompetitiveLoss);
                    bundle.failure_reason = Some(
                        "Broadcasted but not included before target window; likely outcompeted"
                            .to_string(),
                    );
                    bundle.accounted = false;
                    warn!(" Bundle lost competitively (not included in window): {:?}", hash);
                }
            }
        }
        
        // Remove very old entries (> 5 min)
        bundles.retain(|_, b| b.created_at.elapsed() < Duration::from_secs(300));
        
        let after = bundles.len();
        (before - after, after)
    }

    /// Get statistics: (total, included, success_rate)
    pub async fn stats(&self) -> (u64, u64, f64) {
        let stats = self.stats.read().await;
        let success_rate = if stats.0 > 0 {
            (stats.1 as f64 / stats.0 as f64) * 100.0
        } else {
            0.0
        };
        (stats.0, stats.1, success_rate)
    }

    /// Failure reason counters:
    /// (broadcast_rejected, included_reverted, expired, unknown)
    pub async fn failure_breakdown(&self) -> (u64, u64, u64, u64) {
        let bundles = self.bundles.read().await;
        let mut broadcast_rejected = 0u64;
        let mut included_reverted = 0u64;
        let mut expired = 0u64;
        let mut unknown = 0u64;

        for bundle in bundles.values() {
            match bundle.status {
                BundleStatus::Expired => {
                    expired = expired.saturating_add(1);
                }
                BundleStatus::Failed => {
                    match bundle.failure_kind.unwrap_or(BundleFailureKind::Unknown) {
                        BundleFailureKind::BroadcastRejected => {
                            broadcast_rejected = broadcast_rejected.saturating_add(1);
                        }
                        BundleFailureKind::IncludedReverted => {
                            included_reverted = included_reverted.saturating_add(1);
                        }
                        BundleFailureKind::CompetitiveLoss | BundleFailureKind::PriceMovement | BundleFailureKind::SimulationMismatch => {
                            unknown = unknown.saturating_add(1); // Grouping diagnostics under unknown for basic stats
                        }
                        BundleFailureKind::Expired => {
                            expired = expired.saturating_add(1);
                        }
                        BundleFailureKind::Unknown => {
                            unknown = unknown.saturating_add(1);
                        }
                    }
                }
                _ => {}
            }
        }

        (broadcast_rejected, included_reverted, expired, unknown)
    }

    /// Reset stats (for testing or periodic reset)
    pub async fn reset_stats(&self) {
        let mut stats = self.stats.write().await;
        *stats = (0, 0, 0);
    }

    pub async fn get_included_bundles_for_block(&self, block_number: u64) -> Vec<TrackedBundle> {
        let bundles = self.bundles.read().await;
        bundles
            .values()
            .filter(|b| b.target_block == block_number && b.status == BundleStatus::Included)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod execution_evidence_tests {
    use super::BundleTracker;
    use alloy::primitives::{B256, TxHash};

    #[tokio::test]
    async fn execution_hash_and_relay_ids_stay_joined_to_tracked_transaction() {
        let tracker = BundleTracker::new();
        let tx_hash = TxHash::repeat_byte(0x11);
        let calldata_hash = B256::repeat_byte(0x22);
        let simulation_result_hash = B256::repeat_byte(0x33);
        let bundle_hash = B256::repeat_byte(0x44);

        tracker.track(tx_hash, 123).await;
        assert!(tracker.set_execution_evidence(
            tx_hash,
            calldata_hash,
            Some("simulation-request-7".to_string()),
            Some("7".to_string()),
            Some(simulation_result_hash),
            Some("submission-request-8".to_string()),
            Some("8".to_string()),
            Some(bundle_hash),
        ).await);

        let tracked = tracker.get_bundle(tx_hash).await.unwrap();
        assert_eq!(tracked.execution_calldata_hash, Some(calldata_hash));
        assert_eq!(tracked.relay_simulation_request_id.as_deref(), Some("simulation-request-7"));
        assert_eq!(tracked.relay_simulation_response_id.as_deref(), Some("7"));
        assert_eq!(tracked.relay_simulation_result_hash, Some(simulation_result_hash));
        assert_eq!(tracked.relay_submission_request_id.as_deref(), Some("submission-request-8"));
        assert_eq!(tracked.relay_submission_response_id.as_deref(), Some("8"));
        assert_eq!(tracked.relay_submission_bundle_hash, Some(bundle_hash));
    }
}
