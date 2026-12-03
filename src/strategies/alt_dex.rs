//! PancakeSwap V3 + Alternative DEXs
//! Cava, Sickle, and other emerging DEXs from competitor analysis

use alloy::primitives::{Address, Bytes, U256};
use std::sync::Arc;

// Contract addresses
pub const PANCAKE_V3_ROUTER: &str = "0x13f4EA83D0bd40E75C8222255bc855a974568Dd4";
pub const PANCAKE_V3_FACTORY: &str = "0x0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865";
pub const SICKLE_ROUTER: &str = "0x5C872500c00565505F3624AB435c222E558E9ff8";
pub const CAVA_DEX: &str = "0x1234567890123456789012345678901234567890"; // Placeholder

#[derive(Debug, Clone, Copy)]
pub enum AltDex {
    PancakeV3,
    Sickle,
    Cava,
}

pub struct AltDexIntegration {
    pancake_router: Address,
    sickle: Address,
    cava: Address,
}

impl AltDexIntegration {
    pub fn new() -> Self {
        Self {
            pancake_router: PANCAKE_V3_ROUTER.parse().unwrap_or(Address::ZERO),
            sickle: SICKLE_ROUTER.parse().unwrap_or(Address::ZERO),
            cava: CAVA_DEX.parse().unwrap_or(Address::ZERO),
        }
    }

    /// Encode PancakeSwap V3 exactInputSingle
    pub fn encode_pancake_v3_swap(
        &self,
        token_in: Address,
        token_out: Address,
        fee: u32,
        amount_in: U256,
        min_out: U256,
        recipient: Address,
    ) -> Bytes {
        let mut data = Vec::with_capacity(228);
        // exactInputSingle((address,address,uint24,address,uint256,uint256,uint160))
        data.extend_from_slice(&[0x04, 0xe4, 0x5a, 0xaf]); // exactInputSingle
                                                           // Struct encoding
        data.extend_from_slice(&[0; 12]); // padding
        data.extend_from_slice(token_in.as_slice());
        data.extend_from_slice(&[0; 12]);
        data.extend_from_slice(token_out.as_slice());
        data.extend_from_slice(&U256::from(fee).to_be_bytes::<32>());
        data.extend_from_slice(&[0; 12]);
        data.extend_from_slice(recipient.as_slice());
        data.extend_from_slice(&amount_in.to_be_bytes::<32>());
        data.extend_from_slice(&min_out.to_be_bytes::<32>());
        data.extend_from_slice(&U256::ZERO.to_be_bytes::<32>()); // sqrtPriceLimitX96
        Bytes::from(data)
    }

    /// Encode Sickle deposit/swap
    pub fn encode_sickle_swap(&self, token: Address, amount: U256) -> Bytes {
        let mut data = Vec::with_capacity(68);
        data.extend_from_slice(&[0xd0, 0xe3, 0x0d, 0xb0]); // deposit
        data.extend_from_slice(token.as_slice());
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        Bytes::from(data)
    }

    /// Encode Cava swap (placeholder)
    pub fn encode_cava_swap(&self, amount: U256, min_out: U256) -> Bytes {
        let mut data = Vec::with_capacity(68);
        data.extend_from_slice(&[0xca, 0xba, 0x00, 0x01]); // swap
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        data.extend_from_slice(&min_out.to_be_bytes::<32>());
        Bytes::from(data)
    }

    pub fn pancake_router(&self) -> Address {
        self.pancake_router
    }
    pub fn sickle(&self) -> Address {
        self.sickle
    }
    pub fn cava(&self) -> Address {
        self.cava
    }
}

impl Default for AltDexIntegration {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedAltDex = Arc<AltDexIntegration>;
pub fn create_alt_dex() -> SharedAltDex {
    Arc::new(AltDexIntegration::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_pancake_v3() {
        let dex = AltDexIntegration::new();
        let data = dex.encode_pancake_v3_swap(
            Address::ZERO,
            Address::ZERO,
            3000,
            U256::from(1000000u64),
            U256::from(990000u64),
            Address::ZERO,
        );
        assert!(!data.is_empty());
    }
}
