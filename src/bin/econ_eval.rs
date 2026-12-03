use anyhow::{Context, Result};
use rust_ethereum_mev_bot::econ::{Decision, EconomicModel, EconomicModelConfig, RiskEngine, RiskEngineConfig, SimObservation};
use std::io::{self, BufRead};

fn main() -> Result<()> {
    dotenv::dotenv().ok();

    let cfg = EconomicModelConfig {
        min_ev_over_gas_multiplier: std::env::var("EV_GAS_MULT")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(1.2),
        max_gas_used: std::env::var("MAX_GAS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(300_000),
        discard_if_would_revert: true,
    };

    let mut risk = RiskEngine::new(RiskEngineConfig::default());
    let model = EconomicModel::new(cfg);

    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }

        let obs: SimObservation = serde_json::from_str(&line)
            .with_context(|| format!("failed to parse observation JSON: {line}"))?;

        let (decision, ev) = model.evaluate(&obs, &mut risk);
        let snap = risk.snapshot();

        println!(
            "id={} decision={:?} evWei={} disabled={} neg={} revertCluster={} inclSpike={}",
            obs.id,
            decision,
            ev,
            snap.disabled,
            snap.consecutive_negative_ev,
            snap.unexpected_revert_cluster,
            snap.inclusion_fail_spike
        );

        if decision == Decision::AutoDisabled {
            break;
        }
    }

    Ok(())
}