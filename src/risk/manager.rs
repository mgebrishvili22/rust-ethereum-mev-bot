use parking_lot::RwLock;
use std::sync::Arc;
use chrono::{DateTime, Utc, Duration};
use serde::{Serialize, Deserialize};
use tracing::{warn, info};

/// Risk limits configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskLimits {
    /// Maximum position size in ETH
    pub max_position_size_eth: f64,
    
    /// Maximum daily loss in USD (circuit breaker)
    pub max_daily_loss_usd: f64,
    
    /// Maximum total exposure (sum of all positions) in ETH
    pub max_total_exposure_eth: f64,
    
    /// Maximum number of concurrent positions
    pub max_concurrent_positions: usize,
    
    /// Minimum profit threshold in USD
    pub min_profit_threshold_usd: f64,
}

impl Default for RiskLimits {
    fn default() -> Self {
        Self {
            max_position_size_eth: 5.0,          // Max 5 ETH per trade
            max_daily_loss_usd: 500.0,           // Circuit break at -$500/day
            max_total_exposure_eth: 10.0,        // Max 10 ETH total exposure
            max_concurrent_positions: 3,          // Max 3 open positions
            min_profit_threshold_usd: 10.0,      // Min $10 profit
        }
    }
}

/// Circuit breaker states
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitBreakerState {
    Normal,
    Warning,      // Approaching limits
    Triggered,    // Trading halted
}

/// Risk manager for capital protection
pub struct RiskManager {
    limits: RiskLimits,
    
    // Real-time tracking
    current_exposure_eth: Arc<RwLock<f64>>,
    active_positions: Arc<RwLock<usize>>,
    
    // Daily P&L tracking
    daily_pnl_usd: Arc<RwLock<f64>>,
    daily_reset_time: Arc<RwLock<DateTime<Utc>>>,
    
    // Circuit breaker state
    circuit_breaker: Arc<RwLock<CircuitBreakerState>>,
    last_trigger_time: Arc<RwLock<Option<DateTime<Utc>>>>,
}

impl RiskManager {
    pub fn new(limits: RiskLimits) -> Self {
        Self {
            limits,
            current_exposure_eth: Arc::new(RwLock::new(0.0)),
            active_positions: Arc::new(RwLock::new(0)),
            daily_pnl_usd: Arc::new(RwLock::new(0.0)),
            daily_reset_time: Arc::new(RwLock::new(Utc::now())),
            circuit_breaker: Arc::new(RwLock::new(CircuitBreakerState::Normal)),
            last_trigger_time: Arc::new(RwLock::new(None)),
        }
    }

    /// Check if we can execute a trade (pre-trade risk check)
    pub fn can_execute_trade(&self, position_size_eth: f64, expected_profit_usd: f64) -> (bool, String) {
        // 1. Check circuit breaker
        if self.is_circuit_breaker_triggered() {
            return (false, "Circuit breaker triggered - trading halted".to_string());
        }

        // 2. Check position size limit
        if position_size_eth > self.limits.max_position_size_eth {
            return (
                false,
                format!(
                    "Position size {:.2} ETH exceeds limit {:.2} ETH",
                    position_size_eth, self.limits.max_position_size_eth
                ),
            );
        }

        // 3. Check total exposure
        let current_exposure = *self.current_exposure_eth.read();
        let new_exposure = current_exposure + position_size_eth;
        if new_exposure > self.limits.max_total_exposure_eth {
            return (
                false,
                format!(
                    "New exposure {:.2} ETH would exceed limit {:.2} ETH",
                    new_exposure, self.limits.max_total_exposure_eth
                ),
            );
        }

        // 4. Check concurrent positions
        let active = *self.active_positions.read();
        if active >= self.limits.max_concurrent_positions {
            return (
                false,
                format!(
                    "Already at max concurrent positions: {}",
                    self.limits.max_concurrent_positions
                ),
            );
        }

        // 5. Check minimum profit
        if expected_profit_usd < self.limits.min_profit_threshold_usd {
            return (
                false,
                format!(
                    "Expected profit ${:.2} below threshold ${:.2}",
                    expected_profit_usd, self.limits.min_profit_threshold_usd
                ),
            );
        }

        (true, "Risk checks passed".to_string())
    }

    /// Record trade entry (increase exposure)
    pub fn record_trade_entry(&self, position_size_eth: f64) {
        *self.current_exposure_eth.write() += position_size_eth;
        *self.active_positions.write() += 1;
        
        info!(
            "📈 Trade entered: {:.2} ETH | Total exposure: {:.2} ETH | Active: {}",
            position_size_eth,
            *self.current_exposure_eth.read(),
            *self.active_positions.read()
        );
    }

    /// Record trade exit (decrease exposure, update P&L)
    pub fn record_trade_exit(&self, position_size_eth: f64, pnl_usd: f64) {
        // Update exposure
        let mut exposure = self.current_exposure_eth.write();
        *exposure = (*exposure - position_size_eth).max(0.0);
        drop(exposure);

        // Update positions
        let mut positions = self.active_positions.write();
        *positions = positions.saturating_sub(1);
        drop(positions);

        // Update daily P&L
        self.check_daily_reset();
        *self.daily_pnl_usd.write() += pnl_usd;

        info!(
            "📉 Trade exited: {:.2} ETH | P&L: ${:.2} | Daily P&L: ${:.2}",
            position_size_eth,
            pnl_usd,
            *self.daily_pnl_usd.read()
        );

        // Check if we need to trigger circuit breaker
        self.update_circuit_breaker();
    }

    /// Check if circuit breaker should be triggered
    fn update_circuit_breaker(&self) {
        let daily_pnl = *self.daily_pnl_usd.read();
        
        let new_state = if daily_pnl <= -self.limits.max_daily_loss_usd {
            // Loss limit exceeded - halt trading
            CircuitBreakerState::Triggered
        } else if daily_pnl <= -self.limits.max_daily_loss_usd * 0.8 {
            // Approaching limit - warning
            CircuitBreakerState::Warning
        } else {
            CircuitBreakerState::Normal
        };

        let mut breaker = self.circuit_breaker.write();
        if *breaker != new_state {
            match new_state {
                CircuitBreakerState::Normal => {
                    info!("✅ Circuit breaker: NORMAL");
                }
                CircuitBreakerState::Warning => {
                    warn!("⚠️  Circuit breaker: WARNING - Approaching daily loss limit");
                }
                CircuitBreakerState::Triggered => {
                    warn!("🛑 CIRCUIT BREAKER TRIGGERED - Daily loss limit reached!");
                    warn!("   Trading HALTED until daily reset or manual override");
                    *self.last_trigger_time.write() = Some(Utc::now());
                }
            }
            *breaker = new_state;
        }
    }

    /// Check if circuit breaker is triggered
    pub fn is_circuit_breaker_triggered(&self) -> bool {
        *self.circuit_breaker.read() == CircuitBreakerState::Triggered
    }

    /// Get circuit breaker state
    pub fn circuit_breaker_state(&self) -> CircuitBreakerState {
        *self.circuit_breaker.read()
    }

    /// Manually reset circuit breaker (use with caution!)
    pub fn reset_circuit_breaker(&self) {
        *self.circuit_breaker.write() = CircuitBreakerState::Normal;
        info!("🔓 Circuit breaker manually reset");
    }

    /// Get current exposure
    pub fn current_exposure_eth(&self) -> f64 {
        *self.current_exposure_eth.read()
    }

    /// Get active positions count
    pub fn active_positions(&self) -> usize {
        *self.active_positions.read()
    }

    /// Get daily P&L
    pub fn daily_pnl_usd(&self) -> f64 {
        self.check_daily_reset();
        *self.daily_pnl_usd.read()
    }

    /// Check if we need to reset daily stats (at midnight UTC)
    fn check_daily_reset(&self) {
        let now = Utc::now();
        let last_reset = *self.daily_reset_time.read();
        
        if now.date_naive() != last_reset.date_naive() {
            info!("📅 Daily reset: Clearing daily P&L");
            *self.daily_pnl_usd.write() = 0.0;
            *self.daily_reset_time.write() = now;
            
            // Auto-reset circuit breaker on new day
            if self.is_circuit_breaker_triggered() {
                self.reset_circuit_breaker();
            }
        }
    }

    /// Print risk status summary
    pub fn print_status(&self) {
        println!("\n════════════════════════════════════════");
        println!("         RISK MANAGEMENT STATUS");
        println!("════════════════════════════════════════");
        
        let breaker_state = self.circuit_breaker_state();
        let breaker_emoji = match breaker_state {
            CircuitBreakerState::Normal => "✅",
            CircuitBreakerState::Warning => "⚠️ ",
            CircuitBreakerState::Triggered => "🛑",
        };
        
        println!("{} Circuit Breaker: {:?}", breaker_emoji, breaker_state);
        println!("📊 Daily P&L: ${:.2}", self.daily_pnl_usd());
        println!("💰 Current Exposure: {:.4} ETH", self.current_exposure_eth());
        println!("📈 Active Positions: {}", self.active_positions());
        println!("\n⚙️  Limits:");
        println!("   Max Position: {:.2} ETH", self.limits.max_position_size_eth);
        println!("   Max Daily Loss: ${:.2}", self.limits.max_daily_loss_usd);
        println!("   Max Exposure: {:.2} ETH", self.limits.max_total_exposure_eth);
        println!("════════════════════════════════════════\n");
    }
}

pub type SharedRiskManager = Arc<RiskManager>;

pub fn create_risk_manager(limits: RiskLimits) -> SharedRiskManager {
    Arc::new(RiskManager::new(limits))
}

pub fn create_default_risk_manager() -> SharedRiskManager {
    Arc::new(RiskManager::new(RiskLimits::default()))
}
