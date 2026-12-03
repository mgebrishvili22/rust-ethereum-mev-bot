use alloy::primitives::TxHash;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{create_dir_all, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptRecord {
	pub ts: DateTime<Utc>,
	pub opportunity_id: String,
	pub event: String,
	pub strategy: String,
	pub target_block: u64,
	pub tx_hash: Option<String>,
	pub expected_profit_wei: String,
	pub net_profit_wei: String,
	pub net_profit_usd: f64,
	pub gas_limit: u64,
	pub gas_estimated_cost_wei: u128,
	pub gas_estimated_cost_usd: f64,
	pub max_fee_gwei: u64,
	pub bribe_percentage: u8,
	pub dry_run: bool,
	pub flash_loan_amount_wei: Option<String>,
	pub flash_loan_token: Option<String>,
	pub note: Option<String>,
	pub error: Option<String>,
}

/// V45: Builder that captures common opportunity context once,
/// then stamps out AttemptRecord instances with minimal per-call data.
/// Eliminates ~250 lines of duplicated struct construction in main.rs.
#[derive(Clone)]
pub struct AttemptBuilder {
	pub opportunity_id: String,
	pub strategy: String,
	pub target_block: u64,
	pub expected_profit_wei: String,
	pub net_profit_wei: String,
	pub net_profit_usd: f64,
	pub gas_limit: u64,
	pub gas_estimated_cost_wei: u128,
	pub gas_estimated_cost_usd: f64,
	pub max_fee_gwei: u64,
	pub dry_run: bool,
	pub flash_loan_amount_wei: Option<String>,
	pub flash_loan_token: Option<String>,
}

impl AttemptBuilder {
	/// Build an AttemptRecord with the given event-specific fields.
	/// All common fields come from the builder; only event/bribe/note/error/tx_hash vary.
	pub fn build(
		&self,
		event: &str,
		bribe_percentage: u8,
		tx_hash: Option<String>,
		note: Option<String>,
		error: Option<String>,
	) -> AttemptRecord {
		AttemptRecord {
			ts: Utc::now(),
			opportunity_id: self.opportunity_id.clone(),
			event: event.to_string(),
			strategy: self.strategy.clone(),
			target_block: self.target_block,
			tx_hash,
			expected_profit_wei: self.expected_profit_wei.clone(),
			net_profit_wei: self.net_profit_wei.clone(),
			net_profit_usd: self.net_profit_usd,
			gas_limit: self.gas_limit,
			gas_estimated_cost_wei: self.gas_estimated_cost_wei,
			gas_estimated_cost_usd: self.gas_estimated_cost_usd,
			max_fee_gwei: self.max_fee_gwei,
			bribe_percentage,
			dry_run: self.dry_run,
			flash_loan_amount_wei: self.flash_loan_amount_wei.clone(),
			flash_loan_token: self.flash_loan_token.clone(),
			note,
			error,
		}
	}

	/// Convenience: event with note only, no bribe/tx_hash/error
	pub fn event(&self, event: &str, note: impl Into<Option<String>>) -> AttemptRecord {
		self.build(event, 0, None, note.into(), None)
	}

	/// Convenience: event with bribe percentage
	pub fn with_bribe(&self, event: &str, bribe: u8, note: impl Into<Option<String>>) -> AttemptRecord {
		self.build(event, bribe, None, note.into(), None)
	}

	/// Convenience: successful execution
	pub fn exec_ok(&self, bribe: u8, tx_hash: TxHash, note: impl Into<Option<String>>) -> AttemptRecord {
		self.build("exec_ok", bribe, Some(Telemetry::format_tx_hash(tx_hash)), note.into(), None)
	}

	/// Convenience: execution error
	pub fn exec_err(&self, bribe: u8, error: String, note: impl Into<Option<String>>) -> AttemptRecord {
		self.build("exec_err", bribe, None, note.into(), Some(error))
	}
}

#[derive(Clone)]
pub struct Telemetry {
	base_dir: PathBuf,
}

impl Telemetry {
	pub fn new(base_dir: impl Into<PathBuf>) -> Self {
		Self {
			base_dir: base_dir.into(),
		}
	}

	fn ensure_dir(&self) -> std::io::Result<()> {
		create_dir_all(&self.base_dir)
	}

	fn append_jsonl<T: Serialize>(&self, file_name: &str, value: &T) -> std::io::Result<()> {
		self.ensure_dir()?;

		let path = self.base_dir.join(file_name);
		let mut file = OpenOptions::new()
			.create(true)
			.append(true)
			.open(path)?;

		let line = serde_json::to_string(value)
			.unwrap_or_else(|_| "{\"error\":\"telemetry-serialize-failed\"}".to_string());
		file.write_all(line.as_bytes())?;
		file.write_all(b"\n")?;
		Ok(())
	}

	pub fn log_attempt(&self, rec: &AttemptRecord) {
		let _ = self.append_jsonl("attempts.jsonl", rec);
	}

	pub fn format_tx_hash(tx_hash: TxHash) -> String {
		format!("0x{}", hex::encode(tx_hash.as_slice()))
	}

	#[allow(dead_code)]
	pub fn base_dir(&self) -> &Path {
		&self.base_dir
	}
}
