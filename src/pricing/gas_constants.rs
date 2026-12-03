use alloy::primitives::U256;

// Centralized Gas Constants for MEV Operations
// All gas estimates should reference these constants for consistency

/// Gas costs for different swap types
pub mod swap_gas {
    /// Uniswap V2 style swap (UniV2, Sushi, Pancake)
    pub const V2_SWAP: u64 = 150_000;

    /// Uniswap V3 swap (more complex tick math)
    pub const V3_SWAP: u64 = 200_000;

    /// Uniswap V4 swap (hooks overhead)
    pub const V4_SWAP: u64 = 250_000;

    /// Curve StableSwap
    pub const CURVE_SWAP: u64 = 300_000;

    /// Balancer weighted pool
    pub const BALANCER_SWAP: u64 = 200_000;

    /// FluidDex swap
    pub const FLUIDDEX_SWAP: u64 = 180_000;
}

/// Gas costs for token operations
pub mod token_gas {
    /// ERC20 transfer
    pub const TRANSFER: u64 = 65_000;

    /// ERC20 approve
    pub const APPROVE: u64 = 46_000;

    /// WETH deposit
    pub const WETH_DEPOSIT: u64 = 30_000;

    /// WETH withdraw
    pub const WETH_WITHDRAW: u64 = 35_000;
}

/// Gas costs for flash loans
pub mod flashloan_gas {
    /// Balancer flash loan (0% fee)
    pub const BALANCER: u64 = 100_000;

    /// Aave V3 flash loan
    pub const AAVE_V3: u64 = 150_000;

    /// Aave V2 flash loan
    pub const AAVE_V2: u64 = 200_000;
}

/// Gas costs for MEV contract operations
pub mod contract_gas {
    /// Base cost for executeUltra call
    pub const EXECUTE_ULTRA_BASE: u64 = 50_000;

    /// Per-call overhead in executeUltra
    pub const PER_CALL_OVERHEAD: u64 = 10_000;

    /// Sandwich attack (frontrun + backrun)
    pub const SANDWICH_TOTAL: u64 = 500_000;
}

/// Transaction base costs
pub mod tx_gas {
    /// Base transaction cost
    pub const BASE: u64 = 21_000;

    /// Per byte of calldata (non-zero)
    pub const CALLDATA_NONZERO: u64 = 16;

    /// Per byte of calldata (zero)
    pub const CALLDATA_ZERO: u64 = 4;
}

/// Safety margins
pub mod safety {
    /// Buffer percentage for gas estimation (20%)
    pub const GAS_BUFFER_PERCENT: u64 = 20;

    /// Minimum gas limit for any MEV tx
    pub const MIN_GAS_LIMIT: u64 = 100_000;

    /// Maximum gas limit (block gas limit consideration)
    pub const MAX_GAS_LIMIT: u64 = 3_000_000;
}

/// Calculate total gas for a multi-hop arbitrage
pub fn estimate_arb_gas(_num_hops: usize, dex_types: &[&str]) -> u64 {
    let mut total = contract_gas::EXECUTE_ULTRA_BASE;

    for (i, dex) in dex_types.iter().enumerate() {
        total += contract_gas::PER_CALL_OVERHEAD;
        total += match *dex {
            "v2" | "sushi" | "pancake" => swap_gas::V2_SWAP,
            "v3" => swap_gas::V3_SWAP,
            "v4" => swap_gas::V4_SWAP,
            "curve" => swap_gas::CURVE_SWAP,
            "balancer" => swap_gas::BALANCER_SWAP,
            _ => swap_gas::V2_SWAP, // Default to V2
        };

        // Add transfer if not last hop
        if i < dex_types.len() - 1 {
            total += token_gas::TRANSFER;
        }
    }

    // Add safety buffer
    total * (100 + safety::GAS_BUFFER_PERCENT) / 100
}

/// Convert gas to U256 for calculations
pub fn gas_to_u256(gas: u64) -> U256 {
    U256::from(gas)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_estimate_arb_gas() {
        // 3-hop V2 arb
        let gas = estimate_arb_gas(3, &["v2", "v2", "v2"]);
        assert!(gas > 500_000);
        assert!(gas < 1_000_000);
    }

    #[test]
    fn test_v3_higher_than_v2() {
        assert!(swap_gas::V3_SWAP > swap_gas::V2_SWAP);
    }
}
