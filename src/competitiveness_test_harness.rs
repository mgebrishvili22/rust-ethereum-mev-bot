/// Competitiveness Test Integration System
///
/// Unified interface for running end-to-end competitiveness tests.
/// Coordinates audit collection, telemetry, loss detection, and report generation.

use crate::competitiveness_audit::CompetitivenessAudit;
use crate::competitiveness_analysis::CompetitivenessAnalyzer;
use crate::competitiveness_telemetry::CompetitivenessTelemetry;
use crate::loss_detection::LossDetector;
use crate::final_audit_report::AuditReportGenerator;
use std::sync::Arc;
use std::fs;
use tracing::info;

/// Main test harness for running competitiveness tests
pub struct CompetitivenessTestHarness {
    pub audit: Arc<CompetitivenessAudit>,
    pub telemetry: CompetitivenessTelemetry,
    pub loss_detector: LossDetector,
}

impl CompetitivenessTestHarness {
    /// Initialize new test harness
    pub fn new() -> Self {
        let audit = Arc::new(CompetitivenessAudit::new());
        let telemetry = CompetitivenessTelemetry::new(audit.clone());
        let loss_detector = LossDetector::new();

        info!("[TEST] Competitiveness Test Harness initialized");

        Self {
            audit,
            telemetry,
            loss_detector,
        }
    }

    /// Record a detected opportunity
    pub fn record_opportunity(
        &mut self,
        strategy_type: &str,
        estimated_profit_usd: f32,
        block_number: u64,
    ) -> u64 {
        self.telemetry.record_opportunity_detected(
            strategy_type,
            estimated_profit_usd,
            block_number,
        )
    }

    /// Record routes discovered
    pub fn record_routes(&mut self, opportunity_id: u64, route_count: u32) {
        self.telemetry.record_routes_generated(opportunity_id, route_count);
    }

    /// Record bundle construction
    pub fn record_bundle(
        &mut self,
        opportunity_id: u64,
        bribe_percentage: f32,
        estimated_profit_usd: f32,
        target_block: u64,
    ) -> u64 {
        self.telemetry.record_bundle_constructed(
            opportunity_id,
            bribe_percentage,
            estimated_profit_usd,
            target_block,
        )
    }

    /// Record bundle submission
    pub fn record_submission(
        &mut self,
        bundle_id: u64,
        builder_count: u32,
        bribe_percentage: f32,
        estimated_profit_usd: f32,
    ) {
        self.telemetry
            .record_bundle_submitted(bundle_id, builder_count, bribe_percentage, estimated_profit_usd);
    }

    /// Record bundle acceptance
    pub fn record_acceptance(
        &mut self,
        bundle_id: u64,
        builder_name: &str,
        latency_ms: u64,
    ) {
        self.telemetry
            .record_bundle_accepted(bundle_id, builder_name, latency_ms);
    }

    /// Record bundle inclusion on-chain
    pub fn record_inclusion(
        &mut self,
        bundle_id: u64,
        block_number: u64,
        relay_name: &str,
        actual_profit_usd: f32,
        expected_profit_usd: f32,
    ) {
        self.telemetry.record_bundle_included(
            bundle_id,
            block_number,
            relay_name,
            actual_profit_usd,
            expected_profit_usd,
        );
    }

    /// Record competitor capture with automatic loss detection
    pub fn record_loss(
        &mut self,
        opportunity_id: u64,
        bundle_id: u64,
        block_number: u64,
        our_profit_estimate: f32,
        our_bribe_percentage: f32,
        competitor_gas_price: f32,
        competitor_value_extracted: f32,
        our_submission_latency_ms: u64,
        competitor_submission_estimate_ms: u64,
    ) {
        // Detect loss reason
        let loss_analysis = self.loss_detector.detect_loss(
            opportunity_id,
            bundle_id,
            block_number,
            our_profit_estimate,
            our_bribe_percentage,
            competitor_gas_price,
            competitor_value_extracted,
            our_submission_latency_ms,
            competitor_submission_estimate_ms,
        );

        // Record in audit system
        self.telemetry.record_competitor_capture(
            bundle_id,
            our_profit_estimate,
            competitor_value_extracted,
            &loss_analysis.loss_reason,
        );
    }

    /// Get current test statistics
    pub fn get_stats(&self) -> CompetitivenessTestStats {
        let telemetry_stats = self.telemetry.get_stats();
        let loss_stats = self.loss_detector.get_loss_statistics();

        CompetitivenessTestStats {
            opportunities_detected: telemetry_stats.total_opportunities_detected,
            opportunities_acted_on: telemetry_stats.opportunities_bundled,
            bundles_submitted: telemetry_stats.opportunities_bundled,
            bundles_accepted: telemetry_stats.bundles_accepted,
            bundles_included: telemetry_stats.bundles_included,
            win_rate_percent: telemetry_stats.win_rate,
            opportunities_lost: loss_stats.total_losses,
            lost_to_higher_bribe: loss_stats.lost_to_higher_bribe,
            lost_to_timing: loss_stats.lost_to_timing,
            lost_to_routing: loss_stats.lost_to_routing,
            avg_bribe_rate_percent: telemetry_stats.average_bribe_percentage,
            total_profit_captured: telemetry_stats.total_captured_profit,
            avg_profit_per_bundle: telemetry_stats.average_profit_per_bundle,
            pending_bundles: telemetry_stats.pending_bundles_count,
        }
    }

    /// Generate final competitiveness report
    pub fn generate_report(&self) -> crate::final_audit_report::FinalAuditReport {
        let analyzer = CompetitivenessAnalyzer::new(self.audit.clone());
        let generator = AuditReportGenerator::new(analyzer);
        generator.generate()
    }

    /// Export report to markdown file
    pub fn export_report_markdown(&self, output_path: &str) -> std::io::Result<()> {
        let report = self.generate_report();
        let analyzer = CompetitivenessAnalyzer::new(self.audit.clone());
        let generator = AuditReportGenerator::new(analyzer);
        
        // Get the base markdown
        let mut markdown = generator.format_markdown(&report);
        
        // Add engineering recommendations section
        let loss_stats = self.loss_detector.get_loss_statistics();
        let recommendations = self.generate_engineering_recommendations(&report, &loss_stats);
        
        markdown.push_str("\n## Engineering Recommendations\n\n");
        markdown.push_str(&recommendations);
        
        fs::write(output_path, markdown)?;
        info!("[TEST] Report exported to {}", output_path);
        Ok(())
    }

    /// Generate specific engineering recommendations
    fn generate_engineering_recommendations(
        &self,
        report: &crate::final_audit_report::FinalAuditReport,
        loss_stats: &crate::loss_detection::LossStatistics,
    ) -> String {
        let mut recommendations = String::new();
        
        // Analyze where we're losing and recommend fixes
        
        // 1. Bribe strategy recommendations
        if loss_stats.lost_to_higher_bribe > (loss_stats.total_losses / 3) {
            let pct = (loss_stats.lost_to_higher_bribe as f32 / loss_stats.total_losses as f32) * 100.0;
            recommendations.push_str(&format!(
                "### 1. Bribe Strategy Optimization (Priority: HIGH)\n\n\
                **Current Situation:** {:.1}% of losses ({}/{}) are due to competitors offering higher bribes.\n\n\
                **Recommendation:** Adjust the bribe curve upward by 5-10 percentage points across all profit ranges.\n\n\
                **Action Items:**\n\
                - Review AdaptiveBribeEngine constants in src/bundle_race_engine.rs\n\
                - Current curve: <$20→15%, $20-$100→25%, $100-$500→35%, >$500→45%\n\
                - Recommended adjustment: <$20→20%, $20-$100→30-35%, $100-$500→40-45%, >$500→50%\n\
                - Test with incremental increases (2-3% at a time)\n\n\
                **Expected Impact:** 5-15% improvement in win rate if this is the dominant loss factor.\n\n",
                pct, loss_stats.lost_to_higher_bribe, loss_stats.total_losses
            ));
        } else if report.competitiveness_summary.avg_bribe_percentage < 15.0 {
            recommendations.push_str(
                "### 1. Bribe Strategy Evaluation (Priority: MEDIUM)\n\n\
                **Current Situation:** Average bribe rate is only {:.1}%, which is conservative.\n\n\
                **Recommendation:** Consider increasing bribe curve, as you may have headroom to win more opportunities.\n\n\
                **Action Items:**\n\
                - Analyze profit distribution in this test\n\
                - If most opportunities are low-profit (<$50), current bribe % may be appropriate\n\
                - If many high-profit opportunities (>$100), increase curve by 5-10%\n\n\
                **Expected Impact:** Potential 3-8% win rate improvement with modest cost increase.\n\n"
            );
        }

        // 2. Timing recommendations
        if loss_stats.lost_to_timing > (loss_stats.total_losses / 3) {
            let pct = (loss_stats.lost_to_timing as f32 / loss_stats.total_losses as f32) * 100.0;
            recommendations.push_str(&format!(
                "### 2. Submission Timing Optimization (Priority: HIGH)\n\n\
                **Current Situation:** {:.1}% of losses ({}/{}) are due to faster competitor submissions.\n\n\
                **Recommendation:** Implement earlier submission windows in the block lifecycle.\n\n\
                **Action Items:**\n\
                - Review WaveSubmissionExecutor wave timings in src/bundle_race_integration.rs\n\
                - Current waves: Early (0-40%), Mid (40-60%), Late (60-100% of slot)\n\
                - Modify to: Early (0-30%), Mid (30-50%), Late (50-100%)\n\
                - Consider adding a \"super-early\" wave at 0-10% for time-sensitive opportunities\n\
                - Reduce delay between detecting opportunity and first submission by 50-100ms\n\n\
                **Expected Impact:** 10-20% reduction in timing-related losses.\n\n",
                pct, loss_stats.lost_to_timing, loss_stats.total_losses
            ));
        } else if report.detailed_analysis.bundle_performance.inclusion_rate < 70.0 {
            recommendations.push_str(
                "### 2. Submission Strategy Review (Priority: MEDIUM)\n\n\
                **Current Situation:** Inclusion rate is {:.1}%, below the 80%+ target.\n\n\
                **Recommendation:** Review builder ordering and wave strategy.\n\n\
                **Action Items:**\n\
                - Check BuilderRelayManager rankings - are they updated dynamically?\n\
                - Verify WaveSubmissionExecutor is stopping early when bundle accepted\n\
                - Consider submitting to all builders in parallel rather than sequentially\n\n\
                **Expected Impact:** 5-10% improvement in inclusion rate.\n\n"
            );
        }

        // 3. Routing recommendations
        if loss_stats.lost_to_routing > (loss_stats.total_losses / 5) {
            let pct = (loss_stats.lost_to_routing as f32 / loss_stats.total_losses as f32) * 100.0;
            recommendations.push_str(&format!(
                "### 3. Route Discovery & Optimization (Priority: MEDIUM)\n\n\
                **Current Situation:** {:.1}% of losses ({}/{}) indicate competitors found better routes.\n\n\
                **Recommendation:** Enhance cycle detection and liquidity analysis.\n\n\
                **Action Items:**\n\
                - Review route generation algorithm (execution_plan assembly)\n\
                - Add multi-hop cycles (3-4 hops) in addition to current 2-hop opportunities\n\
                - Implement dynamic liquidity updates from latest blocks\n\
                - Consider using historical price data to identify stale pools\n\
                - Benchmark route quality against known competitors\n\n\
                **Expected Impact:** 3-8% improvement from better opportunity detection.\n\n",
                pct, loss_stats.lost_to_routing, loss_stats.total_losses
            ));
        }

        // 4. Builder strategy recommendations
        if report.detailed_analysis.bundle_performance.acceptance_rate < 85.0 {
            recommendations.push_str(&format!(
                "### 4. Builder Strategy Optimization (Priority: HIGH)\n\n\
                **Current Situation:** Builder acceptance rate is {:.1}%, below target of 90%+.\n\n\
                **Recommendation:** Dynamically adjust builder prioritization based on live performance.\n\n\
                **Action Items:**\n\
                - Implement BuilderRankingTracker in the main event loop\n\
                - Track each builder's acceptance rate for this session\n\
                - Reorder builders every 50 blocks based on live metrics\n\
                - Prioritize builders: Flashbots → MEV-Relay → MEV-bloXroute → Eden → Bloxroute → Lido\n\
                - Fall back to secondaries faster if primary is cold\n\n\
                **Expected Impact:** 5-10% improvement in acceptance rate, leading to 3-5% better inclusion rate.\n\n",
                report.detailed_analysis.bundle_performance.acceptance_rate
            ));
        }

        // 5. Filtering and simulation recommendations
        if report.detailed_analysis.profitability_analysis.avg_profit_per_bundle_usd < 100.0 {
            recommendations.push_str(
                "### 5. Opportunity Filtering and Profit Validation (Priority: MEDIUM)\n\n\
                **Current Situation:** Average profit per bundle is low, suggesting either:\n\
                - Simulation model is too generous (overestimating profits)\n\
                - Filtering is too permissive (accepting marginal opportunities)\n\n\
                **Recommendation:** Implement stricter filtering and validation.\n\n\
                **Action Items:**\n\
                - Add post-simulation validation: require actual profit >= 50% of simulated\n\
                - Increase minimum profit threshold from current config\n\
                - Filter out opportunities with high variance in simulation results\n\
                - Add slippage estimation buffer (2-5% above current worst-case)\n\n\
                **Expected Impact:** Higher quality opportunities, better win metrics, lower failed attempts.\n\n"
            );
        }

        // 6. Overall strategy assessment
        recommendations.push_str("### 6. Overall Strategy Assessment\n\n");
        
        if report.competitiveness_summary.win_rate >= 80.0 {
            recommendations.push_str(
                "**Assessment:** EXCELLENT - Your bot is highly competitive.\n\n\
                **Recommendation:** Focus on stability and operational excellence. Continue monitoring and \
                make incremental optimizations in the areas above. Your bribe and timing strategies are working well.\n\n"
            );
        } else if report.competitiveness_summary.win_rate >= 60.0 {
            recommendations.push_str(
                "**Assessment:** GOOD - Your bot is competitive but has room for improvement.\n\n\
                **Recommendation:** Prioritize the HIGH-priority items above. Focus on dominant loss reason \
                (bribe vs timing vs routing) and make targeted improvements there. Expect 10-20% win rate \
                boost from addressing the top issue.\n\n"
            );
        } else if report.competitiveness_summary.win_rate >= 40.0 {
            recommendations.push_str(
                "**Assessment:** MODERATE - Your bot needs significant optimization.\n\n\
                **Recommendation:** Implement all HIGH-priority recommendations above. Consider a comprehensive \
                review of the bribe curve, timing strategy, and routing algorithm. May also want to investigate \
                if there are simulation mismatches or unusual operational issues.\n\n"
            );
        } else {
            recommendations.push_str(
                "**Assessment:** POOR - Your bot is not yet competitive.\n\n\
                **Recommendation:** This may be a test environment issue or fundamental strategy problem. \
                Recommend:\n\
                1. Verify test parameters (RPC quality, network conditions)\n\
                2. Review if bot is actually submitting bundles\n\
                3. Check bribe calculation and route quality\n\
                4. Consider enabling logging to understand where bundles are being rejected\n\n"
            );
        }

        recommendations.push_str("---\n\n");
        recommendations.push_str("**Next Steps:**\n");
        recommendations.push_str("1. Implement highest-priority changes from above\n");
        recommendations.push_str("2. Run another 200-block test\n");
        recommendations.push_str("3. Compare metrics to this baseline\n");
        recommendations.push_str("4. Iterate on the top improvement levers\n\n");
        recommendations.push_str("Expected timeline to major improvements: 4-8 hours of focused optimization.\n");

        recommendations
    }
}

impl Default for CompetitivenessTestHarness {
    fn default() -> Self {
        Self::new()
    }
}

/// Test statistics snapshot
#[derive(Debug, Clone)]
pub struct CompetitivenessTestStats {
    pub opportunities_detected: u64,
    pub opportunities_acted_on: u64,
    pub bundles_submitted: u64,
    pub bundles_accepted: u64,
    pub bundles_included: u64,
    pub win_rate_percent: f32,
    pub opportunities_lost: u64,
    pub lost_to_higher_bribe: u64,
    pub lost_to_timing: u64,
    pub lost_to_routing: u64,
    pub avg_bribe_rate_percent: f32,
    pub total_profit_captured: f32,
    pub avg_profit_per_bundle: f32,
    pub pending_bundles: u64,
}

impl CompetitivenessTestStats {
    pub fn summary_line(&self) -> String {
        format!(
            "Win Rate: {:.1}% | Bundles: {}/{} | Profit: ${:.2} | Avg Bribe: {:.1}% | Losses: {} (bribe:{}, timing:{}, routing:{})",
            self.win_rate_percent,
            self.bundles_included,
            self.bundles_submitted,
            self.total_profit_captured,
            self.avg_bribe_rate_percent,
            self.opportunities_lost,
            self.lost_to_higher_bribe,
            self.lost_to_timing,
            self.lost_to_routing,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_harness_initialization() {
        let harness = CompetitivenessTestHarness::new();
        let stats = harness.get_stats();
        assert_eq!(stats.opportunities_detected, 0);
    }

    #[test]
    fn test_record_opportunity_flow() {
        let mut harness = CompetitivenessTestHarness::new();

        let opp_id = harness.record_opportunity("cyclic", 150.0, 19500000);
        harness.record_routes(opp_id, 3);
        let _bundle_id = harness.record_bundle(opp_id, 25.0, 150.0, 19500100);

        let stats = harness.get_stats();
        assert_eq!(stats.opportunities_detected, 1);
        assert_eq!(stats.bundles_submitted, 1);
    }
}
