/// MEV Bot Competitiveness Audit System
///
/// Comprehensive instrumentation for real-world competitive analysis.
/// Tracks: opportunity detection, submission, inclusion, and competitor capture.
///
/// This module captures detailed metrics to assess whether the bot is actually
/// competitive in real MEV environments.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::collections::VecDeque;
use parking_lot::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use serde::{Serialize, Deserialize};
use tracing::warn;

// ═══════════════════════════════════════════════════════════════════════════
// COMPETITIVENESS AUDIT STRUCTURES
// ═══════════════════════════════════════════════════════════════════════════

/// Per-block competitiveness metrics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockCompetitionMetrics {
    pub block_number: u64,
    pub timestamp: u64,
    
    // Detection phase
    pub routes_detected: u64,
    pub routes_simulated: u64,
    pub routes_profitable: u64,
    
    // Bundle phase
    pub bundles_constructed: u64,
    pub bundles_variants_generated: u64,
    
    // Submission phase
    pub bundles_submitted: u64,
    pub submission_attempts: u64,
    pub avg_submission_latency_ms: u64,
    
    // Builder responses
    pub bundles_accepted: u64,
    pub bundles_rejected: u64,
    pub bundles_timeout: u64,
    pub bundles_error: u64,
    
    // On-chain results
    pub bundles_included: u64,
    pub competitor_captures: u64,  // Opportunities lost to other searchers
    pub total_bundles_won: u64,
    
    // Bribe analysis
    pub avg_bribe_percentage: f32,
    pub avg_estimated_profit_usd: f32,
    pub actual_profit_usd: f32,
    pub profit_capture_rate: f32,  // actual / estimated
}

impl BlockCompetitionMetrics {
    pub fn new(block_number: u64) -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        
        Self {
            block_number,
            timestamp,
            routes_detected: 0,
            routes_simulated: 0,
            routes_profitable: 0,
            bundles_constructed: 0,
            bundles_variants_generated: 0,
            bundles_submitted: 0,
            submission_attempts: 0,
            avg_submission_latency_ms: 0,
            bundles_accepted: 0,
            bundles_rejected: 0,
            bundles_timeout: 0,
            bundles_error: 0,
            bundles_included: 0,
            competitor_captures: 0,
            total_bundles_won: 0,
            avg_bribe_percentage: 0.0,
            avg_estimated_profit_usd: 0.0,
            actual_profit_usd: 0.0,
            profit_capture_rate: 0.0,
        }
    }
}

/// Builder-specific metrics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuilderCompetitionMetrics {
    pub builder_name: String,
    pub total_submissions: u64,
    pub accepted_submissions: u64,
    pub rejected_submissions: u64,
    pub timeout_submissions: u64,
    pub acceptance_rate: f32,
    pub avg_response_latency_ms: u64,
    pub p95_response_latency_ms: u64,
    pub bundles_included: u64,
    pub inclusion_rate: f32,
}

impl BuilderCompetitionMetrics {
    pub fn new(builder_name: &str) -> Self {
        Self {
            builder_name: builder_name.to_string(),
            total_submissions: 0,
            accepted_submissions: 0,
            rejected_submissions: 0,
            timeout_submissions: 0,
            acceptance_rate: 0.0,
            avg_response_latency_ms: 0,
            p95_response_latency_ms: 0,
            bundles_included: 0,
            inclusion_rate: 0.0,
        }
    }
}

/// Individual bundle submission record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleSubmissionRecord {
    pub bundle_id: u64,
    pub block_number: u64,
    pub bundle_hash: Option<String>,
    pub builder: String,
    pub submission_latency_ms: u64,
    pub submission_status: String,  // "accepted", "rejected", "timeout", "error"
    pub submission_timestamp: u64,
    
    // Bribe details
    pub bribe_percentage: f32,
    pub estimated_profit_usd: f32,
    pub gas_cost_usd: f32,
    pub adjusted_profit_usd: f32,  // profit - bribe
    
    // Outcome
    pub included_on_chain: bool,
    pub actual_profit_usd: Option<f32>,
    pub competitor_won: bool,
    pub competitor_tx_hash: Option<String>,
    pub loss_reason: Option<String>,  // "higher_bribe", "faster_timing", "better_route", "unknown"
}

/// Competitor capture detection record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompetitorCaptureRecord {
    pub block_number: u64,
    pub our_bundle_id: u64,
    pub our_bribe: f32,
    pub our_estimated_profit_usd: f32,
    pub competitor_tx_hash: String,
    pub competitor_profit_estimate_usd: f32,
    pub loss_reason: String,  // Why we lost
    pub timestamp: u64,
}

/// Competitiveness audit aggregator
pub struct CompetitivenessAudit {
    current_block: Arc<AtomicU64>,
    
    // Per-block metrics
    block_metrics: Arc<Mutex<VecDeque<BlockCompetitionMetrics>>>,
    
    // Builder metrics
    builder_metrics: Arc<Mutex<Vec<BuilderCompetitionMetrics>>>,
    
    // Submission records
    submissions: Arc<Mutex<VecDeque<BundleSubmissionRecord>>>,
    
    // Competitor captures
    captures: Arc<Mutex<VecDeque<CompetitorCaptureRecord>>>,
    
    // Aggregated stats
    total_opportunities_detected: Arc<AtomicU64>,
    total_bundles_submitted: Arc<AtomicU64>,
    total_bundles_accepted: Arc<AtomicU64>,
    total_bundles_included: Arc<AtomicU64>,
    total_captures: Arc<AtomicU64>,
}

impl CompetitivenessAudit {
    pub fn new() -> Self {
        Self {
            current_block: Arc::new(AtomicU64::new(0)),
            block_metrics: Arc::new(Mutex::new(VecDeque::with_capacity(500))),
            builder_metrics: Arc::new(Mutex::new(Vec::with_capacity(10))),
            submissions: Arc::new(Mutex::new(VecDeque::with_capacity(5000))),
            captures: Arc::new(Mutex::new(VecDeque::with_capacity(500))),
            total_opportunities_detected: Arc::new(AtomicU64::new(0)),
            total_bundles_submitted: Arc::new(AtomicU64::new(0)),
            total_bundles_accepted: Arc::new(AtomicU64::new(0)),
            total_bundles_included: Arc::new(AtomicU64::new(0)),
            total_captures: Arc::new(AtomicU64::new(0)),
        }
    }
    
    /// Record that we entered a new block
    pub fn new_block(&self, block_number: u64) {
        self.current_block.store(block_number, Ordering::Relaxed);
        
        let metrics = BlockCompetitionMetrics::new(block_number);
        let mut blocks = self.block_metrics.lock();
        blocks.push_back(metrics);
        
        // Prune old blocks (keep last 500)
        while blocks.len() > 500 {
            blocks.pop_front();
        }
    }
    
    /// Record route detection
    pub fn record_route_detection(&self, detected: u64) {
        self.total_opportunities_detected.fetch_add(detected, Ordering::Relaxed);
        
        let mut blocks = self.block_metrics.lock();
        if let Some(current) = blocks.back_mut() {
            current.routes_detected += detected;
        }
    }
    
    /// Record route simulation result
    pub fn record_route_simulation(&self, simulated: u64, profitable: u64) {
        let mut blocks = self.block_metrics.lock();
        if let Some(current) = blocks.back_mut() {
            current.routes_simulated += simulated;
            current.routes_profitable += profitable;
        }
    }
    
    /// Record bundle construction
    pub fn record_bundle_construction(&self, bundles: u64, variants: u64) {
        let mut blocks = self.block_metrics.lock();
        if let Some(current) = blocks.back_mut() {
            current.bundles_constructed += bundles;
            current.bundles_variants_generated += variants;
        }
    }
    
    /// Record bundle submission
    pub fn record_bundle_submission(
        &self,
        bundle_id: u64,
        builder: &str,
        bribe_pct: f32,
        estimated_profit_usd: f32,
        gas_cost_usd: f32,
    ) -> u64 {
        let submission_timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        
        let record = BundleSubmissionRecord {
            bundle_id,
            block_number: self.current_block.load(Ordering::Relaxed),
            bundle_hash: None,
            builder: builder.to_string(),
            submission_latency_ms: 0,
            submission_status: "pending".to_string(),
            submission_timestamp,
            bribe_percentage: bribe_pct,
            estimated_profit_usd,
            gas_cost_usd,
            adjusted_profit_usd: estimated_profit_usd - (estimated_profit_usd * bribe_pct / 100.0),
            included_on_chain: false,
            actual_profit_usd: None,
            competitor_won: false,
            competitor_tx_hash: None,
            loss_reason: None,
        };
        
        self.total_bundles_submitted.fetch_add(1, Ordering::Relaxed);
        
        let mut subs = self.submissions.lock();
        subs.push_back(record);
        
        // Prune old submissions
        while subs.len() > 5000 {
            subs.pop_front();
        }
        
        subs.len() as u64
    }
    
    /// Record submission response from builder
    pub fn record_builder_response(
        &self,
        bundle_id: u64,
        builder: &str,
        latency_ms: u64,
        accepted: bool,
        reason: Option<&str>,
    ) {
        let status = if accepted { "accepted" } else { reason.unwrap_or("rejected") };
        
        if accepted {
            self.total_bundles_accepted.fetch_add(1, Ordering::Relaxed);
        }
        
        // Update submission record
        let mut subs = self.submissions.lock();
        for sub in subs.iter_mut().rev().take(100) {
            if sub.bundle_id == bundle_id && sub.builder == builder {
                sub.submission_latency_ms = latency_ms;
                sub.submission_status = status.to_string();
                break;
            }
        }
        drop(subs);
        
        // Update builder metrics
        let mut builders = self.builder_metrics.lock();
        
        // Check if builder already exists
        let found = builders.iter().position(|b| b.builder_name == builder).is_some();
        
        // If not found, create it
        if !found {
            builders.push(BuilderCompetitionMetrics::new(builder));
        }
        
        // Now safely get mutable reference (previous borrow ended)
        let builder_metric = builders.iter_mut()
            .find(|b| b.builder_name == builder)
            .unwrap();
        
        builder_metric.total_submissions += 1;
        if accepted {
            builder_metric.accepted_submissions += 1;
        } else if reason == Some("timeout") {
            builder_metric.timeout_submissions += 1;
        } else {
            builder_metric.rejected_submissions += 1;
        }
        
        builder_metric.acceptance_rate = if builder_metric.total_submissions > 0 {
            (builder_metric.accepted_submissions as f32 / builder_metric.total_submissions as f32) * 100.0
        } else {
            0.0
        };
        
        // Update block metrics
        let mut blocks = self.block_metrics.lock();
        if let Some(current) = blocks.back_mut() {
            current.bundles_submitted += 1;
            current.submission_attempts += 1;
            
            match status {
                "accepted" => current.bundles_accepted += 1,
                "rejected" => current.bundles_rejected += 1,
                "timeout" => current.bundles_timeout += 1,
                _ => current.bundles_error += 1,
            }
        }
    }
    
    /// Record bundle inclusion on-chain
    pub fn record_bundle_inclusion(
        &self,
        bundle_id: u64,
        actual_profit_usd: f32,
    ) {
        self.total_bundles_included.fetch_add(1, Ordering::Relaxed);
        
        // Update submission record
        let mut subs = self.submissions.lock();
        for sub in subs.iter_mut().rev().take(100) {
            if sub.bundle_id == bundle_id {
                sub.included_on_chain = true;
                sub.actual_profit_usd = Some(actual_profit_usd);
                break;
            }
        }
        drop(subs);
        
        // Update block metrics
        let mut blocks = self.block_metrics.lock();
        if let Some(current) = blocks.back_mut() {
            current.bundles_included += 1;
            current.total_bundles_won += 1;
        }
    }
    
    /// Record competitor capture (we lost opportunity to another searcher)
    pub fn record_competitor_capture(
        &self,
        our_bundle_id: u64,
        our_bribe: f32,
        our_estimated_profit_usd: f32,
        competitor_tx_hash: &str,
        competitor_profit_estimate_usd: f32,
        loss_reason: &str,
    ) {
        self.total_captures.fetch_add(1, Ordering::Relaxed);
        
        let capture = CompetitorCaptureRecord {
            block_number: self.current_block.load(Ordering::Relaxed),
            our_bundle_id,
            our_bribe,
            our_estimated_profit_usd,
            competitor_tx_hash: competitor_tx_hash.to_string(),
            competitor_profit_estimate_usd,
            loss_reason: loss_reason.to_string(),
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        };
        
        // Update submission record
        let mut subs = self.submissions.lock();
        for sub in subs.iter_mut().rev().take(100) {
            if sub.bundle_id == our_bundle_id {
                sub.competitor_won = true;
                sub.competitor_tx_hash = Some(competitor_tx_hash.to_string());
                sub.loss_reason = Some(loss_reason.to_string());
                break;
            }
        }
        drop(subs);
        
        // Update block metrics
        let mut blocks = self.block_metrics.lock();
        if let Some(current) = blocks.back_mut() {
            current.competitor_captures += 1;
        }
        
        // Store capture record
        let mut captures = self.captures.lock();
        captures.push_back(capture);
        while captures.len() > 500 {
            captures.pop_front();
        }
        
        warn!(
            "COMPETITOR_CAPTURE: Bundle #{} lost on block {} | Reason: {} | Profit delta: ${:.2}",
            our_bundle_id,
            self.current_block.load(Ordering::Relaxed),
            loss_reason,
            competitor_profit_estimate_usd - our_estimated_profit_usd
        );
    }
    
    /// Get current block metrics
    pub fn get_current_block_metrics(&self) -> Option<BlockCompetitionMetrics> {
        self.block_metrics.lock().back().cloned()
    }
    
    /// Get all block metrics
    pub fn get_all_block_metrics(&self) -> Vec<BlockCompetitionMetrics> {
        self.block_metrics.lock().iter().cloned().collect()
    }
    
    /// Get builder metrics
    pub fn get_builder_metrics(&self) -> Vec<BuilderCompetitionMetrics> {
        self.builder_metrics.lock().iter().cloned().collect()
    }
    
    /// Get competitor captures
    pub fn get_competitor_captures(&self) -> Vec<CompetitorCaptureRecord> {
        self.captures.lock().iter().cloned().collect()
    }
    
    /// Get all submission records
    pub fn get_submissions(&self) -> Vec<BundleSubmissionRecord> {
        self.submissions.lock().iter().cloned().collect()
    }
    
    /// Get aggregated statistics
    pub fn get_statistics(&self) -> CompetitivenessStatistics {
        let total_opportunities_detected = self.total_opportunities_detected.load(Ordering::Relaxed);
        let total_bundles_submitted = self.total_bundles_submitted.load(Ordering::Relaxed);
        let total_bundles_accepted = self.total_bundles_accepted.load(Ordering::Relaxed);
        let total_bundles_included = self.total_bundles_included.load(Ordering::Relaxed);
        let total_competitor_captures = self.total_captures.load(Ordering::Relaxed);
        
        let blocks = self.block_metrics.lock();
        let submissions = self.submissions.lock();
        
        let avg_bribe_percentage = if !submissions.is_empty() {
            submissions.iter().map(|s| s.bribe_percentage).sum::<f32>() / submissions.len() as f32
        } else {
            0.0
        };
        
        let avg_estimated_profit_usd = if !submissions.is_empty() {
            submissions.iter().map(|s| s.estimated_profit_usd).sum::<f32>() / submissions.len() as f32
        } else {
            0.0
        };
        
        let total_actual_profit_usd = submissions.iter()
            .filter(|s| s.included_on_chain)
            .filter_map(|s| s.actual_profit_usd)
            .sum::<f32>();
        
        let submission_acceptance_rate = if total_bundles_submitted > 0 {
            (total_bundles_accepted as f32 / total_bundles_submitted as f32) * 100.0
        } else {
            0.0
        };
        
        let inclusion_rate = if total_bundles_accepted > 0 {
            (total_bundles_included as f32 / total_bundles_accepted as f32) * 100.0
        } else {
            0.0
        };
        
        let profit_capture_rate = if total_bundles_submitted > 0 {
            (total_bundles_included as f32 / total_bundles_submitted as f32) * 100.0
        } else {
            0.0
        };
        
        let avg_actual_profit_usd = if submissions.len() > 0 {
            submissions.iter()
                .filter(|s| s.included_on_chain)
                .filter_map(|s| s.actual_profit_usd)
                .sum::<f32>() / submissions.len() as f32
        } else {
            0.0
        };
        
        CompetitivenessStatistics {
            total_blocks: blocks.len() as u64,
            total_opportunities_detected,
            total_bundles_submitted,
            total_bundles_accepted,
            total_bundles_included,
            total_competitor_captures,
            submission_acceptance_rate,
            inclusion_rate,
            profit_capture_rate,
            avg_bribe_percentage,
            avg_estimated_profit_usd,
            total_actual_profit_usd,
            avg_actual_profit_usd,
        }
    }
}

impl Default for CompetitivenessAudit {
    fn default() -> Self {
        Self::new()
    }
}

/// Aggregated competitiveness statistics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompetitivenessStatistics {
    pub total_blocks: u64,
    pub total_opportunities_detected: u64,
    pub total_bundles_submitted: u64,
    pub total_bundles_accepted: u64,
    pub total_bundles_included: u64,
    pub total_competitor_captures: u64,
    pub submission_acceptance_rate: f32,  // % of submitted bundles accepted
    pub inclusion_rate: f32,              // % of accepted bundles included
    pub profit_capture_rate: f32,         // % of submitted bundles that made profit
    pub avg_bribe_percentage: f32,
    pub avg_estimated_profit_usd: f32,
    pub total_actual_profit_usd: f32,
    pub avg_actual_profit_usd: f32,
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_competitiveness_audit_creation() {
        let audit = CompetitivenessAudit::new();
        audit.new_block(1000);
        
        let metrics = audit.get_current_block_metrics();
        assert!(metrics.is_some());
        assert_eq!(metrics.unwrap().block_number, 1000);
    }
    
    #[test]
    fn test_route_detection_tracking() {
        let audit = CompetitivenessAudit::new();
        audit.new_block(1001);
        audit.record_route_detection(50);
        
        let metrics = audit.get_current_block_metrics().unwrap();
        assert_eq!(metrics.routes_detected, 50);
    }
    
    #[test]
    fn test_bundle_submission_tracking() {
        let audit = CompetitivenessAudit::new();
        audit.new_block(1002);
        
        audit.record_bundle_submission(1, "flashbots", 10.0, 100.0, 5.0);
        audit.record_builder_response(1, "flashbots", 15, true, None);
        
        let submissions = audit.get_submissions();
        assert_eq!(submissions.len(), 1);
        assert_eq!(submissions[0].submission_status, "accepted");
        assert_eq!(submissions[0].submission_latency_ms, 15);
    }
    
    #[test]
    fn test_competitor_capture_tracking() {
        let audit = CompetitivenessAudit::new();
        audit.new_block(1003);
        
        audit.record_competitor_capture(
            1,
            15.0,
            100.0,
            "0xabc123",
            150.0,
            "higher_bribe",
        );
        
        let captures = audit.get_competitor_captures();
        assert_eq!(captures.len(), 1);
        assert_eq!(captures[0].loss_reason, "higher_bribe");
    }
}
