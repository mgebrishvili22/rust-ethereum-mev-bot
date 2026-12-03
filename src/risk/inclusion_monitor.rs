/// Inclusion Monitor - Real-time competitive feedback loop
/// Based on Aristotle's First Principles: 
/// 1. MEV is an auction.
/// 2. Inclusion is the only validation of success.
/// 3. Bribes must be dynamic, not static.

use crate::audit_integration::AUDIT_HARNESS;
use crate::competitiveness_test_harness::{CompetitivenessTestHarness, CompetitivenessTestStats};
use tracing::{info, warn};

/// Dynamic strategy recommendation based on live performance
#[derive(Debug, Clone)]
pub struct InclusionRecommendation {
    pub bribe_multiplier: f64,       // 1.0 = no change, 1.1 = +10%
    pub gas_priority_boost_gwei: f64, // Extra priority fee
    pub simulation_depth_limit: u8,  // 0 = full, >0 = skip expensive checks
    pub urgency_level: UrgencyLevel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrgencyLevel {
    Normal,
    Competitive,
    Aggressive,
    Sniper,
}

pub struct InclusionMonitor {
    // We use the global AUDIT_HARNESS
}

impl InclusionMonitor {
    pub fn new() -> Self {
        Self {}
    }

    /// Get real-time recommendation based on the last N blocks
    pub fn get_recommendation(&self) -> InclusionRecommendation {
        let mut rec = InclusionRecommendation {
            bribe_multiplier: 1.0,
            gas_priority_boost_gwei: 0.0,
            simulation_depth_limit: 0,
            urgency_level: UrgencyLevel::Normal,
        };

        let harness_lock = AUDIT_HARNESS.lock();
        let Some(harness) = harness_lock.as_ref() else {
            return rec; // Audit not initialized
        };

        // Use explicit type and method call to resolve inference issues
        let stats = CompetitivenessTestHarness::get_stats(harness);
        
        // --- 1. BRIBE ADJUSTMENT ---
        // If we're losing > 30% of opportunities to higher bribes, increase multiplier
        if stats.opportunities_lost > 0 {
            let bribe_loss_pct = (stats.lost_to_higher_bribe as f32 / stats.opportunities_lost as f32) * 100.0;
            
            if bribe_loss_pct > 50.0 {
                rec.bribe_multiplier = 1.25; // Aggressive bump
                rec.urgency_level = UrgencyLevel::Aggressive;
                warn!("[INCLUSION] High bribe losses ({:.1}%). Increasing bribe multiplier to 1.25x", bribe_loss_pct);
            } else if bribe_loss_pct > 25.0 {
                rec.bribe_multiplier = 1.10; // Moderate bump
                rec.urgency_level = UrgencyLevel::Competitive;
                info!("[INCLUSION] Moderate bribe losses ({:.1}%). Increasing bribe multiplier to 1.10x", bribe_loss_pct);
            }
        }

        // --- 2. TIMING ADJUSTMENT ---
        // If we're losing to timing, we need to be faster. 
        // This means reducing simulation complexity or jumping the gun.
        if stats.opportunities_lost > 0 {
            let timing_loss_pct = (stats.lost_to_timing as f32 / stats.opportunities_lost as f32) * 100.0;
            
            if timing_loss_pct > 40.0 {
                rec.simulation_depth_limit = 2; // Skip deepest (slowest) checks
                rec.gas_priority_boost_gwei = 2.0; 
                rec.urgency_level = UrgencyLevel::Sniper;
                warn!("[INCLUSION] Critical timing losses ({:.1}%). Enabling SNIPER mode (speed > accuracy)", timing_loss_pct);
            } else if timing_loss_pct > 20.0 {
                rec.simulation_depth_limit = 1;
                rec.gas_priority_boost_gwei = 0.5;
                if rec.urgency_level == UrgencyLevel::Normal {
                    rec.urgency_level = UrgencyLevel::Competitive;
                }
                info!("[INCLUSION] Timing losses detected ({:.1}%). Boosting priority and reducing sim depth", timing_loss_pct);
            }
        }

        // --- 3. WIN RATE HEURISTIC ---
        // If win rate is extremely low, go into "Discovery Mode"
        if stats.bundles_submitted > 20 && stats.win_rate_percent < 5.0 {
            rec.bribe_multiplier = 1.5; // Throw money at it to see if it sticks
            rec.urgency_level = UrgencyLevel::Sniper;
            warn!("[INCLUSION] Extremely low win rate ({:.1}%). Forcing high bribes for discovery", stats.win_rate_percent);
        }

        rec
    }

    /// Log a summary of the current inclusion state
    pub fn log_status(&self) {
        let harness_lock = AUDIT_HARNESS.lock();
        if let Some(harness) = harness_lock.as_ref() {
            let stats = CompetitivenessTestHarness::get_stats(harness);
            info!("[INCLUSION_STATS] {}", stats.summary_line());
        }
    }
}

impl Default for InclusionMonitor {
    fn default() -> Self {
        Self::new()
    }
}
