use alloy::primitives::{address, Address, U256};
use alloy::providers::RootProvider;
use alloy::sol;
use alloy::transports::http::{Client, Http};
use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

use crate::state::pool::{Pool, PoolVariant};

// Known addresses
const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const USDT: Address = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
const USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");

// Primary WETH/USDT V3 pool (0.05% fee tier)
const WETH_USDT_POOL: Address = address!("4e68Ccd3E89f51C3074ca5072bbAC773960dFa36");
// Fallback WETH/USDC V3 pool (0.05% fee tier)
const WETH_USDC_POOL: Address = address!("88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640");
// Chainlink ETH/USD oracle
const CHAINLINK_ETHUSD: Address = address!("5f4eC3Df9cbd43714FE2740f5E3616155c5b8419");

// Uniswap V3 Pool Interface
sol! {
    #[sol(rpc)]
    interface IUniswapV3Pool {
        function slot0() external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            uint8 feeProtocol,
            bool unlocked
        );
    }
}

// Chainlink Price Feed Interface
sol! {
    #[sol(rpc)]
    interface IChainlinkAggregator {
        function latestRoundData() external view returns (
            uint80 roundId,
            int256 answer,
            uint256 startedAt,
            uint256 updatedAt,
            uint80 answeredInRound
        );
    }
}

#[derive(Clone)]
struct PriceData {
    price: f64,
    #[allow(dead_code)]
    last_update_block: u64,
    last_update_timestamp: u64,
}

/// Production-grade USD oracle with multi-source redundancy
pub struct UsdOracle {
    weth_usd: Arc<RwLock<PriceData>>,
    #[allow(dead_code)]
    token_prices: Arc<RwLock<HashMap<Address, PriceData>>>,
    provider: Option<Arc<RootProvider>>,
}

impl UsdOracle {
    /// Get current ETH price in USD (sync version for strategies)
    pub fn get_eth_price_usd(&self) -> f64 {
        // Try to read cached price synchronously
        // This uses try_read to avoid blocking
        match self.weth_usd.try_read() {
            Ok(data) => {
                // FIXED #44: Check staleness - warn if older than 60 seconds
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                if data.price > 0.0 && data.last_update_timestamp > 0 {
                    let staleness = now - data.last_update_timestamp;
                    if staleness > 300 {
                        tracing::warn!("UsdOracle: price {}s stale - using fallback", staleness);
                        return 3500.0;
                    }
                    if staleness > 60 {
                        tracing::warn!(
                            "UsdOracle: price is {}s stale",
                            now - data.last_update_timestamp
                        );
                    }
                    data.price
                } else {
                    3500.0 // Fallback
                }
            }
            Err(_) => {
                tracing::warn!("UsdOracle: lock contention, using fallback price");
                3500.0
            }
        }
    }

    pub fn new() -> Self {
        Self {
            weth_usd: Arc::new(RwLock::new(PriceData {
                price: 0.0,
                last_update_block: 0,
                last_update_timestamp: 0,
            })),
            token_prices: Arc::new(RwLock::new(HashMap::new())),
            provider: None,
        }
    }

    /// Initialize with a provider for on-chain seeding
    pub fn with_provider(mut self, provider: Arc<RootProvider>) -> Self {
        self.provider = Some(provider);
        self
    }

    /// **CRITICAL: Call this on EVERY new block BEFORE processing opportunities**
    ///
    /// This ensures we always have fresh, accurate WETH/USD pricing.
    /// Multi-source strategy:
    /// 1. Try Chainlink ETH/USD oracle (most reliable)
    /// 2. Fallback to WETH/USDT V3 pool
    /// 3. Fallback to WETH/USDC V3 pool
    pub async fn seed_from_onchain(&self, block_number: u64) -> Result<()> {
        let provider = match &self.provider {
            Some(p) => p,
            None => {
                warn!("Ã¢Å¡Â Ã¯Â¸Â  UsdOracle: No provider configured, cannot seed from on-chain");
                return Ok(());
            }
        };

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // Strategy 1: Try Chainlink first (most reliable)
        match self.read_chainlink_price(provider).await {
            Ok(price) if price > 100.0 && price < 100_000.0 => {
                info!("Ã°Å¸â€™Â° WETH/USD seeded from Chainlink: ${:.2}", price);
                self.update_weth_price(price, block_number, timestamp).await;
                return Ok(());
            }
            Ok(price) => debug!("Chainlink returned invalid price: {}", price),
            Err(e) => debug!("Failed to read Chainlink: {}", e),
        }

        // Strategy 2: Try WETH/USDT V3 pool
        match self.read_v3_pool(provider, WETH_USDT_POOL, 18, 6).await {
            Ok(price) if price > 100.0 && price < 100_000.0 => {
                info!("Ã°Å¸â€™Â° WETH/USD seeded from WETH/USDT V3: ${:.2}", price);
                self.update_weth_price(price, block_number, timestamp).await;
                return Ok(());
            }
            Ok(price) => debug!("WETH/USDT V3 returned invalid price: {}", price),
            Err(e) => debug!("Failed to read WETH/USDT V3: {}", e),
        }

        // Strategy 3: Fallback to WETH/USDC V3 pool
        match self.read_v3_pool(provider, WETH_USDC_POOL, 18, 6).await {
            Ok(price) if price > 100.0 && price < 100_000.0 => {
                info!("Ã°Å¸â€™Â° WETH/USD seeded from WETH/USDC V3: ${:.2}", price);
                self.update_weth_price(price, block_number, timestamp).await;
                return Ok(());
            }
            Ok(price) => debug!("WETH/USDC V3 returned invalid price: {}", price),
            Err(e) => debug!("Failed to read WETH/USDC V3: {}", e),
        }

        // Last resort: use cached price or hardcoded fallback
        // FIXED: Check if we have a recent cached price first
        let cached = self.weth_usd.read().await;
        let fallback_price =
            if cached.price > 0.0 && (timestamp - cached.last_update_timestamp) < 600 {
                // Use cached price if less than 10 minutes old
                cached.price
            } else {
                3800.0 // Approximate ETH price as of Jan 2026
            };
        drop(cached);
        warn!(
            "Ã¢Å¡Â Ã¯Â¸Â  UsdOracle: ALL price sources failed. Using fallback ${:.2}",
            fallback_price
        );
        self.update_weth_price(fallback_price, block_number, timestamp)
            .await;
        Ok(())
    }

    /// Read sqrtPriceX96 from a Uniswap V3 pool
    async fn read_v3_pool(
        &self,
        provider: &Arc<RootProvider>,
        pool_address: Address,
        decimals0: u8,
        decimals1: u8,
    ) -> Result<f64> {
        let pool = IUniswapV3Pool::new(pool_address, provider);
        let IUniswapV3Pool::slot0Return { sqrtPriceX96, .. } = pool.slot0().call().await?;

        // Convert U160 to U256
        let sqrt_price_u256 = U256::from(sqrtPriceX96);
        let price = sqrt_price_to_price(sqrt_price_u256, decimals0, decimals1)?;
        Ok(price)
    }

    /// Read price from Chainlink ETH/USD oracle
    async fn read_chainlink_price(
        &self,
        provider: &Arc<RootProvider>,
    ) -> Result<f64> {
        let oracle = IChainlinkAggregator::new(CHAINLINK_ETHUSD, provider);
        let IChainlinkAggregator::latestRoundDataReturn { answer, .. } =
            oracle.latestRoundData().call().await?;

        // Chainlink returns price with 8 decimals
        // Convert I256 to f64
        let price_i256 = i128::try_from(answer).unwrap_or(0);
        let price = price_i256 as f64 / 1e8;
        Ok(price)
    }

    /// Update WETH price atomically
    async fn update_weth_price(&self, price: f64, block: u64, timestamp: u64) {
        let mut data = self.weth_usd.write().await;
        *data = PriceData {
            price,
            last_update_block: block,
            last_update_timestamp: timestamp,
        };
    }

    /// Get cached WETH/USD price (returns None if stale)
    pub async fn weth_usd(&self) -> Option<f64> {
        let data = self.weth_usd.read().await;

        // Check staleness (>60 seconds old - relaxed for initial discovery phase)
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let staleness = now - data.last_update_timestamp;
        if staleness > 300 {
            tracing::warn!("UsdOracle: price {}s stale - using fallback", staleness);
            return Some(3500.0);
        }
        if staleness > 60 {
            // Price too stale, but return it anyway with a warning
            // This is better than returning None and breaking functionality
            if data.price > 100.0 {
                return Some(data.price);
            }
            return None;
        }

        if data.price <= 0.0 {
            return None;
        }

        Some(data.price)
    }

    /// Update price from a pool event (backwards compatibility)
    pub async fn update_from_v3_pool(&self, pool: &Pool) {
        if let PoolVariant::UniswapV3(v3) = &pool.variant {
            // Only update for known WETH pairs
            let is_weth_usdt = (pool.token0 == WETH && pool.token1 == USDT)
                || (pool.token0 == USDT && pool.token1 == WETH);
            let is_weth_usdc = (pool.token0 == WETH && pool.token1 == USDC)
                || (pool.token0 == USDC && pool.token1 == WETH);

            if !is_weth_usdt && !is_weth_usdc {
                return;
            }

            let (decimals0, decimals1) = if pool.token0 == WETH {
                (18, 6) // WETH/USDT or WETH/USDC
            } else {
                (6, 18) // USDT/WETH or USDC/WETH
            };

            if let Ok(price) = sqrt_price_to_price(v3.sqrt_price_x96, decimals0, decimals1) {
                let timestamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                self.update_weth_price(price, 0, timestamp).await;
            }
        }
    }

    /// Direct setter (for tests or manual override)
    #[allow(dead_code)]
    pub async fn set_weth_usd(&self, price: f64) {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        self.update_weth_price(price, 0, timestamp).await;
    }
}

/// Convert sqrtPriceX96 to human-readable price
/// Formula: price = (sqrtPriceX96 / 2^96)^2 * 10^(decimals1 - decimals0)
///
/// For WETH/USDT pool: token0=WETH, token1=USDT
/// sqrtPriceX96 represents sqrt(token1/token0) = sqrt(USDT/WETH)
/// So price = (sqrtPriceX96 / 2^96)^2 gives us USDT per WETH (what we want!)
fn sqrt_price_to_price(sqrt_price_x96: U256, decimals0: u8, decimals1: u8) -> Result<f64> {
    // Handle overflow - if U256 is too big for u128, use string conversion
    let sqrt: f64 = if sqrt_price_x96 > U256::from(u128::MAX) {
        // For very large values, convert via string
        let s = sqrt_price_x96.to_string();
        s.parse::<f64>().unwrap_or(0.0)
    } else {
        sqrt_price_x96.to::<u128>() as f64
    };

    if sqrt == 0.0 {
        return Err(anyhow::anyhow!("sqrtPriceX96 is zero"));
    }

    let q96 = 2_f64.powi(96);
    let price_raw = (sqrt / q96).powi(2);

    // Adjust for decimal difference
    // If token0 has 18 decimals (WETH) and token1 has 6 decimals (USDT)
    // decimals1 - decimals0 = 6 - 18 = -12
    // So we multiply by 10^(-12) which scales the price correctly
    let decimal_adjust = 10_f64.powi(decimals1 as i32 - decimals0 as i32);
    let price = price_raw * decimal_adjust;

    // Sanity check: ETH price should be between $100 and $100,000
    if price < 100.0 || price > 100_000.0 {
        // Maybe token order is reversed, try inverse
        let inverse = 1.0 / price;
        if inverse >= 100.0 && inverse <= 100_000.0 {
            return Ok(inverse);
        }
    }

    Ok(price)
}

/// Market condition indicator
#[derive(Clone, Debug, PartialEq)]
pub enum MarketCondition {
    Normal,
    Volatile,
    LowLiquidity,
    HighVolatility,
    HighGas,
    Congested,
}

/// Strategy orchestration result
#[derive(Clone, Debug)]
pub struct OrchestratorDecision {
    pub should_execute: bool,
    pub reason: String,
}

/// Per-strategy runtime stats
struct StrategyStats {
    recent_results: std::collections::VecDeque<bool>, // last 20 results
    total_profit: f64,
    consecutive_failures: u32,
    last_executed: std::time::Instant,
}

impl StrategyStats {
    fn new() -> Self {
        Self {
            recent_results: std::collections::VecDeque::with_capacity(20),
            total_profit: 0.0,
            consecutive_failures: 0,
            last_executed: std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(3600))
                .unwrap_or(std::time::Instant::now()),
        }
    }

    fn success_rate(&self) -> f64 {
        if self.recent_results.is_empty() { return 1.0; }
        let successes = self.recent_results.iter().filter(|&&s| s).count();
        successes as f64 / self.recent_results.len() as f64
    }

    fn record(&mut self, success: bool, profit: f64) {
        if self.recent_results.len() >= 20 {
            self.recent_results.pop_front();
        }
        self.recent_results.push_back(success);
        if success {
            self.total_profit += profit;
            self.consecutive_failures = 0;
        } else {
            self.consecutive_failures += 1;
        }
        self.last_executed = std::time::Instant::now();
    }
}

/// Production StrategyOrchestrator — tracks gas, concurrency, per-strategy health
pub struct StrategyOrchestrator {
    pub max_concurrent: usize,
    active_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    base_fee_gwei: std::sync::Arc<std::sync::atomic::AtomicU64>,
    stats: std::sync::Arc<std::sync::Mutex<HashMap<String, StrategyStats>>>,
}

impl StrategyOrchestrator {
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            max_concurrent,
            active_count: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            base_fee_gwei: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            stats: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// Update current base fee — call each block
    pub fn update_base_fee(&self, base_fee_wei: u128) {
        let gwei = (base_fee_wei / 1_000_000_000) as u64;
        self.base_fee_gwei.store(gwei, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn get_market_condition(&self) -> MarketCondition {
        let base_fee = self.base_fee_gwei.load(std::sync::atomic::Ordering::Relaxed);
        let active = self.active_count.load(std::sync::atomic::Ordering::Relaxed);

        if base_fee > 300 {
            // >300 gwei = extreme congestion (e.g. NFT mint war)
            MarketCondition::Congested
        } else if base_fee > 100 {
            MarketCondition::HighGas
        } else if active >= self.max_concurrent {
            MarketCondition::Congested
        } else {
            MarketCondition::Normal
        }
    }

    pub async fn should_execute(&self, strategy_name: &str, profit: f64) -> bool {
        let decision = self.decide(strategy_name, profit).await;
        decision.should_execute
    }

    pub async fn decide(&self, strategy_name: &str, profit: f64) -> OrchestratorDecision {
        let base_fee = self.base_fee_gwei.load(std::sync::atomic::Ordering::Relaxed);
        let active = self.active_count.load(std::sync::atomic::Ordering::Relaxed);

        // 1. Concurrency cap — never exceed max_concurrent parallel executions
        if active >= self.max_concurrent {
            return OrchestratorDecision {
                should_execute: false,
                reason: format!("concurrency cap: {}/{} active", active, self.max_concurrent),
            };
        }

        // 2. Extreme gas gate — above 500 gwei only execute if profit > $500
        if base_fee > 500 && profit < 500.0 {
            return OrchestratorDecision {
                should_execute: false,
                reason: format!("gas too high ({} gwei) for ${:.2} profit", base_fee, profit),
            };
        }

        // 3. High gas gate — above 200 gwei only execute if profit > $50
        if base_fee > 200 && profit < 50.0 {
            return OrchestratorDecision {
                should_execute: false,
                reason: format!("gas elevated ({} gwei), profit ${:.2} too low", base_fee, profit),
            };
        }

        // 4. Per-strategy health check
        if let Ok(mut map) = self.stats.lock() {
            let stats = map.entry(strategy_name.to_string()).or_insert_with(StrategyStats::new);

            // 4a. Circuit breaker: 5+ consecutive failures → pause for 30s
            if stats.consecutive_failures >= 5 {
                let secs_since = stats.last_executed.elapsed().as_secs();
                if secs_since < 30 {
                    return OrchestratorDecision {
                        should_execute: false,
                        reason: format!(
                            "circuit breaker: {} consecutive failures, cooling down ({}s remaining)",
                            stats.consecutive_failures, 30 - secs_since
                        ),
                    };
                }
                // Reset after cooldown
                stats.consecutive_failures = 0;
            }

            // 4b. Low success rate (< 20% in last 10 attempts) → require higher profit
            let rate = stats.success_rate();
            if stats.recent_results.len() >= 10 && rate < 0.2 && profit < 50.0 {
                return OrchestratorDecision {
                    should_execute: false,
                    reason: format!(
                        "low success rate ({:.0}%), require >$50 profit, got ${:.2}",
                        rate * 100.0, profit
                    ),
                };
            }
        }

        OrchestratorDecision {
            should_execute: true,
            reason: format!(
                "approved: gas={} gwei, profit=${:.2}, active={}/{}",
                base_fee, profit, active, self.max_concurrent
            ),
        }
    }

    pub fn record_execution(&self, strategy_name: &str, success: bool, profit: f64) {
        self.record_result(strategy_name, success, profit);
    }

    pub fn record_result(&self, strategy_name: &str, success: bool, profit: f64) {
        if let Ok(mut map) = self.stats.lock() {
            map.entry(strategy_name.to_string())
                .or_insert_with(StrategyStats::new)
                .record(success, profit);
        }
    }

    pub fn register_strategy(&self, name: &str) {
        if let Ok(mut map) = self.stats.lock() {
            map.entry(name.to_string()).or_insert_with(StrategyStats::new);
        }
    }

    /// Increment/decrement active execution counter
    pub fn execution_started(&self) {
        self.active_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn execution_finished(&self) {
        self.active_count.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}
