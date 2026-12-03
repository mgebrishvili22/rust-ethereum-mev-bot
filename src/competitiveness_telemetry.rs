/// Competitiveness Audit Telemetry Integration
///
/// Bridges the competitiveness audit system to the actual bot execution pipeline.
/// Records opportunities, submissions, acceptances, and on-chain inclusions for
/// real-world performance analysis.

use crate::competitiveness_audit::CompetitivenessAudit;
use std::sync::Arc;
use std::time::Instant;
use tracing::{info, warn, debug};
use serde::Serialize;

/// Live execution event for competitiveness tracking
#[derive(Debug, Clone, Serialize)]
pub enum ExecutionEvent {
    /// Opportunity detected in mempool
    OpportunityDetected {
        opportunity_id: u64,
        strategy_type: String,
        estimated_profit_usd: f32,
        block_number: u64,
        timestamp: u64,
    },

    /// Route generated and validated
    RouteGenerated {
        opportunity_id: u64,
        route_id: u64,
        routes_count: u32,
        estimated_profit_usd: f32,
    },

    /// Route filtered/rejected before simulation
    RouteRejected {
        opportunity_id: u64,
        route_id: u64,
        rejection_reason: String,
    },

    /// Bundle constructed and ready for submission
    BundleConstructed {
        opportunity_id: u64,
        bundle_id: u64,
        bribe_percentage: f32,
        target_block: u64,
    },

    /// Bundle submitted to builders
    BundleSubmitted {
        bundle_id: u64,
        builder_count: u32,
        bribe_percentage: f32,
        estimated_profit_usd: f32,
    },

    /// Bundle accepted by builder
    BundleAccepted {
        bundle_id: u64,
        accepted_by: String,
        latency_ms: u64,
    },

    /// Bundle rejected by all builders
    BundleRejected {
        bundle_id: u64,
        reason: String,
    },

    /// Bundle included on-chain
    BundleIncluded {
        bundle_id: u64,
        block_number: u64,
        included_by_relay: String,
        actual_profit_usd: f32,
        expected_profit_usd: f32,
    },

    /// Competitor captured opportunity we attempted
    CompetitorCapture {
        opportunity_id: u64,
        bundle_id: u64,
        expected_profit_usd: f32,
        competitor_profit_estimate_usd: f32,
        loss_reason: String, // "higher_bribe", "faster_timing", "better_route", "rejection"
    },
}

/// Telemetry recorder for competitiveness audit
pub struct CompetitivenessTelemetry {
    audit: Arc<CompetitivenessAudit>,
    opportunity_counter: u64,
    bundle_counter: u64,
    pending_opportunities: std::collections::HashMap<u64, PendingOpportunity>,
    pending_bundles: std::collections::HashMap<u64, PendingBundle>,
}

/// Pending opportunity being tracked
#[allow(dead_code)]
#[derive(Debug, Clone)]
struct PendingOpportunity {
    pub id: u64,
    pub strategy_type: String,
    pub estimated_profit_usd: f32,
    pub block_number: u64,
    pub timestamp: Instant,
    pub route_count: u32,
    pub bundle_id: Option<u64>,
}

/// Pending bundle waiting for inclusion
#[allow(dead_code)]
#[derive(Debug, Clone)]
struct PendingBundle {
    pub id: u64,
    pub bundle_id: u64,
    pub estimated_profit_usd: f32,
    pub bribe_percentage: f32,
    pub target_block: u64,
    pub submitted_at: Instant,
    pub was_accepted: bool,
    pub builder_name: Option<String>,
}

impl CompetitivenessTelemetry {
    /// Create new telemetry recorder
    pub fn new(audit: Arc<CompetitivenessAudit>) -> Self {
        Self {
            audit,
            opportunity_counter: 0,
            bundle_counter: 0,
            pending_opportunities: std::collections::HashMap::new(),
            pending_bundles: std::collections::HashMap::new(),
        }
    }

    /// Record opportunity detection
    pub fn record_opportunity_detected(
        &mut self,
        strategy_type: &str,
        estimated_profit_usd: f32,
        block_number: u64,
    ) -> u64 {
        let opportunity_id = self.opportunity_counter;
        self.opportunity_counter += 1;

        let pending = PendingOpportunity {
            id: opportunity_id,
            strategy_type: strategy_type.to_string(),
            estimated_profit_usd,
            block_number,
            timestamp: Instant::now(),
            route_count: 0,
            bundle_id: None,
        };

        self.pending_opportunities.insert(opportunity_id, pending);
        self.audit.record_route_detection(1);

        info!(
            "[TELEMETRY] Opportunity #{} detected: {} | Est. Profit: ${:.2} | Block: {}",
            opportunity_id, strategy_type, estimated_profit_usd, block_number
        );

        opportunity_id
    }

    /// Record routes discovered for opportunity
    pub fn record_routes_generated(
        &mut self,
        opportunity_id: u64,
        route_count: u32,
    ) {
        if let Some(opp) = self.pending_opportunities.get_mut(&opportunity_id) {
            opp.route_count = route_count;
            debug!(
                "[TELEMETRY] Routes generated for opportunity #{}: {}",
                opportunity_id, route_count
            );
        }
    }

    /// Record bundle constructed
    pub fn record_bundle_constructed(
        &mut self,
        opportunity_id: u64,
        bribe_percentage: f32,
        estimated_profit_usd: f32,
        target_block: u64,
    ) -> u64 {
        let bundle_id = self.bundle_counter;
        self.bundle_counter += 1;

        if let Some(opp) = self.pending_opportunities.get_mut(&opportunity_id) {
            opp.bundle_id = Some(bundle_id);
        }

        let pending = PendingBundle {
            id: opportunity_id,
            bundle_id,
            estimated_profit_usd,
            bribe_percentage,
            target_block,
            submitted_at: Instant::now(),
            was_accepted: false,
            builder_name: None,
        };

        self.pending_bundles.insert(bundle_id, pending);
        self.audit.record_bundle_construction(1, 1);

        info!(
            "[TELEMETRY] Bundle #{} constructed | Bribe: {:.1}% | Est: ${:.2}",
            bundle_id, bribe_percentage, estimated_profit_usd
        );

        bundle_id
    }

    /// Record bundle submitted to builders
    pub fn record_bundle_submitted(
        &mut self,
        bundle_id: u64,
        builder_count: u32,
        bribe_percentage: f32,
        estimated_profit_usd: f32,
    ) {
        self.audit.record_bundle_submission(
            bundle_id,
            "unknown",  // builder name will be set when response received
            bribe_percentage,
            estimated_profit_usd,
            0.0,  // gas cost (not available in telemetry yet)
        );

        info!(
            "[TELEMETRY] Bundle #{} submitted to {} builders | Bribe: {:.1}%",
            bundle_id, builder_count, bribe_percentage
        );
    }

    /// Record bundle accepted by builder
    pub fn record_bundle_accepted(
        &mut self,
        bundle_id: u64,
        accepted_by: &str,
        latency_ms: u64,
    ) {
        if let Some(bundle) = self.pending_bundles.get_mut(&bundle_id) {
            bundle.was_accepted = true;
            bundle.builder_name = Some(accepted_by.to_string());
        }

        self.audit.record_builder_response(bundle_id, accepted_by, latency_ms, true, None);

        info!(
            "[TELEMETRY] Bundle #{} ACCEPTED by {} ({}ms latency)",
            bundle_id, accepted_by, latency_ms
        );
    }

    /// Record bundle rejected by all builders
    pub fn record_bundle_rejected(
        &mut self,
        bundle_id: u64,
        reason: &str,
    ) {
        if let Some(bundle) = self.pending_bundles.remove(&bundle_id) {
            // Mark opportunity as lost (rejection)
            if let Some(opp) = self.pending_opportunities.get_mut(&bundle.id) {
                warn!(
                    "[TELEMETRY] Opportunity #{} LOST | Bundle #{} rejected: {}",
                    opp.id, bundle_id, reason
                );
            }
            let builder_name = bundle.builder_name.as_deref().unwrap_or("unknown");
            self.audit.record_builder_response(bundle_id, builder_name, 0, false, Some(reason));
        }
    }

    /// Record bundle included on-chain
    pub fn record_bundle_included(
        &mut self,
        bundle_id: u64,
        block_number: u64,
        _included_by_relay: &str,
        actual_profit_usd: f32,
        expected_profit_usd: f32,
    ) {
        self.pending_bundles.remove(&bundle_id);

        self.audit.record_bundle_inclusion(bundle_id, actual_profit_usd);

        let profit_delta = actual_profit_usd - expected_profit_usd;
        info!(
            "[TELEMETRY] Bundle #{} INCLUDED on-chain in block {} | Profit: ${:.2} (delta: ${:+.2})",
            bundle_id, block_number, actual_profit_usd, profit_delta
        );
    }

    /// Record competitor capture
    pub fn record_competitor_capture(
        &mut self,
        bundle_id: u64,
        expected_profit_usd: f32,
        competitor_profit_estimate_usd: f32,
        loss_reason: &str,
    ) {
        let opportunity_id = if let Some(bundle) = self.pending_bundles.get(&bundle_id) {
            bundle.id
        } else {
            0
        };

        self.pending_bundles.remove(&bundle_id);

        self.audit.record_competitor_capture(
            bundle_id,
            0.0,  // bribe percentage (not available in telemetry)
            expected_profit_usd,
            "",   // competitor tx hash (not available in telemetry)
            competitor_profit_estimate_usd,
            loss_reason,
        );

        let margin = competitor_profit_estimate_usd - expected_profit_usd;
        warn!(
            "[TELEMETRY] Opportunity #{} CAPTURED by competitor | Loss reason: {} | Margin: ${:+.2}",
            opportunity_id, loss_reason, margin
        );
    }

    /// Get current metrics
    pub fn get_stats(&self) -> ExecutionTelemetryStats {
        let stats = self.audit.get_statistics();
        let total_opportunities_detected = self.opportunity_counter.max(stats.total_opportunities_detected);
        let opportunities_bundled = self.bundle_counter.max(stats.total_bundles_submitted);

        ExecutionTelemetryStats {
            total_opportunities_detected,
            opportunities_bundled,
            bundles_accepted: stats.total_bundles_accepted,
            bundles_included: stats.total_bundles_included,
            bundles_lost_to_competitors: stats.total_competitor_captures,
            win_rate: stats.profit_capture_rate,
            average_bribe_percentage: stats.avg_bribe_percentage,
            average_profit_per_bundle: stats.avg_actual_profit_usd,
            total_captured_profit: stats.total_actual_profit_usd,
            pending_bundles_count: self.pending_bundles.len() as u64,
        }
    }

    /// Generate execution summary
    pub fn summary(&self) -> ExecutionSummary {
        let stats = self.get_stats();

        ExecutionSummary {
            total_opportunities: stats.total_opportunities_detected,
            opportunities_acted_on: stats.opportunities_bundled,
            bundles_submitted: stats.opportunities_bundled,
            bundles_accepted: stats.bundles_accepted,
            bundles_included: stats.bundles_included,
            opportunities_lost: stats.bundles_lost_to_competitors,
            win_rate_percent: stats.win_rate,
            total_profit_captured: stats.total_captured_profit,
            avg_profit_per_bundle: stats.average_profit_per_bundle,
            avg_bribe_rate_percent: stats.average_bribe_percentage,
        }
    }
}

/// Current execution telemetry statistics
#[derive(Debug, Clone, Serialize)]
pub struct ExecutionTelemetryStats {
    pub total_opportunities_detected: u64,
    pub opportunities_bundled: u64,
    pub bundles_accepted: u64,
    pub bundles_included: u64,
    pub bundles_lost_to_competitors: u64,
    pub win_rate: f32,
    pub average_bribe_percentage: f32,
    pub average_profit_per_bundle: f32,
    pub total_captured_profit: f32,
    pub pending_bundles_count: u64,
}

/// Execution summary for reporting
#[derive(Debug, Clone, Serialize)]
pub struct ExecutionSummary {
    pub total_opportunities: u64,
    pub opportunities_acted_on: u64,
    pub bundles_submitted: u64,
    pub bundles_accepted: u64,
    pub bundles_included: u64,
    pub opportunities_lost: u64,
    pub win_rate_percent: f32,
    pub total_profit_captured: f32,
    pub avg_profit_per_bundle: f32,
    pub avg_bribe_rate_percent: f32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_telemetry_tracking() {
        let audit = Arc::new(CompetitivenessAudit::new());
        let mut telemetry = CompetitivenessTelemetry::new(audit);

        let opp_id = telemetry.record_opportunity_detected("cyclic_arb", 150.0, 19500000);
        assert_eq!(opp_id, 0);

        let bundle_id = telemetry.record_bundle_constructed(opp_id, 25.0, 150.0, 19500100);
        assert_eq!(bundle_id, 0);

        telemetry.record_bundle_submitted(bundle_id, 6, 25.0, 150.0);
        telemetry.record_bundle_accepted(bundle_id, "flashbots", 45);

        let stats = telemetry.get_stats();
        assert_eq!(stats.bundles_accepted, 1);
    }
}
