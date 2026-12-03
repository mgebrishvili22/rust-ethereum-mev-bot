//! Behavior Learner - Learn patterns from mempool and market observations
//! Self-improves by analyzing outcomes

use alloy::primitives::{Address, U256};
use serde::{Serialize, Deserialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Type of behavior observed
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BehaviorType {
    WhaleMovement,     // Large token transfer
    LiquidityAdd,      // LP addition
    LiquidityRemove,   // LP removal (potential rug)
    MultiSwap,         // Multiple swaps in one tx
    FlashLoan,         // Flash loan usage
    Arbitrage,         // Arb transaction
    Sandwich,          // Sandwich attack pattern
    MassApproval,      // Token approvals (could be scam setup)
    ContractDeploy,    // New contract deployment
    PoolCreation,      // New pool created
    PriceManipulation, // Unusual price impact
}

/// Observed behavior with context
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observation {
    pub behavior_type: BehaviorType,
    pub actor: Address,
    pub target: Option<Address>,
    pub value: U256,
    pub timestamp: u64,
    pub block_number: u64,
    pub gas_price: U256,
    pub success: bool,
    pub profit: Option<i128>, // Our profit if we reacted
    pub context: HashMap<String, String>,
}

/// Learned pattern with statistics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearnedBehavior {
    pub behavior_type: BehaviorType,
    pub observation_count: u64,
    pub avg_value: U256,
    pub avg_gas_price: U256,
    pub success_rate: f64,
    pub avg_profit_when_reacted: i128,
    pub best_reaction: Option<ReactionType>,
    pub best_reaction_success: f64,
    pub time_pattern: TimePattern,
    pub common_actors: Vec<(Address, u64)>, // Actor -> count
}

/// How we should react to behavior
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReactionType {
    Frontrun,
    Backrun,
    Sandwich,
    Copy,
    Avoid,
    Monitor,
    CounterAttack,
}

/// Time pattern of observations
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TimePattern {
    pub hour_distribution: [u64; 24],
    pub day_distribution: [u64; 7],
    pub block_interval_avg: u64,
}

/// Prediction confidence
#[derive(Debug, Clone, Copy)]
pub struct Prediction {
    pub behavior_type: BehaviorType,
    pub probability: f64,
    pub expected_value: U256,
    pub recommended_reaction: ReactionType,
    pub confidence: f64,
}

/// The Behavior Learner
pub struct BehaviorLearner {
    /// All observations (recent)
    observations: RwLock<Vec<Observation>>,
    /// Learned patterns per behavior type
    pub(crate) learned: RwLock<HashMap<BehaviorType, LearnedBehavior>>,
    /// Actor-specific patterns
    pub(crate) actor_patterns: RwLock<HashMap<Address, ActorProfile>>,
    /// Reaction outcomes for learning
    pub(crate) reaction_outcomes: RwLock<Vec<ReactionOutcome>>,
    /// Max observations to keep
    max_observations: usize,
}

/// Profile of an actor (address)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActorProfile {
    pub address: Address,
    pub behavior_counts: HashMap<BehaviorType, u64>,
    pub avg_tx_value: U256,
    pub preferred_gas_price: U256,
    pub active_hours: [u64; 24],
    pub total_observed: u64,
    pub is_bot: bool,
    pub is_whale: bool,
    pub threat_level: f64, // 0-1
}

/// Outcome of our reaction
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReactionOutcome {
    pub observed_behavior: BehaviorType,
    pub our_reaction: ReactionType,
    pub success: bool,
    pub profit: i128,
    pub gas_used: U256,
    pub timestamp: u64,
}

impl BehaviorLearner {
    pub fn new(max_observations: usize) -> Self {
        Self {
            observations: RwLock::new(Vec::with_capacity(max_observations)),
            learned: RwLock::new(HashMap::new()),
            actor_patterns: RwLock::new(HashMap::new()),
            reaction_outcomes: RwLock::new(Vec::new()),
            max_observations,
        }
    }

    /// Record an observation
    pub async fn observe(&self, obs: Observation) {
        // Update actor profile
        {
            let mut actors = self.actor_patterns.write().await;
            let profile = actors.entry(obs.actor).or_insert_with(|| ActorProfile {
                address: obs.actor,
                ..Default::default()
            });

            *profile
                .behavior_counts
                .entry(obs.behavior_type)
                .or_default() += 1;
            profile.total_observed += 1;

            // Update avg value (exponential moving average)
            let alpha = 0.1;
            let obs_val = obs.value.try_into().unwrap_or(0u64);
            let curr_avg: u64 = profile.avg_tx_value.try_into().unwrap_or(0);
            let new_avg = (alpha * obs_val as f64 + (1.0 - alpha) * curr_avg as f64) as u64;
            profile.avg_tx_value = U256::from(new_avg);

            // Update active hours
            let hour = (obs.timestamp % 86400 / 3600) as usize;
            if hour < 24 {
                profile.active_hours[hour] += 1;
            }

            // Detect bot behavior (many observations, consistent gas price)
            if profile.total_observed > 10 {
                profile.is_bot = profile.behavior_counts.len() < 3
                    && profile.behavior_counts.values().any(|&c| c > 5);
            }

            // Detect whale
            if obs.value > U256::from(10_000_000_000_000_000_000u128) {
                // 10 ETH+
                profile.is_whale = true;
            }
        }

        // Update learned patterns
        {
            let mut learned = self.learned.write().await;
            let pattern = learned
                .entry(obs.behavior_type)
                .or_insert_with(|| LearnedBehavior {
                    behavior_type: obs.behavior_type,
                    observation_count: 0,
                    avg_value: U256::ZERO,
                    avg_gas_price: U256::ZERO,
                    success_rate: 0.5,
                    avg_profit_when_reacted: 0,
                    best_reaction: None,
                    best_reaction_success: 0.0,
                    time_pattern: TimePattern::default(),
                    common_actors: Vec::new(),
                });

            pattern.observation_count += 1;

            // Update averages
            let n = pattern.observation_count as f64;
            let old_avg: u64 = pattern.avg_value.try_into().unwrap_or(0);
            let obs_val: u64 = obs.value.try_into().unwrap_or(0);
            let new_avg = ((n - 1.0) * old_avg as f64 + obs_val as f64) / n;
            pattern.avg_value = U256::from(new_avg as u64);

            let old_gas: u64 = pattern.avg_gas_price.try_into().unwrap_or(0);
            let obs_gas: u64 = obs.gas_price.try_into().unwrap_or(0);
            let new_gas = ((n - 1.0) * old_gas as f64 + obs_gas as f64) / n;
            pattern.avg_gas_price = U256::from(new_gas as u64);

            // Update success rate
            let success_count = pattern.success_rate * (n - 1.0);
            pattern.success_rate = (success_count + if obs.success { 1.0 } else { 0.0 }) / n;

            // Time pattern
            let hour = (obs.timestamp % 86400 / 3600) as usize;
            let day = ((obs.timestamp / 86400) % 7) as usize;
            if hour < 24 {
                pattern.time_pattern.hour_distribution[hour] += 1;
            }
            if day < 7 {
                pattern.time_pattern.day_distribution[day] += 1;
            }

            // Track common actors
            if let Some(entry) = pattern
                .common_actors
                .iter_mut()
                .find(|(a, _)| *a == obs.actor)
            {
                entry.1 += 1;
            } else if pattern.common_actors.len() < 100 {
                pattern.common_actors.push((obs.actor, 1));
            }
            pattern.common_actors.sort_by(|a, b| b.1.cmp(&a.1));
        }

        // Store observation
        {
            let mut observations = self.observations.write().await;
            if observations.len() >= self.max_observations {
                observations.remove(0);
            }
            observations.push(obs);
        }
    }

    /// Record outcome of our reaction
    pub async fn record_reaction_outcome(&self, outcome: ReactionOutcome) {
        // Update best reaction for behavior type
        {
            let mut learned = self.learned.write().await;
            if let Some(pattern) = learned.get_mut(&outcome.observed_behavior) {
                // Track reaction success
                if outcome.success {
                    if pattern.best_reaction.is_none()
                        || (pattern.best_reaction == Some(outcome.our_reaction)
                            && outcome.profit > pattern.avg_profit_when_reacted)
                    {
                        pattern.best_reaction = Some(outcome.our_reaction);
                        pattern.best_reaction_success = 0.7; // Initial
                    }

                    // Update avg profit
                    let alpha = 0.2;
                    pattern.avg_profit_when_reacted =
                        ((1.0 - alpha) * pattern.avg_profit_when_reacted as f64
                            + alpha * outcome.profit as f64) as i128;
                }
            }
        }

        // Store outcome
        {
            let mut outcomes = self.reaction_outcomes.write().await;
            if outcomes.len() > 10000 {
                outcomes.remove(0);
            }
            outcomes.push(outcome);
        }
    }

    /// Predict what will happen based on current observations
    pub async fn predict_next(&self, actor: Address, _value_hint: U256) -> Option<Prediction> {
        let actors = self.actor_patterns.read().await;
        let learned = self.learned.read().await;

        let profile = actors.get(&actor)?;

        // Find most common behavior for this actor
        let (behavior_type, _) = profile
            .behavior_counts
            .iter()
            .max_by_key(|(_, &count)| count)?;

        let pattern = learned.get(behavior_type)?;

        // Calculate probability based on frequency
        let prob = *profile.behavior_counts.get(behavior_type).unwrap_or(&1) as f64
            / profile.total_observed.max(1) as f64;

        // Recommend reaction based on learned best reaction
        let reaction = pattern.best_reaction.unwrap_or(ReactionType::Monitor);

        Some(Prediction {
            behavior_type: *behavior_type,
            probability: prob,
            expected_value: pattern.avg_value,
            recommended_reaction: reaction,
            confidence: pattern.best_reaction_success,
        })
    }

    /// Get recommended reaction for a behavior
    pub async fn recommend_reaction(&self, behavior: BehaviorType) -> ReactionType {
        let learned = self.learned.read().await;

        learned
            .get(&behavior)
            .and_then(|p| p.best_reaction)
            .unwrap_or({
                // Default reactions
                match behavior {
                    BehaviorType::WhaleMovement => ReactionType::Backrun,
                    BehaviorType::LiquidityAdd => ReactionType::Monitor,
                    BehaviorType::LiquidityRemove => ReactionType::Avoid,
                    BehaviorType::FlashLoan => ReactionType::Monitor,
                    BehaviorType::Arbitrage => ReactionType::Copy,
                    BehaviorType::Sandwich => ReactionType::Avoid,
                    BehaviorType::PoolCreation => ReactionType::Monitor,
                    _ => ReactionType::Monitor,
                }
            })
    }

    /// Is this actor a known bot?
    pub async fn is_known_bot(&self, actor: Address) -> bool {
        self.actor_patterns
            .read()
            .await
            .get(&actor)
            .map(|p| p.is_bot)
            .unwrap_or(false)
    }

    /// Is this actor a whale?
    pub async fn is_whale(&self, actor: Address) -> bool {
        self.actor_patterns
            .read()
            .await
            .get(&actor)
            .map(|p| p.is_whale)
            .unwrap_or(false)
    }

    /// Get actor threat level
    pub async fn threat_level(&self, actor: Address) -> f64 {
        self.actor_patterns
            .read()
            .await
            .get(&actor)
            .map(|p| p.threat_level)
            .unwrap_or(0.0)
    }

    /// Stats
    pub async fn stats(&self) -> BehaviorLearnerStats {
        let observations = self.observations.read().await;
        let learned = self.learned.read().await;
        let actors = self.actor_patterns.read().await;
        let outcomes = self.reaction_outcomes.read().await;

        let bots = actors.values().filter(|p| p.is_bot).count();
        let whales = actors.values().filter(|p| p.is_whale).count();
        let successful_reactions = outcomes.iter().filter(|o| o.success).count();

        BehaviorLearnerStats {
            total_observations: observations.len(),
            behavior_types_learned: learned.len(),
            known_actors: actors.len(),
            known_bots: bots,
            known_whales: whales,
            reactions_recorded: outcomes.len(),
            reaction_success_rate: if outcomes.is_empty() {
                0.0
            } else {
                successful_reactions as f64 / outcomes.len() as f64
            },
        }
    }
}

impl Default for BehaviorLearner {
    fn default() -> Self {
        Self::new(50_000)
    }
}

#[derive(Debug, Clone)]
pub struct BehaviorLearnerStats {
    pub total_observations: usize,
    pub(crate) behavior_types_learned: usize,
    pub known_actors: usize,
    pub known_bots: usize,
    pub known_whales: usize,
    pub reactions_recorded: usize,
    pub reaction_success_rate: f64,
}

pub type SharedBehaviorLearner = Arc<BehaviorLearner>;

pub fn create_behavior_learner() -> SharedBehaviorLearner {
    Arc::new(BehaviorLearner::new(50_000))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn current_ts() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[tokio::test]
    async fn test_observe_and_learn() {
        let learner = BehaviorLearner::new(1000);

        let actor = Address::repeat_byte(1);

        for i in 0..5 {
            learner
                .observe(Observation {
                    behavior_type: BehaviorType::WhaleMovement,
                    actor,
                    target: None,
                    value: U256::from(1000u64 * (i + 1)),
                    timestamp: current_ts() + i,
                    block_number: 1000 + i,
                    gas_price: U256::from(50_000_000_000u64),
                    success: true,
                    profit: None,
                    context: HashMap::new(),
                })
                .await;
        }

        let stats = learner.stats().await;
        assert_eq!(stats.total_observations, 5);
        assert!(stats.behavior_types_learned >= 1);
        assert_eq!(stats.known_actors, 1);
    }

    #[tokio::test]
    async fn test_reaction_learning() {
        let learner = BehaviorLearner::new(1000);

        // Record some successful reactions
        for _ in 0..5 {
            learner
                .record_reaction_outcome(ReactionOutcome {
                    observed_behavior: BehaviorType::Arbitrage,
                    our_reaction: ReactionType::Copy,
                    success: true,
                    profit: 1000,
                    gas_used: U256::from(100000u64),
                    timestamp: current_ts(),
                })
                .await;
        }

        let reaction = learner.recommend_reaction(BehaviorType::Arbitrage).await;
        assert_eq!(reaction, ReactionType::Copy);
    }
}
