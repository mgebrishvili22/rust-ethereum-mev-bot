//! Governance Arbitrage Strategy — Monitors governance proposals and votes.
//!
//! Detects price-moving governance events (parameter changes, treasury actions,
//! emission schedule changes) and trades the token before the market prices
//! the governance outcome.
//!
//! Key signals:
//! - New proposal creation (queued parameter changes)
//! - Vote threshold crossing (proposal likely to pass/fail)
//! - Execution of passed proposals (immediate price impact)

use alloy::primitives::{Address, U256};
use async_trait::async_trait;
use anyhow::Result;
use dashmap::DashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tracing::{debug, info};

use crate::collector::CollectorEvent;
use crate::opportunity_engine::SignalCategory;
use crate::executor::swap_encoder::build_multihop_steps;
use crate::pricing::gas::GasOracle;
use crate::pricing::impact::compute_pool_impact;
use crate::pricing::fee_calculator::detect_dex_fee;
use crate::pricing::oracle::UsdOracle;
use crate::state::pool::Pool;
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::types::{ExecutionPlan, Opportunity, PendingTransaction, PoolState, StrategyType};

const WETH: &str = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";
const GAS_ESTIMATE: u64 = 350_000;

/// Known governance contracts → underlying token → description
const GOVERNANCE_TARGETS: &[(&str, &str, &str)] = &[
    // Governor Bravo contracts and their tokens
    // Compound Governor → COMP
    ("0xc0Da02939E1441F497fd74F78cE7Decb17B66529", "0xc00e94Cb662C3520282E6f5717214004A7f26888", "Compound"),
    // Uniswap Governor → UNI
    ("0x408ED6354d4973f66138C91495F2f2FCbd8724C3", "0x1f9840a85d5aF5bf1D1762F925BDADdC4201F984", "Uniswap"),
    // Aave Governor V2 → AAVE
    ("0xEC568fffba86c094cf06b22134B23074DFE2252c", "0x7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9", "Aave"),
    // ENS Governor → ENS
    ("0x323A76243638697EF13f23D0Ea4b2aBbb4538F8e", "0xC18360217D8F7Ab5e7c516566761Ea12Ce7F9D72", "ENS"),
];

/// ProposalCreated event signature
const PROPOSAL_CREATED_SIG: &str = "ProposalCreated(uint256,address,address[],uint256[],string[],bytes[],uint256,uint256,string)";
/// ProposalExecuted event signature
const PROPOSAL_EXECUTED_SIG: &str = "ProposalExecuted(uint256)";
/// VoteCast event signature
const VOTE_CAST_SIG: &str = "VoteCast(address,uint256,uint8,uint256,string)";

/// Known function selectors for governance actions
const PROPOSE_SELECTOR: [u8; 4] = [0xda, 0x95, 0x69, 0x1a]; // propose()
const EXECUTE_SELECTOR: [u8; 4] = [0xfe, 0x0d, 0x94, 0xa1]; // execute()
const QUEUE_SELECTOR: [u8; 4] = [0xde, 0xa1, 0x60, 0x85]; // queue()
const CAST_VOTE_SELECTOR: [u8; 4] = [0x56, 0x78, 0x13, 0x88]; // castVote()

/// Tracking state for each governance contract
#[derive(Debug, Clone)]
struct GovernanceState {
    token: Address,
    name: String,
    /// Pending proposals (proposal_id → is_passing)
    proposals: Vec<(U256, bool)>,
    /// Last activity block
    last_activity: u64,
}

/// Governance Arbitrage Strategy
pub struct GovernanceArbStrategy {
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    contract_address: Address,
    min_profit_usd: f64,
    /// Governor contract → state
    gov_state: Arc<DashMap<Address, GovernanceState>>,
    /// Governor addresses for fast lookup
    gov_addresses: Vec<Address>,
}

impl GovernanceArbStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        let mut gov_addresses = Vec::new();
        let gov_state = Arc::new(DashMap::new());

        for (gov, tok, name) in GOVERNANCE_TARGETS {
            if let (Ok(g), Ok(t)) = (gov.parse::<Address>(), tok.parse::<Address>()) {
                gov_addresses.push(g);
                gov_state.insert(g, GovernanceState {
                    token: t,
                    name: name.to_string(),
                    proposals: Vec::new(),
                    last_activity: 0,
                });
            }
        }

        info!("   Governance Arb strategy initialized ({} protocols, min_profit: ${:.2})",
            gov_addresses.len(), min_profit_usd);

        Self {
            state,
            gas_oracle,
            usd_oracle,
            contract_address,
            min_profit_usd,
            gov_state,
            gov_addresses,
        }
    }

    /// Find the best liquidity pool for a governance token.
    /// Uses centralized pool_graph for O(k) lookup instead of O(n) scan.
    fn find_best_pool(&self, token: Address) -> Option<Address> {
        let weth: Address = WETH.parse().ok()?;
        let mut best_addr = Address::ZERO;
        let mut best_liq = 0u128;

        // Phase 2: Use pool_graph for O(k) pair lookup
        let candidate_pools = {
            let graph = self.state.pool_graph.read();
            graph.pools_for_pair(&weth, &token)
        };

        for pool_addr in candidate_pools {
            if let Some(p) = self.state.pools.get(&pool_addr) {
                let (r0, r1) = p.get_virtual_reserves();
                let weth_reserve = if p.token0 == weth { r0 } else { r1 };
                if weth_reserve > best_liq {
                    best_liq = weth_reserve;
                    best_addr = pool_addr;
                }
            }
        }

        if best_addr == Address::ZERO { None } else { Some(best_addr) }
    }

    /// Analyze a governance tx and produce an opportunity if profitable
    fn analyze_gov_tx(
        &self,
        gov_addr: Address,
        action: GovAction,
    ) -> Option<Opportunity> {
        let gov = self.gov_state.get(&gov_addr)?;
        let token = gov.token;
        let protocol_name = gov.name.clone();
        drop(gov);

        let pool_addr = self.find_best_pool(token)?;
        let pool = self.state.pools.get(&pool_addr)?.clone();

        let weth: Address = WETH.parse().ok()?;
        let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);

        // Estimate price impact based on action type
        let (direction, impact_bps) = match action {
            GovAction::ProposalCreated => {
                // New proposals usually slightly negative (uncertainty)
                ("sell", 10.0_f64)
            }
            GovAction::ProposalExecuted => {
                // Executions are usually positive (certainty, often bullish)
                ("buy", 30.0)
            }
            GovAction::VoteCast => {
                // Votes crossing threshold → positive signal
                ("buy", 15.0)
            }
            GovAction::Queued => {
                // Queued = passing → positive signal
                ("buy", 20.0)
            }
        };

        // Calculate trade size based on pool depth (max 1% of WETH reserves)
        let (r0, r1) = pool.get_virtual_reserves();
        let weth_reserve = if pool.token0 == weth { r0 } else { r1 };
        let max_trade_eth = (weth_reserve as f64 / 1e18) * 0.01;
        let trade_eth = max_trade_eth.min(2.0).max(0.1); // 0.1-2 ETH range
        let trade_amount = U256::from((trade_eth * 1e18) as u128);

        // Simulate the trade
        let fee_bps = detect_dex_fee(&pool).basis_points();
        let token_in = if direction == "buy" { weth } else { token };
        let result = compute_pool_impact(&pool, trade_amount, token_in, fee_bps)?;

        if result.amount_out.is_zero() { return None; }

        // Expected profit = trade_size * expected_impact - gas - slippage
        let expected_profit_raw = trade_eth * eth_price * impact_bps / 10_000.0;
        let (base_fee, prio) = self.gas_oracle.get_fees();
        let gas_price = base_fee + prio;
        let gas_cost_eth = (GAS_ESTIMATE as u128 * gas_price) as f64 / 1e18;
        let gas_cost_usd = gas_cost_eth * eth_price;
        let slippage_cost = trade_eth * eth_price * 0.003; // 30bps estimated slippage

        let net_profit_usd = expected_profit_raw - gas_cost_usd - slippage_cost;
        if net_profit_usd < self.min_profit_usd { return None; }
        if net_profit_usd > 50_000.0 { return None; } // Sanity cap

        info!("GOV-ARB: {} {:?} dir={} impact={:.0}bps profit=${:.2}",
            protocol_name, action, direction, impact_bps, net_profit_usd);

        let block = self.state.latest_block.load(Ordering::Relaxed);

        // Build actual execution calldata
        let token_path = if direction == "buy" {
            vec![weth, token]
        } else {
            vec![token, weth]
        };
        let pool_refs: Vec<&Pool> = vec![&pool];
        let amts = vec![result.amount_out.to::<u128>().saturating_mul(99) / 100];
        let (targets, payloads, values) = build_multihop_steps(
            &pool_refs, &token_path, &amts, trade_amount, self.contract_address,
        );

        // Dynamic success probability: varies by governance action type
        let (base_fee_gas, prio_gas) = self.gas_oracle.get_fees();
        let gas_gwei = (base_fee_gas + prio_gas) as f64 / 1e9;
        let action_confidence = match action {
            GovAction::ProposalExecuted => 0.50, // Most certain — already passed
            GovAction::Queued => 0.40,           // Queued = likely going through
            GovAction::VoteCast => 0.25,         // Vote doesn't guarantee outcome
            GovAction::ProposalCreated => 0.15,  // Most uncertain
        };
        let competition_factor: f64 = if gas_gwei > 100.0 { 0.4 }
            else if gas_gwei > 50.0 { 0.6 }
            else if gas_gwei > 20.0 { 0.8 }
            else { 1.0 };
        let success_prob = (action_confidence * competition_factor).clamp(0.05_f64, 0.55);

        Some(Opportunity {
            strategy: StrategyType::GovernanceArb,
            expected_profit: U256::from((net_profit_usd / eth_price * 1e18) as u128),
            gas_cost: U256::from(GAS_ESTIMATE as u128 * gas_price),
            transactions: vec![],
            target_block: block + 1,
            execution_plan: Some(ExecutionPlan {
                created_at: current_timestamp(),
                strategy_name: format!("Gov-{}", protocol_name),
                expected_profit: U256::from((net_profit_usd / eth_price * 1e18) as u128),
                targets,
                payloads,
                values,
                flash_loan_amount: None,
                flash_loan_token: None,
            flash_loan_provider: None,
            }),
            mev_success_probability: Some(success_prob),
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        })
    }
}

#[derive(Debug, Clone, Copy)]
enum GovAction {
    ProposalCreated,
    ProposalExecuted,
    VoteCast,
    Queued,
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[async_trait]
impl Strategy for GovernanceArbStrategy {
    fn name(&self) -> &str { "GovernanceArb" }
    fn priority(&self) -> u8 { 2 } // Low priority — event-driven
    fn min_profit(&self) -> f64 { self.min_profit_usd }
    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::PendingTx]
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        // V45: Forward PendingTx events to analyze_transaction (main loop only calls process_event)
        match event {
            CollectorEvent::PendingTx(tx) => {
                info!("GOV-ARB: process_event(PendingTx)");
                self.analyze_transaction(tx).await
            }
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        let to_addr = match tx.to {
            Some(addr) => addr,
            None => return Ok(None),
        };

        // Check if this tx targets a known governance contract
        if !self.gov_addresses.contains(&to_addr) {
            return Ok(None);
        }

        // Decode function selector
        let input = &tx.input;
        if input.len() < 4 { return Ok(None); }

        let selector: [u8; 4] = [input[0], input[1], input[2], input[3]];

        let action = match selector {
            s if s == PROPOSE_SELECTOR => {
                debug!("GOV: Proposal created on {:?}", to_addr);
                GovAction::ProposalCreated
            }
            s if s == EXECUTE_SELECTOR => {
                debug!("GOV: Proposal executed on {:?}", to_addr);
                GovAction::ProposalExecuted
            }
            s if s == QUEUE_SELECTOR => {
                debug!("GOV: Proposal queued on {:?}", to_addr);
                GovAction::Queued
            }
            s if s == CAST_VOTE_SELECTOR => {
                debug!("GOV: Vote cast on {:?}", to_addr);
                GovAction::VoteCast
            }
            _ => return Ok(None),
        };

        // Update activity tracking
        let block = self.state.latest_block.load(Ordering::Relaxed);
        if let Some(mut gov) = self.gov_state.get_mut(&to_addr) {
            gov.last_activity = block;
        }

        Ok(self.analyze_gov_tx(to_addr, action))
    }

    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> {
        Ok(None) // Not pool-driven
    }

    async fn estimate_gas_cost(&self, _: &Opportunity) -> Result<u64> {
        Ok(GAS_ESTIMATE)
    }
}
