use super::inclusion::RollingInclusionEstimator;
use anyhow::{Context, Result};
use std::fs;
use std::path::Path;

pub fn load_inclusion_state(path: &str) -> Result<Option<RollingInclusionEstimator>> {
    let p = Path::new(path);
    if !p.exists() {
        return Ok(None);
    }
    let data = fs::read_to_string(p).with_context(|| format!("read inclusion state: {path}"))?;
    let est: RollingInclusionEstimator = serde_json::from_str(&data)
        .with_context(|| format!("parse inclusion state: {path}"))?;
    Ok(Some(est))
}

pub fn save_inclusion_state(path: &str, est: &RollingInclusionEstimator) -> Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(parent).with_context(|| format!("create dir for inclusion state: {}", parent.display()))?;
    }

    let tmp_path = format!("{path}.tmp");
    let json = serde_json::to_string_pretty(est)?;
    fs::write(&tmp_path, json).with_context(|| format!("write temp inclusion state: {tmp_path}"))?;
    fs::rename(&tmp_path, path).with_context(|| format!("atomic rename inclusion state: {tmp_path} -> {path}"))?;
    Ok(())
}