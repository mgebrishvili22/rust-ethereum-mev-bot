use alloy::primitives::TxHash;
use dashmap::DashMap;
use std::sync::Arc;
use parking_lot::RwLock;
use chrono::{DateTime, Utc};
use serde::{Serialize, Deserialize};

/// Per-strategy performance statistics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategyStats {
    pub strategy_name: String,
    pub total_attempts: u64,
    pub successful_executions: u64,
    pub failed_executions: u64,
    pub total_profit_eth: f64,
    pub total_gas_cost_eth: f64,
    pub net_profit_eth: f64,
    pub net_profit_usd: f64,
    pub avg_profit_per_trade_eth: f64,
    pub best_trade_eth: f64,
    pub worst_trade_eth: f64,
    pub win_rate: f64,
}

impl StrategyStats {
    fn new(name: String) -> Self {
        Self {
            strategy_name: name,
            total_attempts: 0,
            successful_executions: 0,
            failed_executions: 0,
            total_profit_eth: 0.0,
            total_gas_cost_eth: 0.0,
            net_profit_eth: 0.0,
            net_profit_usd: 0.0,
            avg_profit_per_trade_eth: 0.0,
            best_trade_eth: 0.0,
            worst_trade_eth: f64::MAX,
            win_rate: 0.0,
        }
    }

    fn update_with_trade(&mut self, profit_eth: f64, gas_eth: f64, usd_price: f64) {
        self.successful_executions += 1;
        
        let net_eth = profit_eth - gas_eth;
        self.total_profit_eth += profit_eth;
        self.total_gas_cost_eth += gas_eth;
        self.net_profit_eth += net_eth;
        self.net_profit_usd += net_eth * usd_price;
        
        // Track best/worst
        if net_eth > self.best_trade_eth {
            self.best_trade_eth = net_eth;
        }
        if net_eth < self.worst_trade_eth {
            self.worst_trade_eth = net_eth;
        }
        
        // Calculate averages
        if self.successful_executions > 0 {
            self.avg_profit_per_trade_eth = self.net_profit_eth / self.successful_executions as f64;
            self.win_rate = (self.successful_executions as f64 / self.total_attempts as f64) * 100.0;
        }
    }
}

/// Individual trade record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradeRecord {
    pub tx_hash: TxHash,
    pub timestamp: DateTime<Utc>,
    pub strategy: String,
    pub profit_eth: f64,
    pub gas_cost_eth: f64,
    pub net_profit_eth: f64,
    pub net_profit_usd: f64,
    pub block_number: u64,
}

/// Global profit tracker
pub struct ProfitTracker {
    /// Per-strategy statistics
    strategy_stats: DashMap<String, StrategyStats>,
    
    /// All trade records
    trade_history: Arc<RwLock<Vec<TradeRecord>>>,
    
    /// Global totals
    total_profit_eth: Arc<RwLock<f64>>,
    total_gas_eth: Arc<RwLock<f64>>,
    total_trades: Arc<RwLock<u64>>,
    
    /// Daily statistics reset
    daily_profit_eth: Arc<RwLock<f64>>,
    daily_reset_time: Arc<RwLock<DateTime<Utc>>>,
}

impl ProfitTracker {
    pub fn new() -> Self {
        Self {
            strategy_stats: DashMap::new(),
            trade_history: Arc::new(RwLock::new(Vec::new())),
            total_profit_eth: Arc::new(RwLock::new(0.0)),
            total_gas_eth: Arc::new(RwLock::new(0.0)),
            total_trades: Arc::new(RwLock::new(0)),
            daily_profit_eth: Arc::new(RwLock::new(0.0)),
            daily_reset_time: Arc::new(RwLock::new(Utc::now())),
        }
    }

    /// Record a successful trade
    pub fn record_trade(
        &self,
        tx_hash: TxHash,
        strategy: String,
        profit_eth: f64,
        gas_cost_eth: f64,
        eth_usd_price: f64,
        block_number: u64,
    ) {
        let net_eth = profit_eth - gas_cost_eth;
        let net_usd = net_eth * eth_usd_price;

        // Update global totals
        *self.total_profit_eth.write() += profit_eth;
        *self.total_gas_eth.write() += gas_cost_eth;
        *self.total_trades.write() += 1;

        // Update daily profit
        self.check_daily_reset();
        *self.daily_profit_eth.write() += net_eth;

        // Update strategy stats
        self.strategy_stats
            .entry(strategy.clone())
            .or_insert_with(|| StrategyStats::new(strategy.clone()))
            .update_with_trade(profit_eth, gas_cost_eth, eth_usd_price);

        // Record trade
        let record = TradeRecord {
            tx_hash,
            timestamp: Utc::now(),
            strategy,
            profit_eth,
            gas_cost_eth: gas_cost_eth,
            net_profit_eth: net_eth,
            net_profit_usd: net_usd,
            block_number,
        };

        self.trade_history.write().push(record);
    }

    /// Record a failed execution attempt
    pub fn record_failure(&self, strategy: String) {
        self.strategy_stats
            .entry(strategy.clone())
            .or_insert_with(|| StrategyStats::new(strategy.clone()))
            .value_mut()
            .failed_executions += 1;
            
        self.strategy_stats
            .entry(strategy.clone())
            .or_insert_with(|| StrategyStats::new(strategy.clone()))
            .value_mut()
            .total_attempts += 1;
    }

    /// Get total net profit (all-time)
    pub fn total_net_profit_eth(&self) -> f64 {
        *self.total_profit_eth.read() - *self.total_gas_eth.read()
    }

    /// Get daily profit
    pub fn daily_profit_eth(&self) -> f64 {
        self.check_daily_reset();
        *self.daily_profit_eth.read()
    }

    /// Get total trades count
    pub fn total_trades(&self) -> u64 {
        *self.total_trades.read()
    }

    /// Get stats for specific strategy
    pub fn get_strategy_stats(&self, strategy: &str) -> Option<StrategyStats> {
        self.strategy_stats.get(strategy).map(|s| s.clone())
    }

    /// Get all strategy stats
    pub fn all_strategy_stats(&self) -> Vec<StrategyStats> {
        self.strategy_stats
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    }

    /// Get recent trades (last N)
    pub fn recent_trades(&self, count: usize) -> Vec<TradeRecord> {
        let history = self.trade_history.read();
        history.iter().rev().take(count).cloned().collect()
    }

    /// Check if we need to reset daily stats (at midnight UTC)
    fn check_daily_reset(&self) {
        let now = Utc::now();
        let last_reset = *self.daily_reset_time.read();
        
        if now.date_naive() != last_reset.date_naive() {
            *self.daily_profit_eth.write() = 0.0;
            *self.daily_reset_time.write() = now;
        }
    }

    /// Print summary to console
    pub fn print_summary(&self) {
        println!("\n════════════════════════════════════════");
        println!("           PROFIT SUMMARY");
        println!("════════════════════════════════════════");
        println!("Total Trades: {}", self.total_trades());
        println!("Total Net Profit: {:.4} ETH", self.total_net_profit_eth());
        println!("Daily Profit: {:.4} ETH", self.daily_profit_eth());
        println!("Total Gas Cost: {:.4} ETH", *self.total_gas_eth.read());
        println!("════════════════════════════════════════");
        
        for stats in self.all_strategy_stats() {
            println!("\n📊 Strategy: {}", stats.strategy_name);
            println!("   Attempts: {} | Success: {} | Failed: {}", 
                stats.total_attempts, stats.successful_executions, stats.failed_executions);
            println!("   Win Rate: {:.1}%", stats.win_rate);
            println!("   Net Profit: {:.4} ETH (${:.2})", stats.net_profit_eth, stats.net_profit_usd);
            println!("   Avg/Trade: {:.4} ETH", stats.avg_profit_per_trade_eth);
            println!("   Best Trade: {:.4} ETH | Worst: {:.4} ETH", 
                stats.best_trade_eth, stats.worst_trade_eth);
        }
        println!("\n════════════════════════════════════════\n");
    }
}

impl Default for ProfitTracker {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedProfitTracker = Arc<ProfitTracker>;

pub fn create_profit_tracker() -> SharedProfitTracker {
    Arc::new(ProfitTracker::new())
}
