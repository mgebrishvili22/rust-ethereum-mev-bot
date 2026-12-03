use super::risk::RiskSnapshot;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedRisk {
    snapshot: RiskSnapshot,
}

pub fn load_risk_snapshot(path: &str) -> Result<Option<RiskSnapshot>> {
    let p = Path::new(path);
    if !p.exists() {
        return Ok(None);
    }
    let data = fs::read_to_string(p).with_context(|| format!("read risk state: {path}"))?;
    let parsed: PersistedRisk = serde_json::from_str(&data).with_context(|| format!("parse risk state: {path}"))?;
    Ok(Some(parsed.snapshot))
}

pub fn save_risk_snapshot(path: &str, snapshot: &RiskSnapshot) -> Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(parent).with_context(|| format!("create dir for risk state: {}", parent.display()))?;
    }

    let payload = PersistedRisk {
        snapshot: snapshot.clone(),
    };

    let tmp_path = format!("{path}.tmp");
    let json = serde_json::to_string_pretty(&payload)?;
    fs::write(&tmp_path, json).with_context(|| format!("write temp risk state: {tmp_path}"))?;
    fs::rename(&tmp_path, path).with_context(|| format!("atomic rename risk state: {tmp_path} -> {path}"))?;
    Ok(())
}