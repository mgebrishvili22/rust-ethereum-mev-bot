//! # Trade Reporter (Priority #7 Optimization)
//!
//! Creates immutable JSON audit log for every trade execution.
//! Written to `logs/trades.jsonl` for post-mortem analysis.
//!
//! ## Log Format
//! ```json
//! {
//!   "timestamp": "2026-01-01T12:00:00.000Z",
//!   "strategy": "Sandwich",
//!   "profit_usd": 450.0,
//!   "gas_usd": 35.0,
//!   "net_usd": 415.0,
//!   "status": "submitted",
//!   "bundle_hash": "0x123...",
//!   "target_block": 12345678,
//!   "relay": "Flashbots"
//! }
//! ```

use alloy::primitives::TxHash;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{error, info};

/// Trade execution record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradeRecord {
    pub timestamp: String,
    pub strategy: String,
    pub profit_usd: f64,
    pub gas_usd: f64,
    pub net_usd: f64,
    pub status: TradeStatus,
    pub bundle_hash: String,
    pub target_block: u64,
    pub relay: String,

    // Optional fields for detailed analysis
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Vec<String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub amounts: Option<Vec<f64>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_count: Option<u32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TradeStatus {
    Submitted,
    Included,
    Reverted,
    Missed,
    Dropped,
}

/// JSONL writer for trade logs
pub struct TradeReporter {
    file: Arc<Mutex<File>>,
    log_path: String,
}

impl TradeReporter {
    /// Create new reporter (creates logs/ directory if needed)
    pub fn new(log_path: &str) -> Result<Self, std::io::Error> {
        // Create logs directory
        if let Some(parent) = Path::new(log_path).parent() {
            std::fs::create_dir_all(parent)?;
        }

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)?;

        info!(" Trade reporter initialized: {}", log_path);

        Ok(Self {
            file: Arc::new(Mutex::new(file)),
            log_path: log_path.to_string(),
        })
    }

    /// Log a trade execution (async-safe)
    pub async fn log_trade(&self, record: TradeRecord) -> Result<(), std::io::Error> {
        let json_line = serde_json::to_string(&record)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        let mut file = self.file.lock().await;
        writeln!(file, "{}", json_line)?;
        file.flush()?;

        Ok(())
    }

    /// Log a submitted bundle
    pub async fn log_submission(
        &self,
        strategy: &str,
        profit_usd: f64,
        gas_usd: f64,
        bundle_hash: TxHash,
        target_block: u64,
        relay: &str,
    ) {
        let record = TradeRecord {
            timestamp: Utc::now().to_rfc3339(),
            strategy: strategy.to_string(),
            profit_usd,
            gas_usd,
            net_usd: profit_usd - gas_usd,
            status: TradeStatus::Submitted,
            bundle_hash: format!("{:?}", bundle_hash),
            target_block,
            relay: relay.to_string(),
            tokens: None,
            amounts: None,
            retry_count: None,
            error_message: None,
        };

        if let Err(e) = self.log_trade(record).await {
            error!("Failed to write trade log: {}", e);
        }
    }

    /// Log a successful inclusion
    pub async fn log_success(&self, bundle_hash: TxHash, actual_profit: f64, actual_gas: f64) {
        let record = TradeRecord {
            timestamp: Utc::now().to_rfc3339(),
            strategy: "UNKNOWN".to_string(), // Would need to track this
            profit_usd: actual_profit,
            gas_usd: actual_gas,
            net_usd: actual_profit - actual_gas,
            status: TradeStatus::Included,
            bundle_hash: format!("{:?}", bundle_hash),
            target_block: 0, // Updated from chain data
            relay: "UNKNOWN".to_string(),
            tokens: None,
            amounts: None,
            retry_count: None,
            error_message: None,
        };

        if let Err(e) = self.log_trade(record).await {
            error!("Failed to write success log: {}", e);
        }
    }

    /// Log a bundle failure
    pub async fn log_failure(
        &self,
        bundle_hash: TxHash,
        status: TradeStatus,
        error: Option<String>,
    ) {
        let record = TradeRecord {
            timestamp: Utc::now().to_rfc3339(),
            strategy: "UNKNOWN".to_string(),
            profit_usd: 0.0,
            gas_usd: 0.0,
            net_usd: 0.0,
            status,
            bundle_hash: format!("{:?}", bundle_hash),
            target_block: 0,
            relay: "UNKNOWN".to_string(),
            tokens: None,
            amounts: None,
            retry_count: None,
            error_message: error,
        };

        if let Err(e) = self.log_trade(record).await {
            error!("Failed to write failure log: {}", e);
        }
    }

    /// Get log file path
    pub fn path(&self) -> &str {
        &self.log_path
    }
}

impl Default for TradeReporter {
    fn default() -> Self {
        Self::new("logs/trades.jsonl").expect("Failed to create default TradeReporter")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn test_trade_logging() {
        let test_path = "logs/test_trades.jsonl";

        // Clean up old test file
        let _ = fs::remove_file(test_path);

        let reporter = TradeReporter::new(test_path).unwrap();

        let record = TradeRecord {
            timestamp: Utc::now().to_rfc3339(),
            strategy: "TestStrategy".to_string(),
            profit_usd: 100.0,
            gas_usd: 10.0,
            net_usd: 90.0,
            status: TradeStatus::Submitted,
            bundle_hash: "0xtest123".to_string(),
            target_block: 12345,
            relay: "Flashbots".to_string(),
            tokens: None,
            amounts: None,
            retry_count: None,
            error_message: None,
        };

        reporter.log_trade(record).await.unwrap();

        // Verify file exists and contains JSON
        let contents = fs::read_to_string(test_path).unwrap();
        assert!(contents.contains("TestStrategy"));
        assert!(contents.contains("\"net_usd\":90.0"));

        // Clean up
        fs::remove_file(test_path).unwrap();
    }
}
