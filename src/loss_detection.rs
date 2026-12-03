/// Loss Detection and Categorization Engine
///
/// Analyzes lost opportunities and categorizes the specific reason:
/// - Higher bribe offered by competitor
/// - Faster timing (submitted earlier)
/// - Better routing discovered by competitor
/// - Bundle rejection by builder
/// - Simulation mismatch
///
/// This module uses mempool and on-chain data to make determinations.

use serde::Serialize;
use tracing::info;

/// Reason a bundle/opportunity was lost
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum LossReason {
    /// Competitor offered higher bribe
    HigherBribe {
        our_bribe_pct: f32,
        competitor_bribe_pct: f32,
        difference: f32,
    },

    /// Competitor submitted faster
    FasterTiming {
        our_submission_ms: u64,
        competitor_submission_ms: u64,
        difference_ms: u64,
    },

    /// Competitor discovered better route
    BetterRoute {
        our_profit_usd: f32,
        competitor_profit_usd: f32,
        difference_usd: f32,
    },

    /// Bundle rejected by all builders
    BundleRejection {
        reason: String,
    },

    /// Simulation mismatch
    SimulationMismatch {
        simulated_profit: f32,
        actual_profit: f32,
        difference: f32,
    },

    /// Unknown reason
    Unknown {
        context: String,
    },
}

impl std::fmt::Display for LossReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LossReason::HigherBribe {
                our_bribe_pct,
                competitor_bribe_pct,
                difference,
            } => {
                write!(
                    f,
                    "Higher Bribe (ours: {:.1}%, theirs: {:.1}%, delta: {:.1}%)",
                    our_bribe_pct, competitor_bribe_pct, difference
                )
            }
            LossReason::FasterTiming {
                our_submission_ms,
                competitor_submission_ms,
                difference_ms,
            } => {
                write!(
                    f,
                    "Faster Timing (ours: {}ms, theirs: {}ms, delta: {}ms)",
                    our_submission_ms, competitor_submission_ms, difference_ms
                )
            }
            LossReason::BetterRoute {
                our_profit_usd,
                competitor_profit_usd,
                difference_usd,
            } => {
                write!(
                    f,
                    "Better Route (ours: ${:.2}, theirs: ${:.2}, delta: ${:.2})",
                    our_profit_usd, competitor_profit_usd, difference_usd
                )
            }
            LossReason::BundleRejection { reason } => {
                write!(f, "Bundle Rejection ({})", reason)
            }
            LossReason::SimulationMismatch {
                simulated_profit,
                actual_profit,
                difference,
            } => {
                write!(
                    f,
                    "Simulation Mismatch (sim: ${:.2}, actual: ${:.2}, delta: ${:.2})",
                    simulated_profit, actual_profit, difference
                )
            }
            LossReason::Unknown { context } => {
                write!(f, "Unknown ({})", context)
            }
        }
    }
}

/// Loss detection API
pub struct LossDetector {
    history: Vec<LossAnalysis>,
    max_history: usize,
}

/// Complete loss analysis record
#[derive(Debug, Clone, Serialize)]
pub struct LossAnalysis {
    pub opportunity_id: u64,
    pub bundle_id: u64,
    pub block_number: u64,
    pub our_profit_estimate: f32,
    pub our_bribe_percentage: f32,
    pub loss_reason: String,
    pub loss_reason_details: LossReasonDetails,
    pub detection_confidence: f32, // 0-100%
    pub timestamp: u64,
}

/// Detailed loss reason information
#[derive(Debug, Clone, Serialize)]
pub struct LossReasonDetails {
    pub category: String, // "bribe", "timing", "routing", "rejection", "simulation"
    pub competitor_value: f32,
    pub our_value: f32,
    pub difference: f32,
}

impl LossDetector {
    /// Create new loss detector
    pub fn new() -> Self {
        Self {
            history: Vec::new(),
            max_history: 10000,
        }
    }

    /// Detect loss reason by analyzing on-chain transaction and our submission
    pub fn detect_loss(
        &mut self,
        opportunity_id: u64,
        bundle_id: u64,
        block_number: u64,
        our_profit_estimate: f32,
        our_bribe_percentage: f32,
        competitor_tx_gas_price: f32,
        competitor_tx_value_extracted: f32,
        our_submission_latency_ms: u64,
        competitor_submission_time_estimate: u64,
    ) -> LossAnalysis {
        // Try to determine reason from available data
        let (loss_reason, category, confidence) = self.categorize_loss(
            our_profit_estimate,
            our_bribe_percentage,
            competitor_tx_gas_price,
            competitor_tx_value_extracted,
            our_submission_latency_ms,
            competitor_submission_time_estimate,
        );

        let loss_details = match loss_reason {
            LossReason::HigherBribe {
                our_bribe_pct,
                competitor_bribe_pct,
                difference,
            } => LossReasonDetails {
                category: category.clone(),
                competitor_value: competitor_bribe_pct,
                our_value: our_bribe_pct,
                difference,
            },
            LossReason::FasterTiming {
                our_submission_ms,
                competitor_submission_ms,
                difference_ms,
            } => LossReasonDetails {
                category: category.clone(),
                competitor_value: competitor_submission_ms as f32,
                our_value: our_submission_ms as f32,
                difference: difference_ms as f32,
            },
            LossReason::BetterRoute {
                our_profit_usd,
                competitor_profit_usd,
                difference_usd,
            } => LossReasonDetails {
                category: category.clone(),
                competitor_value: competitor_profit_usd,
                our_value: our_profit_usd,
                difference: difference_usd,
            },
            _ => LossReasonDetails {
                category: category.clone(),
                competitor_value: 0.0,
                our_value: 0.0,
                difference: 0.0,
            },
        };

        let analysis = LossAnalysis {
            opportunity_id,
            bundle_id,
            block_number,
            our_profit_estimate,
            our_bribe_percentage,
            loss_reason: loss_reason.to_string(),
            loss_reason_details: loss_details,
            detection_confidence: confidence,
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        };

        // Store in history
        self.history.push(analysis.clone());
        if self.history.len() > self.max_history {
            self.history.remove(0);
        }

        info!(
            "[LOSS_DETECTION] Bundle #{}: {} (confidence: {:.0}%)",
            bundle_id, analysis.loss_reason, confidence
        );

        analysis
    }

    /// Categorize loss reason from available data
    fn categorize_loss(
        &self,
        our_profit_estimate: f32,
        our_bribe_percentage: f32,
        competitor_tx_gas_price: f32,
        competitor_tx_value_extracted: f32,
        our_submission_latency_ms: u64,
        competitor_submission_time_estimate: u64,
    ) -> (LossReason, String, f32) {
        // Estimate competitor bribe percentage from gas price
        let estimated_competitor_bribe = self.estimate_bribe_from_gas(competitor_tx_gas_price);

        // Check if competitor clearly outbid us
        if estimated_competitor_bribe > our_bribe_percentage + 5.0 {
            return (
                LossReason::HigherBribe {
                    our_bribe_pct: our_bribe_percentage,
                    competitor_bribe_pct: estimated_competitor_bribe,
                    difference: estimated_competitor_bribe - our_bribe_percentage,
                },
                "higher_bribe".to_string(),
                85.0, // High confidence
            );
        }

        // Check if competitor beat us on timing
        if competitor_submission_time_estimate + 50 < our_submission_latency_ms {
            let difference = our_submission_latency_ms
                .saturating_sub(competitor_submission_time_estimate as u64);
            return (
                LossReason::FasterTiming {
                    our_submission_ms: our_submission_latency_ms,
                    competitor_submission_ms: competitor_submission_time_estimate,
                    difference_ms: difference,
                },
                "timing".to_string(),
                75.0, // Moderate-to-high confidence
            );
        }

        // Check if competitor extracted more value (better route)
        if competitor_tx_value_extracted > our_profit_estimate * 1.3 {
            return (
                LossReason::BetterRoute {
                    our_profit_usd: our_profit_estimate,
                    competitor_profit_usd: competitor_tx_value_extracted,
                    difference_usd: competitor_tx_value_extracted - our_profit_estimate,
                },
                "routing".to_string(),
                70.0, // Moderate confidence
            );
        }

        // Default to unknown with context
        (
            LossReason::Unknown {
                context: format!(
                    "Competitor bribe: ~{:.1}%, value: ${:.2}",
                    estimated_competitor_bribe, competitor_tx_value_extracted
                ),
            },
            "unknown".to_string(),
            50.0, // Low confidence
        )
    }

    /// Estimate bribe percentage from gas price
    fn estimate_bribe_from_gas(&self, gas_price_gwei: f32) -> f32 {
        // Rough heuristic: map gas price to bribe percentage
        // This is simplified; actual implementation would use more precise mapping
        match gas_price_gwei {
            gp if gp < 30.0 => 10.0,
            gp if gp < 50.0 => 15.0,
            gp if gp < 100.0 => 25.0,
            gp if gp < 200.0 => 35.0,
            gp if gp < 500.0 => 45.0,
            _ => 50.0,
        }
    }

    /// Get loss statistics
    pub fn get_loss_statistics(&self) -> LossStatistics {
        if self.history.is_empty() {
            return LossStatistics::default();
        }

        let total_losses = self.history.len();

        let higher_bribe_count = self
            .history
            .iter()
            .filter(|l| l.loss_reason_details.category == "higher_bribe")
            .count();

        let timing_count = self
            .history
            .iter()
            .filter(|l| l.loss_reason_details.category == "timing")
            .count();

        let routing_count = self
            .history
            .iter()
            .filter(|l| l.loss_reason_details.category == "routing")
            .count();

        let avg_margin = self
            .history
            .iter()
            .map(|l| l.loss_reason_details.difference)
            .sum::<f32>()
            / total_losses as f32;

        let total_lost_value: f32 = self.history.iter().map(|l| l.loss_reason_details.difference).sum();

        LossStatistics {
            total_losses: total_losses as u64,
            lost_to_higher_bribe: higher_bribe_count as u64,
            lost_to_timing: timing_count as u64,
            lost_to_routing: routing_count as u64,
            avg_loss_margin: avg_margin,
            total_lost_value,
            dominant_loss_reason: self.get_dominant_loss_reason(),
        }
    }

    /// Get dominant loss reason
    fn get_dominant_loss_reason(&self) -> String {
        if self.history.is_empty() {
            return "N/A".to_string();
        }

        let mut categories: std::collections::HashMap<String, u32> =
            std::collections::HashMap::new();

        for loss in &self.history {
            *categories
                .entry(loss.loss_reason_details.category.clone())
                .or_insert(0) += 1;
        }

        categories
            .into_iter()
            .max_by_key(|(_, count)| *count)
            .map(|(cat, _)| cat)
            .unwrap_or_else(|| "unknown".to_string())
    }

    /// Get recent losses
    pub fn get_recent_losses(&self, count: usize) -> Vec<LossAnalysis> {
        self.history
            .iter()
            .rev()
            .take(count)
            .cloned()
            .collect()
    }
}

impl Default for LossDetector {
    fn default() -> Self {
        Self::new()
    }
}

/// Loss statistics summary
#[derive(Debug, Clone, Default, Serialize)]
pub struct LossStatistics {
    pub total_losses: u64,
    pub lost_to_higher_bribe: u64,
    pub lost_to_timing: u64,
    pub lost_to_routing: u64,
    pub avg_loss_margin: f32,
    pub total_lost_value: f32,
    pub dominant_loss_reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_loss_detection_higher_bribe() {
        let mut detector = LossDetector::new();

        let analysis = detector.detect_loss(
            1,    // opportunity_id
            1,    // bundle_id
            19500000,
            100.0, // our_profit_estimate
            20.0,  // our_bribe_percentage
            150.0, // competitor_tx_gas_price
            120.0, // competitor_tx_value_extracted
            45,    // our_submission_latency_ms
            30,    // competitor_submission_time_estimate
        );

        assert_eq!(
            analysis.loss_reason_details.category,
            "higher_bribe"
        );
    }

    #[test]
    fn test_loss_statistics() {
        let mut detector = LossDetector::new();

        for i in 0..5 {
            detector.detect_loss(
                i,
                i,
                19500000 + i as u64,
                100.0 + i as f32,
                20.0,
                150.0,
                120.0,
                45,
                30,
            );
        }

        let stats = detector.get_loss_statistics();
        assert_eq!(stats.total_losses, 5);
    }
}
