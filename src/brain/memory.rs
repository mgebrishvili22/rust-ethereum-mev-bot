//! Transaction History & Memory Management
//!
//! This module maintains a persistent memory of all transaction attempts,
//! enabling the bot to learn from past successes and failures.

use alloy::primitives::{Address, U256};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::path::Path;

/// Maximum number of historical records to keep in memory
const MAX_HISTORY_SIZE: usize = 10_000;

/// Historical record of a single transaction attempt
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionRecord {
    /// Timestamp of the attempt
    pub timestamp: DateTime<Utc>,
    /// Transaction hash (if submitted)
    pub tx_hash: Option<String>,
    /// Strategy that generated this opportunity
    pub strategy: String,
    /// Gas price paid (in wei)
    pub gas_paid: U256,
    /// Bribe amount sent to builder (in wei)
    pub bribe_paid: U256,
    /// Expected profit (in wei)
    pub expected_profit: U256,
    /// Actual profit realized (if successful)
    pub actual_profit: Option<U256>,
    /// Builder used for submission
    pub builder_used: String,
    /// Whether the transaction was successful
    pub success: bool,
    /// Reason for failure (if applicable)
    pub failure_reason: Option<String>,
    /// Block number where executed/failed
    pub block_number: u64,
    /// Network congestion level (0-100)
    pub congestion_level: u8,
}

/// Central memory manager for transaction history
#[derive(Debug, Clone)]
pub struct Memory {
    /// Ring buffer of transaction records
    records: VecDeque<TransactionRecord>,
    /// Path to persistence file
    persistence_path: String,
}

impl Memory {
    /// Create a new Memory instance
    pub fn new(data_dir: &str) -> Self {
        let persistence_path = format!("{}/history.json", data_dir);
        let mut memory = Self {
            records: VecDeque::with_capacity(MAX_HISTORY_SIZE),
            persistence_path,
        };

        // Try to load existing history
        if let Err(e) = memory.load() {
            tracing::warn!("Failed to load history: {}. Starting fresh.", e);
        }

        memory
    }

    /// Add a new transaction record
    pub fn record(&mut self, record: TransactionRecord) {
        if self.records.len() >= MAX_HISTORY_SIZE {
            self.records.pop_front();
        }
        self.records.push_back(record);
    }

    /// Get all records
    pub fn all_records(&self) -> &VecDeque<TransactionRecord> {
        &self.records
    }

    /// Get records for a specific strategy
    pub fn records_for_strategy(&self, strategy: &str) -> Vec<&TransactionRecord> {
        self.records
            .iter()
            .filter(|r| r.strategy == strategy)
            .collect()
    }

    /// Get recent records (last N)
    pub fn recent_records(&self, n: usize) -> Vec<&TransactionRecord> {
        self.records.iter().rev().take(n).collect()
    }

    /// Calculate success rate for a strategy
    pub fn success_rate(&self, strategy: &str) -> f64 {
        let strategy_records: Vec<_> = self.records_for_strategy(strategy);
        if strategy_records.is_empty() {
            return 0.5; // Default neutral probability
        }

        let successful = strategy_records.iter().filter(|r| r.success).count();
        successful as f64 / strategy_records.len() as f64
    }

    /// Calculate average profit for successful transactions
    pub fn avg_profit(&self, strategy: &str) -> Option<U256> {
        let successful: Vec<_> = self
            .records_for_strategy(strategy)
            .into_iter()
            .filter(|r| r.success && r.actual_profit.is_some())
            .collect();

        if successful.is_empty() {
            return None;
        }

        let total: U256 = successful.iter().filter_map(|r| r.actual_profit).sum();

        Some(total / U256::from(successful.len()))
    }

    /// Get average gas paid in last N blocks
    pub fn avg_gas_recent(&self, blocks: usize) -> Option<U256> {
        let recent: Vec<_> = self.recent_records(blocks);
        if recent.is_empty() {
            return None;
        }

        let total: U256 = recent.iter().map(|r| r.gas_paid).sum();
        Some(total / U256::from(recent.len()))
    }

    /// Get congestion-based gas statistics
    pub fn gas_by_congestion(&self, congestion_level: u8) -> Option<U256> {
        let matching: Vec<_> = self
            .records
            .iter()
            .filter(|r| {
                r.congestion_level >= congestion_level.saturating_sub(10)
                    && r.congestion_level <= congestion_level.saturating_add(10)
            })
            .collect();

        if matching.is_empty() {
            return None;
        }

        let total: U256 = matching.iter().map(|r| r.gas_paid).sum();
        Some(total / U256::from(matching.len()))
    }

    /// Save history to disk
    pub fn save(&self) -> anyhow::Result<()> {
        let json = serde_json::to_string_pretty(&self.records)?;
        fs::write(&self.persistence_path, json)?;
        tracing::info!(
            " Saved {} transaction records to {}",
            self.records.len(),
            self.persistence_path
        );
        Ok(())
    }

    /// Load history from disk
    pub fn load(&mut self) -> anyhow::Result<()> {
        if !Path::new(&self.persistence_path).exists() {
            return Ok(()); // No history file yet
        }

        let json = fs::read_to_string(&self.persistence_path)?;
        self.records = serde_json::from_str(&json)?;
        tracing::info!(
            " Loaded {} transaction records from {}",
            self.records.len(),
            self.persistence_path
        );
        Ok(())
    }

    /// Get builder performance statistics
    pub fn builder_stats(&self, builder: &str) -> BuilderStats {
        let builder_records: Vec<_> = self
            .records
            .iter()
            .filter(|r| r.builder_used == builder)
            .collect();

        if builder_records.is_empty() {
            return BuilderStats::default();
        }

        let total = builder_records.len();
        let successful = builder_records.iter().filter(|r| r.success).count();
        let total_profit: U256 = builder_records.iter().filter_map(|r| r.actual_profit).sum();

        BuilderStats {
            total_submissions: total,
            successful_submissions: successful,
            success_rate: successful as f64 / total as f64,
            total_profit,
        }
    }
}

/// Builder performance statistics
#[derive(Debug, Clone, Default)]
pub struct BuilderStats {
    pub total_submissions: usize,
    pub successful_submissions: usize,
    pub success_rate: f64,
    pub total_profit: U256,
}

impl Drop for Memory {
    fn drop(&mut self) {
        if let Err(e) = self.save() {
            tracing::error!("Failed to save history on drop: {}", e);
        }
    }
}
