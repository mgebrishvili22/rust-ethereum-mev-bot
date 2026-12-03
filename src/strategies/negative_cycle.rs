//! Global Negative-Cycle Arbitrage Engine.
//!
//! The "brain over speed" strategy. Most bots search 2-3 hop cycles on a curated set of
//! liquid pools because they optimise for LATENCY. We are latency-disadvantaged anyway
//! (Tbilisi node), so we spend that time on COMPUTE instead: model the whole multi-venue
//! token graph over route types with supported quote and execution paths, then run
//! Bellman-Ford / SPFA negative-cycle
//! detection. A negative cycle (product of marginal rates after fees > 1) is an
//! arbitrage of ANY length — including the long, obscure cross-venue cycles a shallow
//! fast searcher can never reach. We find what competitors don't even compute.
//!
//! Edge weight = -ln(mid_price) where mid_price is the no-impact marginal rate. Around a
//! cycle the sum of -ln = -ln(product of rates); sum < 0 ⟺ product > 1 ⟺ profit. REVM is
//! still the final money gate — this layer only proposes the cycle.

use std::collections::HashMap;
use std::sync::Arc;
use async_trait::async_trait;
use anyhow::Result;
use alloy::primitives::{Address, U256};
use tracing::info;

use crate::types::{Opportunity, PendingTransaction, PoolState, ExecutionPlan, GasCostUnit, StrategyType};
use crate::collector::CollectorEvent;
use crate::opportunity_engine::SignalCategory;
use crate::state::State;
use crate::state::pool::{supported_v3_factory, CurvePoolType, CurveV2AbiFamily, Pool, PoolVariant};
use crate::pricing::oracle::UsdOracle;
use crate::pricing::gas::GasOracle;
use crate::pricing::impact::compute_pool_impact;
use crate::pricing::fee_calculator::detect_dex_fee;
use crate::executor::balancer_fee::BalancerFlashFeeCache;
use crate::executor::swap_encoder::build_non_v4_multihop_steps;
use crate::strategies::traits::Strategy;

const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const USDC: Address = alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const USDT: Address = alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7");
const DAI: Address  = alloy::primitives::address!("6B175474E89094C44Da98b954EedeAC495271d0F");
const WBTC: Address = alloy::primitives::address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
/// Flash-loanable anchors — a usable cycle must pass through one of these.
const HUBS: [Address; 4] = [WETH, USDC, USDT, DAI];

// A pool enters the graph only if one side is an ANCHOR (hubs + the deepest non-hub
// tokens). This keeps the graph to the LIQUID, flash-loanable core — global negative-cycle
// detection on the full 14k-node dust graph is O(V·E) and takes 60s; anchored, it's a few
// thousand edges and sub-second. Useful cycles are hub-anchored anyway (flash loan), and
// alternating anchor↔token edges still yield real multi-hop cross-venue cycles.
const ANCHORS: [Address; 9] = [
    WETH, USDC, USDT, DAI, WBTC,
    alloy::primitives::address!("7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0"), // wstETH
    alloy::primitives::address!("ae7ab96520DE3A18E5e111B5EaAb095312D7fE84"), // stETH
    alloy::primitives::address!("853d955aCEf822Db058eb8505911ED77F175b99e"), // FRAX
    alloy::primitives::address!("f939E0A03FB07F59A73314E73794Be0E57ac1b4E"), // crvUSD
];
#[inline]
fn is_anchor(t: Address) -> bool { ANCHORS.contains(&t) }

/// A directed edge token[from] --pool--> token[to], weight = -ln(marginal rate).
#[derive(Clone)]
struct Edge { to: usize, weight: f64, pool: Address }

pub struct NegativeCycleEngine {
    state: Arc<State>,
    usd_oracle: Arc<UsdOracle>,
    gas_oracle: Arc<GasOracle>,
    contract_address: Address,
    min_profit_usd: f64,
    balancer_flash_fee_cache: BalancerFlashFeeCache,
    // The full-graph scan is heavy (seconds). It runs in a background thread and parks the
    // best opportunity here; process_event just hands it off — so the event loop never
    // blocks on the search. For persistent long-tail cycles a few-second refresh is fine.
    cached: Arc<tokio::sync::Mutex<Option<Opportunity>>>,
}

impl NegativeCycleEngine {
    pub fn new(
        state: Arc<State>,
        usd_oracle: Arc<UsdOracle>,
        gas_oracle: Arc<GasOracle>,
        contract_address: Address,
        min_profit_usd: f64,
    ) -> Self {
        Self { state, usd_oracle, gas_oracle, contract_address, min_profit_usd,
            balancer_flash_fee_cache: BalancerFlashFeeCache::default(),
            cached: Arc::new(tokio::sync::Mutex::new(None)) }
    }

    pub fn with_balancer_fee_cache(mut self, cache: BalancerFlashFeeCache) -> Self {
        self.balancer_flash_fee_cache = cache;
        self
    }

    /// Normalize a cycle's raw starting-token profit into ETH wei. Routes whose
    /// borrow token has no trusted USD/decimal policy are rejected from this path.
    fn profit_token_to_eth_wei(token: Address, profit: U256, eth_price_usd: f64) -> Option<U256> {
        let raw: u128 = profit.try_into().ok()?;
        if token == WETH {
            return Some(U256::from(raw));
        }
        let decimals = if token == USDC || token == USDT {
            6
        } else if token == DAI {
            18
        } else {
            return None;
        };
        let token_units = raw as f64 / 10_f64.powi(decimals);
        let eth_wei = token_units / eth_price_usd * 1e18;
        if !eth_wei.is_finite() || eth_wei <= 0.0 || eth_wei > u128::MAX as f64 {
            return None;
        }
        Some(U256::from(eth_wei.ceil() as u128))
    }

    /// Background scanner — runs the heavy graph search off the event loop on a blocking
    /// thread, parking the best find for process_event to pick up.
    pub async fn run_scanner(self: Arc<Self>) {
        use tokio::time::{sleep, Duration};
        info!("[NEG-CYCLE] background scanner started");
        loop {
            let scan_head = self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed);
            let me = self.clone();
            let opp = tokio::task::spawn_blocking(move || me.scan()).await.ok().flatten();
            let mut cached = self.cached.lock().await;
            if self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed) == scan_head {
                let mut opp = opp;
                if let Some(candidate) = &mut opp {
                    candidate.target_block = scan_head.saturating_add(1);
                }
                *cached = opp;
            } else {
                tracing::debug!(
                    "[NEG-CYCLE] discarded scan result after head advanced scan_head={} latest_head={}",
                    scan_head,
                    self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed)
                );
                *cached = None;
            }
            sleep(Duration::from_millis(500)).await;
        }
    }

    /// Cheap marginal rate (amount_out/amount_in, RAW units) straight from pool state for
    /// V2/V3 — ~100x faster than `compute_pool_impact`. Returns None for
    /// variants we don't fast-path (caller falls back to the full pricer). Raw units are
    /// fine: around a cycle the product returns to the start token so decimals cancel.
    fn cheap_rate(pool: &Pool, token_in: Address) -> Option<f64> {
        use crate::state::pool::PoolVariant;
        let fee_frac = 1.0 - (detect_dex_fee(pool).basis_points() as f64 / 10_000.0);
        if fee_frac <= 0.0 { return None; }
        match &pool.variant {
            PoolVariant::UniswapV2(v2) => {
                let (r0, r1) = (v2.reserve0 as f64, v2.reserve1 as f64);
                if r0 <= 0.0 || r1 <= 0.0 { return None; }
                let r = if token_in == pool.token0 { r1 / r0 } else { r0 / r1 };
                Some(r * fee_frac)
            }
            // Gate on liquidity: a V3 pool can carry a sqrt_price while holding ~0
            // liquidity (uninitialised / drained). Without this gate every empty pool added
            // a phantom edge — the graph doubled (18k→32k edges) and SPFA crawled. Skipping
            // them cuts the graph back down AND removes a phantom source.
            PoolVariant::UniswapV3(v3) => {
                if v3.liquidity < Self::min_v3_liquidity() { return None; }
                Self::v3_rate(v3.sqrt_price_x96, fee_frac, token_in == pool.token0)
            }
            _ => None,
        }
    }

    /// The cycle search is capped before routes are priced and encoded. Only add
    /// pools whose quote model and current executor path can both support them;
    /// otherwise unsupported cycles can occupy the bounded cycle budget.
    fn cycle_pool_supported(pool: &Pool) -> bool {
        match &pool.variant {
            PoolVariant::UniswapV2(_) | PoolVariant::FluidDex(_) => true,
            PoolVariant::UniswapV3(v3) => v3.factory.is_some_and(supported_v3_factory),
            // The generic Curve quote implements StableSwap, not CryptoSwap.
            PoolVariant::Curve(curve) => matches!(&curve.pool_type, CurvePoolType::Plain),
            // Balancer routes share the Vault used by this strategy's flash loan;
            // DODO's current quote is constant-product, while its swap is PMM.
            // CryptoSwap pricing and ABI-aware execution are available for discovered
            // legacy and Tricrypto-NG families. Old cache records without ABI metadata
            // remain excluded. Maverick, V4, and remaining variants stay out.
            PoolVariant::CurveV2(curve) => matches!(
                (curve.swap_abi_family, curve.coins.len()),
                (Some(CurveV2AbiFamily::Legacy), 2 | 3)
                    | (Some(CurveV2AbiFamily::TricryptoNg), 3)
            ),
            _ => false,
        }
    }

    /// Quote the explicit edge selected by the token graph. CryptoSwap pools can
    /// connect every coin pair, while most other Pool variants expose token0/1.
    fn amount_out_for_pair(
        pool: &Pool,
        amount_in: U256,
        token_in: Address,
        token_out: Address,
        fee_bps: u32,
    ) -> Option<U256> {
        if let PoolVariant::CurveV2(curve) = &pool.variant {
            let i = curve.coins.iter().position(|&coin| coin == token_in)?;
            let j = curve.coins.iter().position(|&coin| coin == token_out)?;
            if i == j
                || curve.gamma.is_zero()
                || curve.a == 0
                || curve.precisions.len() != curve.balances.len()
            {
                return None;
            }
            return crate::pricing::curve_v2::compute_curve_v2_get_dy(
                &curve.balances,
                &curve.precisions,
                &curve.price_oracle,
                U256::from(curve.a),
                curve.gamma,
                curve.mid_fee as u64,
                curve.out_fee as u64,
                curve.fee_gamma,
                i,
                j,
                amount_in,
            );
        }

        let matches_pair = (token_in == pool.token0 && token_out == pool.token1)
            || (token_in == pool.token1 && token_out == pool.token0);
        if !matches_pair {
            return None;
        }
        compute_pool_impact(pool, amount_in, token_in, fee_bps).map(|impact| impact.amount_out)
    }

    #[inline]
    fn min_v3_liquidity() -> u128 {
        std::env::var("NEGCYCLE_MIN_V3_LIQ").ok().and_then(|v| v.parse().ok()).unwrap_or(1_000_000_000u128)
    }

    fn v3_rate(sqrt_price_x96: U256, fee_frac: f64, zero_for_one: bool) -> Option<f64> {
        if sqrt_price_x96.is_zero() { return None; }
        let shifted = sqrt_price_x96 >> 48usize;
        if shifted > U256::from(u128::MAX) { return None; }
        let sqrt_f = shifted.to::<u128>() as f64 / 281_474_976_710_656.0_f64; // /2^48
        if !(sqrt_f.is_finite() && sqrt_f > 0.0) { return None; }
        let p = sqrt_f * sqrt_f; // token1 per token0 (raw)
        if !(p.is_finite() && p > 0.0) { return None; }
        let r = (if zero_for_one { p } else { 1.0 / p }) * fee_frac;
        if r.is_finite() && r > 0.0 { Some(r) } else { None }
    }

    /// Build the token graph plus coverage counts for filtered and admitted CurveV2 pools.
    fn build_graph(
        &self,
    ) -> (
        Vec<Address>,
        HashMap<Address, usize>,
        Vec<Vec<Edge>>,
        usize,
        usize,
        usize,
    ) {
        let mut idx_of: HashMap<Address, usize> = HashMap::new();
        let mut tokens: Vec<Address> = Vec::new();
        let id = |t: Address, tokens: &mut Vec<Address>, idx_of: &mut HashMap<Address, usize>| -> usize {
            *idx_of.entry(t).or_insert_with(|| { tokens.push(t); tokens.len() - 1 })
        };
        // A small default probe for two-token venues. CryptoSwap probes are scaled
        // from its stored precision so 18-decimal pairs do not round to zero.
        let default_probe = U256::from(1_000_000u64);
        let mut adj: Vec<Vec<Edge>> = Vec::new();
        // pre-size after we know token count: collect raw edges first
        let mut raw: Vec<(usize, usize, f64, Address)> = Vec::new();
        let mut unsupported_pool_skips = 0usize;
        let mut curve_v2_pools_eligible = 0usize;
        let mut curve_v2_edges_added = 0usize;

        // Raw marginal rate (out/in) for an explicit edge. V2/V3 use the cheap
        // fast-path; CurveV2 uses the selected coin pair from its full math.
        let rate_of = |pool: &Pool, token_in: Address, token_out: Address, fee: u32| -> Option<f64> {
            let expected_out = if token_in == pool.token0 { pool.token1 } else { pool.token0 };
            if !matches!(&pool.variant, PoolVariant::CurveV2(_)) && token_out == expected_out {
                if let Some(r) = Self::cheap_rate(pool, token_in) { return Some(r); }
            }
            let probe = match &pool.variant {
                PoolVariant::CurveV2(curve) => {
                    let i = curve.coins.iter().position(|&coin| coin == token_in)?;
                    let precision = *curve.precisions.get(i)?;
                    if precision.is_zero() { return None; }
                    (U256::from(1_000_000_000_000_000_000u128) / precision
                        / U256::from(1000u64))
                        .max(U256::from(1u64))
                }
                _ => default_probe,
            };
            let amount_out = Self::amount_out_for_pair(pool, probe, token_in, token_out, fee)?;
            // Unusual pool math or token decimals can produce a U256 amount above
            // u128. This is only a graph prefilter: skip that edge instead of
            // panicking the background scan worker on a narrowing conversion.
            let out: u128 = amount_out.try_into().ok()?;
            let input: u128 = probe.try_into().ok()?;
            let r = out as f64 / input as f64;
            if r.is_finite() && r > 0.0 { Some(r) } else { None }
        };

        for entry in self.state.pools.iter() {
            // Reorg invalidation leaves the old pool fields in the map until a
            // canonical refresh arrives. Never let those orphaned reserves add
            // price edges to the graph.
            if self.state.invalid_pool_states.contains_key(entry.key()) { continue; }
            let pool = entry.value();
            let (t0, t1) = (pool.token0, pool.token1);
            if t0 == Address::ZERO || t1 == Address::ZERO || t0 == t1 { continue; }
            // For multi-coin CryptoSwap, a hub can occupy any coin index. Other
            // pool variants expose only their token0/token1 pair.
            let pool_has_anchor = match &pool.variant {
                PoolVariant::CurveV2(curve) => curve.coins.iter().any(|&token| is_anchor(token)),
                _ => is_anchor(t0) || is_anchor(t1),
            };
            if !pool_has_anchor { continue; }
            if !Self::cycle_pool_supported(pool) {
                unsupported_pool_skips += 1;
                continue;
            }
            let is_curve_v2 = matches!(&pool.variant, PoolVariant::CurveV2(_));
            if is_curve_v2 {
                curve_v2_pools_eligible += 1;
            }
            let fee = detect_dex_fee(pool).basis_points();
            let pairs = match &pool.variant {
                PoolVariant::CurveV2(curve) => {
                    let pair_capacity = curve
                        .coins
                        .len()
                        .saturating_mul(curve.coins.len().saturating_sub(1));
                    let mut pairs = Vec::with_capacity(pair_capacity);
                    for (i, &token_in) in curve.coins.iter().enumerate() {
                        for (j, &token_out) in curve.coins.iter().enumerate() {
                            if i != j && token_in != Address::ZERO && token_out != Address::ZERO {
                                pairs.push((token_in, token_out));
                            }
                        }
                    }
                    pairs
                }
                _ => vec![(t0, t1), (t1, t0)],
            };
            for (token_in, token_out) in pairs {
                if let Some(r) = rate_of(pool, token_in, token_out, fee) {
                    let a = id(token_in, &mut tokens, &mut idx_of);
                    let b = id(token_out, &mut tokens, &mut idx_of);
                    raw.push((a, b, -r.ln(), pool.address));
                    if is_curve_v2 {
                        curve_v2_edges_added += 1;
                    }
                }
            }
        }
        adj.resize(tokens.len(), Vec::new());
        for (a, b, w, p) in raw { adj[a].push(Edge { to: b, weight: w, pool: p }); }
        (
            tokens,
            idx_of,
            adj,
            unsupported_pool_skips,
            curve_v2_pools_eligible,
            curve_v2_edges_added,
        )
    }

    /// SPFA negative-cycle detection. Returns token-address cycles (each starts & ends at
    /// the same token), preferring cycles that contain a hub (flash-loanable). Finds up to
    /// `max_cycles` distinct cycles by re-running with the previous cycle's edges blocked.
    fn find_cycles(&self, tokens: &[Address], adj: &[Vec<Edge>], max_cycles: usize) -> Vec<(Vec<Address>, Vec<Address>)> {
        let n = tokens.len();
        if n == 0 { return Vec::new(); }
        let hub_idx: Vec<usize> = HUBS.iter().filter_map(|h| tokens.iter().position(|t| t == h)).collect();
        let mut blocked: std::collections::HashSet<Address> = std::collections::HashSet::new();
        let mut out: Vec<(Vec<Address>, Vec<Address>)> = Vec::new();

        // Bounded Bellman-Ford: relax all edges K rounds (K = max cycle length we care
        // about). O(K·E) — sub-10ms even on 30k edges — vs the count-based SPFA that ran
        // O(V·E) and took 60s when negative cycles kept it relaxing. Arbs are short, so a
        // short K finds the profitable ones fast.
        let max_hops: usize = std::env::var("NEGCYCLE_MAX_HOPS").ok().and_then(|v| v.parse().ok()).unwrap_or(10);
        for _ in 0..max_cycles {
            let mut dist = vec![0.0f64; n];
            let mut pred: Vec<(i64, Address)> = vec![(-1, Address::ZERO); n]; // (prev_node, pool)
            for _round in 0..max_hops {
                let mut changed = false;
                for u in 0..n {
                    let du = dist[u];
                    for e in &adj[u] {
                        if blocked.contains(&e.pool) { continue; }
                        if du + e.weight < dist[e.to] - 1e-12 {
                            dist[e.to] = du + e.weight;
                            pred[e.to] = (u as i64, e.pool);
                            changed = true;
                        }
                    }
                }
                if !changed { break; }
            }
            // One more pass: an edge that still relaxes sits on a negative cycle reachable
            // within ~K hops.
            let mut found: Option<usize> = None;
            'detect: for u in 0..n {
                let du = dist[u];
                for e in &adj[u] {
                    if blocked.contains(&e.pool) { continue; }
                    if du + e.weight < dist[e.to] - 1e-12 {
                        pred[e.to] = (u as i64, e.pool);
                        found = Some(e.to);
                        break 'detect;
                    }
                }
            }

            let Some(start) = found else { break; };
            // Walk back ~K steps to land inside the (short) cycle, then trace the loop.
            let mut x = start;
            for _ in 0..max_hops { if pred[x].0 < 0 { break; } x = pred[x].0 as usize; }
            if pred[x].0 < 0 { break; } // no cycle structure
            let mut cycle_nodes = vec![x];
            let mut cycle_pools = Vec::new();
            let mut cur = pred[x].0 as usize;
            let mut cur_pool = pred[x].1;
            let mut guard = 0usize;
            let mut closed = false;
            while guard <= max_hops + 2 {
                if cur == x { closed = true; break; }
                if pred[cur].0 < 0 { break; }
                cycle_nodes.push(cur);
                cycle_pools.push(cur_pool);
                let (p, pool) = pred[cur];
                cur = p as usize;
                cur_pool = pool;
                guard += 1;
            }
            if !closed || cycle_nodes.len() < 2 {
                // couldn't trace a clean cycle; block the seed edge and move on
                blocked.insert(pred[start].1);
                continue;
            }
            cycle_pools.push(cur_pool);
            cycle_nodes.reverse();
            cycle_pools.reverse();

            // Require a hub in the cycle (flash-loanable). Rotate so it starts at the hub.
            let hub_pos = cycle_nodes.iter().position(|&ni| hub_idx.contains(&ni));
            if let Some(hp) = hub_pos {
                let len = cycle_nodes.len();
                let rot_tokens: Vec<Address> = (0..len).map(|i| tokens[cycle_nodes[(hp + i) % len]]).collect();
                let rot_pools: Vec<Address> = (0..cycle_pools.len()).map(|i| cycle_pools[(hp + i) % cycle_pools.len()]).collect();
                // block the cheapest edge of this cycle so the next SPFA finds a different one
                if let Some(p0) = cycle_pools.first() { blocked.insert(*p0); }
                out.push((rot_tokens, rot_pools));
            } else if let Some(p0) = cycle_pools.first() {
                blocked.insert(*p0); // not hub-anchored; skip but block to make progress
            } else { break; }
        }
        out
    }

    /// Size + build an ExecutionPlan for a hub-anchored token cycle. Golden-section input
    /// search using the live pool math; REVM gates the real profit downstream.
    fn evaluate_cycle(
        &self,
        tokens_cycle: &[Address],
        pool_addrs: &[Address],
        flash_fee_percentage: U256,
    ) -> Option<(ExecutionPlan, U256)> {
        if tokens_cycle.len() < 2 || pool_addrs.len() < tokens_cycle.len() { return None; }
        let pools = self
            .state
            .snapshot_route_pools(&pool_addrs[..tokens_cycle.len()])?;
        // token_path for a cycle of N hops is the N hop-input tokens (start..start).
        let path: Vec<Address> = tokens_cycle.to_vec();

        let sim = |input: U256| -> U256 {
            let mut cur = input;
            for (i, pool) in pools.iter().enumerate() {
                let fee = detect_dex_fee(pool).basis_points();
                let token_out = path[(i + 1) % path.len()];
                match Self::amount_out_for_pair(pool, cur, path[i], token_out, fee) {
                    Some(amount_out) => cur = amount_out,
                    None => return U256::ZERO,
                }
            }
            cur.saturating_sub(input).saturating_sub(
                BalancerFlashFeeCache::fee_amount(input, flash_fee_percentage),
            )
        };

        // golden-section on [tiny, 1000 units] of the start token (assume 18-dec scale;
        // REVM corrects real sizing). Start token is a hub so scale is known-ish.
        let dec = if path[0] == USDC || path[0] == USDT { 6u32 } else if path[0] == WBTC { 8 } else { 18 };
        let unit = U256::from(10u128).pow(U256::from(dec));
        let mut a = (unit / U256::from(1000u64)).max(U256::from(1u64));
        let mut b = unit * U256::from(1000u64);
        let frac = |lo: U256, hi: U256, num: u64| lo + (hi - lo) * U256::from(num) / U256::from(1000u64);
        let (mut c, mut d) = (frac(a, b, 382), frac(a, b, 618));
        let (mut fc, mut fd) = (sim(c), sim(d));
        for _ in 0..40 {
            if b <= a { break; }
            if fc >= fd { b = d; d = c; fd = fc; c = frac(a, b, 382); fc = sim(c); }
            else { a = c; c = d; fc = fd; d = frac(a, b, 618); fd = sim(d); }
        }
        let input = if fc >= fd { c } else { d };
        let profit = sim(input);
        if input.is_zero() || profit.is_zero() { return None; }
        let eth_price = self.usd_oracle.get_eth_price_usd();
        if !eth_price.is_finite() || eth_price <= 0.0 { return None; }
        let profit_eth_wei = Self::profit_token_to_eth_wei(path[0], profit, eth_price)?;

        // per-hop min-out with slippage tolerance
        let slippage_bps: u128 = std::env::var("FLASH_ARB_SLIPPAGE_BPS").ok().and_then(|v| v.parse().ok()).unwrap_or(500);
        let mut mins: Vec<u128> = Vec::with_capacity(pools.len());
        let mut cur = input;
        for (i, pool) in pools.iter().enumerate() {
            let fee = detect_dex_fee(pool).basis_points();
            let token_out = path[(i + 1) % path.len()];
            let amount_out = Self::amount_out_for_pair(pool, cur, path[i], token_out, fee)?;
            let min_out = amount_out * U256::from(10_000u128 - slippage_bps) / U256::from(10_000u128);
            mins.push(min_out.to::<u128>());
            cur = amount_out;
        }
        let pool_refs: Vec<&Pool> = pools.iter().collect();
        let mut closed_route_path = path.clone();
        closed_route_path.push(path[0]);
        let (targets, payloads, values) =
            build_non_v4_multihop_steps(&pool_refs, &closed_route_path, &mins, input, self.contract_address)?;

        Some((ExecutionPlan {
            created_at: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
            strategy_name: format!("NegCycle_{}hop", pools.len()),
            expected_profit: profit_eth_wei,
            targets, payloads, values,
            flash_loan_amount: Some(input),
            flash_loan_token: Some(path[0]),
            token_path: path.clone(),
            // The scan models the cached Balancer fee; execution still repays the
            // exact fee amount returned by the Vault callback.
            flash_loan_provider: Some("Balancer".to_string()),
        }, profit_eth_wei))
    }

    fn scan(&self) -> Option<Opportunity> {
        let t0 = std::time::Instant::now();
        let scan_block = self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed);
        let Some(flash_fee_snapshot) = self.balancer_flash_fee_cache.snapshot_for_block(scan_block) else {
            info!(
                "[NEG-CYCLE-SCAN] status=skipped reason=balancer_flash_fee_unavailable_or_stale scan_block={}",
                scan_block
            );
            return None;
        };
        let eth_price = self.usd_oracle.get_eth_price_usd();
        if !eth_price.is_finite() || eth_price <= 0.0 { return None; }
        let minimum_net_profit_usd = crate::pricing::profit::effective_min_net_profit_usd(
            self.min_profit_usd,
        );
        let max_cycles = std::env::var("NEGCYCLE_MAX").ok().and_then(|v| v.parse().ok()).unwrap_or(12usize);
        let (
            tokens,
            _idx,
            adj,
            unsupported_pool_skips,
            curve_v2_pools_eligible,
            curve_v2_edges_added,
        ) = self.build_graph();
        let n_edges: usize = adj.iter().map(|e| e.len()).sum();
        if tokens.is_empty() {
            info!(
                "[NEG-CYCLE-SCAN] tokens=0 edges=0 cycles=0 unsupported_pool_skips={} curve_v2_pools={} curve_v2_edges={} curve_v2_cycles=0 curve_v2_plans=0 balancer_fee_raw={} fee_source_block={} best_after_flash_fee_before_gas=$0.00 (min_net=${:.2}) {}ms",
                unsupported_pool_skips,
                curve_v2_pools_eligible,
                curve_v2_edges_added,
                flash_fee_snapshot.fee_percentage,
                flash_fee_snapshot.block_number,
                minimum_net_profit_usd,
                t0.elapsed().as_millis()
            );
            return None;
        }
        let cycles = self.find_cycles(&tokens, &adj, max_cycles);
        let n_cycles = cycles.len();
        // Telemetry: prove the engine is scanning even when nothing clears the gate.
        let mut best_pre_gas_usd = 0.0f64;
        let mut curve_v2_cycles = 0usize;
        let mut curve_v2_plans = 0usize;

        let mut best: Option<(ExecutionPlan, f64)> = None;
        for (tok_cycle, pools) in cycles {
            let contains_curve_v2 = pools.iter().any(|address| {
                self.state
                    .get_pool(address)
                    .is_some_and(|pool| matches!(pool.variant, PoolVariant::CurveV2(_)))
            });
            if contains_curve_v2 {
                curve_v2_cycles += 1;
            }
            if let Some((plan, profit_wei)) = self.evaluate_cycle(
                &tok_cycle,
                &pools,
                flash_fee_snapshot.fee_percentage,
            ) {
                if contains_curve_v2 {
                    curve_v2_plans += 1;
                }
                let fee_adjusted_pre_gas_usd = (profit_wei.to::<u128>() as f64 / 1e18) * eth_price;
                let gas_units = 120_000u64 + plan.token_path.len() as u64 * 90_000;
                let (base_fee, priority_fee) = self.gas_oracle.get_fees();
                let gas_cost_usd = gas_units as f64
                    * base_fee.saturating_add(priority_fee) as f64
                    / 1e18
                    * eth_price;
                let net_profit_usd = fee_adjusted_pre_gas_usd - gas_cost_usd;
                if fee_adjusted_pre_gas_usd > best_pre_gas_usd {
                    best_pre_gas_usd = fee_adjusted_pre_gas_usd;
                }
                if net_profit_usd >= minimum_net_profit_usd {
                    if best.as_ref().map(|(_, p)| net_profit_usd > *p).unwrap_or(true) {
                        best = Some((plan, net_profit_usd));
                    }
                }
            }
        }

        info!("[NEG-CYCLE-SCAN] tokens={} edges={} cycles={} unsupported_pool_skips={} curve_v2_pools={} curve_v2_edges={} curve_v2_cycles={} curve_v2_plans={} balancer_fee_raw={} fee_source_block={} best_after_flash_fee_before_gas=${:.2} (min_net=${:.2}) {}ms",
            tokens.len(), n_edges, n_cycles, unsupported_pool_skips, curve_v2_pools_eligible, curve_v2_edges_added, curve_v2_cycles, curve_v2_plans, flash_fee_snapshot.fee_percentage, flash_fee_snapshot.block_number, best_pre_gas_usd, minimum_net_profit_usd, t0.elapsed().as_millis());

        let (plan, profit_usd) = best?;
        info!("[NEG-CYCLE] {} → ${:.2} ({} hops, path {:?})", plan.strategy_name, profit_usd, plan.token_path.len(), plan.token_path.first());
        let (_base, prio) = self.gas_oracle.get_fees();
        let _ = prio;
        Some(Opportunity {
            strategy: StrategyType::CrossDexArb,
            expected_profit: plan.expected_profit,
            gas_cost: U256::from(120_000u64 + plan.token_path.len() as u64 * 90_000),
            gas_cost_unit: GasCostUnit::GasUnits,
            target_block: self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed) + 1,
            transactions: vec![],
            execution_plan: Some(plan),
            mev_success_probability: Some(0.6),
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        })
    }
}

#[async_trait]
impl Strategy for NegativeCycleEngine {
    fn name(&self) -> &str { "Global Negative-Cycle Engine" }
    fn signal_categories(&self) -> Vec<SignalCategory> { vec![SignalCategory::NewBlock] }
    fn priority(&self) -> u8 { 8 }
    fn min_profit(&self) -> f64 {
        crate::pricing::profit::effective_min_net_profit_usd(self.min_profit_usd)
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        // Hand off only a result scanned for this head. Older estimates are stale even
        // when the execution queue could retarget them to a later block.
        if let CollectorEvent::NewBlock(h) = event {
            let mut g = self.cached.lock().await;
            if let Some(opp) = g.take() {
                let expected_target = h.number.saturating_add(1);
                if opp.target_block == expected_target {
                    return Ok(Some(opp));
                }
                tracing::debug!(
                    "[NEG-CYCLE] discarded stale cached opportunity candidate_target={} expected_target={} head={}",
                    opp.target_block,
                    expected_target,
                    h.number
                );
            }
        }
        Ok(None)
    }
    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> { Ok(None) }
    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> { Ok(None) }
    async fn estimate_gas_cost(&self, _o: &Opportunity) -> Result<u64> { Ok(500_000) }
}

/// Registration handle: keeps an `Arc` (to spawn `run_scanner`) while registering with the
/// StrategyManager (which takes `Box<dyn Strategy>`). Mirrors `LiqHandle`.
pub struct NegCycleHandle(pub Arc<NegativeCycleEngine>);

#[async_trait]
impl Strategy for NegCycleHandle {
    fn name(&self) -> &str { self.0.name() }
    fn signal_categories(&self) -> Vec<SignalCategory> { self.0.signal_categories() }
    fn priority(&self) -> u8 { self.0.priority() }
    fn min_profit(&self) -> f64 { self.0.min_profit() }
    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> { self.0.process_event(event).await }
    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> { self.0.analyze_transaction(tx).await }
    async fn analyze_pools(&self, pools: &[PoolState]) -> Result<Option<Opportunity>> { self.0.analyze_pools(pools).await }
    async fn estimate_gas_cost(&self, o: &Opportunity) -> Result<u64> { self.0.estimate_gas_cost(o).await }
}
