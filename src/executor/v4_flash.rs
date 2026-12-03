//! Uniswap V4 Flash Accounting - Gas-Efficient Flash Loans
//!
//! V4 introduces "flash accounting" which is more gas efficient than traditional flash loans.
//! Instead of borrowing and repaying in the same transaction, V4 tracks deltas and
//! requires settlement at the end of the unlock callback.

use alloy::primitives::{Address, Bytes, U256};
use alloy::sol;
use tracing::info;

/// V4 Pool Manager address (mainnet singleton)
pub const V4_POOL_MANAGER: Address = 
    alloy::primitives::address!("000000000004444c5dc75cB358380D2e3dE08A90");

sol! {
    #[sol(rpc)]
    interface IPoolManager {
        /// Flash accounting - take tokens from the pool
        function take(address currency, address to, uint256 amount) external;
        
        /// Settle debt - return tokens to the pool  
        function settle(address currency) external payable returns (uint256 paid);
        
        /// Sync accounting for a currency
        function sync(address currency) external;
        
        /// Main entry point - unlocks the pool manager for flash operations
        function unlock(bytes calldata data) external returns (bytes memory result);
        
        /// Check currency delta (how much we owe/are owed)
        function currencyDelta(address locker, address currency) external view returns (int256);
    }
}

/// V4 Flash Loan Request
#[derive(Debug, Clone)]
pub struct V4FlashRequest {
    /// Token to borrow
    pub currency: Address,
    /// Amount to borrow
    pub amount: U256,
    /// Recipient of borrowed tokens
    pub recipient: Address,
}

/// V4 Flash Accounting Manager
pub struct V4FlashManager {
    pool_manager: Address,
}

impl V4FlashManager {
    pub fn new() -> Self {
        Self {
            pool_manager: V4_POOL_MANAGER,
        }
    }
    
    /// Encode unlock call for V4 flash accounting
    /// The data passed to unlock() is the callback data that will be processed
    pub fn encode_unlock(&self, callback_data: Bytes) -> Bytes {
        // unlock(bytes) selector: 0x48c89449
        let mut data = Vec::with_capacity(36 + callback_data.len());
        data.extend_from_slice(&[0x48, 0xc8, 0x94, 0x49]);
        // ABI encode bytes: offset (32) + length (32) + data
        data.extend_from_slice(&[0u8; 31]);
        data.push(32); // offset to bytes data
        let len_bytes = (callback_data.len() as u32).to_be_bytes();
        data.extend_from_slice(&[0u8; 28]);
        data.extend_from_slice(&len_bytes);
        data.extend_from_slice(&callback_data);
        // Pad to 32-byte boundary
        let padding = (32 - (callback_data.len() % 32)) % 32;
        data.extend_from_slice(&vec![0u8; padding]);
        
        Bytes::from(data)
    }
    
    /// Encode take() - borrow tokens from pool
    pub fn encode_take(&self, currency: Address, to: Address, amount: U256) -> Bytes {
        // take(address,address,uint256) selector: 0x0b0d9c09
        let mut data = Vec::with_capacity(100);
        data.extend_from_slice(&[0x0b, 0x0d, 0x9c, 0x09]);
        data.extend_from_slice(&[0u8; 12]);
        data.extend_from_slice(currency.as_slice());
        data.extend_from_slice(&[0u8; 12]);
        data.extend_from_slice(to.as_slice());
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        
        Bytes::from(data)
    }
    
    /// Encode settle() - repay debt to pool
    pub fn encode_settle(&self, currency: Address) -> Bytes {
        // settle(address) selector: 0x11da60b4
        let mut data = Vec::with_capacity(36);
        data.extend_from_slice(&[0x11, 0xda, 0x60, 0xb4]);
        data.extend_from_slice(&[0u8; 12]);
        data.extend_from_slice(currency.as_slice());
        
        Bytes::from(data)
    }
    
    /// Encode sync() - sync currency accounting
    pub fn encode_sync(&self, currency: Address) -> Bytes {
        // sync(address) selector: 0xa5841194
        let mut data = Vec::with_capacity(36);
        data.extend_from_slice(&[0xa5, 0x84, 0x11, 0x94]);
        data.extend_from_slice(&[0u8; 12]);
        data.extend_from_slice(currency.as_slice());
        
        Bytes::from(data)
    }
    
    /// Build a complete flash loan arbitrage transaction
    /// 1. unlock() with callback data
    /// 2. Inside callback: take() -> swap -> settle()
    pub fn build_flash_arb_calldata(
        &self,
        borrow_token: Address,
        borrow_amount: U256,
        swap_targets: Vec<Address>,
        swap_payloads: Vec<Bytes>,
        repay_token: Address,
    ) -> Bytes {
        info!("Building V4 flash arb: borrow {} of {:?}", borrow_amount, borrow_token);
        
        // Build callback data that our contract will execute
        let mut callback_data = Vec::new();
        
        // 1. Sync the borrow token
        let sync_call = self.encode_sync(borrow_token);
        callback_data.extend_from_slice(&(sync_call.len() as u16).to_be_bytes());
        callback_data.extend_from_slice(&sync_call);
        
        // 2. Take (borrow) tokens
        let take_call = self.encode_take(borrow_token, self.pool_manager, borrow_amount);
        callback_data.extend_from_slice(&(take_call.len() as u16).to_be_bytes());
        callback_data.extend_from_slice(&take_call);
        
        // 3. Execute swaps
        for i in 0..swap_targets.len() {
            let target = swap_targets[i];
            let payload = &swap_payloads[i];
            // Encode as (target, payload_len, payload)
            callback_data.extend_from_slice(target.as_slice());
            callback_data.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            callback_data.extend_from_slice(payload);
        }
        
        // 4. Settle (repay) - transfer tokens back and call settle
        let settle_call = self.encode_settle(repay_token);
        callback_data.extend_from_slice(&(settle_call.len() as u16).to_be_bytes());
        callback_data.extend_from_slice(&settle_call);
        
        // Wrap in unlock call
        self.encode_unlock(Bytes::from(callback_data))
    }
    
    pub fn pool_manager(&self) -> Address {
        self.pool_manager
    }
}

impl Default for V4FlashManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_v4_flash_manager() {
        let fm = V4FlashManager::new();
        assert_eq!(fm.pool_manager(), V4_POOL_MANAGER);
    }
    
    #[test]
    fn test_encode_take() {
        let fm = V4FlashManager::new();
        let weth = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let amount = U256::from(1_000_000_000_000_000_000u64); // 1 ETH
        let take_data = fm.encode_take(weth, weth, amount);
        assert!(take_data.len() > 4);
    }
}
