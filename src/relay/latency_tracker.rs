//! Latency Tracker — Per-builder EWMA latency monitoring with health scoring
//!
//! Features:
//! - Exponentially-weighted moving average (EWMA) for smooth latency tracking
//! - Percentile calculation (p50, p95, p99)
//! - Circuit breaker: auto-disable builders that consistently fail
//! - Health score: composite score from latency + error rate
//! - Thread-safe: all operations behind RwLock for concurrent access

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

use super::types::{BuilderHealth, BuilderLatencyStats};

/// Configuration for the latency tracker
#[derive(Debug, Clone)]
pub struct LatencyTrackerConfig {
    /// EWMA smoothing factor (0.0-1.0, higher = more weight on recent samples)
    pub ewma_alpha: f64,
    /// Maximum samples to retain per builder
    pub max_samples: usize,
    /// Latency threshold for Degraded status (ms)
    pub degraded_threshold_ms: f64,
    /// Latency threshold for Unhealthy status (ms)
    pub unhealthy_threshold_ms: f64,
    /// Error rate threshold for circuit breaking (0.0-1.0)
    pub circuit_break_error_rate: f64,
    /// Minimum samples before circuit breaking is active
    pub circuit_break_min_samples: u64,
    /// Duration to keep circuit broken before retry
    pub circuit_break_duration: Duration,
    /// Maximum consecutive failures before circuit break
    pub max_consecutive_failures: u32,
}

impl Default for LatencyTrackerConfig {
    fn default() -> Self {
        Self {
            ewma_alpha: 0.3,
            max_samples: 500,
            degraded_threshold_ms: 500.0,
            unhealthy_threshold_ms: 1500.0,
            circuit_break_error_rate: 0.7,
            circuit_break_min_samples: 10,
            circuit_break_duration: Duration::from_secs(60),
            max_consecutive_failures: 5,
        }
    }
}

/// Individual latency sample
#[derive(Debug, Clone)]
struct LatencySample {
    latency_ms: f64,
    success: bool,
    timestamp: Instant,
}

/// Per-builder tracking state
#[derive(Debug)]
struct BuilderTracker {
    name: String,
    /// Raw latency samples (ring buffer)
    samples: VecDeque<LatencySample>,
    /// EWMA latency
    ewma_latency_ms: f64,
    /// Total successes
    success_count: u64,
    /// Total failures
    failure_count: u64,
    /// Consecutive failures (reset on success)
    consecutive_failures: u32,
    /// Circuit breaker state
    circuit_broken_until: Option<Instant>,
    /// Last successful submission
    last_success: Option<Instant>,
    /// Last failure
    last_failure: Option<Instant>,
    /// Is this builder currently enabled
    enabled: bool,
}

impl BuilderTracker {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            samples: VecDeque::new(),
            ewma_latency_ms: 0.0,
            success_count: 0,
            failure_count: 0,
            consecutive_failures: 0,
            circuit_broken_until: None,
            last_success: None,
            last_failure: None,
            enabled: true,
        }
    }

    fn total_samples(&self) -> u64 {
        self.success_count + self.failure_count
    }

    fn success_rate(&self) -> f64 {
        let total = self.total_samples();
        if total == 0 {
            return 1.0; // Assume healthy until proven otherwise
        }
        self.success_count as f64 / total as f64
    }

    fn health(&self, config: &LatencyTrackerConfig) -> BuilderHealth {
        // Check circuit breaker first
        if let Some(until) = self.circuit_broken_until {
            if Instant::now() < until {
                return BuilderHealth::CircuitBroken;
            }
        }

        if !self.enabled {
            return BuilderHealth::Unhealthy;
        }

        // Need minimum samples for health assessment
        if self.total_samples() < 3 {
            return BuilderHealth::Healthy;
        }

        let error_rate = 1.0 - self.success_rate();
        if error_rate >= config.circuit_break_error_rate
            && self.total_samples() >= config.circuit_break_min_samples
        {
            return BuilderHealth::CircuitBroken;
        }

        if self.ewma_latency_ms > config.unhealthy_threshold_ms || error_rate > 0.5 {
            return BuilderHealth::Unhealthy;
        }

        if self.ewma_latency_ms > config.degraded_threshold_ms || error_rate > 0.2 {
            return BuilderHealth::Degraded;
        }

        BuilderHealth::Healthy
    }

    /// Calculate percentile from sorted samples
    fn percentile(&self, p: f64) -> f64 {
        let mut latencies: Vec<f64> = self
            .samples
            .iter()
            .filter(|s| s.success)
            .map(|s| s.latency_ms)
            .collect();

        if latencies.is_empty() {
            return 0.0;
        }

        latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let idx = ((p / 100.0) * (latencies.len() as f64 - 1.0)).round() as usize;
        latencies[idx.min(latencies.len() - 1)]
    }
}

// ============================================================================
// Public API
// ============================================================================

/// Thread-safe per-builder latency tracker
pub struct LatencyTracker {
    trackers: Arc<RwLock<HashMap<String, BuilderTracker>>>,
    config: LatencyTrackerConfig,
}

impl LatencyTracker {
    pub fn new(config: LatencyTrackerConfig) -> Self {
        Self {
            trackers: Arc::new(RwLock::new(HashMap::new())),
            config,
        }
    }

    /// Register a builder for tracking
    pub async fn register_builder(&self, name: &str) {
        let mut trackers = self.trackers.write().await;
        trackers.entry(name.to_string()).or_insert_with(|| {
            debug!("[LATENCY] Registered builder: {}", name);
            BuilderTracker::new(name)
        });
    }

    /// Record a successful submission
    pub async fn record_success(&self, builder: &str, latency: Duration) {
        let mut trackers = self.trackers.write().await;
        if let Some(tracker) = trackers.get_mut(builder) {
            let latency_ms = latency.as_secs_f64() * 1000.0;

            // Update EWMA
            if tracker.total_samples() == 0 {
                tracker.ewma_latency_ms = latency_ms;
            } else {
                tracker.ewma_latency_ms = self.config.ewma_alpha * latency_ms
                    + (1.0 - self.config.ewma_alpha) * tracker.ewma_latency_ms;
            }

            // Record sample
            if tracker.samples.len() >= self.config.max_samples {
                tracker.samples.pop_front();
            }
            tracker.samples.push_back(LatencySample {
                latency_ms,
                success: true,
                timestamp: Instant::now(),
            });

            tracker.success_count += 1;
            tracker.consecutive_failures = 0;
            tracker.last_success = Some(Instant::now());

            // Clear circuit breaker on success
            tracker.circuit_broken_until = None;

            debug!(
                "[LATENCY] {} OK: {:.1}ms (ewma={:.1}ms, rate={:.1}%)",
                builder,
                latency_ms,
                tracker.ewma_latency_ms,
                tracker.success_rate() * 100.0
            );
        }
    }

    /// Record a failed submission
    pub async fn record_failure(&self, builder: &str, latency: Duration, error: &str) {
        let mut trackers = self.trackers.write().await;
        if let Some(tracker) = trackers.get_mut(builder) {
            let latency_ms = latency.as_secs_f64() * 1000.0;

            // Record sample (but don't update EWMA with failure latency — it's often a timeout)
            if tracker.samples.len() >= self.config.max_samples {
                tracker.samples.pop_front();
            }
            tracker.samples.push_back(LatencySample {
                latency_ms,
                success: false,
                timestamp: Instant::now(),
            });

            tracker.failure_count += 1;
            tracker.consecutive_failures += 1;
            tracker.last_failure = Some(Instant::now());

            // Check circuit breaker
            if tracker.consecutive_failures >= self.config.max_consecutive_failures {
                let until = Instant::now() + self.config.circuit_break_duration;
                tracker.circuit_broken_until = Some(until);
                warn!(
                    "[LATENCY] {} CIRCUIT BROKEN: {} consecutive failures (disabled for {}s) — last error: {}",
                    builder,
                    tracker.consecutive_failures,
                    self.config.circuit_break_duration.as_secs(),
                    error
                );
            } else {
                debug!(
                    "[LATENCY] {} FAIL: {:.1}ms (consecutive={}, rate={:.1}%) — {}",
                    builder,
                    latency_ms,
                    tracker.consecutive_failures,
                    tracker.success_rate() * 100.0,
                    error
                );
            }
        }
    }

    /// Check if a builder is available (not circuit-broken)
    pub async fn is_available(&self, builder: &str) -> bool {
        let trackers = self.trackers.read().await;
        if let Some(tracker) = trackers.get(builder) {
            if let Some(until) = tracker.circuit_broken_until {
                if Instant::now() >= until {
                    return true; // Circuit break expired, allow retry
                }
                return false;
            }
            tracker.enabled
        } else {
            true // Unknown builder — allow
        }
    }

    /// Get stats for a specific builder
    pub async fn get_stats(&self, builder: &str) -> Option<BuilderLatencyStats> {
        let trackers = self.trackers.read().await;
        trackers.get(builder).map(|tracker| {
            let success_latencies: Vec<f64> = tracker
                .samples
                .iter()
                .filter(|s| s.success)
                .map(|s| s.latency_ms)
                .collect();

            let (min, max) = if success_latencies.is_empty() {
                (0.0, 0.0)
            } else {
                (
                    success_latencies
                        .iter()
                        .copied()
                        .fold(f64::INFINITY, f64::min),
                    success_latencies
                        .iter()
                        .copied()
                        .fold(f64::NEG_INFINITY, f64::max),
                )
            };

            BuilderLatencyStats {
                builder_name: builder.to_string(),
                avg_latency_ms: tracker.ewma_latency_ms,
                p50_latency_ms: tracker.percentile(50.0),
                p95_latency_ms: tracker.percentile(95.0),
                p99_latency_ms: tracker.percentile(99.0),
                min_latency_ms: min,
                max_latency_ms: max,
                sample_count: tracker.total_samples(),
                success_rate: tracker.success_rate(),
                health: tracker.health(&self.config),
                last_success: tracker.last_success,
                last_failure: tracker.last_failure,
            }
        })
    }

    /// Get stats for ALL builders, sorted by EWMA latency (fastest first)
    pub async fn get_all_stats(&self) -> Vec<BuilderLatencyStats> {
        let trackers = self.trackers.read().await;
        let mut stats: Vec<BuilderLatencyStats> = trackers
            .keys()
            .filter_map(|name| {
                let tracker = trackers.get(name)?;
                let success_latencies: Vec<f64> = tracker
                    .samples
                    .iter()
                    .filter(|s| s.success)
                    .map(|s| s.latency_ms)
                    .collect();

                let (min, max) = if success_latencies.is_empty() {
                    (0.0, 0.0)
                } else {
                    (
                        success_latencies
                            .iter()
                            .copied()
                            .fold(f64::INFINITY, f64::min),
                        success_latencies
                            .iter()
                            .copied()
                            .fold(f64::NEG_INFINITY, f64::max),
                    )
                };

                Some(BuilderLatencyStats {
                    builder_name: name.clone(),
                    avg_latency_ms: tracker.ewma_latency_ms,
                    p50_latency_ms: tracker.percentile(50.0),
                    p95_latency_ms: tracker.percentile(95.0),
                    p99_latency_ms: tracker.percentile(99.0),
                    min_latency_ms: min,
                    max_latency_ms: max,
                    sample_count: tracker.total_samples(),
                    success_rate: tracker.success_rate(),
                    health: tracker.health(&self.config),
                    last_success: tracker.last_success,
                    last_failure: tracker.last_failure,
                })
            })
            .collect();

        stats.sort_by(|a, b| {
            a.avg_latency_ms
                .partial_cmp(&b.avg_latency_ms)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        stats
    }

    /// Get the ordered list of healthy builders (fastest first)
    pub async fn get_healthy_builders(&self) -> Vec<String> {
        let stats = self.get_all_stats().await;
        stats
            .into_iter()
            .filter(|s| {
                s.health == BuilderHealth::Healthy || s.health == BuilderHealth::Degraded
            })
            .map(|s| s.builder_name)
            .collect()
    }

    /// Print latency report to logs
    pub async fn log_report(&self) {
        let stats = self.get_all_stats().await;
        if stats.is_empty() {
            return;
        }

        info!("========== BUILDER LATENCY REPORT ==========");
        for stat in &stats {
            let health_icon = match stat.health {
                BuilderHealth::Healthy => "🟢",
                BuilderHealth::Degraded => "🟡",
                BuilderHealth::Unhealthy => "🔴",
                BuilderHealth::CircuitBroken => "⛔",
            };
            info!(
                "  {} {} | ewma={:.1}ms p50={:.1}ms p95={:.1}ms p99={:.1}ms | rate={:.1}% ({} samples)",
                health_icon,
                stat.builder_name,
                stat.avg_latency_ms,
                stat.p50_latency_ms,
                stat.p95_latency_ms,
                stat.p99_latency_ms,
                stat.success_rate * 100.0,
                stat.sample_count,
            );
        }
        info!("=============================================");
    }
}
