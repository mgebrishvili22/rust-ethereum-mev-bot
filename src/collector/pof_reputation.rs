//! Private Orderflow Reputation Scoring
//!
//! Tracks which MEV-Share hint patterns historically lead to profitable
//! backruns and adjusts confidence scores dynamically.
//!
//! Scored dimensions:
//! - Router reputation: which routers produce profitable hints
//! - Function selector value: which selectors correlate with profit
//! - Pool familiarity: known pools vs unknown
//! - Gas usage bucket: high-gas swaps tend to be larger
//! - Time-of-day patterns: MEV-Share activity varies by hour
//! - Hint completeness: more data in hint = higher confidence
//!
//! Online learning: every outcome (included/missed/rejected) updates scores.

use alloy::primitives::Address;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::private_orderflow::{PrivateOpportunity, PrivateOppType};

// ============================================================================
// REPUTATION SCORES
// ============================================================================

/// Outcome of a private orderflow opportunity
#[derive(Debug, Clone, Copy)]
pub enum PofOutcome {
    /// Backrun was included on-chain, profit earned
    Included { profit_eth: f64 },
    /// Backrun was submitted but not included (lost auction)
    Missed,
    /// Opportunity skipped (no matching arb path found)
    Skipped,
    /// Simulation failed (bad hint data)
    SimFailed,
}

/// Running statistics for a scored entity
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReputationScore {
    /// Total times this entity appeared in a hint
    pub appearances: u64,
    /// Times a backrun against this entity was included
    pub inclusions: u64,
    /// Total profit earned (ETH)
    pub total_profit_eth: f64,
    /// Average profit per inclusion
    pub avg_profit_eth: f64,
    /// Win rate (inclusions / attempts)
    pub win_rate: f64,
    /// Number of simulation failures
    pub sim_failures: u64,
    /// Exponentially weighted moving average score [0, 1]
    pub ewma_score: f64,
    /// Last update timestamp (unix secs)
    pub last_updated: u64,
}

impl Default for ReputationScore {
    fn default() -> Self {
        Self {
            appearances: 0,
            inclusions: 0,
            total_profit_eth: 0.0,
            avg_profit_eth: 0.0,
            win_rate: 0.0,
            sim_failures: 0,
            ewma_score: 0.5, // Neutral prior
            last_updated: 0,
        }
    }
}

impl ReputationScore {
    /// Update the score with a new outcome
    fn record(&mut self, outcome: &PofOutcome) {
        self.appearances += 1;
        self.last_updated = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let alpha = 0.15_f64; // EWMA decay factor (higher = more reactive)

        match outcome {
            PofOutcome::Included { profit_eth } => {
                self.inclusions += 1;
                self.total_profit_eth += profit_eth;
                self.avg_profit_eth = self.total_profit_eth / self.inclusions as f64;
                self.win_rate = self.inclusions as f64 / self.appearances as f64;
                // Boost EWMA toward 1.0
                self.ewma_score = self.ewma_score * (1.0 - alpha) + 1.0 * alpha;
            }
            PofOutcome::Missed => {
                self.win_rate = self.inclusions as f64 / self.appearances as f64;
                // Slight penalty
                self.ewma_score = self.ewma_score * (1.0 - alpha) + 0.3 * alpha;
            }
            PofOutcome::Skipped => {
                // Neutral ? don't penalize heavily for skipping
                self.ewma_score = self.ewma_score * (1.0 - alpha * 0.5) + 0.4 * (alpha * 0.5);
            }
            PofOutcome::SimFailed => {
                self.sim_failures += 1;
                // Strong penalty for bad hint data
                self.ewma_score = self.ewma_score * (1.0 - alpha) + 0.1 * alpha;
            }
        }

        // Clamp
        self.ewma_score = self.ewma_score.clamp(0.01, 0.99);
    }
}

// ============================================================================
// POF REPUTATION MANAGER
// ============================================================================

/// Manages reputation for all private orderflow scoring dimensions
pub struct PofReputationManager {
    /// Per-router scores (by address)
    router_scores: DashMap<Address, ReputationScore>,
    /// Per-function-selector scores (first 4 bytes hex string)
    selector_scores: DashMap<String, ReputationScore>,
    /// Per-pool scores (pools touched in hints)
    pool_scores: DashMap<Address, ReputationScore>,
    /// Gas bucket scores (buckets: 0-100k, 100k-200k, 200k-500k, 500k+)
    gas_bucket_scores: DashMap<u8, ReputationScore>,
    /// Hour-of-day scores (0-23)
    hour_scores: DashMap<u8, ReputationScore>,
    /// Global stats
    pub total_hints: AtomicU64,
    pub total_acted: AtomicU64,
    pub total_included: AtomicU64,
    pub total_profit_eth: std::sync::atomic::AtomicU64, // stored as f64 bits
}

impl PofReputationManager {
    pub fn new() -> Self {
        Self {
            router_scores: DashMap::new(),
            selector_scores: DashMap::new(),
            pool_scores: DashMap::new(),
            gas_bucket_scores: DashMap::new(),
            hour_scores: DashMap::new(),
            total_hints: AtomicU64::new(0),
            total_acted: AtomicU64::new(0),
            total_included: AtomicU64::new(0),
            total_profit_eth: AtomicU64::new(0),
        }
    }

    /// Score an incoming private opportunity (higher = more confident)
    /// Returns adjusted confidence in [0, 1]
    pub fn score_opportunity(&self, opp: &PrivateOpportunity) -> f64 {
        self.total_hints.fetch_add(1, Ordering::Relaxed);

        let mut weighted_score = 0.0_f64;
        let mut total_weight = 0.0_f64;

        // 1. Router reputation (weight: 0.30)
        if let PrivateOppType::SwapBackrun { router, .. } = &opp.opportunity_type {
            if *router != Address::ZERO {
                let score = self.router_scores.get(router)
                    .map(|s| s.ewma_score)
                    .unwrap_or(0.5);
                weighted_score += score * 0.30;
                total_weight += 0.30;
            }
        }

        // 2. Pool familiarity (weight: 0.25 ? known profitable pools score higher)
        if !opp.pools_touched.is_empty() {
            let pool_avg: f64 = opp.pools_touched.iter()
                .map(|p| self.pool_scores.get(p).map(|s| s.ewma_score).unwrap_or(0.5))
                .sum::<f64>() / opp.pools_touched.len() as f64;
            weighted_score += pool_avg * 0.25;
            total_weight += 0.25;
        }

        // 3. Gas bucket (weight: 0.15)
        let gas_bucket = self.estimate_gas_bucket(opp);
        let gas_score = self.gas_bucket_scores.get(&gas_bucket)
            .map(|s| s.ewma_score)
            .unwrap_or(0.5);
        weighted_score += gas_score * 0.15;
        total_weight += 0.15;

        // 4. Hour-of-day (weight: 0.10)
        let hour = self.current_hour();
        let hour_score = self.hour_scores.get(&hour)
            .map(|s| s.ewma_score)
            .unwrap_or(0.5);
        weighted_score += hour_score * 0.10;
        total_weight += 0.10;

        // 5. Hint completeness bonus (weight: 0.20)
        let completeness = self.hint_completeness(opp);
        weighted_score += completeness * 0.20;
        total_weight += 0.20;

        // Normalize and combine with original classifier confidence
        let reputation_score = if total_weight > 0.0 {
            weighted_score / total_weight
        } else {
            0.5
        };

        // Blend: 60% classifier + 40% reputation (reputation grows as data accumulates)
        let data_maturity = (self.total_hints.load(Ordering::Relaxed) as f64 / 500.0).min(1.0);
        let reputation_weight = 0.40 * data_maturity;
        let classifier_weight = 1.0 - reputation_weight;

        let final_score = opp.confidence * classifier_weight + reputation_score * reputation_weight;
        final_score.clamp(0.0, 1.0)
    }

    /// Record the outcome of acting on a hint
    pub fn record_outcome(
        &self,
        opp: &PrivateOpportunity,
        outcome: PofOutcome,
    ) {
        // Update router score
        if let PrivateOppType::SwapBackrun { router, .. } = &opp.opportunity_type {
            if *router != Address::ZERO {
                self.router_scores.entry(*router).or_default().record(&outcome);
            }
        }

        // Update pool scores
        for pool in &opp.pools_touched {
            self.pool_scores.entry(*pool).or_default().record(&outcome);
        }

        // Update gas bucket score
        let gas_bucket = self.estimate_gas_bucket(opp);
        self.gas_bucket_scores.entry(gas_bucket).or_default().record(&outcome);

        // Update hour score
        let hour = self.current_hour();
        self.hour_scores.entry(hour).or_default().record(&outcome);

        // Update global counters
        match outcome {
            PofOutcome::Included { profit_eth } => {
                self.total_included.fetch_add(1, Ordering::Relaxed);
                self.total_acted.fetch_add(1, Ordering::Relaxed);
                // Atomic f64 add via bits
                let mut old = self.total_profit_eth.load(Ordering::Relaxed);
                loop {
                    let old_f = f64::from_bits(old);
                    let new_f = old_f + profit_eth;
                    match self.total_profit_eth.compare_exchange_weak(
                        old, new_f.to_bits(), Ordering::Relaxed, Ordering::Relaxed
                    ) {
                        Ok(_) => break,
                        Err(x) => old = x,
                    }
                }
            }
            PofOutcome::Missed => {
                self.total_acted.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    /// Get a summary of reputation state
    pub fn summary(&self) -> String {
        let hints = self.total_hints.load(Ordering::Relaxed);
        let acted = self.total_acted.load(Ordering::Relaxed);
        let included = self.total_included.load(Ordering::Relaxed);
        let profit = f64::from_bits(self.total_profit_eth.load(Ordering::Relaxed));
        let win_rate = if acted > 0 { included as f64 / acted as f64 * 100.0 } else { 0.0 };

        format!(
            "POF Reputation: hints={} acted={} included={} profit={:.4}ETH winrate={:.1}% routers={} pools={}",
            hints, acted, included, profit, win_rate,
            self.router_scores.len(), self.pool_scores.len()
        )
    }

    /// Export state for persistence
    pub fn export_state(&self) -> PofReputationState {
        PofReputationState {
            router_scores: self.router_scores.iter()
                .map(|e| (format!("{:?}", e.key()), e.value().clone()))
                .collect(),
            pool_scores: self.pool_scores.iter()
                .map(|e| (format!("{:?}", e.key()), e.value().clone()))
                .collect(),
            selector_scores: self.selector_scores.iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            total_hints: self.total_hints.load(Ordering::Relaxed),
            total_included: self.total_included.load(Ordering::Relaxed),
            total_profit_eth: f64::from_bits(self.total_profit_eth.load(Ordering::Relaxed)),
        }
    }

    // ====================================================================
    // HELPERS
    // ====================================================================

    fn estimate_gas_bucket(&self, opp: &PrivateOpportunity) -> u8 {
        // Estimate gas from value heuristic
        if opp.estimated_value_eth > 0.3 { 3 } // >500k gas
        else if opp.estimated_value_eth > 0.08 { 2 } // 200-500k
        else if opp.estimated_value_eth > 0.01 { 1 } // 100-200k
        else { 0 } // <100k
    }

    fn current_hour(&self) -> u8 {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        ((secs / 3600) % 24) as u8
    }

    fn hint_completeness(&self, opp: &PrivateOpportunity) -> f64 {
        let mut score = 0.0_f64;

        // Has router identified?
        if let PrivateOppType::SwapBackrun { router, is_v3 } = &opp.opportunity_type {
            if *router != Address::ZERO { score += 0.3; }
            if *is_v3 { score += 0.1; } // V3 hints tend to be more actionable
        }

        // Has pool addresses?
        if !opp.pools_touched.is_empty() {
            score += 0.3;
            if opp.pools_touched.len() > 1 { score += 0.1; }
        }

        // Has value estimate?
        if opp.estimated_value_eth > 0.01 { score += 0.2; }

        score.min(1.0)
    }
}

// ============================================================================
// SERIALIZATION FOR PERSISTENCE
// ============================================================================

#[derive(Debug, Serialize, Deserialize)]
pub struct PofReputationState {
    pub router_scores: Vec<(String, ReputationScore)>,
    pub pool_scores: Vec<(String, ReputationScore)>,
    pub selector_scores: Vec<(String, ReputationScore)>,
    pub total_hints: u64,
    pub total_included: u64,
    pub total_profit_eth: f64,
}
