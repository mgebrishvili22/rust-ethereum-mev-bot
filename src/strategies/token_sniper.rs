//! Token Sniper - Detect and act on new token launches and liquidity adds

use alloy::primitives::{Address, B256, U256};
use std::collections::{HashMap, HashSet};
use tokio::sync::RwLock;

/// New liquidity event
#[derive(Debug, Clone)]
pub struct LiquidityEvent {
    pub pool: Address,
    pub token0: Address,
    pub token1: Address,
    pub amount0: U256,
    pub amount1: U256,
    pub block: u64,
    pub tx_hash: B256,
    pub is_new_pool: bool,
}

/// Token safety check result
#[derive(Debug, Clone)]
pub struct TokenSafety {
    pub is_honeypot: bool,
    pub has_high_tax: bool,
    pub tax_buy_bps: u32,
    pub tax_sell_bps: u32,
    pub owner_can_pause: bool,
    pub liquidity_locked: bool,
    pub safety_score: u8, // 0-100
}

/// Snipe opportunity
#[derive(Debug, Clone)]
pub struct SnipeOpportunity {
    pub pool: Address,
    pub token: Address,
    pub base_token: Address, // WETH usually
    pub initial_liquidity: U256,
    pub recommended_buy: U256,
    pub expected_slippage_bps: u32,
    pub safety: TokenSafety,
    pub urgency: SnipeUrgency,
}

/// How urgent is this snipe
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SnipeUrgency {
    Immediate, // Same block
    NextBlock, // Next 1-2 blocks
    Watch,     // Monitor but don't rush
}

/// Token Sniper Strategy
pub struct TokenSniper {
    /// Known safe tokens (verified)
    known_safe: RwLock<HashSet<Address>>,
    /// Known scam tokens
    known_scams: RwLock<HashSet<Address>>,
    /// Pending snipes
    pending: RwLock<Vec<SnipeOpportunity>>,
    /// Minimum liquidity to consider
    min_liquidity_eth: f64,
    /// Maximum buy amount
    max_buy_eth: f64,
    /// Contract address
    contract: Address,
    /// Recent pools seen (to detect new vs existing)
    recent_pools: RwLock<HashMap<Address, u64>>,
}

impl TokenSniper {
    pub fn new(min_liquidity_eth: f64, max_buy_eth: f64, contract: Address) -> Self {
        Self {
            known_safe: RwLock::new(HashSet::new()),
            known_scams: RwLock::new(HashSet::new()),
            pending: RwLock::new(Vec::new()),
            min_liquidity_eth,
            max_buy_eth,
            contract,
            recent_pools: RwLock::new(HashMap::new()),
        }
    }

    /// Process a liquidity event
    pub async fn process_liquidity(&self, event: LiquidityEvent) -> Option<SnipeOpportunity> {
        // Determine which is the new token and which is base
        let weth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
            .parse()
            .unwrap();

        let (token, base, _token_amount, base_amount) = if event.token0 == weth {
            (event.token1, event.token0, event.amount1, event.amount0)
        } else if event.token1 == weth {
            (event.token0, event.token1, event.amount0, event.amount1)
        } else {
            return None; // Neither is WETH, skip
        };

        // Check if scam
        if self.known_scams.read().await.contains(&token) {
            return None;
        }

        // Check minimum liquidity
        let liq_eth = base_amount.to::<u128>() as f64 / 1e18;
        if liq_eth < self.min_liquidity_eth {
            return None;
        }

        // Check if this is a new pool
        let is_new = {
            let mut pools = self.recent_pools.write().await;
            let existing = pools.insert(event.pool, event.block);
            existing.is_none() || event.is_new_pool
        };

        // Calculate recommended buy
        let max_buy_wei = (self.max_buy_eth * 1e18) as u128;
        let recommended = U256::from(max_buy_wei).min(base_amount / U256::from(20)); // Max 5% of liquidity

        // Quick safety check
        let safety = self.quick_safety_check(token).await;

        if safety.is_honeypot || safety.safety_score < 30 {
            return None;
        }

        // Determine urgency
        let urgency = if is_new && liq_eth > 10.0 {
            SnipeUrgency::Immediate
        } else if is_new {
            SnipeUrgency::NextBlock
        } else {
            SnipeUrgency::Watch
        };

        let opp = SnipeOpportunity {
            pool: event.pool,
            token,
            base_token: base,
            initial_liquidity: base_amount,
            recommended_buy: recommended,
            expected_slippage_bps: 100, // 1% estimate
            safety,
            urgency,
        };

        // Store for tracking
        self.pending.write().await.push(opp.clone());

        Some(opp)
    }

    /// Quick safety check (should be fast)
    async fn quick_safety_check(&self, token: Address) -> TokenSafety {
        // If known safe, return good score
        if self.known_safe.read().await.contains(&token) {
            return TokenSafety {
                is_honeypot: false,
                has_high_tax: false,
                tax_buy_bps: 0,
                tax_sell_bps: 0,
                owner_can_pause: false,
                liquidity_locked: true,
                safety_score: 90,
            };
        }

        // Default unknown token - cautious score
        TokenSafety {
            is_honeypot: false,
            has_high_tax: false,
            tax_buy_bps: 500, // Assume 5% until verified
            tax_sell_bps: 500,
            owner_can_pause: true, // Assume yes
            liquidity_locked: false,
            safety_score: 50,
        }
    }

    /// Add token to safe list
    pub async fn mark_safe(&self, token: Address) {
        self.known_safe.write().await.insert(token);
        self.known_scams.write().await.remove(&token);
    }

    /// Add token to scam list
    pub async fn mark_scam(&self, token: Address) {
        self.known_scams.write().await.insert(token);
        self.known_safe.write().await.remove(&token);
    }

    /// Get pending opportunities
    pub async fn get_pending(&self) -> Vec<SnipeOpportunity> {
        self.pending.read().await.clone()
    }

    /// Clear old pending
    pub async fn clear_old(&self, _max_age_blocks: u64, _current_block: u64) {
        // For now just clear all - would need block tracking
        let mut pending = self.pending.write().await;
        pending.retain(|_| false); // Clear all for simplicity
    }

    /// Stats
    pub async fn stats(&self) -> SniperStats {
        SniperStats {
            known_safe: self.known_safe.read().await.len(),
            known_scams: self.known_scams.read().await.len(),
            pending: self.pending.read().await.len(),
            pools_tracked: self.recent_pools.read().await.len(),
        }
    }
}

/// Sniper statistics
#[derive(Debug, Clone)]
pub struct SniperStats {
    pub known_safe: usize,
    pub known_scams: usize,
    pub pending: usize,
    pub pools_tracked: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_liquidity_processing() {
        let sniper = TokenSniper::new(0.1, 1.0, Address::ZERO);
        let weth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
            .parse()
            .unwrap();

        let event = LiquidityEvent {
            pool: Address::repeat_byte(1),
            token0: weth,
            token1: Address::repeat_byte(2),
            amount0: U256::from(10_000_000_000_000_000_000u128), // 10 ETH
            amount1: U256::from(1_000_000_000_000_000_000_000u128), // 1000 tokens
            block: 100,
            tx_hash: B256::ZERO,
            is_new_pool: true,
        };

        let opp = sniper.process_liquidity(event).await;
        assert!(opp.is_some());

        let opp = opp.unwrap();
        assert_eq!(opp.urgency, SnipeUrgency::NextBlock);
    }

    #[tokio::test]
    async fn test_scam_filtering() {
        let sniper = TokenSniper::new(0.1, 1.0, Address::ZERO);
        let weth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
            .parse()
            .unwrap();
        let scam = Address::repeat_byte(99);

        sniper.mark_scam(scam).await;

        let event = LiquidityEvent {
            pool: Address::repeat_byte(1),
            token0: weth,
            token1: scam,
            amount0: U256::from(10_000_000_000_000_000_000u128),
            amount1: U256::from(1_000_000_000_000_000_000_000u128),
            block: 100,
            tx_hash: B256::ZERO,
            is_new_pool: true,
        };

        let opp = sniper.process_liquidity(event).await;
        assert!(opp.is_none()); // Should be filtered
    }
}
