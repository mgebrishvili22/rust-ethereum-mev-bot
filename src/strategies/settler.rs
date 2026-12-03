//! 0x Protocol / Settler Integration
//! MainnetSettler seen in competitor tx for optimal execution

use alloy::primitives::{Address, Bytes, U256};
use std::sync::Arc;

pub const ZRX_EXCHANGE_PROXY: &str = "0xDef1C0ded9bec7F1a1670819833240f027b25EfF";
pub const MAINNET_SETTLER: &str = "0x00000000002a1E91f0f72F5A6Fd6EaD2A5e1c1a3"; // Settler address

#[derive(Debug, Clone)]
pub struct SettlerQuote {
    pub maker: Address,
    pub taker: Address,
    pub maker_token: Address,
    pub taker_token: Address,
    pub maker_amount: U256,
    pub taker_amount: U256,
    pub expiry: u64,
}

pub struct SettlerIntegration {
    exchange_proxy: Address,
    settler: Address,
}

impl SettlerIntegration {
    pub fn new() -> Self {
        Self {
            exchange_proxy: ZRX_EXCHANGE_PROXY.parse().unwrap_or(Address::ZERO),
            settler: MAINNET_SETTLER.parse().unwrap_or(Address::ZERO),
        }
    }

    /// Encode 0x RFQ fill
    pub fn encode_rfq_fill(&self, quote: &SettlerQuote, signature: &[u8]) -> Bytes {
        let mut data = Vec::with_capacity(512);
        // fillRfqOrder selector
        data.extend_from_slice(&[0x64, 0xa3, 0x15, 0x5d]);

        // Order struct
        data.extend_from_slice(&[0; 12]);
        data.extend_from_slice(quote.maker_token.as_slice());
        data.extend_from_slice(&[0; 12]);
        data.extend_from_slice(quote.taker_token.as_slice());
        data.extend_from_slice(&quote.maker_amount.to_be_bytes::<32>());
        data.extend_from_slice(&quote.taker_amount.to_be_bytes::<32>());
        data.extend_from_slice(&[0; 12]);
        data.extend_from_slice(quote.maker.as_slice());
        data.extend_from_slice(&[0; 12]);
        data.extend_from_slice(quote.taker.as_slice());
        data.extend_from_slice(&U256::from(quote.expiry).to_be_bytes::<32>());

        // Signature offset and data
        data.extend_from_slice(&U256::from(256u64).to_be_bytes::<32>()); // offset
        data.extend_from_slice(&U256::from(signature.len() as u64).to_be_bytes::<32>());
        data.extend_from_slice(signature);

        Bytes::from(data)
    }

    /// Encode Settler execute
    pub fn encode_settler_execute(&self, actions: Vec<Bytes>) -> Bytes {
        let mut data = Vec::with_capacity(256);
        data.extend_from_slice(&[0x61, 0x00, 0x00, 0x00]); // execute

        // Actions array offset
        data.extend_from_slice(&U256::from(32u64).to_be_bytes::<32>());
        // Array length
        data.extend_from_slice(&U256::from(actions.len() as u64).to_be_bytes::<32>());

        // Each action
        for action in &actions {
            data.extend_from_slice(&U256::from(action.len() as u64).to_be_bytes::<32>());
            data.extend_from_slice(action);
        }

        Bytes::from(data)
    }

    /// Encode limit order fill
    pub fn encode_limit_order_fill(&self, order_hash: [u8; 32], amount: U256) -> Bytes {
        let mut data = Vec::with_capacity(100);
        data.extend_from_slice(&[0xfb, 0xee, 0x34, 0x9f]); // fillLimitOrder
        data.extend_from_slice(&order_hash);
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        Bytes::from(data)
    }

    pub fn exchange_proxy(&self) -> Address {
        self.exchange_proxy
    }
    pub fn settler(&self) -> Address {
        self.settler
    }
}

impl Default for SettlerIntegration {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedSettler = Arc<SettlerIntegration>;
pub fn create_settler() -> SharedSettler {
    Arc::new(SettlerIntegration::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_settler() {
        let settler = SettlerIntegration::new();
        let quote = SettlerQuote {
            maker: Address::ZERO,
            taker: Address::ZERO,
            maker_token: Address::ZERO,
            taker_token: Address::ZERO,
            maker_amount: U256::from(1000000u64),
            taker_amount: U256::from(990000u64),
            expiry: 0,
        };
        let data = settler.encode_rfq_fill(&quote, &[0u8; 65]);
        assert!(!data.is_empty());
    }
}
