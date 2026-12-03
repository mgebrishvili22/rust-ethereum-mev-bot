#![allow(dead_code, unused_imports, unused_variables)]

pub mod econ;
pub mod pool_graph;
pub mod state;
pub mod diagnostics;
pub mod rpc_fanout;
pub mod rpc_fanout_detector;
pub mod builder_block_stream;
pub mod pipeline_optimizer;
pub mod latency_audit;
pub mod latency_audit_integration;
pub mod bundle_race_engine;
pub mod bundle_race_integration;
pub mod competitiveness_audit;
pub mod competitiveness_analysis;
pub mod final_audit_report;
pub mod competitiveness_telemetry;
pub mod loss_detection;
pub mod competitiveness_test_harness;
pub mod audit_integration;
pub mod risk;
pub mod strategies;
pub mod types;
pub mod collector;
pub mod opportunity_engine;
pub mod opportunity_scorer;
pub mod executor;
pub mod pricing;
pub mod simulator;
pub mod decoder;
pub mod config;
pub mod telemetry_audit;
pub mod analytics;
pub mod competitor_monitor;
pub mod rpc_audit;

// Re-export key RPC types for convenience
pub use rpc_fanout::{RpcFanoutPool, get_block_fastest, get_logs_fastest, eth_call_fastest};
pub use rpc_fanout_detector::{BlockDetectionService, BlockInfo, StateUpdateDetector, StateUpdate};
pub use builder_block_stream::{
    BuilderBlockStreamService, BlockHeader, StreamSource, StreamStatistics,
    BuilderStreamStats, IntegratedBlockDetection,
};
pub use pipeline_optimizer::{
    MevPipelineOptimizer, Route, SimulationResult, PipelineMetrics, 
    PipelineConfig, BatchPipelineExecutor,
};
pub use latency_audit::{
    MevLatencyAudit, BlockLatencies, LatencyStats, Bottleneck, BottleneckSeverity,
};
pub use latency_audit_integration::{
    ScopeTimer, PhaseTimer, RelayLatencyRecorder, SimulationBatchTracker,
    RequestLatencyMeasure, MultiRelayTracker,
};
pub use bundle_race_engine::{
    BundleRaceEngine, BuilderRelay, BuilderMetrics, BuilderRelayManager,
    AdaptiveBribeEngine, BundleVariant, BundleSubmission, BundleRaceEvent,
    ExecutionTelemetry, TelemetryStats, LatencyPercentiles,
    BlockTimingTracker, BundleSubmissionWave, InclusionVerification,
    BundleRaceEngineStats,
};
pub use bundle_race_integration::{
    RetryPolicy, FanoutResult, SubmissionResult, SubmissionStatus,
    BundleFanoutExecutor, WaveSubmissionExecutor, BundleOperationTimer,
    BuilderRankingTracker,
};
pub use competitiveness_audit::{
    CompetitivenessAudit, BlockCompetitionMetrics, BuilderCompetitionMetrics,
    BundleSubmissionRecord, CompetitorCaptureRecord, CompetitivenessStatistics,
};
pub use competitiveness_analysis::{
    CompetitivenessAnalyzer, BlockAnalysisResult, CompetitivenessSummary,
    CompetitivenessLevel,
};
pub use final_audit_report::{
    FinalAuditReport, AuditReportGenerator, DetailedAnalysis, RiskAssessment,
    ActionItem,
};
pub use competitiveness_telemetry::{
    CompetitivenessTelemetry, ExecutionEvent, ExecutionTelemetryStats, ExecutionSummary,
};
pub use loss_detection::{
    LossDetector, LossReason, LossAnalysis, LossStatistics, LossReasonDetails,
};
pub use competitiveness_test_harness::{
    CompetitivenessTestHarness, CompetitivenessTestStats,
};
pub use audit_integration::{
    initialize_audit_harness, is_audit_initialized, record_opportunity_detected, record_routes_discovered,
    record_bundle_constructed, record_bundle_submitted, record_bundle_accepted,
    record_bundle_included, record_opportunity_lost, get_test_report, export_report_to_markdown,
};
