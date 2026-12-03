//! Smart Data Manager - Learn from data, then compact to prevent bloat

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Compacted historical insight (small footprint)
#[derive(Debug, Clone)]
pub struct CompactedInsight {
    pub strategy: String,
    pub success_rate: f64,
    pub avg_profit_wei: u128,
    pub avg_execution_us: u64,
    pub best_gas_range: (u64, u64), // min, max gwei
    pub best_time_hours: Vec<u8>,   // 0-23
    pub samples_used: u64,
    pub last_updated: u64,
}

/// Raw data point (temporary, gets compacted)
#[derive(Debug, Clone)]
struct RawDataPoint {
    pub timestamp: u64,
    pub strategy: String,
    pub success: bool,
    pub profit_wei: u128,
    pub gas_price_gwei: u64,
    pub execution_time_us: u64,
    pub block_number: u64,
}

/// Data retention policy
#[derive(Debug, Clone)]
pub struct RetentionPolicy {
    /// Max raw data points before compaction
    pub max_raw_points: usize,
    /// Compaction trigger threshold
    pub compaction_threshold: usize,
    /// Keep last N compacted insights per strategy
    pub max_insights_per_strategy: usize,
    /// Min samples needed for reliable insight
    pub min_samples_for_insight: u64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_raw_points: 1000,
            compaction_threshold: 500,
            max_insights_per_strategy: 10,
            min_samples_for_insight: 50,
        }
    }
}

/// The Smart Data Manager
pub struct DataManager {
    /// Raw data buffer (gets compacted)
    raw_data: RwLock<VecDeque<RawDataPoint>>,
    /// Compacted insights (permanent, small)
    insights: RwLock<HashMap<String, VecDeque<CompactedInsight>>>,
    /// Live metrics (rolling window)
    live_metrics: RwLock<HashMap<String, LiveMetrics>>,
    /// Retention policy
    policy: RetentionPolicy,
    /// Total data points processed
    total_processed: std::sync::atomic::AtomicU64,
    /// Total compactions performed
    compaction_count: std::sync::atomic::AtomicU64,
}

/// Live rolling metrics (small, always current)
#[derive(Debug, Clone, Default)]
pub struct LiveMetrics {
    pub recent_successes: u32,
    pub recent_failures: u32,
    pub recent_profit_sum: u128,
    pub last_10_times_us: VecDeque<u64>,
}

impl DataManager {
    pub fn new(policy: RetentionPolicy) -> Self {
        Self {
            raw_data: RwLock::new(VecDeque::with_capacity(policy.max_raw_points)),
            insights: RwLock::new(HashMap::new()),
            live_metrics: RwLock::new(HashMap::new()),
            policy,
            total_processed: std::sync::atomic::AtomicU64::new(0),
            compaction_count: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Record a new data point
    pub async fn record(
        &self,
        strategy: &str,
        success: bool,
        profit_wei: u128,
        gas_gwei: u64,
        exec_us: u64,
        block: u64,
    ) {
        // Update live metrics (always)
        {
            let mut live = self.live_metrics.write().await;
            let m = live.entry(strategy.to_string()).or_default();
            if success {
                m.recent_successes += 1;
                m.recent_profit_sum += profit_wei;
            } else {
                m.recent_failures += 1;
            }
            m.last_10_times_us.push_back(exec_us);
            if m.last_10_times_us.len() > 10 {
                m.last_10_times_us.pop_front();
            }
        }

        // Add to raw buffer
        {
            let mut raw = self.raw_data.write().await;
            raw.push_back(RawDataPoint {
                timestamp: current_timestamp(),
                strategy: strategy.to_string(),
                success,
                profit_wei,
                gas_price_gwei: gas_gwei,
                execution_time_us: exec_us,
                block_number: block,
            });
        }

        self.total_processed
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        // Check if compaction needed
        let raw_len = self.raw_data.read().await.len();
        if raw_len >= self.policy.compaction_threshold {
            self.compact().await;
        }
    }

    /// Compact raw data into insights
    pub async fn compact(&self) {
        let mut raw = self.raw_data.write().await;

        if raw.len() < self.policy.min_samples_for_insight as usize {
            return; // Not enough data
        }

        // Group by strategy
        let mut by_strategy: HashMap<String, Vec<RawDataPoint>> = HashMap::new();
        for point in raw.drain(..) {
            by_strategy
                .entry(point.strategy.clone())
                .or_default()
                .push(point);
        }

        // Create compacted insights
        let mut insights = self.insights.write().await;

        for (strategy, points) in by_strategy {
            if points.len() < self.policy.min_samples_for_insight as usize {
                // Not enough data for this strategy, keep raw
                for p in points {
                    raw.push_back(p);
                }
                continue;
            }

            let insight = self.create_insight(&strategy, &points);

            let strategy_insights = insights.entry(strategy).or_insert_with(VecDeque::new);
            strategy_insights.push_back(insight);

            // Prune old insights
            while strategy_insights.len() > self.policy.max_insights_per_strategy {
                strategy_insights.pop_front();
            }
        }

        self.compaction_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Create a compacted insight from raw data
    fn create_insight(&self, strategy: &str, points: &[RawDataPoint]) -> CompactedInsight {
        let successes = points.iter().filter(|p| p.success).count();
        let success_rate = successes as f64 / points.len() as f64;

        let profit_sum: u128 = points.iter().map(|p| p.profit_wei).sum();
        let avg_profit = profit_sum / points.len() as u128;

        let time_sum: u64 = points.iter().map(|p| p.execution_time_us).sum();
        let avg_time = time_sum / points.len() as u64;

        // Find best gas range (from successful trades)
        let successful_gas: Vec<u64> = points
            .iter()
            .filter(|p| p.success)
            .map(|p| p.gas_price_gwei)
            .collect();
        let (min_gas, max_gas) = if successful_gas.is_empty() {
            (0, 100)
        } else {
            (
                *successful_gas.iter().min().unwrap(),
                *successful_gas.iter().max().unwrap(),
            )
        };

        // Find best hours (simplified - from successful trades)
        let mut hour_counts = [0u32; 24];
        for p in points.iter().filter(|p| p.success) {
            let hour = ((p.timestamp / 3600) % 24) as usize;
            hour_counts[hour] += 1;
        }
        let best_hours: Vec<u8> = hour_counts
            .iter()
            .enumerate()
            .filter(|(_, &count)| count > 0)
            .map(|(h, _)| h as u8)
            .take(6) // Top 6 hours
            .collect();

        CompactedInsight {
            strategy: strategy.to_string(),
            success_rate,
            avg_profit_wei: avg_profit,
            avg_execution_us: avg_time,
            best_gas_range: (min_gas, max_gas),
            best_time_hours: best_hours,
            samples_used: points.len() as u64,
            last_updated: current_timestamp(),
        }
    }

    /// Get latest insight for a strategy
    pub async fn get_insight(&self, strategy: &str) -> Option<CompactedInsight> {
        let insights = self.insights.read().await;
        insights.get(strategy)?.back().cloned()
    }

    /// Get all insights for a strategy
    pub async fn get_all_insights(&self, strategy: &str) -> Vec<CompactedInsight> {
        let insights = self.insights.read().await;
        insights
            .get(strategy)
            .map(|v| v.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Get live metrics
    pub async fn get_live(&self, strategy: &str) -> Option<LiveMetrics> {
        let live = self.live_metrics.read().await;
        live.get(strategy).cloned()
    }

    /// Get recommended gas range for strategy
    pub async fn recommended_gas(&self, strategy: &str) -> (u64, u64) {
        if let Some(insight) = self.get_insight(strategy).await {
            insight.best_gas_range
        } else {
            (20, 50) // Default 20-50 gwei
        }
    }

    /// Should we run this strategy now?
    pub async fn should_run(&self, strategy: &str, current_gas_gwei: u64) -> (bool, String) {
        // Check live metrics first
        if let Some(live) = self.get_live(strategy).await {
            let total = live.recent_successes + live.recent_failures;
            if total > 20 {
                let rate = live.recent_successes as f64 / total as f64;
                if rate < 0.05 {
                    return (
                        false,
                        format!("Recent success rate too low: {:.1}%", rate * 100.0),
                    );
                }
            }
        }

        // Check historical insight
        if let Some(insight) = self.get_insight(strategy).await {
            let (min_gas, max_gas) = insight.best_gas_range;
            if current_gas_gwei < min_gas || current_gas_gwei > max_gas * 2 {
                return (
                    false,
                    format!(
                        "Gas {} outside optimal range {}-{}",
                        current_gas_gwei, min_gas, max_gas
                    ),
                );
            }
        }

        (true, "OK".to_string())
    }

    /// Get storage stats
    pub async fn stats(&self) -> DataStats {
        let raw_len = self.raw_data.read().await.len();
        let insights = self.insights.read().await;
        let insight_count: usize = insights.values().map(|v| v.len()).sum();

        DataStats {
            raw_points: raw_len,
            compacted_insights: insight_count,
            total_processed: self
                .total_processed
                .load(std::sync::atomic::Ordering::Relaxed),
            compaction_count: self
                .compaction_count
                .load(std::sync::atomic::Ordering::Relaxed),
            strategies_tracked: insights.len(),
        }
    }

    /// Force cleanup - remove all raw data, keep only insights
    pub async fn force_cleanup(&self) {
        let mut raw = self.raw_data.write().await;
        raw.clear();

        // Reset live metrics
        let mut live = self.live_metrics.write().await;
        for m in live.values_mut() {
            m.recent_successes = 0;
            m.recent_failures = 0;
            m.recent_profit_sum = 0;
        }
    }
}

/// Data statistics
#[derive(Debug, Clone)]
pub struct DataStats {
    pub raw_points: usize,
    pub compacted_insights: usize,
    pub total_processed: u64,
    pub compaction_count: u64,
    pub strategies_tracked: usize,
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Shared data manager
pub type SharedDataManager = Arc<DataManager>;

pub fn create_data_manager(policy: RetentionPolicy) -> SharedDataManager {
    Arc::new(DataManager::new(policy))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_record_and_compact() {
        let policy = RetentionPolicy {
            max_raw_points: 100,
            compaction_threshold: 10,
            min_samples_for_insight: 5,
            ..Default::default()
        };
        let dm = DataManager::new(policy);

        // Record enough data to trigger compaction
        for i in 0..15 {
            dm.record("cyclic", i % 3 == 0, 1000 + i as u128, 30, 1000, 100 + i)
                .await;
        }

        let stats = dm.stats().await;
        assert!(stats.compaction_count >= 1);
    }

    #[tokio::test]
    async fn test_live_metrics() {
        let dm = DataManager::new(RetentionPolicy::default());

        dm.record("test", true, 1000, 30, 500, 1).await;
        dm.record("test", true, 2000, 30, 600, 2).await;
        dm.record("test", false, 0, 30, 700, 3).await;

        let live = dm.get_live("test").await.unwrap();
        assert_eq!(live.recent_successes, 2);
        assert_eq!(live.recent_failures, 1);
    }
}
