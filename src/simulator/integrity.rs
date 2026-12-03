//! Phase 1: State Drift & Integrity Layer
//! 
//! Detects and classifies discrepancies between REVM simulation and on-chain reality.

use alloy::primitives::{Address, B256, U256};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn, error};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DriftKind {
    /// Minor gas or nonce shifts that don't affect profitability
    Harmless,
    /// Pending transaction overlay mismatch that is expected to resolve
    Temporary,
    /// Critical reserve mismatch or storage slot corruption (ABORT)
    Critical,
    /// State change due to a chain fork or reorg (ABORT)
    Reorg,
    /// Inconsistency between RPC nodes
    RpcInconsistency,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriftReport {
    pub kind: DriftKind,
    pub pool_address: Address,
    pub field: String,
    pub expected: String,
    pub actual: String,
    pub diff_percent: f64,
}

pub struct StateIntegrityManager {
    drift_threshold: f64,
}

impl StateIntegrityManager {
    pub fn new(drift_threshold: f64) -> Self {
        Self { drift_threshold }
    }

    /// Classifies a discrepancy between expected (simulated) and actual state
    pub fn classify_drift(
        &self,
        pool_address: Address,
        field: &str,
        expected: U256,
        actual: U256,
    ) -> Option<DriftReport> {
        if expected == actual {
            return None;
        }

        let diff = if expected > actual {
            expected.saturating_sub(actual)
        } else {
            actual.saturating_sub(expected)
        };

        let diff_f64 = diff.to::<u128>() as f64;
        let expected_f64 = expected.to::<u128>() as f64;
        
        let diff_percent = if expected_f64 > 0.0 {
            (diff_f64 / expected_f64) * 100.0
        } else {
            100.0
        };

        let kind = if diff_percent < self.drift_threshold {
            DriftKind::Harmless
        } else if diff_percent > 50.0 {
            DriftKind::Critical
        } else {
            // Heuristic: if it's a reserve field and changed significantly, it's likely critical
            if field.contains("reserve") || field.contains("balance") {
                DriftKind::Critical
            } else {
                DriftKind::Temporary
            }
        };

        let report = DriftReport {
            kind,
            pool_address,
            field: field.to_string(),
            expected: expected.to_string(),
            actual: actual.to_string(),
            diff_percent,
        };

        match kind {
            DriftKind::Harmless => debug!("[INTEGRITY] Harmless drift: {:?}", report),
            DriftKind::Temporary => warn!("[INTEGRITY] Temporary drift: {:?}", report),
            DriftKind::Critical | DriftKind::Reorg => error!("[INTEGRITY] CRITICAL drift: {:?}", report),
            DriftKind::RpcInconsistency => warn!("[INTEGRITY] RPC Inconsistency: {:?}", report),
        }

        Some(report)
    }
}

/// Post-Mortem Validator compares simulation predictions with real on-chain logs
pub struct PostMortemValidator {
    manager: StateIntegrityManager,
}

use alloy::rpc::types::Log;

impl PostMortemValidator {
    pub fn new() -> Self {
        Self {
            manager: StateIntegrityManager::new(0.01), // 0.01% threshold for harmless
        }
    }

    pub fn extract_deltas_from_logs(&self, logs: &[Log]) -> HashMap<Address, (U256, U256)> {
        let mut actual_states = HashMap::new();
        let sync_topic = B256::from_slice(&hex::decode("1c411e9a96e071241c2f21f7726b17ae89e3cab4c78be50437f83ad1a9771de2").unwrap());

        for log in logs {
            if log.topics().len() >= 1 && log.topics()[0] == sync_topic {
                // Uniswap V2 Sync(uint112 reserve0, uint112 reserve1)
                if log.data().data.len() >= 64 {
                    let r0 = U256::from_be_slice(&log.data().data[0..32]);
                    let r1 = U256::from_be_slice(&log.data().data[32..64]);
                    actual_states.insert(log.address(), (r0, r1));
                }
            }
        }
        actual_states
    }

    pub fn validate_execution(
        &self,
        expected_deltas: &[(Address, crate::simulator::PoolDelta)],
        actual_states: &HashMap<Address, (U256, U256)>,
    ) -> Vec<DriftReport> {
        let mut reports = Vec::new();

        for (addr, expected) in expected_deltas {
            if let Some((actual_r0, actual_r1)) = actual_states.get(addr) {
                let (exp_r0, exp_r1) = match expected {
                    crate::simulator::PoolDelta::V2 { reserve0, reserve1 } => (U256::from(*reserve0), U256::from(*reserve1)),
                    crate::simulator::PoolDelta::V3 { .. } => continue, // For now, only validate V2
                    crate::simulator::PoolDelta::V4 { .. } => continue, // concentrated-liq; not reserve-validated here
                };

                if let Some(r) = self.manager.classify_drift(*addr, "reserve0", exp_r0, *actual_r0) {
                    reports.push(r);
                }
                if let Some(r) = self.manager.classify_drift(*addr, "reserve1", exp_r1, *actual_r1) {
                    reports.push(r);
                }
            }
        }

        reports
    }
}
