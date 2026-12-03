//! Split Routing Strategy (DAG Execution)
//!
//! Implements "Split Routing" logic similar to 1inch/Paraswap.
//! Instead of a single path (A->B->C), it finds multiple paths and splits volume.

use alloy::primitives::{Address, Bytes, U256};
use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, info};

use crate::collector::CollectorEvent;
use crate::executor::encoder::SwapEncoder;
use crate::pricing::gas::GasOracle;
use crate::pricing::math::get_amount_out;
use crate::pricing::oracle::UsdOracle;
use crate::state::pool::PoolVariant;
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::executor::swap_encoder::build_multihop_steps;
use crate::pricing::impact::compute_pool_impact;
use crate::pricing::fee_calculator::detect_dex_fee;
use crate::types::{ExecutionPlan, Opportunity, PendingTransaction, PoolState, StrategyType};

// Constants
const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

pub struct SplitRouteStrategy {
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    contract_address: Address,
    min_profit_usd: f64,
}

impl SplitRouteStrategy {
    pub fn new(
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
        min_profit_usd: f64,
    ) -> Self {
        Self {
            state,
            gas_oracle,
            usd_oracle,
            contract_address,
            min_profit_usd,
        }
    }

    /// Core Logic: Find split routes for a given token pair
    async fn find_split_opportunity(
        &self,
        token_in: Address,
        amount_in: U256,
    ) -> Option<Opportunity> {
        let token_out = token_in; // Cyclic

        // 2. Find multiple paths (Real BFS/DFS now)
        let paths = self.find_distinct_paths(token_in, token_out, 3).await;
        if paths.is_empty() {
            return None;
        }

        // 3. Allocate volume (Naive allocation: equal split)
        let split_amount = amount_in / U256::from(paths.len());

        let mut total_profit = U256::ZERO;
        let mut all_targets = Vec::new();
        let mut all_payloads = Vec::new();
        let mut all_values = Vec::new();

        for path in paths {
            // Simulate execution for this split
            if let Some((profit, targets, payloads)) = self.simulate_path(&path, split_amount).await
            {
                if profit > U256::ZERO {
                    total_profit += profit;
                    all_targets.extend(targets);
                    all_payloads.extend(payloads);
                    all_values.extend(vec![U256::ZERO; path.len() - 1]);
                }
            }
        }

        if total_profit == U256::ZERO {
            return None;
        }

        // 4. Check profitability against gas
        let eth_price = self.usd_oracle.weth_usd().await.unwrap_or(self.usd_oracle.get_eth_price_usd().max(500.0));
        let profit_eth = (total_profit.to_string().parse::<f64>().unwrap_or(0.0)) / 1e18;
        let profit_usd = profit_eth * eth_price;

        if profit_usd < self.min_profit_usd {
            return None;
        }

        Some(Opportunity {
            strategy: StrategyType::CyclicArbitrage,
            expected_profit: total_profit,
            gas_cost: U256::from(500_000),
            transactions: vec![],
            target_block: self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed) + 1,
            execution_plan: Some(ExecutionPlan {
                created_at: 0,
                strategy_name: "SplitRoute".to_string(),
                expected_profit: total_profit,
                targets: all_targets,
                payloads: all_payloads,
                values: all_values,
            flash_loan_amount: Some(amount_in),
            flash_loan_token: None,
            flash_loan_provider: None,
            }),
            mev_success_probability: None,
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        })
    }

    /// Helper: Find N distinct paths from A to B using Graph
    async fn find_distinct_paths(
        &self,
        start: Address,
        end: Address,
        count: usize,
    ) -> Vec<Vec<Address>> {
        let graph = self.state.arb_graph.read().await;
        let node_map = &self.state.graph;

        let start_idx = match node_map.get(&start) {
            Some(idx) => *idx,
            None => return Vec::new(),
        };

        let mut paths = Vec::new();

        if start == end {
            // Cyclic: Find neighbors, then path back to start
            let neighbors: Vec<_> = graph.neighbors(start_idx).collect();
            for neighbor in neighbors {
                let sub_paths: Vec<Vec<_>> =
                    petgraph::algo::all_simple_paths(&*graph, neighbor, start_idx, 1, Some(3))
                        .take(count)
                        .collect();

                for sub_path in sub_paths {
                    let mut full_path = Vec::new();
                    full_path.push(start);
                    for idx in sub_path {
                        if let Some(addr) = graph.node_weight(idx) {
                            full_path.push(*addr);
                        }
                    }
                    paths.push(full_path);
                    if paths.len() >= count {
                        break;
                    }
                }
                if paths.len() >= count {
                    break;
                }
            }
        } else {
            // Linear
            let end_idx = match node_map.get(&end) {
                Some(idx) => *idx,
                None => return Vec::new(),
            };

            let raw_paths: Vec<Vec<_>> =
                petgraph::algo::all_simple_paths(&*graph, start_idx, end_idx, 1, Some(4))
                    .take(count)
                    .collect();

            for raw_path in raw_paths {
                let mut full_path = Vec::new();
                for idx in raw_path {
                    if let Some(addr) = graph.node_weight(idx) {
                        full_path.push(*addr);
                    }
                }
                paths.push(full_path);
            }
        }

        paths
    }

    /// Helper: Simulate a single path
    async fn simulate_path(
        &self,
        path: &[Address],
        amount_in: U256,
    ) -> Option<(U256, Vec<Address>, Vec<Bytes>)> {
        if path.len() < 2 {
            return None;
        }

        let graph = self.state.arb_graph.read().await;
        let node_map = &self.state.graph;

        let mut pools = Vec::new();
        for i in 0..path.len() - 1 {
            let token_a = path[i];
            let token_b = path[i + 1];
            let idx_a = *node_map.get(&token_a)?;
            let idx_b = *node_map.get(&token_b)?;
            let edge_idx = graph.find_edge(idx_a, idx_b)?;
            let pool_addr = *graph.edge_weight(edge_idx)?;
            pools.push(pool_addr);
        }

        let mut current_amount = amount_in;
        let mut targets = Vec::new();
        let mut payloads = Vec::new();

        for i in 0..pools.len() {
            let pool_addr = pools[i];
            let pool = self.state.pools.get(&pool_addr)?;
            let token_in = path[i];
            let token_out = path[i + 1]; // Next token

            // Calculate Amount Out
            let amount_in_u128: u128 = current_amount.try_into().ok()?;
            let amount_out_u128 = get_amount_out(&pool, amount_in_u128, token_in, token_out);
            if amount_out_u128 == 0 {
                return None;
            }
            let amount_out = U256::from(amount_out_u128);

            // Determine Recipient
            let recipient = if i == pools.len() - 1 {
                self.contract_address
            } else {
                pools[i + 1] // Next pool address
            };

            // Encode
            targets.push(pool_addr);
            let payload = match &pool.variant {
                PoolVariant::UniswapV2(_) => {
                    let (amount0_out, amount1_out) = if pool.token0 == token_out {
                        (amount_out, U256::ZERO)
                    } else {
                        (U256::ZERO, amount_out)
                    };
                    SwapEncoder::encode_uniswap_v2_swap(
                        amount0_out,
                        amount1_out,
                        recipient,
                        Bytes::new(),
                    )
                }
                PoolVariant::UniswapV3(_) => {
                    let zero_for_one = pool.token0 == token_in;
                    SwapEncoder::encode_uniswap_v3_swap(
                        recipient,
                        zero_for_one,
                        current_amount.try_into().unwrap_or(0),
                        if zero_for_one {
                            U256::from(4295128739u128)
                        } else {
                            U256::MAX
                        },
                        Bytes::new(),
                    )
                }
                _ => return None,
            };
            payloads.push(payload);
            current_amount = amount_out;
        }

        // Profit calculation (if cyclic)
        let profit = if path.first() == path.last() {
            if current_amount > amount_in {
                current_amount - amount_in
            } else {
                U256::ZERO
            }
        } else {
            current_amount // Just return output amount
        };

        Some((profit, targets, payloads))
    }
}

#[async_trait]
impl Strategy for SplitRouteStrategy {
    fn name(&self) -> &str {
        "Split Routing (DAG)"
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::PoolUpdate(update) => {
                // Get the updated pool token pair
                let (token0, token1, _src_r0, _src_r1, _src_addr) = {
                    let pool = match self.state.pools.get(&update.address) {
                        Some(p) => p,
                        None => return Ok(None),
                    };
                    let (r0, r1) = pool.get_virtual_reserves();
                    if r0 < 1000 || r1 < 1000 { return Ok(None); }
                    (pool.token0, pool.token1, r0, r1, pool.address)
                };
                // Find all pools with the same pair
                let mut same_pair: Vec<(Address, u128, u128, f64)> = Vec::new();
                for pool_ref in self.state.pools.iter() {
                    let p = pool_ref.value();
                    if (p.token0 == token0 && p.token1 == token1) || (p.token0 == token1 && p.token1 == token0) {
                        let (r0, r1) = p.get_virtual_reserves();
                        if r0 > 1000 && r1 > 1000 {
                            let price = if p.token0 == token0 { r1 as f64 / r0 as f64 } else { r0 as f64 / r1 as f64 };
                            same_pair.push((p.address, r0, r1, price));
                        }
                    }
                }
                // Need 2+ pools to split
                if same_pair.len() < 2 { return Ok(None); }
                // Sort by price
                same_pair.sort_by(|a, b| a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal));
                let cheapest = &same_pair[0];
                let dearest = &same_pair[same_pair.len()-1];
                let spread_bps = (dearest.3 - cheapest.3) / dearest.3 * 10000.0;
                if spread_bps < 5.0 { return Ok(None); }
                if spread_bps > 500.0 { return Ok(None); } // spread cap: >5% = stale reserves
                // Estimate profit from splitting: buy on cheapest, sell on dearest
                let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
                let (base_fee, prio) = self.gas_oracle.get_fees();
                let gas_price = base_fee + prio;
                let gas_eth = (350_000u128 * gas_price) as f64 / 1e18;
                let trade_eth = 0.5; // 0.5 ETH notional
                let net_eth = trade_eth * spread_bps / 10000.0 - gas_eth;
                let net_usd = net_eth * eth_price;
                if net_usd < self.min_profit_usd { return Ok(None); }
                if net_usd > 10000.0 { return Ok(None); } // sanity cap
                // Simulation verification
                let flash_sim = U256::from(100_000_000_000_000_000u128);
                {
                    let weth_a: Address = WETH.into();
                    let bp = match self.state.pools.get(&cheapest.0) {
                        Some(r) => r.clone(), None => return Ok(None),
                    };
                    let sp = match self.state.pools.get(&dearest.0) {
                        Some(r) => r.clone(), None => return Ok(None),
                    };
                    let (first_p, second_p) = if token0 == weth_a {
                        (sp.clone(), bp.clone())
                    } else if token1 == weth_a {
                        (bp.clone(), sp.clone())
                    } else { return Ok(None); };
                    let f1 = detect_dex_fee(&first_p).basis_points();
                    let s1 = match compute_pool_impact(&first_p, flash_sim, weth_a, f1) {
                        Some(imp) => imp.amount_out, None => return Ok(None),
                    };
                    let mid_tok = if first_p.token0 == weth_a { first_p.token1 } else { first_p.token0 };
                    let f2 = detect_dex_fee(&second_p).basis_points();
                    let s2 = match compute_pool_impact(&second_p, s1, mid_tok, f2) {
                        Some(imp) => imp.amount_out, None => return Ok(None),
                    };
                    if s2 <= flash_sim {
                        debug!("SPLIT-SIMFAIL: {:.1}bps spread, sim loss", spread_bps);
                        return Ok(None);
                    }
                }
                info!("SPLIT-ROUTE-SIM-OK: pools={} spread={:.1}bps net=${:.2} buy={:?} sell={:?}", same_pair.len(), spread_bps, net_usd, cheapest.0, dearest.0);
                let profit_wei = U256::from((net_eth.max(0.0) * 1e18) as u128);
                let gas_cost_wei = U256::from(350_000u128 * gas_price);
                let block = self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed);
                Ok(Some(Opportunity {
                    strategy: StrategyType::CyclicArbitrage,
                    expected_profit: profit_wei,
                    gas_cost: gas_cost_wei,
                    transactions: vec![],
                    target_block: block + 1,
                    execution_plan: {
                        let weth_a: Address = WETH.into();
                        let buy_c = match self.state.pools.get(&cheapest.0) {
                            Some(r) => r.clone(),
                            None => return Ok(None),
                        };
                        let sell_c = match self.state.pools.get(&dearest.0) {
                            Some(r) => r.clone(),
                            None => return Ok(None),
                        };

                        let (tp, po) = if token0 == weth_a {
                            (vec![weth_a, token1, weth_a], vec![sell_c.clone(), buy_c.clone()])
                        } else if token1 == weth_a {
                            (vec![weth_a, token0, weth_a], vec![buy_c.clone(), sell_c.clone()])
                        } else { return Ok(None); };

                        let fa = U256::from(100_000_000_000_000_000u128);
                        let pr: Vec<&crate::state::pool::Pool> = po.iter().collect();
                        let am = vec![1u128; po.len()];
                        let (tg, pl, vl) = build_multihop_steps(&pr, &tp, &am, fa, self.contract_address);

                        Some(ExecutionPlan {
                            created_at: 0,
                            strategy_name: "SplitRoute".to_string(),
                            expected_profit: profit_wei,
                            targets: tg,
                            payloads: pl,
                            values: vl,
                            flash_loan_amount: Some(fa),
                            flash_loan_token: None,
            flash_loan_provider: None,
                        })
                    },
                    mev_success_probability: Some(0.4),
                    jit_bundle_data: None,
            sandwich_bundle_data: None,
                }))
            }
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> {
        // Try WETH cycles at multiple amounts for split routing
        let amounts = [
            U256::from(100_000_000_000_000_000u128),   // 0.1 ETH
            U256::from(500_000_000_000_000_000u128),   // 0.5 ETH
            U256::from(1_000_000_000_000_000_000u128), // 1 ETH
            U256::from(3_000_000_000_000_000_000u128), // 3 ETH
        ];
        for amount in amounts {
            if let Some(opp) = self.find_split_opportunity(WETH, amount).await {
                return Ok(Some(opp));
            }
        }
        Ok(None)
    }

    fn min_profit(&self) -> f64 {
        self.min_profit_usd
    }

    async fn estimate_gas_cost(&self, _opportunity: &Opportunity) -> Result<u64> {
        Ok(500_000)
    }
}

