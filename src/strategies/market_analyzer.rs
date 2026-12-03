//! Market Condition Analyzer - Real-time market state detection

use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Market condition
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MarketCondition {
    Normal,
    HighVolatility,
    LowLiquidity,
    HighGas,
    Congested,
    FlashCrash,
    Manipulation,
}

/// Detailed market state
#[derive(Debug, Clone)]
pub struct MarketState {
    pub condition: MarketCondition,
    pub volatility_score: f64, // 0-100
    pub liquidity_score: f64,  // 0-100
    pub gas_pressure: f64,     // 0-100
    pub congestion_level: f64, // 0-100
    pub confidence: f64,       // 0-100
    pub timestamp: u64,
}

impl Default for MarketState {
    fn default() -> Self {
        Self {
            condition: MarketCondition::Normal,
            volatility_score: 30.0,
            liquidity_score: 70.0,
            gas_pressure: 30.0,
            congestion_level: 30.0,
            confidence: 50.0,
            timestamp: 0,
        }
    }
}

/// Price sample
#[derive(Debug, Clone)]
struct PriceSample {
    pub price: f64,
    pub volume: f64,
    pub timestamp: u64,
}

/// Gas sample
#[derive(Debug, Clone)]
struct GasSample {
    pub gas_price: u64,
    pub pending_txs: u64,
    pub timestamp: u64,
}

/// The Market Analyzer
pub struct MarketAnalyzer {
    price_history: RwLock<VecDeque<PriceSample>>,
    gas_history: RwLock<VecDeque<GasSample>>,
    current_state: RwLock<MarketState>,
    config: AnalyzerConfig,
}

/// Analyzer configuration
#[derive(Debug, Clone)]
pub struct AnalyzerConfig {
    pub history_size: usize,
    pub volatility_threshold: f64,
    pub low_liquidity_threshold: f64,
    pub high_gas_threshold: u64,
    pub congestion_threshold: u64,
}

impl Default for AnalyzerConfig {
    fn default() -> Self {
        Self {
            history_size: 100,
            volatility_threshold: 5.0,           // 5% price change
            low_liquidity_threshold: 10.0,       // 10% depth
            high_gas_threshold: 100_000_000_000, // 100 gwei
            congestion_threshold: 10_000,        // pending txs
        }
    }
}

impl MarketAnalyzer {
    pub fn new(config: AnalyzerConfig) -> Self {
        Self {
            price_history: RwLock::new(VecDeque::with_capacity(config.history_size)),
            gas_history: RwLock::new(VecDeque::with_capacity(config.history_size)),
            current_state: RwLock::new(MarketState::default()),
            config,
        }
    }

    /// Update with new price data
    pub async fn update_price(&self, price: f64, volume: f64) {
        let mut history = self.price_history.write().await;

        let sample = PriceSample {
            price,
            volume,
            timestamp: current_timestamp(),
        };

        if history.len() >= self.config.history_size {
            history.pop_front();
        }
        history.push_back(sample);
        drop(history);

        self.recalculate().await;
    }

    /// Update with new gas data
    pub async fn update_gas(&self, gas_price: u64, pending_txs: u64) {
        let mut history = self.gas_history.write().await;

        let sample = GasSample {
            gas_price,
            pending_txs,
            timestamp: current_timestamp(),
        };

        if history.len() >= self.config.history_size {
            history.pop_front();
        }
        history.push_back(sample);
        drop(history);

        self.recalculate().await;
    }

    /// Recalculate market state
    async fn recalculate(&self) {
        let price_history = self.price_history.read().await;
        let gas_history = self.gas_history.read().await;

        let volatility = self.calculate_volatility(&price_history);
        let liquidity = self.calculate_liquidity(&price_history);
        let gas_pressure = self.calculate_gas_pressure(&gas_history);
        let congestion = self.calculate_congestion(&gas_history);

        // Determine condition
        let condition = self.determine_condition(volatility, liquidity, gas_pressure, congestion);

        // Calculate confidence based on data availability
        let confidence = ((price_history.len() + gas_history.len()) as f64
            / (self.config.history_size * 2) as f64
            * 100.0)
            .min(100.0);

        let state = MarketState {
            condition,
            volatility_score: volatility,
            liquidity_score: liquidity,
            gas_pressure,
            congestion_level: congestion,
            confidence,
            timestamp: current_timestamp(),
        };

        let mut current = self.current_state.write().await;
        *current = state;
    }

    /// Calculate volatility score
    fn calculate_volatility(&self, history: &VecDeque<PriceSample>) -> f64 {
        if history.len() < 2 {
            return 30.0;
        }

        let prices: Vec<f64> = history.iter().map(|s| s.price).collect();
        let mean = prices.iter().sum::<f64>() / prices.len() as f64;

        if mean == 0.0 {
            return 30.0;
        }

        let variance = prices.iter().map(|p| (p - mean).powi(2)).sum::<f64>() / prices.len() as f64;

        let std_dev = variance.sqrt();
        let coefficient_of_variation = (std_dev / mean) * 100.0;

        // Scale to 0-100
        (coefficient_of_variation * 10.0).min(100.0)
    }

    /// Calculate liquidity score (inverse - lower is worse)
    fn calculate_liquidity(&self, history: &VecDeque<PriceSample>) -> f64 {
        if history.is_empty() {
            return 70.0;
        }

        let avg_volume = history.iter().map(|s| s.volume).sum::<f64>() / history.len() as f64;

        // Normalize to 0-100 (higher is better liquidity)
        // Assuming 1000 ETH is very good liquidity
        (avg_volume / 10.0).min(100.0)
    }

    /// Calculate gas pressure score
    fn calculate_gas_pressure(&self, history: &VecDeque<GasSample>) -> f64 {
        if history.is_empty() {
            return 30.0;
        }

        let latest = history.back().unwrap();
        let avg = history.iter().map(|s| s.gas_price).sum::<u64>() / history.len() as u64;

        // Score based on how much current gas exceeds average
        let ratio = latest.gas_price as f64 / avg.max(1) as f64;

        ((ratio - 1.0) * 50.0 + 30.0).clamp(0.0, 100.0)
    }

    /// Calculate congestion level
    fn calculate_congestion(&self, history: &VecDeque<GasSample>) -> f64 {
        if history.is_empty() {
            return 30.0;
        }

        let latest = history.back().unwrap();

        // Scale pending txs to 0-100
        (latest.pending_txs as f64 / 100.0).min(100.0)
    }

    /// Determine overall condition
    fn determine_condition(
        &self,
        volatility: f64,
        liquidity: f64,
        gas: f64,
        congestion: f64,
    ) -> MarketCondition {
        // Flash crash detection
        if volatility > 80.0 && liquidity < 20.0 {
            return MarketCondition::FlashCrash;
        }

        // Manipulation detection (high volatility, low volume)
        if volatility > 70.0 && liquidity < 30.0 {
            return MarketCondition::Manipulation;
        }

        // High gas
        if gas > 70.0 {
            return MarketCondition::HighGas;
        }

        // Congested
        if congestion > 70.0 {
            return MarketCondition::Congested;
        }

        // High volatility
        if volatility > 60.0 {
            return MarketCondition::HighVolatility;
        }

        // Low liquidity
        if liquidity < 30.0 {
            return MarketCondition::LowLiquidity;
        }

        MarketCondition::Normal
    }

    /// Get current market state
    pub async fn get_state(&self) -> MarketState {
        self.current_state.read().await.clone()
    }

    /// Get current condition
    pub async fn get_condition(&self) -> MarketCondition {
        self.current_state.read().await.condition
    }

    /// Is market safe for trading?
    pub async fn is_safe(&self) -> bool {
        let state = self.current_state.read().await;
        !matches!(
            state.condition,
            MarketCondition::FlashCrash | MarketCondition::Manipulation
        )
    }

    /// Should we reduce activity?
    pub async fn should_reduce_activity(&self) -> bool {
        let state = self.current_state.read().await;
        matches!(
            state.condition,
            MarketCondition::HighGas | MarketCondition::Congested | MarketCondition::HighVolatility
        )
    }

    /// Get recommended strategy multiplier
    pub async fn strategy_multiplier(&self) -> f64 {
        let state = self.current_state.read().await;
        match state.condition {
            MarketCondition::Normal => 1.0,
            MarketCondition::HighVolatility => 0.5,
            MarketCondition::LowLiquidity => 0.7,
            MarketCondition::HighGas => 0.3,
            MarketCondition::Congested => 0.4,
            MarketCondition::FlashCrash => 0.0,
            MarketCondition::Manipulation => 0.0,
        }
    }
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Shared market analyzer
pub type SharedMarketAnalyzer = Arc<MarketAnalyzer>;

pub fn create_analyzer(config: AnalyzerConfig) -> SharedMarketAnalyzer {
    Arc::new(MarketAnalyzer::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_normal_conditions() {
        let analyzer = MarketAnalyzer::new(AnalyzerConfig::default());

        // Add stable price data
        for i in 0..10 {
            analyzer.update_price(100.0 + (i as f64 * 0.1), 50.0).await;
        }

        let state = analyzer.get_state().await;
        assert!(matches!(
            state.condition,
            MarketCondition::Normal | MarketCondition::LowLiquidity
        ));
    }

    #[tokio::test]
    async fn test_high_volatility() {
        let analyzer = MarketAnalyzer::new(AnalyzerConfig::default());

        // Add volatile price data
        for i in 0..10 {
            let price = if i % 2 == 0 { 100.0 } else { 150.0 };
            analyzer.update_price(price, 50.0).await;
        }

        let state = analyzer.get_state().await;
        assert!(state.volatility_score > 50.0);
    }

    #[tokio::test]
    async fn test_high_gas() {
        let analyzer = MarketAnalyzer::new(AnalyzerConfig::default());

        // Add low gas first
        for _ in 0..5 {
            analyzer.update_gas(30_000_000_000, 100).await;
        }

        // Then spike
        analyzer.update_gas(200_000_000_000, 100).await;

        let state = analyzer.get_state().await;
        assert!(state.gas_pressure > 50.0);
    }
}
