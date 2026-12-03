//! Latency Optimizer - Minimize time from opportunity detection to execution

use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

#[derive(Debug, Clone)]
pub struct LatencyMeasurement {
    pub stage: String,
    pub duration_us: u64,
    pub timestamp: Instant,
}

#[derive(Debug, Clone)]
pub struct PipelineLatency {
    pub mempool_to_detection_us: u64,
    pub detection_to_simulation_us: u64,
    pub simulation_to_bundle_us: u64,
    pub bundle_to_submission_us: u64,
    pub total_us: u64,
}

pub struct LatencyOptimizer {
    measurements: RwLock<VecDeque<LatencyMeasurement>>,
    pipeline_history: RwLock<VecDeque<PipelineLatency>>,
    max_history: usize,
    target_latency_us: u64,
}

impl LatencyOptimizer {
    pub fn new(target_latency_ms: u64) -> Self {
        Self {
            measurements: RwLock::new(VecDeque::new()),
            pipeline_history: RwLock::new(VecDeque::new()),
            max_history: 1000,
            target_latency_us: target_latency_ms * 1000,
        }
    }

    pub async fn record_stage(&self, stage: &str, duration: Duration) {
        let mut measurements = self.measurements.write().await;
        if measurements.len() >= self.max_history {
            measurements.pop_front();
        }
        measurements.push_back(LatencyMeasurement {
            stage: stage.to_string(),
            duration_us: duration.as_micros() as u64,
            timestamp: Instant::now(),
        });
    }

    pub async fn record_pipeline(&self, latency: PipelineLatency) {
        let mut history = self.pipeline_history.write().await;
        if history.len() >= self.max_history {
            history.pop_front();
        }
        history.push_back(latency);
    }

    pub async fn get_avg_latency(&self, stage: &str) -> f64 {
        let measurements = self.measurements.read().await;
        let stage_measurements: Vec<_> = measurements.iter().filter(|m| m.stage == stage).collect();
        if stage_measurements.is_empty() {
            return 0.0;
        }
        let sum: u64 = stage_measurements.iter().map(|m| m.duration_us).sum();
        sum as f64 / stage_measurements.len() as f64
    }

    pub async fn get_bottleneck(&self) -> Option<String> {
        let history = self.pipeline_history.read().await;
        let last = history.back()?;
        let stages = [
            ("mempool_detection", last.mempool_to_detection_us),
            ("simulation", last.detection_to_simulation_us),
            ("bundle_creation", last.simulation_to_bundle_us),
            ("submission", last.bundle_to_submission_us),
        ];
        stages
            .iter()
            .max_by_key(|(_, d)| d)
            .map(|(s, _)| s.to_string())
    }
}
