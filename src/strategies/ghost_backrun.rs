//! Ghost Backrun Strategy — modern, decoder-free mempool backrunner.
//!
//! # How it works
//!
//! 1. PendingTx arrives (no decoded intent required).
//! 2. We REVM-execute it on a forked DB and capture the V2 Sync / V3 Swap logs.
//! 3. Each touched pool's post-tx state is injected into ShadowPoolState.
//! 4. We re-trigger flash-loan arb evaluation for those pools.  Because the
//!    underlying simulator now reads via `state.get_pool_shadowed`, the arb
//!    is priced against the *post-victim* reserves rather than the canonical
//!    pre-tx reserves.
//! 5. If a profitable arb is found, we return it — the executor races it
//!    into the same block as the victim.  We don't bundle the victim
//!    (PendingTransaction has no raw bytes), so this is a speculative
//!    backrun: we win iff the victim lands first.
//!
//! # Why this beats the legacy BackrunEngine
//!
//! Legacy backrun gates everything on `decoded_intent`, which is None for
//! ~99% of mempool tx (custom routers, MEV bots, Universal Router blob, etc).
//! Ghost backrun has zero decoder dependency — it learns the swap effect
//! directly from REVM logs after running the tx.

use alloy::primitives::{Address, U256};
use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{debug, info};

use crate::collector::CollectorEvent;
use crate::opportunity_engine::SignalCategory;
use crate::simulator::{PoolDelta, RevmSimulator};
use crate::state::pool::{Pool, PoolVariant};
use crate::state::State;
use crate::strategies::flash_loan_arb::FlashLoanArbStrategy;
use crate::strategies::traits::Strategy;
use crate::pricing::oracle::UsdOracle;
use crate::types::{Opportunity, PendingTransaction, PoolState};

pub struct GhostBackrunStrategy {
    state: Arc<State>,
    revm: Arc<RevmSimulator>,
    arb: Arc<FlashLoanArbStrategy>,
    usd_oracle: Arc<UsdOracle>,
    min_profit_usd: f64,

    seen: AtomicU64,
    extracted: AtomicU64,
    shadowed: AtomicU64,
    found: AtomicU64,
}

impl GhostBackrunStrategy {
    pub fn new(
        state: Arc<State>,
        revm: Arc<RevmSimulator>,
        arb: Arc<FlashLoanArbStrategy>,
        usd_oracle: Arc<UsdOracle>,
        min_profit_usd: f64,
    ) -> Self {
        info!("   GhostBackrun initialized — log-driven, decoder-free.");
        Self {
            state, revm, arb, usd_oracle, min_profit_usd,
            seen: AtomicU64::new(0),
            extracted: AtomicU64::new(0),
            shadowed: AtomicU64::new(0),
            found: AtomicU64::new(0),
        }
    }

    /// Pre-filter: only simulate tx that look like DEX swaps.
    /// 99.7% of mempool tx are not DEX swaps — REVM-forking them is pure waste.
    /// We match known router selectors (first 4 bytes of calldata).
    fn worth_simulating(tx: &PendingTransaction) -> bool {
        if tx.input.len() < 4 { return false; }
        if tx.gas < 80_000 { return false; }       // approvals / transfers are < 80k gas

        let sel = &tx.input[..4];
        // Known swap selectors (Uniswap V2/V3, Universal Router, 1inch, 0x, Paraswap, Curve, etc.)
        matches!(sel,
            // Uniswap V2 Router
            [0x38, 0xed, 0x17, 0x39] |  // swapExactTokensForTokens
            [0x88, 0x03, 0xdb, 0xee] |  // swapTokensForExactTokens
            [0x7f, 0xf3, 0x6a, 0xb5] |  // swapExactETHForTokens
            [0x18, 0xcb, 0xaf, 0xe5] |  // swapExactTokensForETH
            [0xfb, 0x3b, 0xdb, 0x41] |  // swapETHForExactTokens
            [0x4a, 0x25, 0xd9, 0x4a] |  // swapTokensForExactETH
            // Uniswap V3 Router
            [0x41, 0x4b, 0xf3, 0x89] |  // exactInputSingle
            [0xc0, 0x4b, 0x8d, 0x59] |  // exactInput
            [0xdb, 0x3e, 0x21, 0x98] |  // exactOutputSingle
            [0x09, 0xb8, 0x13, 0x46] |  // exactOutput
            // Universal Router (Uniswap V3/V4 aggregate)
            [0x35, 0x93, 0x56, 0x4c] |  // execute (Universal Router v2 — most common on mainnet)
            [0x3a, 0xdf, 0xa9, 0x24] |  // execute (older)
            [0x24, 0x56, 0x25, 0x61] |  // execute with deadline
            // 1inch v5
            [0x12, 0xaa, 0x3c, 0xaf] |  // swap
            [0xe4, 0x49, 0x02, 0x2e] |  // uniswapV3Swap
            [0x0a, 0x28, 0xa4, 0x77] |  // clipperSwap
            // 0x Exchange Proxy
            [0xd9, 0x62, 0x7a, 0xa4] |  // sellToUniswap
            [0x6a, 0xf2, 0xf6, 0x2a] |  // transformERC20
            // Curve
            [0x3d, 0xf0, 0x21, 0x24] |  // exchange
            [0xa6, 0x41, 0x72, 0x35]    // exchange_underlying
        )
    }

    /// Apply a PoolDelta on top of a canonical Pool, returning a new Pool with the
    /// post-victim variant fields.  Returns None for pool variants we don't shadow.
    fn apply_delta(canonical: &Pool, delta: &PoolDelta, block: u64) -> Option<Pool> {
        let mut p = canonical.clone();
        match (&mut p.variant, delta) {
            (PoolVariant::UniswapV2(v2), PoolDelta::V2 { reserve0, reserve1 }) => {
                v2.reserve0 = *reserve0;
                v2.reserve1 = *reserve1;
            }
            (PoolVariant::UniswapV3(v3), PoolDelta::V3 { sqrt_price_x96, liquidity, tick }) => {
                v3.sqrt_price_x96 = *sqrt_price_x96;
                v3.liquidity = *liquidity;
                v3.tick = *tick;
                // Invalidate cached reserves so consumers re-derive from new sqrt_price.
                v3.real_reserve0 = None;
                v3.real_reserve1 = None;
            }
            _ => return None,
        }
        p.last_updated_block = block;
        Some(p)
    }

    async fn handle_pending(&self, tx: &PendingTransaction) -> Option<Opportunity> {
        if !Self::worth_simulating(tx) { return None; }
        self.seen.fetch_add(1, Ordering::Relaxed);

        // Sync shadow's notion of current block before applying.
        let block = self.state.latest_block.load(Ordering::Relaxed);
        self.state.shadow.on_new_block(block);

        // REVM-execute the victim and read V2/V3 logs.  Blocking inside async is OK
        // here — RevmSimulator already uses block_in_place internally for ForkDB RPC.
        let deltas = self.revm.extract_pool_changes(tx);
        if deltas.is_empty() { return None; }
        self.extracted.fetch_add(1, Ordering::Relaxed);

        // For each touched pool we know about, install the post-victim state in shadow.
        let mut touched: Vec<alloy::primitives::B256> = Vec::with_capacity(deltas.len());
        for (addr, delta) in &deltas {
            let canonical = match self.state.get_pool(addr) {
                Some(p) => p,
                None => continue,                                  // unknown pool — ignore
            };
            let id = canonical.get_id();
            if let Some(predicted) = Self::apply_delta(&canonical, delta, block) {
                self.state.shadow.apply_pool_state(predicted, tx.hash);
                touched.push(id);
                self.shadowed.fetch_add(1, Ordering::Relaxed);
            }
        }
        if touched.is_empty() { return None; }

        let eth_price = self.usd_oracle.get_eth_price_usd();

        debug!(
            "[GHOST] tx={:?} deltas={} shadowed={} — re-evaluating arb on post-victim state",
            tx.hash, deltas.len(), touched.len()
        );

        // Trigger the existing flash-arb evaluator on each touched pool.  The
        // evaluator reads via state.get_pool_shadowed → it sees the shadow.
        let mut best: Option<Opportunity> = None;
        let mut best_profit = U256::ZERO;
        for id in touched {
            if let Some(opp) = self.arb.evaluate_flash_opportunities(id, eth_price).await {
                if opp.expected_profit > best_profit {
                    best_profit = opp.expected_profit;
                    best = Some(opp);
                }
            }
        }

        if let Some(ref opp) = best {
            self.found.fetch_add(1, Ordering::Relaxed);
            info!(
                "[GHOST-HIT] victim={:?} profit_eth_wei={} (seen={} extracted={} shadowed={} found={})",
                tx.hash, opp.expected_profit,
                self.seen.load(Ordering::Relaxed),
                self.extracted.load(Ordering::Relaxed),
                self.shadowed.load(Ordering::Relaxed),
                self.found.load(Ordering::Relaxed),
            );
        }

        best
    }
}

#[async_trait]
impl Strategy for GhostBackrunStrategy {
    fn name(&self) -> &str { "GhostBackrun" }
    fn priority(&self) -> u8 { 8 }
    fn min_profit(&self) -> f64 { self.min_profit_usd }
    fn signal_categories(&self) -> Vec<SignalCategory> { vec![SignalCategory::PendingTx] }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::PendingTx(tx) => Ok(self.handle_pending(tx).await),
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> { Ok(None) }
    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> { Ok(None) }
    async fn estimate_gas_cost(&self, _opp: &Opportunity) -> Result<u64> { Ok(450_000) }
}
