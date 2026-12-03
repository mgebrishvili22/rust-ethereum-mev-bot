//! Balancer V2 Integration - Weighted pools and stable pools
//! Top competitors use Balancer for multi-token swaps

use alloy::primitives::{Address, Bytes, U256};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Balancer Vault address
pub const BALANCER_VAULT: &str = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";

/// Pool type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalancerPoolType {
    WeightedPool,
    StablePool,
    MetaStablePool,
    ComposableStable,
    Linear,
}

/// Balancer pool data
#[derive(Debug, Clone)]
pub struct BalancerPool {
    pub pool_id: [u8; 32],
    pub pool_address: Address,
    pub pool_type: BalancerPoolType,
    pub tokens: Vec<Address>,
    pub balances: Vec<U256>,
    pub weights: Vec<U256>, // For weighted pools, in 1e18
    pub swap_fee: U256,     // In 1e18
    pub amp: U256,          // For stable pools
}

/// Balancer swap kind
#[derive(Debug, Clone, Copy)]
pub enum SwapKind {
    GivenIn,
    GivenOut,
}

/// Single swap params
#[derive(Debug, Clone)]
pub struct SingleSwap {
    pub pool_id: [u8; 32],
    pub kind: SwapKind,
    pub asset_in: Address,
    pub asset_out: Address,
    pub amount: U256,
    pub user_data: Bytes,
}

/// Batch swap step
#[derive(Debug, Clone)]
pub struct BatchSwapStep {
    pub pool_id: [u8; 32],
    pub asset_in_index: usize,
    pub asset_out_index: usize,
    pub amount: U256,
    pub user_data: Bytes,
}

pub struct BalancerIntegration {
    pools: RwLock<HashMap<[u8; 32], BalancerPool>>,
    vault: Address,
}

impl BalancerIntegration {
    pub fn new() -> Self {
        Self {
            pools: RwLock::new(HashMap::new()),
            vault: BALANCER_VAULT.parse().unwrap_or(Address::ZERO),
        }
    }

    pub async fn register_pool(&self, pool: BalancerPool) {
        self.pools.write().await.insert(pool.pool_id, pool);
    }

    /// Calculate output for weighted pool swap
    pub fn calc_out_given_in_weighted(
        balance_in: U256,
        weight_in: U256,
        balance_out: U256,
        weight_out: U256,
        amount_in: U256,
        swap_fee: U256,
    ) -> U256 {
        // Balancer weighted pool formula:
        // out = balance_out * (1 - (balance_in / (balance_in + amount_in * (1 - fee))) ^ (weight_in / weight_out))

        let fee = U256::from(1e18 as u128) - swap_fee;
        let amount_in_with_fee = amount_in * fee / U256::from(1e18 as u128);
        let new_balance_in = balance_in + amount_in_with_fee;

        if new_balance_in == U256::ZERO || weight_out == U256::ZERO {
            return U256::ZERO;
        }

        // Simplified approximation for small trades
        // out  amount_in * (weight_in/weight_out) * (balance_out/balance_in) * (1 - fee)
        let ratio = balance_out * weight_in * amount_in_with_fee / (balance_in * weight_out);
        ratio.min(balance_out * U256::from(99u64) / U256::from(100u64))
    }

    /// Calculate output for stable pool swap
    pub fn calc_out_given_in_stable(
        balances: &[U256],
        amp: U256,
        token_in_idx: usize,
        token_out_idx: usize,
        amount_in: U256,
        swap_fee: U256,
    ) -> U256 {
        if balances.len() < 2 || token_in_idx >= balances.len() || token_out_idx >= balances.len() {
            return U256::ZERO;
        }

        let fee = U256::from(1e18 as u128) - swap_fee;
        let amount_in_with_fee = amount_in * fee / U256::from(1e18 as u128);

        // Simplified stable pool calculation
        // For stable pools, output  input (1:1 for stablecoins) minus fee
        // Real implementation uses Newton-Raphson iteration

        let balance_in = balances[token_in_idx];
        let balance_out = balances[token_out_idx];

        // Use invariant calculation simplified
        let d = Self::calculate_stable_invariant(balances, amp);
        if d == U256::ZERO {
            return U256::ZERO;
        }

        // New balance after swap
        let new_balance_in = balance_in + amount_in_with_fee;
        let new_balance_out =
            Self::get_y(balances, amp, token_in_idx, token_out_idx, new_balance_in);

        balance_out.saturating_sub(new_balance_out)
    }

    /// Calculate stable pool invariant D
    fn calculate_stable_invariant(balances: &[U256], _amp: U256) -> U256 {
        let n = balances.len();
        if n == 0 {
            return U256::ZERO;
        }

        let sum: U256 = balances.iter().copied().sum();
        if sum == U256::ZERO {
            return U256::ZERO;
        }

        // Simplified - real uses Newton iteration
        // D  n * (product of balances)^(1/n) for stable pools
        sum
    }

    /// Get Y balance using invariant
    fn get_y(balances: &[U256], _amp: U256, _i: usize, j: usize, _new_balance_i: U256) -> U256 {
        // Simplified - returns approximate new balance
        balances[j] * U256::from(99u64) / U256::from(100u64)
    }

    /// Encode single swap for Balancer Vault
    pub fn encode_single_swap(
        swap: &SingleSwap,
        funds_sender: Address,
        funds_recipient: Address,
        limit: U256,
        deadline: U256,
    ) -> Bytes {
        // SingleSwap struct encoding
        // swap(SingleSwap, FundManagement, limit, deadline)
        // Function selector: 0x52bbbe29

        let mut data = Vec::with_capacity(512);
        data.extend_from_slice(&[0x52, 0xbb, 0xbe, 0x29]); // selector

        // Simplified - real encoding is complex
        data.extend_from_slice(&swap.pool_id);
        data.extend_from_slice(swap.asset_in.as_slice());
        data.extend_from_slice(swap.asset_out.as_slice());
        data.extend_from_slice(&swap.amount.to_be_bytes::<32>());
        data.extend_from_slice(funds_sender.as_slice());
        data.extend_from_slice(funds_recipient.as_slice());
        data.extend_from_slice(&limit.to_be_bytes::<32>());
        data.extend_from_slice(&deadline.to_be_bytes::<32>());

        Bytes::from(data)
    }

    /// Encode batch swap
    pub fn encode_batch_swap(
        kind: SwapKind,
        swaps: &[BatchSwapStep],
        assets: &[Address],
        funds_sender: Address,
        funds_recipient: Address,
        limits: &[U256],
        deadline: U256,
    ) -> Bytes {
        // batchSwap(SwapKind, BatchSwapStep[], assets[], FundManagement, limits[], deadline)
        // Function selector: 0x945bcec9

        let mut data = Vec::with_capacity(1024);
        data.extend_from_slice(&[0x94, 0x5b, 0xce, 0xc9]); // selector

        // Kind
        let kind_val: u8 = match kind {
            SwapKind::GivenIn => 0,
            SwapKind::GivenOut => 1,
        };
        data.push(kind_val);

        // Simplified encoding
        for swap in swaps {
            data.extend_from_slice(&swap.pool_id);
        }
        for asset in assets {
            data.extend_from_slice(asset.as_slice());
        }
        data.extend_from_slice(funds_sender.as_slice());
        data.extend_from_slice(funds_recipient.as_slice());
        for limit in limits {
            data.extend_from_slice(&limit.to_be_bytes::<32>());
        }
        data.extend_from_slice(&deadline.to_be_bytes::<32>());

        Bytes::from(data)
    }

    /// Find best path through Balancer pools
    pub async fn find_best_path(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Option<(Vec<[u8; 32]>, U256)> {
        let pools = self.pools.read().await;

        // Direct swap
        for (pool_id, pool) in pools.iter() {
            let in_idx = pool.tokens.iter().position(|t| *t == token_in);
            let out_idx = pool.tokens.iter().position(|t| *t == token_out);

            if let (Some(i), Some(o)) = (in_idx, out_idx) {
                let out = match pool.pool_type {
                    BalancerPoolType::WeightedPool => Self::calc_out_given_in_weighted(
                        pool.balances[i],
                        pool.weights[i],
                        pool.balances[o],
                        pool.weights[o],
                        amount_in,
                        pool.swap_fee,
                    ),
                    _ => Self::calc_out_given_in_stable(
                        &pool.balances,
                        pool.amp,
                        i,
                        o,
                        amount_in,
                        pool.swap_fee,
                    ),
                };

                if out > U256::ZERO {
                    return Some((vec![*pool_id], out));
                }
            }
        }

        None
    }

    pub fn vault_address(&self) -> Address {
        self.vault
    }

    pub async fn pool_count(&self) -> usize {
        self.pools.read().await.len()
    }
}

impl Default for BalancerIntegration {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedBalancerIntegration = Arc<BalancerIntegration>;

pub fn create_balancer_integration() -> SharedBalancerIntegration {
    Arc::new(BalancerIntegration::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_weighted_pool_math() {
        let out = BalancerIntegration::calc_out_given_in_weighted(
            U256::from(100_000_000_000_000_000_000u128), // 100 tokens
            U256::from(500_000_000_000_000_000u128),     // 50% weight
            U256::from(100_000_000_000_000_000_000u128), // 100 tokens
            U256::from(500_000_000_000_000_000u128),     // 50% weight
            U256::from(1_000_000_000_000_000_000u128),   // 1 token in
            U256::from(3_000_000_000_000_000u128),       // 0.3% fee
        );
        assert!(out > U256::ZERO);
    }

    #[tokio::test]
    async fn test_balancer_integration() {
        let balancer = BalancerIntegration::new();
        assert_eq!(balancer.pool_count().await, 0);
    }
}
