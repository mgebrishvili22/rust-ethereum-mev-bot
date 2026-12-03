/// MEV Pipeline Latency Audit Integration Module
///
/// Provides convenient wrappers and utilities for instrumenting the MEV pipeline
/// with high-precision latency measurements.
///
/// This module contains helper functions to record timing at each pipeline stage.

use std::time::Instant;
use tracing::debug;

/// Scope timer for measuring operation duration
pub struct ScopeTimer {
    start: Instant,
    label: String,
}

impl ScopeTimer {
    /// Create a new scope timer
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            start: Instant::now(),
            label: label.into(),
        }
    }

    /// Get elapsed time in milliseconds
    pub fn elapsed_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    /// Get elapsed time in microseconds
    pub fn elapsed_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    /// Get elapsed time in nanoseconds
    pub fn elapsed_ns(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    /// Log the elapsed time and return it
    pub fn finish(self) -> u64 {
        let elapsed = self.elapsed_ms();
        debug!("[{}] completed in {}ms", self.label, elapsed);
        elapsed
    }

    /// Log and return elapsed time with custom log level
    pub fn finish_with_label(self, label: &str) -> u64 {
        let elapsed = self.elapsed_ms();
        debug!("[{}] {}ms", label, elapsed);
        elapsed
    }
}

impl Drop for ScopeTimer {
    fn drop(&mut self) {
        // Auto-log on drop if not explicitly finished
        if std::thread::panicking() {
            return; // Don't log if we're panicking
        }
    }
}

/// Phase timer that tracks timing across multiple operations
pub struct PhaseTimer {
    phase_name: String,
    start: Instant,
    checkpoints: Vec<(String, u64)>,
}

impl PhaseTimer {
    /// Create a new phase timer
    pub fn new(phase_name: impl Into<String>) -> Self {
        Self {
            phase_name: phase_name.into(),
            start: Instant::now(),
            checkpoints: Vec::new(),
        }
    }

    /// Record a checkpoint
    pub fn checkpoint(&mut self, name: impl Into<String>) -> u64 {
        let elapsed = self.start.elapsed().as_millis() as u64;
        self.checkpoints.push((name.into(), elapsed));
        elapsed
    }

    /// Get elapsed time since phase start
    pub fn elapsed_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    /// Generate summary of all checkpoints
    pub fn summary(&self) -> String {
        let mut summary = format!("[{}] Timeline:\n", self.phase_name);
        for (name, time) in &self.checkpoints {
            summary.push_str(&format!("  {} → {}ms\n", name, time));
        }
        summary
    }
}

/// Builder for recording relay latencies
pub struct RelayLatencyRecorder {
    relay_name: String,
    start: Instant,
}

impl RelayLatencyRecorder {
    /// Create recorder for a relay submission
    pub fn new(relay_name: impl Into<String>) -> Self {
        Self {
            relay_name: relay_name.into(),
            start: Instant::now(),
        }
    }

    /// Complete relay submission measurement
    pub fn complete(self) -> RelayLatency {
        let latency_ms = self.start.elapsed().as_millis() as u64;
        RelayLatency {
            relay: self.relay_name,
            latency_ms,
        }
    }
}

/// Completed relay latency measurement
#[derive(Debug, Clone)]
pub struct RelayLatency {
    pub relay: String,
    pub latency_ms: u64,
}

/// Simulation batch tracker
pub struct SimulationBatchTracker {
    _label: String,
    simulations: Vec<u64>,
}

impl SimulationBatchTracker {
    /// Create new simulation batch tracker
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            _label: label.into(),
            simulations: Vec::new(),
        }
    }

    /// Record individual simulation timing
    pub fn record_simulation(&mut self, duration_ms: u64) {
        self.simulations.push(duration_ms);
    }

    /// Get statistics
    pub fn stats(&self) -> SimulationStats {
        if self.simulations.is_empty() {
            return SimulationStats::default();
        }

        let mut sorted = self.simulations.clone();
        sorted.sort();

        let sum: u64 = sorted.iter().sum();
        let count = sorted.len() as u64;
        let avg = sum / count;

        let p95_idx = ((95.0 / 100.0) * sorted.len() as f64).ceil() as usize;
        let p95 = sorted.get(p95_idx.saturating_sub(1)).copied().unwrap_or(0);

        let p99_idx = ((99.0 / 100.0) * sorted.len() as f64).ceil() as usize;
        let p99 = sorted.get(p99_idx.saturating_sub(1)).copied().unwrap_or(0);

        SimulationStats {
            count,
            min: sorted[0],
            max: sorted[sorted.len() - 1],
            avg,
            p95,
            p99,
        }
    }
}

/// Simulation statistics
#[derive(Debug, Clone, Default)]
pub struct SimulationStats {
    pub count: u64,
    pub min: u64,
    pub max: u64,
    pub avg: u64,
    pub p95: u64,
    pub p99: u64,
}

/// Request latency measurement
pub struct RequestLatencyMeasure {
    request_name: String,
    start: Instant,
}

impl RequestLatencyMeasure {
    /// Start measuring request latency
    pub fn start(request_name: impl Into<String>) -> Self {
        Self {
            request_name: request_name.into(),
            start: Instant::now(),
        }
    }

    /// Complete the measurement
    pub fn complete(self) -> RequestLatency {
        let latency_ms = self.start.elapsed().as_millis() as u64;
        RequestLatency {
            name: self.request_name,
            latency_ms,
        }
    }
}

/// Completed request measurement
#[derive(Debug, Clone)]
pub struct RequestLatency {
    pub name: String,
    pub latency_ms: u64,
}

/// Multi-relay submission tracker
pub struct MultiRelayTracker {
    relays: Vec<RelayLatency>,
    total_start: Instant,
}

impl MultiRelayTracker {
    /// Create new multi-relay tracker
    pub fn new() -> Self {
        Self {
            relays: Vec::new(),
            total_start: Instant::now(),
        }
    }

    /// Add completed relay latency
    pub fn add_relay(&mut self, latency: RelayLatency) {
        self.relays.push(latency);
    }

    /// Get total submission time (parallel)
    pub fn total_ms(&self) -> u64 {
        self.total_start.elapsed().as_millis() as u64
    }

    /// Get slowest relay
    pub fn slowest(&self) -> Option<&RelayLatency> {
        self.relays.iter().max_by_key(|r| r.latency_ms)
    }

    /// Get fastest relay
    pub fn fastest(&self) -> Option<&RelayLatency> {
        self.relays.iter().min_by_key(|r| r.latency_ms)
    }

    /// Get average relay latency
    pub fn avg_ms(&self) -> u64 {
        if self.relays.is_empty() {
            return 0;
        }
        let sum: u64 = self.relays.iter().map(|r| r.latency_ms).sum();
        sum / self.relays.len() as u64
    }
}

impl Default for MultiRelayTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn test_scope_timer() {
        let timer = ScopeTimer::new("test_operation");
        thread::sleep(std::time::Duration::from_millis(10));
        let elapsed = timer.finish();
        assert!(elapsed >= 10);
    }

    #[test]
    fn test_phase_timer() {
        let mut phase = PhaseTimer::new("test_phase");
        thread::sleep(std::time::Duration::from_millis(5));
        phase.checkpoint("checkpoint1");
        thread::sleep(std::time::Duration::from_millis(5));
        phase.checkpoint("checkpoint2");
        
        let elapsed = phase.elapsed_ms();
        assert!(elapsed >= 10);
        assert_eq!(phase.checkpoints.len(), 2);
    }

    #[test]
    fn test_simulation_stats() {
        let mut tracker = SimulationBatchTracker::new("test");
        tracker.record_simulation(10);
        tracker.record_simulation(20);
        tracker.record_simulation(30);
        tracker.record_simulation(40);
        tracker.record_simulation(50);
        
        let stats = tracker.stats();
        assert_eq!(stats.count, 5);
        assert_eq!(stats.min, 10);
        assert_eq!(stats.max, 50);
        assert_eq!(stats.avg, 30);
    }

    #[test]
    fn test_relay_latency_recorder() {
        let recorder = RelayLatencyRecorder::new("flashbots");
        thread::sleep(std::time::Duration::from_millis(5));
        let latency = recorder.complete();
        
        assert_eq!(latency.relay, "flashbots");
        assert!(latency.latency_ms >= 5);
    }

    #[test]
    fn test_multi_relay_tracker() {
        let mut tracker = MultiRelayTracker::new();
        tracker.add_relay(RelayLatency {
            relay: "flashbots".to_string(),
            latency_ms: 50,
        });
        tracker.add_relay(RelayLatency {
            relay: "bloXroute".to_string(),
            latency_ms: 30,
        });
        
        assert_eq!(tracker.avg_ms(), 40);
        assert_eq!(tracker.fastest().unwrap().latency_ms, 30);
        assert_eq!(tracker.slowest().unwrap().latency_ms, 50);
    }
}
