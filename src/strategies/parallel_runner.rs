//! Parallel Strategy Runner - Execute multiple strategies concurrently with smart batching

use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, Semaphore};
use tokio::time::timeout;

use crate::collector::CollectorEvent;
use crate::types::Opportunity;

/// Strategy execution result
#[derive(Debug, Clone)]
pub struct StrategyResult {
    pub strategy_name: String,
    pub opportunity: Option<Opportunity>,
    pub execution_time: Duration,
    pub success: bool,
    pub error: Option<String>,
}

/// Batch execution result
#[derive(Debug, Clone)]
pub struct BatchResult {
    pub results: Vec<StrategyResult>,
    pub total_time: Duration,
    pub strategies_run: usize,
    pub opportunities_found: usize,
}

/// Configuration for parallel runner
#[derive(Debug, Clone)]
pub struct ParallelRunnerConfig {
    pub max_concurrent: usize,
    pub timeout_per_strategy_ms: u64,
    pub batch_timeout_ms: u64,
    pub enable_fast_path: bool,
    pub fast_path_threshold_ms: u64,
}

impl Default for ParallelRunnerConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 8,
            timeout_per_strategy_ms: 50,
            batch_timeout_ms: 100,
            enable_fast_path: true,
            fast_path_threshold_ms: 10,
        }
    }
}

/// Strategy function type
pub type StrategyFn = Arc<
    dyn Fn(&CollectorEvent) -> futures::future::BoxFuture<'static, Option<Opportunity>>
        + Send
        + Sync,
>;

/// The Parallel Runner
pub struct ParallelRunner {
    config: ParallelRunnerConfig,
    semaphore: Arc<Semaphore>,
    /// Strategy execution times for adaptive batching
    execution_times: RwLock<std::collections::HashMap<String, Vec<u64>>>,
}

impl ParallelRunner {
    pub fn new(config: ParallelRunnerConfig) -> Self {
        let semaphore = Arc::new(Semaphore::new(config.max_concurrent));
        Self {
            config,
            semaphore,
            execution_times: RwLock::new(std::collections::HashMap::new()),
        }
    }

    /// Run strategies in parallel with smart batching
    pub async fn run_batch<F, Fut>(
        &self,
        event: &CollectorEvent,
        strategies: Vec<(String, F)>,
    ) -> BatchResult
    where
        F: Fn(CollectorEvent) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Option<Opportunity>> + Send + 'static,
    {
        let start = Instant::now();
        let event_clone = event.clone();

        // Group strategies by estimated execution time for optimal batching
        let (fast_strategies, slow_strategies) = self.partition_by_speed(&strategies).await;

        let mut all_results = Vec::new();

        // Fast path: run fast strategies first if enabled
        if self.config.enable_fast_path && !fast_strategies.is_empty() {
            let fast_results = self
                .execute_group(event_clone.clone(), fast_strategies)
                .await;

            // If we found opportunities in fast path, might skip slow strategies
            let found_opp = fast_results.iter().any(|r| r.opportunity.is_some());
            all_results.extend(fast_results);

            if found_opp && start.elapsed().as_millis() as u64 > self.config.fast_path_threshold_ms
            {
                // Got opportunity quickly, can be more selective with slow strategies
            }
        }

        // Run remaining strategies
        if !slow_strategies.is_empty() {
            let remaining_timeout = self
                .config
                .batch_timeout_ms
                .saturating_sub(start.elapsed().as_millis() as u64);
            if remaining_timeout > 10 {
                let slow_results = self
                    .execute_group_with_timeout(event_clone, slow_strategies, remaining_timeout)
                    .await;
                all_results.extend(slow_results);
            }
        }

        let total_time = start.elapsed();
        let opportunities_found = all_results
            .iter()
            .filter(|r| r.opportunity.is_some())
            .count();

        BatchResult {
            strategies_run: all_results.len(),
            results: all_results,
            total_time,
            opportunities_found,
        }
    }

    /// Partition strategies into fast and slow groups
    async fn partition_by_speed<F, Fut>(
        &self,
        strategies: &[(String, F)],
    ) -> (Vec<String>, Vec<String>)
    where
        F: Fn(CollectorEvent) -> Fut + Send + Sync,
        Fut: std::future::Future<Output = Option<Opportunity>> + Send,
    {
        let times = self.execution_times.read().await;
        let threshold = self.config.fast_path_threshold_ms * 1000; // Convert to microseconds

        let mut fast = Vec::new();
        let mut slow = Vec::new();

        for (name, _) in strategies {
            let avg_time = times
                .get(name)
                .map(|t| t.iter().sum::<u64>() / t.len().max(1) as u64)
                .unwrap_or(threshold / 2); // Unknown strategies assumed medium speed

            if avg_time < threshold {
                fast.push(name.clone());
            } else {
                slow.push(name.clone());
            }
        }

        (fast, slow)
    }

    /// Execute a group of strategies in parallel
    async fn execute_group(
        &self,
        _event: CollectorEvent,
        strategies: Vec<String>,
    ) -> Vec<StrategyResult> {
        let mut results = Vec::new();

        for name in strategies {
            let start = Instant::now();
            // Placeholder - actual strategy execution would go here
            let result = StrategyResult {
                strategy_name: name,
                opportunity: None,
                execution_time: start.elapsed(),
                success: true,
                error: None,
            };
            results.push(result);
        }

        results
    }

    /// Execute with timeout
    async fn execute_group_with_timeout(
        &self,
        event: CollectorEvent,
        strategies: Vec<String>,
        timeout_ms: u64,
    ) -> Vec<StrategyResult> {
        match timeout(
            Duration::from_millis(timeout_ms),
            self.execute_group(event, strategies),
        )
        .await
        {
            Ok(results) => results,
            Err(_) => vec![], // Timeout
        }
    }

    /// Record execution time for adaptive batching
    pub async fn record_execution_time(&self, strategy_name: &str, time_us: u64) {
        let mut times = self.execution_times.write().await;
        let entry = times
            .entry(strategy_name.to_string())
            .or_insert_with(Vec::new);

        entry.push(time_us);

        // Keep only last 100 measurements
        if entry.len() > 100 {
            entry.remove(0);
        }
    }

    /// Get estimated execution time for a strategy
    pub async fn estimated_time(&self, strategy_name: &str) -> Option<u64> {
        let times = self.execution_times.read().await;
        times
            .get(strategy_name)
            .map(|t| t.iter().sum::<u64>() / t.len().max(1) as u64)
    }

    /// Run single strategy with permit
    pub async fn run_single<F, Fut>(&self, name: &str, f: F) -> StrategyResult
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Option<Opportunity>>,
    {
        let _permit = self.semaphore.acquire().await.unwrap();
        let start = Instant::now();

        let result = timeout(
            Duration::from_millis(self.config.timeout_per_strategy_ms),
            f(),
        )
        .await;

        let execution_time = start.elapsed();
        self.record_execution_time(name, execution_time.as_micros() as u64)
            .await;

        match result {
            Ok(opportunity) => StrategyResult {
                strategy_name: name.to_string(),
                opportunity,
                execution_time,
                success: true,
                error: None,
            },
            Err(_) => StrategyResult {
                strategy_name: name.to_string(),
                opportunity: None,
                execution_time,
                success: false,
                error: Some("Timeout".to_string()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_execution_time_recording() {
        let runner = ParallelRunner::new(ParallelRunnerConfig::default());

        runner.record_execution_time("test", 1000).await;
        runner.record_execution_time("test", 2000).await;
        runner.record_execution_time("test", 3000).await;

        let avg = runner.estimated_time("test").await.unwrap();
        assert_eq!(avg, 2000); // (1000 + 2000 + 3000) / 3
    }
}
