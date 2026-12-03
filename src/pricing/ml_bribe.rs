//! Machine-Learning Bribe Tuner
//!
//! Uses online gradient descent on historical bundle outcomes to optimize
//! bribe percentages per strategy, gas regime, and competition level.
//!
//! Model Architecture:
//! - Feature vector: [strategy_type, gas_gwei, block_position, competition,
//!                    victim_class, time_in_block, prior_success_rate]
//! - Output: optimal bribe percentage (0-100)
//! - Loss function: inclusion regret — excess bribe wasted on included bundles
//!   + opportunity cost of rejected bundles
//! - Learning rate: adaptive (higher after failures, lower after successes)
//!
//! This replaces the static tiered bribe table with a continuously
//! learning model that adapts to changing builder preferences.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use parking_lot::RwLock;
use tracing::{debug, info};

/// Maximum outcome history for training
const MAX_HISTORY: usize = 2000;
/// Initial learning rate
const INITIAL_LR: f64 = 0.005;
/// Minimum learning rate (decays over time)
const MIN_LR: f64 = 0.0005;
/// Feature dimension
const NUM_FEATURES: usize = 7;

/// Recorded outcome of a bundle submission
#[derive(Debug, Clone)]
pub struct BribeOutcome {
    pub features: [f64; NUM_FEATURES],
    pub bribe_pct_used: f64,        // What we actually bid (0-100)
    pub was_included: bool,         // Did the bundle land on-chain?
    pub profit_if_included: f64,    // USD profit (0 if not included)
    pub gas_gwei: f64,
    pub timestamp: Instant,
}

/// Feature indices for readability
pub mod feature {
    pub const STRATEGY: usize = 0;    // 0=cyclic, 1=sandwich, 2=backrun, 3=jit, 4=peg
    pub const GAS_GWEI: usize = 1;    // Normalized: gas_gwei / 100
    pub const BLOCK_POS: usize = 2;   // Seconds into block / 12
    pub const COMPETITION: usize = 3; // 0-1 competition estimate
    pub const VICTIM_CLASS: usize = 4;// 0=whale, 0.33=mid, 0.67=retail, 1=bot
    pub const TIME_URGENCY: usize = 5;// Time pressure score 0-1
    pub const PRIOR_RATE: usize = 6;  // Historical success rate 0-1
}

/// Weights for the linear model
#[derive(Debug, Clone)]
struct ModelWeights {
    w: [f64; NUM_FEATURES],
    bias: f64,
}

impl Default for ModelWeights {
    fn default() -> Self {
        Self {
            // Initialize with reasonable priors
            w: [
                5.0,   // strategy type matters moderately
                0.3,   // higher gas = slightly higher bribe needed
                -2.0,  // later in block = lower bribe (less competition)
                10.0,  // competition is the strongest signal
                3.0,   // victim class affects builder preference
                4.0,   // time urgency increases bribe
                -5.0,  // high prior success rate = we can bid lower
            ],
            bias: 35.0,  // Base bribe ~35%
        }
    }
}

impl ModelWeights {
    /// Forward pass: features -> predicted optimal bribe %
    fn predict(&self, features: &[f64; NUM_FEATURES]) -> f64 {
        let mut y = self.bias;
        for i in 0..NUM_FEATURES {
            y += self.w[i] * features[i];
        }
        // Clamp to valid range [5, 80]
        y.clamp(5.0, 80.0)
    }

    /// Gradient update towards target bribe
    fn update(&mut self, features: &[f64; NUM_FEATURES], target: f64, lr: f64) {
        let pred = self.predict(features);
        let error = target - pred;

        // SGD update
        for i in 0..NUM_FEATURES {
            self.w[i] += lr * error * features[i];
        }
        self.bias += lr * error;

        // Weight decay to prevent explosion
        for w in &mut self.w {
            *w *= 0.9999;
        }
    }
}

/// ML Bribe Tuner — continuously learns optimal bribe from outcomes
pub struct MlBribeTuner {
    model: Arc<RwLock<ModelWeights>>,
    history: Arc<RwLock<VecDeque<BribeOutcome>>>,
    learning_rate: Arc<RwLock<f64>>,
    total_outcomes: AtomicU64,
    included_count: AtomicU64,
    total_regret: Arc<RwLock<f64>>,
}

impl MlBribeTuner {
    pub fn new() -> Self {
        Self {
            model: Arc::new(RwLock::new(ModelWeights::default())),
            history: Arc::new(RwLock::new(VecDeque::with_capacity(MAX_HISTORY))),
            learning_rate: Arc::new(RwLock::new(INITIAL_LR)),
            total_outcomes: AtomicU64::new(0),
            included_count: AtomicU64::new(0),
            total_regret: Arc::new(RwLock::new(0.0)),
        }
    }

    /// Predict optimal bribe percentage for a given context
    pub fn predict_bribe(&self, features: &[f64; NUM_FEATURES]) -> f64 {
        let model = self.model.read();
        let base = model.predict(features);

        // Add exploration noise (epsilon-greedy): 10% of the time, explore
        let exploration = if self.total_outcomes.load(Ordering::Relaxed) < 100 {
            // Early: more exploration
            (features[feature::GAS_GWEI] * 5.0).min(8.0)
        } else {
            0.0 // Converged: no exploration
        };

        (base + exploration).clamp(5.0, 80.0)
    }

    /// Build feature vector from strategy context
    pub fn build_features(
        strategy_type: u8,       // 0=cyclic, 1=sandwich, 2=backrun, 3=jit, 4=peg
        gas_gwei: f64,
        secs_into_block: f64,
        competition_level: f64,  // 0-1
        victim_class: f64,       // 0=whale, 0.33=mid, 0.67=retail, 1=bot
        time_urgency: f64,       // 0-1
        prior_success_rate: f64, // 0-1
    ) -> [f64; NUM_FEATURES] {
        [
            strategy_type as f64 / 4.0,    // Normalize to 0-1
            (gas_gwei / 100.0).min(3.0),   // Normalize, cap at 300 gwei
            (secs_into_block / 12.0).min(1.0),
            competition_level.clamp(0.0, 1.0),
            victim_class.clamp(0.0, 1.0),
            time_urgency.clamp(0.0, 1.0),
            prior_success_rate.clamp(0.0, 1.0),
        ]
    }

    /// Record the outcome of a bundle submission and learn from it
    pub fn record_outcome(&self, outcome: BribeOutcome) {
        let count = self.total_outcomes.fetch_add(1, Ordering::Relaxed);

        // Compute target bribe (what we SHOULD have bid)
        let target = if outcome.was_included {
            self.included_count.fetch_add(1, Ordering::Relaxed);
            // Included: we might have overpaid. Target = slightly lower
            // Regret = excess bribe above minimum needed
            let could_have_bid = (outcome.bribe_pct_used - 3.0).max(5.0);
            could_have_bid
        } else {
            // Not included: we underpaid. Target = higher
            // Should have bid ~15% more than we did
            (outcome.bribe_pct_used + 15.0).min(80.0)
        };

        // Compute regret
        let regret = if outcome.was_included {
            // Overpayment regret: how much extra did we pay?
            (outcome.bribe_pct_used - target).max(0.0) * outcome.profit_if_included / 100.0
        } else {
            // Missed opportunity regret: what profit did we leave on the table?
            outcome.profit_if_included.max(0.0) * 0.5 // Approximate
        };
        {
            let mut total = self.total_regret.write();
            *total += regret;
        }

        // Adaptive learning rate
        {
            let mut lr = self.learning_rate.write();
            if outcome.was_included {
                *lr = (*lr * 0.999).max(MIN_LR); // Decay slowly on success
            } else {
                *lr = (*lr * 1.05).min(INITIAL_LR * 2.0); // Boost on failure
            }
        }

        // Train the model
        let lr = *self.learning_rate.read();
        {
            let mut model = self.model.write();
            model.update(&outcome.features, target, lr);
        }

        // Store in history
        {
            let mut hist = self.history.write();
            if hist.len() >= MAX_HISTORY {
                hist.pop_front();
            }
            hist.push_back(outcome);
        }

        // Periodic logging
        if count % 100 == 0 && count > 0 {
            self.log_stats();
        }
    }

    /// Get current inclusion rate
    pub fn inclusion_rate(&self) -> f64 {
        let total = self.total_outcomes.load(Ordering::Relaxed);
        if total == 0 { return 0.0; }
        self.included_count.load(Ordering::Relaxed) as f64 / total as f64
    }

    /// Get total regret (USD lost to suboptimal bids)
    pub fn total_regret(&self) -> f64 {
        *self.total_regret.read()
    }

    /// Get current model weights for inspection
    pub fn get_weights(&self) -> [f64; NUM_FEATURES] {
        self.model.read().w
    }

    /// Get current learning rate
    pub fn current_lr(&self) -> f64 {
        *self.learning_rate.read()
    }

    /// Retrain on recent history (batch gradient descent)
    /// Call periodically (e.g. every 500 bundles)
    pub fn retrain_batch(&self) {
        let hist = self.history.read();
        if hist.len() < 50 { return; } // Need minimum data

        let lr = *self.learning_rate.read() * 0.1; // Lower LR for batch

        let mut model = self.model.write();

        // 3 epochs over recent history
        for _epoch in 0..3 {
            for outcome in hist.iter().rev().take(500) {
                let target = if outcome.was_included {
                    (outcome.bribe_pct_used - 3.0).max(5.0)
                } else {
                    (outcome.bribe_pct_used + 15.0).min(80.0)
                };
                model.update(&outcome.features, target, lr);
            }
        }

        info!(
            "ML Bribe: Retrained on {} samples | weights: [{:.1}, {:.1}, {:.1}, {:.1}, {:.1}, {:.1}, {:.1}] bias={:.1}",
            hist.len().min(500),
            model.w[0], model.w[1], model.w[2], model.w[3],
            model.w[4], model.w[5], model.w[6], model.bias,
        );
    }

    /// Log model stats
    fn log_stats(&self) {
        let total = self.total_outcomes.load(Ordering::Relaxed);
        let included = self.included_count.load(Ordering::Relaxed);
        let regret = *self.total_regret.read();
        let lr = *self.learning_rate.read();
        let model = self.model.read();

        info!(
            "ML Bribe: {}/{} included ({:.1}%) | regret: {:.2} | lr: {:.5} | bias: {:.1}",
            included, total, self.inclusion_rate() * 100.0,
            regret, lr, model.bias,
        );

        // Log learned feature importance
        let w = &model.w;
        debug!(
            "ML Bribe Weights: strat={:.2} gas={:.2} pos={:.2} comp={:.2} victim={:.2} urgent={:.2} prior={:.2}",
            w[0], w[1], w[2], w[3], w[4], w[5], w[6]
        );
    }

    /// Export model state for persistence
    pub fn export_state(&self) -> MlBribeState {
        let model = self.model.read();
        MlBribeState {
            weights: model.w,
            bias: model.bias,
            total_outcomes: self.total_outcomes.load(Ordering::Relaxed),
            included_count: self.included_count.load(Ordering::Relaxed),
            total_regret: *self.total_regret.read(),
        }
    }

    /// Import persisted model state
    pub fn import_state(&self, state: MlBribeState) {
        let mut model = self.model.write();
        model.w = state.weights;
        model.bias = state.bias;
        self.total_outcomes.store(state.total_outcomes, Ordering::Relaxed);
        self.included_count.store(state.included_count, Ordering::Relaxed);
        *self.total_regret.write() = state.total_regret;
        info!(
            "ML Bribe: Imported state ({} outcomes, {:.1}% inclusion)",
            state.total_outcomes,
            if state.total_outcomes > 0 {
                state.included_count as f64 / state.total_outcomes as f64 * 100.0
            } else { 0.0 }
        );
    }
}

/// Serializable model state for persistence
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MlBribeState {
    pub weights: [f64; NUM_FEATURES],
    pub bias: f64,
    pub total_outcomes: u64,
    pub included_count: u64,
    pub total_regret: f64,
}
