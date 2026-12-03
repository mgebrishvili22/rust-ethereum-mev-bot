use super::risk::RiskEngine;
use super::types::SimObservation;

#[derive(Debug, Clone)]
pub struct EconomicModelConfig {
    /// EV must exceed gasCost * multiplier (e.g. 1.2) to run.
    pub min_ev_over_gas_multiplier: f64,

    /// Hard gas limit cap for safety.
    pub max_gas_used: u64,

    /// If sim says revert, treat as hard discard.
    pub discard_if_would_revert: bool,
}

impl Default for EconomicModelConfig {
    fn default() -> Self {
        Self {
            min_ev_over_gas_multiplier: 1.2,
            max_gas_used: 300_000,
            discard_if_would_revert: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Execute,
    Discard,
    AutoDisabled,
}

#[derive(Debug, Clone)]
pub struct EconomicModel {
    cfg: EconomicModelConfig,
}

impl EconomicModel {
    pub fn new(cfg: EconomicModelConfig) -> Self {
        Self { cfg }
    }

    pub fn evaluate(&self, obs: &SimObservation, risk: &mut RiskEngine) -> (Decision, i128) {
        self.evaluate_with_multiplier(obs, risk, self.cfg.min_ev_over_gas_multiplier)
    }

    pub fn evaluate_with_multiplier(
        &self,
        obs: &SimObservation,
        risk: &mut RiskEngine,
        min_ev_over_gas_multiplier: f64,
    ) -> (Decision, i128) {
        if risk.is_disabled() {
            risk.record_skip(obs);
            return (Decision::AutoDisabled, 0);
        }

        if obs.gas_used > self.cfg.max_gas_used {
            risk.record_unexpected_revert(obs, "gas_used_exceeds_cap");
            risk.maybe_trip();
            return (Decision::Discard, i128::MIN / 2);
        }

        if self.cfg.discard_if_would_revert && obs.would_revert {
            risk.record_unexpected_revert(obs, obs.revert_class.as_deref().unwrap_or("sim_revert"));
            risk.maybe_trip();
            return (Decision::Discard, i128::MIN / 2);
        }

        let gas_price_wei = obs.fees.effective_gas_price_wei() as i128;
        let gas_cost_wei = (obs.gas_used as i128).saturating_mul(gas_price_wei);

        let inclusion_prob = (obs.inclusion_prob_bps as i128).clamp(0, 10_000);
        let non_inclusion_prob_bps = 10_000i128 - inclusion_prob;

        // Inclusion failure cost model (MVP): assume we pay some fraction of gas cost
        // due to retries / lost opportunity time. Start simple and conservative.
        // failure_cost = gas_cost * (1 - p(inclusion))
        let failure_cost_wei = gas_cost_wei.saturating_mul(non_inclusion_prob_bps) / 10_000;

        let ev_wei = obs
            .gross_profit_wei
            .saturating_sub(gas_cost_wei)
            .saturating_sub(failure_cost_wei)
            .saturating_sub(obs.slippage_loss_wei)
            .saturating_sub(obs.variance_buffer_wei);

        // Decision rule: EV must exceed gasCost * multiplier
        let min_ev_required = (gas_cost_wei as f64 * min_ev_over_gas_multiplier) as i128;

        if ev_wei >= min_ev_required {
            risk.record_positive(obs, ev_wei);
            (Decision::Execute, ev_wei)
        } else {
            risk.record_negative(obs, ev_wei);
            risk.maybe_trip();
            (Decision::Discard, ev_wei)
        }
    }
}