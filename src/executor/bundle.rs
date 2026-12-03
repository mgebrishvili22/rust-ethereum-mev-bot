#![allow(unused)]
use alloy::hex;
use alloy::primitives::{Bytes, U256, Address};
use serde::Serialize;

/// Represents a Flashbots bundle
///
/// A bundle is a group of transactions that must be executed atomically
/// in a specific order, or not at all.
#[derive(Debug, Clone)]
pub struct Bundle {
    /// The transactions in this bundle (in execution order)
    pub transactions: Vec<Bytes>,

    /// Gas limit for each transaction (parallel to transactions)
    pub gas_limits: Vec<u64>,

    /// Target block number for execution
    pub target_block: u64,

    /// Minimum timestamp for inclusion (optional)
    pub min_timestamp: Option<u64>,

    /// Maximum timestamp for inclusion (optional)
    pub max_timestamp: Option<u64>,

    /// Refund percentage (0-99) for Sponsored Bundles
    pub refund_percent: Option<u64>,

    /// Address to receive the ETH refund
    pub refund_recipient: Option<Address>,

    /// Hashes of transactions that are allowed to revert in this bundle
    pub reverting_tx_hashes: Vec<String>,
}

impl Bundle {
    pub fn new(target_block: u64) -> Self {
        Self {
            transactions: Vec::new(),
            gas_limits: Vec::new(),
            target_block,
            min_timestamp: None,
            max_timestamp: None,
            refund_percent: None,
            refund_recipient: None,
            reverting_tx_hashes: Vec::new(),
        }
    }

    /// Add a transaction to the bundle
    pub fn add_transaction(&mut self, tx: Bytes, gas_limit: u64) {
        self.transactions.push(tx);
        self.gas_limits.push(gas_limit);
    }

    /// Convert to Flashbots API parameters
    pub fn to_params(&self) -> BundleParams {
        let max_block = self.target_block + 2; // Allow N+1 and N+2 blocks
        BundleParams {
            txs: self
                .transactions
                .iter()
                .map(|tx| format!("0x{}", hex::encode(tx)))
                .collect(),
            block_number: format!("0x{:x}", self.target_block),
            max_block_number: Some(format!("0x{:x}", max_block)),
            refund_percent: self.refund_percent,
            refund_recipient: self.refund_recipient,
            reverting_tx_hashes: self.reverting_tx_hashes.clone(),
        }
    }

    /// Calculate total gas used by this bundle
    /// V37: Actually sums gas_limits instead of returning 0
    pub fn total_gas(&self) -> u64 {
        self.gas_limits.iter().sum()
    }
}

#[derive(Debug, Serialize)]
pub struct BundleParams {
    pub txs: Vec<String>,
    #[serde(rename = "blockNumber")]
    pub block_number: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "maxBlockNumber")]
    pub max_block_number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "refundPercent")]
    pub refund_percent: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "refundRecipient")]
    pub refund_recipient: Option<Address>,
    #[serde(rename = "revertingTxHashes")]
    pub reverting_tx_hashes: Vec<String>,
}
