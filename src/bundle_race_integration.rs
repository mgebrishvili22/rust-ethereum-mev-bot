/// MEV Bundle Race Engine - Integration & Execution Module
///
/// Provides practical utilities for executing bundle races with fanout,
/// retries, and concurrent builder submissions.

use crate::bundle_race_engine::*;
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, info};

// ═══════════════════════════════════════════════════════════════════════════
// PHASE 2 & 8: FANOUT EXECUTOR & FAILURE RECOVERY
// ═══════════════════════════════════════════════════════════════════════════

/// Retry policy for bundle submission failures
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub backoff_ms: u64,
    pub timeout_ms: u64,
}

impl RetryPolicy {
    pub fn aggressive() -> Self {
        Self {
            max_retries: 2,
            backoff_ms: 5,
            timeout_ms: 50,
        }
    }

    pub fn conservative() -> Self {
        Self {
            max_retries: 1,
            backoff_ms: 10,
            timeout_ms: 100,
        }
    }

    pub fn ultra_latency_sensitive() -> Self {
        Self {
            max_retries: 0,
            backoff_ms: 0,
            timeout_ms: 30,
        }
    }
}

/// Fanout submission result
#[derive(Debug, Clone)]
pub struct FanoutResult {
    pub bundle_id: u64,
    pub variant_id: u64,
    pub submissions: Vec<SubmissionResult>,
    pub total_latency_ms: u64,
    pub fastest_relay: Option<BuilderRelay>,
    pub accepted: bool,
}

/// Individual submission result
#[derive(Debug, Clone)]
pub struct SubmissionResult {
    pub relay: BuilderRelay,
    pub latency_ms: u64,
    pub status: SubmissionStatus,
    pub error_msg: Option<String>,
}

/// Submission status
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmissionStatus {
    Accepted,
    Rejected,
    Timeout,
    NetworkError,
}

impl SubmissionStatus {
    pub fn is_success(&self) -> bool {
        matches!(self, SubmissionStatus::Accepted)
    }
}

/// Bundle fanout executor - handles parallel submission
pub struct BundleFanoutExecutor {
    engine: Arc<BundleRaceEngine>,
    retry_policy: RetryPolicy,
    latency_budget_ms: u64,
}

impl BundleFanoutExecutor {
    pub fn new(engine: Arc<BundleRaceEngine>, retry_policy: RetryPolicy, latency_budget_ms: u64) -> Self {
        Self {
            engine,
            retry_policy,
            latency_budget_ms,
        }
    }

    /// Execute parallel fanout to all builders
    pub async fn fanout_bundle(
        &self,
        bundle_id: u64,
        variant_id: u64,
        bundle_data: &[u8],
    ) -> FanoutResult {
        let start = Instant::now();
        let mut submissions = Vec::new();
        let mut fastest_relay = None;
        let mut fastest_latency = u64::MAX;
        let mut accepted = false;

        let ranked_builders = self.engine.relay_manager.get_ranked_builders();

        for relay in ranked_builders {
            let latency = self.submit_to_relay(bundle_id, variant_id, relay, bundle_data).await;

            if latency < fastest_latency {
                fastest_latency = latency;
                fastest_relay = Some(relay);
            }

            let status = if latency < self.retry_policy.timeout_ms as u64 {
                if latency > 0 {
                    accepted = true;
                    SubmissionStatus::Accepted
                } else {
                    SubmissionStatus::Timeout
                }
            } else {
                SubmissionStatus::Timeout
            };

            let success = status.is_success();
            self.engine.record_submission(
                bundle_id,
                variant_id,
                relay,
                latency,
                &format!("{:?}", status),
                success,
            );

            submissions.push(SubmissionResult {
                relay,
                latency_ms: latency,
                status,
                error_msg: None,
            });

            // Check latency budget - stop early if exceeded
            if start.elapsed().as_millis() as u64 >= self.latency_budget_ms {
                debug!(
                    "Fanout latency budget exceeded, stopping submissions early ({}ms >= {}ms)",
                    start.elapsed().as_millis(),
                    self.latency_budget_ms
                );
                break;
            }

            // If accepted, we could stop here (or continue for redundancy)
            if accepted && fastest_latency < 15 {
                break;
            }
        }

        let total_latency = start.elapsed().as_millis() as u64;

        FanoutResult {
            bundle_id,
            variant_id,
            submissions,
            total_latency_ms: total_latency,
            fastest_relay,
            accepted,
        }
    }

    /// Submit bundle to single relay
    async fn submit_to_relay(&self, _bundle_id: u64, _variant_id: u64, relay: BuilderRelay, _bundle_data: &[u8]) -> u64 {
        let start = Instant::now();

        // Simulate submission latency
        // In real implementation, this would use tokio::time::timeout and actual HTTP submission
        let simulated_latency = match relay {
            BuilderRelay::Flashbots => 10,
            BuilderRelay::BloXroute => 15,
            BuilderRelay::Titan => 12,
            BuilderRelay::Builder0x69 => 18,
            BuilderRelay::RsyncBuilder => 20,
            BuilderRelay::BeaverBuild => 25,
        };

        // Add small random delay to simulate network variance
        tokio::time::sleep(std::time::Duration::from_millis(simulated_latency)).await;

        start.elapsed().as_millis() as u64
    }

    /// Execute with retries and failure recovery
    pub async fn fanout_with_retries(
        &self,
        bundle_id: u64,
        variant_id: u64,
        bundle_data: &[u8],
    ) -> FanoutResult {
        let mut result = self.fanout_bundle(bundle_id, variant_id, bundle_data).await;

        let mut retry_count = 0;
        while !result.accepted && retry_count < self.retry_policy.max_retries {
            retry_count += 1;
            debug!("Bundle {} retry {}/{}", bundle_id, retry_count, self.retry_policy.max_retries);

            tokio::time::sleep(std::time::Duration::from_millis(self.retry_policy.backoff_ms)).await;

            result = self.fanout_bundle(bundle_id, variant_id, bundle_data).await;
        }

        result
    }

    /// Execute multi-bundle strategy with all variants
    pub async fn execute_multi_bundle_race(
        &self,
        _block_number: u64,
        variants: Vec<BundleVariant>,
        bundle_data: &[u8],
    ) -> Vec<FanoutResult> {
        let bundle_id = self.engine.create_bundle_id();
        let mut results = Vec::new();

        for variant in variants {
            debug!("Executing bundle variant: {} ({}%)", variant.variant_name, variant.bribe_percentage);

            let result = self.fanout_with_retries(bundle_id, variant.variant_id, bundle_data).await;
            results.push(result.clone());

            // Stop if any variant accepted (optional strategy)
            if result.accepted {
                debug!("Bundle accepted via {} variant, stopping race", variant.variant_name);
                break;
            }
        }

        results
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// PHASE 5: THREE-WAVE TIMING EXECUTOR
// ═══════════════════════════════════════════════════════════════════════════

/// Three-wave bundle submission executor
pub struct WaveSubmissionExecutor {
    _engine: Arc<BundleRaceEngine>,
    fanout: Arc<BundleFanoutExecutor>,
}

impl WaveSubmissionExecutor {
    pub fn new(engine: Arc<BundleRaceEngine>, fanout: Arc<BundleFanoutExecutor>) -> Self {
        Self { _engine: engine, fanout }
    }

    /// Execute three-wave submission strategy
    pub async fn execute_three_wave_strategy(
        &self,
        bundle_id: u64,
        variants: Vec<BundleVariant>,
        bundle_data: &[u8],
        block_timing: &mut BlockTimingTracker,
    ) -> Vec<FanoutResult> {
        let mut all_results = Vec::new();

        // Wave 1: Early builders
        if block_timing.should_submit_wave(BundleSubmissionWave::Early) {
            info!("Wave 1 (Early): Submitting to fast builders");
            for variant in &variants {
                let result = self.fanout
                    .fanout_bundle(bundle_id, variant.variant_id, bundle_data)
                    .await;
                all_results.push(result.clone());
                if result.accepted {
                    return all_results; // Early exit on acceptance
                }
            }
        }

        // Calculate time until wave 2
        if let Some(wait_ms) = block_timing.time_until_wave_ms(BundleSubmissionWave::Mid) {
            if wait_ms > 5 {
                tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
            }
        }

        // Wave 2: Mid-block resubmission
        if block_timing.should_submit_wave(BundleSubmissionWave::Mid) {
            info!("Wave 2 (Mid): Resubmitting with increased bribe");
            for variant in &variants {
                let result = self.fanout
                    .fanout_bundle(bundle_id, variant.variant_id, bundle_data)
                    .await;
                all_results.push(result.clone());
                if result.accepted {
                    return all_results;
                }
            }
        }

        // Calculate time until wave 3
        if let Some(wait_ms) = block_timing.time_until_wave_ms(BundleSubmissionWave::Late) {
            if wait_ms > 5 {
                tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
            }
        }

        // Wave 3: Last-minute submission with final offer
        if block_timing.should_submit_wave(BundleSubmissionWave::Late) {
            info!("Wave 3 (Late): Final submission attempt");
            for variant in &variants {
                let result = self.fanout
                    .fanout_bundle(bundle_id, variant.variant_id, bundle_data)
                    .await;
                all_results.push(result.clone());
                if result.accepted {
                    return all_results;
                }
            }
        }

        all_results
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// SCOPE TIMER FOR LATENCY TRACKING
// ═══════════════════════════════════════════════════════════════════════════

/// Scoped timer for bundle operations
pub struct BundleOperationTimer {
    start: Instant,
    operation_name: String,
}

impl BundleOperationTimer {
    pub fn new(operation_name: impl Into<String>) -> Self {
        Self {
            start: Instant::now(),
            operation_name: operation_name.into(),
        }
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    pub fn finish(self) -> u64 {
        let elapsed = self.elapsed_ms();
        debug!("[{}] completed in {}ms", self.operation_name, elapsed);
        elapsed
    }

    pub fn finish_with_status(self, status: &str) -> u64 {
        let elapsed = self.elapsed_ms();
        info!("[{}] completed in {}ms: {}", self.operation_name, elapsed, status);
        elapsed
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// BUILDER RANKING TRACKER
// ═══════════════════════════════════════════════════════════════════════════

/// Track builder performance and rank over time
pub struct BuilderRankingTracker {
    engine: Arc<BundleRaceEngine>,
}

impl BuilderRankingTracker {
    pub fn new(engine: Arc<BundleRaceEngine>) -> Self {
        Self { engine }
    }

    pub fn get_current_ranking(&self) -> Vec<(BuilderRelay, f32)> {
        let builders = self.engine.relay_manager.get_ranked_builders();
        builders
            .into_iter()
            .map(|relay| {
                let score = self.engine.relay_manager.get_builder_score(relay);
                (relay, score)
            })
            .collect()
    }

    pub fn get_top_builders(&self, count: usize) -> Vec<BuilderRelay> {
        let ranking = self.get_current_ranking();
        ranking
            .into_iter()
            .take(count)
            .map(|(relay, _)| relay)
            .collect()
    }

    pub fn print_ranking(&self) {
        let ranking = self.get_current_ranking();
        println!("=== BUILDER RANKING ===");
        for (idx, (relay, score)) in ranking.iter().enumerate() {
            println!("{}: {} (score: {:.3})", idx + 1, relay.name(), score);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_retry_policy() {
        let aggressive = RetryPolicy::aggressive();
        assert_eq!(aggressive.max_retries, 2);
        assert_eq!(aggressive.backoff_ms, 5);

        let conservative = RetryPolicy::conservative();
        assert_eq!(conservative.max_retries, 1);
        assert_eq!(conservative.backoff_ms, 10);
    }

    #[test]
    fn test_submission_status() {
        let accepted = SubmissionStatus::Accepted;
        let timeout = SubmissionStatus::Timeout;

        assert!(accepted.is_success());
        assert!(!timeout.is_success());
    }

    #[test]
    fn test_bundle_operation_timer() {
        let timer = BundleOperationTimer::new("test_operation");
        std::thread::sleep(std::time::Duration::from_millis(5));
        let elapsed = timer.finish();
        assert!(elapsed >= 5);
    }

    #[test]
    fn test_builder_ranking_tracker() {
        let engine = Arc::new(BundleRaceEngine::new(10.0, 50.0));
        let tracker = BuilderRankingTracker::new(engine);

        let ranking = tracker.get_current_ranking();
        assert_eq!(ranking.len(), 6);
    }
}
