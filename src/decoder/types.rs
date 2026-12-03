use alloy::primitives::{Address, U256};
use serde::{Deserialize, Serialize};

/// Represents the decoded intent of a transaction
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradeIntent {
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in: U256,
    pub min_amount_out: U256,
    pub path: Vec<Address>,
    pub recipient: Address,
    pub deadline: Option<U256>,
}
