use async_trait::async_trait;
use anyhow::Result;
use alloy::primitives::{Address, U256};
use alloy::providers::RootProvider;
use alloy::transports::http::{Client, Http};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tracing::info;

use crate::collector::CollectorEvent;
use crate::executor::swap_encoder::build_non_v4_multihop_steps;
use crate::opportunity_engine::SignalCategory;
use crate::pricing::gas::GasOracle;
use crate::pricing::oracle::UsdOracle;
use crate::simulator::RevmSimulator;
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::types::{ExecutionPlan, GasCostUnit, Opportunity, PendingTransaction, StrategyType};

pub struct SandwichStrategy {
    min_profit_usd: f64,
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    simulator: RevmSimulator,
    contract_address: Address,
}

impl SandwichStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        provider: Arc<RootProvider>,
        contract_address: Address,
    ) -> Self {
        let latest_block = state.latest_block.load(Ordering::Relaxed);
        Self {
            min_profit_usd,
            state,
            gas_oracle,
            usd_oracle,
            simulator: RevmSimulator::new(provider, latest_block),
            contract_address,
        }
    }

    async fn analyze_swap_tx(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        let Some(intent) = tx.decoded_intent.as_ref() else {
            // Raw router calldata is not executable inside our packed-call contract context.
            return Ok(None);
        };
        if intent.path.len() < 2 {
            return Ok(None);
        }

        // Ensure target pair exists in known pool universe.
        let candidate_pool_ids = self
            .state
            .find_all_pool_ids_for_pair(&intent.token_in, &intent.token_out);
        if candidate_pool_ids.len() < 2 {
            return Ok(None);
        }

        let sim_result = self.simulator.simulate_transaction(tx)?;
        if !sim_result.success {
            return Ok(None);
        }

        // Conservative heuristic: 5 bps gross edge on victim amount.
        let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
        let token_in_decimals = if intent.token_in == alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48")
            || intent.token_in == alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7")
        {
            6
        } else {
            18
        };
        let notional = intent.amount_in.to::<u128>() as f64 / 10f64.powi(token_in_decimals);
        let gross = if token_in_decimals == 6 {
            notional * 0.0005
        } else {
            notional * 0.0005 * eth_price
        };
        // The victim pays its own gas. Estimate the executor's bundle transaction.
        let our_gas_units = 450_000u64;
        let (base_fee, priority_fee) = self.gas_oracle.get_fees();
        let next_block_gas_price = base_fee
            .saturating_add(base_fee / 8)
            .saturating_add(1)
            .saturating_add(priority_fee);
        let gas_cost_est = our_gas_units as f64 * next_block_gas_price as f64 / 1e18 * eth_price;
        let net = gross - gas_cost_est;
        if net < crate::pricing::profit::effective_min_net_profit_usd(self.min_profit_usd) {
            return Ok(None);
        }

        let first = candidate_pool_ids[0];
        let second = match candidate_pool_ids.iter().copied().find(|p| *p != first) {
            Some(v) => v,
            None => return Ok(None),
        };
        let Some(pool_a) = self.state.get_pool_by_id(&first) else {
            return Ok(None);
        };
        let Some(pool_b) = self.state.get_pool_by_id(&second) else {
            return Ok(None);
        };

        // Keep probe sizing conservative to avoid balancer flash-loan rejects.
        let amount_in = intent
            .amount_in
            .max(U256::from(1_000_000_000_000_000u128))
            .min(U256::from(5_000_000_000_000_000u128));
        let token_path = vec![intent.token_in, intent.token_out, intent.token_in];
        let out1_min = amount_in.to::<u128>() * 95 / 100;
        let out2_min = amount_in.to::<u128>() * 95 / 100;
        let slippage = vec![out1_min, out2_min];
        let pools_ref = vec![&pool_a, &pool_b];
        let Some((targets, payloads, values)) = build_non_v4_multihop_steps(
            &pools_ref,
            &token_path,
            &slippage,
            amount_in,
            self.contract_address,
        ) else {
            return Ok(None);
        };

        // Convert coarse USD edge to wei for the existing executor interfaces.
        let expected_profit = U256::from(((gross.max(0.0) / eth_price) * 1e18) as u128);
        if expected_profit.is_zero() {
            return Ok(None);
        }
        let plan = ExecutionPlan {
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            strategy_name: "Sandwich".to_string(),
            expected_profit,
            targets,
            payloads,
            values,
            flash_loan_amount: Some(amount_in),
            flash_loan_token: Some(intent.token_in),
            token_path: vec![],
                        flash_loan_provider: None,
        };

        info!("Sandwich candidate tx={:?} pool_count={}", tx.hash, candidate_pool_ids.len());
        Ok(Some(Opportunity {
            strategy: StrategyType::Sandwich,
            expected_profit,
            gas_cost: U256::from(our_gas_units),
            gas_cost_unit: GasCostUnit::GasUnits,
            target_block: self.state.latest_block.load(Ordering::Relaxed).saturating_add(1),
            transactions: vec![tx.clone()],
            execution_plan: Some(plan),
            mev_success_probability: None,
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        }))
    }
}

#[async_trait]
impl Strategy for SandwichStrategy {
    fn name(&self) -> &str { "Sandwich Attack" }

    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::PendingTx]
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::NewBlock(header) => {
                self.simulator.reset_for_block(header.number);
                Ok(None)
            }
            CollectorEvent::PendingTx(tx) => self.analyze_swap_tx(tx).await,
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        self.analyze_swap_tx(tx).await
    }

    async fn analyze_pools(&self, _pools: &[crate::types::PoolState]) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    fn min_profit(&self) -> f64 { self.min_profit_usd }
    async fn estimate_gas_cost(&self, _opportunity: &Opportunity) -> Result<u64> { Ok(450_000) }
}
