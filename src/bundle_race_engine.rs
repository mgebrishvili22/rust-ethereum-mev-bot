/// MEV Bundle Race Engine
///
/// Ultra-low-latency multi-relay bundle racing system with adaptive bribing.
/// Maximizes bundle inclusion probability across multiple builders with <50ms overhead.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use std::collections::VecDeque;
use serde::{Serialize, Deserialize};
use parking_lot::Mutex;

// ═══════════════════════════════════════════════════════════════════════════
// PHASE 1: BUILDER RELAY MANAGER
// ═══════════════════════════════════════════════════════════════════════════

/// Builder relay types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BuilderRelay {
    Flashbots,
    BloXroute,
    Titan,
    Builder0x69,
    RsyncBuilder,
    BeaverBuild,
}

impl BuilderRelay {
    pub fn name(&self) -> &'static str {
        match self {
            BuilderRelay::Flashbots => "flashbots",
            BuilderRelay::BloXroute => "bloXroute",
            BuilderRelay::Titan => "titan",
            BuilderRelay::Builder0x69 => "builder0x69",
            BuilderRelay::RsyncBuilder => "rsync-builder",
            BuilderRelay::BeaverBuild => "beaverbuild",
        }
    }

    pub fn all() -> &'static [BuilderRelay] {
        &[
            BuilderRelay::Flashbots,
            BuilderRelay::BloXroute,
            BuilderRelay::Titan,
            BuilderRelay::Builder0x69,
            BuilderRelay::RsyncBuilder,
            BuilderRelay::BeaverBuild,
        ]
    }
}

/// Builder relay connection metrics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuilderMetrics {
    pub relay: BuilderRelay,
    pub latency_ms: u64,
    pub success_rate: f32, // 0.0-1.0
    pub recent_inclusions: u64,
    pub recent_misses: u64,
    pub last_error: Option<String>,
    pub last_error_time: Option<u64>, // timestamp
    pub connection_quality: f32, // 0.0-1.0
}

impl BuilderMetrics {
    pub fn new(relay: BuilderRelay) -> Self {
        Self {
            relay,
            latency_ms: 0,
            success_rate: 1.0,
            recent_inclusions: 0,
            recent_misses: 0,
            last_error: None,
            last_error_time: None,
            connection_quality: 1.0,
        }
    }

    /// Calculate builder ranking score (0.0-1.0, higher = better)
    pub fn ranking_score(&self) -> f32 {
        let latency_factor = if self.latency_ms > 0 {
            1.0 / (1.0 + self.latency_ms as f32 / 100.0)
        } else {
            1.0
        };

        let success_factor = self.success_rate * 0.6;
        let connection_factor = self.connection_quality * 0.4;

        (latency_factor * 0.5) + (success_factor * 0.3) + (connection_factor * 0.2)
    }

    pub fn update_latency(&mut self, latency_ms: u64) {
        // Exponential moving average
        self.latency_ms = (self.latency_ms * 3 + latency_ms) / 4;
    }

    pub fn record_success(&mut self) {
        self.recent_inclusions += 1;
        let total = self.recent_inclusions + self.recent_misses;
        if total > 1000 {
            self.recent_inclusions = (self.recent_inclusions + 1) / 2;
            self.recent_misses = (self.recent_misses + 1) / 2;
        }
        self.update_success_rate();
    }

    pub fn record_failure(&mut self, error: String) {
        self.recent_misses += 1;
        self.last_error = Some(error);
        self.last_error_time = Some(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64);
        let total = self.recent_inclusions + self.recent_misses;
        if total > 1000 {
            self.recent_inclusions = (self.recent_inclusions + 1) / 2;
            self.recent_misses = (self.recent_misses + 1) / 2;
        }
        self.update_success_rate();
    }

    fn update_success_rate(&mut self) {
        let total = self.recent_inclusions + self.recent_misses;
        if total > 0 {
            self.success_rate = self.recent_inclusions as f32 / (total as f32);
        }
    }
}

/// Builder relay manager - maintains connections and metrics
pub struct BuilderRelayManager {
    _builders: Vec<Arc<BuilderMetrics>>,
    builder_latencies: Arc<Vec<AtomicU64>>,
    builder_success: Arc<Vec<AtomicU64>>,
    builder_failures: Arc<Vec<AtomicU64>>,
}

impl BuilderRelayManager {
    pub fn new() -> Self {
        Self {
            _builders: BuilderRelay::all()
                .iter()
                .map(|relay| Arc::new(BuilderMetrics::new(*relay)))
                .collect::<Vec<_>>(),
            builder_latencies: Arc::new(
                (0..6).map(|_| AtomicU64::new(0)).collect(),
            ),
            builder_success: Arc::new(
                (0..6).map(|_| AtomicU64::new(0)).collect(),
            ),
            builder_failures: Arc::new(
                (0..6).map(|_| AtomicU64::new(0)).collect(),
            ),
        }
    }

    /// Get ranked builders (best first)
    pub fn get_ranked_builders(&self) -> Vec<BuilderRelay> {
        let mut builders = BuilderRelay::all().to_vec();
        builders.sort_by(|a, b| {
            let score_a = self.get_builder_score(*a);
            let score_b = self.get_builder_score(*b);
            score_b.partial_cmp(&score_a).unwrap_or(std::cmp::Ordering::Equal)
        });
        builders
    }

    pub fn get_builder_score(&self, relay: BuilderRelay) -> f32 {
        let idx = relay as usize;
        let latency = self.builder_latencies[idx].load(Ordering::Relaxed);
        let success = self.builder_success[idx].load(Ordering::Relaxed);
        let failures = self.builder_failures[idx].load(Ordering::Relaxed);

        let latency_factor = if latency > 0 {
            1.0 / (1.0 + latency as f32 / 100.0)
        } else {
            1.0
        };

        let success_rate = if success + failures > 0 {
            success as f32 / ((success + failures) as f32)
        } else {
            1.0
        };

        (latency_factor * 0.5) + (success_rate * 0.5)
    }

    pub fn record_submission(&self, relay: BuilderRelay, latency_ms: u64, success: bool) {
        let idx = relay as usize;
        self.builder_latencies[idx].store(latency_ms, Ordering::Relaxed);
        if success {
            self.builder_success[idx].fetch_add(1, Ordering::Relaxed);
        } else {
            self.builder_failures[idx].fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn get_metrics(&self) -> Vec<BuilderMetrics> {
        let mut metrics = Vec::new();
        for (idx, relay) in BuilderRelay::all().iter().enumerate() {
            let latency = self.builder_latencies[idx].load(Ordering::Relaxed);
            let success = self.builder_success[idx].load(Ordering::Relaxed);
            let failures = self.builder_failures[idx].load(Ordering::Relaxed);

            let success_rate = if success + failures > 0 {
                success as f32 / ((success + failures) as f32)
            } else {
                1.0
            };

            metrics.push(BuilderMetrics {
                relay: *relay,
                latency_ms: latency,
                success_rate,
                recent_inclusions: success,
                recent_misses: failures,
                last_error: None,
                last_error_time: None,
                connection_quality: 1.0,
            });
        }
        metrics
    }
}

impl Default for BuilderRelayManager {
    fn default() -> Self {
        Self::new()
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// PHASE 4: ADAPTIVE BRIBE ENGINE
// ═══════════════════════════════════════════════════════════════════════════

/// Adaptive bribe calculation engine
pub struct AdaptiveBribeEngine {
    min_profit_threshold_usd: f32,
    max_bribe_percentage: f32,
}

impl AdaptiveBribeEngine {
    pub fn new(min_profit_threshold_usd: f32, max_bribe_percentage: f32) -> Self {
        Self {
            min_profit_threshold_usd,
            max_bribe_percentage,
        }
    }

    /// Calculate optimal bribe percentage based on profit
    /// Returns (bribe_percentage, meets_profit_threshold)
    pub fn calculate_bribe(&self, profit_usd: f32) -> (f32, bool) {
        if profit_usd < self.min_profit_threshold_usd {
            return (0.0, false);
        }

        // Profit-based bribe curve
        let bribe_percentage = if profit_usd < 20.0 {
            15.0
        } else if profit_usd < 100.0 {
            25.0
        } else if profit_usd < 500.0 {
            35.0
        } else {
            45.0
        };

        (f32::min(bribe_percentage, self.max_bribe_percentage), true)
    }

    /// Calculate multiple bribe variants for multi-bundle strategy
    /// Returns vector of (bribe_percentage, variant_name)
    pub fn generate_bribe_variants(&self, base_profit_usd: f32) -> Vec<(f32, String)> {
        let (base_bribe, _) = self.calculate_bribe(base_profit_usd);

        vec![
            (base_bribe - 5.0, "aggressive".to_string()),
            (base_bribe, "standard".to_string()),
            (base_bribe + 5.0, "premium".to_string()),
        ]
            .into_iter()
            .filter(|(pct, _)| *pct > 0.0)
            .collect()
    }

    /// Calculate bribe amount in ETH
    pub fn calculate_bribe_eth(&self, profit_usd: f32, eth_price: f32) -> f32 {
        let (bribe_pct, _) = self.calculate_bribe(profit_usd);
        (profit_usd * bribe_pct / 100.0) / eth_price
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// PHASE 2 & 3: MULTI-BUNDLE STRATEGY & FANOUT
// ═══════════════════════════════════════════════════════════════════════════

/// Bundle variant for multi-bundle strategy
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleVariant {
    pub variant_id: u64,
    pub bribe_percentage: f32,
    pub variant_name: String,
    pub tx_ordering: u32, // 0=original, 1=reversed, 2=optimized
    pub gas_price_multiplier: f32,
}

impl BundleVariant {
    pub fn new(
        variant_id: u64,
        bribe_percentage: f32,
        variant_name: String,
    ) -> Self {
        Self {
            variant_id,
            bribe_percentage,
            variant_name,
            tx_ordering: 0,
            gas_price_multiplier: 1.0,
        }
    }
}

/// Bundle submission record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleSubmission {
    pub bundle_id: u64,
    pub variant_id: u64,
    pub relay: BuilderRelay,
    pub submission_latency_ms: u64,
    pub response_status: String,
    pub timestamp: u64,
}

/// Bundle race event for tracking
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleRaceEvent {
    pub block_number: u64,
    pub bundle_id: u64,
    pub created_at_ms: u64,
    pub variants: Vec<BundleVariant>,
    pub submissions: Vec<BundleSubmission>,
    pub accepted: bool,
    pub included: bool,
}

impl BundleRaceEvent {
    pub fn new(block_number: u64, bundle_id: u64) -> Self {
        Self {
            block_number,
            bundle_id,
            created_at_ms: 0,
            variants: Vec::new(),
            submissions: Vec::new(),
            accepted: false,
            included: false,
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// PHASE 6 & 9: EXECUTION TELEMETRY & LATENCY TRACKING
// ═══════════════════════════════════════════════════════════════════════════

/// Execution telemetry for bundle operations
pub struct ExecutionTelemetry {
    bundles_built: AtomicU64,
    bundles_submitted: AtomicU64,
    bundles_accepted: AtomicU64,
    bundles_included: AtomicU64,
    total_bundle_build_ms: AtomicU64,
    total_submission_latency_ms: AtomicU64,
    build_times: Arc<Mutex<VecDeque<u64>>>,
    submission_times: Arc<Mutex<VecDeque<u64>>>,
}

impl ExecutionTelemetry {
    pub fn new() -> Self {
        Self {
            bundles_built: AtomicU64::new(0),
            bundles_submitted: AtomicU64::new(0),
            bundles_accepted: AtomicU64::new(0),
            bundles_included: AtomicU64::new(0),
            total_bundle_build_ms: AtomicU64::new(0),
            total_submission_latency_ms: AtomicU64::new(0),
            build_times: Arc::new(parking_lot::Mutex::new(VecDeque::with_capacity(1000))),
            submission_times: Arc::new(parking_lot::Mutex::new(VecDeque::with_capacity(1000))),
        }
    }

    pub fn record_bundle_built(&self, build_time_ms: u64) {
        self.bundles_built.fetch_add(1, Ordering::Relaxed);
        self.total_bundle_build_ms.fetch_add(build_time_ms, Ordering::Relaxed);

        let mut times = self.build_times.lock();
        times.push_back(build_time_ms);
        if times.len() > 500 {
            times.pop_front();
        }
    }

    pub fn record_submission(&self, latency_ms: u64, accepted: bool) {
        self.bundles_submitted.fetch_add(1, Ordering::Relaxed);
        if accepted {
            self.bundles_accepted.fetch_add(1, Ordering::Relaxed);
        }
        self.total_submission_latency_ms.fetch_add(latency_ms, Ordering::Relaxed);

        let mut times = self.submission_times.lock();
        times.push_back(latency_ms);
        if times.len() > 500 {
            times.pop_front();
        }
    }

    pub fn record_inclusion(&self) {
        self.bundles_included.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get_stats(&self) -> TelemetryStats {
        let built = self.bundles_built.load(Ordering::Relaxed);
        let submitted = self.bundles_submitted.load(Ordering::Relaxed);
        let accepted = self.bundles_accepted.load(Ordering::Relaxed);
        let included = self.bundles_included.load(Ordering::Relaxed);
        let total_build = self.total_bundle_build_ms.load(Ordering::Relaxed);
        let total_submission = self.total_submission_latency_ms.load(Ordering::Relaxed);

        let avg_build_ms = if built > 0 { total_build / built } else { 0 };
        let avg_submission_ms = if submitted > 0 { total_submission / submitted } else { 0 };

        TelemetryStats {
            bundles_built: built,
            bundles_submitted: submitted,
            bundles_accepted: accepted,
            bundles_included: included,
            avg_bundle_build_ms: avg_build_ms,
            avg_submission_latency_ms: avg_submission_ms,
            submission_rate: if submitted > 0 {
                (accepted as f32 / submitted as f32) * 100.0
            } else {
                0.0
            },
            inclusion_rate: if accepted > 0 {
                (included as f32 / accepted as f32) * 100.0
            } else {
                0.0
            },
        }
    }

    pub fn get_percentiles(&self) -> LatencyPercentiles {
        let build_times = self.build_times.lock();
        let submission_times = self.submission_times.lock();

        LatencyPercentiles {
            build_p50: calculate_percentile(&build_times, 50),
            build_p95: calculate_percentile(&build_times, 95),
            build_p99: calculate_percentile(&build_times, 99),
            submission_p50: calculate_percentile(&submission_times, 50),
            submission_p95: calculate_percentile(&submission_times, 95),
            submission_p99: calculate_percentile(&submission_times, 99),
        }
    }
}

impl Default for ExecutionTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryStats {
    pub bundles_built: u64,
    pub bundles_submitted: u64,
    pub bundles_accepted: u64,
    pub bundles_included: u64,
    pub avg_bundle_build_ms: u64,
    pub avg_submission_latency_ms: u64,
    pub submission_rate: f32,
    pub inclusion_rate: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatencyPercentiles {
    pub build_p50: u64,
    pub build_p95: u64,
    pub build_p99: u64,
    pub submission_p50: u64,
    pub submission_p95: u64,
    pub submission_p99: u64,
}

fn calculate_percentile(values: &VecDeque<u64>, percentile: u32) -> u64 {
    if values.is_empty() {
        return 0;
    }

    let mut sorted: Vec<u64> = values.iter().copied().collect();
    sorted.sort();

    let idx = ((percentile as f32 / 100.0) * sorted.len() as f32).ceil() as usize;
    sorted.get(idx.saturating_sub(1)).copied().unwrap_or(0)
}

// ═══════════════════════════════════════════════════════════════════════════
// PHASE 5: BUNDLE TIMING STRATEGY
// ═══════════════════════════════════════════════════════════════════════════

/// Bundle submission timing strategy
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleSubmissionWave {
    Early,   // First 2/5 of block time
    Mid,     // Middle 1/5 of block time
    Late,    // Last 2/5 of block time
}

impl BundleSubmissionWave {
    pub fn from_block_progress(progress_percentage: f32) -> Option<Self> {
        match progress_percentage {
            p if p < 40.0 => Some(BundleSubmissionWave::Early),
            p if p < 60.0 => Some(BundleSubmissionWave::Mid),
            p if p < 100.0 => Some(BundleSubmissionWave::Late),
            _ => None,
        }
    }
}

/// Block timing tracker for multi-wave submission
pub struct BlockTimingTracker {
    block_start: Instant,
    block_time_ms: u64, // Usually 12000ms for Ethereum
    waves_submitted: Vec<BundleSubmissionWave>,
}

impl BlockTimingTracker {
    pub fn new(block_time_ms: u64) -> Self {
        Self {
            block_start: Instant::now(),
            block_time_ms,
            waves_submitted: Vec::new(),
        }
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.block_start.elapsed().as_millis() as u64
    }

    pub fn block_progress_percentage(&self) -> f32 {
        let elapsed = self.elapsed_ms();
        (elapsed as f32 / self.block_time_ms as f32) * 100.0
    }

    pub fn current_wave(&self) -> Option<BundleSubmissionWave> {
        BundleSubmissionWave::from_block_progress(self.block_progress_percentage())
    }

    pub fn should_submit_wave(&mut self, wave: BundleSubmissionWave) -> bool {
        if self.waves_submitted.contains(&wave) {
            return false; // Already submitted in this wave
        }
        self.waves_submitted.push(wave);
        true
    }

    pub fn time_until_wave_ms(&self, wave: BundleSubmissionWave) -> Option<u64> {
        let progress = self.block_progress_percentage();
        match wave {
            BundleSubmissionWave::Early => {
                if progress < 40.0 {
                    Some(((40.0 - progress) * self.block_time_ms as f32 / 100.0) as u64)
                } else {
                    None
                }
            }
            BundleSubmissionWave::Mid => {
                if progress < 60.0 {
                    Some(((60.0 - progress) * self.block_time_ms as f32 / 100.0) as u64)
                } else {
                    None
                }
            }
            BundleSubmissionWave::Late => {
                if progress < 100.0 {
                    Some(((100.0 - progress) * self.block_time_ms as f32 / 100.0) as u64)
                } else {
                    None
                }
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// PHASE 7: INCLUSION VERIFICATION
// ═══════════════════════════════════════════════════════════════════════════

/// Bundle inclusion verification record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InclusionVerification {
    pub bundle_id: u64,
    pub block_number: u64,
    pub expected_profit_usd: f32,
    pub actual_profit_usd: f32,
    pub was_included: bool,
    pub included_relay: Option<BuilderRelay>,
    pub verification_time_ms: u64,
}

impl InclusionVerification {
    pub fn profit_delta_usd(&self) -> f32 {
        self.actual_profit_usd - self.expected_profit_usd
    }

    pub fn verification_success(&self) -> bool {
        self.was_included && self.actual_profit_usd >= self.expected_profit_usd * 0.9
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// CORE BUNDLE RACE ENGINE
// ═══════════════════════════════════════════════════════════════════════════

/// Main MEV Bundle Race Engine
pub struct BundleRaceEngine {
    pub relay_manager: Arc<BuilderRelayManager>,
    pub bribe_engine: Arc<AdaptiveBribeEngine>,
    pub telemetry: Arc<ExecutionTelemetry>,
    bundle_counter: AtomicU64,
    recent_races: Arc<Mutex<VecDeque<BundleRaceEvent>>>,
}

impl BundleRaceEngine {
    pub fn new(
        min_profit_threshold_usd: f32,
        max_bribe_percentage: f32,
    ) -> Self {
        Self {
            relay_manager: Arc::new(BuilderRelayManager::new()),
            bribe_engine: Arc::new(AdaptiveBribeEngine::new(
                min_profit_threshold_usd,
                max_bribe_percentage,
            )),
            telemetry: Arc::new(ExecutionTelemetry::new()),
            bundle_counter: AtomicU64::new(0),
            recent_races: Arc::new(Mutex::new(VecDeque::with_capacity(1000))),
        }
    }

    pub fn create_bundle_id(&self) -> u64 {
        self.bundle_counter.fetch_add(1, Ordering::Relaxed)
    }

    /// Generate multi-bundle variants
    pub fn generate_bundle_variants(&self, profit_usd: f32) -> Vec<BundleVariant> {
        let variants = self.bribe_engine.generate_bribe_variants(profit_usd);

        variants
            .into_iter()
            .enumerate()
            .map(|(idx, (bribe_pct, name))| BundleVariant::new(idx as u64, bribe_pct, name))
            .collect()
    }

    /// Record bundle submission
    pub fn record_submission(
        &self,
        bundle_id: u64,
        variant_id: u64,
        relay: BuilderRelay,
        latency_ms: u64,
        status: &str,
        success: bool,
    ) {
        self.relay_manager.record_submission(relay, latency_ms, success);

        let submission = BundleSubmission {
            bundle_id,
            variant_id,
            relay,
            submission_latency_ms: latency_ms,
            response_status: status.to_string(),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        };

        // Update recent races (optional)
        let mut races = self.recent_races.lock();
        if let Some(race) = races.back_mut() {
            if race.bundle_id == bundle_id {
                race.submissions.push(submission);
                if success {
                    race.accepted = true;
                }
            }
        }
    }

    /// Verify inclusion after block
    pub fn verify_inclusion(
        &self,
        bundle_id: u64,
        block_number: u64,
        expected_profit: f32,
        actual_profit: f32,
        included_relay: Option<BuilderRelay>,
    ) -> InclusionVerification {
        let was_included = actual_profit > 0.0;
        if was_included {
            self.telemetry.record_inclusion();
        }

        InclusionVerification {
            bundle_id,
            block_number,
            expected_profit_usd: expected_profit,
            actual_profit_usd: actual_profit,
            was_included,
            included_relay,
            verification_time_ms: 0,
        }
    }

    /// Get current engine stats
    pub fn get_stats(&self) -> BundleRaceEngineStats {
        let telemetry = self.telemetry.get_stats();
        let builders = self.relay_manager.get_ranked_builders();

        BundleRaceEngineStats {
            telemetry,
            ranked_builders: builders,
            total_bundle_races: self.bundle_counter.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleRaceEngineStats {
    pub telemetry: TelemetryStats,
    pub ranked_builders: Vec<BuilderRelay>,
    pub total_bundle_races: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_builder_metrics_ranking() {
        let mut metrics = BuilderMetrics::new(BuilderRelay::Flashbots);
        metrics.latency_ms = 50;
        metrics.recent_inclusions = 95;
        metrics.recent_misses = 5;
        metrics.update_success_rate();

        let score = metrics.ranking_score();
        assert!(score > 0.5 && score < 1.0);
    }

    #[test]
    fn test_bribe_calculation() {
        let engine = AdaptiveBribeEngine::new(10.0, 50.0);

        let (bribe, valid) = engine.calculate_bribe(15.0);
        assert!(valid);
        assert_eq!(bribe, 15.0);

        let (bribe, valid) = engine.calculate_bribe(50.0);
        assert!(valid);
        assert_eq!(bribe, 25.0);

        let (_bribe, valid) = engine.calculate_bribe(5.0);
        assert!(!valid);
    }

    #[test]
    fn test_block_timing() {
        let tracker = BlockTimingTracker::new(12000);
        assert!(tracker.block_progress_percentage() < 5.0);

        let current = tracker.current_wave();
        assert_eq!(current, Some(BundleSubmissionWave::Early));
    }

    #[test]
    fn test_execution_telemetry() {
        let telem = ExecutionTelemetry::new();
        telem.record_bundle_built(15);
        telem.record_submission(20, true);
        telem.record_inclusion();

        let stats = telem.get_stats();
        assert_eq!(stats.bundles_built, 1);
        assert_eq!(stats.bundles_accepted, 1);
        assert_eq!(stats.bundles_included, 1);
    }
}
