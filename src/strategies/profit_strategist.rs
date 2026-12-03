//! Profit Strategist - Generates and evolves profit strategies autonomously
//! Works in both LIVE and DRY RUN mode to continuously improve

use alloy::primitives::{Address, U256};
use serde::{Serialize, Deserialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Type of strategy
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StrategyKind {
    SimpleCyclic,     // 2-hop arb
    TriangularArb,    // 3-hop arb
    MultiHopArb,      // 4+ hops
    CrossDexArb,      // Same pair, different DEXs
    FlashLoanArb,     // Flash loan enabled
    SandwichAttack,   // Sandwich victim tx
    JitLiquidity,     // Just-in-time LP
    BackrunWhale,     // Backrun large swaps
    LiquidationSnipe, // Liquidation arbitrage
    TokenSnipe,       // New token launch
    Custom,           // User-defined
}

/// A generated strategy
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratedStrategy {
    pub id: u64,
    pub kind: StrategyKind,
    pub name: String,
    pub description: String,
    pub pools: Vec<Address>,  // Involved pools
    pub tokens: Vec<Address>, // Token path
    pub min_input: U256,
    pub max_input: U256,
    pub expected_profit_bps: u32, // Basis points
    pub gas_estimate: u64,
    pub success_rate: f64,         // Historical success
    pub dry_run_success_rate: f64, // DRY RUN success
    pub total_attempts: u64,
    pub total_successes: u64,
    pub total_profit: i128,
    pub active: bool,
    pub created_at: u64,
    pub last_used: u64,
    pub fitness_score: f64, // Evolution fitness
}

/// Strategy execution result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategyResult {
    pub strategy_id: u64,
    pub success: bool,
    pub profit: i128,
    pub gas_used: u64,
    pub execution_time_ms: u64,
    pub error: Option<String>,
    pub is_dry_run: bool,
    pub timestamp: u64,
}

/// Configuration for strategy generation
#[derive(Debug, Clone)]
pub struct StrategyConfig {
    pub min_profit_bps: u32,
    pub max_gas_price_gwei: u64,
    pub max_hops: usize,
    pub allow_flash_loans: bool,
    pub max_capital: U256,
    pub dry_run_ratio: f64, // How much to test in dry run
}

impl Default for StrategyConfig {
    fn default() -> Self {
        Self {
            min_profit_bps: 2, // 0.02%
            max_gas_price_gwei: 100,
            max_hops: 4,
            allow_flash_loans: true,
            max_capital: U256::from(100_000_000_000_000_000_000u128), // 100 ETH
            dry_run_ratio: 0.3,
        }
    }
}

/// The Profit Strategist
pub struct ProfitStrategist {
    /// All generated strategies
    pub(crate) strategies: RwLock<HashMap<u64, GeneratedStrategy>>,
    /// Execution results for learning
    pub(crate) results: RwLock<Vec<StrategyResult>>,
    /// Configuration
    config: RwLock<StrategyConfig>,
    /// Strategy ID counter
    pub(crate) next_id: RwLock<u64>,
    /// Best strategies by type
    pub(crate) best_by_kind: RwLock<HashMap<StrategyKind, u64>>,
    /// Pool -> Strategies that use it
    pub(crate) pool_strategies: RwLock<HashMap<Address, Vec<u64>>>,
}

impl ProfitStrategist {
    pub fn new(config: StrategyConfig) -> Self {
        Self {
            strategies: RwLock::new(HashMap::new()),
            results: RwLock::new(Vec::new()),
            config: RwLock::new(config),
            next_id: RwLock::new(1),
            best_by_kind: RwLock::new(HashMap::new()),
            pool_strategies: RwLock::new(HashMap::new()),
        }
    }

    /// Generate a new strategy
    pub async fn generate_strategy(
        &self,
        kind: StrategyKind,
        pools: Vec<Address>,
        tokens: Vec<Address>,
        estimated_profit_bps: u32,
    ) -> u64 {
        let id = {
            let mut next_id = self.next_id.write().await;
            let id = *next_id;
            *next_id += 1;
            id
        };

        let strategy = GeneratedStrategy {
            id,
            kind,
            name: format!("{:?}_{}", kind, id),
            description: format!("Auto-generated {:?} strategy", kind),
            pools: pools.clone(),
            tokens,
            min_input: U256::from(100_000_000_000_000_000u128), // 0.1 ETH
            max_input: U256::from(10_000_000_000_000_000_000u128), // 10 ETH
            expected_profit_bps: estimated_profit_bps,
            gas_estimate: 300_000,
            success_rate: 0.0,
            dry_run_success_rate: 0.0,
            total_attempts: 0,
            total_successes: 0,
            total_profit: 0,
            active: true,
            created_at: current_timestamp(),
            last_used: 0,
            fitness_score: 0.5, // Initial
        };

        // Index by pool
        {
            let mut pool_strats = self.pool_strategies.write().await;
            for pool in pools {
                pool_strats.entry(pool).or_default().push(id);
            }
        }

        self.strategies.write().await.insert(id, strategy);

        id
    }

    /// Record strategy execution result
    pub async fn record_result(&self, result: StrategyResult) {
        // Update strategy stats
        {
            let mut strategies = self.strategies.write().await;
            if let Some(strat) = strategies.get_mut(&result.strategy_id) {
                strat.total_attempts += 1;
                strat.last_used = result.timestamp;

                if result.success {
                    strat.total_successes += 1;
                    strat.total_profit += result.profit;
                }

                // Update success rate
                strat.success_rate = strat.total_successes as f64 / strat.total_attempts as f64;

                if result.is_dry_run {
                    // Update dry run success rate (exponential moving average)
                    let alpha = 0.1;
                    let new_rate = if result.success { 1.0 } else { 0.0 };
                    strat.dry_run_success_rate =
                        alpha * new_rate + (1.0 - alpha) * strat.dry_run_success_rate;
                }

                // Calculate fitness score
                strat.fitness_score = self.calculate_fitness(strat);
            }
        }

        // Update best by kind
        self.update_best_strategies().await;

        // Store result
        {
            let mut results = self.results.write().await;
            if results.len() > 100_000 {
                results.remove(0);
            }
            results.push(result);
        }
    }

    /// Calculate fitness score for a strategy
    fn calculate_fitness(&self, strat: &GeneratedStrategy) -> f64 {
        let success_weight = 0.4;
        let profit_weight = 0.3;
        let freshness_weight = 0.15;
        let gas_weight = 0.15;

        // Success component
        let success_score = strat.success_rate * 0.7 + strat.dry_run_success_rate * 0.3;

        // Profit component (normalize, cap at 1.0)
        let profit_per_attempt = if strat.total_attempts > 0 {
            strat.total_profit as f64 / strat.total_attempts as f64
        } else {
            0.0
        };
        let profit_score = (profit_per_attempt / 1e18).min(1.0).max(0.0); // Normalize to ETH

        // Freshness (recently used is better)
        let age = current_timestamp() - strat.last_used;
        let freshness_score = 1.0 / (1.0 + (age as f64 / 3600.0)); // Decay over hours

        // Gas efficiency (lower is better)
        let gas_score = 1.0 / (1.0 + (strat.gas_estimate as f64 / 500_000.0));

        success_weight * success_score
            + profit_weight * profit_score
            + freshness_weight * freshness_score
            + gas_weight * gas_score
    }

    /// Update best strategies by kind
    async fn update_best_strategies(&self) {
        let strategies = self.strategies.read().await;
        let mut best: HashMap<StrategyKind, (u64, f64)> = HashMap::new();

        for strat in strategies.values() {
            if !strat.active {
                continue;
            }

            let entry = best.entry(strat.kind).or_insert((0, -1.0));
            if strat.fitness_score > entry.1 {
                *entry = (strat.id, strat.fitness_score);
            }
        }

        let mut best_by_kind = self.best_by_kind.write().await;
        *best_by_kind = best.into_iter().map(|(k, (id, _))| (k, id)).collect();
    }

    /// Get best strategy for a kind
    pub async fn best_strategy(&self, kind: StrategyKind) -> Option<GeneratedStrategy> {
        let best_id = self.best_by_kind.read().await.get(&kind).copied()?;
        self.strategies.read().await.get(&best_id).cloned()
    }

    /// Get strategies for a pool
    pub async fn strategies_for_pool(&self, pool: Address) -> Vec<GeneratedStrategy> {
        let pool_strats = self.pool_strategies.read().await;
        let strategies = self.strategies.read().await;

        pool_strats
            .get(&pool)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| strategies.get(id).cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Get top N strategies by fitness
    pub async fn top_strategies(&self, n: usize) -> Vec<GeneratedStrategy> {
        let strategies = self.strategies.read().await;
        let mut sorted: Vec<_> = strategies.values().filter(|s| s.active).cloned().collect();
        sorted.sort_by(|a, b| b.fitness_score.partial_cmp(&a.fitness_score).unwrap());
        sorted.into_iter().take(n).collect()
    }

    /// Evolve strategies - create variants of successful ones
    pub async fn evolve_strategies(&self) {
        let top = self.top_strategies(10).await;

        for parent in top {
            if parent.fitness_score > 0.7 && parent.total_attempts >= 5 {
                // Create variant with adjusted parameters
                let variant_id = self
                    .generate_strategy(
                        parent.kind,
                        parent.pools.clone(),
                        parent.tokens.clone(),
                        (parent.expected_profit_bps as f64 * 0.95) as u32, // Slightly lower expectation
                    )
                    .await;

                // Inherit some fitness from parent
                if let Some(variant) = self.strategies.write().await.get_mut(&variant_id) {
                    variant.fitness_score = parent.fitness_score * 0.5;
                    variant.name = format!("{}_evo_{}", parent.name, variant_id);
                }
            }
        }
    }

    /// Prune underperforming strategies
    pub async fn prune_strategies(&self, min_attempts: u64, min_fitness: f64) {
        let mut strategies = self.strategies.write().await;
        let to_deactivate: Vec<_> = strategies
            .values()
            .filter(|s| s.total_attempts >= min_attempts && s.fitness_score < min_fitness)
            .map(|s| s.id)
            .collect();

        for id in to_deactivate {
            if let Some(strat) = strategies.get_mut(&id) {
                strat.active = false;
            }
        }
    }

    /// Should we try this strategy in dry run?
    pub async fn should_dry_run(&self, strategy_id: u64) -> bool {
        let config = self.config.read().await;
        let strategies = self.strategies.read().await;

        if let Some(strat) = strategies.get(&strategy_id) {
            // New strategies always need dry run testing
            if strat.total_attempts < 3 {
                return true;
            }

            // Strategies with poor dry run rate need more testing
            if strat.dry_run_success_rate < 0.5 {
                return true;
            }

            // Random selection based on config
            rand_bool(config.dry_run_ratio)
        } else {
            true
        }
    }

    /// Deactivate a strategy
    pub async fn deactivate(&self, strategy_id: u64) {
        if let Some(strat) = self.strategies.write().await.get_mut(&strategy_id) {
            strat.active = false;
        }
    }

    /// Activate a strategy
    pub async fn activate(&self, strategy_id: u64) {
        if let Some(strat) = self.strategies.write().await.get_mut(&strategy_id) {
            strat.active = true;
        }
    }

    /// Stats
    pub async fn stats(&self) -> StrategistStats {
        let strategies = self.strategies.read().await;
        let results = self.results.read().await;

        let active = strategies.values().filter(|s| s.active).count();
        let total_profit: i128 = strategies.values().map(|s| s.total_profit).sum();
        let total_attempts: u64 = strategies.values().map(|s| s.total_attempts).sum();
        let total_successes: u64 = strategies.values().map(|s| s.total_successes).sum();

        StrategistStats {
            total_strategies: strategies.len(),
            active_strategies: active,
            total_attempts,
            total_successes,
            overall_success_rate: if total_attempts > 0 {
                total_successes as f64 / total_attempts as f64
            } else {
                0.0
            },
            total_profit,
            results_recorded: results.len(),
        }
    }
}

impl Default for ProfitStrategist {
    fn default() -> Self {
        Self::new(StrategyConfig::default())
    }
}

#[derive(Debug, Clone)]
pub struct StrategistStats {
    pub total_strategies: usize,
    pub active_strategies: usize,
    pub total_attempts: u64,
    pub total_successes: u64,
    pub overall_success_rate: f64,
    pub total_profit: i128,
    pub results_recorded: usize,
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn rand_bool(probability: f64) -> bool {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    current_timestamp().hash(&mut hasher);
    let hash = hasher.finish();
    (hash as f64 / u64::MAX as f64) < probability
}

pub type SharedProfitStrategist = Arc<ProfitStrategist>;

pub fn create_profit_strategist() -> SharedProfitStrategist {
    Arc::new(ProfitStrategist::new(StrategyConfig::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_generate_strategy() {
        let strategist = ProfitStrategist::default();

        let id = strategist
            .generate_strategy(
                StrategyKind::TriangularArb,
                vec![Address::repeat_byte(1), Address::repeat_byte(2)],
                vec![
                    Address::repeat_byte(10),
                    Address::repeat_byte(11),
                    Address::repeat_byte(12),
                ],
                50, // 0.5% expected
            )
            .await;

        assert!(id > 0);

        let stats = strategist.stats().await;
        assert_eq!(stats.total_strategies, 1);
        assert_eq!(stats.active_strategies, 1);
    }

    #[tokio::test]
    async fn test_record_results() {
        let strategist = ProfitStrategist::default();

        let id = strategist
            .generate_strategy(
                StrategyKind::CrossDexArb,
                vec![Address::repeat_byte(1)],
                vec![Address::repeat_byte(10), Address::repeat_byte(11)],
                30,
            )
            .await;

        // Record some results
        for i in 0..5 {
            strategist
                .record_result(StrategyResult {
                    strategy_id: id,
                    success: i % 2 == 0, // 60% success
                    profit: if i % 2 == 0 { 1000 } else { -100 },
                    gas_used: 200_000,
                    execution_time_ms: 50,
                    error: None,
                    is_dry_run: false,
                    timestamp: current_timestamp(),
                })
                .await;
        }

        let stats = strategist.stats().await;
        assert_eq!(stats.total_attempts, 5);
        assert_eq!(stats.total_successes, 3);
    }

    #[tokio::test]
    async fn test_top_strategies() {
        let strategist = ProfitStrategist::default();

        // Create several strategies with different fitness
        for i in 0..5 {
            let id = strategist
                .generate_strategy(
                    StrategyKind::SimpleCyclic,
                    vec![Address::repeat_byte(i)],
                    vec![Address::repeat_byte(i), Address::repeat_byte(i + 1)],
                    20 + i as u32 * 10,
                )
                .await;

            // Give them different success rates
            for j in 0..10 {
                strategist
                    .record_result(StrategyResult {
                        strategy_id: id,
                        success: j < (i + 3) as u64,
                        profit: 100 * (i as i128 + 1),
                        gas_used: 200_000,
                        execution_time_ms: 50,
                        error: None,
                        is_dry_run: false,
                        timestamp: current_timestamp(),
                    })
                    .await;
            }
        }

        let top = strategist.top_strategies(3).await;
        assert_eq!(top.len(), 3);
        // Top should have highest fitness
        assert!(top[0].fitness_score >= top[1].fitness_score);
    }
}
