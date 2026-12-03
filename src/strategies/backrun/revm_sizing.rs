//! REVM-based backrun sizing with multi-hop bridge routing
//!
//! Key optimization: checks victim_ok on first sim, skips remaining if victim fails.
//! Supports:
//!   - Direct 2-hop: WETH -> TOKEN -> WETH (victim pool + matching pool)
//!   - Bridge 3-hop: WETH -> TOKEN -> BRIDGE -> WETH (victim + token/bridge + bridge/WETH)
//! Tries BOTH pool orderings to handle price direction.

use alloy::primitives::{Address, Bytes, U256, address};
use tracing::{info, debug};

use crate::simulator::RevmSimulator;
use crate::types::PendingTransaction;
use crate::state::State;
use crate::state::pool::{Pool, PoolVariant};
use super::impact::VictimImpact;
use crate::executor::swap_encoder::build_multihop_steps;

const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const USDT: Address = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
const DAI:  Address = address!("6B175474E89094C44Da98b954EedeAC495271d0F");

const BRIDGE_TOKENS: &[Address] = &[USDC, USDT, DAI];

/// Min liquidity in virtual reserves to consider a pool
const MIN_RESERVE: u128 = 1_000_000_000_000_000; // ~0.001 ETH worth

/// Small grid for quick first-pass (check victim_ok + best direction)
const QUICK_GRID_WEI: &[u128] = &[
    10_000_000_000_000_000,      // 0.01 ETH
    100_000_000_000_000_000,     // 0.1 ETH
    1_000_000_000_000_000_000,   // 1.0 ETH
];

/// v37: Coarse grid (5 points) for fast initial scan, then binary search refines
const COARSE_GRID_WEI: &[u128] = &[
    5_000_000_000_000_000,       // 0.005 ETH
    30_000_000_000_000_000,      // 0.03 ETH
    100_000_000_000_000_000,     // 0.1 ETH
    500_000_000_000_000_000,     // 0.5 ETH
    3_000_000_000_000_000_000,   // 3.0 ETH
];

pub struct RevmSizingResult {
    pub profitable: bool,
    pub optimal_amount: U256,
    pub gas_used: u64,
    pub matching_pool: Address,
    pub simulations_run: u32,
    pub route_pools: Vec<Address>,
    pub route_tokens: Vec<Address>,
    /// FIX AUDIT-ST2: Actual profit in wei from REVM simulation.
    /// Previously this field was missing and backrun hardcoded 0.001 ETH,
    /// causing wrong bribe calculation and lost block auctions.
    pub pnl_wei: u128,
}

struct BestRoute {
    pnl: i128,
    amount: U256,
    matching_pool: Address,
    route_pools: Vec<Address>,
    route_tokens: Vec<Address>,
    direction: String,
}

struct BridgeRoute {
    bridge_token: Address,
    token_bridge_pool: Pool,
    bridge_weth_pool: Pool,
    total_fee_bps: u32,
}

pub fn revm_find_backrun(
    revm_sim: &RevmSimulator,
    pending: &PendingTransaction,
    victim: &VictimImpact,
    state: &State,
    contract_address: Address,
    _wallet: Address,
    eth_price: f64,
) -> Option<RevmSizingResult> {
    if revm_sim.current_block() == 0 {
        return None;
    }

    let is_weth_pair = victim.token_in == WETH || victim.token_out == WETH;
    if !is_weth_pair {
        return None;
    }

    let other_token = if victim.token_in == WETH { victim.token_out } else { victim.token_in };
    // SHADOW: use predicted post-mempool state for victim pool
    let victim_pool = match state.get_pool_shadowed_address(&victim.pool_address) {
        Some(p) => p,
        None => return None,
    };
    if !matches!(&victim_pool.variant, PoolVariant::UniswapV2(_) | PoolVariant::UniswapV3(_)) {
        return None;
    }
    let vp_fee = get_pool_fee_bps(&victim_pool);

    // ==== STEP 0: Quick victim check ====
    // Run ONE sim to verify victim tx succeeds in REVM
    // If victim fails, all sims are wasted (no price impact)
    let victim_ok = {
        let token_path = vec![WETH, other_token, WETH];
        let dummy_pools = vec![&victim_pool as &Pool, &victim_pool];
        let slippage = vec![1u128; 2];
        let amount = U256::from(10_000_000_000_000_000u128); // 0.01 ETH

        let (targets, payloads, _) = build_multihop_steps(
            &dummy_pools, &token_path, &slippage, amount, contract_address,
        );
        let calls: Vec<(Address, Bytes)> = targets.into_iter()
            .zip(payloads.into_iter())
            .collect();

        let result = revm_sim.simulate_backrun_pnl(
            pending, contract_address, &calls, amount,
        );
        result.victim_success
    };

    if !victim_ok {
        debug!("REVM_VICTIM_FAIL: pool={:.8} tx={:?} (victim reverted, skipping)",
            victim.pool_address, pending.hash);
        return None;
    }

    // Victim confirmed working! Now search for profitable routes.
    let mut total_sims = 1u32; // counted the check above
    let mut best: Option<BestRoute> = None;

    // ==== PHASE 1: Direct 2-hop matching ====
    let matching_pools: Vec<_> = super::sizing::find_matching_pools(
        victim.token_in, victim.token_out, victim.pool_address, state,
    ).into_iter()
        .filter(|p| matches!(&p.variant, PoolVariant::UniswapV2(_) | PoolVariant::UniswapV3(_)))
        .filter(|p| {
            let (r0, r1) = p.get_virtual_reserves();
            r0 > MIN_RESERVE && r1 > MIN_RESERVE
        })
        .collect();

    if !matching_pools.is_empty() {
        info!("REVM_DIRECT: pool={:.8} victim_ok=true matches={} vp_fee={}bps",
            victim.pool_address, matching_pools.len(), vp_fee);

        for matching_pool in &matching_pools {
            let mp_fee = get_pool_fee_bps(matching_pool);
            let round_trip_bps = vp_fee + mp_fee;
            if round_trip_bps > 200 { continue; }

            let token_path = vec![WETH, other_token, WETH];
            let amounts = build_amount_grid(victim.trade_usd, eth_price);

            for (pool_a, pool_b, label) in [
                (&victim_pool, matching_pool, "VP_first"),
                (matching_pool, &victim_pool, "MP_first"),
            ] {
                try_route(
                    revm_sim, pending, contract_address,
                    &[pool_a, pool_b], &token_path, &amounts,
                    label, round_trip_bps, &victim.pool_address, &matching_pool.address,
                    &mut total_sims, &mut best, true,
                );
            }
        }
    }

    // ==== PHASE 2: Bridge 3-hop routing ====
    if best.is_none() {
        let bridge_routes = find_bridge_routes(other_token, victim.pool_address, state);

        if !bridge_routes.is_empty() {
            info!("REVM_BRIDGE: pool={:.8} victim_ok=true token={:.8} routes={}",
                victim.pool_address, other_token, bridge_routes.len());
            
            for route in &bridge_routes {
                info!("  bridge={:.8} via={:.8}+{:.8} fee={}bps",
                    route.bridge_token, route.token_bridge_pool.address,
                    route.bridge_weth_pool.address, route.total_fee_bps);
            }
        } else {
            debug!("REVM_NO_BRIDGE: pool={:.8} token={:.8}", victim.pool_address, other_token);
        }

        for route in &bridge_routes {
            let total_fee_bps = vp_fee + route.total_fee_bps;
            if total_fee_bps > 200 { continue; }

            let amounts = build_amount_grid(victim.trade_usd, eth_price);

            // Direction A: VP first -> bridge out
            {
                let token_path = vec![WETH, other_token, route.bridge_token, WETH];
                let pools = [&victim_pool as &Pool, &route.token_bridge_pool, &route.bridge_weth_pool];
                try_route(
                    revm_sim, pending, contract_address,
                    &pools, &token_path, &amounts,
                    "VP_bridge", total_fee_bps, &victim.pool_address, &route.token_bridge_pool.address,
                    &mut total_sims, &mut best, true,
                );
            }

            // Direction B: bridge in -> VP last
            {
                let token_path = vec![WETH, route.bridge_token, other_token, WETH];
                let pools = [&route.bridge_weth_pool as &Pool, &route.token_bridge_pool, &victim_pool as &Pool];
                try_route(
                    revm_sim, pending, contract_address,
                    &pools, &token_path, &amounts,
                    "bridge_VP", total_fee_bps, &victim.pool_address, &route.token_bridge_pool.address,
                    &mut total_sims, &mut best, true,
                );
            }

            if best.is_some() { break; }
        }
    }

    // ==== RESULT ====
    if let Some(b) = best {
        info!(
            "REVM_HIT: pool={:.8} pnl={:.6}ETH amount={:.4}ETH dir={} hops={} sims={}",
            b.matching_pool, b.pnl as f64 / 1e18,
            b.amount.to::<u128>() as f64 / 1e18, b.direction,
            b.route_pools.len(), total_sims
        );
        return Some(RevmSizingResult {
            profitable: true,
            optimal_amount: b.amount,
            gas_used: if b.route_pools.len() > 2 { 350_000 } else { 250_000 },
            matching_pool: b.matching_pool,
            simulations_run: total_sims,
            route_pools: b.route_pools,
            route_tokens: b.route_tokens,
            pnl_wei: b.pnl.max(0) as u128, // FIX AUDIT-ST2: pass actual REVM profit
        });
    }

    if total_sims > 1 {
        info!("REVM_MISS: pool={:.8} sims={} direct={} victim_ok=true",
            victim.pool_address, total_sims, matching_pools.len());
    } else {
        info!("REVM_NO_ROUTE: pool={:.8} token={:.8} victim_ok=true (no matching pools or bridges)",
            victim.pool_address, other_token);
    }
    None
}

/// v37: Try a route with COARSE scan + BINARY SEARCH refinement
/// Phase 1: Test ~7 coarse amounts to find the most profitable region
/// Phase 2: Binary search around the best amount (4 iterations = 16x precision)
/// Total sims: ~7 coarse + 4 binary = ~11 per (pool, direction) pair
/// Previously: ~15 grid search per (pool, direction) pair = ~30 per pool
fn try_route(
    revm_sim: &RevmSimulator,
    pending: &PendingTransaction,
    contract_address: Address,
    pools: &[&Pool],
    token_path: &[Address],
    amounts: &[u128],
    label: &str,
    fee_bps: u32,
    victim_pool: &Address,
    match_pool: &Address,
    total_sims: &mut u32,
    best: &mut Option<BestRoute>,
    _victim_confirmed: bool,
) {
    let mut best_coarse_pnl: i128 = 0;
    let mut best_coarse_amount: u128 = 0;
    let mut logged = 0u32;

    // Phase 1: Coarse scan
    for &amount_wei in amounts {
        let amount = U256::from(amount_wei);

        let sim_result = simulate_single(revm_sim, pending, contract_address, pools, token_path, amount, amount_wei);

        *total_sims += 1;

        let (pnl_wei, victim_ok) = match sim_result {
            Some((pnl, vok)) => (pnl, vok),
            None => continue,
        };

        let pnl_eth = pnl_wei as f64 / 1e18;
        let pnl_pct = if amount_wei > 0 { (pnl_wei as f64 / amount_wei as f64) * 100.0 } else { 0.0 };

        if logged < 12 || pnl_wei > 0 {
            info!(
                "REVM_PNL: amt={:.4}ETH pnl={:.6}ETH({:.1}%) {} dir={} fee={}bps victim_ok={} pool={:.8} match={:.8}",
                amount_wei as f64 / 1e18, pnl_eth, pnl_pct,
                if pnl_wei > 0 { "PROFIT" } else { "loss" },
                label, fee_bps, victim_ok,
                victim_pool, match_pool
            );
            logged += 1;
        }

        if pnl_wei > best_coarse_pnl {
            best_coarse_pnl = pnl_wei;
            best_coarse_amount = amount_wei;
        }

        if pnl_wei > 0 {
            let is_better = best.as_ref().map_or(true, |b| pnl_wei > b.pnl);
            if is_better {
                *best = Some(BestRoute {
                    pnl: pnl_wei,
                    amount,
                    matching_pool: *match_pool,
                    route_pools: pools.iter().map(|p| p.address).collect(),
                    route_tokens: token_path.to_vec(),
                    direction: label.to_string(),
                });
            }
        }
    }

    // Phase 2: Binary search refinement around best coarse point
    if best_coarse_pnl > 0 && best_coarse_amount > 0 {
        // Search in [best/3, best*3] range with 4 binary iterations
        let mut lo = best_coarse_amount / 3;
        let mut hi = best_coarse_amount.saturating_mul(3).min(50_000_000_000_000_000_000); // cap at 50 ETH
        if lo < 1_000_000_000_000_000 { lo = 1_000_000_000_000_000; } // min 0.001 ETH

        for _ in 0..4 {
            let mid = lo + (hi - lo) / 2;
            if mid == lo || mid == hi { break; }

            let amount = U256::from(mid);
            *total_sims += 1;

            let sim_result = simulate_single(revm_sim, pending, contract_address, pools, token_path, amount, mid);

            let pnl_wei = match sim_result {
                Some((pnl, _)) => pnl,
                None => { hi = mid; continue; }
            };

            if pnl_wei > best_coarse_pnl {
                best_coarse_pnl = pnl_wei;

                let is_better = best.as_ref().map_or(true, |b| pnl_wei > b.pnl);
                if is_better {
                    info!(
                        "REVM_BINARY_HIT: amt={:.4}ETH pnl={:.6}ETH dir={} pool={:.8}",
                        mid as f64 / 1e18, pnl_wei as f64 / 1e18, label, match_pool
                    );
                    *best = Some(BestRoute {
                        pnl: pnl_wei,
                        amount,
                        matching_pool: *match_pool,
                        route_pools: pools.iter().map(|p| p.address).collect(),
                        route_tokens: token_path.to_vec(),
                        direction: label.to_string(),
                    });
                }
                // Optimal is above mid
                lo = mid;
            } else {
                // Optimal is below mid
                hi = mid;
            }
        }
    }
}

/// Simulate a single backrun at a given amount, returning (pnl_wei, victim_ok)
fn simulate_single(
    revm_sim: &RevmSimulator,
    pending: &PendingTransaction,
    contract_address: Address,
    pools: &[&Pool],
    token_path: &[Address],
    amount: U256,
    _amount_wei: u128,
) -> Option<(i128, bool)> {
    // Pre-compute expected intermediate amounts for each hop
    let mut expected_amounts: Vec<u128> = Vec::with_capacity(pools.len());
    let mut current_amt = amount;
    for (i, pool) in pools.iter().enumerate() {
        let token_in = token_path[i];
        match crate::pricing::simulator::simulate_swap(pool, current_amt, token_in) {
            Some(r) if !r.amount_out.is_zero() => {
                let out: u128 = r.amount_out.try_into().unwrap_or(0);
                expected_amounts.push(out);
                current_amt = r.amount_out;
            }
            _ => return None,
        }
    }
    if expected_amounts.len() != pools.len() { return None; }

    let (targets, payloads, _values) = build_multihop_steps(
        pools, token_path, &expected_amounts, amount, contract_address,
    );
    let calls: Vec<(Address, Bytes)> = targets.into_iter()
        .zip(payloads.into_iter())
        .collect();

    let result = revm_sim.simulate_backrun_pnl(
        pending, contract_address, &calls, amount,
    );

    if result.error.is_some() { return None; }

    Some((result.pnl_wei, result.victim_success))
}

/// Find bridge routes: TOKEN -> BRIDGE_TOKEN -> WETH
fn find_bridge_routes(
    other_token: Address,
    victim_pool_address: Address,
    state: &State,
) -> Vec<BridgeRoute> {
    let mut routes = Vec::new();

    for &bridge in BRIDGE_TOKENS {
        if bridge == other_token { continue; }

        let mut token_bridge_pools: Vec<Pool> = Vec::new();
        for entry in state.pools.iter() {
            let pool = entry.value();
            if pool.address == victim_pool_address { continue; }
            if !matches!(&pool.variant, PoolVariant::UniswapV2(_) | PoolVariant::UniswapV3(_)) { continue; }
            let pair_matches = (pool.token0 == other_token && pool.token1 == bridge)
                || (pool.token0 == bridge && pool.token1 == other_token);
            if !pair_matches { continue; }
            let (r0, r1) = pool.get_virtual_reserves();
            if r0 < MIN_RESERVE || r1 < MIN_RESERVE { continue; }
            token_bridge_pools.push(pool.clone());
        }
        if token_bridge_pools.is_empty() { continue; }

        let mut bridge_weth_pools: Vec<Pool> = Vec::new();
        for entry in state.pools.iter() {
            let pool = entry.value();
            if !matches!(&pool.variant, PoolVariant::UniswapV2(_) | PoolVariant::UniswapV3(_)) { continue; }
            let pair_matches = (pool.token0 == bridge && pool.token1 == WETH)
                || (pool.token0 == WETH && pool.token1 == bridge);
            if !pair_matches { continue; }
            let (r0, r1) = pool.get_virtual_reserves();
            if r0 < MIN_RESERVE || r1 < MIN_RESERVE { continue; }
            bridge_weth_pools.push(pool.clone());
        }
        if bridge_weth_pools.is_empty() { continue; }

        token_bridge_pools.sort_by_key(|p| get_pool_fee_bps(p));
        bridge_weth_pools.sort_by_key(|p| get_pool_fee_bps(p));

        let tb = &token_bridge_pools[0];
        let bw = &bridge_weth_pools[0];

        routes.push(BridgeRoute {
            bridge_token: bridge,
            token_bridge_pool: tb.clone(),
            bridge_weth_pool: bw.clone(),
            total_fee_bps: get_pool_fee_bps(tb) + get_pool_fee_bps(bw),
        });
    }

    routes.sort_by_key(|r| r.total_fee_bps);
    routes.truncate(3);
    routes
}

fn build_amount_grid(trade_usd: f64, eth_price: f64) -> Vec<u128> {
    // v37: Coarse grid (5 points) + 2 victim-proportional = ~7 points for initial scan
    // Binary search refinement happens in try_route_binary after best coarse point found
    let victim_eth = trade_usd / eth_price;
    let mut amounts: Vec<u128> = COARSE_GRID_WEI.to_vec();
    // Add victim-proportional sizes
    for &pct in &[0.3, 0.8] {
        let amt = (victim_eth * pct * 1e18) as u128;
        if amt > 1_000_000_000_000_000 && amt < 50_000_000_000_000_000_000 {
            amounts.push(amt);
        }
    }
    amounts.sort();
    amounts.dedup();
    amounts
}

fn get_pool_fee_bps(pool: &Pool) -> u32 {
    match &pool.variant {
        PoolVariant::UniswapV2(v2) => v2.fee,
        PoolVariant::UniswapV3(v3) => (v3.fee / 100) as u32,
        _ => 30,
    }
}
