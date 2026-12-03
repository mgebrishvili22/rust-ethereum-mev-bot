use async_trait::async_trait;
use anyhow::{anyhow, Result};
use alloy::primitives::{address, Address, U256};
use alloy::providers::{Provider, ProviderBuilder, RootProvider};
use alloy::sol;
use alloy::transports::http::{Client, Http};
use std::sync::{Arc, Mutex};
use tracing::info;

use crate::collector::CollectorEvent;
use crate::executor::swap_encoder::build_non_v4_multihop_steps;
use crate::opportunity_engine::SignalCategory;
use crate::pricing::curve::CurvePriceReader;
use crate::pricing::gas::GasOracle;
use crate::pricing::oracle::UsdOracle;
use crate::pricing::math::calculate_profit_with_costs;
use crate::pricing::uniswap_v3::UniswapV3PriceReader;
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::types::{ExecutionPlan, GasCostUnit, Opportunity, PendingTransaction, StrategyType};

sol! {
    contract ICurve3Pool {
        function get_dy(int128 i, int128 j, uint256 dx) external view returns (uint256);
    }
}

const CURVE_3POOL: Address = address!("bEbc44782C7dB0a1A60Cb6fe97d0b483032FF1C7");
const USDT: Address = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
const USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const DAI: Address = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
const USDE: Address = address!("4c9EDD5852cd905f086C759E8383e09bff1E68B3");

pub struct PegArbStrategy {
    min_profit_usd: f64,
    state: Arc<State>,
    provider: Arc<RootProvider>,
    v3_reader: UniswapV3PriceReader,
    curve_reader: CurvePriceReader,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    min_delta_bps: u32,
    flash_loan_size: u128,
    last_processed_block: Mutex<u64>,
    contract_address: Address,
}

impl PegArbStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        http_url: String,
        contract_address: Address,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
    ) -> Self {
        let url = http_url.parse().expect("Invalid HTTP URL");
        let client = alloy::rpc::client::RpcClient::builder()
            .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::Http))
            .http(url);
        let provider = ProviderBuilder::new()
            .disable_recommended_fillers()
            .connect_client(client);

        Self {
            min_profit_usd,
            state,
            provider: Arc::new(provider),
            v3_reader: UniswapV3PriceReader::new(),
            curve_reader: CurvePriceReader::new(),
            gas_oracle,
            usd_oracle,
            min_delta_bps: 5,
            flash_loan_size: 250_000,
            last_processed_block: Mutex::new(0),
            contract_address,
        }
    }

    fn token_decimals(token: Address) -> u8 {
        if token == USDC || token == USDT {
            6
        } else {
            18
        }
    }

    async fn scan_stable_prices(&self, current_block: u64) -> Result<Option<Opportunity>> {
        // (token, delta, buy_curve_first, route)
        let mut best: Option<(Address, f64, bool, String)> = None;

        // Curve 3Pool only supports USDT and DAI against USDC. Query those two
        // routes concurrently; the old loop made four network reads serially on
        // every block and also queried USDC/USDE routes that cannot be executed.
        let (usdt_uni, usdt_curve, dai_uni, dai_curve) = tokio::join!(
            self.get_uniswap_v3_price(USDT, current_block),
            self.get_curve_price(USDT, current_block),
            self.get_uniswap_v3_price(DAI, current_block),
            self.get_curve_price(DAI, current_block),
        );

        for (stable, uni_result, curve_result) in [
            (USDT, usdt_uni, usdt_curve),
            (DAI, dai_uni, dai_curve),
        ] {
            let Ok(uni) = uni_result else { continue; };
            let Ok(curve) = curve_result else { continue; };

            // Stable-only sanity.
            if !(0.90..=1.10).contains(&uni) || !(0.90..=1.10).contains(&curve) {
                continue;
            }

            let delta = if uni > curve {
                (uni - curve) / curve
            } else {
                (curve - uni) / uni
            };
            let delta_bps = (delta * 10_000.0) as u32;
            if delta_bps < self.min_delta_bps || delta_bps > 2_000 {
                continue;
            }

            let buy_curve_first = uni > curve;
            let route = if buy_curve_first {
                "Buy Curve -> Sell Uniswap"
            } else {
                "Buy Uniswap -> Sell Curve"
            };

            if best.is_none() || delta > best.as_ref().map(|v| v.1).unwrap_or(0.0) {
                best = Some((stable, delta, buy_curve_first, route.to_string()));
            }
        }

        let Some((token, delta, buy_curve_first, route)) = best else {
            return Ok(None);
        };

        let eth_price = self.usd_oracle.get_eth_price_usd();
        if !eth_price.is_finite() || eth_price <= 0.0 {
            return Ok(None);
        }
        let (base_fee, priority_fee) = self.gas_oracle.get_fees();
        let projected_gas_price = base_fee
            .saturating_add(base_fee / 8)
            .saturating_add(1)
            .saturating_add(priority_fee);
        let profit_usd = (self.flash_loan_size as f64) * delta;
        let estimate = calculate_profit_with_costs(
            profit_usd,
            1.0,
            500_000,
            projected_gas_price,
            eth_price,
            self.flash_loan_size as f64,
            5,
        );
        if estimate.net_profit_usd <= crate::pricing::profit::effective_min_net_profit_usd(self.min_profit_usd) {
            return Ok(None);
        }

        let Some(curve_pool) = self.state.get_pool(&CURVE_3POOL) else {
            return Ok(None);
        };
        let maybe_uni = self.state.pools.iter().find(|entry| {
            let p = entry.value();
            matches!(p.variant, crate::state::pool::PoolVariant::UniswapV3(_))
                && ((p.token0 == token && p.token1 == USDC) || (p.token1 == token && p.token0 == USDC))
        });
        let Some(uni_entry) = maybe_uni else {
            return Ok(None);
        };
        let uni_pool = uni_entry.value().clone();

        let (pool_a, pool_b) = if buy_curve_first {
            (curve_pool, uni_pool)
        } else {
            (uni_pool, curve_pool)
        };
        let pools_ref = vec![&pool_a, &pool_b];

        let flash_amount = U256::from(self.flash_loan_size.saturating_mul(1_000_000u128)); // USDC units
        let token_path = vec![USDC, token, USDC];
        let slippage = vec![1u128, 1u128];
        let Some((targets, payloads, values)) = build_non_v4_multihop_steps(
            &pools_ref,
            &token_path,
            &slippage,
            flash_amount,
            self.contract_address,
        ) else {
            return Ok(None);
        };

        // Convert gross spread to ETH wei; the shared ranker and executor subtract gas.
        let expected_profit_wei = ((estimate.gross_profit_usd / eth_price) * 1e18) as u128;
        if expected_profit_wei == 0 {
            return Ok(None);
        }

        info!(
            "PEG ARB: token={:?} route={} delta={:.4}% net_profit_usd={:.2}",
            token,
            route,
            delta * 100.0,
            estimate.net_profit_usd
        );

        let plan = ExecutionPlan {
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            strategy_name: "PegArb".to_string(),
            expected_profit: U256::from(expected_profit_wei),
            targets,
            payloads,
            values,
            flash_loan_amount: Some(flash_amount),
            flash_loan_token: Some(USDC),
            token_path: vec![],
                        flash_loan_provider: None,
        };

        Ok(Some(Opportunity {
            strategy: StrategyType::PegArbitrage,
            expected_profit: U256::from(expected_profit_wei),
            gas_cost: U256::from(500_000u64),
            gas_cost_unit: GasCostUnit::GasUnits,
            target_block: current_block.saturating_add(1),
            transactions: vec![],
            execution_plan: Some(plan),
            mev_success_probability: None,
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        }))
    }

    async fn get_uniswap_v3_price(&self, token: Address, block_number: u64) -> Result<f64> {
        let maybe_pool = self.state.pools.iter().find(|entry| {
            let p = entry.value();
            matches!(p.variant, crate::state::pool::PoolVariant::UniswapV3(_))
                && ((p.token0 == token && p.token1 == USDC) || (p.token1 == token && p.token0 == USDC))
        });

        let (pool_id, pool_data) = match maybe_pool {
            Some(p) => (*p.key(), p.value().clone()),
            None => return Err(anyhow!("No Uniswap V3 pool found for token {:?} vs USDC", token)),
        };

        let pool_address = pool_data.address;

        let (sqrt_price_x96, _) = self
            .v3_reader
            .get_slot0(&self.provider, pool_address, block_number)
            .await?;

        let decimals_token = Self::token_decimals(token);
        let decimals_usdc = 6u8;

        let sqrt = sqrt_price_x96.to::<u128>() as f64;
        if sqrt == 0.0 {
            return Err(anyhow!("sqrtPriceX96 is zero"));
        }
        let ratio = (sqrt * sqrt) / (2f64).powi(192);

        let price_token_in_usdc = if pool_data.token0 == token {
            ratio * 10f64.powi(decimals_usdc as i32 - decimals_token as i32)
        } else {
            let p = ratio * 10f64.powi(decimals_token as i32 - decimals_usdc as i32);
            if p == 0.0 {
                return Err(anyhow!("Computed zero price"));
            }
            1.0 / p
        };

        Ok(price_token_in_usdc)
    }

    async fn get_curve_price(&self, token: Address, block_number: u64) -> Result<f64> {
        let (i, j, decimals_in) = match token {
            DAI => (0_i128, 1_i128, 18u8),
            USDC => (1_i128, 1_i128, 6u8),
            USDT => (2_i128, 1_i128, 6u8),
            _ => return Err(anyhow!("Token not supported in Curve 3Pool")),
        };

        if i == j {
            return Ok(1.0);
        }

        let amount_in = if decimals_in == 18 {
            U256::from(1_000_000_000_000_000_000u128)
        } else {
            U256::from(1_000_000u128)
        };

        let dy = self
            .curve_reader
            .get_dy(&self.provider, CURVE_3POOL, i, j, amount_in, block_number)
            .await?;

        let dy_f = dy.to::<u128>() as f64 / 1_000_000f64;
        let dx_f = amount_in.to::<u128>() as f64 / if decimals_in == 18 { 1e18 } else { 1e6 };
        Ok(dy_f / dx_f)
    }
}

#[async_trait]
impl Strategy for PegArbStrategy {
    fn name(&self) -> &str {
        "Peg Arbitrage (Stablecoin Volume)"
    }

    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::NewBlock]
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        let CollectorEvent::NewBlock(header) = event else {
            return Ok(None);
        };
        let current_block = header.number;
        {
            let mut last_block = self.last_processed_block.lock().unwrap();
            if current_block <= *last_block {
                return Ok(None);
            }
            *last_block = current_block;
        }

        self.scan_stable_prices(current_block).await
    }

    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    async fn analyze_pools(&self, _pools: &[crate::types::PoolState]) -> Result<Option<Opportunity>> {
        self.scan_stable_prices(self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed)).await
    }

    fn min_profit(&self) -> f64 {
        self.min_profit_usd
    }

    async fn estimate_gas_cost(&self, _opportunity: &Opportunity) -> Result<u64> {
        Ok(500_000)
    }
}
