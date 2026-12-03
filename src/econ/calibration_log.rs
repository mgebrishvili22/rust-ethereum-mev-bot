use anyhow::{Context, Result};
use chrono::Utc;
use serde::Serialize;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

#[derive(Debug, Serialize)]
pub struct CalibrationLogLine {
    pub ts: String,
    pub tx_hash: String,
    pub outcome: String,

    pub predicted_ev_wei: i128,
    pub predicted_net_wei: i128,
    pub predicted_gross_profit_wei: i128,
    pub predicted_slippage_loss_wei: i128,
    pub predicted_gas_used: u64,
    pub predicted_base_fee_wei: u128,
    pub predicted_priority_fee_wei: u128,

    pub balance_before_wei: Option<u128>,
    pub balance_after_wei: Option<u128>,
    pub contract_delta_wei: Option<i128>,

    pub gas_paid_wei: Option<u128>,
    pub realized_pnl_wei: Option<i128>,
    pub prediction_error_wei: Option<i128>,

    pub note: Option<String>,
}

pub fn append_calibration_jsonl(path: &str, line: &CalibrationLogLine) -> Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create logs dir: {}", parent.display()))?;
    }

    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open calibration log: {path}"))?;

    let json = serde_json::to_string(line)?;
    writeln!(f, "{json}")?;
    Ok(())
}

pub fn now_ts() -> String {
    Utc::now().to_rfc3339()
}
