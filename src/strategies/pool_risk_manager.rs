// src/strategies/pool_risk_manager.rs
// Comprehensive Pool Blacklist & Risk Management System

use alloy::primitives::Address;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

// ============================================================================
// CONFIGURATION
// ============================================================================

/// Configurable thresholds for pool health evaluation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskConfig {
    /// Minimum cooldown before re-evaluation (seconds)
    pub min_cooldown_secs: u64,
    /// Maximum cooldown with exponential backoff (seconds)
    pub max_cooldown_secs: u64,
    /// Base cooldown multiplier for exponential backoff
    pub backoff_multiplier: f64,
    /// Minimum liquidity threshold (USD)
    pub min_liquidity_usd: f64,
    /// Maximum acceptable slippage (bps)
    pub max_slippage_bps: u32,
    /// Maximum oracle deviation tolerance (bps)
    pub max_oracle_deviation_bps: u32,
    /// Required successful simulations to exit probation
    pub probation_success_threshold: u32,
    /// Maximum consecutive failures before permanent blacklist
    pub permanent_blacklist_threshold: u32,
    /// Persistence file path
    pub persistence_path: PathBuf,
    /// Auto-save interval (seconds)
    pub auto_save_interval_secs: u64,
}

impl Default for RiskConfig {
    fn default() -> Self {
        Self {
            min_cooldown_secs: 30 * 60,        // 30 minutes
            max_cooldown_secs: 24 * 60 * 60,   // 24 hours
            backoff_multiplier: 2.0,
            min_liquidity_usd: 10_000.0,
            max_slippage_bps: 100,             // 1%
            max_oracle_deviation_bps: 200,     // 2%
            probation_success_threshold: 3,
            permanent_blacklist_threshold: 10,
            persistence_path: PathBuf::from("data/pool_blacklist.json"),
            auto_save_interval_secs: 60,
        }
    }
}

// ============================================================================
// BLACKLIST REASON ENUMERATION
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum BlacklistReason {
    HighSlippage,
    RevertedTransaction,
    LowLiquidity,
    SandwichRisk,
    OracleMismatch,
    MathOverflow,
    StaleReserves,
    HoneypotSuspected,
    GasInefficient,
    UnknownError,
}

impl BlacklistReason {
    pub fn severity(&self) -> u8 {
        match self {
            BlacklistReason::HoneypotSuspected => 10,
            BlacklistReason::SandwichRisk => 8,
            BlacklistReason::OracleMismatch => 7,
            BlacklistReason::MathOverflow => 6,
            BlacklistReason::RevertedTransaction => 5,
            BlacklistReason::HighSlippage => 4,
            BlacklistReason::LowLiquidity => 3,
            BlacklistReason::StaleReserves => 3,
            BlacklistReason::GasInefficient => 2,
            BlacklistReason::UnknownError => 1,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            BlacklistReason::HighSlippage => "high_slippage",
            BlacklistReason::RevertedTransaction => "reverted_tx",
            BlacklistReason::LowLiquidity => "low_liquidity",
            BlacklistReason::SandwichRisk => "sandwich_risk",
            BlacklistReason::OracleMismatch => "oracle_mismatch",
            BlacklistReason::MathOverflow => "math_overflow",
            BlacklistReason::StaleReserves => "stale_reserves",
            BlacklistReason::HoneypotSuspected => "honeypot",
            BlacklistReason::GasInefficient => "gas_inefficient",
            BlacklistReason::UnknownError => "unknown",
        }
    }
}

// ============================================================================
// POOL STATUS
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum PoolStatus {
    Active,
    Blacklisted,
    Probation,
    PermanentlyBlacklisted,
}

// ============================================================================
// POOL STATISTICS
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolStatistics {
    pub pool_address: String,
    pub dex_name: String,
    pub token_pair: String,
    pub token0: String,
    pub token1: String,
    pub status: PoolStatus,
    pub blacklist_reason: Option<BlacklistReason>,
    pub reason_counts: HashMap<String, u32>,
    pub failed_simulations: u32,
    pub successful_simulations: u32,
    pub average_slippage_bps: f64,
    pub max_slippage_bps: u32,
    pub average_gas_used: u64,
    pub estimated_liquidity_usd: f64,
    pub last_profitable_ts: Option<u64>,
    pub first_blacklisted_ts: Option<u64>,
    pub last_blacklisted_ts: Option<u64>,
    pub last_reevaluation_ts: Option<u64>,
    pub next_reevaluation_ts: Option<u64>,
    pub current_cooldown_secs: u64,
    pub reevaluation_count: u32,
    pub probation_successes: u32,
    pub total_profit_wei: u128,
    pub total_loss_wei: u128,
    pub risk_score: u8,
}

impl PoolStatistics {
    pub fn new(pool_address: Address, dex_name: &str, token0: Address, token1: Address, token_pair: &str) -> Self {
        Self {
            pool_address: format!("{:?}", pool_address),
            dex_name: dex_name.to_string(),
            token_pair: token_pair.to_string(),
            token0: format!("{:?}", token0),
            token1: format!("{:?}", token1),
            status: PoolStatus::Active,
            blacklist_reason: None,
            reason_counts: HashMap::new(),
            failed_simulations: 0,
            successful_simulations: 0,
            average_slippage_bps: 0.0,
            max_slippage_bps: 0,
            average_gas_used: 0,
            estimated_liquidity_usd: 0.0,
            last_profitable_ts: None,
            first_blacklisted_ts: None,
            last_blacklisted_ts: None,
            last_reevaluation_ts: None,
            next_reevaluation_ts: None,
            current_cooldown_secs: 0,
            reevaluation_count: 0,
            probation_successes: 0,
            total_profit_wei: 0,
            total_loss_wei: 0,
            risk_score: 0,
        }
    }

    pub fn calculate_risk_score(&mut self) {
        let mut score: u32 = 0;
        let total_sims = self.failed_simulations + self.successful_simulations;
        if total_sims > 0 {
            let fail_ratio = self.failed_simulations as f64 / total_sims as f64;
            score += (fail_ratio * 30.0) as u32;
        }
        if self.average_slippage_bps > 50.0 {
            score += ((self.average_slippage_bps - 50.0) / 10.0).min(20.0) as u32;
        }
        if let Some(reason) = &self.blacklist_reason {
            score += reason.severity() as u32 * 3;
        }
        if self.reevaluation_count > 0 && self.status == PoolStatus::Blacklisted {
            score += (self.reevaluation_count * 2).min(20);
        }
        if self.estimated_liquidity_usd < 50_000.0 {
            score += 10;
        }
        self.risk_score = score.min(100) as u8;
    }

    pub fn is_permanently_unhealthy(&self) -> bool {
        self.status == PoolStatus::PermanentlyBlacklisted ||
        (self.failed_simulations >= 10 && self.successful_simulations == 0) ||
        self.risk_score >= 80
    }

    pub fn is_temporarily_unhealthy(&self) -> bool {
        self.status == PoolStatus::Blacklisted && !self.is_permanently_unhealthy()
    }
}

// ============================================================================
// PERSISTENCE FORMAT
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistenceData {
    pub schema_version: u32,
    pub last_saved_ts: u64,
    pub pools: HashMap<String, PoolStatistics>,
    pub global_stats: GlobalStats,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GlobalStats {
    pub total_pools_tracked: u64,
    pub total_blacklisted: u64,
    pub total_permanently_blacklisted: u64,
    pub total_on_probation: u64,
    pub total_recovered: u64,
    pub total_failed_simulations: u64,
    pub total_successful_simulations: u64,
}

impl PersistenceData {
    pub fn new() -> Self {
        Self {
            schema_version: 1,
            last_saved_ts: current_timestamp(),
            pools: HashMap::new(),
            global_stats: GlobalStats::default(),
        }
    }
}

// ============================================================================
// POOL RISK MANAGER
// ============================================================================

pub struct PoolRiskManager {
    config: RiskConfig,
    stats: Arc<DashMap<Address, PoolStatistics>>,
    persistence: Arc<RwLock<PersistenceData>>,
    last_save: Arc<RwLock<Instant>>,
    #[allow(dead_code)]
    start_time: Instant,
}

impl PoolRiskManager {
    pub fn new(config: RiskConfig) -> Self {
        let manager = Self {
            config: config.clone(),
            stats: Arc::new(DashMap::new()),
            persistence: Arc::new(RwLock::new(PersistenceData::new())),
            last_save: Arc::new(RwLock::new(Instant::now())),
            start_time: Instant::now(),
        };
        manager.load_from_disk();
        manager
    }

    fn load_from_disk(&self) {
        let path = &self.config.persistence_path;
        if !path.exists() {
            info!(" No persisted blacklist found at {:?}, starting fresh", path);
            return;
        }

        match fs::read_to_string(path) {
            Ok(content) => {
                match serde_json::from_str::<PersistenceData>(&content) {
                    Ok(data) => {
                        if data.schema_version > 1 {
                            warn!("Blacklist schema version {} is newer than supported (1)", data.schema_version);
                        }
                        let mut loaded = 0;
                        for (addr_str, stats) in &data.pools {
                            if let Ok(addr) = addr_str.parse::<Address>() {
                                let mut stats_clone = stats.clone();
                                if stats_clone.status == PoolStatus::Blacklisted {
                                    if let Some(last_bl_ts) = stats_clone.last_blacklisted_ts {
                                        let current_ts = current_timestamp();
                                        let elapsed = current_ts.saturating_sub(last_bl_ts);
                                        if elapsed < stats_clone.current_cooldown_secs {
                                            stats_clone.next_reevaluation_ts = Some(last_bl_ts + stats_clone.current_cooldown_secs);
                                        } else {
                                            stats_clone.next_reevaluation_ts = Some(current_ts);
                                        }
                                    }
                                }
                                self.stats.insert(addr, stats_clone);
                                loaded += 1;
                            }
                        }
                        info!(" Loaded {} blacklisted pools from disk", loaded);
                    }
                    Err(e) => warn!("Failed to parse blacklist data: {}", e),
                }
            }
            Err(e) => warn!("Failed to read blacklist file: {}", e),
        }
    }

    pub async fn save_to_disk(&self) -> Result<(), String> {
        let path = &self.config.persistence_path;
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent).map_err(|e| format!("Failed to create directory: {}", e))?;
            }
        }

        let mut pools_map = HashMap::new();
        for entry in self.stats.iter() {
            pools_map.insert(entry.key().to_string(), entry.value().clone());
        }

        let global_stats = self.calculate_global_stats();
        let data = PersistenceData {
            schema_version: 1,
            last_saved_ts: current_timestamp(),
            pools: pools_map,
            global_stats,
        };

        let json = serde_json::to_string_pretty(&data).map_err(|e| format!("Failed to serialize: {}", e))?;
        let temp_path = path.with_extension("json.tmp");
        fs::write(&temp_path, &json).map_err(|e| format!("Failed to write temp file: {}", e))?;
        fs::rename(&temp_path, path).map_err(|e| format!("Failed to rename temp file: {}", e))?;

        *self.last_save.write().await = Instant::now();
        debug!(" Saved {} pools to blacklist file", data.pools.len());
        Ok(())
    }

    pub async fn maybe_auto_save(&self) {
        let last = *self.last_save.read().await;
        if last.elapsed() > Duration::from_secs(self.config.auto_save_interval_secs) {
            if let Err(e) = self.save_to_disk().await {
                warn!("Auto-save failed: {}", e);
            }
        }
    }

    fn calculate_global_stats(&self) -> GlobalStats {
        let mut stats = GlobalStats::default();
        for entry in self.stats.iter() {
            let pool = entry.value();
            stats.total_pools_tracked += 1;
            stats.total_failed_simulations += pool.failed_simulations as u64;
            stats.total_successful_simulations += pool.successful_simulations as u64;
            match pool.status {
                PoolStatus::Blacklisted => stats.total_blacklisted += 1,
                PoolStatus::PermanentlyBlacklisted => stats.total_permanently_blacklisted += 1,
                PoolStatus::Probation => stats.total_on_probation += 1,
                PoolStatus::Active => {
                    if pool.first_blacklisted_ts.is_some() {
                        stats.total_recovered += 1;
                    }
                }
            }
        }
        stats
    }

    pub fn record_failure(
        &self,
        pool_address: Address,
        dex_name: &str,
        token0: Address,
        token1: Address,
        token_pair: &str,
        reason: BlacklistReason,
        slippage_bps: Option<u32>,
        gas_used: Option<u64>,
    ) {
        let mut stats = self.stats.entry(pool_address).or_insert_with(|| {
            PoolStatistics::new(pool_address, dex_name, token0, token1, token_pair)
        });

        let current_ts = current_timestamp();
        stats.failed_simulations += 1;

        let reason_key = reason.as_str().to_string();
        *stats.reason_counts.entry(reason_key).or_insert(0) += 1;

        if let Some(slippage) = slippage_bps {
            let total_sims = stats.failed_simulations + stats.successful_simulations;
            stats.average_slippage_bps = 
                (stats.average_slippage_bps * (total_sims - 1) as f64 + slippage as f64) / total_sims as f64;
            stats.max_slippage_bps = stats.max_slippage_bps.max(slippage);
        }

        if let Some(gas) = gas_used {
            let total_sims = stats.failed_simulations + stats.successful_simulations;
            stats.average_gas_used = 
                (stats.average_gas_used * (total_sims - 1) as u64 + gas) / total_sims as u64;
        }

        let should_blacklist = stats.failed_simulations >= 3 && stats.status == PoolStatus::Active;
        let should_permanent = stats.failed_simulations >= self.config.permanent_blacklist_threshold;

        if should_permanent && stats.status != PoolStatus::PermanentlyBlacklisted {
            stats.status = PoolStatus::PermanentlyBlacklisted;
            stats.blacklist_reason = Some(reason);
            stats.last_blacklisted_ts = Some(current_ts);
            warn!(" Pool {} permanently blacklisted after {} failures", pool_address, stats.failed_simulations);
        } else if should_blacklist && stats.status == PoolStatus::Active {
            stats.status = PoolStatus::Blacklisted;
            stats.blacklist_reason = Some(reason);
            if stats.first_blacklisted_ts.is_none() {
                stats.first_blacklisted_ts = Some(current_ts);
            }
            stats.last_blacklisted_ts = Some(current_ts);
            stats.current_cooldown_secs = self.config.min_cooldown_secs;
            stats.next_reevaluation_ts = Some(current_ts + stats.current_cooldown_secs);
            info!(" Pool {} blacklisted: {:?} (re-eval in {} mins)", 
                pool_address, stats.blacklist_reason, stats.current_cooldown_secs / 60);
        } else if stats.status == PoolStatus::Probation {
            stats.status = PoolStatus::Blacklisted;
            stats.probation_successes = 0;
            stats.current_cooldown_secs = (stats.current_cooldown_secs as f64 * self.config.backoff_multiplier) as u64;
            stats.current_cooldown_secs = stats.current_cooldown_secs.min(self.config.max_cooldown_secs);
            stats.next_reevaluation_ts = Some(current_ts + stats.current_cooldown_secs);
            stats.last_blacklisted_ts = Some(current_ts);
            warn!(" Pool {} returned to blacklist from probation", pool_address);
        }

        stats.calculate_risk_score();
    }

    pub fn record_success(
        &self,
        pool_address: Address,
        dex_name: &str,
        token0: Address,
        token1: Address,
        token_pair: &str,
        profit_wei: u128,
        slippage_bps: Option<u32>,
        gas_used: Option<u64>,
    ) {
        let mut stats = self.stats.entry(pool_address).or_insert_with(|| {
            PoolStatistics::new(pool_address, dex_name, token0, token1, token_pair)
        });

        let current_ts = current_timestamp();
        stats.successful_simulations += 1;
        stats.total_profit_wei += profit_wei;
        stats.last_profitable_ts = Some(current_ts);

        if let Some(slippage) = slippage_bps {
            let total_sims = stats.failed_simulations + stats.successful_simulations;
            stats.average_slippage_bps = 
                (stats.average_slippage_bps * (total_sims - 1) as f64 + slippage as f64) / total_sims as f64;
        }

        if let Some(gas) = gas_used {
            let total_sims = stats.failed_simulations + stats.successful_simulations;
            stats.average_gas_used = 
                (stats.average_gas_used * (total_sims - 1) as u64 + gas) / total_sims as u64;
        }

        if stats.status == PoolStatus::Probation {
            stats.probation_successes += 1;
            if stats.probation_successes >= self.config.probation_success_threshold {
                stats.status = PoolStatus::Active;
                stats.probation_successes = 0;
                stats.current_cooldown_secs = 0;
                stats.next_reevaluation_ts = None;
                info!(" Pool {} graduated from probation to active", pool_address);
            } else {
                debug!(" Pool {} probation progress: {}/{}", 
                    pool_address, stats.probation_successes, self.config.probation_success_threshold);
            }
        }

        stats.calculate_risk_score();
    }

    pub fn update_liquidity(&self, pool_address: Address, liquidity_usd: f64) {
        if let Some(mut stats) = self.stats.get_mut(&pool_address) {
            stats.estimated_liquidity_usd = liquidity_usd;
        }
    }

    pub fn should_reevaluate(&self, pool_address: &Address) -> bool {
        if let Some(stats) = self.stats.get(pool_address) {
            if stats.status == PoolStatus::PermanentlyBlacklisted {
                return false;
            }
            if stats.status != PoolStatus::Blacklisted {
                return false;
            }
            if let Some(next_ts) = stats.next_reevaluation_ts {
                return current_timestamp() >= next_ts;
            }
        }
        false
    }

    pub fn get_pools_for_reevaluation(&self) -> Vec<Address> {
        let current_ts = current_timestamp();
        let mut pools = Vec::new();
        for entry in self.stats.iter() {
            let stats = entry.value();
            if stats.status == PoolStatus::Blacklisted {
                if let Some(next_ts) = stats.next_reevaluation_ts {
                    if current_ts >= next_ts {
                        pools.push(*entry.key());
                    }
                }
            }
        }
        pools
    }

    pub fn reevaluate_pool(
        &self,
        pool_address: Address,
        current_liquidity_usd: f64,
        recent_slippage_bps: u32,
        recent_reverts: u32,
        oracle_deviation_bps: u32,
    ) -> bool {
        let mut stats = match self.stats.get_mut(&pool_address) {
            Some(s) => s,
            None => return false,
        };

        if stats.status != PoolStatus::Blacklisted {
            return stats.status == PoolStatus::Active || stats.status == PoolStatus::Probation;
        }

        let current_ts = current_timestamp();
        stats.last_reevaluation_ts = Some(current_ts);
        stats.reevaluation_count += 1;
        stats.estimated_liquidity_usd = current_liquidity_usd;

        let liquidity_ok = current_liquidity_usd >= self.config.min_liquidity_usd;
        let slippage_ok = recent_slippage_bps <= self.config.max_slippage_bps;
        let no_reverts = recent_reverts == 0;
        let oracle_ok = oracle_deviation_bps <= self.config.max_oracle_deviation_bps;

        if liquidity_ok && slippage_ok && no_reverts && oracle_ok {
            stats.status = PoolStatus::Probation;
            stats.probation_successes = 0;
            info!(" Pool {} entering probation after re-evaluation", pool_address);
            return true;
        }

        stats.current_cooldown_secs = (stats.current_cooldown_secs as f64 * self.config.backoff_multiplier) as u64;
        stats.current_cooldown_secs = stats.current_cooldown_secs.min(self.config.max_cooldown_secs);
        stats.next_reevaluation_ts = Some(current_ts + stats.current_cooldown_secs);

        debug!(" Pool {} failed re-evaluation, next in {} mins",
            pool_address, stats.current_cooldown_secs / 60);
        false
    }

    pub fn is_blacklisted(&self, pool_address: &Address) -> bool {
        if let Some(stats) = self.stats.get(pool_address) {
            matches!(stats.status, PoolStatus::Blacklisted | PoolStatus::PermanentlyBlacklisted)
        } else {
            false
        }
    }

    pub fn can_use_pool(&self, pool_address: &Address) -> bool {
        if let Some(stats) = self.stats.get(pool_address) {
            matches!(stats.status, PoolStatus::Active | PoolStatus::Probation)
        } else {
            true
        }
    }

    pub fn is_on_probation(&self, pool_address: &Address) -> bool {
        if let Some(stats) = self.stats.get(pool_address) {
            stats.status == PoolStatus::Probation
        } else {
            false
        }
    }

    pub fn get_stats(&self, pool_address: &Address) -> Option<PoolStatistics> {
        self.stats.get(pool_address).map(|s| s.clone())
    }

    pub fn get_all_stats_by_risk(&self) -> Vec<PoolStatistics> {
        let mut stats: Vec<PoolStatistics> = self.stats.iter().map(|e| e.value().clone()).collect();
        stats.sort_by(|a, b| b.risk_score.cmp(&a.risk_score));
        stats
    }

    pub fn get_permanently_unhealthy(&self) -> Vec<PoolStatistics> {
        self.stats.iter().filter(|e| e.value().is_permanently_unhealthy()).map(|e| e.value().clone()).collect()
    }

    pub fn get_temporarily_unhealthy(&self) -> Vec<PoolStatistics> {
        self.stats.iter().filter(|e| e.value().is_temporarily_unhealthy()).map(|e| e.value().clone()).collect()
    }

    pub fn get_summary(&self) -> GlobalStats {
        self.calculate_global_stats()
    }

    pub fn blacklist_count(&self) -> usize {
        self.stats.iter().filter(|e| matches!(e.value().status, PoolStatus::Blacklisted | PoolStatus::PermanentlyBlacklisted)).count()
    }
}

fn current_timestamp() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

pub type SharedPoolRiskManager = Arc<PoolRiskManager>;

pub fn create_pool_risk_manager(config: Option<RiskConfig>) -> SharedPoolRiskManager {
    Arc::new(PoolRiskManager::new(config.unwrap_or_default()))
}
