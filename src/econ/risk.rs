use super::types::SimObservation;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone)]
pub struct RiskEngineConfig {
    pub max_consecutive_negative_ev: u32,
    pub max_unexpected_revert_cluster: u32,
    pub max_inclusion_fail_spike: u32,
}

impl Default for RiskEngineConfig {
    fn default() -> Self {
        Self {
            max_consecutive_negative_ev: 3,
            max_unexpected_revert_cluster: 3,
            max_inclusion_fail_spike: 5,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RiskSnapshot {
    pub disabled: bool,
    pub consecutive_negative_ev: u32,
    pub unexpected_revert_cluster: u32,
    pub inclusion_fail_spike: u32,
    pub last_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RiskEngine {
    cfg: RiskEngineConfig,
    snap: RiskSnapshot,
}

impl RiskEngine {
    pub fn new(cfg: RiskEngineConfig) -> Self {
        Self {
            cfg,
            snap: RiskSnapshot::default(),
        }
    }

    pub fn snapshot(&self) -> RiskSnapshot {
        self.snap.clone()
    }

    pub fn set_snapshot(&mut self, snapshot: RiskSnapshot) {
        self.snap = snapshot;
    }

    pub fn is_disabled(&self) -> bool {
        self.snap.disabled
    }

    pub fn record_positive(&mut self, obs: &SimObservation, _ev: i128) {
        self.snap.last_id = Some(obs.id.clone());
        self.snap.consecutive_negative_ev = 0;
        self.snap.unexpected_revert_cluster = 0;
        self.snap.inclusion_fail_spike = 0;
    }

    pub fn record_negative(&mut self, obs: &SimObservation, _ev: i128) {
        self.snap.last_id = Some(obs.id.clone());
        self.snap.consecutive_negative_ev = self.snap.consecutive_negative_ev.saturating_add(1);

        // If inclusion prob is low, count it as an inclusion spike.
        if obs.inclusion_prob_bps < 1500 {
            self.snap.inclusion_fail_spike = self.snap.inclusion_fail_spike.saturating_add(1);
        } else {
            self.snap.inclusion_fail_spike = 0;
        }
    }

    pub fn record_unexpected_revert(&mut self, obs: &SimObservation, _class: &str) {
        self.snap.last_id = Some(obs.id.clone());
        self.snap.unexpected_revert_cluster = self.snap.unexpected_revert_cluster.saturating_add(1);
        self.snap.consecutive_negative_ev = self.snap.consecutive_negative_ev.saturating_add(1);
    }

    pub fn record_skip(&mut self, obs: &SimObservation) {
        self.snap.last_id = Some(obs.id.clone());
    }

    pub fn maybe_trip(&mut self) {
        if self.snap.consecutive_negative_ev >= self.cfg.max_consecutive_negative_ev {
            self.snap.disabled = true;
        }
        if self.snap.unexpected_revert_cluster >= self.cfg.max_unexpected_revert_cluster {
            self.snap.disabled = true;
        }
        if self.snap.inclusion_fail_spike >= self.cfg.max_inclusion_fail_spike {
            self.snap.disabled = true;
        }
    }

    pub fn reset(&mut self) {
        self.snap = RiskSnapshot::default();
    }
}