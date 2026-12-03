//! Cross-DEX Arbitrage - Find price differences across multiple DEXes

use alloy::primitives::{Address, Bytes, U256};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::RwLock;
use async_trait::async_trait;
use anyhow::Result;
use tracing::{debug, info};

use crate::collector::CollectorEvent;
use crate::pricing::gas::GasOracle;
use crate::pricing::oracle::UsdOracle;
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::executor::swap_encoder::build_multihop_steps;
use crate::pricing::impact::compute_pool_impact;
use crate::pricing::fee_calculator::detect_dex_fee;
use crate::types::{ExecutionPlan, Opportunity, PendingTransaction, PoolState, PoolType, StrategyType};

/// Supported DEX types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DexType {
    UniswapV2,
    UniswapV3,
    SushiSwap,
    Curve,
    Balancer,
    PancakeSwap,
}

/// Price quote from a DEX
#[derive(Debug, Clone)]
pub struct DexQuote {
    pub dex: DexType,
    pub pool: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in: U256,
    pub amount_out: U256,
    pub price: f64, // token_out / token_in
    pub liquidity: U256,
    pub fee_bps: u32,
}

/// Arbitrage path across DEXes
#[derive(Debug, Clone)]
pub struct CrossDexPath {
    pub buy_dex: DexType,
    pub sell_dex: DexType,
    pub buy_pool: Address,
    pub sell_pool: Address,
    pub token: Address,
    pub base_token: Address, // Usually WETH
    pub buy_price: f64,
    pub sell_price: f64,
    pub spread_bps: i32, // Basis points profit
    pub optimal_amount: U256,
    pub expected_profit: U256,
}

/// Cross-DEX Strategy
pub struct CrossDexArbitrage {
    /// Price cache per DEX per pair
    price_cache: RwLock<HashMap<(DexType, Address, Address), DexQuote>>,
    /// Minimum spread to act (basis points)
    min_spread_bps: i32,
    /// Maximum trade size in base token
    max_trade_size: U256,
    /// Known DEX router addresses
    routers: HashMap<DexType, Address>,
    /// Contract address for execution
    contract_address: Address,
}

impl CrossDexArbitrage {
    pub fn new(min_spread_bps: i32, max_trade_size: U256, contract_address: Address) -> Self {
        let mut routers = HashMap::new();
        routers.insert(
            DexType::UniswapV2,
            "0x7a250d5630B4cF539739dF2C5dAcb4c659F2488D"
                .parse()
                .unwrap(),
        );
        routers.insert(
            DexType::UniswapV3,
            "0xE592427A0AEce92De3Edee1F18E0157C05861564"
                .parse()
                .unwrap(),
        );
        routers.insert(
            DexType::SushiSwap,
            "0xd9e1cE17f2641f24aE83637ab66a2cca9C378B9F"
                .parse()
                .unwrap(),
        );

        Self {
            price_cache: RwLock::new(HashMap::new()),
            min_spread_bps,
            max_trade_size,
            routers,
            contract_address,
        }
    }

    /// Update price quote for a DEX/pair
    pub async fn update_price(&self, quote: DexQuote) {
        let mut cache = self.price_cache.write().await;
        let key = (quote.dex, quote.token_in, quote.token_out);
        cache.insert(key, quote);
    }

    /// Find arbitrage opportunities across DEXes
    pub async fn find_opportunities(&self, token: Address, base: Address) -> Vec<CrossDexPath> {
        let cache = self.price_cache.read().await;
        let mut opportunities = Vec::new();

        // Get all quotes for this pair
        let mut buy_quotes = Vec::new();
        let mut sell_quotes = Vec::new();

        for (&(dex, t_in, t_out), quote) in cache.iter() {
            if t_in == base && t_out == token {
                buy_quotes.push((dex, quote.clone()));
            } else if t_in == token && t_out == base {
                sell_quotes.push((dex, quote.clone()));
            }
        }

        // Find profitable paths: buy on DEX A, sell on DEX B
        for (buy_dex, buy_quote) in &buy_quotes {
            for (sell_dex, sell_quote) in &sell_quotes {
                if buy_dex == sell_dex {
                    continue; // Same DEX, skip
                }

                // Calculate spread
                let buy_price = buy_quote.price;
                let sell_price = sell_quote.price;

                if sell_price <= buy_price {
                    continue; // No profit
                }

                let spread = (sell_price - buy_price) / buy_price;
                let spread_bps = (spread * 10000.0) as i32;

                if spread_bps < self.min_spread_bps {
                    continue; // Below threshold
                }

                // Calculate optimal amount considering liquidity
                let optimal_amount = self.calculate_optimal_amount(
                    buy_quote.liquidity,
                    sell_quote.liquidity,
                    spread_bps,
                );

                let expected_profit = self.estimate_profit(
                    optimal_amount,
                    buy_price,
                    sell_price,
                    buy_quote.fee_bps,
                    sell_quote.fee_bps,
                );

                opportunities.push(CrossDexPath {
                    buy_dex: *buy_dex,
                    sell_dex: *sell_dex,
                    buy_pool: buy_quote.pool,
                    sell_pool: sell_quote.pool,
                    token,
                    base_token: base,
                    buy_price,
                    sell_price,
                    spread_bps,
                    optimal_amount,
                    expected_profit,
                });
            }
        }

        // Sort by expected profit
        opportunities.sort_by(|a, b| b.expected_profit.cmp(&a.expected_profit));
        opportunities
    }

    /// Calculate optimal trade amount
    fn calculate_optimal_amount(&self, buy_liq: U256, sell_liq: U256, _spread_bps: i32) -> U256 {
        // Use minimum liquidity as constraint
        let min_liq = buy_liq.min(sell_liq);

        // Trade up to 1% of minimum liquidity, capped by max_trade_size
        let optimal = min_liq / U256::from(100);
        optimal.min(self.max_trade_size)
    }

    /// Estimate profit from trade
    fn estimate_profit(
        &self,
        amount: U256,
        buy_price: f64,
        sell_price: f64,
        buy_fee: u32,
        sell_fee: u32,
    ) -> U256 {
        let amount_f = amount.to::<u128>() as f64;

        // Tokens received after buying
        let tokens_bought = amount_f / buy_price * (10000.0 - buy_fee as f64) / 10000.0;

        // Base received after selling
        let base_received = tokens_bought * sell_price * (10000.0 - sell_fee as f64) / 10000.0;

        // Profit
        let profit = base_received - amount_f;

        if profit > 0.0 {
            U256::from(profit as u128)
        } else {
            U256::ZERO
        }
    }

    /// Convert path to opportunity
    pub fn path_to_opportunity(&self, path: &CrossDexPath) -> Opportunity {
        Opportunity {
            strategy: StrategyType::CrossDexArb,
            expected_profit: path.expected_profit,
            gas_cost: U256::from(300_000u64), // Estimate
            transactions: vec![],
            target_block: 0, // V21: fixed by main.rs centralized fallback
            execution_plan: Some(ExecutionPlan {
                created_at: current_timestamp(),
                strategy_name: format!("CrossDex_{:?}_{:?}", path.buy_dex, path.sell_dex),
                expected_profit: path.expected_profit,
                targets: vec![path.buy_pool, path.sell_pool],
                payloads: vec![Bytes::new(), Bytes::new()], // Buy + Sell
                values: vec![U256::ZERO, U256::ZERO],
                flash_loan_amount: Some(path.optimal_amount),
            flash_loan_token: None,
            flash_loan_provider: None,
            }),
            mev_success_probability: None,
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        }
    }

    /// Get price spread between two DEXes
    pub async fn get_spread(
        &self,
        dex_a: DexType,
        dex_b: DexType,
        token: Address,
        base: Address,
    ) -> Option<i32> {
        let cache = self.price_cache.read().await;

        let quote_a = cache.get(&(dex_a, base, token))?;
        let quote_b = cache.get(&(dex_b, token, base))?;

        let spread = (quote_b.price - quote_a.price) / quote_a.price;
        Some((spread * 10000.0) as i32)
    }
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}


/// Strategy wrapper for CrossDexArbitrage that implements the Strategy trait
pub struct CrossDexStrategy {
    inner: CrossDexArbitrage,
    state: Arc<State>,
    #[allow(dead_code)]
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    min_profit_usd: f64,
}

impl CrossDexStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        info!("   Cross-DEX Arbitrage strategy initialized (min_profit: ${:.2})", min_profit_usd);
        let inner = CrossDexArbitrage::new(
            15, // 0.15% min spread (15 bps)
            U256::from(50_000_000_000_000_000_000u128), // 50 ETH max trade
            contract_address,
        );
        Self {
            inner,
            state,
            gas_oracle,
            usd_oracle,
            min_profit_usd,
        }
    }
}

/// Well-known token addresses for scanning
const WETH_ADDR: &str = "0xC02aaA39b223FE8D0A6e5c4F27eAD9083C756Cc2";
const USDC_ADDR: &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
const USDT_ADDR: &str = "0xdAC17F958D2ee523a2206206994597C13D831ec7";
const DAI_ADDR:  &str = "0x6B175474E89094C44Da98b954EedeAC495271d0F";
const WBTC_ADDR: &str = "0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599";

#[async_trait]
impl Strategy for CrossDexStrategy {
    fn name(&self) -> &str {
        "CrossDexArbitrage"
    }

    fn priority(&self) -> u8 {
        7 // High priority - cross-DEX arbs are time-sensitive
    }

    fn min_profit(&self) -> f64 {
        self.min_profit_usd
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::PoolUpdate(update) => {
                let weth: Address = WETH_ADDR.parse().unwrap_or(Address::ZERO);
                let usdc: Address = USDC_ADDR.parse().unwrap_or(Address::ZERO);
                let usdt: Address = USDT_ADDR.parse().unwrap_or(Address::ZERO);
                let dai: Address = DAI_ADDR.parse().unwrap_or(Address::ZERO);
                let wbtc: Address = WBTC_ADDR.parse().unwrap_or(Address::ZERO);
                let majors = [weth, usdc, usdt, dai, wbtc];

                let (token0, token1, price_src, src_addr, src_fee_bps) = {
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
                    let fee = detect_dex_fee(&pool).basis_points();
                    (t0, t1, price, pool.address, fee)
                };

                let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
                let (base_fee, prio) = self.gas_oracle.get_fees();
                let gas_price = base_fee + prio;
                let gas_eth = (300_000u128 * gas_price) as f64 / 1e18;

                let mut best_profit_usd = 0.0f64;
                let mut best_opp: Option<Opportunity> = None;

                let mut near_miss_count = 0u32;

                for pool_ref in self.state.pools.iter() {
                    let p = pool_ref.value();
                    if p.address == src_addr { continue; }
                    if p.token0 != token0 || p.token1 != token1 { continue; }
                    let (r0p, r1p) = p.get_virtual_reserves();
                    if r0p < 1000 || r1p < 1000 { continue; }
                    let price_dst = r1p as f64 / r0p as f64;
                    let dst_fee_bps = detect_dex_fee(&p).basis_points();
                    let counter_addr = p.address;
                    drop(pool_ref);

                    let gross_bps = (price_src.max(price_dst) - price_src.min(price_dst)) / price_src.max(price_dst) * 10000.0;
                    // Dynamic fee: use actual combined fees of both pools
                    let combined_fee_bps = (src_fee_bps + dst_fee_bps) as f64;
                    let net_bps = gross_bps - combined_fee_bps;

                    // Log near-misses (within 5bps of profitability) for diagnostics
                    if net_bps > -5.0 && net_bps <= 1.0 && near_miss_count < 3 {
                        near_miss_count += 1;
                        info!("CROSSDEX-NEAR: gross={:.1}bps fees={:.0}bps net={:.1}bps src={:.8} dst={:.8} srcFee={}bps dstFee={}bps",
                            gross_bps, combined_fee_bps, net_bps, src_addr, counter_addr, src_fee_bps, dst_fee_bps);
                    }

                    if net_bps < 1.0 { continue; }
                    if net_bps > 500.0 { continue; } // spread cap: >5% = stale reserves

                    let net_eth = 1.0 * net_bps / 10000.0 - gas_eth;
                    let net_usd = net_eth * eth_price;

                    if net_usd > 10000.0 { continue; } // sanity cap
                    if net_usd > self.min_profit_usd && net_usd > best_profit_usd {
                        best_profit_usd = net_usd;
                        let (buy_addr, sell_addr) = if price_src < price_dst {
                            (src_addr, counter_addr)
                        } else {
                            (counter_addr, src_addr)
                        };
                        // Simulation verification: check actual swap profitability
                        let flash_amt = U256::from(100_000_000_000_000_000u128); // 0.1 ETH
                        {
                            let buy_pool = match self.state.pools.get(&buy_addr) {
                                Some(r) => r.clone(),
                                None => continue,
                            };
                            let sell_pool = match self.state.pools.get(&sell_addr) {
                                Some(r) => r.clone(),
                                None => continue,
                            };
                            let weth_a: Address = WETH_ADDR.parse().unwrap_or(Address::ZERO);
                            // Determine swap direction based on pool structure
                            let (first_pool, second_pool, first_token_in) = if token0 == weth_a {
                                (sell_pool.clone(), buy_pool.clone(), weth_a) // WETH->Token via sell pool (high price)
                            } else if token1 == weth_a {
                                (buy_pool.clone(), sell_pool.clone(), weth_a) // WETH->Token via buy pool
                            } else { continue; };
                            let fee1 = detect_dex_fee(&first_pool).basis_points();
                            let step1 = compute_pool_impact(&first_pool, flash_amt, first_token_in, fee1);
                            let token_mid = match step1 { Some(imp) => imp.amount_out, None => continue };
                            let other_token = if first_pool.token0 == first_token_in { first_pool.token1 } else { first_pool.token0 };
                            let fee2 = detect_dex_fee(&second_pool).basis_points();
                            let step2 = compute_pool_impact(&second_pool, token_mid, other_token, fee2);
                            let weth_back = match step2 { Some(imp) => imp.amount_out, None => continue };
                            if weth_back <= flash_amt {
                                debug!("CROSSDEX-SIMFAIL: {:.0}bps spread but sim shows loss: in={} out={}", net_bps, flash_amt, weth_back);
                                continue;
                            }
                            let sim_profit_eth = (weth_back - flash_amt).to::<u128>() as f64 / 1e18;
                            let sim_profit_usd = sim_profit_eth * eth_price;
                            if sim_profit_usd < self.min_profit_usd { continue; }
                        }
                        info!("CROSSDEX-SIM-OK: net={:.0}bps gross={:.0}bps usd={:.2}", net_bps, gross_bps, net_usd);
                        let block = self.state.latest_block.load(Ordering::Relaxed);
                        let opp = {
                            let buy_clone = match self.state.pools.get(&buy_addr) {
                                Some(r) => r.clone(),
                                None => continue,
                            };
                            let sell_clone = match self.state.pools.get(&sell_addr) {
                                Some(r) => r.clone(),
                                None => continue,
                            };

                            let weth_a: Address = WETH_ADDR.parse().unwrap_or(Address::ZERO);
                            let (token_path, pools_ord) = if token0 == weth_a {
                                (vec![weth_a, token1, weth_a], vec![sell_clone.clone(), buy_clone.clone()])
                            } else if token1 == weth_a {
                                (vec![weth_a, token0, weth_a], vec![buy_clone.clone(), sell_clone.clone()])
                            } else {
                                continue;
                            };

                            let flash_amt = U256::from(100_000_000_000_000_000u128);
                            let pool_refs: Vec<&crate::state::pool::Pool> = pools_ord.iter().collect();
                            let amts = vec![1u128; pools_ord.len()];
                            let (tgt, pld, val) = build_multihop_steps(
                                &pool_refs, &token_path, &amts, flash_amt, self.inner.contract_address,
                            );

                            Opportunity {
                                strategy: StrategyType::CrossDexArb,
                                expected_profit: U256::from((net_eth.max(0.0) * 1e18) as u128),
                                gas_cost: U256::from(300_000u128 * gas_price),
                                transactions: vec![],
                                target_block: block + 1,
                                execution_plan: Some(ExecutionPlan {
                                    created_at: current_timestamp(),
                                    strategy_name: "CrossDex".to_string(),
                                    expected_profit: U256::from((net_eth.max(0.0) * 1e18) as u128),
                                    targets: tgt,
                                    payloads: pld,
                                    values: val,
                                    flash_loan_amount: Some(flash_amt),
                                    flash_loan_token: None,
            flash_loan_provider: None,
                                }),
                                mev_success_probability: Some(0.5),
                                jit_bundle_data: None,
            sandwich_bundle_data: None,
                            }
                        };
                        best_opp = Some(opp);
                    }
                }
                Ok(best_opp)
            }
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        Ok(None) // Cross-dex arbs are pool-state driven, not tx-driven
    }

    async fn analyze_pools(&self, pools: &[PoolState]) -> Result<Option<Opportunity>> {
        info!("CROSSDEX: analyze_pools called with {} pools", pools.len());
        let weth: Address = WETH_ADDR.parse().unwrap_or(Address::ZERO);
        let usdc: Address = USDC_ADDR.parse().unwrap_or(Address::ZERO);
        let usdt: Address = USDT_ADDR.parse().unwrap_or(Address::ZERO);
        let dai: Address = DAI_ADDR.parse().unwrap_or(Address::ZERO);
        let wbtc: Address = WBTC_ADDR.parse().unwrap_or(Address::ZERO);
        let majors = [weth, usdc, usdt, dai, wbtc];
        let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
        let (base_fee, prio) = self.gas_oracle.get_fees();
        let gas_price = base_fee + prio;

        // Phase 1: Collect prices from batch (fee-aware)
        let mut pair_pools: HashMap<(Address, Address), Vec<(Address, f64, u32)>> = HashMap::new();
        let mut seen_pairs: Vec<(Address, Address)> = Vec::new();

        for pool in pools {
            if !majors.contains(&pool.token0) && !majors.contains(&pool.token1) { continue; }
            let key = if pool.token0 < pool.token1 {
                (pool.token0, pool.token1)
            } else {
                (pool.token1, pool.token0)
            };

            let fee_bps: u32 = match pool.pool_type {
                PoolType::UniswapV3 => {
                    if pool.fee > 100 { pool.fee / 100 } else if pool.fee > 0 { pool.fee } else { 30 }
                },
                _ => if pool.fee > 0 && pool.fee <= 100 { pool.fee } else { 30 },
            };

            if let Some(sp) = self.state.pools.get(&pool.address) {
                let p = sp.value();
                let (r0, r1) = p.get_virtual_reserves();
                if r0 < 1000 || r1 < 1000 { continue; }
                let price = if p.token0 < p.token1 {
                    r1 as f64 / r0 as f64
                } else {
                    r0 as f64 / r1 as f64
                };
                if !seen_pairs.contains(&key) { seen_pairs.push(key); }
                pair_pools.entry(key).or_default().push((pool.address, price, fee_bps));
            }
        }

        info!("CROSSDEX: Phase1 done: {} pairs, {} total entries", seen_pairs.len(), pair_pools.values().map(|v| v.len()).sum::<usize>());
        // Phase 2: Supplement from state.pools for pairs with < 3 pools
        let mut scan_count = 0u32;
        for key in seen_pairs.iter() {
            let entry_len = pair_pools.get(key).map(|v| v.len()).unwrap_or(0);
            if entry_len >= 3 || scan_count >= 5 { continue; }
            scan_count += 1;
            let (t0, t1) = *key;
            let existing_addrs: Vec<Address> = pair_pools.get(key)
                .map(|v| v.iter().map(|(a, _, _)| *a).collect())
                .unwrap_or_default();

            for pool_ref in self.state.pools.iter() {
                let p = pool_ref.value();
                let norm = if p.token0 < p.token1 {
                    (p.token0, p.token1)
                } else {
                    (p.token1, p.token0)
                };
                if norm != (t0, t1) { continue; }
                if existing_addrs.contains(&p.address) { continue; }
                let (r0, r1) = p.get_virtual_reserves();
                if r0 < 1000 || r1 < 1000 { continue; }
                let price = if p.token0 < p.token1 {
                    r1 as f64 / r0 as f64
                } else {
                    r0 as f64 / r1 as f64
                };
                let real_fee = detect_dex_fee(&p).basis_points();
                pair_pools.entry(*key).or_default().push((p.address, price, real_fee));
                if pair_pools.get(key).map(|v| v.len()).unwrap_or(0) >= 20 { break; }
            }
        }

        info!("CROSSDEX: Phase2 done: {} pairs, {} total entries", pair_pools.len(), pair_pools.values().map(|v| v.len()).sum::<usize>());
        // Phase 3: Find best spread with actual fees
        let mut best_profit_usd = 0.0f64;
        let mut best_opp: Option<Opportunity> = None;

        for (_pair, group) in &pair_pools {
            if group.len() < 2 { continue; }

            let prices: Vec<f64> = group.iter().map(|(_, p, _)| *p).collect();
            let min_p = prices.iter().cloned().fold(f64::MAX, f64::min);
            let max_p = prices.iter().cloned().fold(f64::MIN, f64::max);
            let range_bps = if min_p > 0.0 { (max_p - min_p) / min_p * 10000.0 } else { 0.0 };
            if range_bps > 5.0 {
                info!("CROSSDEX-DIAG: pools={} range={:.1}bps min_fee={}",
                    group.len(), range_bps,
                    group.iter().map(|(_, _, f)| *f).min().unwrap_or(30));
            }

            for i in 0..group.len() {
                for j in (i + 1)..group.len() {
                    let (addr_i, price_i, fee_i) = group[i];
                    let (addr_j, price_j, fee_j) = group[j];
                    if price_i <= 0.0 || price_j <= 0.0 { continue; }

                    let (buy_addr, sell_addr, low_p, high_p, buy_fee, sell_fee) = if price_i < price_j {
                        (addr_i, addr_j, price_i, price_j, fee_i, fee_j)
                    } else {
                        (addr_j, addr_i, price_j, price_i, fee_j, fee_i)
                    };

                    let gross_bps = (high_p - low_p) / low_p * 10000.0;
                    let total_fee = (buy_fee + sell_fee) as f64;
                    let net_bps = gross_bps - total_fee;
                    if net_bps < 1.0 { continue; }
                    if net_bps > 500.0 { continue; } // spread cap: >5% = stale reserves

                    let trade_eth = 1.0_f64;
                    let gas_eth = (300_000u128 * gas_price) as f64 / 1e18;
                    let net_eth = trade_eth * net_bps / 10000.0 - gas_eth;
                    let net_usd = net_eth * eth_price;
                    if net_usd > 10000.0 { continue; } // sanity cap

                    if net_usd > self.min_profit_usd && net_usd > best_profit_usd {
                        best_profit_usd = net_usd;
                        info!("CROSSDEX: {:.0}bps net (gross={:.0} fee={}) buy={:?} sell={:?} usd={:.2}",
                            net_bps, gross_bps, total_fee as u32, buy_addr, sell_addr, net_usd);
                        let block = self.state.latest_block.load(Ordering::Relaxed);
                        let opp = {
                            let buy_clone = match self.state.pools.get(&buy_addr) {
                                Some(r) => r.clone(),
                                None => continue,
                            };
                            let sell_clone = match self.state.pools.get(&sell_addr) {
                                Some(r) => r.clone(),
                                None => continue,
                            };

                            let weth_a: Address = WETH_ADDR.parse().unwrap_or(Address::ZERO);
                            let (token_path, pools_ord) = if buy_clone.token0 == weth_a {
                                (vec![weth_a, buy_clone.token1, weth_a], vec![sell_clone.clone(), buy_clone.clone()])
                            } else if buy_clone.token1 == weth_a {
                                (vec![weth_a, buy_clone.token0, weth_a], vec![buy_clone.clone(), sell_clone.clone()])
                            } else {
                                continue;
                            };

                            let flash_amt = U256::from(100_000_000_000_000_000u128);
                            let pool_refs: Vec<&crate::state::pool::Pool> = pools_ord.iter().collect();
                            let amts = vec![1u128; pools_ord.len()];
                            let (tgt, pld, val) = build_multihop_steps(
                                &pool_refs, &token_path, &amts, flash_amt, self.inner.contract_address,
                            );

                            Opportunity {
                                strategy: StrategyType::CrossDexArb,
                                expected_profit: U256::from((net_eth.max(0.0) * 1e18) as u128),
                                gas_cost: U256::from(300_000u128 * gas_price),
                                transactions: vec![],
                                target_block: block + 1,
                                execution_plan: Some(ExecutionPlan {
                                    created_at: current_timestamp(),
                                    strategy_name: "CrossDex".to_string(),
                                    expected_profit: U256::from((net_eth.max(0.0) * 1e18) as u128),
                                    targets: tgt,
                                    payloads: pld,
                                    values: val,
                                    flash_loan_amount: Some(flash_amt),
                                    flash_loan_token: None,
            flash_loan_provider: None,
                                }),
                                mev_success_probability: Some(0.5),
                                jit_bundle_data: None,
            sandwich_bundle_data: None,
                            }
                        };
                        best_opp = Some(opp);
                    }
                }
            }
        }

        Ok(best_opp)
    }

    async fn estimate_gas_cost(&self, _opportunity: &Opportunity) -> Result<u64> {
        Ok(300_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_find_opportunities() {
        let strategy = CrossDexArbitrage::new(
            10,                                         // 0.1% minimum spread
            U256::from(10_000_000_000_000_000_000u128), // 10 ETH max
            Address::ZERO,
        );

        let token = Address::repeat_byte(1);
        let base = Address::repeat_byte(2);

        // Add buy quote (Uniswap V2)
        strategy
            .update_price(DexQuote {
                dex: DexType::UniswapV2,
                pool: Address::repeat_byte(3),
                token_in: base,
                token_out: token,
                amount_in: U256::from(1_000_000_000_000_000_000u128),
                amount_out: U256::from(100_000_000_000_000_000u128),
                price: 0.1,
                liquidity: U256::from(1000_000_000_000_000_000_000u128),
                fee_bps: 30,
            })
            .await;

        // Add sell quote (SushiSwap, higher price)
        strategy
            .update_price(DexQuote {
                dex: DexType::SushiSwap,
                pool: Address::repeat_byte(4),
                token_in: token,
                token_out: base,
                amount_in: U256::from(100_000_000_000_000_000u128),
                amount_out: U256::from(1_050_000_000_000_000_000u128),
                price: 10.5, // 5% higher
                liquidity: U256::from(500_000_000_000_000_000_000u128),
                fee_bps: 30,
            })
            .await;

        let opps = strategy.find_opportunities(token, base).await;
        assert!(!opps.is_empty());
        assert!(opps[0].spread_bps > 0);
    }
}
