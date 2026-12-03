//! Order Flow Strategy — Mempool order flow analysis for MEV extraction.
//!
//! Analyzes pending transactions for directional pressure (large buy/sell),
//! whale activity, and exploitable patterns. Detects when a large swap
//! will move the price significantly, enabling front-running or back-running.

use alloy::primitives::{Address, U256};
use async_trait::async_trait;
use anyhow::Result;
use dashmap::DashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tracing::info;

use crate::collector::CollectorEvent;
use crate::opportunity_engine::SignalCategory;
use crate::executor::swap_encoder::build_multihop_steps;
use crate::pricing::fee_calculator::detect_dex_fee;
use crate::pricing::gas::GasOracle;
use crate::pricing::impact::compute_pool_impact;
use crate::pricing::oracle::UsdOracle;
use crate::state::pool::Pool;
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::types::{ExecutionPlan, Opportunity, PendingTransaction, PoolState, StrategyType};

const WETH: &str = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";

/// Minimum swap value in USD to track
const MIN_SWAP_VALUE_USD: f64 = 1_000.0;
/// Minimum price impact to consider (percentage)
const MIN_IMPACT_PCT: f64 = 0.1;
/// Maximum pending orders to track per token
const MAX_TRACKED_PER_TOKEN: usize = 50;
/// Gas estimate
const GAS_ESTIMATE: u64 = 280_000;

/// Directional pressure data for a token
#[derive(Debug, Clone, Default)]
struct TokenPressure {
    buy_volume_usd: f64,
    sell_volume_usd: f64,
    pending_count: u32,
    last_block: u64,
}

impl TokenPressure {
    fn net_pressure(&self) -> f64 {
        self.buy_volume_usd - self.sell_volume_usd
    }

    fn total_volume(&self) -> f64 {
        self.buy_volume_usd + self.sell_volume_usd
    }

    fn imbalance_ratio(&self) -> f64 {
        if self.total_volume() < 1.0 { return 0.0; }
        self.net_pressure() / self.total_volume()
    }
}

/// Order Flow Strategy
pub struct OrderFlowStrategy {
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    contract_address: Address,
    min_profit_usd: f64,
    /// Token → directional pressure tracking
    pressure: Arc<DashMap<Address, TokenPressure>>,
    /// Recent large pending txs: hash → (token_in, token_out, amount_usd)
    large_pending: Arc<DashMap<Address, Vec<(Address, Address, f64)>>>,
    /// Last cleanup block
    last_cleanup: AtomicU64,
    hub_tokens: Vec<Address>,
}

impl OrderFlowStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        let hub_tokens: Vec<Address> = [
            WETH,
            "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",
            "0xdAC17F958D2ee523a2206206994597C13D831ec7",
            "0x6B175474E89094C44Da98b954EedeAC495271d0F",
            "0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599",
        ].iter().filter_map(|s| s.parse().ok()).collect();

        info!("   OrderFlow strategy initialized (min_profit: ${:.2})", min_profit_usd);

        Self {
            state,
            gas_oracle,
            usd_oracle,
            contract_address,
            min_profit_usd,
            pressure: Arc::new(DashMap::new()),
            large_pending: Arc::new(DashMap::new()),
            last_cleanup: AtomicU64::new(0),
            hub_tokens,
        }
    }

    /// Cleanup stale pressure data (every 5 blocks)
    fn maybe_cleanup(&self, current_block: u64) {
        let last = self.last_cleanup.load(Ordering::Relaxed);
        if current_block <= last + 5 { return; }
        self.last_cleanup.store(current_block, Ordering::Relaxed);

        // Remove pressure data older than 3 blocks
        self.pressure.retain(|_, v| v.last_block + 3 >= current_block);
        self.large_pending.retain(|_, v| v.len() > 0);
    }

    /// Analyze a pending swap transaction for order flow signals
    fn analyze_swap_flow(
        &self,
        tx: &PendingTransaction,
        eth_price: f64,
    ) -> Option<(Address, Address, f64, Address)> {
        let intent = tx.decoded_intent.as_ref()?;

        if intent.path.len() < 2 { return None; }

        let token_in = intent.token_in;
        let token_out = intent.token_out;

        // Calculate USD value of the swap
        let weth: Address = WETH.parse().unwrap_or(Address::ZERO);
        let amount_usd = if token_in == weth {
            intent.amount_in.to::<u128>() as f64 / 1e18 * eth_price
        } else if token_out == weth {
            // FIX B-7a: min_amount_out can be 0 for unlimited-slippage txs (common on aggregators).
            // A $500k swap with 100% slippage tolerance would appear as $0 and be ignored.
            // Guard: skip if min_amount_out == 0 to avoid false "tiny swap" classification.
            let min_out = intent.min_amount_out.to::<u128>();
            if min_out == 0 { return None; }
            min_out as f64 / 1e18 * eth_price
        } else {
            // For stablecoin swaps, estimate from amount_in
            let usdc: Address = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48".parse().unwrap_or(Address::ZERO);
            let usdt: Address = "0xdAC17F958D2ee523a2206206994597C13D831ec7".parse().unwrap_or(Address::ZERO);
            if token_in == usdc || token_in == usdt {
                intent.amount_in.to::<u128>() as f64 / 1e6
            } else {
                return None; // Can't determine value
            }
        };

        if amount_usd < MIN_SWAP_VALUE_USD { return None; }

        // Find the pool this swap will hit
        let pool_addr = self.state.find_pool_by_tokens(&token_in, &token_out)
            .map(|p| p.address)
            .unwrap_or(Address::ZERO);

        if pool_addr == Address::ZERO { return None; }

        Some((token_in, token_out, amount_usd, pool_addr))
    }

    /// Check if accumulated pressure creates an exploitable opportunity
    fn check_pressure_opportunity(
        &self,
        token: Address,
        pool_addr: Address,
        gas_price: u128,
        eth_price: f64,
    ) -> Option<Opportunity> {
        let pressure = self.pressure.get(&token)?;
        let p = pressure.value();

        // Need significant imbalance
        if p.total_volume() < 5_000.0 { return None; }
        if p.imbalance_ratio().abs() < 0.6 { return None; } // 60% directional

        let pool = self.state.pools.get(&pool_addr)?.clone();
        let weth: Address = WETH.parse().unwrap_or(Address::ZERO);

        // Determine if this is buy or sell pressure on token
        let is_buy = p.net_pressure() > 0.0;

        // If strong buy pressure → price will go up → we should buy before them
        // If strong sell pressure → price will go down → we should sell before them
        let (token_in, token_out) = if is_buy {
            // Buy the token before price rises
            if pool.token0 == weth {
                (weth, pool.token1)
            } else if pool.token1 == weth {
                (weth, pool.token0)
            } else {
                return None;
            }
        } else {
            // Sell the token before price drops (already holding isn't guaranteed, skip)
            return None;
        };

        // Calculate pool liquidity for dynamic position sizing
        let (r0, r1) = pool.get_virtual_reserves();
        let weth_reserve = if pool.token0 == weth { r0 } else { r1 };
        let pool_liq_usd = weth_reserve as f64 / 1e18 * eth_price * 2.0;
        if pool_liq_usd < 5_000.0 { return None; } // Minimum pool liquidity

        // Expected price impact from accumulated pending buy pressure
        let pending_impact_pct = p.buy_volume_usd / pool_liq_usd * 100.0;
        if pending_impact_pct < MIN_IMPACT_PCT { return None; }

        // Find a SECOND pool for cross-pool execution (same-pool round-trip = guaranteed fee loss)
        // Phase 2: Use pool_graph for O(k) pair lookup instead of O(n) scan
        let candidate_pools = {
            let graph = self.state.pool_graph.read();
            graph.pools_for_pair(&token_in, &token_out)
        };

        let mut sell_pool_addr = Address::ZERO;
        let mut sell_pool_liq = 0u128;
        for candidate_addr in candidate_pools {
            if candidate_addr == pool_addr { continue; } // Must be different pool
            if let Some(pp) = self.state.pools.get(&candidate_addr) {
                let (pr0, pr1) = pp.get_virtual_reserves();
                if pr0 < 10_000 || pr1 < 10_000 { continue; }
                let liq = if pp.token0 == weth { pr0 } else { pr1 };
                if liq > sell_pool_liq {
                    sell_pool_liq = liq;
                    sell_pool_addr = candidate_addr;
                }
            }
        }
        if sell_pool_addr == Address::ZERO { return None; }
        let sell_pool = self.state.pools.get(&sell_pool_addr)?.clone();

        // Dynamic trade sizing: cap at 2% of smaller pool's WETH reserve
        let max_trade_eth = (weth_reserve.min(sell_pool_liq) as f64 / 1e18) * 0.02;
        let trade_eth = max_trade_eth.min(2.0).max(0.05); // 0.05-2 ETH range
        let input_amount = U256::from((trade_eth * 1e18) as u128);

        // Simulate cross-pool: buy token on unaffected pool, sell on pressure pool
        let fee_buy = detect_dex_fee(&sell_pool).basis_points();
        let step1 = compute_pool_impact(&sell_pool, input_amount, token_in, fee_buy)?;
        if step1.amount_out.is_zero() { return None; }

        let fee_sell = detect_dex_fee(&pool).basis_points();
        let step2 = compute_pool_impact(&pool, step1.amount_out, token_out, fee_sell)?;
        if step2.amount_out.is_zero() { return None; }

        // Profit = output WETH - input WETH + expected uplift from pending buys
        let raw_profit_eth = if step2.amount_out > input_amount {
            (step2.amount_out - input_amount).to::<u128>() as f64 / 1e18
        } else {
            0.0
        };
        // The pending buy pressure on pool_addr will push price up after our trade
        let uplift_gain = trade_eth * pending_impact_pct / 100.0;
        let total_profit_eth = raw_profit_eth + uplift_gain;

        let gas_cost_eth = (GAS_ESTIMATE as u128 * gas_price) as f64 / 1e18;
        let gas_cost_usd = gas_cost_eth * eth_price;
        let net_profit_usd = total_profit_eth * eth_price - gas_cost_usd;

        if net_profit_usd < self.min_profit_usd { return None; }
        if net_profit_usd > 10_000.0 { return None; } // Sanity cap

        // Dynamic success probability: stronger signal + lower gas = higher confidence
        let gas_gwei = gas_price as f64 / 1e9;
        let signal_strength = p.imbalance_ratio().abs().min(1.0);
        let base_prob = 0.25 + 0.15 * signal_strength; // 0.25-0.40
        let competition_factor = if gas_gwei > 100.0 { 0.4 }
            else if gas_gwei > 50.0 { 0.6 }
            else if gas_gwei > 20.0 { 0.8 }
            else { 1.0 };
        let success_prob = (base_prob * competition_factor).clamp(0.05, 0.65);

        info!("ORDER-FLOW: pressure ${:.0} imbalance={:.0}% impact={:.2}% profit≈${:.2} cross={:?}→{:?}",
            p.buy_volume_usd, p.imbalance_ratio() * 100.0, pending_impact_pct, net_profit_usd,
            sell_pool_addr, pool_addr);

        // Build cross-pool execution plan
        let token_path = vec![token_in, token_out, token_in];
        let pools_for_trade = vec![sell_pool, pool.clone()];
        let pool_refs: Vec<&Pool> = pools_for_trade.iter().collect();
        let amts = vec![
            step1.amount_out.to::<u128>().saturating_mul(99) / 100,
            step2.amount_out.to::<u128>().saturating_mul(99) / 100,
        ];
        let (targets, payloads, values) = build_multihop_steps(
            &pool_refs, &token_path, &amts, input_amount, self.contract_address,
        );

        let block = self.state.latest_block.load(Ordering::Relaxed);

        Some(Opportunity {
            strategy: StrategyType::OrderFlow,
            expected_profit: U256::from((net_profit_usd / eth_price * 1e18).max(0.0) as u128),
            gas_cost: U256::from(GAS_ESTIMATE as u128 * gas_price),
            transactions: vec![],
            target_block: block + 1,
            execution_plan: Some(ExecutionPlan {
                created_at: current_timestamp(),
                strategy_name: "OrderFlow_CrossPool".to_string(),
                expected_profit: U256::from((net_profit_usd / eth_price * 1e18).max(0.0) as u128),
                targets,
                payloads,
                values,
                flash_loan_amount: Some(input_amount),
                flash_loan_token: None,
            flash_loan_provider: None,
            }),
            mev_success_probability: Some(success_prob),
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        })
    }
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[async_trait]
impl Strategy for OrderFlowStrategy {
    fn name(&self) -> &str { "OrderFlow" }
    fn priority(&self) -> u8 { 6 }
    fn min_profit(&self) -> f64 { self.min_profit_usd }
    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::PendingTx, SignalCategory::NewBlock]
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::PendingTx(tx) => {
                info!("ORDER-FLOW: process_event(PendingTx)");
                self.analyze_transaction(tx).await
            }
            CollectorEvent::NewBlock(header) => {
                let block = header.number;
                self.maybe_cleanup(block);
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);

        let (token_in, token_out, amount_usd, pool_addr) =
            match self.analyze_swap_flow(tx, eth_price) {
                Some(r) => r,
                None => return Ok(None),
            };

        let block = self.state.latest_block.load(Ordering::Relaxed);

        // Update pressure tracking
        {
            let weth: Address = WETH.parse().unwrap_or(Address::ZERO);
            let target_token = if token_in == weth { token_out } else { token_in };
            let is_buy = token_in == weth; // Buying with WETH = buying the token

            let mut entry = self.pressure.entry(target_token).or_default();
            let p = entry.value_mut();
            if is_buy {
                p.buy_volume_usd += amount_usd;
            } else {
                p.sell_volume_usd += amount_usd;
            }
            p.pending_count += 1;
            p.last_block = block;
        }

        // Track large pending txs
        {
            let mut entry = self.large_pending.entry(pool_addr).or_default();
            if entry.value().len() < MAX_TRACKED_PER_TOKEN {
                entry.value_mut().push((token_in, token_out, amount_usd));
            }
        }

        // Check if accumulated pressure is enough to trigger
        let weth: Address = WETH.parse().unwrap_or(Address::ZERO);
        let target_token = if token_in == weth { token_out } else { token_in };
        let (base_fee, prio) = self.gas_oracle.get_fees();
        let gas_price = base_fee + prio;

        Ok(self.check_pressure_opportunity(target_token, pool_addr, gas_price, eth_price))
    }

    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> {
        Ok(None) // Order flow is transaction-driven
    }

    async fn estimate_gas_cost(&self, _: &Opportunity) -> Result<u64> {
        Ok(GAS_ESTIMATE)
    }
}
