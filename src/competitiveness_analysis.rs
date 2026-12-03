/// MEV Competitiveness Audit Analysis
///
/// Post-block analysis to detect competitor captures and generate competitiveness report.
/// Compares our submitted bundles with on-chain transactions to determine if we lost
/// opportunities to other searchers.

use crate::competitiveness_audit::{CompetitivenessAudit};
use std::collections::HashMap;
use serde::Serialize;

/// Estimated bribe from on-chain transaction
#[derive(Debug, Clone)]
pub struct OnChainBriber {
    pub tx_hash: String,
    pub profit_estimate_usd: f32,
    pub bribe_estimate_usd: f32,
    pub gas_price_gwei: f32,
    pub calldata: Option<String>,
}

/// Post-block analysis results
#[derive(Debug, Clone, Serialize)]
pub struct BlockAnalysisResult {
    pub block_number: u64,
    pub our_bundles_submitted: u64,
    pub our_bundles_accepted: u64,
    pub our_bundles_included: u64,
    pub competitor_captures_detected: u64,
    pub lost_to_higher_bribe: u64,
    pub lost_to_timing: u64,
    pub lost_to_better_route: u64,
    pub lost_to_unknown: u64,
    pub win_rate: f32,  // % of opportunities we won
    pub avg_loss_margin: f32,  // Average profit delta when we lost
}

/// Competitiveness analysis engine
pub struct CompetitivenessAnalyzer {
    audit: std::sync::Arc<CompetitivenessAudit>,
}

impl CompetitivenessAnalyzer {
    pub fn new(audit: std::sync::Arc<CompetitivenessAudit>) -> Self {
        Self { audit }
    }
    
    /// Analyze a block post-execution
    pub fn analyze_block(&self, block_number: u64) -> BlockAnalysisResult {
        let metrics = self.audit.get_all_block_metrics();
        let current = metrics.iter()
            .find(|m| m.block_number == block_number)
            .cloned();
        
        if let Some(m) = current {
            let total_attempted = m.bundles_submitted;
            let total_won = m.total_bundles_won;
            let captures = m.competitor_captures;
            
            let win_rate = if total_attempted > 0 {
                (total_won as f32 / total_attempted as f32) * 100.0
            } else {
                0.0
            };
            
            BlockAnalysisResult {
                block_number,
                our_bundles_submitted: total_attempted,
                our_bundles_accepted: m.bundles_accepted,
                our_bundles_included: total_won,
                competitor_captures_detected: captures,
                lost_to_higher_bribe: 0,
                lost_to_timing: 0,
                lost_to_better_route: 0,
                lost_to_unknown: captures,
                win_rate,
                avg_loss_margin: 0.0,
            }
        } else {
            BlockAnalysisResult {
                block_number,
                our_bundles_submitted: 0,
                our_bundles_accepted: 0,
                our_bundles_included: 0,
                competitor_captures_detected: 0,
                lost_to_higher_bribe: 0,
                lost_to_timing: 0,
                lost_to_better_route: 0,
                lost_to_unknown: 0,
                win_rate: 0.0,
                avg_loss_margin: 0.0,
            }
        }
    }
    
    /// Generate competitiveness summary
    pub fn generate_summary(&self) -> CompetitivenessSummary {
        let stats = self.audit.get_statistics();
        let _submissions = self.audit.get_submissions();
        let captures = self.audit.get_competitor_captures();
        let builders = self.audit.get_builder_metrics();
        
        let total_lost_to_bribe = captures.iter()
            .filter(|c| c.loss_reason == "higher_bribe")
            .count() as u64;
        
        let total_lost_to_timing = captures.iter()
            .filter(|c| c.loss_reason == "faster_timing")
            .count() as u64;
        
        let total_lost_to_route = captures.iter()
            .filter(|c| c.loss_reason == "better_route")
            .count() as u64;
        
        let avg_loss_margin = if !captures.is_empty() {
            captures.iter()
                .map(|c| c.competitor_profit_estimate_usd - c.our_estimated_profit_usd)
                .sum::<f32>() / captures.len() as f32
        } else {
            0.0
        };
        
        // Calculate builder rankings
        let mut builder_scores: HashMap<String, f32> = HashMap::new();
        for builder in &builders {
            let score = (builder.acceptance_rate * 0.5) + (builder.inclusion_rate * 0.5);
            builder_scores.insert(builder.builder_name.clone(), score);
        }
        
        CompetitivenessSummary {
            total_blocks_analyzed: stats.total_blocks,
            total_opportunities: stats.total_opportunities_detected,
            total_bundles_submitted: stats.total_bundles_submitted,
            total_bundles_accepted: stats.total_bundles_accepted,
            submission_acceptance_rate: stats.submission_acceptance_rate,
            total_bundles_included: stats.total_bundles_included,
            inclusion_rate: stats.inclusion_rate,
            total_competitor_captures: stats.total_competitor_captures,
            win_rate: stats.profit_capture_rate,
            
            lost_to_higher_bribe: total_lost_to_bribe,
            lost_to_timing: total_lost_to_timing,
            lost_to_better_route: total_lost_to_route,
            avg_loss_margin_usd: avg_loss_margin,
            
            avg_bribe_percentage: stats.avg_bribe_percentage,
            avg_estimated_profit: stats.avg_estimated_profit_usd,
            total_actual_profit: stats.total_actual_profit_usd,
            avg_actual_profit: stats.avg_actual_profit_usd,
            
            top_builder: builders.iter()
                .max_by(|a, b| a.acceptance_rate.partial_cmp(&b.acceptance_rate).unwrap())
                .map(|b| b.builder_name.clone()),
            builder_rankings: builder_scores,
        }
    }
}

/// Competitiveness summary for report generation
#[derive(Debug, Clone, Serialize)]
pub struct CompetitivenessSummary {
    pub total_blocks_analyzed: u64,
    pub total_opportunities: u64,
    pub total_bundles_submitted: u64,
    pub total_bundles_accepted: u64,
    pub submission_acceptance_rate: f32,
    pub total_bundles_included: u64,
    pub inclusion_rate: f32,
    pub total_competitor_captures: u64,
    pub win_rate: f32,
    
    pub lost_to_higher_bribe: u64,
    pub lost_to_timing: u64,
    pub lost_to_better_route: u64,
    pub avg_loss_margin_usd: f32,
    
    pub avg_bribe_percentage: f32,
    pub avg_estimated_profit: f32,
    pub total_actual_profit: f32,
    pub avg_actual_profit: f32,
    
    pub top_builder: Option<String>,
    pub builder_rankings: HashMap<String, f32>,
}

impl CompetitivenessSummary {
    pub fn competitiveness_level(&self) -> CompetitivenessLevel {
        match self.win_rate {
            wr if wr >= 80.0 => CompetitivenessLevel::VeryCompetitive,
            wr if wr >= 60.0 => CompetitivenessLevel::Competitive,
            wr if wr >= 40.0 => CompetitivenessLevel::Moderate,
            wr if wr >= 20.0 => CompetitivenessLevel::SlightlyCompetitive,
            _ => CompetitivenessLevel::NotCompetitive,
        }
    }
    
    pub fn recommendations(&self) -> Vec<String> {
        let mut recommendations = Vec::new();
        
        // Bribe strategy recommendations
        if self.lost_to_higher_bribe > (self.total_competitor_captures / 3) {
            recommendations.push(
                format!("🎯 BRIBE STRATEGY: {:.1}% of losses due to higher bribes. Increase bribe curve by 5-10%",
                    (self.lost_to_higher_bribe as f32 / self.total_competitor_captures as f32) * 100.0
                )
            );
        }
        
        if self.avg_bribe_percentage > 35.0 {
            recommendations.push(
                format!("⚠️ BRIBE OPTIMIZATION: Current avg bribe {:.1}% is high. Consider more selective bribe curve or route filtering",
                    self.avg_bribe_percentage
                )
            );
        }
        
        // Timing recommendations
        if self.lost_to_timing > (self.total_competitor_captures / 3) {
            recommendations.push(
                "⏱️ TIMING: Faster competitors detected. Review wave submission timing and consider earlier submission".to_string()
            );
        }
        
        // Builder recommendations
        if self.submission_acceptance_rate < 80.0 {
            recommendations.push(
                format!("🏗️ BUILDER RANKING: Acceptance rate {:.1}% is below target. Reprioritize builders by live performance",
                    self.submission_acceptance_rate
                )
            );
        }
        
        // Route discovery recommendations
        if self.lost_to_better_route > (self.total_competitor_captures / 4) {
            recommendations.push(
                "🛣️ ROUTE DISCOVERY: Competitors finding better routes. Review cycle detection and liquidity analysis".to_string()
            );
        }
        
        // Profit margin recommendations
        if self.avg_actual_profit < 50.0 && self.total_bundles_included > 10 {
            recommendations.push(
                format!("💰 PROFITABILITY: Avg profit ${:.2} is low. Review simulation accuracy or increase opportunity detection",
                    self.avg_actual_profit
                )
            );
        }
        
        // Volume recommendations
        if self.total_opportunities < 100 {
            recommendations.push(
                "📊 VOLUME: Low opportunity detection (<100 over test period). Expand strategy scope or adjust filters".to_string()
            );
        }
        
        recommendations
    }
}

/// Competitiveness classification
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompetitivenessLevel {
    VeryCompetitive,      // >= 80% win rate
    Competitive,          // 60-80% win rate
    Moderate,             // 40-60% win rate
    SlightlyCompetitive,  // 20-40% win rate
    NotCompetitive,       // < 20% win rate
}

impl std::fmt::Display for CompetitivenessLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VeryCompetitive => write!(f, "🟢 VERY COMPETITIVE"),
            Self::Competitive => write!(f, "🟢 COMPETITIVE"),
            Self::Moderate => write!(f, "🟡 MODERATE"),
            Self::SlightlyCompetitive => write!(f, "🟠 SLIGHTLY COMPETITIVE"),
            Self::NotCompetitive => write!(f, "🔴 NOT COMPETITIVE"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_competitiveness_level_classification() {
        let mut summary = create_test_summary();
        
        summary.win_rate = 85.0;
        assert_eq!(summary.competitiveness_level(), CompetitivenessLevel::VeryCompetitive);
        
        summary.win_rate = 70.0;
        assert_eq!(summary.competitiveness_level(), CompetitivenessLevel::Competitive);
        
        summary.win_rate = 30.0;
        assert_eq!(summary.competitiveness_level(), CompetitivenessLevel::SlightlyCompetitive);
    }
    
    fn create_test_summary() -> CompetitivenessSummary {
        CompetitivenessSummary {
            total_blocks_analyzed: 200,
            total_opportunities: 1500,
            total_bundles_submitted: 800,
            total_bundles_accepted: 752,
            submission_acceptance_rate: 94.0,
            total_bundles_included: 550,
            inclusion_rate: 75.0,
            total_competitor_captures: 150,
            win_rate: 68.0,
            lost_to_higher_bribe: 60,
            lost_to_timing: 50,
            lost_to_better_route: 30,
            avg_loss_margin_usd: 42.5,
            avg_bribe_percentage: 18.5,
            avg_estimated_profit: 325.0,
            total_actual_profit: 150000.0,
            avg_actual_profit: 272.0,
            top_builder: Some("flashbots".to_string()),
            builder_rankings: HashMap::new(),
        }
    }
}
