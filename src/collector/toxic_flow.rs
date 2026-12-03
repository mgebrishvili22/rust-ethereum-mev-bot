//! Toxic Flow Detection - Identify informed traders and avoid adverse selection

use alloy::primitives::Address;
use serde::{Serialize, Deserialize};
use std::collections::HashMap;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraderProfile {
    pub address: Address,
    pub total_trades: u64,
    pub profitable_trades: u64,
    pub total_volume_usd: f64,
    pub avg_price_impact_bps: f64,
    pub toxicity_score: f64, // 0-100, higher = more toxic
    pub last_seen: u64,
}

#[derive(Debug, Clone)]
pub struct ToxicityAnalysis {
    pub is_toxic: bool,
    pub score: f64,
    pub reason: String,
    pub recommended_action: ToxicAction,
}

#[derive(Debug, Clone)]
pub enum ToxicAction {
    Ignore,         // Skip this flow entirely
    ReduceSize,     // Trade smaller size
    WiderSpread,    // Increase spread/slippage
    DelayExecution, // Wait for more info
    Normal,         // Process normally
}

pub struct ToxicFlowDetector {
    pub(crate) profiles: RwLock<HashMap<Address, TraderProfile>>,
    pub(crate) known_bots: RwLock<Vec<Address>>,
    toxicity_threshold: f64,
}

impl ToxicFlowDetector {
    pub fn new(toxicity_threshold: f64) -> Self {
        Self {
            profiles: RwLock::new(HashMap::new()),
            known_bots: RwLock::new(Vec::new()),
            toxicity_threshold,
        }
    }

    pub async fn analyze(
        &self,
        trader: Address,
        trade_size_usd: f64,
        _is_buy: bool,
    ) -> ToxicityAnalysis {
        let profiles = self.profiles.read().await;
        let known_bots = self.known_bots.read().await;

        // Check known bot list
        if known_bots.contains(&trader) {
            return ToxicityAnalysis {
                is_toxic: true,
                score: 100.0,
                reason: "Known MEV bot".to_string(),
                recommended_action: ToxicAction::Ignore,
            };
        }

        // Check trader profile
        if let Some(profile) = profiles.get(&trader) {
            if profile.toxicity_score > self.toxicity_threshold {
                let action = if profile.toxicity_score > 80.0 {
                    ToxicAction::Ignore
                } else if profile.toxicity_score > 60.0 {
                    ToxicAction::WiderSpread
                } else {
                    ToxicAction::ReduceSize
                };

                return ToxicityAnalysis {
                    is_toxic: true,
                    score: profile.toxicity_score,
                    reason: format!(
                        "High win rate: {:.1}%",
                        profile.profitable_trades as f64 / profile.total_trades as f64 * 100.0
                    ),
                    recommended_action: action,
                };
            }
        }

        // Heuristics for unknown traders
        let mut score = 0.0;
        let mut reasons = Vec::new();

        // Large trades are often informed
        if trade_size_usd > 100_000.0 {
            score += 20.0;
            reasons.push("Large trade size");
        }

        // Contract addresses are often bots
        // (would check bytecode in production)

        ToxicityAnalysis {
            is_toxic: score > self.toxicity_threshold,
            score,
            reason: if reasons.is_empty() {
                "Normal flow".to_string()
            } else {
                reasons.join(", ")
            },
            recommended_action: if score > self.toxicity_threshold {
                ToxicAction::ReduceSize
            } else {
                ToxicAction::Normal
            },
        }
    }

    pub async fn record_trade_outcome(
        &self,
        trader: Address,
        was_profitable: bool,
        price_impact_bps: f64,
        volume_usd: f64,
    ) {
        let mut profiles = self.profiles.write().await;
        let profile = profiles.entry(trader).or_insert(TraderProfile {
            address: trader,
            total_trades: 0,
            profitable_trades: 0,
            total_volume_usd: 0.0,
            avg_price_impact_bps: 0.0,
            toxicity_score: 0.0,
            last_seen: 0,
        });

        profile.total_trades += 1;
        if was_profitable {
            profile.profitable_trades += 1;
        }
        profile.total_volume_usd += volume_usd;
        profile.avg_price_impact_bps =
            (profile.avg_price_impact_bps * (profile.total_trades - 1) as f64 + price_impact_bps)
                / profile.total_trades as f64;

        // Recalculate toxicity score
        let win_rate = profile.profitable_trades as f64 / profile.total_trades as f64;
        let impact_factor = (profile.avg_price_impact_bps / 100.0).min(1.0);
        profile.toxicity_score = (win_rate * 70.0 + impact_factor * 30.0).min(100.0);
    }

    pub async fn add_known_bot(&self, address: Address) {
        self.known_bots.write().await.push(address);
    }

    pub async fn get_profile(&self, trader: Address) -> Option<TraderProfile> {
        self.profiles.read().await.get(&trader).cloned()
    }
}
