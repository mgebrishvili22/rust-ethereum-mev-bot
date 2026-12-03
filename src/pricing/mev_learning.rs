use std::collections::VecDeque;
use std::sync::{Arc, RwLock};
use serde::{Deserialize, Serialize};

/// Execution outcome for learning
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionOutcome {
    pub timestamp: u64,
    pub strategy: String,
    pub predicted_probability: f64,
    pub actual_success: bool,
    /// Route impact when the strategy reports it. None means the execution
    /// path did not produce a comparable impact measurement.
    #[serde(default)]
    pub impact_pct: Option<f64>,
    pub hops: usize,
    /// Base fee at dispatch time, kept distinct from the priority fee.
    #[serde(alias = "gas_price_gwei")]
    pub base_fee_gwei: u64,
    pub gross_profit_usd: f64,
}

/// Trait for observing MEV execution outcomes (no circular deps)
pub trait MevOutcomeObserver: Send + Sync {
    fn record_outcome(&self, outcome: ExecutionOutcome);
    fn get_sample_count(&self) -> usize;
    fn get_parameters(&self) -> LearnedParameters;
}

/// Learned model parameters
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LearnedParameters {
    pub base_success: f64,
    pub impact_penalty_exponent: f64,
    pub hop_decay_rate: f64,
    pub last_updated: u64,
    pub sample_count: usize,
}

impl Default for LearnedParameters {
    fn default() -> Self {
        Self {
            base_success: 0.60,
            impact_penalty_exponent: 0.10,
            hop_decay_rate: 0.95,
            last_updated: 0,
            sample_count: 0,
        }
    }
}

/// MEV learning engine
pub struct MevLearner {
    pub(crate) outcomes: Arc<RwLock<VecDeque<ExecutionOutcome>>>,
    pub(crate) parameters: Arc<RwLock<LearnedParameters>>,
    max_history: usize,
}

impl MevLearner {
    pub fn new(max_history: usize) -> Self {
        Self {
            outcomes: Arc::new(RwLock::new(VecDeque::with_capacity(max_history))),
            parameters: Arc::new(RwLock::new(LearnedParameters::default())),
            max_history,
        }
    }

    pub fn get_parameters(&self) -> LearnedParameters {
        self.parameters.read().unwrap().clone()
    }

    /// Return a stable snapshot for periodic persistence.
    pub fn snapshot(&self) -> (Vec<ExecutionOutcome>, LearnedParameters) {
        (
            self.outcomes.read().unwrap().iter().cloned().collect(),
            self.parameters.read().unwrap().clone(),
        )
    }

    /// Restore a bounded, validated history and its learned parameters.
    pub fn restore(&self, outcomes: Vec<ExecutionOutcome>, mut parameters: LearnedParameters) {
        let mut restored: VecDeque<_> = outcomes
            .into_iter()
            .filter_map(|mut outcome| {
                if !outcome.predicted_probability.is_finite()
                    || !outcome.gross_profit_usd.is_finite()
                {
                    return None;
                }
                outcome.predicted_probability = outcome.predicted_probability.clamp(0.0, 1.0);
                if outcome.impact_pct.is_some_and(|impact| !impact.is_finite()) {
                    outcome.impact_pct = None;
                }
                Some(outcome)
            })
            .collect();
        while restored.len() > self.max_history {
            restored.pop_front();
        }

        let defaults = LearnedParameters::default();
        if !parameters.base_success.is_finite() {
            parameters.base_success = defaults.base_success;
        }
        if !parameters.impact_penalty_exponent.is_finite() {
            parameters.impact_penalty_exponent = defaults.impact_penalty_exponent;
        }
        if !parameters.hop_decay_rate.is_finite() {
            parameters.hop_decay_rate = defaults.hop_decay_rate;
        }
        parameters.base_success = parameters.base_success.clamp(0.0, 1.0);
        parameters.impact_penalty_exponent = parameters.impact_penalty_exponent.clamp(0.0, 1.0);
        parameters.hop_decay_rate = parameters.hop_decay_rate.clamp(0.0, 1.0);

        parameters.sample_count = parameters.sample_count.max(restored.len());
        *self.outcomes.write().unwrap() = restored;
        *self.parameters.write().unwrap() = parameters;
    }

    /// Apply the learned global calibration residual after there are enough
    /// reconciled outcomes. Cold-start predictions remain advisory only.
    pub fn calibrate_probability(&self, raw_probability: f64) -> Option<f64> {
        if !raw_probability.is_finite() || !(0.0..=1.0).contains(&raw_probability) {
            return None;
        }
        let parameters = self.parameters.read().unwrap();
        if parameters.sample_count < 20 {
            return None;
        }
        let sample_count = parameters.sample_count as f64;
        let confidence = sample_count / (sample_count + 20.0);
        let correction = parameters.base_success - LearnedParameters::default().base_success;
        Some((raw_probability + correction * confidence).clamp(0.0, 1.0))
    }

    fn update_parameters(&self) {
        use std::time::{SystemTime, UNIX_EPOCH};
        use tracing::info;

        let outcomes = self.outcomes.read().unwrap();
        if outcomes.len() < 20 {
            return;
        }

        let total = outcomes.len();
        let successes = outcomes.iter().filter(|o| o.actual_success).count();
        let actual_rate = successes as f64 / total as f64;
        let predicted_rate: f64 = outcomes.iter().map(|o| o.predicted_probability).sum::<f64>() / total as f64;
        let error = actual_rate - predicted_rate;

        info!(
            " MEV Learning: {} samples, {:.1}% actual vs {:.1}% predicted (error: {:.1}%)",
            total, actual_rate * 100.0, predicted_rate * 100.0, error * 100.0
        );

        let mut params = self.parameters.write().unwrap();
        let learning_rate = 0.2;
        
        let base_adjustment = error * learning_rate;
        params.base_success = (params.base_success + base_adjustment).clamp(0.40, 0.80);

        let high_impact: Vec<_> = outcomes
            .iter()
            .filter(|o| o.impact_pct.map(|impact| impact > 2.0).unwrap_or(false))
            .collect();
        if high_impact.len() >= 5 {
            let hi_actual = high_impact.iter().filter(|o| o.actual_success).count() as f64 / high_impact.len() as f64;
            let hi_predicted = high_impact.iter().map(|o| o.predicted_probability).sum::<f64>() / high_impact.len() as f64;
            let hi_error = hi_actual - hi_predicted;

            if hi_error > 0.10 {
                params.impact_penalty_exponent = (params.impact_penalty_exponent - 0.01).max(0.05);
            } else if hi_error < -0.10 {
                params.impact_penalty_exponent = (params.impact_penalty_exponent + 0.01).min(0.20);
            }
        }

        params.last_updated = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        params.sample_count = total;

        info!("    base={:.3}, impact_exp={:.3}", params.base_success, params.impact_penalty_exponent);
    }
}

impl MevOutcomeObserver for MevLearner {
    fn record_outcome(&self, mut outcome: ExecutionOutcome) {
        if !outcome.predicted_probability.is_finite() || !outcome.gross_profit_usd.is_finite() {
            return;
        }
        outcome.predicted_probability = outcome.predicted_probability.clamp(0.0, 1.0);
        if outcome.impact_pct.is_some_and(|impact| !impact.is_finite()) {
            outcome.impact_pct = None;
        }
        let mut outcomes = self.outcomes.write().unwrap();
        
        if outcomes.len() >= self.max_history {
            outcomes.pop_front();
        }
        
        outcomes.push_back(outcome);
        let count = outcomes.len();
        drop(outcomes);

        if count % 10 == 0 && count >= 20 {
            self.update_parameters();
        }
    }

    fn get_sample_count(&self) -> usize {
        self.outcomes.read().unwrap().len()
    }

    fn get_parameters(&self) -> LearnedParameters {
       self.parameters.read().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_trait_observer() {
        let learner: Arc<dyn MevOutcomeObserver> = Arc::new(MevLearner::new(100));
        
        for i in 0..25 {
            learner.record_outcome(ExecutionOutcome {
                timestamp: i,
                strategy: "test".to_string(),
                predicted_probability: 0.60,
                actual_success: i % 3 == 0,
                impact_pct: Some(2.5),
                hops: 3,
                base_fee_gwei: 30,
                gross_profit_usd: 100.0,
            });
        }

        assert!(learner.get_sample_count() >= 20);
    }
}
