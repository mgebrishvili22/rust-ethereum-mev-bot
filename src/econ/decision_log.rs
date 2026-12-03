use super::{Decision, RiskSnapshot, SimObservation};
use anyhow::{Context, Result};
use chrono::Utc;
use serde::Serialize;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

#[derive(Debug, Serialize)]
pub struct DecisionLogLine {
    pub ts: String,
    pub id: String,
    pub decision: String,
    pub ev_wei: i128,
    pub gas_used: u64,
    pub base_fee_wei: u128,
    pub priority_fee_wei: u128,
    pub inclusion_prob_bps: u16,
    pub gross_profit_wei: i128,
    pub slippage_loss_wei: i128,
    pub variance_buffer_wei: i128,
    pub risk: RiskSnapshot,
    pub would_revert: bool,
    pub revert_class: Option<String>,
}

pub fn append_decision_jsonl(
    path: &str,
    obs: &SimObservation,
    decision: Decision,
    ev_wei: i128,
    risk: RiskSnapshot,
) -> Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create logs dir: {}", parent.display()))?;
    }

    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open decision log: {path}"))?;

    let line = DecisionLogLine {
        ts: Utc::now().to_rfc3339(),
        id: obs.id.clone(),
        decision: format!("{:?}", decision),
        ev_wei,
        gas_used: obs.gas_used,
        base_fee_wei: obs.fees.base_fee_wei,
        priority_fee_wei: obs.fees.priority_fee_wei,
        inclusion_prob_bps: obs.inclusion_prob_bps,
        gross_profit_wei: obs.gross_profit_wei,
        slippage_loss_wei: obs.slippage_loss_wei,
        variance_buffer_wei: obs.variance_buffer_wei,
        risk,
        would_revert: obs.would_revert,
        revert_class: obs.revert_class.clone(),
    };

    let json = serde_json::to_string(&line)?;
    writeln!(f, "{json}")?;
    Ok(())
}