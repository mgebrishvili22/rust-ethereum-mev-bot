/// MEV Competitiveness Audit Integration
/// 
/// Lightweight wrapper for recording events from the main execution pipeline.
/// Designed to minimize overhead in the hot path.

use crate::competitiveness_test_harness::CompetitivenessTestHarness;
use std::sync::Arc;
use parking_lot::Mutex;
use once_cell::sync::Lazy;

// Global audit harness - initialized on first use
pub static AUDIT_HARNESS: Lazy<Arc<Mutex<Option<CompetitivenessTestHarness>>>> = 
    Lazy::new(|| Arc::new(Mutex::new(None)));

/// Initialize the audit harness for a test run
pub fn initialize_audit_harness() {
    let mut harness = AUDIT_HARNESS.lock();
    *harness = Some(CompetitivenessTestHarness::new());
}

/// Returns true when audit harness is initialized
pub fn is_audit_initialized() -> bool {
    AUDIT_HARNESS.lock().is_some()
}

/// Record an opportunity detection event
pub fn record_opportunity_detected(strategy_name: &str, estimated_profit_usd: f32, block_number: u64) -> Option<u64> {
    if let Some(harness) = AUDIT_HARNESS.lock().as_mut() {
        return Some(harness.record_opportunity(strategy_name, estimated_profit_usd, block_number));
    }
    None
}

/// Record routes discovered for an opportunity
pub fn record_routes_discovered(opportunity_id: u64, route_count: u32) {
    if let Some(harness) = AUDIT_HARNESS.lock().as_mut() {
        harness.record_routes(opportunity_id, route_count);
    }
}

/// Record a bundle being constructed
pub fn record_bundle_constructed(
    opportunity_id: u64,
    bribe_percentage: f32,
    estimated_profit_usd: f32,
    target_block: u64,
) -> Option<u64> {
    if let Some(harness) = AUDIT_HARNESS.lock().as_mut() {
        return Some(harness.record_bundle(opportunity_id, bribe_percentage, estimated_profit_usd, target_block));
    }
    None
}

/// Record a bundle being submitted
pub fn record_bundle_submitted(
    bundle_id: u64,
    builder_count: u32,
    bribe_percentage: f32,
    estimated_profit_usd: f32,
) {
    if let Some(harness) = AUDIT_HARNESS.lock().as_mut() {
        harness.record_submission(bundle_id, builder_count, bribe_percentage, estimated_profit_usd);
    }
}

/// Record bundle acceptance by a builder
pub fn record_bundle_accepted(
    bundle_id: u64,
    builder_name: &str,
    latency_ms: u64,
) {
    if let Some(harness) = AUDIT_HARNESS.lock().as_mut() {
        harness.record_acceptance(bundle_id, builder_name, latency_ms);
    }
}

/// Record bundle inclusion on-chain
pub fn record_bundle_included(
    bundle_id: u64,
    block_number: u64,
    included_by_relay: &str,
    actual_profit_usd: f32,
    expected_profit_usd: f32,
) {
    if let Some(harness) = AUDIT_HARNESS.lock().as_mut() {
        harness.record_inclusion(bundle_id, block_number, included_by_relay, actual_profit_usd, expected_profit_usd);
    }
}

/// Record a lost opportunity with full loss details
pub fn record_opportunity_lost(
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
    if let Some(harness) = AUDIT_HARNESS.lock().as_mut() {
        harness.record_loss(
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
    }
}

/// Get the current test report
pub fn get_test_report() -> Option<crate::final_audit_report::FinalAuditReport> {
    AUDIT_HARNESS.lock().as_ref().map(|harness| harness.generate_report())
}

/// Export the report to markdown
pub fn export_report_to_markdown(path: &str) -> std::io::Result<()> {
    if let Some(harness) = AUDIT_HARNESS.lock().as_ref() {
        harness.export_report_markdown(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_audit_integration() {
        initialize_audit_harness();
        
        // Simulate a test run
        record_opportunity_detected("cyclic", 150.0, 19500000);
        record_routes_discovered(0, 25);
        record_bundle_constructed(0, 3.5, 150.0, 19500100);
        record_bundle_submitted(0, 6, 3.5, 150.0);
        record_bundle_accepted(0, "flashbots", 45);
        record_bundle_included(0, 19500100, "flashbots", 150.50, 150.0);
        
        let report = get_test_report();
        assert!(report.is_some());
    }
}
