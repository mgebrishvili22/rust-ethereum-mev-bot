//! AI-Driven Decision Making & Self-Optimization Brain
//!
//! This module acts as the central intelligence of the MEV bot,
//! learning from past experiences and making predictive decisions.

pub mod memory;
pub mod predictor;

use alloy::primitives::U256;
use memory::{Memory, TransactionRecord};
use predictor::{GasPredictor, PredictionResult, ProfitabilityPredictor};
use std::sync::{Arc, RwLock};

/// The Brain - Central decision-making system
#[derive(Clone)]
pub struct Brain {
    /// Transaction history and memory
    memory: Arc<RwLock<Memory>>,
    /// Gas price predictor
    gas_predictor: Arc<RwLock<GasPredictor>>,
    /// Strategy profitability predictor
    profit_predictor: Arc<RwLock<ProfitabilityPredictor>>,
    /// Minimum success rate threshold for execution
    min_success_rate: f64,
}

impl Brain {
    /// Create a new Brain instance
    pub fn new(data_dir: &str, min_success_rate: f64) -> Self {
        let memory = Memory::new(data_dir);
        let mut gas_predictor = GasPredictor::new();
        let mut profit_predictor = ProfitabilityPredictor::new();

        // Initial training on existing history
        gas_predictor.train(&memory);
        profit_predictor.train(&memory);

        Self {
            memory: Arc::new(RwLock::new(memory)),
            gas_predictor: Arc::new(RwLock::new(gas_predictor)),
            profit_predictor: Arc::new(RwLock::new(profit_predictor)),
            min_success_rate,
        }
    }

    /// Record a transaction attempt for learning
    pub fn record_transaction(&self, record: TransactionRecord) {
        let mut memory = self.memory.write().unwrap_or_else(|e| e.into_inner());
        memory.record(record);

        // Periodically retrain models
        if memory.all_records().len().is_multiple_of(100) {
            drop(memory); // Release write lock
            self.retrain();
        }
    }

    /// Retrain all predictive models
    pub fn retrain(&self) {
        let memory = self.memory.read().unwrap_or_else(|e| e.into_inner());

        let mut gas_predictor = self
            .gas_predictor
            .write()
            .unwrap_or_else(|e| e.into_inner());
        gas_predictor.train(&memory);

        let mut profit_predictor = self
            .profit_predictor
            .write()
            .unwrap_or_else(|e| e.into_inner());
        profit_predictor.train(&memory);

        tracing::info!(" Brain retrained on {} records", memory.all_records().len());
    }

    /// Decide whether to execute a strategy
    pub fn should_execute_strategy(&self, strategy_name: &str) -> Decision {
        let predictor = self
            .profit_predictor
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let probability = predictor.probability(strategy_name);

        let should_execute = probability >= self.min_success_rate;

        Decision {
            execute: should_execute,
            confidence: probability,
            reason: if should_execute {
                format!(
                    "Success probability {:.1}% exceeds threshold {:.1}%",
                    probability * 100.0,
                    self.min_success_rate * 100.0
                )
            } else {
                format!(
                    "Success probability {:.1}% below threshold {:.1}%",
                    probability * 100.0,
                    self.min_success_rate * 100.0
                )
            },
        }
    }

    /// Predict optimal gas price for current conditions
    pub fn predict_gas(&self, congestion_level: u8) -> PredictionResult {
        let predictor = self.gas_predictor.read().unwrap_or_else(|e| e.into_inner());
        predictor.predict(congestion_level)
    }

    /// Get historical success rate for a strategy
    pub fn strategy_success_rate(&self, strategy: &str) -> f64 {
        let memory = self.memory.read().unwrap_or_else(|e| e.into_inner());
        memory.success_rate(strategy)
    }

    /// Get average profit for a strategy
    pub fn strategy_avg_profit(&self, strategy: &str) -> Option<U256> {
        let memory = self.memory.read().unwrap_or_else(|e| e.into_inner());
        memory.avg_profit(strategy)
    }

    /// Get builder performance statistics
    pub fn builder_performance(&self, builder: &str) -> memory::BuilderStats {
        let memory = self.memory.read().unwrap_or_else(|e| e.into_inner());
        memory.builder_stats(builder)
    }

    /// Get recent average gas price
    pub fn recent_avg_gas(&self, blocks: usize) -> Option<U256> {
        let memory = self.memory.read().unwrap_or_else(|e| e.into_inner());
        memory.avg_gas_recent(blocks)
    }

    /// Calculate dynamic gas multiplier based on predictions
    pub fn dynamic_gas_multiplier(&self, base_gas: U256, congestion: u8) -> U256 {
        let prediction = self.predict_gas(congestion);

        if prediction.confidence > 0.7 {
            // High confidence - use prediction
            prediction.predicted_gas
        } else if let Some(recent_avg) = self.recent_avg_gas(50) {
            // Medium confidence - use recent average with safety margin
            recent_avg * U256::from(110) / U256::from(100) // +10%
        } else {
            // Low confidence - use conservative multiplier
            base_gas * U256::from(120) / U256::from(100) // +20%
        }
    }

    /// Rank strategies by expected profitability
    pub fn rank_strategies(&self, strategies: &[String]) -> Vec<(String, f64)> {
        let predictor = self
            .profit_predictor
            .read()
            .unwrap_or_else(|e| e.into_inner());

        let mut ranked: Vec<_> = strategies
            .iter()
            .map(|s| (s.clone(), predictor.probability(s)))
            .collect();

        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        ranked
    }

    /// Get brain statistics for monitoring
    pub fn stats(&self) -> BrainStats {
        let memory = self.memory.read().unwrap_or_else(|e| e.into_inner());
        let gas_predictor = self.gas_predictor.read().unwrap_or_else(|e| e.into_inner());
        let profit_predictor = self
            .profit_predictor
            .read()
            .unwrap_or_else(|e| e.into_inner());

        BrainStats {
            total_records: memory.all_records().len(),
            gas_model_confidence: gas_predictor.predict(50).confidence,
            strategy_success_rates: vec![
                ("sandwich", profit_predictor.probability("sandwich")),
                ("backrun", profit_predictor.probability("backrun")),
                ("cyclic", profit_predictor.probability("cyclic")),
                ("jit", profit_predictor.probability("jit")),
                ("peg", profit_predictor.probability("peg")),
            ]
            .into_iter()
            .map(|(s, p)| (s.to_string(), p))
            .collect(),
        }
    }
}

/// Decision result from the Brain
#[derive(Debug, Clone)]
pub struct Decision {
    /// Whether to execute
    pub execute: bool,
    /// Confidence level (0.0 - 1.0)
    pub confidence: f64,
    /// Human-readable reason
    pub reason: String,
}

/// Brain statistics for monitoring
#[derive(Debug, Clone)]
pub struct BrainStats {
    /// Total transaction records
    pub total_records: usize,
    /// Gas model confidence
    pub gas_model_confidence: f64,
    /// Strategy success rates
    pub strategy_success_rates: std::collections::HashMap<String, f64>,
}

#[cfg(test)]
mod tests;
