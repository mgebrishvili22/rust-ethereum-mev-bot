use async_trait::async_trait;
use anyhow::Result;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{debug, warn};

use crate::types::{Opportunity, PendingTransaction, PoolState};
use crate::collector::CollectorEvent;
use crate::opportunity_engine::SignalCategory;

/// Core trait for all MEV strategies
/// 
/// Each strategy implements this trait to provide a uniform interface
/// for the bot to evaluate opportunities across different strategies
#[async_trait]
#[allow(dead_code)]
pub trait Strategy: Send + Sync {
    /// Name of the strategy (for logging and metrics)
    fn name(&self) -> &str;

    /// Categories of opportunity signals that this strategy subscribes to.
    fn signal_categories(&self) -> Vec<SignalCategory>;

    /// Process a real-time event from the collector
    /// This is the "Hot Path" entry point
    async fn process_event(
        &self,
        event: &CollectorEvent,
    ) -> Result<Option<Opportunity>>;

    /// Analyze a pending transaction for MEV opportunities
    /// 
    /// Returns Some(Opportunity) if a profitable opportunity is found,
    /// None otherwise
    async fn analyze_transaction(
        &self,
        tx: &PendingTransaction,
    ) -> Result<Option<Opportunity>>;

    /// Analyze current pool states for arbitrage opportunities
    /// 
    /// This is called periodically or when pool state changes
    async fn analyze_pools(
        &self,
        pools: &[PoolState],
    ) -> Result<Option<Opportunity>>;

    /// Minimum profit threshold in USD
    fn min_profit(&self) -> f64;

    /// Priority level (higher = more important)
    /// Used when multiple opportunities are available simultaneously
    fn priority(&self) -> u8 {
        5 // Default medium priority
    }

    /// Estimate gas cost for executing this strategy
    async fn estimate_gas_cost(&self, opportunity: &Opportunity) -> Result<u64>;
}

/// Strategy manager that coordinates multiple strategies
#[derive(Clone)]
struct RegisteredStrategy {
    strategy: Arc<dyn Strategy>,
    categories: Vec<SignalCategory>,
}

pub struct StrategyManager {
    strategies: Vec<RegisteredStrategy>,
    evaluation_slots: Arc<Semaphore>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct StrategyEvaluationOutcome {
    pub strategy: String,
    pub outcome: &'static str,
    pub semaphore_wait_ms: u128,
    pub run_ms: u128,
}

#[derive(Default)]
pub struct StrategyEventEvaluation {
    pub opportunities: Vec<Opportunity>,
    pub outcomes: Vec<StrategyEvaluationOutcome>,
}

impl StrategyManager {
    pub fn new() -> Self {
        Self {
            strategies: Vec::new(),
            evaluation_slots: Arc::new(Semaphore::new(
                std::env::var("MAX_PARALLEL_STRATEGIES")
                    .ok()
                    .and_then(|value| value.parse::<usize>().ok())
                    .map(|value| value.clamp(1, 8))
                    .unwrap_or(4),
            )),
        }
    }

    /// Get the number of registered strategies
    pub fn len(&self) -> usize {
        self.strategies.len()
    }

    /// Names of strategies registered in the active runtime.
    pub fn registered_names(&self) -> Vec<String> {
        self.strategies
            .iter()
            .map(|registered| registered.strategy.name().to_string())
            .collect()
    }

    /// Register a new strategy
    pub fn register(&mut self, strategy: Box<dyn Strategy>) {
        let categories = strategy.signal_categories();
        self.strategies.push(RegisteredStrategy {
            strategy: Arc::from(strategy),
            categories,
        });
    }

    /// Evaluate a transaction across all strategies
    pub async fn evaluate_event(
        &self,
        event: &CollectorEvent,
    ) -> Result<Vec<Opportunity>> {
        self.evaluate_event_with_outcomes(event)
            .await
            .map(|evaluation| evaluation.opportunities)
    }

    /// Evaluate an event and preserve one bounded outcome record for each
    /// strategy that subscribed to the event category.
    pub async fn evaluate_event_with_outcomes(
        &self,
        event: &CollectorEvent,
    ) -> Result<StrategyEventEvaluation> {
        let (category, category_name) = match event {
            CollectorEvent::NewBlock(_) => (SignalCategory::NewBlock, "new_block"),
            CollectorEvent::PoolUpdate(_) => (SignalCategory::PoolUpdate, "pool_update"),
            CollectorEvent::PendingTx(_) => (SignalCategory::PendingTx, "pending_tx"),
            // MEV-Share hints use the dedicated victim-anchored path in main.rs.
            CollectorEvent::MevShareHint(_) => return Ok(StrategyEventEvaluation::default()),
        };
        let relevant: Vec<RegisteredStrategy> = self.strategies.iter()
            .filter(|registered| registered.categories.contains(&category))
            .cloned()
            .collect();
        if relevant.is_empty() {
            return Ok(StrategyEventEvaluation::default());
        }

        // Share one event payload and run only subscribed strategies. The bounded
        // JoinSet moves CPU-heavy local scoring off the event-loop task without
        // allowing a noisy event to fan out unbounded work.
        let event = Arc::new(event.clone());
        let mut tasks = JoinSet::new();
        let outcome_capacity = relevant.len();
        for registered in relevant {
            let event = event.clone();
            let slots = self.evaluation_slots.clone();
            tasks.spawn(async move {
                let wait_started = std::time::Instant::now();
                let _slot = slots.acquire_owned().await.expect("strategy semaphore is open");
                let semaphore_wait_ms = wait_started.elapsed().as_millis();
                let name = registered.strategy.name().to_string();
                let started = std::time::Instant::now();
                let result = registered.strategy.process_event(event.as_ref()).await;
                (name, semaphore_wait_ms, started.elapsed().as_millis(), result)
            });
        }

        let mut opportunities = Vec::new();
        let mut outcomes = Vec::with_capacity(outcome_capacity);
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok((name, semaphore_wait_ms, run_ms, result)) => {
                    if semaphore_wait_ms >= 5 || run_ms > 10 {
                        tracing::info!(
                            "[STRAT-TIMING] category={} strategy={} semaphore_wait_ms={} run_ms={}",
                            category_name,
                            name,
                            semaphore_wait_ms,
                            run_ms
                        );
                    }
                    match result {
                        Ok(Some(opportunity)) => {
                            opportunities.push(opportunity);
                            outcomes.push(StrategyEvaluationOutcome {
                                strategy: name,
                                outcome: "opportunity",
                                semaphore_wait_ms,
                                run_ms,
                            });
                        }
                        Ok(None) => outcomes.push(StrategyEvaluationOutcome {
                            strategy: name,
                            outcome: "no_output",
                            semaphore_wait_ms,
                            run_ms,
                        }),
                        Err(error) => {
                            warn!("[STRATEGY-ERROR] {} failed: {}", name, error);
                            outcomes.push(StrategyEvaluationOutcome {
                                strategy: name,
                                outcome: "error",
                                semaphore_wait_ms,
                                run_ms,
                            });
                        }
                    }
                }
                Err(error) => {
                    warn!("[STRATEGY-TASK] evaluation task failed: {}", error);
                    outcomes.push(StrategyEvaluationOutcome {
                        strategy: "<task>".to_string(),
                        outcome: "task_error",
                        semaphore_wait_ms: 0,
                        run_ms: 0,
                    });
                }
            }
        }

        // Sort by expected profit (descending)
        opportunities.sort_by(|a, b| b.expected_profit.cmp(&a.expected_profit));
        outcomes.sort_by(|a, b| a.strategy.cmp(&b.strategy));

        Ok(StrategyEventEvaluation {
            opportunities,
            outcomes,
        })
    }

    /// Evaluate a transaction across all strategies
    #[allow(dead_code)]
    pub async fn evaluate_transaction(
        &self,
        tx: &PendingTransaction,
    ) -> Result<Vec<Opportunity>> {
        let mut opportunities = Vec::new();

        for registered in &self.strategies {
            if let Some(opp) = registered.strategy.analyze_transaction(tx).await? {
                opportunities.push(opp);
            }
        }

        // Sort by expected profit (descending)
        opportunities.sort_by(|a, b| b.expected_profit.cmp(&a.expected_profit));

        Ok(opportunities)
    }

    /// Evaluate pool states across all strategies
    #[allow(dead_code)]
    pub async fn evaluate_pools(&self, pools: &[PoolState]) -> Result<Vec<Opportunity>> {
        let mut opportunities = Vec::new();

        for registered in &self.strategies {
            if let Some(opp) = registered.strategy.analyze_pools(pools).await? {
                opportunities.push(opp);
            }
        }

        opportunities.sort_by(|a, b| b.expected_profit.cmp(&a.expected_profit));

        Ok(opportunities)
    }
}

impl Default for StrategyManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::*;
    use crate::collector::{PoolEvent, PoolUpdate};
    use alloy::primitives::{Address, U256};

    struct StubStrategy {
        name: &'static str,
        category: SignalCategory,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl Strategy for StubStrategy {
        fn name(&self) -> &str {
            self.name
        }

        fn signal_categories(&self) -> Vec<SignalCategory> {
            vec![self.category]
        }

        async fn process_event(
            &self,
            _event: &CollectorEvent,
        ) -> Result<Option<Opportunity>> {
            if self.fail {
                anyhow::bail!("test strategy failure");
            }
            Ok(None)
        }

        async fn analyze_transaction(
            &self,
            _tx: &PendingTransaction,
        ) -> Result<Option<Opportunity>> {
            Ok(None)
        }

        async fn analyze_pools(
            &self,
            _pools: &[PoolState],
        ) -> Result<Option<Opportunity>> {
            Ok(None)
        }

        fn min_profit(&self) -> f64 {
            0.20
        }

        async fn estimate_gas_cost(&self, _opportunity: &Opportunity) -> Result<u64> {
            Ok(0)
        }
    }

    #[tokio::test]
    async fn event_outcomes_report_no_output_and_error_for_subscribed_strategies() {
        let mut manager = StrategyManager::new();
        manager.register(Box::new(StubStrategy {
            name: "pool-no-output",
            category: SignalCategory::PoolUpdate,
            fail: false,
        }));
        manager.register(Box::new(StubStrategy {
            name: "pool-error",
            category: SignalCategory::PoolUpdate,
            fail: true,
        }));
        manager.register(Box::new(StubStrategy {
            name: "new-block-not-invoked",
            category: SignalCategory::NewBlock,
            fail: false,
        }));

        let event = CollectorEvent::PoolUpdate(PoolUpdate {
            address: Address::ZERO,
            pool_id: None,
            event: PoolEvent::UniswapV2Sync {
                reserve0: U256::ZERO,
                reserve1: U256::ZERO,
            },
            block_number: 1,
            block_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        });

        let evaluation = manager.evaluate_event_with_outcomes(&event).await.unwrap();

        assert!(evaluation.opportunities.is_empty());
        assert_eq!(evaluation.outcomes.len(), 2);
        assert_eq!(evaluation.outcomes[0].strategy, "pool-error");
        assert_eq!(evaluation.outcomes[0].outcome, "error");
        assert_eq!(evaluation.outcomes[1].strategy, "pool-no-output");
        assert_eq!(evaluation.outcomes[1].outcome, "no_output");
    }
}
