//! Execution Pipeline - Coordinates the full lifecycle from event to opportunity

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::adaptive_scheduler::AdaptiveScheduler;
use super::orchestrator::StrategyOrchestrator;
use super::parallel_runner::ParallelRunner;
use super::resource_monitor::{HealthStatus, SharedResourceMonitor};

use crate::collector::CollectorEvent;
use crate::types::Opportunity;

/// Pipeline stage
#[derive(Debug, Clone, PartialEq)]
pub enum PipelineStage {
    EventReceived,
    EventFiltered,
    StrategiesSelected,
    StrategiesExecuted,
    OpportunitiesFiltered,
    Complete,
    Skipped,
    Failed,
}

/// Pipeline result
#[derive(Debug, Clone)]
pub struct PipelineResult {
    pub stage_reached: PipelineStage,
    pub opportunities: Vec<Opportunity>,
    pub total_time: Duration,
    pub strategies_run: usize,
    pub strategies_skipped: usize,
    pub reason: Option<String>,
}

/// Pipeline configuration
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    pub max_pipeline_time_ms: u64,
    pub min_profit_threshold: u64,
    pub enable_early_exit: bool,
    pub enable_caching: bool,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            max_pipeline_time_ms: 100,
            min_profit_threshold: 10_000,
            enable_early_exit: true,
            enable_caching: true,
        }
    }
}

/// Event filter configuration
#[derive(Debug, Clone)]
pub struct EventFilter {
    pub min_value_wei: u64,
    pub allowed_events: Vec<String>,
}

impl Default for EventFilter {
    fn default() -> Self {
        Self {
            min_value_wei: 0,
            allowed_events: vec![
                "PendingTx".to_string(),
                "NewBlock".to_string(),
                "PoolUpdate".to_string(),
            ],
        }
    }
}

/// The Execution Pipeline
pub struct ExecutionPipeline {
    config: PipelineConfig,
    filter: EventFilter,
    orchestrator: Arc<StrategyOrchestrator>,
    _scheduler: Arc<AdaptiveScheduler>,
    monitor: SharedResourceMonitor,
    _runner: Arc<ParallelRunner>,
    available_strategies: Vec<String>,
}

impl ExecutionPipeline {
    pub fn new(
        config: PipelineConfig,
        orchestrator: Arc<StrategyOrchestrator>,
        scheduler: Arc<AdaptiveScheduler>,
        monitor: SharedResourceMonitor,
        runner: Arc<ParallelRunner>,
    ) -> Self {
        Self {
            config,
            filter: EventFilter::default(),
            orchestrator,
            _scheduler: scheduler,
            monitor,
            _runner: runner,
            available_strategies: vec![
                "cyclic".to_string(),
                "sandwich".to_string(),
                "jit".to_string(),
                "liquidation".to_string(),
                "backrun".to_string(),
            ],
        }
    }

    /// Main entry point - process an event through the full pipeline
    pub async fn process(&self, event: CollectorEvent) -> PipelineResult {
        let start = Instant::now();

        // Stage 1: Event Filtering
        if !self.should_process_event(&event) {
            return PipelineResult {
                stage_reached: PipelineStage::Skipped,
                opportunities: vec![],
                total_time: start.elapsed(),
                strategies_run: 0,
                strategies_skipped: 0,
                reason: Some("Event filtered out".to_string()),
            };
        }

        // Stage 2: Resource Check
        let recommendation = self.monitor.recommend();
        if matches!(recommendation.status, HealthStatus::Overloaded) {
            return PipelineResult {
                stage_reached: PipelineStage::Skipped,
                opportunities: vec![],
                total_time: start.elapsed(),
                strategies_run: 0,
                strategies_skipped: 0,
                reason: Some("System overloaded".to_string()),
            };
        }

        // Stage 3: Get orchestrator decision
        let gas_price = self.estimate_gas_price(&event);
        let decision = self
            .orchestrator
            .decide(&self.available_strategies, gas_price)
            .await;

        // Stage 4: Execute selected strategies
        let timeout_remaining = self
            .config
            .max_pipeline_time_ms
            .saturating_sub(start.elapsed().as_millis() as u64);

        let strategies_to_run = decision.strategies_to_run.len();
        let strategies_skipped = decision.skip_reasons.len();

        // Execute strategies
        let opportunities = self
            .execute_strategies(&event, &decision.strategies_to_run, timeout_remaining)
            .await;

        // Stage 5: Filter and rank opportunities
        let filtered_opportunities = self.filter_opportunities(opportunities);

        // Record results back to orchestrator
        for opp in &filtered_opportunities {
            let strategy_name = format!("{:?}", opp.strategy);
            let exec_time = start.elapsed();
            self.orchestrator
                .record_result(&strategy_name, true, opp.expected_profit, exec_time)
                .await;
        }

        PipelineResult {
            stage_reached: PipelineStage::Complete,
            opportunities: filtered_opportunities,
            total_time: start.elapsed(),
            strategies_run: strategies_to_run,
            strategies_skipped,
            reason: None,
        }
    }

    /// Check if event should be processed
    fn should_process_event(&self, event: &CollectorEvent) -> bool {
        match event {
            CollectorEvent::NewBlock(_) => true,
            CollectorEvent::PendingTx(tx) => {
                if tx.value < alloy::primitives::U256::from(self.filter.min_value_wei) {
                    return false;
                }
                true
            }
            CollectorEvent::PoolUpdate(_) => true,
        }
    }

    /// Estimate gas price from event
    fn estimate_gas_price(&self, event: &CollectorEvent) -> u64 {
        match event {
            CollectorEvent::PendingTx(tx) => {
                let gwei = tx
                    .gas_price
                    .unwrap_or_default()
                    .try_into()
                    .unwrap_or(30_000_000_000u64);
                gwei / 1_000_000_000 // Convert to gwei
            }
            _ => 30, // 30 gwei default
        }
    }

    /// Execute strategies
    async fn execute_strategies(
        &self,
        _event: &CollectorEvent,
        strategies: &[String],
        _timeout_ms: u64,
    ) -> Vec<Opportunity> {
        let _count = strategies.len();
        vec![]
    }

    /// Filter and rank opportunities
    fn filter_opportunities(&self, mut opportunities: Vec<Opportunity>) -> Vec<Opportunity> {
        opportunities.retain(|opp| {
            opp.expected_profit >= alloy::primitives::U256::from(self.config.min_profit_threshold)
        });
        opportunities.sort_by(|a, b| b.expected_profit.cmp(&a.expected_profit));
        opportunities
    }

    /// Process multiple events in a batch
    pub async fn process_batch(&self, events: Vec<CollectorEvent>) -> Vec<PipelineResult> {
        let mut results = Vec::with_capacity(events.len());

        for event in events {
            let result = self.process(event).await;
            results.push(result);

            if matches!(self.monitor.health_status(), HealthStatus::Overloaded) {
                break;
            }
        }

        results
    }

    /// Get pipeline statistics
    pub fn stats(&self) -> PipelineStats {
        let resource_stats = self.monitor.stats();
        PipelineStats {
            active_tasks: resource_stats.active_tasks,
            pending_tasks: resource_stats.pending_tasks,
            throughput: resource_stats.throughput,
            avg_latency_us: resource_stats.avg_task_time_us,
            health: self.monitor.health_status(),
        }
    }
}

/// Pipeline statistics
#[derive(Debug, Clone)]
pub struct PipelineStats {
    pub active_tasks: u64,
    pub pending_tasks: u64,
    pub throughput: f64,
    pub avg_latency_us: u64,
    pub health: HealthStatus,
}

#[cfg(test)]
mod tests {
    use super::super::adaptive_scheduler::AdaptiveScheduler;
    use super::super::orchestrator::StrategyOrchestrator;
    use super::super::parallel_runner::{ParallelRunner, ParallelRunnerConfig};
    use super::super::resource_monitor::{create_shared_monitor, ResourceLimits};
    use super::*;

    #[test]
    fn test_default_config() {
        let config = PipelineConfig::default();
        assert_eq!(config.max_pipeline_time_ms, 100);
        assert_eq!(config.min_profit_threshold, 10_000);
    }

    #[test]
    fn test_pipeline_creation() {
        let orchestrator = Arc::new(StrategyOrchestrator::new(8));
        let scheduler = Arc::new(AdaptiveScheduler::new(100, 8));
        let monitor = create_shared_monitor(ResourceLimits::default());
        let runner = Arc::new(ParallelRunner::new(ParallelRunnerConfig::default()));

        let pipeline = ExecutionPipeline::new(
            PipelineConfig::default(),
            orchestrator,
            scheduler,
            monitor,
            runner,
        );

        let stats = pipeline.stats();
        assert_eq!(stats.active_tasks, 0);
    }
}
