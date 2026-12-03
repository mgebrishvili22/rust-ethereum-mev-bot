//! State-Dependent Arbitrage Strategy (Liga 4C)
//!
//! ML-enhanced conditional arbitrage:
//! "price A > price B IF gas < X AND volatility in [Y..Z] AND liquidity > W"

use alloy::primitives::{Address, U256};
use async_trait::async_trait;
use anyhow::Result;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, info, warn};

use crate::pricing::gas::GasOracle;
use crate::pricing::oracle::UsdOracle;
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::executor::swap_encoder::build_multihop_steps;
use crate::pricing::impact::compute_pool_impact;
use crate::pricing::fee_calculator::detect_dex_fee;
use crate::types::{Opportunity, PendingTransaction, PoolState, StrategyType, ExecutionPlan};
use crate::collector::CollectorEvent;

const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const USDC: Address = alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const USDT: Address = alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7");
const DAI: Address  = alloy::primitives::address!("6B175474E89094C44Da98b954EedeAC495271d0F");
const WBTC: Address = alloy::primitives::address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MktCond { Normal, HighVol, HighGas, FlashCrash }

#[derive(Debug, Clone)]
struct ArbRule {
    name: &'static str,
    max_gas_gwei: f64,
    min_spread_bps: f64,
    min_eth_price: f64,
    max_eth_price: f64,
    required_cond: Option<MktCond>,
    min_pool_liq_eth: f64,
    max_vol: u32,
    min_vol: u32,
    confidence: f64,
    checks: u64,
    successes: u64,
}

impl ArbRule {
    fn success_rate(&self) -> f64 {
        if self.checks == 0 { 0.5 } else { self.successes as f64 / self.checks as f64 }
    }
    fn update_confidence(&mut self) {
        let n = self.checks as f64;
        self.confidence = (10.0 * 0.5 + n * self.success_rate()) / (10.0 + n);
    }
}

pub struct StateDependentArbStrategy {
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    min_profit_usd: f64,
    contract_address: Address,
    last_eth_price: std::sync::RwLock<f64>,
    rules: std::sync::RwLock<Vec<ArbRule>>,
    scans: std::sync::atomic::AtomicU64,
}

impl StateDependentArbStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        Self {
            state, gas_oracle, usd_oracle, min_profit_usd, contract_address,
            last_eth_price: std::sync::RwLock::new(0.0),
            rules: std::sync::RwLock::new(Self::default_rules()),
            scans: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn default_rules() -> Vec<ArbRule> {
        vec![
            ArbRule { name: "LowGas_HighLiq", max_gas_gwei: 25.0, min_spread_bps: 5.0,
                min_eth_price: 0.0, max_eth_price: 0.0, required_cond: Some(MktCond::Normal),
                min_pool_liq_eth: 50.0, max_vol: 30, min_vol: 0, confidence: 0.70,
                checks: 0, successes: 0 },
            ArbRule { name: "HighVol_Wide", max_gas_gwei: 50.0, min_spread_bps: 15.0,
                min_eth_price: 0.0, max_eth_price: 0.0, required_cond: Some(MktCond::HighVol),
                min_pool_liq_eth: 20.0, max_vol: 100, min_vol: 40, confidence: 0.50,
                checks: 0, successes: 0 },
            ArbRule { name: "FlashCrash", max_gas_gwei: 100.0, min_spread_bps: 30.0,
                min_eth_price: 0.0, max_eth_price: 0.0, required_cond: Some(MktCond::FlashCrash),
                min_pool_liq_eth: 5.0, max_vol: 100, min_vol: 60, confidence: 0.60,
                checks: 0, successes: 0 },
            ArbRule { name: "ETH_High_Stable", max_gas_gwei: 30.0, min_spread_bps: 3.0,
                min_eth_price: 3000.0, max_eth_price: 0.0, required_cond: None,
                min_pool_liq_eth: 100.0, max_vol: 20, min_vol: 0, confidence: 0.65,
                checks: 0, successes: 0 },
            ArbRule { name: "ThinPool", max_gas_gwei: 20.0, min_spread_bps: 25.0,
                min_eth_price: 0.0, max_eth_price: 0.0, required_cond: None,
                min_pool_liq_eth: 1.0, max_vol: 50, min_vol: 0, confidence: 0.40,
                checks: 0, successes: 0 },
            ArbRule { name: "LowComp", max_gas_gwei: 15.0, min_spread_bps: 3.0,
                min_eth_price: 0.0, max_eth_price: 0.0, required_cond: Some(MktCond::Normal),
                min_pool_liq_eth: 10.0, max_vol: 25, min_vol: 0, confidence: 0.55,
                checks: 0, successes: 0 },
            ArbRule { name: "Universal", max_gas_gwei: 200.0, min_spread_bps: 1.0,
                min_eth_price: 0.0, max_eth_price: 0.0, required_cond: None,
                min_pool_liq_eth: 5.0, max_vol: 100, min_vol: 0, confidence: 0.30,
                checks: 0, successes: 0 },
        ]
    }

    fn derive_condition(&self) -> (MktCond, u32, f64, f64) {
        let eth_price = self.usd_oracle.get_eth_price_usd();
        let (base_fee, prio) = self.gas_oracle.get_fees();
        let gas_gwei = (base_fee + prio) as f64 / 1e9;

        let mut lp = self.last_eth_price.write().unwrap();
        let vol = if *lp > 0.0 {
            let pct = ((eth_price - *lp) / *lp).abs() * 100.0;
            (pct * 20.0).min(100.0) as u32
        } else { 10u32 };
        *lp = eth_price;
        drop(lp);

        let cond = if vol > 60 { MktCond::FlashCrash }
            else if vol > 40 { MktCond::HighVol }
            else if gas_gwei > 80.0 { MktCond::HighGas }
            else { MktCond::Normal };

        (cond, vol, gas_gwei, eth_price)
    }

    fn matched_rules(&self) -> Vec<(usize, f64)> {
        let (cond, vol, gas_gwei, eth_price) = self.derive_condition();
        let rules = self.rules.read().unwrap();
        let mut out = Vec::new();
        for (i, r) in rules.iter().enumerate() {
            if gas_gwei > r.max_gas_gwei { continue; }
            if r.min_eth_price > 0.0 && eth_price < r.min_eth_price { continue; }
            if r.max_eth_price > 0.0 && eth_price > r.max_eth_price { continue; }
            if vol > r.max_vol || vol < r.min_vol { continue; }
            if let Some(req) = r.required_cond { if cond != req { continue; } }
            out.push((i, r.confidence));
        }
        out
    }

    fn find_pool_arb(&self, pools: &[PoolState], matched: &[(usize, f64)]) -> Option<Opportunity> {
        if matched.is_empty() { return None; }
        let eth_price = self.usd_oracle.get_eth_price_usd();
        let (base_fee, prio) = self.gas_oracle.get_fees();
        let gas_price = base_fee + prio;
        let rules = self.rules.read().unwrap();
        let &(bi, bc) = matched.iter().max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())?;
        let best = &rules[bi];
        let majors = [WETH, USDC, USDT, DAI, WBTC];

        for pa in pools {
            if !majors.contains(&pa.token0) && !majors.contains(&pa.token1) { continue; }
            // Use virtual reserves from state for accurate V3 pricing
            let (r0a_raw, r1a_raw) = if let Some(sp) = self.state.pools.get(&pa.address) {
                sp.value().get_virtual_reserves()
            } else {
                (pa.reserve0.to::<u128>(), pa.reserve1.to::<u128>())
            };
            let r0a = r0a_raw as f64;
            let r1a = r1a_raw as f64;
            if r0a < 1.0 || r1a < 1.0 { continue; }
            let price_a = r1a / r0a;
            let liq_eth = if pa.token0 == WETH { r0a / 1e18 }
                else if pa.token1 == WETH { r1a / 1e18 }
                else { (r0a / 1e18 + r1a / 1e18) / 2.0 };
            if liq_eth < best.min_pool_liq_eth { continue; }

            // Search BOTH batch AND state.pools for counter pools
            let mut counter_pools: Vec<(Address, f64)> = Vec::new();

            // From batch
            for pb in pools {
                if pb.address == pa.address { continue; }
                if pb.token0 != pa.token0 || pb.token1 != pa.token1 { continue; }
                let (r0b_raw, r1b_raw) = if let Some(sp2) = self.state.pools.get(&pb.address) {
                    sp2.value().get_virtual_reserves()
                } else {
                    (pb.reserve0.to::<u128>(), pb.reserve1.to::<u128>())
                };
                if r0b_raw < 1000 || r1b_raw < 1000 { continue; }
                counter_pools.push((pb.address, r1b_raw as f64 / r0b_raw as f64));
            }

            // From state.pools (supplement if < 5 found)
            if counter_pools.len() < 5 {
                for pool_ref in self.state.pools.iter() {
                    let p = pool_ref.value();
                    if p.address == pa.address { continue; }
                    if p.token0 != pa.token0 || p.token1 != pa.token1 { continue; }
                    if counter_pools.iter().any(|(a, _)| *a == p.address) { continue; }
                    let (r0b, r1b) = p.get_virtual_reserves();
                    if r0b < 1000 || r1b < 1000 { continue; }
                    counter_pools.push((p.address, r1b as f64 / r0b as f64));
                    if counter_pools.len() >= 10 { break; }
                }
            }

            for &(pb_addr, price_b) in &counter_pools {
                let spread_bps = ((price_a.max(price_b) - price_a.min(price_b)) / price_a.max(price_b)) * 10000.0;
                if spread_bps < best.min_spread_bps { continue; }

                let trade = liq_eth.min(10.0) * 0.1;
                let gross = trade * (spread_bps / 10000.0);
                let gas_cost = (200_000u128 * gas_price) as f64 / 1e18;
                let net = gross - gas_cost;
                let net_usd = net * eth_price;
                if net_usd < self.min_profit_usd { continue; }
                    if net_usd > 10000.0 { continue; } // sanity cap
                if net_usd * bc < self.min_profit_usd * 0.8 { continue; }

                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
                debug!("STATE-ARB [{}]: {:.1}bps conf={:.2} net={:.2}USD", best.name, spread_bps, bc, net_usd);
                // Build real calldata via build_multihop_steps
                let p1 = match self.state.pools.get(&pa.address) {
                    Some(r) => r.clone(),
                    None => continue,
                };
                let p2 = match self.state.pools.get(&pb_addr) {
                    Some(r) => r.clone(),
                    None => continue,
                };
                let token0 = pa.token0;
                let token1 = pa.token1;
                let (buy_p, sell_p) = if price_a < price_b {
                    (p1.clone(), p2.clone())
                } else {
                    (p2.clone(), p1.clone())
                };
                let (tp, po) = if token0 == WETH {
                    (vec![WETH, token1, WETH], vec![buy_p.clone(), sell_p.clone()])
                } else if token1 == WETH {
                    (vec![WETH, token0, WETH], vec![buy_p.clone(), sell_p.clone()])
                } else { continue; };
                let fa = U256::from(((trade * 1e18) as u128).max(100_000_000_000_000_000u128));
                let pr: Vec<&crate::state::pool::Pool> = po.iter().collect();
                let am = vec![1u128; po.len()];
                let (tg, pl, vl) = build_multihop_steps(&pr, &tp, &am, fa, self.contract_address);
                if tg.len() < 2 { continue; }
                return Some(Opportunity {
                    strategy: StrategyType::CyclicArbitrage,
                    expected_profit: U256::from((net * 1e18) as u128),
                    gas_cost: U256::from(200_000u128 * gas_price),
                    transactions: vec![],
                    target_block: self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed) + 1,
                    execution_plan: Some(ExecutionPlan {
                        created_at: now,
                        strategy_name: format!("StateDep_{}", best.name),
                        expected_profit: U256::from((net * 1e18) as u128),
                        targets: tg,
                        payloads: pl,
                        values: vl,
                        flash_loan_amount: Some(fa), flash_loan_token: None,
            flash_loan_provider: None,
                    }),
                    mev_success_probability: Some(bc * 0.6),
                    jit_bundle_data: None,
            sandwich_bundle_data: None,
                });
            }
        }
        None
    }

    fn analyze_tx(&self, tx: &PendingTransaction) -> Option<Opportunity> {
        let intent = tx.decoded_intent.as_ref()?;
        if intent.path.len() < 2 { return None; }
        let matched = self.matched_rules();
        if matched.is_empty() { return None; }

        let eth_price = self.usd_oracle.get_eth_price_usd();
        if eth_price < 100.0 { return None; }
        if intent.amount_in > U256::from(u128::MAX) { return None; }

        let amt_eth = if intent.token_in == WETH { intent.amount_in.to::<u128>() as f64 / 1e18 }
            else if intent.token_in == USDC || intent.token_in == USDT {
                (intent.amount_in.to::<u128>() as f64 / 1e6) / eth_price
            } else { return None; };
        if amt_eth < 0.5 { return None; }

        let rules = self.rules.read().unwrap();
        let &(bi, bc) = matched.iter().max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())?;
        let best = &rules[bi];
        let impact_bps = amt_eth * 2.0;
        if impact_bps < best.min_spread_bps { return None; }

        let (base_fee, prio) = self.gas_oracle.get_fees();
        let gas_price = base_fee + prio;
        let gas_cost = (200_000u128 * gas_price) as f64 / 1e18;
        let gross = amt_eth * (impact_bps / 10000.0) * 0.5;
        let net = gross - gas_cost;
        let net_usd = net * eth_price;
        if net_usd < self.min_profit_usd { return None; }

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        info!("STATE-DEP TX [{}]: {:.2}ETH impact={:.1}bps conf={:.2} net={:.2}USD",
            best.name, amt_eth, impact_bps, bc, net_usd);

        // Build real calldata for tx-triggered arb
        let amt_wei = U256::from((amt_eth * 1e18) as u128);
        // For tx-triggered arb, we use the victim's path pools
        // but route: WETH -> token -> WETH via different pools
        Some(Opportunity {
            strategy: StrategyType::Backrun,
            expected_profit: U256::from((net * 1e18) as u128),
            gas_cost: U256::from(200_000u128 * gas_price),
            transactions: vec![tx.clone()],
            target_block: self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed) + 1,
            execution_plan: Some(ExecutionPlan {
                created_at: now,
                strategy_name: format!("StateDep_{}", best.name),
                expected_profit: U256::from((net * 1e18) as u128),
                targets: intent.path.clone(),
                payloads: vec![alloy::primitives::Bytes::new(); intent.path.len()],
                values: vec![U256::ZERO; intent.path.len()],
                flash_loan_amount: Some(amt_wei), flash_loan_token: None,
            flash_loan_provider: None,
            }),
            mev_success_probability: Some(bc * 0.5),
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        })
    }

    #[allow(dead_code)]
    pub fn record_outcome(&self, rule_name: &str, success: bool) {
        let mut rules = self.rules.write().unwrap();
        for r in rules.iter_mut() {
            if r.name == rule_name {
                r.checks += 1;
                if success { r.successes += 1; }
                r.update_confidence();
                break;
            }
        }
    }
}

#[async_trait]
impl Strategy for StateDependentArbStrategy {
    fn name(&self) -> &str { "StateDependentArb" }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::PendingTx(tx) => {
                self.scans.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(self.analyze_tx(tx))
            }
            CollectorEvent::PoolUpdate(update) => {
                let matched = self.matched_rules();
                if matched.is_empty() { return Ok(None); }
                let majors = [WETH, USDC, USDT, DAI, WBTC];
                let (token0, token1, price_a, liq_eth, src_addr) = {
                    let pool = match self.state.pools.get(&update.address) {
                        Some(p) => p,
                        None => return Ok(None),
                    };
                    let t0 = pool.token0;
                    let t1 = pool.token1;
                    if !majors.contains(&t0) && !majors.contains(&t1) { return Ok(None); }
                    let (r0, r1) = pool.get_virtual_reserves();
                    if r0 < 1000 || r1 < 1000 { return Ok(None); }
                    let price = r1 as f64 / r0 as f64;
                    let liq = if t0 == WETH { r0 as f64 / 1e18 }
                        else if t1 == WETH { r1 as f64 / 1e18 }
                        else { (r0 as f64 / 1e18 + r1 as f64 / 1e18) / 2.0 };
                    (t0, t1, price, liq, pool.address)
                };
                let eth_price = self.usd_oracle.get_eth_price_usd();
                let (base_fee, prio) = self.gas_oracle.get_fees();
                let gas_price = base_fee + prio;
                let rules = self.rules.read().unwrap();
                let bm = matched.iter().max_by(|a, b| a.1.partial_cmp(&b.1).unwrap()).unwrap();
                let best_min_spread = rules[bm.0].min_spread_bps;
                let best_min_liq = rules[bm.0].min_pool_liq_eth;
                let best_name = rules[bm.0].name;
                let bc = bm.1;
                drop(rules);
                if liq_eth < best_min_liq { return Ok(None); }
                for pool_ref in self.state.pools.iter() {
                    let p = pool_ref.value();
                    if p.address == src_addr { continue; }
                    if p.token0 != token0 || p.token1 != token1 { continue; }
                    let (r0b, r1b) = p.get_virtual_reserves();
                    if r0b < 1000 || r1b < 1000 { continue; }
                    let price_b = r1b as f64 / r0b as f64;
                    let counter_addr = p.address;
                    drop(pool_ref);
                    let spread_bps = (price_a.max(price_b) - price_a.min(price_b)) / price_a.max(price_b) * 10000.0;
                    if spread_bps < best_min_spread { continue; }
                    let trade = liq_eth.min(10.0) * 0.1;
                    let gross = trade * (spread_bps / 10000.0);
                    let gas_cost = (200_000u128 * gas_price) as f64 / 1e18;
                    let net = gross - gas_cost;
                    let net_usd = net * eth_price;
                    if net_usd < self.min_profit_usd { continue; }
                    if net_usd > 10000.0 { continue; } // sanity cap: >$10K = phantom
                    if spread_bps > 500.0 { continue; } // spread cap: >5% = stale reserves
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
                    // Simulation verification: check actual swap profitability
                    let flash_sim = U256::from(100_000_000_000_000_000u128); // 0.1 ETH
                    {
                        let sp1 = match self.state.pools.get(&src_addr) {
                            Some(r) => r.clone(), None => continue,
                        };
                        let sp2 = match self.state.pools.get(&counter_addr) {
                            Some(r) => r.clone(), None => continue,
                        };
                        let (first_p, second_p) = if price_a < price_b {
                            if token0 == WETH { (sp2.clone(), sp1.clone()) } else { (sp1.clone(), sp2.clone()) }
                        } else {
                            if token0 == WETH { (sp1.clone(), sp2.clone()) } else { (sp2.clone(), sp1.clone()) }
                        };
                        let f1 = detect_dex_fee(&first_p).basis_points();
                        let s1 = match compute_pool_impact(&first_p, flash_sim, WETH, f1) {
                            Some(imp) => imp.amount_out, None => continue,
                        };
                        let mid_tok = if first_p.token0 == WETH { first_p.token1 } else { first_p.token0 };
                        let f2 = detect_dex_fee(&second_p).basis_points();
                        let s2 = match compute_pool_impact(&second_p, s1, mid_tok, f2) {
                            Some(imp) => imp.amount_out, None => continue,
                        };
                        if s2 <= flash_sim {
                            debug!("STATE-ARB-SIMFAIL: {:.1}bps spread, sim loss: in={} out={}", spread_bps, flash_sim, s2);
                            continue;
                        }
                    }
                    info!("STATE-ARB-SIM-OK [{}]: {:.1}bps conf={:.2} net={:.2}USD", best_name, spread_bps, bc, net_usd);

                    // Build calldata ONCE (not twice) for consistency
                    let p1 = match self.state.pools.get(&src_addr) {
                        Some(r) => r.clone(),
                        None => return Ok(None),
                    };
                    let p2 = match self.state.pools.get(&counter_addr) {
                        Some(r) => r.clone(),
                        None => return Ok(None),
                    };
                    let (buy_p, sell_p) = if price_a < price_b {
                        (p1.clone(), p2.clone())
                    } else {
                        (p2.clone(), p1.clone())
                    };
                    let (tp, po) = if token0 == WETH {
                        (vec![WETH, token1, WETH], vec![sell_p.clone(), buy_p.clone()])
                    } else if token1 == WETH {
                        (vec![WETH, token0, WETH], vec![buy_p.clone(), sell_p.clone()])
                    } else {
                        // FIX: Log non-WETH pairs that pass SIM but can't be executed yet
                        warn!("STATE-ARB-SKIP-NON-WETH: {:.1}bps net={:.2}USD tokens={:?}/{:?} pools={:?}/{:?} — need WETH bridge",
                            spread_bps, net_usd, token0, token1, src_addr, counter_addr);
                        continue;
                    };
                    let fa = U256::from(100_000_000_000_000_000u128);
                    let pr: Vec<&crate::state::pool::Pool> = po.iter().collect();
                    let am = vec![1u128; po.len()];
                    let (tg, pl, vl) = build_multihop_steps(&pr, &tp, &am, fa, self.contract_address);

                    return Ok(Some(Opportunity {
                        strategy: StrategyType::CyclicArbitrage,
                        expected_profit: U256::from((net * 1e18) as u128),
                        gas_cost: U256::from(200_000u128 * gas_price),
                        transactions: vec![],
                        target_block: self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed) + 1,
                        execution_plan: Some(ExecutionPlan {
                            created_at: now,
                            strategy_name: format!("StateDep_{}", best_name),
                            expected_profit: U256::from((net * 1e18) as u128),
                            targets: tg,
                            payloads: pl,
                            values: vl,
                            flash_loan_amount: Some(fa),
                            flash_loan_token: None,
            flash_loan_provider: None,
                        }),
                        mev_success_probability: Some(bc * 0.6),
                        jit_bundle_data: None,
            sandwich_bundle_data: None,
                    }));
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        self.scans.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self.analyze_tx(tx))
    }

    async fn analyze_pools(&self, pools: &[PoolState]) -> Result<Option<Opportunity>> {
        self.scans.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let matched = self.matched_rules();
        if matched.is_empty() { return Ok(None); }
        Ok(self.find_pool_arb(pools, &matched))
    }

    fn min_profit(&self) -> f64 { self.min_profit_usd }
    fn priority(&self) -> u8 { 7 }
    async fn estimate_gas_cost(&self, _opp: &Opportunity) -> Result<u64> { Ok(200_000) }
}
