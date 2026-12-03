use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct EvmFees {
    pub base_fee_wei: u128,
    pub priority_fee_wei: u128,
}

impl EvmFees {
    pub fn effective_gas_price_wei(self) -> u128 {
        self.base_fee_wei.saturating_add(self.priority_fee_wei)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimObservation {
    /// Human-readable ID (tx hash, block number, etc.)
    pub id: String,

    /// Gross profit in wei (after swap math, before gas and failure costs).
    pub gross_profit_wei: i128,

    /// Optional slippage / adverse selection loss estimate in wei.
    #[serde(default)]
    pub slippage_loss_wei: i128,

    /// EVM gas used by our tx in simulation.
    pub gas_used: u64,

    /// Base + priority fee assumptions used for EV.
    pub fees: EvmFees,

    /// Estimated inclusion probability in basis points (0..=10_000).
    pub inclusion_prob_bps: u16,

    /// If the sim predicted our tx would revert.
    #[serde(default)]
    pub would_revert: bool,

    /// If would_revert=true, a best-effort category.
    #[serde(default)]
    pub revert_class: Option<String>,

    /// Optional extra buffer (wei) to subtract for variance.
    #[serde(default)]
    pub variance_buffer_wei: i128,
}

impl SimObservation {
    pub fn inclusion_prob(self) -> f64 {
        (self.inclusion_prob_bps as f64) / 10_000.0
    }
}