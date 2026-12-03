#![allow(unused)]
use alloy::primitives::{Address, Bytes, U256};
use dashmap::DashMap;
use std::sync::Arc;

/// High-performance state cache using DashMap for concurrent access
/// 
/// This cache stores:
/// - Account balances and nonces
/// - Contract bytecode
/// - Storage slots
/// 
/// Keeps state synchronized with the chain for fast local simulation
pub struct StateCache {
    /// Account information (balance, nonce, code hash)
    accounts: Arc<DashMap<Address, AccountState>>,
    
    /// Contract bytecode
    bytecode: Arc<DashMap<Address, Bytes>>,
    
    /// Storage slots: contract -> slot -> value
    storage: Arc<DashMap<Address, DashMap<U256, U256>>>,
    
    /// Maximum cache size
    max_size: usize,
}

#[derive(Debug, Clone)]
pub struct AccountState {
    pub balance: U256,
    pub nonce: u64,
    pub code_hash: [u8; 32],
}

impl StateCache {
    pub fn new(max_size: usize) -> Self {
        Self {
            accounts: Arc::new(DashMap::new()),
            bytecode: Arc::new(DashMap::new()),
            storage: Arc::new(DashMap::new()),
            max_size,
        }
    }

    /// Get account information
    pub fn get_account(&self, address: &Address) -> Option<AccountState> {
        self.accounts.get(address).map(|entry| entry.value().clone())
    }

    /// Update account information
    pub fn set_account(&self, address: Address, state: AccountState) {
        self.accounts.insert(address, state);
        self.evict_if_needed();
    }

    /// Get contract bytecode
    pub fn get_bytecode(&self, address: &Address) -> Option<Bytes> {
        self.bytecode.get(address).map(|entry| entry.value().clone())
    }

    /// Set contract bytecode
    pub fn set_bytecode(&self, address: Address, code: Bytes) {
        self.bytecode.insert(address, code);
    }

    /// Get storage slot value
    pub fn get_storage(&self, address: &Address, slot: &U256) -> Option<U256> {
        self.storage
            .get(address)
            .and_then(|storage_map| storage_map.get(slot).map(|v| *v.value()))
    }

    /// Set storage slot value
    pub fn set_storage(&self, address: Address, slot: U256, value: U256) {
        self.storage
            .entry(address)
            .or_insert_with(DashMap::new)
            .insert(slot, value);
    }

    /// Clear the cache
    pub fn clear(&self) {
        self.accounts.clear();
        self.bytecode.clear();
        self.storage.clear();
    }

    /// Evict old entries if cache is too large
    fn evict_if_needed(&self) {
        if self.accounts.len() > self.max_size {
            // Simple LRU: remove 10% of entries
            let to_remove = self.max_size / 10;
            let mut removed = 0;
            
            self.accounts.retain(|_, _| {
                if removed < to_remove {
                    removed += 1;
                    false
                } else {
                    true
                }
            });
        }
    }

    /// Get cache statistics
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            accounts_cached: self.accounts.len(),
            bytecode_cached: self.bytecode.len(),
            storage_entries: self.storage.len(),
        }
    }
}

#[derive(Debug)]
pub struct CacheStats {
    pub accounts_cached: usize,
    pub bytecode_cached: usize,
    pub storage_entries: usize,
}
