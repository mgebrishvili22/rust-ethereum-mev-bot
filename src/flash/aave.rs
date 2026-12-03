use alloy::primitives::{address, Address, U256};
use alloy::providers::Provider;
use alloy::sol;
use alloy::transports::Transport;

/// Aave V3 Pool Address (Mainnet)
pub const AAVE_V3_POOL: Address = address!("87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2");

/// Aave V2 Pool Address (Mainnet) - Used by competitor
pub const AAVE_V2_POOL: Address = address!("7d2768dE32b0b80b7a3454c06BdAc94A69DDc7A9");

/// Aave Collector V2 (seen in competitor txs)
pub const AAVE_COLLECTOR_V2: Address = address!("464C71f6c2F760DdA6093dCB91C24c39e5d6e18c");

sol! {
    /// IPool interface for Aave V3
    #[sol(rpc)]
    interface IPool {
        /// Flash loan for single asset
        function flashLoanSimple(
            address receiverAddress,
            address asset,
            uint256 amount,
            bytes calldata params,
            uint16 referralCode
        ) external;

        /// Flash loan for multiple assets
        function flashLoan(
            address receiverAddress,
            address[] calldata assets,
            uint256[] calldata amounts,
            uint256[] calldata interestRateModes,
            address onBehalfOf,
            bytes calldata params,
            uint16 referralCode
        ) external;

        /// Get reserve data
        function getReserveData(address asset)
            external
            view
            returns (
                uint256 configuration,
                uint128 liquidityIndex,
                uint128 currentLiquidityRate,
                uint128 variableBorrowIndex,
                uint128 currentVariableBorrowRate,
                uint128 currentStableBorrowRate,
                uint40 lastUpdateTimestamp,
                uint16 id,
                address aTokenAddress,
                address stableDebtTokenAddress,
                address variableDebtTokenAddress,
                address interestRateStrategyAddress,
                uint128 accruedToTreasury,
                uint128 unbacked,
                uint128 isolationModeTotalDebt
            );
    }

    /// IFlashLoanReceiver interface
    interface IFlashLoanReceiver {
        function executeOperation(
            address[] calldata assets,
            uint256[] calldata amounts,
            uint256[] calldata premiums,
            address initiator,
            bytes calldata params
        ) external returns (bool);
    }
}

#[derive(Debug, Clone)]
pub struct FlashLoanParams {
    pub token: Address,
    pub amount: U256,
    pub premium: U256, // 0.05% on V3, 0.09% on V2
    pub callback_data: Vec<u8>,
}

pub struct AaveFlashLoan<T, P> {
    pool: IPool::IPoolInstance<T, P>,
    version: AaveVersion,
}

#[derive(Debug, Clone, Copy)]
pub enum AaveVersion {
    V2,
    V3,
}

impl<T, P> AaveFlashLoan<T, P>
where
    T: Transport + Clone,
    P: Provider<T> + Clone,
{
    pub fn new_v3(provider: P) -> Self {
        let pool = IPool::new(AAVE_V3_POOL, provider);
        Self {
            pool,
            version: AaveVersion::V3,
        }
    }

    pub fn new_v2(provider: P) -> Self {
        let pool = IPool::new(AAVE_V2_POOL, provider);
        Self {
            pool,
            version: AaveVersion::V2,
        }
    }

    /// Calculate flash loan premium
    /// V3: 0.05% (5 bps)
    /// V2: 0.09% (9 bps)
    pub fn calculate_premium(&self, amount: U256) -> U256 {
        match self.version {
            AaveVersion::V3 => amount * U256::from(5) / U256::from(10000), // 0.05%
            AaveVersion::V2 => amount * U256::from(9) / U256::from(10000), // 0.09%
        }
    }

    /// Check if flash loan is profitable after premium
    pub fn is_profitable(&self, amount: U256, expected_profit: U256) -> bool {
        let premium = self.calculate_premium(amount);
        expected_profit > premium
    }

    /// Build flash loan calldata for simple single-asset flash loan
    pub fn build_simple_flash_loan_calldata(
        &self,
        receiver: Address,
        asset: Address,
        amount: U256,
        params: &[u8],
    ) -> Vec<u8> {
        // flashLoanSimple(address,address,uint256,bytes,uint16)
        // Selector: 0x42b0b77c
        let mut calldata = Vec::with_capacity(4 + 32 * 6);

        // Function selector
        calldata.extend_from_slice(&[0x42, 0xb0, 0xb7, 0x7c]);

        // receiver address (padded to 32 bytes)
        calldata.extend_from_slice(&[0u8; 12]);
        calldata.extend_from_slice(receiver.as_slice());

        // asset address
        calldata.extend_from_slice(&[0u8; 12]);
        calldata.extend_from_slice(asset.as_slice());

        // amount (32 bytes)
        let amount_bytes: [u8; 32] = amount.to_be_bytes();
        calldata.extend_from_slice(&amount_bytes);

        // params offset (pointing to params data)
        let params_offset = U256::from(160); // 5 * 32 bytes for fixed params
        let offset_bytes: [u8; 32] = params_offset.to_be_bytes();
        calldata.extend_from_slice(&offset_bytes);

        // referralCode
        calldata.extend_from_slice(&[0u8; 32]);

        // params length
        let params_len = U256::from(params.len());
        let len_bytes: [u8; 32] = params_len.to_be_bytes();
        calldata.extend_from_slice(&len_bytes);

        // params data (padded to 32 bytes)
        calldata.extend_from_slice(params);
        let padding = (32 - (params.len() % 32)) % 32;
        calldata.extend_from_slice(&vec![0u8; padding]);

        calldata
    }

    /// Get pool address based on version
    pub fn pool_address(&self) -> Address {
        match self.version {
            AaveVersion::V2 => AAVE_V2_POOL,
            AaveVersion::V3 => AAVE_V3_POOL,
        }
    }
}

/// Flash loan arbitrage executor
///
/// კონკურენტის სტრატეგია:
/// 1. Flash Loan 100 WETH from Aave
/// 2. Swap WETH -> TOKEN on cheaper DEX
/// 3. Swap TOKEN -> WETH on expensive DEX  
/// 4. Repay flash loan + 0.05% fee
/// 5. Keep profit
#[derive(Debug, Clone)]
pub struct FlashArbParams {
    pub borrow_token: Address,
    pub borrow_amount: U256,
    pub swap_path: Vec<Address>, // Pool addresses in order
    pub min_profit: U256,        // Minimum acceptable profit
}

/// Calculate profit after flash loan fee
pub fn calculate_flash_arb_profit(
    borrow_amount: U256,
    final_amount: U256,
    aave_version: AaveVersion,
) -> Option<U256> {
    let premium_bps = match aave_version {
        AaveVersion::V2 => 9,
        AaveVersion::V3 => 5,
    };

    let premium = borrow_amount * U256::from(premium_bps) / U256::from(10000);
    let repay_amount = borrow_amount + premium;

    if final_amount > repay_amount {
        Some(final_amount - repay_amount)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_premium_calculation() {
        let amount = U256::from(1_000_000_000_000_000_000u128); // 1 ETH

        // V3: 0.05% = 500000000000000 wei
        let premium_v3 = amount * U256::from(5) / U256::from(10000);
        assert_eq!(premium_v3, U256::from(500_000_000_000_000u128));

        // V2: 0.09% = 900000000000000 wei
        let premium_v2 = amount * U256::from(9) / U256::from(10000);
        assert_eq!(premium_v2, U256::from(900_000_000_000_000u128));
    }

    #[test]
    fn test_flash_arb_profit() {
        let borrow = U256::from(100_000_000_000_000_000_000u128); // 100 ETH
        let final_amount = U256::from(100_100_000_000_000_000_000u128); // 100.1 ETH

        let profit = calculate_flash_arb_profit(borrow, final_amount, AaveVersion::V3);

        // Profit = 100.1 - 100 - 0.05 = 0.05 ETH = 50000000000000000
        assert!(profit.is_some());
        let p = profit.unwrap();
        assert!(p > U256::ZERO);
    }
}
