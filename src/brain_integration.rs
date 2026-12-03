//! Brain Integration - Wrapper for AI-driven decision making
use std::sync::Arc;
use alloy::primitives::U256;
use chrono::Utc;

use rust_ethereum_mev_bot::brain::{Brain, BrainStats, Decision};
use rust_ethereum_mev_bot::brain::memory::TransactionRecord;

#[derive(Clone)]
pub struct BrainIntegration {
    brain: Arc<Brain>,
}

impl BrainIntegration {
    pub fn new(data_dir: &str, min_success_rate: f64) -> Self {
        let _ = std::fs::create_dir_all(data_dir);
        let brain = Brain::new(data_dir, min_success_rate);
        Self { brain: Arc::new(brain) }
    }

    pub fn should_execute_strategy(&self, strategy_name: &str) -> Decision {
        self.brain.should_execute_strategy(strategy_name)
    }

    pub fn dynamic_gas_multiplier(&self, base_gas: U256, congestion: u8) -> U256 {
        self.brain.dynamic_gas_multiplier(base_gas, congestion)
    }

    pub fn record_execution_result(
        &self,
        strategy: String,
        tx_hash: Option<String>,
        builder_used: String,
        success: bool,
        expected_profit: U256,
        actual_profit: Option<U256>,
        gas_paid: U256,
        bribe_paid: U256,
        block_number: u64,
        congestion_level: u8,
        failure_reason: Option<String>,
    ) {
        let record = TransactionRecord {
            timestamp: Utc::now(),
            tx_hash,
            strategy,
            gas_paid,
            bribe_paid,
            expected_profit,
            actual_profit,
            builder_used,
            success,
            failure_reason,
            block_number,
            congestion_level,
        };
        self.brain.record_transaction(record);
    }

    pub fn stats(&self) -> BrainStats {
        self.brain.stats()
    }
}
