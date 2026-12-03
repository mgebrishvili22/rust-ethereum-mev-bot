//! Super Brain - The Ultimate AI Coordinator
//! Integrates all AI components into a single intelligent system
//! 2026-level MEV intelligence

use alloy::primitives::{Address, U256};
use serde::{Serialize, Deserialize};
use std::sync::Arc;
use tokio::sync::RwLock;

use super::behavior_learner::SharedBehaviorLearner;
use super::competitor_tracker::{SharedCompetitorTracker, ThreatLevel};
use super::dry_run_learner::SharedDryRunLearner;
use super::memory_bank::{PoolQuality, SharedMemoryBank};
use super::mental_map::SharedMentalMap;
use super::profit_strategist::{SharedProfitStrategist, StrategyKind};

/// Intelligence level of the brain
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntelligenceLevel {
    Basic,    // Simple rules
    Learning, // Active learning
    Advanced, // Full AI
    Expert,   // 2026 level
    Genius,   // Beyond competition
}

/// Brain decision
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrainDecision {
    pub action: ActionType,
    pub confidence: f64,
    pub reasoning: Vec<String>,
    pub risk_level: f64,
    pub expected_profit: i128,
    pub priority: u8,
    pub should_dry_run: bool,
}

/// Action types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionType {
    Execute,  // Execute the trade
    Skip,     // Skip this opportunity
    Monitor,  // Watch but don't act
    DryRun,   // Test in simulation
    Frontrun, // Frontrun a transaction
    Backrun,  // Backrun a transaction
    Sandwich, // Sandwich attack
    Compete,  // Compete with other bot
    Retreat,  // Avoid - too risky
}

/// Market conditions
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MarketConditions {
    pub gas_price_gwei: u64,
    pub block_number: u64,
    pub congestion_level: f64,      // 0-1
    pub volatility: f64,            // 0-1
    pub competition_intensity: f64, // 0-1
    pub profitable_opportunities: u64,
    pub timestamp: u64,
}

/// Brain configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrainConfig {
    pub min_confidence: f64,
    pub max_risk: f64,
    pub dry_run_ratio: f64,
    pub learning_rate: f64,
    pub aggression_level: f64, // How aggressive in competition
    pub memory_weight: f64,    // How much to trust memory
    pub competitor_fear: f64,  // How much to fear competitors
}

impl Default for BrainConfig {
    fn default() -> Self {
        Self {
            min_confidence: 0.6,
            max_risk: 0.7,
            dry_run_ratio: 0.2,
            learning_rate: 0.1,
            aggression_level: 0.5,
            memory_weight: 0.7,
            competitor_fear: 0.3,
        }
    }
}

/// The Super Brain
pub struct SuperBrain {
    /// Memory bank for long-term memory
    memory: SharedMemoryBank,
    /// Competitor tracker
    competitors: SharedCompetitorTracker,
    /// Mental map of relationships
    mental_map: SharedMentalMap,
    /// Behavior learner
    behavior: SharedBehaviorLearner,
    /// Profit strategist
    strategist: SharedProfitStrategist,
    /// Dry run learner
    dry_runner: SharedDryRunLearner,
    /// Configuration
    config: RwLock<BrainConfig>,
    /// Current market conditions
    pub(crate) market: RwLock<MarketConditions>,
    /// Intelligence level
    level: RwLock<IntelligenceLevel>,
    /// Decision history
    pub(crate) decisions: RwLock<Vec<(BrainDecision, bool)>>, // (decision, was_correct)
    /// Learning cycles completed
    pub(crate) learning_cycles: RwLock<u64>,
    /// Total profit attributed to brain decisions
    pub(crate) total_profit: RwLock<i128>,
}

impl SuperBrain {
    pub fn new(
        memory: SharedMemoryBank,
        competitors: SharedCompetitorTracker,
        mental_map: SharedMentalMap,
        behavior: SharedBehaviorLearner,
        strategist: SharedProfitStrategist,
        dry_runner: SharedDryRunLearner,
    ) -> Self {
        Self {
            memory,
            competitors,
            mental_map,
            behavior,
            strategist,
            dry_runner,
            config: RwLock::new(BrainConfig::default()),
            market: RwLock::new(MarketConditions::default()),
            level: RwLock::new(IntelligenceLevel::Learning),
            decisions: RwLock::new(Vec::new()),
            learning_cycles: RwLock::new(0),
            total_profit: RwLock::new(0),
        }
    }

    /// Make a decision about an opportunity
    pub async fn decide(
        &self,
        pool: Address,
        token_in: Address,
        token_out: Address,
        _amount: U256,
        estimated_profit: i128,
        pending_tx_from: Option<Address>,
    ) -> BrainDecision {
        let mut reasoning = Vec::new();
        let mut confidence = 0.5;
        let mut risk_level = 0.5;
        let config = self.config.read().await.clone();
        let market = self.market.read().await.clone();

        // 1. Check memory about pool
        let pool_memory = self.memory.get_pool_memory(pool).await;
        if let Some(mem) = &pool_memory {
            match mem.quality {
                PoolQuality::Excellent => {
                    confidence += 0.2;
                    reasoning.push("Pool has excellent history".to_string());
                }
                PoolQuality::Good => {
                    confidence += 0.1;
                    reasoning.push("Pool has good history".to_string());
                }
                PoolQuality::Poor => {
                    confidence -= 0.2;
                    reasoning.push("Pool has poor history".to_string());
                }
                PoolQuality::Toxic => {
                    return BrainDecision {
                        action: ActionType::Retreat,
                        confidence: 0.9,
                        reasoning: vec!["Pool is toxic - avoiding".to_string()],
                        risk_level: 1.0,
                        expected_profit: 0,
                        priority: 0,
                        should_dry_run: false,
                    };
                }
                _ => {}
            }
        }

        // 2. Check tokens
        if self.memory.is_blacklisted(token_in).await || self.memory.is_blacklisted(token_out).await
        {
            return BrainDecision {
                action: ActionType::Skip,
                confidence: 0.95,
                reasoning: vec!["Token is blacklisted".to_string()],
                risk_level: 0.9,
                expected_profit: 0,
                priority: 0,
                should_dry_run: false,
            };
        }

        // 3. Check competitors in pool
        let mut action = ActionType::Execute;
        let competitor_count = self.competitors.competitors_in_pool(pool).await.len();
        if competitor_count > 3 {
            confidence -= 0.15;
            risk_level += 0.2;
            reasoning.push(format!("{} competitors active in pool", competitor_count));
        }
        if estimated_profit > 0 {
            let profit_wei = U256::from(estimated_profit as u128);
            let (can_compete, compete_reason) = self
                .competitors
                .should_compete(pool, profit_wei)
                .await;
            reasoning.push(compete_reason);
            if !can_compete {
                action = ActionType::Retreat;
                confidence -= config.competitor_fear * 0.5;
                risk_level += config.competitor_fear * 0.6;
            }
        }

        // 4. Check if pending tx is from competitor
        if let Some(sender) = pending_tx_from {
            let threat = self.competitors.threat_level_for(sender).await;
            match threat {
                Some(ThreatLevel::Elite) => {
                    confidence -= 0.3;
                    risk_level += 0.3;
                    reasoning.push("Elite competitor involved - high risk".to_string());

                    // Check win rate
                    let win_rate = self.competitors.win_rate_against(sender).await;
                    if win_rate < 0.3 {
                        action = ActionType::Retreat;
                        reasoning.push(format!(
                            "Low win rate ({:.0}%) against this competitor",
                            win_rate * 100.0
                        ));
                    }
                }
                Some(ThreatLevel::High) => {
                    confidence -= 0.15;
                    risk_level += 0.15;
                    reasoning.push("High-threat competitor involved".to_string());
                }
                _ => {}
            }

            // Get recommended reaction
            if let Some(rec) = self.competitors.recommend_against(sender).await {
                match rec.as_str() {
                    "frontrun" => action = ActionType::Frontrun,
                    "backrun" => action = ActionType::Backrun,
                    "avoid" => action = ActionType::Retreat,
                    _ => {}
                }
                reasoning.push(format!("Competitor counter: {}", rec));
            }
        }

        // 5. Check behavior learner
        if let Some(sender) = pending_tx_from {
            if self.behavior.is_known_bot(sender).await {
                confidence -= 0.1;
                reasoning.push("Sender is a known bot".to_string());
            }
            if self.behavior.is_whale(sender).await {
                confidence += 0.05;
                reasoning.push("Sender is a whale - good backrun opportunity".to_string());
                if action == ActionType::Execute {
                    action = ActionType::Backrun;
                }
            }
        }

        // 6. Check dry run learner
        if let Some(_learning) = self.dry_runner.get_pool_learning(pool).await {
            if !self.dry_runner.is_good_time(pool).await {
                confidence -= 0.15;
                reasoning.push("Historical data suggests bad timing".to_string());
            }
        }

        // 7. Adjust for market conditions
        if market.congestion_level > 0.8 {
            confidence -= 0.1;
            risk_level += 0.1;
            reasoning.push("High network congestion".to_string());
        }

        if market.competition_intensity > 0.7 {
            confidence -= 0.1;
            reasoning.push("High market competition".to_string());
        }

        // 8. Calculate expected profit after adjustments
        let adjusted_profit = (estimated_profit as f64 * confidence) as i128;

        // 9. Decide if should dry run first
        let should_dry_run = pool_memory.is_none() // Unknown pool
            || confidence < 0.7  // Low confidence
            || rand_bool(config.dry_run_ratio);

        // 10. Final decision
        if confidence < config.min_confidence || risk_level > config.max_risk {
            if should_dry_run && action != ActionType::Retreat {
                action = ActionType::DryRun;
                reasoning.push("Low confidence - testing in dry run".to_string());
            } else if action != ActionType::Retreat {
                action = ActionType::Skip;
                reasoning.push("Below confidence threshold".to_string());
            }
        }

        // Priority based on profit and confidence
        let priority =
            ((adjusted_profit.max(0) as f64 / 1e18 * confidence) * 100.0).min(255.0) as u8;

        BrainDecision {
            action,
            confidence,
            reasoning,
            risk_level,
            expected_profit: adjusted_profit,
            priority,
            should_dry_run,
        }
    }

    /// Record decision outcome for learning
    pub async fn record_outcome(
        &self,
        decision: BrainDecision,
        actual_profit: i128,
        success: bool,
    ) {
        // Store decision
        {
            let mut decisions = self.decisions.write().await;
            if decisions.len() > 10_000 {
                decisions.remove(0);
            }
            decisions.push((decision.clone(), success));
        }

        // Update total profit
        {
            let mut total = self.total_profit.write().await;
            *total += actual_profit;
        }

        // Adjust config based on outcome
        self.learn_from_outcome(&decision, actual_profit, success)
            .await;
    }

    /// Learn from decision outcome
    async fn learn_from_outcome(&self, decision: &BrainDecision, profit: i128, success: bool) {
        let mut config = self.config.write().await;
        let alpha = config.learning_rate;

        // If decision was wrong, adjust
        if !success && decision.action == ActionType::Execute {
            // We executed but failed - be more conservative
            config.min_confidence = (config.min_confidence + alpha * 0.1).min(0.9);
            config.max_risk = (config.max_risk - alpha * 0.1).max(0.3);
        }

        if success && decision.action == ActionType::Skip && profit > 0 {
            // We skipped but would have profited - be more aggressive
            config.min_confidence = (config.min_confidence - alpha * 0.05).max(0.3);
        }

        // Increment learning cycles
        *self.learning_cycles.write().await += 1;

        // Upgrade intelligence level based on cycles
        let cycles = *self.learning_cycles.read().await;
        let mut level = self.level.write().await;
        *level = match cycles {
            0..=100 => IntelligenceLevel::Basic,
            101..=1000 => IntelligenceLevel::Learning,
            1001..=10000 => IntelligenceLevel::Advanced,
            10001..=100000 => IntelligenceLevel::Expert,
            _ => IntelligenceLevel::Genius,
        };
    }

    /// Update market conditions
    pub async fn update_market(&self, conditions: MarketConditions) {
        *self.market.write().await = conditions;
    }

    /// Get current intelligence level
    pub async fn intelligence_level(&self) -> IntelligenceLevel {
        *self.level.read().await
    }

    /// Get decision accuracy
    pub async fn decision_accuracy(&self) -> f64 {
        let decisions = self.decisions.read().await;
        if decisions.is_empty() {
            return 0.0;
        }
        let correct = decisions.iter().filter(|(_, correct)| *correct).count();
        correct as f64 / decisions.len() as f64
    }

    /// Generate optimal strategy for current market
    pub async fn optimal_strategy(&self) -> Option<StrategyKind> {
        let market = self.market.read().await;
        let level = self.intelligence_level().await;

        // Based on market conditions, choose strategy
        if market.volatility > 0.8 {
            Some(StrategyKind::FlashLoanArb) // High volatility = flash loan
        } else if market.competition_intensity < 0.3 {
            Some(StrategyKind::TriangularArb) // Low competition = classic arb
        } else if market.congestion_level < 0.5 {
            Some(StrategyKind::CrossDexArb) // Normal conditions = cross-dex
        } else {
            match level {
                IntelligenceLevel::Expert | IntelligenceLevel::Genius => {
                    Some(StrategyKind::JitLiquidity) // Advanced: JIT
                }
                _ => Some(StrategyKind::BackrunWhale), // Default: backrun
            }
        }
    }

    /// Get brain stats
    pub async fn stats(&self) -> SuperBrainStats {
        let decisions = self.decisions.read().await;
        let memory_stats = self.memory.stats().await;
        let behavior_stats = self.behavior.stats().await;
        let dry_run_stats = self.dry_runner.stats().await;

        SuperBrainStats {
            intelligence_level: self.intelligence_level().await,
            learning_cycles: *self.learning_cycles.read().await,
            total_decisions: decisions.len(),
            decision_accuracy: self.decision_accuracy().await,
            total_profit: *self.total_profit.read().await,
            tokens_known: memory_stats.tokens_known,
            pools_known: memory_stats.pools_known,
            patterns_learned: memory_stats.patterns_learned,
            competitors_tracked: 0, // Would come from competitor tracker
            behaviors_observed: behavior_stats.total_observations,
            dry_run_trials: dry_run_stats.total_trials,
            dry_run_accuracy: dry_run_stats.average_accuracy,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SuperBrainStats {
    pub intelligence_level: IntelligenceLevel,
    pub learning_cycles: u64,
    pub(crate) total_decisions: usize,
    pub decision_accuracy: f64,
    pub total_profit: i128,
    pub tokens_known: usize,
    pub pools_known: usize,
    pub patterns_learned: usize,
    pub competitors_tracked: usize,
    pub behaviors_observed: usize,
    pub dry_run_trials: usize,
    pub dry_run_accuracy: f64,
}

fn rand_bool(probability: f64) -> bool {
    use std::hash::{Hash, Hasher};
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    ts.hash(&mut hasher);
    let hash = hasher.finish();
    (hash as f64 / u64::MAX as f64) < probability
}

pub type SharedSuperBrain = Arc<SuperBrain>;

pub fn create_super_brain(
    memory: SharedMemoryBank,
    competitors: SharedCompetitorTracker,
    mental_map: SharedMentalMap,
    behavior: SharedBehaviorLearner,
    strategist: SharedProfitStrategist,
    dry_runner: SharedDryRunLearner,
) -> SharedSuperBrain {
    Arc::new(SuperBrain::new(
        memory,
        competitors,
        mental_map,
        behavior,
        strategist,
        dry_runner,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategies::behavior_learner::create_behavior_learner;
    use crate::strategies::competitor_tracker::create_competitor_tracker;
    use crate::strategies::dry_run_learner::create_dry_run_learner;
    use crate::strategies::memory_bank::create_memory_bank;
    use crate::strategies::mental_map::create_mental_map;
    use crate::strategies::profit_strategist::create_profit_strategist;

    async fn create_test_brain() -> SharedSuperBrain {
        create_super_brain(
            create_memory_bank(),
            create_competitor_tracker(),
            create_mental_map(),
            create_behavior_learner(),
            create_profit_strategist(),
            create_dry_run_learner(),
        )
    }

    #[tokio::test]
    async fn test_basic_decision() {
        let brain = create_test_brain().await;

        let decision = brain
            .decide(
                Address::repeat_byte(1),                   // pool
                Address::repeat_byte(2),                   // token_in
                Address::repeat_byte(3),                   // token_out
                U256::from(1_000_000_000_000_000_000u128), // 1 ETH
                100_000_000_000_000_000i128,               // 0.1 ETH profit
                None,
            )
            .await;

        assert!(decision.confidence >= 0.0 && decision.confidence <= 1.0);
        assert!(!decision.reasoning.is_empty());
    }

    #[tokio::test]
    async fn test_learning() {
        let brain = create_test_brain().await;

        // Make several decisions and record outcomes
        for i in 0..10 {
            let decision = brain
                .decide(
                    Address::repeat_byte(i),
                    Address::repeat_byte(10),
                    Address::repeat_byte(11),
                    U256::from(1e18 as u128),
                    1e17 as i128,
                    None,
                )
                .await;

            brain
                .record_outcome(decision, 1e16 as i128, i % 2 == 0)
                .await;
        }

        let stats = brain.stats().await;
        assert_eq!(stats.total_decisions, 10);
        assert!(stats.learning_cycles > 0);
    }

    #[tokio::test]
    async fn test_blacklist_respect() {
        let brain = create_test_brain().await;

        // Blacklist a token
        let bad_token = Address::repeat_byte(99);
        brain
            .memory
            .blacklist_token(bad_token, "Scam token".to_string())
            .await;

        let decision = brain
            .decide(
                Address::repeat_byte(1),
                bad_token,
                Address::repeat_byte(3),
                U256::from(1e18 as u128),
                1e18 as i128, // Huge profit
                None,
            )
            .await;

        assert_eq!(decision.action, ActionType::Skip);
        assert!(decision.reasoning.iter().any(|r| r.contains("blacklist")));
    }
}
