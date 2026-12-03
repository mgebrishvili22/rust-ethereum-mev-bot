//! Phase 7: Institutional Liquidation Engine (Final Tier)
//! 
//! High-performance real-time health factor monitoring for Aave V3, Morpho, and Compound V3.
//! Implements atomic liquidations (liquidate + swap for profit) using the bot's FlashArb core.

use alloy::primitives::{Address, Bytes, B256, U256, address};
use alloy::providers::{Provider, RootProvider};
use alloy::transports::http::{Client, Http};
use alloy::rpc::types::Filter;
use alloy::sol_types::{SolCall, SolEvent};
use alloy::sol;
use async_trait::async_trait;
use anyhow::Result;
use std::sync::Arc;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{info, warn, error, debug};
use tokio::sync::RwLock;

use crate::types::{Opportunity, PendingTransaction, PoolState, ExecutionPlan, GasCostUnit, StrategyType};
use crate::collector::CollectorEvent;
use crate::opportunity_engine::SignalCategory;
use crate::strategies::traits::Strategy;
use crate::state::State;
use crate::pricing::gas::GasOracle;
use crate::pricing::oracle::UsdOracle;
use crate::executor::swap_encoder::build_non_v4_multihop_steps;
use crate::executor::encoder::SwapEncoder;

// --- Aave V3 Constants (mainnet, corrected) ---
const AAVE_POOL: Address = address!("87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2");
const AAVE_POOL_DATA_PROVIDER: Address = address!("7B4EBb012CC45fb57418F74665421C4a90412850");

// --- Morpho Constants (mainnet, corrected) ---
const MORPHO_BLUE: Address = address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb");

// --- Compound V3 Constants ---
const COMET_USDC: Address = address!("c3d688B66703497DAA19211EEdff47f25384cdc3");

sol! {
    #[sol(rpc)]
    interface IAavePool {
        function getUserAccountData(address user) external view returns (
            uint256 totalCollateralBase,
            uint256 totalDebtBase,
            uint256 availableBorrowsBase,
            uint256 currentLiquidationThreshold,
            uint256 ltv,
            uint256 healthFactor
        );
        function liquidationCall(
            address collateralAsset,
            address debtAsset,
            address user,
            uint256 debtToCover,
            bool receiveAToken
        ) external;
        event Borrow(address indexed reserve, address user, address indexed onBehalfOf, uint256 amount, uint8 interestRateMode, uint256 borrowRate, uint16 indexed referralCode);
    }

    #[sol(rpc)]
    interface IAaveDataProvider {
        struct TokenData { string symbol; address tokenAddress; }
        function getAllReservesTokens() external view returns (TokenData[] memory);
        function getUserReserveData(address asset, address user) external view returns (
            uint256 currentATokenBalance, uint256 currentStableDebt, uint256 currentVariableDebt,
            uint256 principalStableDebt, uint256 scaledVariableDebt, uint256 stableBorrowRate,
            uint256 liquidityRate, uint40 stableRateLastUpdated, bool usageAsCollateralEnabled
        );
        function getReserveConfigurationData(address asset) external view returns (
            uint256 decimals, uint256 ltv, uint256 liquidationThreshold, uint256 liquidationBonus,
            uint256 reserveFactor, bool usageAsCollateralEnabled, bool borrowingEnabled,
            bool stableBorrowRateEnabled, bool isActive, bool isFrozen
        );
    }

    #[sol(rpc)]
    interface IMorphoBlue {
        struct MarketParams {
            address loanToken;
            address collateralToken;
            address oracle;
            address irm;
            uint256 lltv;
        }
        function position(bytes32 id, address user) external view returns (
            uint128 supplyShares,
            uint128 borrowShares,
            uint128 collateral
        );
        function liquidate(
            MarketParams memory marketParams,
            address borrower,
            uint128 seizedAssets,
            uint128 repaidShares,
            bytes calldata data
        ) external;
    }
}

/// A monitored user position across lending protocols
#[derive(Debug, Clone)]
pub struct LendingPosition {
    pub user: Address,
    pub protocol: Protocol,
    pub collateral_token: Address,
    pub debt_token: Address,
    pub debt_amount: U256,
    pub health_factor: U256, // Scaled 1e18
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    AaveV3,
    MorphoBlue,
    CompoundV3,
}

/// Institutional Liquidation Engine
pub struct InstitutionalLiquidationHunter {
    min_profit_usd: f64,
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    contract_address: Address,
    provider: Arc<RootProvider>,
    // Positions that are "near" liquidation (HF < 1.0), refreshed each block.
    watched_positions: Arc<RwLock<Vec<LendingPosition>>>,
    // All known Aave borrowers (from Borrow events), the candidate set to health-check.
    borrowers: Arc<RwLock<HashSet<Address>>>,
    last_discovery_block: AtomicU64,
}

impl InstitutionalLiquidationHunter {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
        provider: Arc<RootProvider>,
    ) -> Self {
        Self {
            min_profit_usd,
            state,
            gas_oracle,
            usd_oracle,
            contract_address,
            provider,
            watched_positions: Arc::new(RwLock::new(Vec::new())),
            borrowers: Arc::new(RwLock::new(HashSet::new())),
            last_discovery_block: AtomicU64::new(0),
        }
    }

    /// Discover Aave V3 borrowers from recent `Borrow` events (chunked getLogs so the
    /// node never times out). These are the candidates we health-check each block.
    pub async fn discover_borrowers(&self, lookback: u64) -> usize {
        let head = self.provider.get_block_number().await.unwrap_or(0);
        if head == 0 { return 0; }
        let start = head.saturating_sub(lookback);
        let chunk = 5_000u64;
        let mut from = start;
        let mut found = 0usize;
        let mut set = self.borrowers.write().await;
        while from <= head {
            let to = (from + chunk - 1).min(head);
            let filter = Filter::new()
                .address(AAVE_POOL)
                .event_signature(IAavePool::Borrow::SIGNATURE_HASH)
                .from_block(from).to_block(to);
            if let Ok(logs) = self.provider.get_logs(&filter).await {
                for l in logs {
                    // onBehalfOf (the borrower) is indexed topic[2].
                    if let Some(t) = l.topics().get(2) {
                        let mut a = [0u8; 20];
                        a.copy_from_slice(&t.as_slice()[12..32]);
                        if set.insert(Address::from(a)) { found += 1; }
                    }
                }
            }
            from = to + 1;
            if set.len() >= 2000 { break; } // cap candidate set for bounded health sweeps
        }
        self.last_discovery_block.store(head, Ordering::Relaxed);
        info!("[LIQ-DISCOVERY] {} borrowers tracked (+{} new) over last {} blocks", set.len(), found, lookback);
        set.len()
    }

    /// Health-check the tracked borrowers; keep those with HF < 1.0 (liquidatable) as
    /// fully-built LendingPositions (collateral/debt asset + amount resolved).
    pub async fn refresh_health(&self) {
        let candidates: Vec<Address> = { self.borrowers.read().await.iter().copied().collect() };
        if candidates.is_empty() { return; }
        let pool = IAavePool::new(AAVE_POOL, self.provider.clone());
        let mut liquidatable: Vec<LendingPosition> = Vec::new();
        for user in candidates {
            let Ok(d) = pool.getUserAccountData(user).call().await else { continue; };
            // healthFactor scaled 1e18; ignore users with no debt (HF == max).
            if d.totalDebtBase.is_zero() { continue; }
            if d.healthFactor >= U256::from(1_000_000_000_000_000_000u128) { continue; }
            if let Some(pos) = self.resolve_position_assets(user, d.healthFactor).await {
                liquidatable.push(pos);
            }
        }
        let n = liquidatable.len();
        *self.watched_positions.write().await = liquidatable;
        if n > 0 { info!("[LIQ-WATCH] {} liquidatable position(s) (HF<1.0)", n); }
    }

    /// Pick the user's largest debt asset + largest collateral asset via the Aave
    /// Protocol Data Provider (per-reserve). Returns a ready-to-execute LendingPosition.
    async fn resolve_position_assets(&self, user: Address, hf: U256) -> Option<LendingPosition> {
        let dp = IAaveDataProvider::new(AAVE_POOL_DATA_PROVIDER, self.provider.clone());
        let reserves = dp.getAllReservesTokens().call().await.ok()?;
        let (mut best_debt, mut best_debt_amt) = (Address::ZERO, U256::ZERO);
        let (mut best_coll, mut best_coll_amt) = (Address::ZERO, U256::ZERO);
        for r in reserves {
            let asset = r.tokenAddress;
            let Ok(ud) = dp.getUserReserveData(asset, user).call().await else { continue; };
            let debt = ud.currentVariableDebt + ud.currentStableDebt;
            if debt > best_debt_amt { best_debt_amt = debt; best_debt = asset; }
            if ud.usageAsCollateralEnabled && ud.currentATokenBalance > best_coll_amt {
                best_coll_amt = ud.currentATokenBalance; best_coll = asset;
            }
        }
        if best_debt == Address::ZERO || best_coll == Address::ZERO || best_debt_amt.is_zero() {
            return None;
        }
        Some(LendingPosition {
            user, protocol: Protocol::AaveV3,
            collateral_token: best_coll, debt_token: best_debt,
            debt_amount: best_debt_amt, health_factor: hf,
        })
    }

    /// Background monitor: discover Aave borrowers, then continuously health-check
    /// them and keep `watched_positions` populated with liquidatable ones. Runs off
    /// the hot event loop (its own RPC budget). process_event(NewBlock) reads the
    /// result and emits the opportunity for the executor.
    pub async fn run_monitor(self: Arc<Self>) {
        use tokio::time::{sleep, Duration};
        info!("[LIQ-MONITOR] starting Aave V3 liquidation monitor");
        self.discover_borrowers(150_000).await;
        loop {
            self.refresh_health().await;
            sleep(Duration::from_secs(15)).await;
            let head = self.provider.get_block_number().await.unwrap_or(0);
            if head.saturating_sub(self.last_discovery_block.load(Ordering::Relaxed)) > 300 {
                self.discover_borrowers(20_000).await;
            }
        }
    }

    /// High-performance health check for a batch of positions
    pub async fn check_liquidations(&self) -> Result<Vec<Opportunity>> {
        let positions = self.watched_positions.read().await;
        let mut opportunities = Vec::new();

        for pos in positions.iter() {
            if pos.health_factor < U256::from(10u128.pow(18)) { // HF < 1.0
                if let Some(opp) = self.construct_liquidation_bundle(pos).await? {
                    opportunities.push(opp);
                }
            }
        }

        Ok(opportunities)
    }

    /// USD price + decimals for the common Aave debt/collateral assets we can price
    /// safely off-chain. Returns None for anything else (we skip — REVM can't save us
    /// from a mispriced opportunity we never build).
    fn token_usd_and_dec(t: Address, eth_price: f64) -> Option<(f64, i32)> {
        const USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        const USDT: Address = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
        const DAI: Address  = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
        const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        const WSTETH: Address = address!("7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0");
        if t == USDC || t == USDT { Some((1.0, 6)) }
        else if t == DAI { Some((1.0, 18)) }
        else if t == WETH { Some((eth_price, 18)) }
        else if t == WSTETH { Some((eth_price * 1.18, 18)) }
        else { None }
    }

    async fn construct_liquidation_bundle(&self, pos: &LendingPosition) -> Result<Option<Opportunity>> {
        let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
        let (debt_price, debt_dec) = match Self::token_usd_and_dec(pos.debt_token, eth_price) { Some(v) => v, None => return Ok(None) };
        let (coll_price, coll_dec) = match Self::token_usd_and_dec(pos.collateral_token, eth_price) { Some(v) => v, None => return Ok(None) };

        // Aave close factor: cover up to 50% of the debt (conservative).
        let debt_to_cover = pos.debt_amount / U256::from(2u64);
        if debt_to_cover.is_zero() { return Ok(None); }
        let debt_to_cover_u128 = if debt_to_cover > U256::from(u128::MAX) { u128::MAX } else { debt_to_cover.to::<u128>() };
        let debt_amt_f = debt_to_cover_u128 as f64 / 10f64.powi(debt_dec);
        let debt_usd = debt_amt_f * debt_price;

        // Liquidation bonus from the reserve config (e.g. liquidationBonus 10500 = 5%).
        let dp = IAaveDataProvider::new(AAVE_POOL_DATA_PROVIDER, self.provider.clone());
        let bonus_frac = match dp.getReserveConfigurationData(pos.collateral_token).call().await {
            Ok(c) => { let lb = c.liquidationBonus.to::<u128>(); if lb > 10_000 { (lb - 10_000) as f64 / 10_000.0 } else { 0.05 } }
            Err(_) => 0.05,
        };

        // Keep the executor-facing profit gross of gas so the shared gas-aware
        // scorer and strict execution gate do not subtract gas twice.
        let gross_usd = debt_usd * bonus_frac;
        let (base_fee, prio) = self.gas_oracle.get_fees();
        let gas_usd = 500_000.0 * ((base_fee + prio) as f64 / 1e18) * eth_price;
        let gross_after_slippage_usd = gross_usd - debt_usd * 0.003;
        let net_usd = gross_after_slippage_usd - gas_usd;
        if net_usd < self.min_profit_usd { return Ok(None); }

        // Find a direct collateral↔debt pool to dump the seized collateral.
        let pool_ids = self.state.find_all_pool_ids_for_pair(&pos.collateral_token, &pos.debt_token);
        let coll_debt_pool = match pool_ids.into_iter().filter_map(|id| self.state.get_pool_by_id(&id)).next() {
            Some(p) => p, None => return Ok(None),
        };

        // Conservative seized-collateral estimate (97%) — REVM gates the rest.
        let seized_usd = debt_usd * (1.0 + bonus_frac);
        let seized_coll = (seized_usd / coll_price) * 0.97;
        let seized_coll_wei = (seized_coll * 10f64.powi(coll_dec)) as u128;
        if seized_coll_wei == 0 { return Ok(None); }

        let mut targets = Vec::new();
        let mut payloads = Vec::new();
        let mut values = Vec::new();

        // 1. Approve Aave to pull the debt token for repayment.
        targets.push(pos.debt_token);
        payloads.push(SwapEncoder::encode_erc20_approve(AAVE_POOL, debt_to_cover));
        values.push(U256::ZERO);

        // 2. liquidationCall — repays debt, contract receives the seized collateral.
        let lc = IAavePool::liquidationCallCall {
            collateralAsset: pos.collateral_token, debtAsset: pos.debt_token,
            user: pos.user, debtToCover: debt_to_cover, receiveAToken: false,
        };
        targets.push(AAVE_POOL);
        payloads.push(Bytes::from(lc.abi_encode()));
        values.push(U256::ZERO);

        // 3. Swap seized collateral → debt token (to repay the flash loan + keep profit).
        let pool_refs = vec![&coll_debt_pool];
        let min_out = debt_to_cover_u128; // must yield at least the flash repayment
        let Some((st, sp, sv)) = build_non_v4_multihop_steps(
            &pool_refs,
            &[pos.collateral_token, pos.debt_token],
            &[min_out],
            U256::from(seized_coll_wei),
            self.contract_address,
        ) else {
            return Ok(None);
        };
        targets.extend(st); payloads.extend(sp); values.extend(sv);

        let expected_profit_wei = U256::from(((gross_after_slippage_usd / eth_price) * 1e18) as u128);

        info!("[LIQUIDATION] user={:?} debt={:?} cover=${:.0} bonus={:.1}% net=${:.2}",
            pos.user, pos.debt_token, debt_usd, bonus_frac * 100.0, net_usd);

        let plan = ExecutionPlan {
            created_at: crate::analytics::failed_bundle_db::FailedBundleDB::current_timestamp(),
            strategy_name: format!("Liquidation_{:?}", pos.protocol),
            expected_profit: expected_profit_wei,
            targets,
            payloads,
            values,
            flash_loan_amount: Some(debt_to_cover),
            flash_loan_token: Some(pos.debt_token),
            flash_loan_provider: None, // Auto-select
            token_path: vec![pos.debt_token, pos.collateral_token],
        };

        Ok(Some(Opportunity {
            strategy: StrategyType::Backrun, // Reuse backrun logic for inclusion
            expected_profit: expected_profit_wei,
            gas_cost: U256::from(500_000),
            gas_cost_unit: GasCostUnit::GasUnits,
            target_block: self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed) + 1,
            transactions: vec![],
            execution_plan: Some(plan),
            mev_success_probability: Some(0.95), // High confidence for liquidations
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        }))
    }
}

#[async_trait]
impl Strategy for InstitutionalLiquidationHunter {
    fn name(&self) -> &str {
        "Institutional Liquidation Hunter"
    }

    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::PendingTx, SignalCategory::PoolUpdate]
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        // Every NewBlock or major PoolUpdate, we re-check health factors
        match event {
            CollectorEvent::NewBlock(_) | CollectorEvent::PoolUpdate(_) => {
                let opps = self.check_liquidations().await?;
                if let Some(best) = opps.into_iter().next() {
                    return Ok(Some(best));
                }
            }
            _ => {}
        }
        Ok(None)
    }

    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        // Advanced: Check if a large swap will dump collateral price and trigger liquidations
        Ok(None)
    }

    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    fn min_profit(&self) -> f64 {
        self.min_profit_usd
    }

    fn priority(&self) -> u8 {
        9 // Absolute priority for liquidations
    }

    async fn estimate_gas_cost(&self, _opportunity: &Opportunity) -> Result<u64> {
        Ok(450_000)
    }
}

/// Registration handle: lets us keep an `Arc` (to spawn `run_monitor`) while still
/// registering the strategy with the StrategyManager (which takes `Box<dyn Strategy>`).
pub struct LiqHandle(pub Arc<InstitutionalLiquidationHunter>);

#[async_trait]
impl Strategy for LiqHandle {
    fn name(&self) -> &str { self.0.name() }
    fn signal_categories(&self) -> Vec<SignalCategory> { self.0.signal_categories() }
    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> { self.0.process_event(event).await }
    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> { self.0.analyze_transaction(tx).await }
    async fn analyze_pools(&self, pools: &[PoolState]) -> Result<Option<Opportunity>> { self.0.analyze_pools(pools).await }
    fn min_profit(&self) -> f64 { self.0.min_profit() }
    fn priority(&self) -> u8 { self.0.priority() }
    async fn estimate_gas_cost(&self, o: &Opportunity) -> Result<u64> { self.0.estimate_gas_cost(o).await }
}
