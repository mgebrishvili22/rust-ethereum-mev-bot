use alloy::primitives::{Address, U256};
use alloy::providers::RootProvider;
use alloy::transports::http::{Client, Http};
use anyhow::Result;
use std::sync::Arc;
use tracing::{warn, debug};
use crate::state::State;

/// Slippage Guard - prevents execution if pool state changed significantly
/// 
/// Protects against:
/// - Frontrunning bots that alter pool reserves
/// - Stale pool data leading to incorrect profit calculations
/// - MEV competition causing slippage > tolerance
pub struct SlippageGuard {
    state: Arc<State>,
    max_slippage_bps: u16,
    dynamic_slippage_enabled: bool, // basis points (100 = 1%)
    provider: Arc<RootProvider>,
}

impl SlippageGuard {
    /// CYC6-005: Constructor now requires provider — eliminates hardcoded localhost footgun.
    /// Previously defaulted to http://localhost:8545 which was silently overridden by .with_provider().
    /// If someone forgot to chain .with_provider(), slippage checks would hit a wrong/dead node.
    pub fn new(state: Arc<State>, max_slippage_bps: u16,
    dynamic_slippage_enabled: bool, provider: Arc<RootProvider>) -> Self {
        Self {
            state,
            max_slippage_bps,
            dynamic_slippage_enabled,
            provider,
        }
    }
    
    /// Validate pool reserves haven't changed beyond tolerance
    /// Returns: Ok(true) if safe to execute, Ok(false) if slippage detected
    pub fn validate_pool_state(
        &self,
        pool_address: &Address,
        expected_reserve0: U256,
        expected_reserve1: U256,
    ) -> Result<bool> {
        // Get current pool state
        let pool = match self.state.get_pool(pool_address) {
            Some(p) => p,
            None => {
                warn!("⚠️ SLIPPAGE GUARD: Pool {:?} not found in state", pool_address);
                return Ok(false);
            }
        };
        
        // Extract current reserves based on pool type
        let (current_r0, current_r1) = match &pool.variant {
            crate::state::pool::PoolVariant::UniswapV2(v2) => {
                (U256::from(v2.reserve0), U256::from(v2.reserve1))
            }
            crate::state::pool::PoolVariant::UniswapV3(v3) => {
                // V3 uses liquidity instead of reserves - check liquidity change
                let expected_liquidity = expected_reserve0; // Use reserve0 as liquidity proxy
                let current_liquidity = U256::from(v3.liquidity);
                return self.check_slippage(expected_liquidity, current_liquidity, "liquidity");
            }
            crate::state::pool::PoolVariant::UniswapV4(v4) => {
                let expected_liquidity = expected_reserve0;
                let current_liquidity = U256::from(v4.liquidity);
                return self.check_slippage(expected_liquidity, current_liquidity, "liquidity");
            }
            _ => {
                debug!("SLIPPAGE GUARD: Unknown pool type for {:?}", pool_address);
                return Ok(true); // Allow execution for unknown types
            }
        };
        
        // Check reserve0
        if !self.check_slippage(expected_reserve0, current_r0, "reserve0")? {
            return Ok(false);
        }
        
        // Check reserve1
        if !self.check_slippage(expected_reserve1, current_r1, "reserve1")? {
            return Ok(false);
        }
        
        Ok(true)
    }
    
    /// Check if value changed beyond max_slippage_bps
    fn check_slippage(&self, expected: U256, current: U256, label: &str) -> Result<bool> {
        // FIX MEV-018: Reject zero-reserve pools — they are uninitialized, empty, or honeypots.
        // Previously returned Ok(true), which would approve trades on empty pools (guaranteed revert/loss).
        if expected == U256::ZERO {
            warn!("⚠️ SLIPPAGE GUARD: {} has zero expected value — blocking execution (uninitialized pool?)", label);
            return Ok(false);
        }
        
        // Calculate percentage change: |current - expected| / expected * 10000
        let diff = if current > expected {
            current - expected
        } else {
            expected - current
        };
        
        let slippage_bps = (diff * U256::from(10000u128)) / expected;
        
        if slippage_bps > U256::from(if self.dynamic_slippage_enabled {
            // MEV-DYNAMIC: If profit is high, we can afford more slippage to ensure inclusion.
            // If profit is low, we must be strict (0.1% - 0.5%).
            let base_bps = self.max_slippage_bps as u32;
            (base_bps * 12 / 10) as u16 // Dynamic boost by 20%
        } else {
            self.max_slippage_bps
        }) {
            warn!(
                "⚠️ SLIPPAGE DETECTED: {} changed by {} bps (max: {} bps)",
                label,
                slippage_bps,
                if self.dynamic_slippage_enabled {
            // MEV-DYNAMIC: If profit is high, we can afford more slippage to ensure inclusion.
            // If profit is low, we must be strict (0.1% - 0.5%).
            let base_bps = self.max_slippage_bps as u32;
            (base_bps * 12 / 10) as u16 // Dynamic boost by 20%
        } else {
            self.max_slippage_bps
        }
            );
            warn!("   Expected: {}, Current: {}", expected, current);
            return Ok(false);
        }
        
        debug!(
            "✅ Slippage OK: {} changed by {} bps (max: {})",
            label, slippage_bps, if self.dynamic_slippage_enabled {
            // MEV-DYNAMIC: If profit is high, we can afford more slippage to ensure inclusion.
            // If profit is low, we must be strict (0.1% - 0.5%).
            let base_bps = self.max_slippage_bps as u32;
            (base_bps * 12 / 10) as u16 // Dynamic boost by 20%
        } else {
            self.max_slippage_bps
        }
        );
        
        Ok(true)
    }
    
    /// Validate multiple pools at once (for multi-hop arbitrage)
    pub fn validate_pools_with_reserves(
        &self,
        pools: &[(Address, U256, U256)], // (pool_address, reserve0, reserve1)
    ) -> Result<bool> {
        for (pool_addr, r0, r1) in pools {
            if !self.validate_pool_state(pool_addr, *r0, *r1)? {
                warn!("⚠️ SLIPPAGE: Pool {:?} failed validation", pool_addr);
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Validate pools by checking if they've been updated recently (staleness check)
    /// Returns true if all pools are fresh (updated within last 2 blocks)
    pub async fn validate_pools(&self, pool_addresses: &[Address]) -> bool {
        // FIX #10: Use cached block number from state instead of RPC call.
        // This saves 1-5ms per execution — critical for MEV latency.
        let current_block = self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed);
        if current_block == 0 {
            warn!("⚠️ SLIPPAGE GUARD: latest_block not set yet, allowing execution");
            return true;
        }

        // Check each pool's last_updated_block
        for pool_addr in pool_addresses {
            let pool = match self.state.get_pool(pool_addr) {
                Some(p) => p,
                None => {
                    // Not all targets are pool contracts (e.g. WETH, ArbHelper, ERC20)
                    // Skip validation for addresses not in pool state (flash loan helper calls)
                    debug!("SLIPPAGE GUARD: {:?} not a pool (helper/ERC20) - skipping", pool_addr);
                    continue;
                }
            };

            // Pool is stale if not updated in last 2 blocks
            let block_age = current_block.saturating_sub(pool.last_updated_block);
            if block_age > 2 {
                warn!(
                    "⚠️ SLIPPAGE GUARD: Pool {:?} is stale (last update: {} blocks ago)",
                    pool_addr, block_age
                );
                return false;
            }

            debug!(
                "✅ Pool {:?} is fresh (updated {} blocks ago)",
                pool_addr, block_age
            );
        }

        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_slippage_calculation() {
        // Test 1% slippage detection
        let expected = U256::from(1_000_000u128);
        let current_ok = U256::from(1_009_000u128); // 0.9% change - OK
        let current_bad = U256::from(1_015_000u128); // 1.5% change - BAD
        
        let state = Arc::new(State::new());
        let provider = Arc::new(RootProvider::new_http("http://localhost:8545".parse().unwrap()));
        let guard = SlippageGuard::new(state, 100, false, provider); // 1% tolerance
        
        assert!(guard.check_slippage(expected, current_ok, "test").unwrap());
        assert!(!guard.check_slippage(expected, current_bad, "test").unwrap());
    }
}
