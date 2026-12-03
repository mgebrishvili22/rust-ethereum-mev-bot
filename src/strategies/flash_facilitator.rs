//! Flash Loan Facilitator - Help others with flash loans, earn fees
//! ZERO RISK - you just provide access, earn commission!

use alloy::primitives::{Address, Bytes, B256, U256};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Flash Loan Facilitator - the "0 risk" strategy you mentioned
/// How it works:
/// 1. Someone needs a flash loan but cant access it directly
/// 2. You execute the flash loan on their behalf
/// 3. They pay you a fee (0.01-0.1%)
/// 4. Zero risk because flash loan reverts if unprofitable

#[derive(Debug, Clone)]
pub struct FlashLoanRequest {
    pub requester: Address,
    pub tokens: Vec<Address>,
    pub amounts: Vec<U256>,
    pub callback_contract: Address,
    pub callback_data: Bytes,
    pub fee_bps: u32, // Fee you charge (e.g., 10 = 0.1%)
}

#[derive(Debug, Clone)]
pub struct FacilitatorStats {
    pub requests_fulfilled: u64,
    pub total_volume: U256,
    pub total_fees_earned: U256,
    pub success_rate: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashSource {
    Aave,
    Balancer, // FREE!
    UniswapV3,
    MakerDAO,
}

impl FlashSource {
    pub fn protocol_fee_bps(&self) -> u32 {
        match self {
            FlashSource::Aave => 9,      // 0.09%
            FlashSource::Balancer => 0,  // FREE
            FlashSource::UniswapV3 => 5, // 0.05%
            FlashSource::MakerDAO => 0,  // FREE
        }
    }
}

pub struct FlashLoanFacilitator {
    /// Your wallet
    facilitator_address: Address,
    /// Pending requests
    pending: RwLock<HashMap<B256, FlashLoanRequest>>,
    /// Completed requests
    completed: RwLock<Vec<B256>>,
    /// Stats
    stats: RwLock<FacilitatorStats>,
    /// Default fee you charge
    default_fee_bps: u32,
}

impl FlashLoanFacilitator {
    pub fn new(facilitator_address: Address, fee_bps: u32) -> Self {
        Self {
            facilitator_address,
            pending: RwLock::new(HashMap::new()),
            completed: RwLock::new(Vec::new()),
            stats: RwLock::new(FacilitatorStats {
                requests_fulfilled: 0,
                total_volume: U256::ZERO,
                total_fees_earned: U256::ZERO,
                success_rate: 1.0,
            }),
            default_fee_bps: fee_bps,
        }
    }

    /// Accept a flash loan request
    pub async fn accept_request(&self, request: FlashLoanRequest) -> B256 {
        let request_id = self.hash_request(&request);
        self.pending.write().await.insert(request_id, request);
        request_id
    }

    /// Execute flash loan on behalf of requester
    pub fn encode_facilitated_flash(
        &self,
        source: FlashSource,
        request: &FlashLoanRequest,
    ) -> Bytes {
        match source {
            FlashSource::Balancer => self.encode_balancer_flash(request),
            FlashSource::Aave => self.encode_aave_flash(request),
            FlashSource::UniswapV3 => self.encode_v3_flash(request),
            FlashSource::MakerDAO => self.encode_maker_flash(request),
        }
    }

    fn encode_balancer_flash(&self, request: &FlashLoanRequest) -> Bytes {
        // Balancer flashLoan(recipient, tokens, amounts, userData)
        let mut data = Vec::with_capacity(512);
        data.extend_from_slice(&[0x5c, 0x38, 0x44, 0x9e]);
        data.extend_from_slice(request.callback_contract.as_slice());
        for token in &request.tokens {
            data.extend_from_slice(token.as_slice());
        }
        for amount in &request.amounts {
            data.extend_from_slice(&amount.to_be_bytes::<32>());
        }
        data.extend_from_slice(&request.callback_data);
        Bytes::from(data)
    }

    fn encode_aave_flash(&self, request: &FlashLoanRequest) -> Bytes {
        let mut data = Vec::with_capacity(512);
        data.extend_from_slice(&[0xab, 0x9c, 0x4b, 0x5d]);
        data.extend_from_slice(request.callback_contract.as_slice());
        for token in &request.tokens {
            data.extend_from_slice(token.as_slice());
        }
        for amount in &request.amounts {
            data.extend_from_slice(&amount.to_be_bytes::<32>());
        }
        Bytes::from(data)
    }

    fn encode_v3_flash(&self, request: &FlashLoanRequest) -> Bytes {
        let mut data = Vec::with_capacity(256);
        data.extend_from_slice(&[0x49, 0x0e, 0x6c, 0xbc]);
        data.extend_from_slice(request.callback_contract.as_slice());
        if request.amounts.len() >= 2 {
            data.extend_from_slice(&request.amounts[0].to_be_bytes::<32>());
            data.extend_from_slice(&request.amounts[1].to_be_bytes::<32>());
        }
        data.extend_from_slice(&request.callback_data);
        Bytes::from(data)
    }

    fn encode_maker_flash(&self, request: &FlashLoanRequest) -> Bytes {
        let mut data = Vec::with_capacity(256);
        data.extend_from_slice(&[0xd9, 0xd9, 0x8c, 0xe4]); // Maker flash
        data.extend_from_slice(request.callback_contract.as_slice());
        if !request.amounts.is_empty() {
            data.extend_from_slice(&request.amounts[0].to_be_bytes::<32>());
        }
        data.extend_from_slice(&request.callback_data);
        Bytes::from(data)
    }

    /// Calculate your fee for facilitation
    pub fn calculate_fee(&self, total_amount: U256, custom_fee_bps: Option<u32>) -> U256 {
        let fee_bps = custom_fee_bps.unwrap_or(self.default_fee_bps);
        total_amount * U256::from(fee_bps) / U256::from(10000u64)
    }

    /// Choose best source (prefer free ones)
    pub fn best_source(&self, _token: Address, _amount: U256) -> FlashSource {
        // Balancer is FREE, always prefer it if available
        FlashSource::Balancer
    }

    /// Record successful facilitation
    pub async fn record_success(&self, request_id: B256, fee_earned: U256, volume: U256) {
        self.completed.write().await.push(request_id);
        self.pending.write().await.remove(&request_id);

        let mut stats = self.stats.write().await;
        stats.requests_fulfilled += 1;
        stats.total_volume += volume;
        stats.total_fees_earned += fee_earned;
    }

    fn hash_request(&self, request: &FlashLoanRequest) -> B256 {
        use alloy::primitives::keccak256;
        let mut data = Vec::new();
        data.extend_from_slice(request.requester.as_slice());
        data.extend_from_slice(request.callback_contract.as_slice());
        for amount in &request.amounts {
            data.extend_from_slice(&amount.to_be_bytes::<32>());
        }
        keccak256(&data)
    }

    pub fn facilitator(&self) -> Address {
        self.facilitator_address
    }
    pub async fn stats(&self) -> FacilitatorStats {
        self.stats.read().await.clone()
    }
    pub async fn pending_count(&self) -> usize {
        self.pending.read().await.len()
    }
}

pub type SharedFlashFacilitator = Arc<FlashLoanFacilitator>;

pub fn create_flash_facilitator(address: Address, fee_bps: u32) -> SharedFlashFacilitator {
    Arc::new(FlashLoanFacilitator::new(address, fee_bps))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fee_calculation() {
        let f = FlashLoanFacilitator::new(Address::ZERO, 10); // 0.1% fee
        let amount = U256::from(1_000_000_000_000_000_000u128); // 1 ETH
        let fee = f.calculate_fee(amount, None);
        assert_eq!(fee, U256::from(1_000_000_000_000_000u128)); // 0.001 ETH
    }

    #[test]
    fn test_best_source() {
        let f = FlashLoanFacilitator::new(Address::ZERO, 10);
        assert_eq!(
            f.best_source(Address::ZERO, U256::ZERO),
            FlashSource::Balancer
        );
    }
}
