//! Competitor Tracker - Analyze other MEV bots and learn from their behavior

use alloy::primitives::{Address, B256, U256};
use serde::{Serialize, Deserialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Known competitor bot
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompetitorBot {
    pub address: Address,
    pub name: String, // Identified name if known
    pub first_seen: u64,
    pub total_txs: u64,
    pub successful_txs: u64,
    pub total_profit: U256,
    pub avg_gas_price: u64, // Their typical gas bidding
    pub strategies_used: Vec<String>,
    pub favorite_pools: Vec<Address>,
    pub active_hours: [u32; 24], // Activity per hour
    pub threat_level: ThreatLevel,
    pub last_seen: u64,
}

/// How dangerous is this competitor
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum ThreatLevel {
    Low,    // Slow, low volume
    Medium, // Active but beatable
    High,   // Fast, high volume
    Elite,  // Top tier, very hard to beat
}

/// Competitor action we observed
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompetitorAction {
    pub bot: Address,
    pub tx_hash: B256,
    pub block: u64,
    pub action_type: ActionType,
    pub pool: Option<Address>,
    pub profit_estimate: U256,
    pub gas_price: u64,
    pub timestamp: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum ActionType {
    Sandwich,
    Arbitrage,
    Liquidation,
    JIT,
    Backrun,
    Unknown,
}

/// Competitor pattern we learned
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompetitorPattern {
    pub bot: Address,
    pub pattern_type: String,
    pub occurrence_count: u64,
    pub conditions: Vec<String>,
    pub our_counter_strategy: Option<String>,
    pub effectiveness: f64, // How often we beat them when using counter
}

/// The Competitor Tracker
pub struct CompetitorTracker {
    pub(crate) bots: RwLock<HashMap<Address, CompetitorBot>>,
    recent_actions: RwLock<Vec<CompetitorAction>>,
    pub(crate) patterns: RwLock<HashMap<Address, Vec<CompetitorPattern>>>,
    /// Our win/loss record against each bot
    pub(crate) our_record: RwLock<HashMap<Address, (u64, u64)>>, // (wins, losses)
    /// Known elite bot addresses (from research)
    known_elites: RwLock<Vec<Address>>,
}

impl CompetitorTracker {
    #[inline]
    fn elite_min_profit_threshold_wei() -> U256 {
        let threshold_eth = std::env::var("COMPETE_ELITE_MIN_PROFIT_ETH")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .map(|v| v.clamp(0.0001, 5.0))
            .unwrap_or(0.005);
        let wei = (threshold_eth * 1e18).round() as u128;
        U256::from(wei)
    }

    #[inline]
    fn high_density_limit() -> usize {
        std::env::var("COMPETE_HIGH_DENSITY_LIMIT")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .map(|v| v.clamp(1, 12))
            .unwrap_or(3)
    }

    pub fn new() -> Self {
        use alloy::primitives::address;
        let elite_list = vec![
            address!("ae2fc483527b8ef99eb5d9b44875f005ba1fae13"), // Jared
            address!("ea35df26f76aae16bb7175695525d562efae138f"), // SCP
            address!("01fdc48ba0903bb1ae7c517c9287d88ea236f8e1"), // SCP
            address!("924465cf8cfc56b56539a5c59f2a85bfd64adb93"), // Peg Arb
            address!("33b41fe18d3a39046ad672f8a0c8c415454f629c"), // Peg Arb
            address!("9d56e8efd23dc2e554766842fff09d7c50e0b258"), // Peg Arb
        ];
        Self {
            bots: RwLock::new(HashMap::new()),
            recent_actions: RwLock::new(Vec::new()),
            patterns: RwLock::new(HashMap::new()),
            our_record: RwLock::new(HashMap::new()),
            known_elites: RwLock::new(elite_list),
        }
    }

    /// Record a competitor action we observed
    pub async fn record_action(&self, action: CompetitorAction) {
        // Update bot profile
        {
            let mut bots = self.bots.write().await;
            let bot = bots.entry(action.bot).or_insert_with(|| CompetitorBot {
                address: action.bot,
                name: format!("Bot_{}", &action.bot.to_string()[..8]),
                first_seen: action.timestamp,
                total_txs: 0,
                successful_txs: 0,
                total_profit: U256::ZERO,
                avg_gas_price: 0,
                strategies_used: vec![],
                favorite_pools: vec![],
                active_hours: [0; 24],
                threat_level: ThreatLevel::Medium,
                last_seen: 0,
            });

            bot.total_txs += 1;
            if action.profit_estimate > U256::ZERO {
                bot.successful_txs += 1;
                bot.total_profit += action.profit_estimate;
            }
            bot.avg_gas_price = (bot.avg_gas_price + action.gas_price) / 2;
            bot.last_seen = action.timestamp;

            // Track strategy usage
            let strategy = format!("{:?}", action.action_type);
            if !bot.strategies_used.contains(&strategy) {
                bot.strategies_used.push(strategy);
            }

            // Track favorite pools
            if let Some(pool) = action.pool {
                if !bot.favorite_pools.contains(&pool) && bot.favorite_pools.len() < 50 {
                    bot.favorite_pools.push(pool);
                }
            }

            // Track active hours
            let hour = ((action.timestamp / 3600) % 24) as usize;
            bot.active_hours[hour] += 1;

            // Update threat level
            bot.threat_level = self.calculate_threat_level(bot);
        }

        // Store recent action
        {
            let mut actions = self.recent_actions.write().await;
            actions.push(action);
            // Keep only last 1000 actions
            if actions.len() > 1000 {
                actions.remove(0);
            }
        }
    }

    /// Calculate threat level based on bot metrics
    fn calculate_threat_level(&self, bot: &CompetitorBot) -> ThreatLevel {
        let success_rate = if bot.total_txs > 0 {
            bot.successful_txs as f64 / bot.total_txs as f64
        } else {
            0.0
        };

        let profit_per_tx = if bot.total_txs > 0 {
            bot.total_profit / U256::from(bot.total_txs)
        } else {
            U256::ZERO
        };

        let high_volume = bot.total_txs > 1000;
        let high_success = success_rate > 0.7;
        let high_profit = profit_per_tx > U256::from(100_000_000_000_000_000u128); // > 0.1 ETH/tx

        if high_volume && high_success && high_profit {
            ThreatLevel::Elite
        } else if (high_volume && high_success) || (high_success && high_profit) {
            ThreatLevel::High
        } else if high_success || high_volume {
            ThreatLevel::Medium
        } else {
            ThreatLevel::Low
        }
    }

    /// Record our competition result
    pub async fn record_competition(&self, competitor: Address, we_won: bool) {
        let mut record = self.our_record.write().await;
        let (wins, losses) = record.entry(competitor).or_insert((0, 0));
        if we_won {
            *wins += 1;
        } else {
            *losses += 1;
        }
    }

    /// Get our win rate against a competitor
    pub async fn win_rate_against(&self, competitor: Address) -> f64 {
        let record = self.our_record.read().await;
        if let Some((wins, losses)) = record.get(&competitor) {
            let total = wins + losses;
            if total > 0 {
                return *wins as f64 / total as f64;
            }
        }
        0.5 // Unknown
    }

    /// Learn a pattern from competitor
    pub async fn learn_pattern(&self, bot: Address, pattern_type: &str, conditions: Vec<String>) {
        let mut patterns = self.patterns.write().await;
        let bot_patterns = patterns.entry(bot).or_insert_with(Vec::new);

        // Check if pattern already exists
        if let Some(p) = bot_patterns
            .iter_mut()
            .find(|p| p.pattern_type == pattern_type)
        {
            p.occurrence_count += 1;
        } else {
            bot_patterns.push(CompetitorPattern {
                bot,
                pattern_type: pattern_type.to_string(),
                occurrence_count: 1,
                conditions,
                our_counter_strategy: None,
                effectiveness: 0.0,
            });
        }
    }

    /// Set our counter-strategy for a pattern
    pub async fn set_counter(&self, bot: Address, pattern_type: &str, counter: &str) {
        let mut patterns = self.patterns.write().await;
        if let Some(bot_patterns) = patterns.get_mut(&bot) {
            if let Some(p) = bot_patterns
                .iter_mut()
                .find(|p| p.pattern_type == pattern_type)
            {
                p.our_counter_strategy = Some(counter.to_string());
            }
        }
    }

    /// Get recommended strategy against a competitor
    pub async fn recommend_against(&self, competitor: Address) -> Option<String> {
        let bots = self.bots.read().await;
        let bot = bots.get(&competitor)?;

        // Based on their behavior, recommend counter
        let recommendation = match bot.threat_level {
            ThreatLevel::Elite => {
                // Against elite: avoid direct competition, find niche
                "avoid_direct_use_niche_pools".to_string()
            }
            ThreatLevel::High => {
                // Against high: outbid on gas or be faster
                format!("outbid_gas_{}", bot.avg_gas_price + 5)
            }
            ThreatLevel::Medium => {
                // Against medium: standard competition
                "standard_competition".to_string()
            }
            ThreatLevel::Low => {
                // Against low: easy win
                "aggressive_low_gas".to_string()
            }
        };

        Some(recommendation)
    }

    /// Get most active competitors in a pool
    pub async fn competitors_in_pool(&self, pool: Address) -> Vec<(Address, ThreatLevel)> {
        let bots = self.bots.read().await;
        bots.iter()
            .filter(|(_, bot)| bot.favorite_pools.contains(&pool))
            .map(|(addr, bot)| (*addr, bot.threat_level))
            .collect()
    }

    /// Should we compete in this opportunity?
    pub async fn should_compete(&self, pool: Address, our_expected_profit: U256) -> (bool, String) {
        let competitors = self.competitors_in_pool(pool).await;
        let elite_profit_threshold = Self::elite_min_profit_threshold_wei();
        let high_density_limit = Self::high_density_limit();

        let elite_count = competitors
            .iter()
            .filter(|(_, t)| matches!(t, ThreatLevel::Elite))
            .count();
        let high_count = competitors
            .iter()
            .filter(|(_, t)| matches!(t, ThreatLevel::High))
            .count();

        if elite_count >= 2 {
            return (false, "blocked_by_competitor_gate=true reason=too_many_elite".to_string());
        }

        if elite_count == 1 && our_expected_profit < elite_profit_threshold {
            return (
                false,
                format!(
                    "blocked_by_competitor_gate=true reason=elite_profit_below_threshold threshold_wei={}",
                    elite_profit_threshold
                ),
            );
        }

        if high_count >= high_density_limit {
            return (
                false,
                format!(
                    "blocked_by_competitor_gate=true reason=high_density limit={}",
                    high_density_limit
                ),
            );
        }

        (true, "blocked_by_competitor_gate=false reason=acceptable_competition".to_string())
    }

    /// Get stats

    /// Get threat level for a bot
    pub async fn threat_level_for(&self, addr: Address) -> Option<ThreatLevel> {
        self.bots.read().await.get(&addr).map(|b| b.threat_level)
    }

    pub async fn stats(&self) -> CompetitorStats {
        let bots = self.bots.read().await;
        let record = self.our_record.read().await;

        let total_wins: u64 = record.values().map(|(w, _)| w).sum();
        let total_losses: u64 = record.values().map(|(_, l)| l).sum();

        CompetitorStats {
            bots_tracked: bots.len(),
            elite_bots: bots
                .values()
                .filter(|b| matches!(b.threat_level, ThreatLevel::Elite))
                .count(),
            high_bots: bots
                .values()
                .filter(|b| matches!(b.threat_level, ThreatLevel::High))
                .count(),
            our_total_wins: total_wins,
            our_total_losses: total_losses,
            our_win_rate: if total_wins + total_losses > 0 {
                total_wins as f64 / (total_wins + total_losses) as f64
            } else {
                0.5
            },
        }
    }
}

impl Default for CompetitorTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct CompetitorStats {
    pub bots_tracked: usize,
    pub elite_bots: usize,
    pub high_bots: usize,
    pub our_total_wins: u64,
    pub our_total_losses: u64,
    pub our_win_rate: f64,
}

pub type SharedCompetitorTracker = Arc<CompetitorTracker>;

pub fn create_competitor_tracker() -> SharedCompetitorTracker {
    Arc::new(CompetitorTracker::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_record_action() {
        let tracker = CompetitorTracker::new();
        let bot = Address::repeat_byte(1);

        tracker
            .record_action(CompetitorAction {
                bot,
                tx_hash: B256::ZERO,
                block: 100,
                action_type: ActionType::Arbitrage,
                pool: Some(Address::repeat_byte(2)),
                profit_estimate: U256::from(1_000_000_000_000_000_000u128),
                gas_price: 50,
                timestamp: 1000,
            })
            .await;

        let stats = tracker.stats().await;
        assert_eq!(stats.bots_tracked, 1);
    }

    #[tokio::test]
    async fn test_win_rate() {
        let tracker = CompetitorTracker::new();
        let bot = Address::repeat_byte(1);

        tracker.record_competition(bot, true).await;
        tracker.record_competition(bot, true).await;
        tracker.record_competition(bot, false).await;

        let rate = tracker.win_rate_against(bot).await;
        assert!((rate - 0.666).abs() < 0.01);
    }

    #[tokio::test]
    async fn test_should_compete_threshold_from_env() {
        std::env::set_var("COMPETE_ELITE_MIN_PROFIT_ETH", "0.005");
        let tracker = CompetitorTracker::new();
        let pool = Address::repeat_byte(9);
        let elite_bot = Address::repeat_byte(7);

        tracker
            .record_action(CompetitorAction {
                bot: elite_bot,
                tx_hash: B256::ZERO,
                block: 1,
                action_type: ActionType::Arbitrage,
                pool: Some(pool),
                profit_estimate: U256::from(1_000_000_000_000_000_000u128),
                gas_price: 1,
                timestamp: 1,
            })
            .await;
        {
            let mut bots = tracker.bots.write().await;
            if let Some(bot) = bots.get_mut(&elite_bot) {
                bot.threat_level = ThreatLevel::Elite;
                bot.favorite_pools = vec![pool];
            }
        }

        let (allowed_low, reason_low) = tracker
            .should_compete(pool, U256::from(1_000_000_000_000_000u128))
            .await;
        assert!(!allowed_low);
        assert!(reason_low.contains("blocked_by_competitor_gate=true"));

        let (allowed_high, reason_high) = tracker
            .should_compete(pool, U256::from(10_000_000_000_000_000u128))
            .await;
        assert!(allowed_high);
        assert!(reason_high.contains("blocked_by_competitor_gate=false"));
    }
}
