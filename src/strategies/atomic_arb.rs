//! Atomic Arbitrage Strategy — Multi-hop path finding across DEX types with simulation validation.
//!
//! Finds profitable N-hop cycles (3-4 hops) through heterogeneous DEX pools
//! (V2 + V3 + Balancer + Curve), validates via chained impact simulation,
//! and generates packed ExecutionPlan for on-chain execution.

use alloy::primitives::{Address, B256, Bytes, U256};
use async_trait::async_trait;
use anyhow::Result;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tracing::{debug, info};

use crate::collector::CollectorEvent;
use crate::opportunity_engine::SignalCategory;
use crate::executor::swap_encoder::build_non_v4_multihop_steps;
use crate::executor::balancer_fee::{BalancerFlashFeeCache, BalancerFlashFeeSnapshot};
use crate::pricing::fee_calculator::detect_dex_fee;
use crate::pricing::gas::GasOracle;
use crate::pricing::impact::compute_pool_impact;
use crate::pricing::oracle::UsdOracle;
use crate::state::pool::Pool;
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::types::{ExecutionPlan, GasCostUnit, Opportunity, PendingTransaction, PoolState, StrategyType};

/// Well-known hub token addresses
const WETH: &str = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";
const USDC: &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
const USDT: &str = "0xdAC17F958D2ee523a2206206994597C13D831ec7";
const DAI: &str  = "0x6B175474E89094C44Da98b954EedeAC495271d0F";
const WBTC: &str = "0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599";
const LINK: &str = "0x514910771AF9Ca656af840dff83E8264EcF986CA";
const UNI: &str = "0x1f9840a85d5aF5bf1D1762F925BDADdC4201F984";
const AAVE: &str = "0x7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DdAe9";
const MKR: &str = "0x9f8F72aA9304c8B593d555F12eF6589cC3A579A2";
const CRV: &str = "0xD533a949740bb3306d119CC777fa900bA034cd52";
const SNX: &str = "0xC011A72400E58ecD99Ee497CF89E3775d4bd732F";
const COMP: &str = "0xc00e94Cb662C3520282E6f5717214004A7f26888";
const LDO: &str = "0x5A98FcBEA516Cf06857215779Fd812CA3beF1B32";
const ARB: &str = "0xB50721BCf8d664c30412Cfbc6cf7a15145234ad1";
const OP: &str = "0x4200000000000000000000000000000000000042";
const MATIC: &str = "0x7D1AfA7B718fb893dB30A3aBc0Cfc608AaCfeBB0";
const PENDLE: &str = "0x808507121B80c02388fAd14726482e061B8da827";
const PEPE: &str = "0x6982508145454Ce325dDbE47a25d4ec3d2311933";
const SHIB: &str = "0x95aD61b0a150d79219dCF64E1E6Cc01f0B64C4cE";
const FRAX: &str = "0x853d955aCEf822Db058eb8505911ED77F175b99e";
const RPL: &str = "0xD33526068D116cE69F19A9ee46F0bd304F21A51f";
const WSTETH: &str = "0x7f39C581F595B53c5cb5BbD0b3f8dA6c935E2Ca0";
const STETH: &str = "0xae7ab96520DE3A18E5e111B5EaAb095312D7fE84";
const USDE: &str = "0x4c9EDD5852cd905f086C759E8383e09bff1E68B3";
const ENA: &str = "0x57e114B691Db790C35207b2e685D4A43181e6061";
const PAXG: &str = "0x45804880de22913dafe09f4980848ece6ecbaf78";
const GHO: &str = "0x40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f";
const PYUSD: &str = "0x6c3ea9036406852006290770bedfc107f1807c58";
const CRVUSD: &str = "0xf939E0A03FB0C5c4819D461D03c20054F657a8B8";
const EZETH: &str = "0xbf5495Efe5DB9b1ee8701630C0103A70234B9011";
const EETH: &str = "0x35fA164735182de50811E8e2E824cB99b93c522f";
const CBETH: &str = "0xBe9895146f7AF43049ca1c1AE358B0541Ea49704";

/// Maximum hops in an atomic arb path
const MAX_HOPS_DEFAULT: usize = 6;
/// Maximum paths to evaluate per event
const MAX_PATHS_PER_EVENT_DEFAULT: usize = 600;
/// Gas estimate for multi-hop atomic arb
const BASE_GAS_DEFAULT: u64 = 160_000;
const GAS_PER_HOP_DEFAULT: u64 = 35_000;
const MAX_POOL_FRACTION_MIN: f64 = 0.08;
const MAX_POOL_FRACTION_MAX: f64 = 0.22;
const OPTIMIZATION_ITERS: usize = 14;
const MAX_ROUTE_POOL_AGE_BLOCKS: u64 = 2;

/// A candidate multi-hop path
#[derive(Debug, Clone)]
struct ArbPath {
    token_path: Vec<Address>,
    pool_ids: Vec<alloy::primitives::B256>,
    hop_count: usize,
}

#[derive(Debug, Clone)]
struct PathEvaluation {
    input_amount: U256,
    output_amount: U256,
    profit_native: U256,
    gross_profit_usd: f64,
    net_profit_usd: f64,
    slippage_penalty_usd: f64,
    max_depth_ratio: f64,
    total_impact_pct: f64,
    success_probability: f64,
    risk_adjusted_profit_usd: f64,
    pools: Vec<Pool>,
    intermediate_amts: Vec<u128>,
}

/// Atomic Arbitrage Strategy
///
/// Finds multi-hop (3-4 hop) cyclic paths starting and ending at WETH,
/// routing through different DEX pool types. Uses chained simulation
/// to validate profitability before execution.
pub struct AtomicArbStrategy {
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    contract_address: Address,
    min_profit_usd: f64,
    balancer_flash_fee: BalancerFlashFeeCache,
    /// Hub tokens (WETH, USDC, USDT, DAI, WBTC)
    hub_tokens: Vec<Address>,
}

impl AtomicArbStrategy {
    #[inline]
    fn env_u64(name: &str, default: u64, min: u64, max: u64) -> u64 {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(|v| v.clamp(min, max))
            .unwrap_or(default)
    }

    #[inline]
    fn env_usize(name: &str, default: usize, min: usize, max: usize) -> usize {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .map(|v| v.clamp(min, max))
            .unwrap_or(default)
    }

    #[inline]
    fn env_f64(name: &str, default: f64, min: f64, max: f64) -> f64 {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .map(|v| v.clamp(min, max))
            .unwrap_or(default)
    }

    #[inline]
    fn max_hops() -> usize {
        Self::env_usize("ATOMIC_MAX_HOPS", MAX_HOPS_DEFAULT, 2, 10)
    }

    #[inline]
    fn max_paths_per_event() -> usize {
        Self::env_usize(
            "ATOMIC_MAX_PATHS_PER_EVENT",
            MAX_PATHS_PER_EVENT_DEFAULT,
            50,
            5000,
        )
    }

    #[inline]
    fn base_gas_units() -> u64 {
        Self::env_u64("ATOMIC_BASE_GAS", BASE_GAS_DEFAULT, 80_000, 800_000)
    }

    #[inline]
    fn gas_per_hop_units() -> u64 {
        Self::env_u64("ATOMIC_GAS_PER_HOP", GAS_PER_HOP_DEFAULT, 15_000, 200_000)
    }

    #[inline]
    fn min_profit_over_gas_mult() -> f64 {
        Self::env_f64("ATOMIC_PROFIT_OVER_GAS_MULT", 1.03, 1.0, 2.0)
    }

    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        let hub_tokens: Vec<Address> = [
            WETH, USDC, USDT, DAI, WBTC,
            LINK, UNI, AAVE, MKR, CRV, SNX, COMP,
            LDO, ARB, OP, MATIC, PENDLE, PEPE, SHIB,
            FRAX, RPL, WSTETH, STETH, USDE, ENA,
            PAXG, GHO, PYUSD, CRVUSD, EZETH, EETH, CBETH,
        ]
            .iter()
            .filter_map(|s| s.parse().ok())
            .collect();

        info!(
            "   AtomicArb strategy initialized (min_profit: ${:.2}, max_hops: {}, max_paths: {}, base_gas: {}, gas_per_hop: {})",
            min_profit_usd,
            Self::max_hops(),
            Self::max_paths_per_event(),
            Self::base_gas_units(),
            Self::gas_per_hop_units()
        );

        Self {
            state,
            gas_oracle,
            usd_oracle,
            contract_address,
            min_profit_usd,
            balancer_flash_fee: BalancerFlashFeeCache::default(),
            hub_tokens,
        }
    }

    pub fn with_balancer_fee_cache(mut self, cache: BalancerFlashFeeCache) -> Self {
        self.balancer_flash_fee = cache;
        self
    }

    fn valid_balancer_fee(snapshot: Option<BalancerFlashFeeSnapshot>, block: u64) -> Option<U256> {
        let snapshot = snapshot?;
        let max_fee = U256::from(10_000_000_000_000_000u128); // 1% at 1e18 scale
        (snapshot.block_number <= block
            && block.saturating_sub(snapshot.block_number) <= 2
            && snapshot.observed_at.elapsed() <= std::time::Duration::from_secs(18)
            && snapshot.fee_percentage <= max_fee)
            .then_some(snapshot.fee_percentage)
    }

    fn u256_to_u128(value: U256) -> Option<u128> {
        if value > U256::from(u128::MAX) {
            None
        } else {
            Some(value.to::<u128>())
        }
    }

    fn token_decimals(token: Address) -> u32 {
        let weth = WETH.parse().unwrap_or(Address::ZERO);
        let usdc = USDC.parse().unwrap_or(Address::ZERO);
        let usdt = USDT.parse().unwrap_or(Address::ZERO);
        let wbtc = WBTC.parse().unwrap_or(Address::ZERO);
        let pyusd = PYUSD.parse().unwrap_or(Address::ZERO);

        if token == usdc || token == usdt || token == pyusd {
            6
        } else if token == wbtc {
            8
        } else {
            // Every other configured AtomicArb hub token uses 18 decimals.
            18
        }
    }

    fn min_input_for_token(token: Address) -> u128 {
        let decimals = Self::token_decimals(token);
        match decimals {
            6 => 100_000,                   // 0.1 stablecoin
            8 => 10_000,                    // 0.0001 WBTC-like
            _ => 1_000_000_000_000_000,     // 0.001 18-decimal
        }
    }

    fn fallback_input_for_token(token: Address) -> U256 {
        match Self::token_decimals(token) {
            6 => U256::from(50_000_000u128), // 50 stablecoins
            8 => U256::from(100_000u128),    // 0.001 WBTC
            _ => U256::from(10_000_000_000_000_000u128), // 0.01 18-decimal token
        }
    }

    fn dynamic_pool_fraction(input_reserve: u128) -> f64 {
        if input_reserve == 0 {
            return MAX_POOL_FRACTION_MIN;
        }
        if input_reserve > 10_000_000_000_000_000_000_000 {
            0.22
        } else if input_reserve > 1_000_000_000_000_000_000_000 {
            0.18
        } else if input_reserve > 100_000_000_000_000_000_000 {
            0.14
        } else {
            MAX_POOL_FRACTION_MIN
        }
        .clamp(MAX_POOL_FRACTION_MIN, MAX_POOL_FRACTION_MAX)
    }

    fn max_allowed_pool_input(input_reserve: u128, configured_fraction: f64) -> Option<u128> {
        if input_reserve == 0 || !configured_fraction.is_finite() || configured_fraction <= 0.0 {
            return None;
        }
        let pool_fraction = configured_fraction
            .min(Self::dynamic_pool_fraction(input_reserve))
            .min(MAX_POOL_FRACTION_MAX);
        let allowed = (input_reserve as f64 * pool_fraction) as u128;
        (allowed > 0).then_some(allowed)
    }

    fn dynamic_slippage_bps(depth_ratio: f64, impact_pct: f64, hops: usize) -> u32 {
        let base = 35.0 + (hops as f64 * 8.0);
        let depth_component = (depth_ratio * 8000.0).clamp(0.0, 260.0);
        let impact_component = (impact_pct * 4.5).clamp(0.0, 220.0);
        (base + depth_component + impact_component).round().clamp(35.0, 500.0) as u32
    }

    fn is_pool_fresh(pool: &Pool, current_block: u64) -> bool {
        if current_block == 0 {
            return true;
        }
        if pool.last_updated_block == 0 {
            return false;
        }
        current_block.saturating_sub(pool.last_updated_block) <= MAX_ROUTE_POOL_AGE_BLOCKS
    }

    fn apply_slippage(amount: U256, slippage_bps: u32) -> Option<u128> {
        let amount_u128 = Self::u256_to_u128(amount)?;
        let bps = slippage_bps.min(9_500) as u128;
        Some(amount_u128.saturating_mul(10_000u128.saturating_sub(bps)) / 10_000)
    }

    fn token_price_usd_from_independent_pools(
        &self,
        token: Address,
        eth_price: f64,
        current_block: u64,
        route_pool_ids: &[B256],
    ) -> Option<f64> {
        if !eth_price.is_finite() || eth_price <= 0.0 {
            return None;
        }
        let token_unit = 10u128.checked_pow(Self::token_decimals(token))?;
        let weth = WETH.parse().ok()?;
        let usdc = USDC.parse().ok()?;
        let usdt = USDT.parse().ok()?;
        let dai = DAI.parse().ok()?;
        let quote_assets = [
            (weth, 18u32, eth_price),
            (usdc, 6u32, 1.0),
            (usdt, 6u32, 1.0),
            (dai, 18u32, 1.0),
        ];
        let mut independent_prices = Vec::new();

        for (quote_token, quote_decimals, quote_usd) in quote_assets {
            if token == quote_token {
                continue;
            }
            let quote_unit = 10f64.powi(quote_decimals as i32);
            // Use the pair index instead of scanning every pool in State for
            // each quote asset. On a 17k-pool graph the full scan dominated
            // AtomicArb evaluation for less common hub tokens.
            let pair_pool_ids = self
                .state
                .pool_graph
                .read()
                .pools_for_pair(&token, &quote_token);
            for pool_id in pair_pool_ids {
                if route_pool_ids.contains(&pool_id) {
                    continue;
                }
                let Some(pool) = self.state.get_pool_by_id(&pool_id) else {
                    continue;
                };
                if !Self::is_pool_fresh(&pool, current_block)
                    || !((pool.token0 == token && pool.token1 == quote_token)
                        || (pool.token1 == token && pool.token0 == quote_token))
                {
                    continue;
                }
                let fee_bps = detect_dex_fee(&pool).basis_points();
                let Some(quote) = compute_pool_impact(
                    &pool,
                    U256::from(token_unit),
                    token,
                    fee_bps,
                ) else {
                    continue;
                };
                let impact_pct = quote.price_impact_pct.abs();
                if !impact_pct.is_finite() || impact_pct > 0.5 || quote.amount_out.is_zero() {
                    continue;
                }
                let Ok(quote_amount) = u128::try_from(quote.amount_out) else {
                    continue;
                };
                let price_usd = (quote_amount as f64 / quote_unit) * quote_usd;
                if price_usd.is_finite() && price_usd > 0.0 {
                    independent_prices.push(price_usd);
                }
            }
        }

        // One pool is not an independent fair-price reference; it could be the
        // very outlier that makes this route appear profitable. Use the median
        // of at least two fresh pools outside the candidate route.
        if independent_prices.len() < 2 {
            return None;
        }
        independent_prices.sort_by(f64::total_cmp);
        let mid = independent_prices.len() / 2;
        if independent_prices.len() % 2 == 0 {
            Some((independent_prices[mid - 1] + independent_prices[mid]) / 2.0)
        } else {
            Some(independent_prices[mid])
        }
    }

    fn token_price_usd_for_path(
        &self,
        token: Address,
        eth_price: f64,
        current_block: u64,
        route_pool_ids: &[B256],
    ) -> Option<f64> {
        let weth = WETH.parse().unwrap_or(Address::ZERO);
        let usdc = USDC.parse().unwrap_or(Address::ZERO);
        let usdt = USDT.parse().unwrap_or(Address::ZERO);
        let dai = DAI.parse().unwrap_or(Address::ZERO);

        if token == weth {
            Some(eth_price)
        } else if token == usdc || token == usdt {
            Some(1.0)
        } else if token == dai {
            Some(1.0)
        } else {
            self.token_price_usd_from_independent_pools(
                token,
                eth_price,
                current_block,
                route_pool_ids,
            )
        }
    }

    fn token_amount_to_usd(token: Address, amount: U256, token_price_usd: f64) -> Option<f64> {
        let amount_u128 = Self::u256_to_u128(amount)?;
        let token_unit = 10f64.powi(Self::token_decimals(token) as i32);
        let usd = (amount_u128 as f64 / token_unit) * token_price_usd;
        usd.is_finite().then_some(usd)
    }

    fn usd_to_eth_wei(usd: f64, eth_price: f64) -> U256 {
        if usd <= 0.0 || eth_price <= 0.0 {
            return U256::ZERO;
        }
        let wei = ((usd / eth_price) * 1e18).max(0.0);
        U256::from(wei as u128)
    }

    fn estimate_route_success_probability(
        &self,
        gas_price_wei: u128,
        hop_count: usize,
        max_depth_ratio: f64,
        total_impact_pct: f64,
        fail_count: u32,
        blacklisted_hits: usize,
    ) -> f64 {
        let gas_gwei = gas_price_wei as f64 / 1e9;
        let base = (0.72 - (hop_count.saturating_sub(2) as f64 * 0.07)).clamp(0.30, 0.80);
        let gas_factor = if gas_gwei > 120.0 {
            0.55
        } else if gas_gwei > 70.0 {
            0.72
        } else if gas_gwei > 25.0 {
            0.88
        } else {
            1.0
        };
        let depth_factor = (1.0 - max_depth_ratio * 1.4).clamp(0.40, 1.0);
        let impact_factor = (1.0 - total_impact_pct / 160.0).clamp(0.45, 1.0);
        let history_factor = (1.0 - fail_count as f64 * 0.12).clamp(0.45, 1.0);
        let blacklist_factor = (1.0 - blacklisted_hits as f64 * 0.10).clamp(0.45, 1.0);

        (base * gas_factor * depth_factor * impact_factor * history_factor * blacklist_factor)
            .clamp(0.05, 0.92)
    }

    fn find_cyclic_paths(&self, start_token: Address, _trigger_pool: Address) -> Vec<ArbPath> {
        let graph = self.state.pool_graph.read();
        let max_hops = Self::max_hops();
        let max_paths = Self::max_paths_per_event();

        // Use high-performance DFS from shared graph
        let raw_paths = graph.find_multi_hop_cycles_capped(&start_token, max_hops, max_paths);
        
        raw_paths.into_iter().map(|raw| {
            let mut token_path = vec![start_token];
            let mut pool_ids = Vec::new();
            for (pool_id, next_token) in raw {
                pool_ids.push(pool_id);
                token_path.push(next_token);
            }
            ArbPath {
                hop_count: pool_ids.len(),
                token_path,
                pool_ids,
            }
        }).collect()
    }

    fn simulate_path(
        &self,
        path: &ArbPath,
        input_amount: U256,
        max_pool_fraction: f64,
        current_block: u64,
    ) -> Option<(U256, Vec<Pool>, Vec<u128>, f64, f64)> {
        let mut current_amount = input_amount;
        let mut pools_used = Vec::new();
        let mut intermediate_amounts = Vec::new();
        let mut max_depth_ratio = 0.0f64;
        let mut total_impact_pct = 0.0f64;

        for (i, &pool_id) in path.pool_ids.iter().enumerate() {
            let pool = match self.state.get_pool_by_id(&pool_id) {
                Some(p) => p.clone(),
                None => return None,
            };
            if !Self::is_pool_fresh(&pool, current_block) {
                return None;
            }

            let token_in = path.token_path[i];
            let (r0, r1) = pool.get_virtual_reserves();
            if r0 < 1000 || r1 < 1000 { return None; }

            let token_reserve = if pool.token0 == token_in { r0 } else { r1 };
            let current_amount_u128 = Self::u256_to_u128(current_amount)?;
            // Apply a reserve-specific ceiling to every hop. A deep first pool
            // must not authorize an oversized trade against a shallow later pool.
            let allowed = Self::max_allowed_pool_input(token_reserve, max_pool_fraction)?;
            if current_amount_u128 > allowed { return None; }

            let fee_bps = detect_dex_fee(&pool).basis_points();
            let impact = compute_pool_impact(&pool, current_amount, token_in, fee_bps)?;

            if impact.amount_out.is_zero() { return None; }
            if impact.price_impact_pct > 42.0 { return None; }

            current_amount = impact.amount_out;
            let depth_ratio = current_amount_u128 as f64 / token_reserve.max(1) as f64;
            max_depth_ratio = max_depth_ratio.max(depth_ratio);
            total_impact_pct += impact.price_impact_pct.max(0.0);
            let slip_bps = Self::dynamic_slippage_bps(depth_ratio, impact.price_impact_pct, path.hop_count);
            let out_min = Self::apply_slippage(current_amount, slip_bps)?;
            intermediate_amounts.push(out_min);
            pools_used.push(pool);
        }

        Some((
            current_amount,
            pools_used,
            intermediate_amounts,
            max_depth_ratio,
            total_impact_pct,
        ))
    }

    fn evaluate_path_amount(
        &self,
        path: &ArbPath,
        input_amount: U256,
        gas_cost_usd: f64,
        gas_price_wei: u128,
        eth_price: f64,
        token_price_usd: f64,
        max_pool_fraction: f64,
        fail_count: u32,
        blacklisted_hits: usize,
        current_block: u64,
        fee_percentage: U256,
    ) -> Option<PathEvaluation> {
        let (output, pools, intermediate_amts, max_depth_ratio, total_impact_pct) =
            self.simulate_path(path, input_amount, max_pool_fraction, current_block)?;
        if output <= input_amount {
            return None;
        }

        let start_token = *path.token_path.first()?;
        let gross_profit_native = output - input_amount;
        let fee_native = BalancerFlashFeeCache::fee_amount(input_amount, fee_percentage);
        let profit_native = gross_profit_native.saturating_sub(fee_native);
        if profit_native.is_zero() { return None; }
        let gross_profit_usd =
            Self::token_amount_to_usd(start_token, profit_native, token_price_usd)?;
        
        // V37 ELITE: REMOVED 15% PROFIT REDUCTION.
        // Replaced with realistic 1-2% slippage reserve for simulation variance.
        let slippage_reserve = gross_profit_usd
            * (max_depth_ratio * 0.10 + total_impact_pct / 1000.0)
                .clamp(0.0, 0.02); 

        let net_profit_usd = gross_profit_usd - gas_cost_usd - slippage_reserve;
        let success_probability = self.estimate_route_success_probability(
            gas_price_wei,
            path.hop_count,
            max_depth_ratio,
            total_impact_pct,
            fail_count,
            blacklisted_hits,
        );
        let risk_adjusted_profit_usd = net_profit_usd * success_probability.max(0.5);

        if !gross_profit_usd.is_finite()
            || !net_profit_usd.is_finite()
            || !risk_adjusted_profit_usd.is_finite()
        {
            return None;
        }

        Some(PathEvaluation {
            input_amount,
            output_amount: output,
            profit_native,
            gross_profit_usd,
            net_profit_usd,
            slippage_penalty_usd: slippage_reserve,
            max_depth_ratio,
            total_impact_pct,
            success_probability,
            risk_adjusted_profit_usd,
            pools,
            intermediate_amts,
        })
    }

    fn optimize_input_for_path(
        &self,
        path: &ArbPath,
        min_input: u128,
        _max_input: u128,
        gas_cost_usd: f64,
        gas_price_wei: u128,
        eth_price: f64,
        max_pool_fraction: f64,
        fail_count: u32,
        blacklisted_hits: usize,
        current_block: u64,
        fee_percentage: U256,
    ) -> Option<PathEvaluation> {
        let start_token = *path.token_path.first()?;
        let token_price_usd = self.token_price_usd_for_path(
            start_token,
            eth_price,
            current_block,
            &path.pool_ids,
        )?;
        // V37 ELITE: INCREASED RANGE TO 500 ETH + COARSE-TO-FINE SEARCH
        let max_test_eth = 500.0;
        let max_test_wei = (max_test_eth * 1e18) as u128;
        
        let mut best: Option<PathEvaluation> = None;
        let left = min_input;
        let right = max_test_wei;

        let mut coarse_best_val = -1e18;
        let mut coarse_best_input = left;
        
        let mut curr = left;
        while curr <= right {
            if let Some(eval) = self.evaluate_path_amount(path, U256::from(curr), gas_cost_usd, gas_price_wei, eth_price, token_price_usd, max_pool_fraction, fail_count, blacklisted_hits, current_block, fee_percentage) {
                if eval.risk_adjusted_profit_usd > coarse_best_val {
                    coarse_best_val = eval.risk_adjusted_profit_usd;
                    coarse_best_input = curr;
                    best = Some(eval);
                }
            }
            if curr == 0 { curr = 1; continue; }
            curr = (curr as f64 * 1.5) as u128;
            if curr > right { break; }
        }
        
        if coarse_best_val > 0.0 {
            let range = coarse_best_input / 2; 
            let mut l = coarse_best_input.saturating_sub(range).max(min_input);
            let mut r = coarse_best_input.saturating_add(range).min(right);
            
            for _ in 0..OPTIMIZATION_ITERS {
                if r <= l + 1000 { break; }
                let m1 = l + (r - l) / 3;
                let m2 = r - (r - l) / 3;
                let e1 = self.evaluate_path_amount(path, U256::from(m1), gas_cost_usd, gas_price_wei, eth_price, token_price_usd, max_pool_fraction, fail_count, blacklisted_hits, current_block, fee_percentage);
                let e2 = self.evaluate_path_amount(path, U256::from(m2), gas_cost_usd, gas_price_wei, eth_price, token_price_usd, max_pool_fraction, fail_count, blacklisted_hits, current_block, fee_percentage);
                let p1 = e1.as_ref().map(|e| e.risk_adjusted_profit_usd).unwrap_or(-1e18);
                let p2 = e2.as_ref().map(|e| e.risk_adjusted_profit_usd).unwrap_or(-1e18);
                if p1 > p2 {
                    if let Some(eval) = e1 { if best.is_none() || p1 > best.as_ref().unwrap().risk_adjusted_profit_usd { best = Some(eval); } }
                    r = m2;
                } else {
                    if let Some(eval) = e2 { if best.is_none() || p2 > best.as_ref().unwrap().risk_adjusted_profit_usd { best = Some(eval); } }
                    l = m1;
                }
            }
        }
        best
    }

    fn evaluate_paths(&self, paths: &[ArbPath], gas_price: u128, eth_price: f64) -> Option<Opportunity> {
        let mut best_risk_adjusted_usd = 0.0f64;
        let mut best_opp: Option<Opportunity> = None;
        let current_block = self.state.latest_block.load(Ordering::Relaxed);
        let Some(fee_percentage) = Self::valid_balancer_fee(
            self.balancer_flash_fee.snapshot_for_block(current_block), current_block,
        ) else { return None; };

        for path in paths {
            let gas_estimate = Self::base_gas_units() + (path.hop_count as u64) * Self::gas_per_hop_units();
            let gas_cost_eth = (gas_estimate as u128 * gas_price) as f64 / 1e18;
            let gas_cost_usd = gas_cost_eth * eth_price;
            // let (suppressed, fail_count) = self
            //     .state
            //    .should_suppress_route(&path.pool_ids, current_block);
            let suppressed = false;
            let fail_count = 0;
            if suppressed {
                continue;
            }
            let blacklisted_hits = path
                .pool_ids
                .iter()
                .filter(|addr| self.state.is_pool_blacklisted(addr))
                .count();

            let first_pool = match self.state.get_pool_by_id(&path.pool_ids[0]) {
                Some(p) => p.clone(),
                None => continue,
            };
            if !Self::is_pool_fresh(&first_pool, current_block) {
                continue;
            }
            let token_in = path.token_path[0];
            let min_input = Self::min_input_for_token(token_in);

            let best_eval = match self.optimize_input_for_path(
                path,
                min_input,
                0, // Ignored
                gas_cost_usd,
                gas_price,
                eth_price,
                MAX_POOL_FRACTION_MAX,
                fail_count,
                blacklisted_hits,
                current_block,
                fee_percentage,
            ) {
                Some(eval) => eval,
                None => continue,
            };

            if best_eval.net_profit_usd > 1_500_000.0 { continue; }
            
            let quality_multiplier = 1.0
                + (best_eval.max_depth_ratio * 1.5)
                + (best_eval.total_impact_pct / 80.0).clamp(0.0, 0.5);
            let required_risk_adj = self.min_profit_usd * quality_multiplier;
            
            if best_eval.risk_adjusted_profit_usd < required_risk_adj { continue; }
            
            let dynamic_required_net = gas_cost_usd * Self::min_profit_over_gas_mult();
            if best_eval.net_profit_usd <= dynamic_required_net { continue; }

            if best_eval.risk_adjusted_profit_usd > best_risk_adjusted_usd {
                let pool_refs: Vec<&Pool> = best_eval.pools.iter().collect();
                let Some((targets, payloads, values)) = build_non_v4_multihop_steps(
                    &pool_refs,
                    &path.token_path,
                    &best_eval.intermediate_amts,
                    best_eval.input_amount,
                    self.contract_address,
                ) else {
                    continue;
                };
                if targets.is_empty() {
                    continue;
                }

                best_risk_adjusted_usd = best_eval.risk_adjusted_profit_usd;

                let block = self.state.latest_block.load(Ordering::Relaxed);
                let expected_profit_wei = Self::usd_to_eth_wei(best_eval.gross_profit_usd, eth_price);

                best_opp = Some(Opportunity {
                    strategy: StrategyType::AtomicArb,
                    expected_profit: expected_profit_wei,
                    gas_cost: U256::from(gas_estimate),
                    gas_cost_unit: GasCostUnit::GasUnits,
                    transactions: vec![],
                    target_block: block + 1,
                    execution_plan: Some(ExecutionPlan {
                        created_at: current_timestamp(),
                        strategy_name: format!("AtomicArb_{}hop", path.hop_count),
                        expected_profit: expected_profit_wei,
                        targets,
                        payloads,
                        values,
                        flash_loan_amount: Some(best_eval.input_amount),
                        flash_loan_token: Some(token_in),
                        token_path: path.token_path.clone(),
                        // Route economics do not include a lender premium.
                        // Use the explicitly zero-fee Balancer path.
                        flash_loan_provider: Some("Balancer".to_string()),
                    }),
                    // This is an internal route-risk heuristic, not a learned
                    // inclusion probability; do not publish it as MEV success data.
                    mev_success_probability: None,
                    jit_bundle_data: None,
                    sandwich_bundle_data: None,
                });
                
                info!(
                    "ATOMIC-ARB: {}hop gross=${:.2} net=${:.2} risk_adj=${:.2} succ={:.3} input={:?} gas=${:.2}",
                    path.hop_count,
                    best_eval.gross_profit_usd,
                    best_eval.net_profit_usd,
                    best_eval.risk_adjusted_profit_usd,
                    best_eval.success_probability,
                    best_eval.input_amount,
                    gas_cost_usd,
                );
            }
        }
        best_opp
    }
}

#[cfg(test)]
mod tests {
    use super::AtomicArbStrategy;
    use crate::executor::balancer_fee::{BalancerFlashFeeCache, BalancerFlashFeeSnapshot};
    use alloy::primitives::U256;
    use std::time::{Duration, Instant};

    #[test]
    fn per_pool_input_cap_applies_even_when_optimizer_ceiling_is_one() {
        // A small raw reserve gets the 8% dynamic floor, even if the optimizer
        // asks to use the entire reserve.
        assert_eq!(
            AtomicArbStrategy::max_allowed_pool_input(1_000_000_000, 1.0),
            Some(80_000_000)
        );
        // A stricter caller-provided cap remains stricter than the dynamic cap.
        assert_eq!(
            AtomicArbStrategy::max_allowed_pool_input(1_000_000_000, 0.04),
            Some(40_000_000)
        );
    }

    #[test]
    fn balancer_fee_is_ceil_rounded_in_borrow_token_raw_units() {
        let zero_fee = BalancerFlashFeeCache::fee_amount(U256::from(100_000_000u64), U256::ZERO);
        assert_eq!(zero_fee, U256::ZERO);

        // 0.3% of 100 USDC (6 decimals) is 0.30 USDC, charged in raw units.
        let fee = BalancerFlashFeeCache::fee_amount(
            U256::from(100_000_000u64), U256::from(3_000_000_000_000_000u64),
        );
        assert_eq!(fee, U256::from(300_000u64));
        assert_eq!(fee.to::<u128>() as f64 / 1e6, 0.3);

        // Fee division rounds up, so a fractional raw unit cannot be free.
        assert_eq!(
            BalancerFlashFeeCache::fee_amount(U256::from(1u8), U256::from(1u8)),
            U256::from(1u8)
        );
    }

    #[test]
    fn balancer_fee_requires_a_fresh_non_future_snapshot_at_or_below_one_percent() {
        let now = Instant::now();
        let snapshot = |block_number, fee_percentage, observed_at| BalancerFlashFeeSnapshot {
            block_number,
            fee_percentage: U256::from(fee_percentage),
            observed_at,
        };
        assert!(AtomicArbStrategy::valid_balancer_fee(None, 100).is_none());
        assert!(AtomicArbStrategy::valid_balancer_fee(
            Some(snapshot(100, 0, now - Duration::from_secs(19))), 100,
        ).is_none());
        assert!(AtomicArbStrategy::valid_balancer_fee(
            Some(snapshot(101, 0, now)), 100,
        ).is_none());
        assert!(AtomicArbStrategy::valid_balancer_fee(
            Some(snapshot(100, 10_000_000_000_000_001u128, now)), 100,
        ).is_none());
        assert_eq!(AtomicArbStrategy::valid_balancer_fee(
            Some(snapshot(98, 10_000_000_000_000_000u128, now)), 100,
        ), Some(U256::from(10_000_000_000_000_000u128)));
    }

    #[test]
    fn candidate_that_only_clears_floor_before_lender_fee_is_rejected() {
        let principal = U256::from(100_000_000u64); // 100 USDC
        let gross_profit = U256::from(5_000_000u64); // $5.00
        let fee = BalancerFlashFeeCache::fee_amount(
            principal, U256::from(3_000_000_000_000_000u64),
        );
        let net_profit = gross_profit.saturating_sub(fee);
        let usd = net_profit.to::<u128>() as f64 / 1e6;
        assert!(gross_profit.to::<u128>() as f64 / 1e6 >= 5.0);
        assert!(usd < 5.0, "post-fee candidate unexpectedly passes: ${usd:.2}");
    }
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[async_trait]
impl Strategy for AtomicArbStrategy {
    fn name(&self) -> &str { "AtomicArb" }
    fn priority(&self) -> u8 { 8 }
    fn min_profit(&self) -> f64 { self.min_profit_usd }
    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::PoolUpdate]
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::PoolUpdate(update) => {
                let pool = match self.state.get_pool(&update.address) {
                    Some(p) => p.clone(),
                    None => return Ok(None),
                };
                let current_block = self.state.latest_block.load(Ordering::Relaxed);
                if !Self::is_pool_fresh(&pool, current_block) {
                    return Ok(None);
                }

                let has_hub = self.hub_tokens.contains(&pool.token0) || self.hub_tokens.contains(&pool.token1);
                if !has_hub { return Ok(None); }

                let weth: Address = WETH.parse().unwrap_or(Address::ZERO);
                let start_token = if self.hub_tokens.contains(&pool.token0) && pool.token0 == weth {
                    weth
                } else if self.hub_tokens.contains(&pool.token1) && pool.token1 == weth {
                    weth
                } else if self.hub_tokens.contains(&pool.token0) {
                    pool.token0
                } else {
                    pool.token1
                };

                let paths = self.find_cyclic_paths(start_token, update.address);
                let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
                let (base_fee, prio) = self.gas_oracle.get_fees();
                let gas_price = base_fee + prio;

                let best = self.evaluate_paths(&paths, gas_price, eth_price);
                return Ok(best);
            }
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    async fn analyze_pools(&self, pools: &[PoolState]) -> Result<Option<Opportunity>> {
        if pools.is_empty() { return Ok(None); }
        let weth: Address = WETH.parse().unwrap_or(Address::ZERO);
        let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
        let (base_fee, prio) = self.gas_oracle.get_fees();
        let gas_price = base_fee + prio;
        let mut best_opp: Option<Opportunity> = None;
        let mut best_profit = 0.0f64;
        for pool in pools {
            if !self.hub_tokens.contains(&pool.token0) && !self.hub_tokens.contains(&pool.token1) { continue; }
            let start = if pool.token0 == weth || pool.token1 == weth { weth } else if self.hub_tokens.contains(&pool.token0) { pool.token0 } else { pool.token1 };
            let paths = self.find_cyclic_paths(start, pool.address);
            if let Some(opp) = self.evaluate_paths(&paths, gas_price, eth_price) {
                let profit = match Self::u256_to_u128(opp.expected_profit) {
                    Some(value) => value as f64 / 1e18 * eth_price,
                    None => continue,
                };
                if profit > best_profit {
                    best_profit = profit;
                    best_opp = Some(opp);
                }
            }
        }
        Ok(best_opp)
    }

    async fn estimate_gas_cost(&self, opp: &Opportunity) -> Result<u64> {
        let hops = opp.execution_plan.as_ref().map(|p| p.targets.len()).unwrap_or(3);
        Ok(Self::base_gas_units() + (hops as u64) * Self::gas_per_hop_units())
    }
}
