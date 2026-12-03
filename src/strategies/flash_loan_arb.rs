//! Flash Loan Arbitrage Strategy - GT3 RS Aristotle Edition
//!
//! Borrows from cheapest provider, executes multi-hop arbitrage across DEXes.
//! Optimized for 15-hop paths, multi-token borrowing, and adaptive bribes.

use alloy::primitives::{address, b256, keccak256, Address, Bytes, TxHash, U256, B256};
use alloy::providers::{Provider, RootProvider};
use alloy::transports::http::{Client, Http};
use alloy::rpc::types::TransactionRequest;
use alloy::hex;
use async_trait::async_trait;
use anyhow::Result;
use dashmap::DashMap;
use std::collections::{hash_map::DefaultHasher, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tracing::{info, debug, warn};

use crate::collector::CollectorEvent;
use crate::executor::balancer_fee::BalancerFlashFeeCache;
use crate::executor::flashloan_router::FlashLoanRouter;
use crate::executor::lending_flash_fee::{LendingFlashFeeSource, LendingFlashPremiumCache};
use crate::executor::swap_encoder::{build_non_v4_multihop_steps, route_has_v4};
use crate::opportunity_engine::SignalCategory;
use crate::pricing::fee_calculator::{detect_dex_fee, FlashLoanProvider};
use crate::pricing::gas::GasOracle;
use crate::pricing::impact::compute_pool_impact;
use crate::pricing::oracle::UsdOracle;
use crate::state::ondemand::{
    discover_pools_for_path,
    hydrate_pool_ondemand,
    HydrationQueue,
    OnDemandTelemetry,
};
use crate::state::pool::Pool;
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::types::{ExecutionPlan, GasCostUnit, Opportunity, PendingTransaction, PoolState, StrategyType};

const WETH:   &str = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";
const USDC:   &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
const USDT:   &str = "0xdAC17F958D2ee523a2206206994597C13D831ec7";
const DAI:    &str = "0x6B175474E89094C44Da98b954EedeAC495271d0F";
const WBTC:   &str = "0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599";
const WSTETH: &str = "0x7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0";
const RETH:   &str = "0xae78736Cd615f374D3085123A210448E74Fc6393";
const WEETH:  &str = "0xCd5fE23C85820F7B72D0926FC9b05b43E359b7ee";
const USDE:   &str = "0x4c9EDD5852cd905f086C759E8383e09bff1E68B3";
const CRVUSD: &str = "0xf939E0A03FB07F59A73314E73794Be0E57ac1b4E";
const FRAX:   &str = "0x853d955aCEf822Db058eb8505911ED77F175b99e";
const CBBTC:  &str = "0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf";
// Retired token contracts remain in historical pool caches and can create
// impossible reserve-ratio profits. Both were observed in V2 REVM reverts.
const LEGACY_NONTRADABLE_TOKENS: [Address; 2] = [
    address!("d233D1f6FD11640081aBB8db125f722b5dc729dc"), // Dollar Protocol old USD token; migrated
    address!("CE3f08e664693ca792caCE4af1364D5e220827B2"), // SAITAMA old token; migrated
];

fn get_flash_amounts_dynamic(borrow: Address, first_pool: &Pool) -> Vec<u128> {
    let (r0, r1) = first_pool.get_virtual_reserves();
    let depth = if first_pool.token0 == borrow { r0 } else { r1 };

    let usdc:  Address = USDC.parse().unwrap();
    let usdt:  Address = USDT.parse().unwrap();
    let wbtc:  Address = WBTC.parse().unwrap();
    let cbbtc: Address = CBBTC.parse().unwrap();
    let min_amt: u128 = if borrow == usdc || borrow == usdt {
        100_000_000
    } else if borrow == wbtc || borrow == cbbtc {
        100_000
    } else {
        10_000_000_000_000_000
    };

    if depth < min_amt * 2 { return vec![min_amt]; }

    let fracs: &[f64] = &[0.0005, 0.001, 0.002, 0.005, 0.01, 0.02, 0.05, 0.10, 0.15, 0.20, 0.25, 0.30];
    let mut result: Vec<u128> = fracs.iter().map(|&f| ((depth as f64 * f) as u128).max(min_amt)).collect();
    result.dedup();
    result
}

fn flash_arb_supports_pool_variant(variant: &crate::state::pool::PoolVariant) -> bool {
    // FlashArb's V4 quote path currently converts V4 state to V3 math with no
    // initialized ticks and does not model hook behavior. Do not size executable
    // V4 routes from that incomplete quote.
    !matches!(variant, crate::state::pool::PoolVariant::UniswapV4(_))
}

#[derive(Debug, Clone, Copy)]
struct FlashProvider {
    name: &'static str,
    provider: FlashLoanProvider,
}

impl FlashProvider {
    fn supports_borrow_token(self, token: Address) -> bool {
        match self.provider {
            // DssFlash only lends DAI; routing another token through Maker's
            // DAI-only entry point silently invalidates the simulated plan.
            FlashLoanProvider::MakerDai => token == DAI.parse::<Address>().expect("valid DAI address"),
            _ => true,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum BpsRounding {
    Ceil,
    HalfUp,
}

#[derive(Debug, Clone, Copy)]
enum FlashFeeModel {
    FixedBasisPoints { bps: u32, rounding: BpsRounding },
    BalancerPercentage(U256),
}

impl FlashFeeModel {
    fn amount(self, principal: U256) -> U256 {
        match self {
            Self::FixedBasisPoints { bps, rounding } if bps > 0 => {
                let rounding_adjustment = match rounding {
                    BpsRounding::Ceil => 9_999u64,
                    BpsRounding::HalfUp => 5_000u64,
                };
                principal
                    .saturating_mul(U256::from(bps))
                    .saturating_add(U256::from(rounding_adjustment))
                    / U256::from(10_000u64)
            }
            Self::FixedBasisPoints { .. } => U256::ZERO,
            Self::BalancerPercentage(fee_percentage) => {
                BalancerFlashFeeCache::fee_amount(principal, fee_percentage)
            }
        }
    }
}

const PROVIDERS: &[FlashProvider] = &[
    FlashProvider { name: "Balancer", provider: FlashLoanProvider::Balancer },
    FlashProvider { name: "Spark",    provider: FlashLoanProvider::Spark },
    FlashProvider { name: "Morpho",   provider: FlashLoanProvider::MorphoBlue },
    FlashProvider { name: "AaveV3",   provider: FlashLoanProvider::AaveV3 },
];

// Maker DssFlash exposes a governance-controlled toll. Keep it out of the
// search candidates until that fee is read from the current state; assuming
// zero here can manufacture profitable-looking DAI routes.

#[derive(Debug, Clone)]
struct FlashSimulation {
    profit_native: U256,
    expected_received_native: U256,
    repayment_native: U256,
    flash_fee_native: U256,
    pools: Vec<Pool>,
    token_path: Vec<Address>,
    intermediate_amts: Vec<u128>,
}

#[derive(Debug, Clone)]
struct FlashEvaluation {
    input_amount: U256,
    simulation: FlashSimulation,
    gross_profit_usd: f64,
    net_profit_usd: f64,
    gas_cost_usd: f64,
    success_probability: f64,
    risk_adjusted_profit_usd: f64,
    gas_total: u64,
    profit_eth_wei: U256,
}

pub struct FlashLoanArbStrategy {
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    provider: Arc<RootProvider>,
    hydration_queue: HydrationQueue,
    contract_address: Address,
    preflight_from: Address,
    min_profit_usd: f64,
    excluded_tokens: Arc<DashMap<Address, u32>>,
    balancer_flash_fee: BalancerFlashFeeCache,
    lending_flash_premium: LendingFlashPremiumCache,
}

pub fn route_excluded_tokens_global() -> &'static Arc<DashMap<Address, u32>> {
    use std::sync::OnceLock;
    static G: OnceLock<Arc<DashMap<Address, u32>>> = OnceLock::new();
    G.get_or_init(|| {
        let failed_tokens = Arc::new(DashMap::new());
        // These are explicit, operator-reviewed exclusions for retired or
        // non-tradable assets. Runtime swap failures must not add tokens here:
        // a pool/route failure cannot identify which token caused the revert.
        for token in LEGACY_NONTRADABLE_TOKENS {
            failed_tokens.insert(token, 2);
        }
        failed_tokens
    })
}

/// Backrun/flash-arb evaluation telemetry — answers economics-vs-bug: of all
/// evaluate_flash_opportunities calls, how many found a candidate route (cross-pair or
/// cycle through the moved pool) vs none, and how many cleared the profit gate. had_route
/// high but profitable 0 → economics (edges too small); had_route≈0 → pairing/coverage bug.
pub struct BackrunEvalTelem {
    pub calls: std::sync::atomic::AtomicU64,
    pub had_route: std::sync::atomic::AtomicU64,
    pub profitable: std::sync::atomic::AtomicU64,
}
pub fn backrun_eval_telem() -> &'static BackrunEvalTelem {
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicU64;
    static G: OnceLock<BackrunEvalTelem> = OnceLock::new();
    G.get_or_init(|| BackrunEvalTelem { calls: AtomicU64::new(0), had_route: AtomicU64::new(0), profitable: AtomicU64::new(0) })
}

fn is_official_uniswap_v3_pool(pool: &Pool) -> bool {
    use crate::state::pool::PoolVariant;
    let v3 = match &pool.variant {
        PoolVariant::UniswapV3(v) => v,
        _ => return true,
    };
    const UNI_V3_FACTORY: Address = address!("1F98431c8aD98523631AE4a59f267346ea31F984");
    const INIT_CODE_HASH: [u8; 32] = b256!("e34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54").0;
    let (t0, t1) = if pool.token0 < pool.token1 { (pool.token0, pool.token1) } else { (pool.token1, pool.token0) };
    let mut salt_input = [0u8; 96];
    salt_input[12..32].copy_from_slice(t0.as_slice());
    salt_input[44..64].copy_from_slice(t1.as_slice());
    let fee_be = v3.fee.to_be_bytes();
    salt_input[93..96].copy_from_slice(&fee_be[1..]);
    let salt = keccak256(&salt_input);
    let mut create2_input = [0u8; 85];
    create2_input[0] = 0xff;
    create2_input[1..21].copy_from_slice(UNI_V3_FACTORY.as_slice());
    create2_input[21..53].copy_from_slice(salt.as_slice());
    create2_input[53..85].copy_from_slice(&INIT_CODE_HASH);
    let hash = keccak256(&create2_input);
    let expected = Address::from_slice(&hash[12..]);
    pool.address == expected
}

impl FlashLoanArbStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        provider: Arc<RootProvider>,
        contract_address: Address,
        preflight_from: Address,
        _revm_sim: Arc<crate::simulator::RevmSimulator>,
        _tax_checker: Arc<crate::simulator::tax_checker::TaxChecker>,
    ) -> Self {
        let hydration_queue = HydrationQueue::new(provider.clone(), state.clone());
        info!("   FlashLoanArb (Aristotle) initialized. Ready for 15-hop discovery.");
        Self {
            state,
            gas_oracle,
            usd_oracle,
            excluded_tokens: route_excluded_tokens_global().clone(),
            provider,
            hydration_queue,
            contract_address,
            preflight_from,
            min_profit_usd,
            balancer_flash_fee: BalancerFlashFeeCache::default(),
            lending_flash_premium: LendingFlashPremiumCache::default(),
        }
    }

    pub fn with_balancer_fee_cache(mut self, cache: BalancerFlashFeeCache) -> Self {
        self.balancer_flash_fee = cache;
        self
    }

    pub fn with_lending_flash_premium_cache(mut self, cache: LendingFlashPremiumCache) -> Self {
        self.lending_flash_premium = cache;
        self
    }

    /// Queue a pool address seen in a successful pending-transaction REVM run so
    /// future scans can price it. V4 poolIds are not contract addresses and must
    /// go through the PoolManager-specific discovery path instead.
    pub fn enqueue_unknown_pool_hydration(&self, pool: Address, reason: &str) -> bool {
        self.hydration_queue.enqueue_pool(pool, reason)
    }

    fn min_counterparty_liquidity() -> u128 { 1_000 }

    fn pool_for_evaluation(&self, id: &B256, overlay: &HashMap<B256, Pool>) -> Option<Pool> {
        overlay.get(id).cloned().or_else(|| self.state.get_pool_by_id(id))
    }

    fn find_cross_dex_pairs(
        &self,
        t0: Address,
        t1: Address,
        exclude_id: B256,
        overlay: &HashMap<B256, Pool>,
    ) -> Vec<(B256, B256)> {
        let graph = self.state.pool_graph.read();
        let candidates = graph.pools_for_pair(&t0, &t1);
        let mut pairs = Vec::with_capacity(candidates.len().min(20));
        for id in candidates {
            if id == exclude_id { continue; }
            if let Some(p) = self.pool_for_evaluation(&id, overlay) {
                let (r0, r1) = p.get_virtual_reserves();
                if r0 >= Self::min_counterparty_liquidity() && r1 >= Self::min_counterparty_liquidity() {
                    pairs.push((exclude_id, id));
                    if pairs.len() >= 20 { break; }
                }
            }
        }
        pairs
    }

    fn projected_execution_gas_price_wei(&self) -> u128 {
        let (base_fee, priority_fee) = self.gas_oracle.get_fees();
        base_fee
            .saturating_add(base_fee / 8)
            .saturating_add(1)
            .saturating_add(priority_fee)
    }

    pub async fn evaluate_flash_opportunities(&self, trigger_id: B256, eth_price: f64) -> Option<Opportunity> {
        let overlay = HashMap::new();
        self.evaluate_flash_opportunities_with_overlay(
            trigger_id,
            eth_price,
            &overlay,
        ).await
    }

    /// Evaluate against an immutable, transaction-scoped pool overlay. Predicted
    /// pending state stays local to this call and never contaminates canonical state.
    pub async fn evaluate_flash_opportunities_with_overlay(
        &self,
        trigger_id: B256,
        eth_price: f64,
        overlay: &HashMap<B256, Pool>,
    ) -> Option<Opportunity> {
        use std::sync::atomic::Ordering as TelemOrd;
        let pool = self.pool_for_evaluation(&trigger_id, overlay)?;
        backrun_eval_telem().calls.fetch_add(1, TelemOrd::Relaxed);
        // Score against the same conservative next-block base fee plus priority
        // fee used by the candidate arbiter. The old fixed 1.5 gwei tip caused
        // the strategy to overstate net profit when actual bids were higher.
        let gas_price = self.projected_execution_gas_price_wei();
        let mut had_route = false;
        let borrow_tokens = vec![
            WETH.parse().unwrap(), USDC.parse().unwrap(), USDT.parse().unwrap(), DAI.parse().unwrap(),
        ];
        let mut best_opp: Option<Opportunity> = None;
        let mut max_profit = 0.0;

        for &borrow_token in &borrow_tokens {
            if pool.token0 != borrow_token && pool.token1 != borrow_token { continue; }
            let other_token = if pool.token0 == borrow_token { pool.token1 } else { pool.token0 };
            let cross_pairs = self.find_cross_dex_pairs(pool.token0, pool.token1, trigger_id, overlay);
            for (id_a, id_b) in cross_pairs {
                had_route = true;
                let path = vec![(id_a, other_token), (id_b, borrow_token)];
                self.process_path(&path, borrow_token, gas_price, eth_price, overlay, &mut best_opp, &mut max_profit);
            }
        }

        if best_opp.is_some() {
            backrun_eval_telem().had_route.fetch_add(1, TelemOrd::Relaxed);
            backrun_eval_telem().profitable.fetch_add(1, TelemOrd::Relaxed);
            return best_opp;
        }

        let graph = self.state.pool_graph.read();
        for &borrow_token in &borrow_tokens {
            if pool.token0 != borrow_token && pool.token1 != borrow_token { continue; }
            let multi_paths = graph.find_multi_hop_cycles_capped(&borrow_token, 4, 5_000);
            for path in multi_paths {
                if path.len() < 3 { continue; }
                if path.iter().any(|(id, _)| *id == trigger_id) {
                    had_route = true;
                    self.process_path(&path, borrow_token, gas_price, eth_price, overlay, &mut best_opp, &mut max_profit);
                }
            }
        }
        if had_route { backrun_eval_telem().had_route.fetch_add(1, TelemOrd::Relaxed); }
        if best_opp.is_some() { backrun_eval_telem().profitable.fetch_add(1, TelemOrd::Relaxed); }
        best_opp
    }

    fn golden_section_refine(&self, path: &[(B256, Address)], borrow: Address, lo: u128, hi: u128, provider: &FlashProvider, fee_model: FlashFeeModel, gas_price: u128, eth_price: f64, overlay: &HashMap<B256, Pool>) -> u128 {
        const PHI: f64 = 0.6180339887498949;
        let mut lo_f = lo as f64;
        let mut hi_f = hi.max(lo + 1) as f64;
        for _ in 0..20 {
            let span = hi_f - lo_f;
            if span < lo_f * 0.02 { break; }
            let m1 = lo_f + span * (1.0 - PHI);
            let m2 = lo_f + span * PHI;
            let p1 = self.evaluate_amount(path, borrow, U256::from(m1 as u128), provider, fee_model, gas_price, eth_price, overlay).map(|e| e.risk_adjusted_profit_usd).unwrap_or(f64::NEG_INFINITY);
            let p2 = self.evaluate_amount(path, borrow, U256::from(m2 as u128), provider, fee_model, gas_price, eth_price, overlay).map(|e| e.risk_adjusted_profit_usd).unwrap_or(f64::NEG_INFINITY);
            if p1 < p2 { lo_f = m1; } else { hi_f = m2; }
        }
        ((lo_f + hi_f) * 0.5) as u128
    }

    fn process_path(&self, path: &[(B256, Address)], borrow: Address, gas_price: u128, eth_price: f64, overlay: &HashMap<B256, Pool>, best: &mut Option<Opportunity>, max_p: &mut f64) {
        let first_pool = match self.pool_for_evaluation(&path[0].0, overlay) { Some(p) => p, None => return };
        for provider in PROVIDERS {
            if !provider.supports_borrow_token(borrow) {
                continue;
            }
            let Some(fee_model) = self.fee_model(*provider) else {
                continue;
            };
            let amounts = get_flash_amounts_dynamic(borrow, &first_pool);
            let mut coarse_best_amt: Option<u128> = None;
            let mut coarse_best_profit = f64::NEG_INFINITY;
            for &amt in &amounts {
                if let Some(eval) = self.evaluate_amount(path, borrow, U256::from(amt), provider, fee_model, gas_price, eth_price, overlay) {
                    if eval.risk_adjusted_profit_usd > coarse_best_profit {
                        coarse_best_profit = eval.risk_adjusted_profit_usd; coarse_best_amt = Some(amt);
                    }
                }
            }
            let refined_amt = match coarse_best_amt { Some(ca) => self.golden_section_refine(path, borrow, ca / 2, ca.saturating_mul(2), provider, fee_model, gas_price, eth_price, overlay), None => continue };
            if let Some(eval) = self.evaluate_amount(path, borrow, U256::from(refined_amt), provider, fee_model, gas_price, eth_price, overlay) {
                if eval.risk_adjusted_profit_usd > *max_p {
                    let pool_refs: Vec<&Pool> = eval.simulation.pools.iter().collect();
                    let Some((targets, payloads, values)) = build_non_v4_multihop_steps(
                        &pool_refs,
                        &eval.simulation.token_path,
                        &eval.simulation.intermediate_amts,
                        eval.input_amount,
                        self.contract_address,
                    ) else {
                        let reason = if route_has_v4(&pool_refs) {
                            "v4_route"
                        } else {
                            "no_executable_calls"
                        };
                        warn!(
                            "[ROUTE-ENCODE-SKIP] strategy=FlashArb_Hops{} reason={}",
                            path.len(),
                            reason,
                        );
                        continue;
                    };
                    if targets.is_empty()
                        || targets.len() != payloads.len()
                        || targets.len() != values.len()
                    {
                        let pool_kinds = eval
                            .simulation
                            .pools
                            .iter()
                            .map(|pool| {
                                let kind = match &pool.variant {
                                    crate::state::pool::PoolVariant::UniswapV2(_) => "v2",
                                    crate::state::pool::PoolVariant::UniswapV3(_) => "v3",
                                    crate::state::pool::PoolVariant::UniswapV4(_) => "v4",
                                    crate::state::pool::PoolVariant::BalancerV2(_) => "balancer_v2",
                                    crate::state::pool::PoolVariant::Bancor(_) => "bancor",
                                    crate::state::pool::PoolVariant::Curve(_) => "curve",
                                    crate::state::pool::PoolVariant::FluidDex(_) => "fluid",
                                    crate::state::pool::PoolVariant::Dodo(_) => "dodo",
                                    crate::state::pool::PoolVariant::Maverick(_) => "maverick",
                                    crate::state::pool::PoolVariant::AaveV3(_) => "aave_v3",
                                    crate::state::pool::PoolVariant::MakerPSM(_) => "maker_psm",
                                    crate::state::pool::PoolVariant::CurveV2(_) => "curve_v2",
                                    crate::state::pool::PoolVariant::CowSwapSettlement(_) => "cow_settlement",
                                };
                                format!("{}:{}", pool.address, kind)
                            })
                            .collect::<Vec<_>>()
                            .join(",");
                        warn!(
                            "[ROUTE-ENCODE-SKIP] strategy=FlashArb_Hops{} path_len={} pool_count={} pools=[{}] target_count={} payload_count={} value_count={} reason=route_has_no_executable_calls",
                            path.len(),
                            eval.simulation.token_path.len(),
                            eval.simulation.pools.len(),
                            pool_kinds,
                            targets.len(),
                            payloads.len(),
                            values.len(),
                        );
                        continue;
                    }
                    *max_p = eval.risk_adjusted_profit_usd;
                    info!("[ROUTE] amount={} profit_native={} provider={} path={:?}", refined_amt, eval.simulation.profit_native, provider.name, eval.simulation.token_path);
                    let plan = ExecutionPlan {
                        created_at: current_timestamp(), strategy_name: format!("FlashArb_Hops{}", path.len()), expected_profit: eval.profit_eth_wei,
                        targets, payloads, values, flash_loan_amount: Some(eval.input_amount), flash_loan_token: Some(borrow),
                        flash_loan_provider: Some(provider.name.to_string()), token_path: eval.simulation.token_path.clone(),
                    };
                    *best = Some(Opportunity {
                        strategy: StrategyType::FlashLoanArb, expected_profit: eval.profit_eth_wei, gas_cost: U256::from(eval.gas_total),
                        gas_cost_unit: GasCostUnit::GasUnits, transactions: vec![], target_block: self.state.latest_block.load(Ordering::Relaxed),
                        // No empirical inclusion model is wired yet; do not publish a
                        // fabricated fixed probability as if it were learned data.
                        execution_plan: Some(plan), mev_success_probability: None, jit_bundle_data: None, sandwich_bundle_data: None,
                    });
                }
            }
        }
    }

    fn fee_model(&self, provider: FlashProvider) -> Option<FlashFeeModel> {
        match provider.provider {
            FlashLoanProvider::Balancer => {
                let current_block = self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed);
                self.balancer_flash_fee
                    .snapshot_for_block(current_block)
                    .map(|snapshot| FlashFeeModel::BalancerPercentage(snapshot.fee_percentage))
            }
            FlashLoanProvider::AaveV3 | FlashLoanProvider::AaveV3Premium => {
                let head = self.state.canonical_head()?;
                self.lending_flash_premium
                    .premium_bps_for_head(
                        LendingFlashFeeSource::AaveV3,
                        head.number,
                        head.hash,
                    )
                    .map(|bps| FlashFeeModel::FixedBasisPoints {
                        bps,
                        rounding: BpsRounding::Ceil,
                    })
            }
            FlashLoanProvider::Spark => {
                let head = self.state.canonical_head()?;
                self.lending_flash_premium
                    .premium_bps_for_head(
                        LendingFlashFeeSource::Spark,
                        head.number,
                        head.hash,
                    )
                    .map(|bps| FlashFeeModel::FixedBasisPoints {
                        bps,
                        rounding: BpsRounding::HalfUp,
                    })
            }
            // Morpho Blue currently documents a zero flash-loan fee. Providers
            // whose active fee source has not been verified stay out of sizing.
            FlashLoanProvider::MorphoBlue => Some(FlashFeeModel::FixedBasisPoints {
                bps: 0,
                rounding: BpsRounding::Ceil,
            }),
            _ => None,
        }
    }

    fn evaluate_amount(&self, path: &[(B256, Address)], borrow: Address, amount: U256, provider: &FlashProvider, fee_model: FlashFeeModel, gas_price: u128, eth_price: f64, overlay: &HashMap<B256, Pool>) -> Option<FlashEvaluation> {
        let simulation = self.simulate_multi_hop(path, borrow, amount, fee_model, overlay)?;
        let base_gas = 160_000u64;
        let gas_total = base_gas + simulation.pools.iter().map(|p| match &p.variant {
            crate::state::pool::PoolVariant::UniswapV3(_) | crate::state::pool::PoolVariant::UniswapV4(_) => 140_000u64,
            _ => 80_000u64,
        }).sum::<u64>();
        if !eth_price.is_finite() || eth_price <= 0.0 {
            return None;
        }
        let gas_cost_usd = (gas_total as f64 * gas_price as f64 / 1e18) * eth_price;
        let (token_decimals, token_price_usd) = match borrow {
            a if a == WETH.parse::<Address>().unwrap() => (18u32, eth_price),
            a if a == USDC.parse::<Address>().unwrap() || a == USDT.parse::<Address>().unwrap() => (6u32, 1.0f64),
            a if a == DAI.parse::<Address>().unwrap() => (18u32, 1.0f64),
            // Tokens without a trusted price source are not used as borrow assets.
            _ => return None,
        };
        let profit_native = u128::try_from(simulation.profit_native).ok()? as f64;
        let profit_usd = (profit_native / 10f64.powi(token_decimals as i32)) * token_price_usd;
        let net_profit_usd = profit_usd - gas_cost_usd;
        let min_net_profit_usd = crate::pricing::profit::effective_min_net_profit_usd(
            self.min_profit_usd,
        );
        if !net_profit_usd.is_finite() || net_profit_usd < min_net_profit_usd {
            return None;
        }
        let profit_eth_wei = if eth_price > 0.0 { U256::from((profit_usd / eth_price * 1e18) as u128) } else { U256::ZERO };
        Some(FlashEvaluation {
            input_amount: amount, simulation, gross_profit_usd: profit_usd, net_profit_usd,
            gas_cost_usd, success_probability: 1.0, risk_adjusted_profit_usd: net_profit_usd,
            gas_total, profit_eth_wei,
        })
    }

    fn simulate_multi_hop(&self, path: &[(B256, Address)], borrow: Address, amount: U256, fee_model: FlashFeeModel, overlay: &HashMap<B256, Pool>) -> Option<FlashSimulation> {
        let mut curr_amt = amount;
        let mut curr_token = borrow;
        let mut pools = Vec::new();
        let mut t_path = vec![borrow];
        let mut i_amts = Vec::new();
        let current_block = self.state.latest_block.load(Ordering::Relaxed);
        for (_, next_token) in path.iter() {
            if *next_token != borrow && self.excluded_tokens.contains_key(next_token) { return None; }
        }
        for (id, next_token) in path.iter() {
            let pool = self.pool_for_evaluation(id, overlay)?;
            if !flash_arb_supports_pool_variant(&pool.variant) {
                return None;
            }
            let max_stale = if matches!(pool.variant, crate::state::pool::PoolVariant::UniswapV3(_)) { 50u64 } else { 10u64 };
            let pool_age = current_block.checked_sub(pool.last_updated_block);
            if pool.last_updated_block == 0 || pool_age.map(|age| age > max_stale).unwrap_or(true) { return None; }
            let res = compute_pool_impact(&pool, curr_amt, curr_token, detect_dex_fee(&pool).basis_points())?;
            if res.price_impact_pct > 20.0 { return None; }
            curr_amt = res.amount_out * U256::from(9995) / U256::from(10000);
            curr_token = *next_token;
            pools.push(pool);
            t_path.push(curr_token);
            i_amts.push(u128::try_from(curr_amt).ok()?);
        }
        let fee = fee_model.amount(amount);
        let repay = amount + fee;
        if curr_amt <= repay { return None; }
        Some(FlashSimulation { profit_native: curr_amt - repay, expected_received_native: curr_amt, repayment_native: repay, flash_fee_native: fee, pools, token_path: t_path, intermediate_amts: i_amts })
    }
}

#[async_trait]
impl Strategy for FlashLoanArbStrategy {
    fn name(&self) -> &str { "FlashLoanArb" }
    fn priority(&self) -> u8 { 7 }
    fn min_profit(&self) -> f64 { self.min_profit_usd }
    fn signal_categories(&self) -> Vec<SignalCategory> { vec![SignalCategory::PoolUpdate, SignalCategory::PendingTx, SignalCategory::NewBlock] }
    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::PendingTx(tx) => {
                if let Some(intent) = &tx.decoded_intent {
                    if intent.path.len() >= 2 {
                        let eth = self.usd_oracle.get_eth_price_usd();
                        let trigger_pools: Vec<B256> = {
                            let graph = self.state.pool_graph.read();
                            let mut v = Vec::new();
                            for win in intent.path.windows(2) {
                                for id in graph.pools_for_pair(&win[0], &win[1]) {
                                    v.push(id);
                                }
                            }
                            v
                        };
                        for id in trigger_pools {
                            if let Some(opp) = self.evaluate_flash_opportunities(id, eth).await {
                                return Ok(Some(opp));
                            }
                        }
                    }
                }
                Ok(None)
            }
            CollectorEvent::PoolUpdate(update) => {
                let id = update.pool_id.unwrap_or_else(|| {
                    let mut id_bytes = [0u8; 32];
                    id_bytes[12..32].copy_from_slice(update.address.as_slice());
                    B256::from(id_bytes)
                });
                let eth = self.usd_oracle.get_eth_price_usd();
                Ok(self.evaluate_flash_opportunities(id, eth).await)
            }
            CollectorEvent::NewBlock(_) => {
                let weth: Address = WETH.parse().unwrap();
                let gas_price = self.projected_execution_gas_price_wei();
                let eth = self.usd_oracle.get_eth_price_usd();
                let graph = self.state.pool_graph.read();
                let multi_paths = graph.find_multi_hop_cycles_capped(&weth, 4, 1_000);
                drop(graph);
                let mut best_opp: Option<Opportunity> = None;
                let mut max_p = 0.0;
                let overlay = HashMap::new();
                for path in multi_paths { self.process_path(&path, weth, gas_price, eth, &overlay, &mut best_opp, &mut max_p); }
                Ok(best_opp)
            }
            _ => Ok(None),
        }
    }
    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> { Ok(None) }
    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> { Ok(None) }
    async fn estimate_gas_cost(&self, _opp: &Opportunity) -> Result<u64> { Ok(400_000) }
}

pub struct FlashArbHandle(pub Arc<FlashLoanArbStrategy>);
#[async_trait]
impl Strategy for FlashArbHandle {
    fn name(&self) -> &str { self.0.name() }
    fn priority(&self) -> u8 { self.0.priority() }
    fn min_profit(&self) -> f64 { self.0.min_profit() }
    fn signal_categories(&self) -> Vec<SignalCategory> { self.0.signal_categories() }
    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> { self.0.process_event(event).await }
    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> { self.0.analyze_transaction(tx).await }
    async fn analyze_pools(&self, pools: &[PoolState]) -> Result<Option<Opportunity>> { self.0.analyze_pools(pools).await }
    async fn estimate_gas_cost(&self, opp: &Opportunity) -> Result<u64> { self.0.estimate_gas_cost(opp).await }
}

fn current_timestamp() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_tokens_are_seeded_into_route_exclusion_filter() {
        let failures = route_excluded_tokens_global();
        for token in LEGACY_NONTRADABLE_TOKENS {
            assert!(failures
                .get(&token)
                .map(|count| *count >= 2)
                .unwrap_or(false));
        }
    }

    #[test]
    fn flash_arb_fails_closed_on_v4_without_hook_aware_quote_model() {
        let v4 = crate::state::pool::UniswapV4Pool {
            pool_id: [0; 32],
            sqrt_price_x96: U256::from(1),
            liquidity: 1,
            tick: 0,
            fee: 3_000,
            hook_address: None,
            tick_spacing: 60,
        };
        assert!(!flash_arb_supports_pool_variant(
            &crate::state::pool::PoolVariant::UniswapV4(v4)
        ));
    }
}
