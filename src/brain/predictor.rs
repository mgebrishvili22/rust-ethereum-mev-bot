//! Predictive Models for Gas Price & Profitability
//!
//! This module implements statistical models to predict optimal gas prices
//! and transaction success probabilities based on historical data.

use super::memory::{Memory, TransactionRecord};
use alloy::primitives::U256;

/// Simple linear regression model for gas price prediction
#[derive(Debug, Clone)]
pub struct GasPredictor {
    /// Intercept term
    intercept: f64,
    /// Slope coefficient for congestion
    slope: f64,
    /// Confidence level (0.0 - 1.0)
    confidence: f64,
}

impl GasPredictor {
    /// Create a new gas predictor
    pub fn new() -> Self {
        Self {
            intercept: 0.0,
            slope: 0.0,
            confidence: 0.0,
        }
    }

    /// Train the model on historical data
    pub fn train(&mut self, memory: &Memory) {
        let records: Vec<_> = memory.recent_records(100);

        if records.len() < 10 {
            tracing::warn!(
                "Insufficient data for gas prediction (need 10+, have {})",
                records.len()
            );
            return;
        }

        // Extract features: congestion level and gas paid
        let data: Vec<(f64, f64)> = records
            .iter()
            .map(|r| {
                let congestion = r.congestion_level as f64;
                let gas = u256_to_f64(r.gas_paid);
                (congestion, gas)
            })
            .collect();

        // Simple linear regression: gas = intercept + slope * congestion
        let (intercept, slope, r_squared) = linear_regression(&data);

        self.intercept = intercept;
        self.slope = slope;
        self.confidence = r_squared;

        tracing::info!(
            " Gas Predictor trained: y = {:.2} + {:.2}x (R = {:.3})",
            intercept,
            slope,
            r_squared
        );
    }

    /// Predict optimal gas price given current congestion
    pub fn predict(&self, congestion_level: u8) -> PredictionResult {
        if self.confidence < 0.3 {
            return PredictionResult {
                predicted_gas: U256::ZERO,
                confidence: self.confidence,
                should_submit: false,
            };
        }

        let x = congestion_level as f64;
        let predicted = self.intercept + self.slope * x;

        PredictionResult {
            predicted_gas: f64_to_u256(predicted.max(0.0)),
            confidence: self.confidence,
            should_submit: self.confidence > 0.7,
        }
    }
}

impl Default for GasPredictor {
    fn default() -> Self {
        Self::new()
    }
}

/// Profitability predictor for strategies
#[derive(Debug, Clone)]
pub struct ProfitabilityPredictor {
    /// Strategy-specific success rates
    strategy_rates: std::collections::HashMap<String, f64>,
}

impl ProfitabilityPredictor {
    /// Create a new profitability predictor
    pub fn new() -> Self {
        Self {
            strategy_rates: std::collections::HashMap::new(),
        }
    }

    /// Train on historical data
    pub fn train(&mut self, memory: &Memory) {
        let strategies = ["sandwich", "backrun", "cyclic", "jit", "peg"];

        for strategy in strategies {
            let success_rate = memory.success_rate(strategy);
            self.strategy_rates
                .insert(strategy.to_string(), success_rate);

            tracing::info!(
                " Strategy '{}' success rate: {:.2}%",
                strategy,
                success_rate * 100.0
            );
        }
    }

    /// Get success probability for a strategy
    pub fn probability(&self, strategy: &str) -> f64 {
        self.strategy_rates.get(strategy).copied().unwrap_or(0.5)
    }

    /// Determine if a strategy should be executed based on threshold
    pub fn should_execute(&self, strategy: &str, threshold: f64) -> bool {
        self.probability(strategy) >= threshold
    }
}

impl Default for ProfitabilityPredictor {
    fn default() -> Self {
        Self::new()
    }
}

/// Result of a gas price prediction
#[derive(Debug, Clone)]
pub struct PredictionResult {
    /// Predicted gas price
    pub predicted_gas: U256,
    /// Confidence level (0.0 - 1.0)
    pub confidence: f64,
    /// Whether to submit immediately
    pub should_submit: bool,
}

/// Perform simple linear regression on 2D data
fn linear_regression(data: &[(f64, f64)]) -> (f64, f64, f64) {
    let n = data.len() as f64;

    // Calculate means
    let mean_x: f64 = data.iter().map(|(x, _)| x).sum::<f64>() / n;
    let mean_y: f64 = data.iter().map(|(_, y)| y).sum::<f64>() / n;

    // Calculate slope
    let numerator: f64 = data.iter().map(|(x, y)| (x - mean_x) * (y - mean_y)).sum();
    let denominator: f64 = data.iter().map(|(x, _)| (x - mean_x).powi(2)).sum();

    let slope = if denominator.abs() < f64::EPSILON {
        0.0
    } else {
        numerator / denominator
    };

    // Calculate intercept
    let intercept = mean_y - slope * mean_x;

    // Calculate R-squared
    let ss_tot: f64 = data.iter().map(|(_, y)| (y - mean_y).powi(2)).sum();
    let ss_res: f64 = data
        .iter()
        .map(|(x, y)| {
            let predicted = intercept + slope * x;
            (y - predicted).powi(2)
        })
        .sum();

    let r_squared = if ss_tot.abs() < f64::EPSILON {
        0.0
    } else {
        1.0 - (ss_res / ss_tot)
    };

    (intercept, slope, r_squared)
}

/// Convert U256 to f64 (lossy for large values)
fn u256_to_f64(value: U256) -> f64 {
    // Convert to u128 first, then to f64
    let as_u128 = if value > U256::from(u128::MAX) {
        u128::MAX
    } else {
        value.to::<u128>()
    };
    as_u128 as f64
}

/// Convert f64 to U256
fn f64_to_u256(value: f64) -> U256 {
    if value < 0.0 {
        return U256::ZERO;
    }
    let as_u128 = value as u128;
    U256::from(as_u128)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_linear_regression() {
        let data = vec![(1.0, 2.0), (2.0, 4.0), (3.0, 6.0), (4.0, 8.0)];

        let (intercept, slope, r_squared) = linear_regression(&data);

        // Perfect fit: y = 2x
        assert!((intercept - 0.0).abs() < 0.001);
        assert!((slope - 2.0).abs() < 0.001);
        assert!((r_squared - 1.0).abs() < 0.001);
    }

    #[test]
    fn test_u256_conversion() {
        let value = U256::from(1_000_000_u64);
        let as_f64 = u256_to_f64(value);
        let back = f64_to_u256(as_f64);

        assert_eq!(value, back);
    }
}
