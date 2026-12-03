//! AI Integration - Connect Orchestrator to main execution loop

use alloy::primitives::U256;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

use super::data_manager::{DataManager, RetentionPolicy, SharedDataManager};
use super::hot_swap::{create_shared_manager, SharedHotSwapManager};
use super::market_analyzer::{AnalyzerConfig, MarketAnalyzer, SharedMarketAnalyzer};
use super::orchestrator::{MarketCondition, StrategyOrchestrator};
use super::resource_monitor::{create_shared_monitor, ResourceLimits, SharedResourceMonitor};

/// AI Brain - Central coordinator
pub struct AiBrain {
    pub orchestrator: Arc<StrategyOrchestrator>,
    pub data_manager: SharedDataManager,
    pub market_analyzer: SharedMarketAnalyzer,
    pub resource_monitor: SharedResourceMonitor,
    pub hot_swap: SharedHotSwapManager,
    last_compaction: RwLock<Instant>,
    compaction_interval_secs: u64,
}

impl AiBrain {
    /// Create new AI Brain with default settings
    pub fn new(max_concurrent: usize) -> Self {
        let orchestrator = Arc::new(StrategyOrchestrator::new(max_concurrent));

        let data_policy = RetentionPolicy {
            max_raw_points: 2000,
            compaction_threshold: 1000,
            max_insights_per_strategy: 20,
            min_samples_for_insight: 100,
        };
        let data_manager = Arc::new(DataManager::new(data_policy));

        let market_analyzer = Arc::new(MarketAnalyzer::new(AnalyzerConfig::default()));
        let resource_monitor = create_shared_monitor(ResourceLimits::default());
        let hot_swap = create_shared_manager();

        Self {
            orchestrator,
            data_manager,
            market_analyzer,
            resource_monitor,
            hot_swap,
            last_compaction: RwLock::new(Instant::now()),
            compaction_interval_secs: 300, // 5 minutes
        }
    }

    /// Register a strategy with the AI
    pub async fn register_strategy(&self, name: &str, priority: u8) {
        self.orchestrator.register_strategy(name, priority).await;
        self.hot_swap.register(name, priority).await;
    }

    /// Record execution result for learning
    pub async fn record_execution(
        &self,
        strategy: &str,
        success: bool,
        profit_wei: U256,
        gas_gwei: u64,
        execution_time: Duration,
        block: u64,
    ) {
        // Record in orchestrator
        self.orchestrator
            .record_result(strategy, success, profit_wei, execution_time)
            .await;

        // Record in data manager for long-term learning
        let profit_u128 = profit_wei.try_into().unwrap_or(0u128);
        self.data_manager
            .record(
                strategy,
                success,
                profit_u128,
                gas_gwei,
                execution_time.as_micros() as u64,
                block,
            )
            .await;

        // Check if compaction needed
        self.maybe_compact().await;
    }

    /// Update market data
    pub async fn update_market(&self, price: f64, volume: f64, gas_gwei: u64, pending_txs: u64) {
        self.market_analyzer.update_price(price, volume).await;
        self.market_analyzer.update_gas(gas_gwei, pending_txs).await;
    }

    /// Get current market condition
    pub async fn market_condition(&self) -> MarketCondition {
        let state = self.market_analyzer.get_state().await;
        match state.condition {
            super::market_analyzer::MarketCondition::Normal => MarketCondition::Normal,
            super::market_analyzer::MarketCondition::HighVolatility => {
                MarketCondition::HighVolatility
            }
            super::market_analyzer::MarketCondition::LowLiquidity => MarketCondition::LowLiquidity,
            super::market_analyzer::MarketCondition::HighGas => MarketCondition::HighGas,
            super::market_analyzer::MarketCondition::Congested => MarketCondition::Congested,
            _ => MarketCondition::Normal,
        }
    }

    /// Should we run this strategy?
    pub async fn should_run(&self, strategy: &str, gas_gwei: u64) -> (bool, String) {
        // Check hot swap status
        if !self.hot_swap.is_active(strategy).await {
            return (false, "Strategy disabled".to_string());
        }

        // Check data manager recommendation
        let (ok, reason) = self.data_manager.should_run(strategy, gas_gwei).await;
        if !ok {
            return (false, reason);
        }

        // Check resource availability
        if !self.resource_monitor.should_accept() {
            return (false, "System overloaded".to_string());
        }

        (true, "OK".to_string())
    }

    /// Get strategies to run based on AI decision
    pub async fn get_strategies_to_run(&self, available: &[String], gas_gwei: u64) -> Vec<String> {
        let decision = self.orchestrator.decide(available, gas_gwei).await;
        decision.strategies_to_run
    }

    /// Periodic compaction check
    async fn maybe_compact(&self) {
        let mut last = self.last_compaction.write().await;
        if last.elapsed().as_secs() > self.compaction_interval_secs {
            self.data_manager.compact().await;
            *last = Instant::now();
        }
    }

    /// Get brain statistics
    pub async fn stats(&self) -> BrainStats {
        let data_stats = self.data_manager.stats().await;
        let resource_stats = self.resource_monitor.stats();
        let hotswap_stats = self.hot_swap.stats().await;
        let market_state = self.market_analyzer.get_state().await;

        BrainStats {
            raw_data_points: data_stats.raw_points,
            compacted_insights: data_stats.compacted_insights,
            total_processed: data_stats.total_processed,
            active_strategies: hotswap_stats.active,
            paused_strategies: hotswap_stats.paused,
            current_load: resource_stats.active_tasks,
            market_volatility: market_state.volatility_score,
            market_condition: format!("{:?}", market_state.condition),
        }
    }

    /// Force cleanup of old data
    pub async fn cleanup(&self) {
        self.data_manager.force_cleanup().await;
    }
}

/// Brain statistics
#[derive(Debug, Clone)]
pub struct BrainStats {
    pub raw_data_points: usize,
    pub compacted_insights: usize,
    pub total_processed: u64,
    pub active_strategies: usize,
    pub paused_strategies: usize,
    pub current_load: u64,
    pub market_volatility: f64,
    pub market_condition: String,
}

/// Create a shared AI Brain
pub type SharedAiBrain = Arc<AiBrain>;

pub fn create_ai_brain(max_concurrent: usize) -> SharedAiBrain {
    Arc::new(AiBrain::new(max_concurrent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_ai_brain_creation() {
        let brain = AiBrain::new(8);

        brain.register_strategy("cyclic", 80).await;
        brain.register_strategy("sandwich", 70).await;

        let stats = brain.stats().await;
        assert_eq!(stats.active_strategies, 2);
    }

    #[tokio::test]
    async fn test_execution_recording() {
        let brain = AiBrain::new(8);
        brain.register_strategy("test", 50).await;

        brain
            .record_execution(
                "test",
                true,
                U256::from(1_000_000_000_000_000_000u128),
                30,
                Duration::from_millis(10),
                100,
            )
            .await;

        let stats = brain.stats().await;
        assert_eq!(stats.total_processed, 1);
    }
}
