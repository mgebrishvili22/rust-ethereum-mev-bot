//! Dry Run Learner - Self-improvement through simulated execution
//! Tests strategies without risking capital and learns from outcomes

use alloy::primitives::{Address, U256};
use serde::{Serialize, Deserialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Simulation mode
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SimulationMode {
    Full,         // Full EVM simulation
    Mathematical, // Math-only (fast)
    Historical,   // Replay past blocks
}

/// A dry run trial
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DryRunTrial {
    pub id: u64,
    pub strategy_type: String,
    pub input_amount: U256,
    pub pools: Vec<Address>,
    pub tokens: Vec<Address>,
    pub block_number: u64,
    pub gas_price: U256,
    pub timestamp: u64,
}

/// Result of a dry run
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DryRunResult {
    pub trial_id: u64,
    pub success: bool,
    pub simulated_profit: i128,
    pub would_have_profit: i128, // Actual profit if executed
    pub gas_estimate: u64,
    pub execution_time_us: u64,
    pub reverted: bool,
    pub revert_reason: Option<String>,
    pub accuracy_score: f64, // How accurate was simulation vs reality
    pub learned_insights: Vec<String>,
}

/// Learned insight from dry runs
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearningInsight {
    pub category: InsightCategory,
    pub description: String,
    pub confidence: f64,
    pub samples: u64,
    pub action_recommendation: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InsightCategory {
    GasEstimation,
    SlippageAccuracy,
    TimingSensitivity,
    PoolBehavior,
    CompetitorPattern,
    ProfitPrediction,
    FailurePattern,
    OptimalInput,
}

/// Pool-specific learnings
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolLearning {
    pub pool: Address,
    pub avg_slippage: f64,
    pub gas_overhead: u64,
    pub optimal_input_range: (U256, U256),
    pub best_times: Vec<u64>,     // Timestamps of successful trades
    pub worst_times: Vec<u64>,    // Timestamps of failed trades
    pub competitor_activity: f64, // 0-1
    pub samples: u64,
}

/// The Dry Run Learner
pub struct DryRunLearner {
    /// Trial history
    trials: RwLock<Vec<DryRunTrial>>,
    /// Results history
    results: RwLock<Vec<DryRunResult>>,
    /// Learned insights
    pub(crate) insights: RwLock<HashMap<InsightCategory, Vec<LearningInsight>>>,
    /// Pool-specific learnings
    pub(crate) pool_learnings: RwLock<HashMap<Address, PoolLearning>>,
    /// Simulation accuracy tracking
    pub(crate) accuracy_history: RwLock<Vec<f64>>,
    /// Trial ID counter
    next_trial_id: RwLock<u64>,
    /// Current mode
    mode: RwLock<SimulationMode>,
    /// Is learning active?
    active: RwLock<bool>,
}

impl DryRunLearner {
    pub fn new() -> Self {
        Self {
            trials: RwLock::new(Vec::new()),
            results: RwLock::new(Vec::new()),
            insights: RwLock::new(HashMap::new()),
            pool_learnings: RwLock::new(HashMap::new()),
            accuracy_history: RwLock::new(Vec::new()),
            next_trial_id: RwLock::new(1),
            mode: RwLock::new(SimulationMode::Mathematical),
            active: RwLock::new(true),
        }
    }

    /// Create a new trial
    pub async fn create_trial(
        &self,
        strategy_type: &str,
        input_amount: U256,
        pools: Vec<Address>,
        tokens: Vec<Address>,
        block_number: u64,
        gas_price: U256,
    ) -> u64 {
        let id = {
            let mut next = self.next_trial_id.write().await;
            let id = *next;
            *next += 1;
            id
        };

        let trial = DryRunTrial {
            id,
            strategy_type: strategy_type.to_string(),
            input_amount,
            pools,
            tokens,
            block_number,
            gas_price,
            timestamp: current_timestamp(),
        };

        self.trials.write().await.push(trial);
        id
    }

    /// Record dry run result
    pub async fn record_result(&self, result: DryRunResult) {
        // Update pool learnings
        if let Some(trial) = self.get_trial(result.trial_id).await {
            for pool in &trial.pools {
                let mut learnings = self.pool_learnings.write().await;
                let learning = learnings.entry(*pool).or_default();
                learning.pool = *pool;
                learning.samples += 1;

                if result.success {
                    learning.best_times.push(trial.timestamp);
                    if learning.best_times.len() > 100 {
                        learning.best_times.remove(0);
                    }
                } else {
                    learning.worst_times.push(trial.timestamp);
                    if learning.worst_times.len() > 100 {
                        learning.worst_times.remove(0);
                    }
                }
            }
        }

        // Track accuracy
        {
            let mut accuracy = self.accuracy_history.write().await;
            accuracy.push(result.accuracy_score);
            if accuracy.len() > 10_000 {
                accuracy.remove(0);
            }
        }

        // Extract insights
        self.extract_insights(&result).await;

        // Store result
        {
            let mut results = self.results.write().await;
            if results.len() > 100_000 {
                results.remove(0);
            }
            results.push(result);
        }
    }

    /// Get a trial by ID
    async fn get_trial(&self, id: u64) -> Option<DryRunTrial> {
        self.trials
            .read()
            .await
            .iter()
            .find(|t| t.id == id)
            .cloned()
    }

    /// Extract insights from a result
    async fn extract_insights(&self, result: &DryRunResult) {
        let mut insights = self.insights.write().await;

        // Gas estimation insight
        if !result.learned_insights.is_empty() {
            for insight_text in &result.learned_insights {
                let category = if insight_text.contains("gas") {
                    InsightCategory::GasEstimation
                } else if insight_text.contains("slippage") {
                    InsightCategory::SlippageAccuracy
                } else if insight_text.contains("timing") {
                    InsightCategory::TimingSensitivity
                } else if insight_text.contains("profit") {
                    InsightCategory::ProfitPrediction
                } else if insight_text.contains("fail") || insight_text.contains("revert") {
                    InsightCategory::FailurePattern
                } else {
                    InsightCategory::PoolBehavior
                };

                let insight_list = insights.entry(category).or_default();

                // Check if similar insight exists
                if let Some(existing) = insight_list.iter_mut().find(|i| {
                    i.description
                        .contains(&insight_text[..insight_text.len().min(20)])
                }) {
                    existing.samples += 1;
                    existing.confidence = (existing.confidence + 0.1).min(1.0);
                } else if insight_list.len() < 100 {
                    insight_list.push(LearningInsight {
                        category,
                        description: insight_text.clone(),
                        confidence: 0.5,
                        samples: 1,
                        action_recommendation: String::new(),
                    });
                }
            }
        }

        // Auto-generate insight from accuracy
        if result.accuracy_score < 0.8 {
            let insight = LearningInsight {
                category: InsightCategory::ProfitPrediction,
                description: format!(
                    "Simulation accuracy low ({:.1}%) - predicted {} but actual would be {}",
                    result.accuracy_score * 100.0,
                    result.simulated_profit,
                    result.would_have_profit
                ),
                confidence: 0.6,
                samples: 1,
                action_recommendation: "Adjust slippage or gas assumptions".to_string(),
            };
            insights
                .entry(InsightCategory::ProfitPrediction)
                .or_default()
                .push(insight);
        }

        // Failure pattern insight
        if result.reverted {
            let reason = result
                .revert_reason
                .clone()
                .unwrap_or_else(|| "Unknown".to_string());
            let insight = LearningInsight {
                category: InsightCategory::FailurePattern,
                description: format!("Revert: {}", reason),
                confidence: 1.0,
                samples: 1,
                action_recommendation: "Avoid similar conditions".to_string(),
            };
            insights
                .entry(InsightCategory::FailurePattern)
                .or_default()
                .push(insight);
        }
    }

    /// Get insights by category
    pub async fn get_insights(&self, category: InsightCategory) -> Vec<LearningInsight> {
        self.insights
            .read()
            .await
            .get(&category)
            .cloned()
            .unwrap_or_default()
    }

    /// Get high-confidence insights
    pub async fn confident_insights(&self, min_confidence: f64) -> Vec<LearningInsight> {
        let insights = self.insights.read().await;
        insights
            .values()
            .flatten()
            .filter(|i| i.confidence >= min_confidence)
            .cloned()
            .collect()
    }

    /// Get pool learning
    pub async fn get_pool_learning(&self, pool: Address) -> Option<PoolLearning> {
        self.pool_learnings.read().await.get(&pool).cloned()
    }

    /// Get optimal input for a pool based on learnings
    pub async fn optimal_input(&self, pool: Address) -> Option<U256> {
        let learnings = self.pool_learnings.read().await;
        learnings.get(&pool).and_then(|l| {
            if l.optimal_input_range.0 > U256::ZERO {
                Some((l.optimal_input_range.0 + l.optimal_input_range.1) / U256::from(2))
            } else {
                None
            }
        })
    }

    /// Is this a good time to trade this pool?
    pub async fn is_good_time(&self, pool: Address) -> bool {
        let learnings = self.pool_learnings.read().await;
        if let Some(learning) = learnings.get(&pool) {
            let now = current_timestamp();
            let hour_of_day = (now % 86400) / 3600;

            // Check if current hour has more successes than failures
            let success_in_hour = learning
                .best_times
                .iter()
                .filter(|&&t| ((t % 86400) / 3600) == hour_of_day)
                .count();
            let failure_in_hour = learning
                .worst_times
                .iter()
                .filter(|&&t| ((t % 86400) / 3600) == hour_of_day)
                .count();

            success_in_hour > failure_in_hour || learning.samples < 10
        } else {
            true // Unknown pool, try it
        }
    }

    /// Average simulation accuracy
    pub async fn average_accuracy(&self) -> f64 {
        let accuracy = self.accuracy_history.read().await;
        if accuracy.is_empty() {
            0.0
        } else {
            accuracy.iter().sum::<f64>() / accuracy.len() as f64
        }
    }

    /// Set simulation mode
    pub async fn set_mode(&self, mode: SimulationMode) {
        *self.mode.write().await = mode;
    }

    /// Get current mode
    pub async fn mode(&self) -> SimulationMode {
        *self.mode.read().await
    }

    /// Enable/disable learning
    pub async fn set_active(&self, active: bool) {
        *self.active.write().await = active;
    }

    /// Is learning active?
    pub async fn is_active(&self) -> bool {
        *self.active.read().await
    }

    /// Stats
    pub async fn stats(&self) -> DryRunStats {
        let trials = self.trials.read().await;
        let results = self.results.read().await;
        let insights = self.insights.read().await;
        let pool_learnings = self.pool_learnings.read().await;

        let successful_trials = results.iter().filter(|r| r.success).count();
        let total_insights: usize = insights.values().map(|v| v.len()).sum();

        DryRunStats {
            total_trials: trials.len(),
            total_results: results.len(),
            successful_trials,
            success_rate: if results.is_empty() {
                0.0
            } else {
                successful_trials as f64 / results.len() as f64
            },
            average_accuracy: self.average_accuracy().await,
            total_insights,
            pools_learned: pool_learnings.len(),
            mode: self.mode().await,
            is_active: self.is_active().await,
        }
    }

    /// Clear old data
    pub async fn cleanup(&self, max_age_secs: u64) {
        let now = current_timestamp();

        {
            let mut trials = self.trials.write().await;
            trials.retain(|t| now - t.timestamp < max_age_secs);
        }

        // Keep insights but reduce confidence of old ones
        {
            let mut insights = self.insights.write().await;
            for list in insights.values_mut() {
                for insight in list.iter_mut() {
                    insight.confidence *= 0.95; // Decay
                }
                list.retain(|i| i.confidence > 0.1);
            }
        }
    }
}

impl Default for DryRunLearner {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct DryRunStats {
    pub total_trials: usize,
    pub total_results: usize,
    pub successful_trials: usize,
    pub success_rate: f64,
    pub average_accuracy: f64,
    pub total_insights: usize,
    pub pools_learned: usize,
    pub mode: SimulationMode,
    pub is_active: bool,
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub type SharedDryRunLearner = Arc<DryRunLearner>;

pub fn create_dry_run_learner() -> SharedDryRunLearner {
    Arc::new(DryRunLearner::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_create_trial() {
        let learner = DryRunLearner::new();

        let id = learner
            .create_trial(
                "TriangularArb",
                U256::from(1_000_000_000_000_000_000u128),
                vec![Address::repeat_byte(1), Address::repeat_byte(2)],
                vec![
                    Address::repeat_byte(10),
                    Address::repeat_byte(11),
                    Address::repeat_byte(12),
                ],
                18_000_000,
                U256::from(50_000_000_000u64),
            )
            .await;

        assert!(id > 0);

        let stats = learner.stats().await;
        assert_eq!(stats.total_trials, 1);
    }

    #[tokio::test]
    async fn test_record_and_learn() {
        let learner = DryRunLearner::new();

        let id = learner
            .create_trial(
                "CrossDexArb",
                U256::from(1e18 as u128),
                vec![Address::repeat_byte(1)],
                vec![Address::repeat_byte(10), Address::repeat_byte(11)],
                18_000_000,
                U256::from(50e9 as u64),
            )
            .await;

        learner
            .record_result(DryRunResult {
                trial_id: id,
                success: true,
                simulated_profit: 100_000,
                would_have_profit: 95_000,
                gas_estimate: 200_000,
                execution_time_us: 500,
                reverted: false,
                revert_reason: None,
                accuracy_score: 0.95,
                learned_insights: vec!["Gas estimation was accurate".to_string()],
            })
            .await;

        let stats = learner.stats().await;
        assert_eq!(stats.total_results, 1);
        assert_eq!(stats.successful_trials, 1);
        assert!(stats.average_accuracy > 0.9);
    }

    #[tokio::test]
    async fn test_pool_learning() {
        let learner = DryRunLearner::new();
        let pool = Address::repeat_byte(1);

        // Create successful trial
        let id = learner
            .create_trial(
                "Test",
                U256::from(1e18 as u128),
                vec![pool],
                vec![Address::repeat_byte(10)],
                18_000_000,
                U256::from(50e9 as u64),
            )
            .await;

        learner
            .record_result(DryRunResult {
                trial_id: id,
                success: true,
                simulated_profit: 1000,
                would_have_profit: 1000,
                gas_estimate: 100_000,
                execution_time_us: 100,
                reverted: false,
                revert_reason: None,
                accuracy_score: 1.0,
                learned_insights: vec![],
            })
            .await;

        let learning = learner.get_pool_learning(pool).await;
        assert!(learning.is_some());
        assert!(learning.unwrap().samples > 0);
    }
}
