use serde::Serialize;
use chrono::{DateTime, Utc};

/// Events emitted from the hot path into the dashboard broadcast channel.
/// Each variant is cheap to construct (no heap allocation where possible).
/// All alloy types (Address, TxHash, U256) are converted to String at emission time
/// to avoid serialization issues in the WebSocket stream.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum DashboardEvent {
    NewBlock {
        block_number: u64,
        base_fee_gwei: f64,
        timestamp: DateTime<Utc>,
    },
    MempoolRate {
        txs_per_second: f64,
        decoded_swaps: u64,
    },
    OpportunityFound {
        id: String,
        strategy: String,
        expected_profit_usd: f64,
        gas_cost_usd: f64,
        target_block: u64,
        success_probability: Option<f64>,
        timestamp: DateTime<Utc>,
    },
    SimulationResult {
        opportunity_id: String,
        success: bool,
        gas_used: u64,
        profit_wei: String,
        error: Option<String>,
    },
    BundleBuilt {
        opportunity_id: String,
        tx_hash: String,
        target_block: u64,
        bribe_percentage: u8,
    },
    BundleSubmitted {
        tx_hash: String,
        relays: Vec<String>,
        accepted_count: u32,
    },
    BundleIncluded {
        tx_hash: String,
        block_number: u64,
        profit_usd: f64,
    },
    BundleFailed {
        tx_hash: String,
        reason: String,
    },
    StrategyUpdate {
        name: String,
        enabled: bool,
        opportunities_found: u64,
        success_rate: f64,
    },
    GasUpdate {
        base_fee_gwei: f64,
        priority_fee_gwei: f64,
    },
    ProfitUpdate {
        total_profit_usd: f64,
        realized_profit_usd: f64,
    },
}
