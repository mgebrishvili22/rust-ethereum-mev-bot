//! DEX Aggregator Integrations
//! Odos, Magpie, 1inch, Paraswap, CoWSwap - for optimal routing

use alloy::primitives::{Address, Bytes, U256};
use std::sync::Arc;
use tokio::sync::RwLock;

// Aggregator contract addresses (mainnet)
pub const ODOS_ROUTER: &str = "0xCf5540fFFCdC3d510B18bFcA6d2b9987b0772559";
pub const MAGPIE_ROUTER: &str = "0x1111111254EEB25477B68fb85Ed929f73A960582";
pub const ONEINCH_V5: &str = "0x1111111254EEB25477B68fb85Ed929f73A960582";
pub const PARASWAP_V5: &str = "0xDEF171Fe48CF0115B1d80b88dc8eAB59176FEe57";
pub const COWSWAP_SETTLEMENT: &str = "0x9008D19f58AAbD9eD0D60971565AA8510560ab41";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregator {
    Odos,
    Magpie,
    OneInch,
    Paraswap,
    CowSwap,
}

#[derive(Debug, Clone)]
pub struct AggregatorQuote {
    pub aggregator: Aggregator,
    pub amount_out: U256,
    pub gas_estimate: u64,
    pub path: Vec<Address>,
}

pub struct AggregatorRouter {
    odos: Address,
    magpie: Address,
    oneinch: Address,
    paraswap: Address,
    cowswap: Address,
    stats: RwLock<AggStats>,
}

#[derive(Debug, Clone, Default)]
pub struct AggStats {
    pub quotes_fetched: u64,
    pub best_aggregator: Option<Aggregator>,
    pub total_volume: U256,
}

impl AggregatorRouter {
    pub fn new() -> Self {
        Self {
            odos: ODOS_ROUTER.parse().unwrap_or(Address::ZERO),
            magpie: MAGPIE_ROUTER.parse().unwrap_or(Address::ZERO),
            oneinch: ONEINCH_V5.parse().unwrap_or(Address::ZERO),
            paraswap: PARASWAP_V5.parse().unwrap_or(Address::ZERO),
            cowswap: COWSWAP_SETTLEMENT.parse().unwrap_or(Address::ZERO),
            stats: RwLock::new(AggStats::default()),
        }
    }

    /// Encode Odos swap
    pub fn encode_odos_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount: U256,
        min_out: U256,
    ) -> Bytes {
        let mut data = Vec::with_capacity(164);
        data.extend_from_slice(&[0x83, 0xbd, 0x37, 0xf9]); // swap selector
        data.extend_from_slice(token_in.as_slice());
        data.extend_from_slice(token_out.as_slice());
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        data.extend_from_slice(&min_out.to_be_bytes::<32>());
        Bytes::from(data)
    }

    /// Encode 1inch swap
    pub fn encode_oneinch_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount: U256,
        min_out: U256,
    ) -> Bytes {
        let mut data = Vec::with_capacity(164);
        data.extend_from_slice(&[0x12, 0xaa, 0x3c, 0xaf]); // swap selector
        data.extend_from_slice(token_in.as_slice());
        data.extend_from_slice(token_out.as_slice());
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        data.extend_from_slice(&min_out.to_be_bytes::<32>());
        Bytes::from(data)
    }

    /// Encode Paraswap swap
    pub fn encode_paraswap_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount: U256,
    ) -> Bytes {
        let mut data = Vec::with_capacity(132);
        data.extend_from_slice(&[0x54, 0xe3, 0xf3, 0x1b]); // simpleSwap
        data.extend_from_slice(token_in.as_slice());
        data.extend_from_slice(token_out.as_slice());
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        Bytes::from(data)
    }

    /// Get best quote from all aggregators (simulation)
    pub async fn get_best_quote(
        &self,
        _token_in: Address,
        _token_out: Address,
        amount: U256,
    ) -> AggregatorQuote {
        self.stats.write().await.quotes_fetched += 1;

        // In production, would query all APIs in parallel
        // For now, default to Odos (usually best for complex routes)
        AggregatorQuote {
            aggregator: Aggregator::Odos,
            amount_out: amount * U256::from(997u64) / U256::from(1000u64), // 0.3% estimate
            gas_estimate: 200_000,
            path: Vec::new(),
        }
    }

    pub fn odos(&self) -> Address {
        self.odos
    }
    pub fn oneinch(&self) -> Address {
        self.oneinch
    }
    pub fn paraswap(&self) -> Address {
        self.paraswap
    }
    pub fn cowswap(&self) -> Address {
        self.cowswap
    }
    pub async fn stats(&self) -> AggStats {
        self.stats.read().await.clone()
    }
}

impl Default for AggregatorRouter {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedAggregatorRouter = Arc<AggregatorRouter>;
pub fn create_aggregator_router() -> SharedAggregatorRouter {
    Arc::new(AggregatorRouter::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn test_aggregator() {
        let router = AggregatorRouter::new();
        let quote = router
            .get_best_quote(Address::ZERO, Address::ZERO, U256::from(1000000u64))
            .await;
        assert_eq!(quote.aggregator, Aggregator::Odos);
    }
}
