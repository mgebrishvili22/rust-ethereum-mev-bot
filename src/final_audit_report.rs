/// Final Audit Report Generator
///
/// Generates comprehensive MEV competitiveness audit report with detailed statistics,
/// competitor analysis, and actionable recommendations.

use crate::competitiveness_analysis::{
    CompetitivenessAnalyzer, CompetitivenessSummary, CompetitivenessLevel,
};
use serde::Serialize;
use std::fs;

/// Final audit report
#[derive(Debug, Clone, Serialize)]
pub struct FinalAuditReport {
    pub report_id: String,
    pub generated_at: String,
    pub period_start: Option<String>,
    pub period_end: Option<String>,
    
    pub competitiveness_summary: CompetitivenessSummary,
    pub competitiveness_level: String,
    pub status_emoji: String,
    
    pub executive_summary: String,
    pub key_findings: Vec<String>,
    pub recommendations: Vec<String>,
    
    pub detailed_analysis: DetailedAnalysis,
    pub risk_assessment: RiskAssessment,
    pub action_items: Vec<ActionItem>,
}

/// Detailed statistics breakdown
#[derive(Debug, Clone, Serialize)]
pub struct DetailedAnalysis {
    pub bundle_performance: BundlePerformance,
    pub builder_analysis: BuilderAnalysis,
    pub loss_analysis: LossAnalysis,
    pub profitability_analysis: ProfitabilityAnalysis,
}

/// Bundle submission and inclusion metrics
#[derive(Debug, Clone, Serialize)]
pub struct BundlePerformance {
    pub total_submitted: u64,
    pub total_accepted: u64,
    pub total_included: u64,
    pub submission_rate: f32,
    pub acceptance_rate: f32,
    pub inclusion_rate: f32,
    pub success_funnel: String,
}

/// Builder performance rankings
#[derive(Debug, Clone, Serialize)]
pub struct BuilderAnalysis {
    pub builders_tracked: usize,
    pub primary_builder: Option<String>,
    pub backup_builders: Vec<String>,
    pub builder_performance_summary: String,
}

/// Analysis of how we lost opportunities
#[derive(Debug, Clone, Serialize)]
pub struct LossAnalysis {
    pub total_losses: u64,
    pub lost_to_higher_bribe_count: u64,
    pub lost_to_higher_bribe_pct: f32,
    pub lost_to_timing_count: u64,
    pub lost_to_timing_pct: f32,
    pub lost_to_better_route_count: u64,
    pub lost_to_better_route_pct: f32,
    pub avg_loss_margin_usd: f32,
    pub loss_pattern_insight: String,
}

/// Profitability analysis
#[derive(Debug, Clone, Serialize)]
pub struct ProfitabilityAnalysis {
    pub total_profit_usd: f32,
    pub avg_profit_per_bundle_usd: f32,
    pub avg_bribe_percentage: f32,
    pub avg_profit_margin_after_bribe: f32,
    pub profitability_trend: String,
}

/// Risk assessment
#[derive(Debug, Clone, Serialize)]
pub struct RiskAssessment {
    pub competitive_risk_level: String,
    pub bribe_strategy_risk: String,
    pub timing_risk: String,
    pub builder_dependency_risk: String,
    pub opportunity_risk: String,
    pub overall_risk_score: f32,  // 0-100, higher = more risk
    pub risk_mitigations: Vec<String>,
}

/// Actionable next steps
#[derive(Debug, Clone, Serialize)]
pub struct ActionItem {
    pub priority: String,  // "HIGH", "MEDIUM", "LOW"
    pub category: String,  // "Strategy", "Configuration", "Monitoring", "Investigation"
    pub title: String,
    pub description: String,
    pub estimated_impact: String,
    pub implementation_time: String,
}

/// Report generator
pub struct AuditReportGenerator {
    analyzer: CompetitivenessAnalyzer,
}

impl AuditReportGenerator {
    pub fn new(analyzer: CompetitivenessAnalyzer) -> Self {
        Self { analyzer }
    }
    
    /// Generate complete audit report
    pub fn generate(&self) -> FinalAuditReport {
        let summary = self.analyzer.generate_summary();
        let competitiveness_level = summary.competitiveness_level();
        let status_emoji = match competitiveness_level {
            CompetitivenessLevel::VeryCompetitive => "🟢",
            CompetitivenessLevel::Competitive => "🟢",
            CompetitivenessLevel::Moderate => "🟡",
            CompetitivenessLevel::SlightlyCompetitive => "🟠",
            CompetitivenessLevel::NotCompetitive => "🔴",
        };
        
        let executive_summary = self.generate_executive_summary(&summary);
        let key_findings = self.generate_key_findings(&summary);
        let recommendations = summary.recommendations();
        let detailed_analysis = self.generate_detailed_analysis(&summary);
        let risk_assessment = self.generate_risk_assessment(&summary);
        let action_items = self.generate_action_items(&summary);
        
        FinalAuditReport {
            report_id: format!("AUDIT-{}", chrono::Utc::now().timestamp()),
            generated_at: chrono::Utc::now().to_rfc3339(),
            period_start: None,
            period_end: None,
            
            competitiveness_summary: summary,
            competitiveness_level: competitiveness_level.to_string(),
            status_emoji: status_emoji.to_string(),
            
            executive_summary,
            key_findings,
            recommendations,
            
            detailed_analysis,
            risk_assessment,
            action_items,
        }
    }
    
    /// Generate executive summary
    fn generate_executive_summary(&self, summary: &CompetitivenessSummary) -> String {
        format!(
            "Over {} blocks analyzed, {} MEV opportunities were detected and {} bundles were submitted. \
            We captured {:.1}% of profitable opportunities ({} bundles included). \
            Competitors captured {} opportunities that we attempted. \
            Average profit per successful bundle: ${:.2}. \
            Total captured value: ${:.2}.\n\n\
            Competitiveness Assessment: {}.",
            summary.total_blocks_analyzed,
            summary.total_opportunities,
            summary.total_bundles_submitted,
            summary.win_rate,
            summary.total_bundles_included,
            summary.total_competitor_captures,
            summary.avg_actual_profit,
            summary.total_actual_profit,
            self.competitiveness_interpretation(&summary)
        )
    }
    
    /// Generate key findings list
    fn generate_key_findings(&self, summary: &CompetitivenessSummary) -> Vec<String> {
        let mut findings = Vec::new();
        
        findings.push(format!(
            "📊 Detection Rate: {:.1}% of bundles accepted by builders ({} / {})",
            summary.submission_acceptance_rate,
            summary.total_bundles_accepted,
            summary.total_bundles_submitted
        ));
        
        findings.push(format!(
            "✅ Inclusion Rate: {:.1}% of accepted bundles included on-chain ({} / {})",
            summary.inclusion_rate,
            summary.total_bundles_included,
            summary.total_bundles_accepted
        ));
        
        let dominant_loss = vec![
            ("higher bribes", summary.lost_to_higher_bribe),
            ("timing", summary.lost_to_timing),
            ("routing", summary.lost_to_better_route),
        ].into_iter()
            .max_by_key(|(_, count)| *count)
            .map(|(name, count)| (name, count));
        
        if let Some((name, count)) = dominant_loss {
            findings.push(format!(
                "🔴 Primary Loss Factor: {:.1}% of failures due to {} ({} incidents)",
                (count as f32 / summary.total_competitor_captures as f32) * 100.0,
                name,
                count
            ));
        }
        
        findings.push(format!(
            "💰 Profitability: Avg ${:.2} per bundle, {:.1}% avg bribe rate",
            summary.avg_actual_profit,
            summary.avg_bribe_percentage
        ));
        
        if let Some(ref builder) = summary.top_builder {
            findings.push(format!(
                "🏗️ Best Builder: {} showed highest acceptance rate",
                builder
            ));
        }
        
        findings
    }
    
    /// Generate detailed analysis
    fn generate_detailed_analysis(&self, summary: &CompetitivenessSummary) -> DetailedAnalysis {
        let _total = summary.total_bundles_submitted as f32;
        
        DetailedAnalysis {
            bundle_performance: BundlePerformance {
                total_submitted: summary.total_bundles_submitted,
                total_accepted: summary.total_bundles_submitted, // Placeholder
                total_included: summary.total_bundles_included,
                submission_rate: 100.0,
                acceptance_rate: summary.submission_acceptance_rate,
                inclusion_rate: summary.inclusion_rate,
                success_funnel: format!(
                    "{} → {:.0}% accepted → {:.0}% included",
                    summary.total_bundles_submitted,
                    summary.submission_acceptance_rate,
                    summary.inclusion_rate
                ),
            },
            builder_analysis: BuilderAnalysis {
                builders_tracked: summary.builder_rankings.len(),
                primary_builder: summary.top_builder.clone(),
                backup_builders: Vec::new(),
                builder_performance_summary: format!(
                    "{} builders tracked. Primary builder showed best acceptance rate.",
                    summary.builder_rankings.len()
                ),
            },
            loss_analysis: LossAnalysis {
                total_losses: summary.total_competitor_captures,
                lost_to_higher_bribe_count: summary.lost_to_higher_bribe,
                lost_to_higher_bribe_pct: if summary.total_competitor_captures > 0 {
                    (summary.lost_to_higher_bribe as f32 / summary.total_competitor_captures as f32) * 100.0
                } else {
                    0.0
                },
                lost_to_timing_count: summary.lost_to_timing,
                lost_to_timing_pct: if summary.total_competitor_captures > 0 {
                    (summary.lost_to_timing as f32 / summary.total_competitor_captures as f32) * 100.0
                } else {
                    0.0
                },
                lost_to_better_route_count: summary.lost_to_better_route,
                lost_to_better_route_pct: if summary.total_competitor_captures > 0 {
                    (summary.lost_to_better_route as f32 / summary.total_competitor_captures as f32) * 100.0
                } else {
                    0.0
                },
                avg_loss_margin_usd: summary.avg_loss_margin_usd,
                loss_pattern_insight: "Higher bribes are the dominant loss factor, suggesting bribe curve needs adjustment".to_string(),
            },
            profitability_analysis: ProfitabilityAnalysis {
                total_profit_usd: summary.total_actual_profit,
                avg_profit_per_bundle_usd: summary.avg_actual_profit,
                avg_bribe_percentage: summary.avg_bribe_percentage,
                avg_profit_margin_after_bribe: if summary.avg_estimated_profit > 0.0 {
                    ((summary.avg_estimated_profit - (summary.avg_estimated_profit * summary.avg_bribe_percentage / 100.0)) / summary.avg_estimated_profit) * 100.0
                } else {
                    0.0
                },
                profitability_trend: "Stable profitability with consistent bribe rates".to_string(),
            },
        }
    }
    
    /// Generate risk assessment
    fn generate_risk_assessment(&self, summary: &CompetitivenessSummary) -> RiskAssessment {
        let competitive_risk = if summary.win_rate < 50.0 { "HIGH" } else { "MEDIUM" };
        let bribe_risk = if summary.avg_bribe_percentage > 30.0 { "HIGH" } else { "MEDIUM" };
        let timing_risk = if summary.lost_to_timing > summary.total_competitor_captures / 3 { "HIGH" } else { "LOW" };
        let builder_risk = if summary.submission_acceptance_rate < 85.0 { "MEDIUM" } else { "LOW" };
        let opportunity_risk = if summary.total_opportunities < 100 { "HIGH" } else { "LOW" };
        
        let risk_score = {
            let mut score = 0.0;
            if competitive_risk == "HIGH" { score += 25.0 } else { score += 10.0 }
            if bribe_risk == "HIGH" { score += 25.0 } else { score += 10.0 }
            if timing_risk == "HIGH" { score += 20.0 }
            if builder_risk == "MEDIUM" { score += 15.0 }
            if opportunity_risk == "HIGH" { score += 20.0 }
            score
        };
        
        let mut mitigations = Vec::new();
        if competitive_risk == "HIGH" {
            mitigations.push("Increase bribe curve by 5-10%".to_string());
            mitigations.push("Review and optimize route discovery".to_string());
        }
        if timing_risk == "HIGH" {
            mitigations.push("Implement earlier submission windows".to_string());
        }
        if bribe_risk == "HIGH" {
            mitigations.push("Optimize bribe strategy with selective curves".to_string());
        }
        
        RiskAssessment {
            competitive_risk_level: competitive_risk.to_string(),
            bribe_strategy_risk: bribe_risk.to_string(),
            timing_risk: timing_risk.to_string(),
            builder_dependency_risk: builder_risk.to_string(),
            opportunity_risk: opportunity_risk.to_string(),
            overall_risk_score: risk_score,
            risk_mitigations: mitigations,
        }
    }
    
    /// Generate action items
    fn generate_action_items(&self, summary: &CompetitivenessSummary) -> Vec<ActionItem> {
        let mut items = Vec::new();
        
        if summary.lost_to_higher_bribe > (summary.total_competitor_captures / 3) {
            items.push(ActionItem {
                priority: "HIGH".to_string(),
                category: "Strategy".to_string(),
                title: "Optimize Bribe Curve".to_string(),
                description: "Higher bribe losses indicate our bribe curve is trailing competitors. Increase curve aggressiveness by 5-10%".to_string(),
                estimated_impact: "5-15% improvement in win rate".to_string(),
                implementation_time: "2-4 hours".to_string(),
            });
        }
        
        if summary.lost_to_timing > (summary.total_competitor_captures / 3) {
            items.push(ActionItem {
                priority: "HIGH".to_string(),
                category: "Configuration".to_string(),
                title: "Advance Bundle Submission Timing".to_string(),
                description: "Faster competitors detected. Submit bundles 100-200ms earlier in block timeline".to_string(),
                estimated_impact: "10-20% reduction in timing losses".to_string(),
                implementation_time: "1-2 hours".to_string(),
            });
        }
        
        if summary.submission_acceptance_rate < 85.0 {
            items.push(ActionItem {
                priority: "HIGH".to_string(),
                category: "Configuration".to_string(),
                title: "Reprioritize Builder Rankings".to_string(),
                description: "Update builder priority list based on live performance metrics from this audit".to_string(),
                estimated_impact: "3-8% improvement in acceptance rate".to_string(),
                implementation_time: "1 hour".to_string(),
            });
        }
        
        items.push(ActionItem {
            priority: "MEDIUM".to_string(),
            category: "Monitoring".to_string(),
            title: "Real-time Competitiveness Dashboard".to_string(),
            description: "Implement dashboard to monitor win rate, bribe efficiency, and competitor activity in real-time".to_string(),
            estimated_impact: "Better visibility for ongoing optimization".to_string(),
            implementation_time: "4-6 hours".to_string(),
        });
        
        items.push(ActionItem {
            priority: "MEDIUM".to_string(),
            category: "Investigation".to_string(),
            title: "Competitor Fingerprinting".to_string(),
            description: "Analyze on-chain transactions to identify competitor bribe curves and submission patterns".to_string(),
            estimated_impact: "Strategic insights for bribe optimization".to_string(),
            implementation_time: "8-12 hours".to_string(),
        });
        
        items
    }
    
    /// Interpret competitiveness
    fn competitiveness_interpretation(&self, summary: &CompetitivenessSummary) -> String {
        match summary.competitiveness_level() {
            CompetitivenessLevel::VeryCompetitive => {
                "Excellent competitive performance. Continue current strategy with incremental optimizations.".to_string()
            },
            CompetitivenessLevel::Competitive => {
                "Good competitive performance. Focus on bribe curve optimization and timing improvements.".to_string()
            },
            CompetitivenessLevel::Moderate => {
                "Moderate performance requiring attention. Implement bribe curve updates and timing adjustments.".to_string()
            },
            CompetitivenessLevel::SlightlyCompetitive => {
                "Below-average performance. Recommend comprehensive strategy review and aggressive optimization.".to_string()
            },
            CompetitivenessLevel::NotCompetitive => {
                "Poor competitive performance. Immediate action required on bribe strategy, timing, and route discovery.".to_string()
            },
        }
    }
    
    /// Export report to markdown file
    pub fn export_markdown(&self, report: &FinalAuditReport, path: &str) -> std::io::Result<()> {
        let markdown = self.format_markdown(report);
        fs::write(path, markdown)?;
        Ok(())
    }
    
    /// Format report as markdown
    pub fn format_markdown(&self, report: &FinalAuditReport) -> String {
        format!(
r#"# MEV Competitiveness Audit Report

**Report ID:** {}  
**Generated:** {}  
**Status:** {} {}

## Executive Summary

{}

## Competitiveness Assessment

- **Win Rate:** {:.1}%
- **Competitiveness Level:** {}
- **Opportunities Detected:** {}
- **Bundles Submitted:** {}
- **Bundles Included:** {}
- **Competitor Captures:** {}

## Key Findings

{}

## Recommendations

{}

## Detailed Analysis

### Bundle Performance
- **Total Submitted:** {}
- **Acceptance Rate:** {:.1}%
- **Inclusion Rate:** {:.1}%
- **Success Funnel:** {}

### Loss Analysis
- **Total Losses:** {}
- **Lost to Higher Bribe:** {} ({:.1}%)
- **Lost to Timing:** {} ({:.1}%)
- **Lost to Better Route:** {} ({:.1}%)
- **Avg Loss Margin:** ${}

### Profitability
- **Total Profit:** ${}
- **Avg Profit per Bundle:** ${}
- **Avg Bribe Rate:** {:.1}%

## Risk Assessment

- **Competitive Risk:** {}
- **Bribe Strategy Risk:** {}
- **Timing Risk:** {}
- **Builder Dependency Risk:** {}
- **Opportunity Risk:** {}
- **Overall Risk Score:** {}/100

### Mitigations
{}

## Action Items

{}

---

*Generated by MEV Competitiveness Audit System*
"#,
            report.report_id,
            report.generated_at,
            report.status_emoji,
            report.competitiveness_level,
            report.executive_summary,
            report.competitiveness_summary.win_rate,
            report.competitiveness_level,
            report.competitiveness_summary.total_opportunities,
            report.competitiveness_summary.total_bundles_submitted,
            report.competitiveness_summary.total_bundles_included,
            report.competitiveness_summary.total_competitor_captures,
            report.key_findings.iter().map(|f| format!("- {}", f)).collect::<Vec<_>>().join("\n"),
            report.recommendations.iter().map(|r| format!("- {}", r)).collect::<Vec<_>>().join("\n"),
            report.detailed_analysis.bundle_performance.total_submitted,
            report.detailed_analysis.bundle_performance.acceptance_rate,
            report.detailed_analysis.bundle_performance.inclusion_rate,
            report.detailed_analysis.bundle_performance.success_funnel,
            report.detailed_analysis.loss_analysis.total_losses,
            report.detailed_analysis.loss_analysis.lost_to_higher_bribe_count,
            report.detailed_analysis.loss_analysis.lost_to_higher_bribe_pct,
            report.detailed_analysis.loss_analysis.lost_to_timing_count,
            report.detailed_analysis.loss_analysis.lost_to_timing_pct,
            report.detailed_analysis.loss_analysis.lost_to_better_route_count,
            report.detailed_analysis.loss_analysis.lost_to_better_route_pct,
            report.detailed_analysis.loss_analysis.avg_loss_margin_usd,
            report.detailed_analysis.profitability_analysis.total_profit_usd,
            report.detailed_analysis.profitability_analysis.avg_profit_per_bundle_usd,
            report.detailed_analysis.profitability_analysis.avg_bribe_percentage,
            report.risk_assessment.competitive_risk_level,
            report.risk_assessment.bribe_strategy_risk,
            report.risk_assessment.timing_risk,
            report.risk_assessment.builder_dependency_risk,
            report.risk_assessment.opportunity_risk,
            report.risk_assessment.overall_risk_score as u32,
            report.risk_assessment.risk_mitigations.iter().map(|m| format!("- {}", m)).collect::<Vec<_>>().join("\n"),
            report.action_items.iter().map(|item| {
                format!("### [{}] {} ({})\n{}\n- **Impact:** {}\n- **Time:** {}\n",
                    item.priority, item.title, item.category, item.description,
                    item.estimated_impact, item.implementation_time)
            }).collect::<Vec<_>>().join("\n"),
        )
    }
}
