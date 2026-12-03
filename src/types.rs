use alloy::primitives::{Address, Bytes, TxHash, U256};
use serde::{Deserialize, Serialize};
use crate::decoder::types::TradeIntent;

fn instant_now() -> std::time::Instant {
    std::time::Instant::now()
}

/// Represents a pending transaction from the mempool
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingTransaction {
    #[serde(skip, default = "instant_now")]
    pub detected_at: std::time::Instant,
    pub hash: TxHash,
    pub from: Address,
    pub to: Option<Address>,
    pub value: U256,
    pub gas: u128,
    pub gas_price: Option<U256>,
    pub max_fee_per_gas: Option<U256>,
    pub max_priority_fee_per_gas: Option<U256>,
    pub input: Bytes,
    pub nonce: u64,
    pub decoded_intent: Option<TradeIntent>,
    pub raw_tx: Option<Bytes>,
}

/// Represents a DEX pool state (Uniswap V2/V3, etc.)
#[derive(Debug, Clone)]
pub struct PoolState {
    pub address: Address,
    pub token0: Address,
    pub token1: Address,
    pub reserve0: u128,
    pub reserve1: u128,
    pub fee: u32,
    pub pool_type: PoolType,
}

impl PoolState {
    pub fn from_pool(pool: &crate::state::pool::Pool) -> Self {
        use crate::state::pool::PoolVariant;
        let (r0, r1, fee, p_type) = match &pool.variant {
            PoolVariant::UniswapV2(v2) => (v2.reserve0, v2.reserve1, v2.fee, PoolType::UniswapV2),
            PoolVariant::UniswapV3(v3) => (v3.real_reserve0.unwrap_or(0), v3.real_reserve1.unwrap_or(0), v3.fee, PoolType::UniswapV3),
            PoolVariant::UniswapV4(v4) => (0, 0, v4.fee, PoolType::UniswapV4),
            _ => (0, 0, 0, PoolType::UniswapV2),
        };

        Self {
            address: pool.address,
            token0: pool.token0,
            token1: pool.token1,
            reserve0: r0,
            reserve1: r1,
            fee,
            pool_type: p_type,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolType {
    UniswapV2,
    UniswapV3,
    UniswapV4,
    Curve,
    Balancer,
}

/// Execution Plan for on-chain execution
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionPlan {
    pub created_at: u64,
    pub strategy_name: String,
    /// Gross route profit normalized to ETH wei. Gas, builder bids, and any
    /// flash-loan costs are handled by the strategy filter/executor separately.
    pub expected_profit: U256,
    pub targets: Vec<Address>,
    pub payloads: Vec<Bytes>,
    pub values: Vec<U256>,
    pub flash_loan_amount: Option<U256>,
    pub flash_loan_token: Option<Address>,
    pub flash_loan_provider: Option<String>,
    /// Token path for the arb route (borrow → intermediate... → borrow).
    /// Used for route diagnostics; a failed route does not identify a globally
    /// unusable token and therefore must not blacklist every path asset.
    pub token_path: Vec<Address>,
}

/// Represents an MEV opportunity
#[derive(Debug, Clone)]
pub struct Opportunity {
    pub strategy: StrategyType,
    /// Gross route profit normalized to ETH wei, before execution gas.
    pub expected_profit: U256,
    pub gas_cost: U256,
    pub gas_cost_unit: GasCostUnit,
    pub transactions: Vec<PendingTransaction>,
    pub target_block: u64,
    pub execution_plan: Option<ExecutionPlan>,
    pub mev_success_probability: Option<f64>,
    pub jit_bundle_data: Option<JitBundleData>,
    pub sandwich_bundle_data: Option<SandwichBundleData>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GasCostUnit {
    /// `gas_cost` stores raw gas units (e.g. 220_000).
    GasUnits,
    /// `gas_cost` already stores wei (e.g. gas_units * gas_price_wei).
    Wei,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrategyType {
    CyclicArbitrage,
    FlashLoanArb,
    AtomicArb,
    Liquidation,
    Sandwich,
    PegArbitrage,
    JitLiquidity,
    GhoArbitrage,
    Backrun,
    PoolSkimming,
    CrossDexArb,
}

#[derive(Debug, Clone)]
pub struct JitBundleData {
    pub victim_tx: Bytes,
    pub mint_payload: Bytes,
    pub burn_payload: Bytes,
}

#[derive(Debug, Clone)]
pub struct SandwichBundleData {
    pub frontrun_tx: Bytes,
    pub victim_tx: Bytes,
    pub backrun_tx: Bytes,
}

/// Result of a simulation
#[derive(Debug, Clone)]
pub struct SimulationResult {
    pub success: bool,
    pub gas_used: u64,
    pub output: Bytes,
    pub profit: U256,
    pub error: Option<String>,
}
