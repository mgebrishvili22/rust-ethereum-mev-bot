use alloy::primitives::{address, Address, U256};
use alloy::providers::RootProvider;
use alloy::transports::http::{Client, Http};
use alloy::sol;
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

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
        function token0() external view returns (address);
        function token1() external view returns (address);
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
        function decimals() external view returns (uint8);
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
    last_update_block: u64,
    last_update_timestamp: u64,
}

/// Production-grade USD oracle with multi-source redundancy
pub struct UsdOracle {
    weth_usd: Arc<RwLock<PriceData>>,
    atomic_eth_price: AtomicU64, // Scaled by 100 for precision
    atomic_eth_price_updated_at: AtomicU64,
    token_prices: Arc<RwLock<HashMap<Address, PriceData>>>,
    provider: Option<Arc<RootProvider>>,
}

impl UsdOracle {
    pub fn new() -> Self {
        Self {
            weth_usd: Arc::new(RwLock::new(PriceData {
                price: 0.0,
                last_update_block: 0,
                last_update_timestamp: 0,
            })),
            atomic_eth_price: AtomicU64::new(0),
            atomic_eth_price_updated_at: AtomicU64::new(0),
            token_prices: Arc::new(RwLock::new(HashMap::new())),
            provider: None,
        }
    }

    pub fn with_provider(mut self, provider: Arc<RootProvider>) -> Self {
        self.provider = Some(provider);
        self
    }

    pub fn get_eth_price_usd(&self) -> f64 {
        let updated_at = self.atomic_eth_price_updated_at.load(Ordering::Relaxed);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let max_age_secs = std::env::var("ETH_USD_MAX_AGE_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(3_600)
            .clamp(60, 7_200);
        if updated_at == 0 || now.saturating_sub(updated_at) > max_age_secs {
            return 0.0;
        }
        self.atomic_eth_price.load(Ordering::Relaxed) as f64 / 100.0
    }

    pub async fn seed_from_onchain(&self, block_number: u64) -> Result<()> {
        let provider = match &self.provider {
            Some(p) => p,
            None => return Err(anyhow!("USD oracle provider is not configured")),
        };

        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();

        match self.read_chainlink_price(provider).await {
            Ok(price) => {
                self.update_weth_price(price, block_number, timestamp).await?;
                info!("[USD-ORACLE] source=Chainlink ETH/USD={:.2}", price);
                return Ok(());
            }
            Err(error) => debug!("[USD-ORACLE] Chainlink rejected; checking redundant pool fallback: {}", error),
        }

        let usdt_price = self
            .read_v3_weth_stable_price(provider, WETH_USDT_POOL, USDT, 6)
            .await
            .ok();
        let usdc_price = self
            .read_v3_weth_stable_price(provider, WETH_USDC_POOL, USDC, 6)
            .await
            .ok();
        let (price, disagreement_bps) = match (usdt_price, usdc_price) {
            (Some(usdt), Some(usdc)) if usdt.is_finite() && usdc.is_finite() && usdt > 0.0 && usdc > 0.0 => {
                let mid = (usdt + usdc) / 2.0;
                let disagreement_bps = ((usdt - usdc).abs() / mid * 10_000.0).round() as u64;
                let max_disagreement_bps = std::env::var("ETH_USD_SPOT_MAX_DISAGREEMENT_BPS")
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(200)
                    .clamp(50, 1_000);
                if disagreement_bps > max_disagreement_bps {
                    return Err(anyhow!(
                        "Chainlink unavailable and WETH/stable spot sources disagree: USDT={:.2} USDC={:.2} disagreement={}bps limit={}bps",
                        usdt, usdc, disagreement_bps, max_disagreement_bps
                    ));
                }
                (mid, disagreement_bps)
            }
            _ => {
                return Err(anyhow!(
                    "Chainlink unavailable and both WETH/USDT and WETH/USDC spot sources are required for fallback"
                ));
            }
        };

        self.update_weth_price(price, block_number, timestamp).await?;
        warn!("[USD-ORACLE] source=dual_v3_spot ETH/USD={:.2} disagreement={}bps", price, disagreement_bps);
        Ok(())
    }

    async fn read_v3_weth_stable_price(
        &self,
        provider: &Arc<RootProvider>,
        pool_address: Address,
        stable_token: Address,
        stable_decimals: u8,
    ) -> Result<f64> {
        let pool = IUniswapV3Pool::new(pool_address, provider);
        let token0 = pool.token0().call().await?;
        let token1 = pool.token1().call().await?;
        let IUniswapV3Pool::slot0Return { sqrtPriceX96, .. } = pool.slot0().call().await?;
        let sqrt_price_u256 = U256::from(sqrtPriceX96);
        weth_usd_from_v3_price(
            sqrt_price_u256,
            token0,
            token1,
            stable_token,
            stable_decimals,
        )
    }

    async fn read_chainlink_price(&self, provider: &Arc<RootProvider>) -> Result<f64> {
        let oracle = IChainlinkAggregator::new(CHAINLINK_ETHUSD, provider);
        let decimals = oracle.decimals().call().await?;
        if decimals == 0 || decimals > 18 {
            return Err(anyhow!("unsupported Chainlink ETH/USD decimals: {}", decimals));
        }
        let IChainlinkAggregator::latestRoundDataReturn { answer, updatedAt, .. } =
            oracle.latestRoundData().call().await?;
        let answer = i128::try_from(answer)
            .map_err(|_| anyhow!("Chainlink ETH/USD answer does not fit a signed integer"))?;
        if answer <= 0 {
            return Err(anyhow!("Chainlink ETH/USD answer is not positive: {}", answer));
        }

        let updated_at = u64::try_from(updatedAt)
            .map_err(|_| anyhow!("Chainlink ETH/USD timestamp does not fit u64"))?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let max_age_secs = std::env::var("CHAINLINK_ETH_USD_MAX_AGE_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(3_600)
            .clamp(60, 86_400);
        let age_secs = now.checked_sub(updated_at)
            .ok_or_else(|| anyhow!("Chainlink ETH/USD timestamp is in the future"))?;
        if updated_at == 0 || age_secs > max_age_secs {
            return Err(anyhow!(
                "Chainlink ETH/USD answer is stale: age={}s limit={}s",
                age_secs, max_age_secs
            ));
        }

        let price = answer as f64 / 10_f64.powi(decimals as i32);
        if !price.is_finite() || !(0.01..=1_000_000.0).contains(&price) {
            return Err(anyhow!("invalid Chainlink ETH/USD price: {}", price));
        }
        Ok(price)
    }

    async fn update_weth_price(&self, price: f64, block: u64, timestamp: u64) -> Result<()> {
        if !price.is_finite() || !(0.01..=1_000_000.0).contains(&price) {
            return Err(anyhow!("refusing implausible ETH/USD price={}", price));
        }
        let mut data = self.weth_usd.write().await;
        *data = PriceData { price, last_update_block: block, last_update_timestamp: timestamp };
        self.atomic_eth_price.store((price * 100.0) as u64, Ordering::Relaxed);
        self.atomic_eth_price_updated_at.store(timestamp, Ordering::Relaxed);
        Ok(())
    }

    pub async fn weth_usd(&self) -> Option<f64> {
        if self.get_eth_price_usd() <= 0.0 {
            return None;
        }
        let data = self.weth_usd.read().await;
        if data.price <= 0.0 { return None; }
        Some(data.price)
    }

}

fn sqrt_price_to_price(sqrt_price_x96: U256, decimals0: u8, decimals1: u8) -> Result<f64> {
    let sqrt = u128::try_from(sqrt_price_x96)
        .map_err(|_| anyhow::anyhow!("sqrtPriceX96 exceeds supported u128 range"))? as f64;
    if sqrt == 0.0 { return Err(anyhow::anyhow!("sqrtPriceX96 is zero")); }
    let q96 = 2_f64.powi(96);
    let price_raw = (sqrt / q96).powi(2);
    // token1/token0 in human units = raw_ratio * 10^(decimals0 - decimals1)
    let decimal_adjust = 10_f64.powi(decimals0 as i32 - decimals1 as i32);
    Ok(price_raw * decimal_adjust)
}

fn weth_usd_from_v3_price(
    sqrt_price_x96: U256,
    token0: Address,
    token1: Address,
    stable_token: Address,
    stable_decimals: u8,
) -> Result<f64> {
    let (decimals0, decimals1) = match (token0 == WETH, token1 == WETH, token0 == stable_token, token1 == stable_token) {
        (true, false, false, true) => (18u8, stable_decimals),
        (false, true, true, false) => (stable_decimals, 18u8),
        _ => {
            return Err(anyhow::anyhow!(
                "pool tokens do not match expected WETH/stable pair token0={} token1={} stable={}",
                token0,
                token1,
                stable_token
            ));
        }
    };

    let price_token1_per_token0 = sqrt_price_to_price(sqrt_price_x96, decimals0, decimals1)?;
    if !price_token1_per_token0.is_finite() || price_token1_per_token0 <= 0.0 {
        return Err(anyhow::anyhow!("invalid token1/token0 price {}", price_token1_per_token0));
    }

    let weth_usd = if token0 == WETH && token1 == stable_token {
        // token1/token0 = stable per WETH
        price_token1_per_token0
    } else {
        // token1/token0 = WETH per stable; invert to stable per WETH
        1.0 / price_token1_per_token0
    };

    if !weth_usd.is_finite() || weth_usd <= 0.0 {
        return Err(anyhow::anyhow!("invalid normalized WETH/USD {}", weth_usd));
    }
    Ok(weth_usd)
}
