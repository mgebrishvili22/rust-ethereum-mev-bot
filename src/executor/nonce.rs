use alloy::primitives::Address;
use alloy::providers::{Provider, RootProvider};
use alloy::transports::http::{Client, Http};
use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, warn};

#[derive(Debug)]
pub struct NonceManager {
    provider: Arc<RootProvider>,
    nonces: Arc<RwLock<HashMap<Address, u64>>>,
}

impl NonceManager {
    pub fn new(provider: Arc<RootProvider>) -> Self {
        Self {
            provider,
            nonces: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Atomic next-nonce: returns the next free nonce and bumps the local counter
    /// in one critical section. RPC is only consulted on the first call per address
    /// (or after `mark_failure` resets the cache). Subsequent calls within the same
    /// block increment from the local counter — no RPC roundtrip on the hot path,
    /// no race between parallel discoveries.
    pub async fn get_next_nonce(&self, address: Address) -> Result<u64> {
        // Fast path: cached nonce, no RPC.
        {
            let mut nonces = self.nonces.write().await;
            if let Some(slot) = nonces.get_mut(&address) {
                let next = *slot;
                *slot = next + 1;
                return Ok(next);
            }
        }
        // Slow path: cache miss, fetch from RPC once and seed the cache.
        let on_chain = self.provider.get_transaction_count(address).await?;
        let mut nonces = self.nonces.write().await;
        // Another thread may have raced ahead while we awaited the RPC.
        let entry = nonces.entry(address).or_insert(on_chain);
        if *entry < on_chain {
            *entry = on_chain;
        }
        let next = *entry;
        *entry = next + 1;
        info!("[NONCE] seeded address={:?} on_chain={} → assigned={}", address, on_chain, next);
        Ok(next)
    }

    /// Mark a transaction as broadcast (no-op now — the counter was already
    /// bumped inside `get_next_nonce`; kept for API compatibility).
    pub async fn increment_nonce(&self, _address: Address) {}

    pub async fn mark_failure(&self, address: Address) {
        let _ = self.reset_nonce(address).await;
    }

    /// Reserve `n` consecutive nonces atomically, return the first.
    pub async fn reserve_n_nonces(&self, address: Address, n: u64) -> Result<u64> {
        if n == 0 { return self.get_next_nonce(address).await; }
        // Fast path
        {
            let mut nonces = self.nonces.write().await;
            if let Some(slot) = nonces.get_mut(&address) {
                let first = *slot;
                *slot = first + n;
                return Ok(first);
            }
        }
        // Slow path: seed and reserve in one critical section.
        let on_chain = self.provider.get_transaction_count(address).await?;
        let mut nonces = self.nonces.write().await;
        let entry = nonces.entry(address).or_insert(on_chain);
        if *entry < on_chain {
            *entry = on_chain;
        }
        let first = *entry;
        *entry = first + n;
        Ok(first)
    }

    /// Reset nonce on failure so the next call re-syncs from RPC.
    pub async fn reset_nonce(&self, address: Address) -> Result<()> {
        let mut nonces = self.nonces.write().await;
        nonces.remove(&address);
        warn!("[NONCE] cleared cache for {:?} — next call will re-sync from RPC", address);
        Ok(())
    }
}
