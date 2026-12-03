//! NFT Arbitrage Strategy — Monitors NFT floor prices and detects arbitrage.
//!
//! Tracks ERC-721/1155 floor prices across major marketplaces (events only)
//! and identifies instant-flip opportunities when a listed price is
//! significantly below the collection floor / recent sales.
//!
//! This strategy generates MEV opportunities when NFT trades create
//! arbitrageable conditions in related token pools (e.g., BAYC → APE token).

use alloy::primitives::{Address, U256};
use async_trait::async_trait;
use anyhow::Result;
use dashmap::DashMap;
use std::sync::atomic::Ordering;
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
const GAS_ESTIMATE: u64 = 400_000;

/// Known NFT-linked tokens  (collection_address → governance/utility token)
const NFT_TOKEN_PAIRS: &[(&str, &str)] = &[
    // BAYC → APE
    ("0xBC4CA0EdA7647A8aB7C2061c2E118A18a936f13D", "0x4d224452801ACEd8B2F0aebE155379bb5D594381"),
    // Pudgy Penguins → PENGU (token: 0xa9e8ACf069C58aEc8B9765f9f3cF89DB1c6fC0c1)
    // FIX B-8b: Previous mapping used WBTC address (0x2260...) which was WRONG.
    // PENGU token: 0xa9e8ACf069C58aEc8B9765f9f3cF89DB1c6fC0c1 (verify before enabling)
    // ("0xBd3531dA5CF5857e7CfAA92426877b022e612cf8", "0xa9e8ACf069C58aEc8B9765f9f3cF89DB1c6fC0c1"),
    // Milady → (no direct token, skip)
];

/// Seaport OrderFulfilled event topic
const SEAPORT_FULFILLED: &str = "0x9d9af8e38d66c62e2c12f0225249fd9d721c54b83f48d9352c97c6cacdcb6f31";
/// Blur Order topic
const BLUR_SALE: &str = "0x95fb6205e23ff6bda16a2d1dba56b9ad7c783f67c96fa149785c1e10fe0a5321";

/// Track floor prices per collection
#[derive(Debug, Clone)]
struct CollectionState {
    /// Recent sale prices (in wei)
    recent_prices: Vec<u128>,
    /// Estimated floor price (in wei)
    floor_price: u128,
    /// Associated ERC-20 token
    linked_token: Address,
    /// Last update timestamp
    last_update: u64,
}

impl CollectionState {
    fn new(linked_token: Address) -> Self {
        Self {
            recent_prices: Vec::with_capacity(20),
            floor_price: 0,
            linked_token,
            last_update: 0,
        }
    }

    fn record_sale(&mut self, price_wei: u128) {
        self.recent_prices.push(price_wei);
        if self.recent_prices.len() > 20 {
            self.recent_prices.remove(0);
        }
        // Floor = min of recent sales
        self.floor_price = self.recent_prices.iter().copied().min().unwrap_or(price_wei);
        self.last_update = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
    }
}

/// NFT Arbitrage Strategy
pub struct NftArbStrategy {
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    contract_address: Address,
    min_profit_usd: f64,
    /// Collection address → state
    collections: Arc<DashMap<Address, CollectionState>>,
    /// NFT → linked token mapping
    nft_token_map: Vec<(Address, Address)>,
}

impl NftArbStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        let nft_token_map: Vec<(Address, Address)> = NFT_TOKEN_PAIRS.iter()
            .filter_map(|(nft, tok)| {
                let n: Address = nft.parse().ok()?;
                let t: Address = tok.parse().ok()?;
                Some((n, t))
            })
            .collect();

        let collections = Arc::new(DashMap::new());
        for (nft, tok) in &nft_token_map {
            collections.insert(*nft, CollectionState::new(*tok));
        }

        info!("   NFT Arb strategy initialized ({} collections, min_profit: ${:.2})",
            nft_token_map.len(), min_profit_usd);

        Self { state, gas_oracle, usd_oracle, contract_address, min_profit_usd, collections, nft_token_map }
    }

    /// When an NFT sale happens below floor, check if linked token is tradeable
    fn check_nft_token_arb(
        &self,
        collection: Address,
        sale_price_wei: u128,
        floor_wei: u128,
    ) -> Option<Opportunity> {
        let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
        let weth: Address = WETH.parse().ok()?;

        // Need at least 10% below floor to act
        if sale_price_wei == 0 || floor_wei == 0 { return None; }
        let discount_bps = ((floor_wei as f64 - sale_price_wei as f64) / floor_wei as f64) * 10_000.0;
        if discount_bps < 1000.0 { return None; } // Need 10%+ discount

        // Find the linked token
        let state = self.collections.get(&collection)?;
        let linked_token = state.linked_token;
        drop(state);

        // Check if linked token has a pool we can trade on
        // Phase 2: Use pool_graph for O(k) lookup instead of O(n) scan
        let candidate_pools = {
            let graph = self.state.pool_graph.read();
            graph.pools_for_pair(&weth, &linked_token)
        };

        let mut best_pool_addr = Address::ZERO;
        let mut best_reserves = 0u128;

        for pool_addr in candidate_pools {
            if let Some(p) = self.state.pools.get(&pool_addr) {
                let (r0, r1) = p.get_virtual_reserves();
                let weth_reserve = if p.token0 == weth { r0 } else { r1 };
                if weth_reserve > best_reserves {
                    best_reserves = weth_reserve;
                    best_pool_addr = pool_addr;
                }
            }
        }
        if best_pool_addr == Address::ZERO { return None; }

        // NFT sold below floor → sentiment negative → linked token may drop
        // Strategy: buy the linked token cheap if market overreacts to NFT event
        // (contrarian: NFT floor dip doesn't always mean token should drop)

        // Dynamic trade sizing: cap at 1% of pool WETH reserves
        let weth_reserve_eth = best_reserves as f64 / 1e18;
        let max_trade_eth = weth_reserve_eth * 0.01; // 1% of pool
        let trade_eth = max_trade_eth.min(1.0).max(0.05); // 0.05-1.0 ETH range
        let trade_amount = U256::from((trade_eth * 1e18) as u128);

        // Simulate actual swap to validate
        let best_pool = self.state.pools.get(&best_pool_addr)?.clone();
        let fee = detect_dex_fee(&best_pool).basis_points();
        let impact = compute_pool_impact(&best_pool, trade_amount, weth, fee)?;
        if impact.amount_out.is_zero() { return None; }
        if impact.price_impact_pct > 5.0 { return None; } // Too much slippage

        // Estimate profit from price reaction
        let discount_pct = discount_bps / 100.0;
        let token_move_est = discount_pct * 0.15; // ~15% correlation (conservative)
        let potential_profit_usd = trade_eth * eth_price * token_move_est / 100.0;

        let (base_fee, prio) = self.gas_oracle.get_fees();
        let gas_price = base_fee + prio;
        let gas_cost_eth = (GAS_ESTIMATE as u128 * gas_price) as f64 / 1e18;
        let gas_cost_usd = gas_cost_eth * eth_price;

        let net_profit_usd = potential_profit_usd - gas_cost_usd;
        if net_profit_usd < self.min_profit_usd { return None; }

        info!("NFT-ARB: collection={:?} discount={:.1}% token_move={:.1}% profit=${:.2}",
            collection, discount_pct, token_move_est, net_profit_usd);

        let block = self.state.latest_block.load(Ordering::Relaxed);

        // Build actual execution calldata
        let token_path = vec![weth, linked_token];
        let pool_refs: Vec<&Pool> = vec![&best_pool];
        let amts = vec![impact.amount_out.to::<u128>().saturating_mul(99) / 100];
        let (targets, payloads, values) = build_multihop_steps(
            &pool_refs, &token_path, &amts, trade_amount, self.contract_address,
        );

        // Dynamic success probability: NFT arb is inherently speculative
        let gas_gwei = gas_price as f64 / 1e9;
        let discount_signal = (discount_pct / 30.0).min(1.0); // Stronger at >30% discount
        let base_prob = 0.15 + 0.15 * discount_signal; // 0.15-0.30
        let competition_factor = if gas_gwei > 50.0 { 0.6 } else { 1.0 };
        let success_prob = (base_prob * competition_factor).clamp(0.05, 0.40);

        Some(Opportunity {
            strategy: StrategyType::NftArbitrage,
            expected_profit: U256::from((net_profit_usd / eth_price * 1e18) as u128),
            gas_cost: U256::from(GAS_ESTIMATE as u128 * gas_price),
            transactions: vec![],
            target_block: block + 1,
            execution_plan: Some(ExecutionPlan {
                created_at: current_timestamp(),
                strategy_name: "NFT-Arb".to_string(),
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

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[async_trait]
impl Strategy for NftArbStrategy {
    fn name(&self) -> &str { "NftArb" }
    fn priority(&self) -> u8 { 2 } // Low priority — speculative
    fn min_profit(&self) -> f64 { self.min_profit_usd }
    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::PendingTx]
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        // V45: Forward PendingTx events to analyze_transaction (main loop only calls process_event)
        match event {
            CollectorEvent::PendingTx(tx) => {
                info!("NFT-ARB: process_event(PendingTx)");
                self.analyze_transaction(tx).await
            }
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        // Check if transaction is an NFT marketplace sale
        let to_addr = match tx.to {
            Some(addr) => addr,
            None => return Ok(None),
        };

        // Check for known marketplace events in the tx
        // Seaport (OpenSea): 0x00000000000000ADc04C56Bf30aC9d3c0aAF14dC
        // Blur: 0x29469395eAf6f95920E59F858042f0e28D98a20B
        let seaport: Address = "0x00000000000000ADc04C56Bf30aC9d3c0aAF14dC".parse().unwrap_or(Address::ZERO);
        let blur: Address = "0x29469395eAf6f95920E59F858042f0e28D98a20B".parse().unwrap_or(Address::ZERO);

        if to_addr != seaport && to_addr != blur {
            return Ok(None);
        }

        // Parse the NFT sale value from tx.value (for ETH-denominated sales)
        let sale_value_wei = tx.value.to::<u128>();
        if sale_value_wei < 10u128.pow(16) { return Ok(None); } // Min 0.01 ETH

        // FIX B-8a: REMOVED all-collections update — updating every collection for any
        // marketplace tx corrupts floor prices across unrelated NFT collections.
        // (A BAYC sale was updating Pudgy Penguins floor price, etc.)
        // TODO: Decode OrderFulfilled log from tx.logs to identify the specific collection,
        // then only call record_sale on that collection.
        // Until log decoding is implemented, floor prices remain 0 and no arb signals fire.
        // This is safer than trading on corrupted floors.

        // Check all tracked collections for below-floor trigger
        let mut found: Option<(Address, u128)> = None;
        for entry in self.collections.iter() {
            let collection = *entry.key();
            let state = entry.value();
            if state.floor_price > 0 && sale_value_wei < state.floor_price {
                found = Some((collection, state.floor_price));
                break;
            }
        }
        if let Some((collection, floor)) = found {
            return Ok(self.check_nft_token_arb(collection, sale_value_wei, floor));
        }

        Ok(None)
    }

    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    async fn estimate_gas_cost(&self, _: &Opportunity) -> Result<u64> {
        Ok(GAS_ESTIMATE)
    }
}
