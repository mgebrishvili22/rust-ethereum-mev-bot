use async_trait::async_trait;
use anyhow::Result;
use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::transports::http::{Client, Http};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info};

use crate::executor::swap_encoder::build_multihop_steps;
use crate::opportunity_engine::SignalCategory;
use crate::pricing::fee_calculator::detect_dex_fee;
use crate::pricing::impact::compute_pool_impact;
use crate::state::ondemand::{discover_pools_for_path, hydrate_pool_ondemand, OnDemandTelemetry};
use crate::state::pool::Pool;
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::types::{ExecutionPlan, GasCostUnit, Opportunity, PendingTransaction, StrategyType};

pub struct JitStrategy {
    state: Arc<State>,
    provider: Arc<RootProvider>,
    contract_address: Address,
    min_amount_eth: U256,
}

impl JitStrategy {
    pub fn new(
        state: Arc<State>, 
        provider: Arc<RootProvider>,
        contract_address: Address
    ) -> Self {
        let min_amount_eth = std::env::var("JIT_MIN_AMOUNT_ETH")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .map(|v| v.clamp(0.01, 10.0))
            .unwrap_or(0.2);
        let min_amount_wei = (min_amount_eth * 1e18) as u128;

        Self {
            state,
            provider,
            contract_address,
            min_amount_eth: U256::from(min_amount_wei),
        }
    }

    fn calculate_optimal_ticks(&self, _pool: Address) -> (i32, i32) {
        let current_tick = 200000;
        let tick_spacing = 60;
        (current_tick - tick_spacing, current_tick + tick_spacing)
    }

    fn calculate_liquidity_amount(&self, amount_in: U256) -> U256 {
        amount_in
    }

    fn calculate_fee_revenue(&self, amount_in: U256, fee_tier: u32) -> U256 {
        amount_in
            .checked_mul(U256::from(fee_tier))
            .unwrap_or_default()
            .checked_div(U256::from(1_000_000))
            .unwrap_or_default()
    }

    fn is_supported_flash_token(token: Address) -> bool {
        // Conservative allowlist across Balancer/Aave paths used by current executor.
        const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        const USDC: Address = alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        const USDT: Address = alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7");
        const DAI: Address = alloy::primitives::address!("6B175474E89094C44Da98b954EedeAC495271d0F");
        const WBTC: Address = alloy::primitives::address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
        const GHO: Address = alloy::primitives::address!("40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f");
        matches!(token, WETH | USDC | USDT | DAI | WBTC | GHO)
    }

    fn apply_slippage(amount: U256, slippage_bps: u32) -> Option<u128> {
        if amount > U256::from(u128::MAX) {
            return None;
        }
        let amount_u128 = amount.to::<u128>();
        let bps = slippage_bps.min(9_500) as u128;
        Some(amount_u128.saturating_mul(10_000u128.saturating_sub(bps)) / 10_000)
    }

    fn two_hop_intermediate_mins(
        pool_a: &Pool,
        pool_b: &Pool,
        token_in: Address,
        token_mid: Address,
        amount_in: U256,
    ) -> Option<Vec<u128>> {
        let fee_a = detect_dex_fee(pool_a).basis_points();
        let step1 = compute_pool_impact(pool_a, amount_in, token_in, fee_a)?;
        if step1.amount_out.is_zero() {
            return None;
        }
        let fee_b = detect_dex_fee(pool_b).basis_points();
        let step2 = compute_pool_impact(pool_b, step1.amount_out, token_mid, fee_b)?;
        if step2.amount_out.is_zero() {
            return None;
        }

        let out1_min = Self::apply_slippage(step1.amount_out, 180)?;
        let out2_min = Self::apply_slippage(step2.amount_out, 180)?;
        Some(vec![out1_min, out2_min])
    }
}

#[async_trait]
impl Strategy for JitStrategy {
    fn name(&self) -> &'static str { "JitLiquidity" }

    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::PendingTx]
    }

    async fn process_event(&self, event: &crate::collector::CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            crate::collector::CollectorEvent::PendingTx(tx) => self.analyze_transaction(tx).await,
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        let Some(intent) = &tx.decoded_intent else {
            return Ok(None);
        };
        
        // Log ALL decoded txs that JIT receives
        info!("JIT received tx={:?} path={:?} amount_in={}", 
            tx.hash, intent.path, intent.amount_in);
        
        // V3: Accept ANY amount >= 0.001 ETH (very aggressive)
        // The funnel will filter out unprofitable ones
        if intent.amount_in < U256::from(1_000_000_000_000_000u128) { // 0.001 ETH
            return Ok(None);
        }
        
        if intent.path.len() < 2 {
            info!("JIT skip: path too short len={}", intent.path.len());
            return Ok(None);
        }
        
        // Skip same-token swaps (USDC→USDC, USDT→USDT) - these are transfers, not swaps
        if intent.token_in == intent.token_out {
            debug!("JIT skip: same-token swap {:?}->{:?}", intent.token_in, intent.token_out);
            return Ok(None);
        }
        
        // V2: Accept ANY token, not just flash-loanable ones
        // The flash loan will be taken in the token we need
        let token_in = intent.token_in;
        
        info!("JIT evaluating tx={:?} route={:?}->{:?} amount={} wei", 
            tx.hash, intent.token_in, intent.token_out, intent.amount_in);

        // V2: More aggressive profit check
        let liquidity_needed = self.calculate_liquidity_amount(intent.amount_in);
        
        // V2: Find pools, hydrate if not found
        let mut candidate_pool_ids = self
            .state
            .find_all_pool_ids_for_pair(&intent.token_in, &intent.token_out);
        
        // V3: If no pools found, discover on-demand
        if candidate_pool_ids.is_empty() {
            info!("JIT: No pools found, discovering on-demand for {:?}<->{:?}", 
                intent.token_in, intent.token_out);
            
            let telemetry = OnDemandTelemetry::new();
            let path = vec![intent.token_in, intent.token_out];
            let _ = discover_pools_for_path(&self.provider, self.state.as_ref(), &path, &telemetry).await;
            
            candidate_pool_ids = self.state.find_all_pool_ids_for_pair(&intent.token_in, &intent.token_out);
            
            if candidate_pool_ids.is_empty() {
                info!("JIT skip: no pools found after on-demand discovery");
                return Ok(None);
            }
        }
        
        if candidate_pool_ids.len() < 2 {
            info!("JIT: found {} pools, need 2 for jit. Searching more pools...", candidate_pool_ids.len());
            // Try to find more by expanding search
            let more_pool_ids = self.state.find_all_pool_ids_for_pair(&intent.token_out, &intent.token_in);
            for p_id in more_pool_ids {
                if !candidate_pool_ids.contains(&p_id) {
                    candidate_pool_ids.push(p_id);
                }
            }
        }
        
        if candidate_pool_ids.len() < 2 {
            info!("JIT skip: only {} pools found for {:?}<->{:?}", 
                candidate_pool_ids.len(), intent.token_in, intent.token_out);
            return Ok(None);
        }
        
        info!("JIT found {} pools for pair", candidate_pool_ids.len());
        
        let first_id = candidate_pool_ids[0];
        let second_id = match candidate_pool_ids.iter().copied().find(|p| *p != first_id) {
            Some(v) => v,
            None => return Ok(None),
        };
        let Some(pool_a) = self.state.get_pool_by_id(&first_id) else {
            return Ok(None);
        };
        let Some(pool_b) = self.state.get_pool_by_id(&second_id) else {
            return Ok(None);
        };

        let amount_in = liquidity_needed
            .max(U256::from(1_000_000_000_000_000u128))
            .min(U256::from(5_000_000_000_000_000u128));
        let token_path = vec![intent.token_in, intent.token_out, intent.token_in];
        let Some(slippage) = Self::two_hop_intermediate_mins(
            &pool_a,
            &pool_b,
            intent.token_in,
            intent.token_out,
            amount_in,
        ) else {
            return Ok(None);
        };
        let pools_ref = vec![&pool_a, &pool_b];
        let (targets, payloads, values) = build_multihop_steps(
            &pools_ref,
            &token_path,
            &slippage,
            amount_in,
            self.contract_address,
        );
        if targets.is_empty() || payloads.is_empty() || values.is_empty() {
            return Ok(None);
        }

        // V2: Use estimated profit
        let estimated_profit = intent.amount_in / U256::from(1000); // Rough estimate
        
        info!("JIT opportunity tx={:?} profit_wei={} flash_amount={}", 
            tx.hash, estimated_profit, amount_in);
        
        let plan = ExecutionPlan {
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            strategy_name: "JitLiquidity".to_string(),
            expected_profit: estimated_profit,
            targets,
            payloads,
            values,
            flash_loan_amount: Some(amount_in),
            flash_loan_token: Some(intent.token_in),
            token_path: vec![],
                        flash_loan_provider: None,
        };

        Ok(Some(Opportunity {
            strategy: StrategyType::JitLiquidity,
            expected_profit: estimated_profit,
            gas_cost: U256::ZERO,
            gas_cost_unit: GasCostUnit::Wei,
            transactions: vec![tx.clone()],
            target_block: self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed).saturating_add(1),
            execution_plan: Some(plan),
            mev_success_probability: None,
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        }))
    }

    async fn analyze_pools(&self, _pools: &[crate::types::PoolState]) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    fn min_profit(&self) -> f64 { 10.0 }
    async fn estimate_gas_cost(&self, _opportunity: &Opportunity) -> Result<u64> { Ok(400_000) }
}
