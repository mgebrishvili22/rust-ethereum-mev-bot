use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RollingInclusionEstimator {
    window: usize,
    outcomes: VecDeque<bool>,
}

impl RollingInclusionEstimator {
    pub fn new(window: usize) -> Self {
        Self {
            window: window.max(1),
            outcomes: VecDeque::with_capacity(window.max(1)),
        }
    }

    pub fn record(&mut self, included: bool) {
        if self.outcomes.len() == self.window {
            self.outcomes.pop_front();
        }
        self.outcomes.push_back(included);
    }

    pub fn sample_size(&self) -> usize {
        self.outcomes.len()
    }

    pub fn success_rate(&self) -> f64 {
        if self.outcomes.is_empty() {
            return 0.5;
        }
        let wins = self.outcomes.iter().filter(|&&x| x).count() as f64;
        wins / (self.outcomes.len() as f64)
    }

    pub fn failure_rate(&self) -> f64 {
        1.0 - self.success_rate()
    }

    pub fn implied_inclusion_prob_bps(&self) -> u16 {
        (self.success_rate() * 10_000.0).clamp(0.0, 10_000.0) as u16
    }
}