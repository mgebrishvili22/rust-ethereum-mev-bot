use alloy::primitives::{Address, Bytes, U256};
use alloy::sol;
use alloy::sol_types::SolCall;
use anyhow::Result;

/// Encoder for MevBotUltra.sol contract calls
/// CRITICAL: These selectors MUST match the deployed contract exactly!
pub struct UltraContractEncoder;

/// FIX #19: Encoding errors for proper error handling
#[derive(Debug)]
pub enum EncodingError {
    ArrayLengthMismatch { targets: usize, payloads: usize, values: usize },
    TooManyCalls { count: usize, max: usize },
    PayloadTooLarge { index: usize, size: usize, max: usize },
    EmptyTargets,
}

impl std::fmt::Display for EncodingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ArrayLengthMismatch { targets, payloads, values } => 
                write!(f, "Array length mismatch: targets={}, payloads={}, values={}", targets, payloads, values),
            Self::TooManyCalls { count, max } => 
                write!(f, "Too many calls: {} (max {})", count, max),
            Self::PayloadTooLarge { index, size, max } => 
                write!(f, "Payload {} too large: {} bytes (max {})", index, size, max),
            Self::EmptyTargets => 
                write!(f, "Cannot encode empty targets array"),
        }
    }
}

impl std::error::Error for EncodingError {}

impl UltraContractEncoder {
    pub fn encode_erc20_approve(_token: Address, spender: Address, amount: U256) -> Bytes {
        sol! {
            function approve(address spender, uint256 amount) external returns (bool);
        }
        let call = approveCall { spender, amount };
        Bytes::from(call.abi_encode())
    }
    /// Encode executeUltra() call
    ///
    /// Function signature:
    /// ```solidity
    /// function executeUltra(
    ///     bytes calldata packedCalls,
    ///     uint256 minProfit,
    ///     uint8 bribePercentage
    /// ) external payable onlyOwner
    /// ```
    pub fn encode_execute_ultra(
        packed_calls: Bytes,
        min_profit: U256,
        bribe_percentage: u8,
    ) -> Bytes {
        sol! {
            function executeUltra(
                bytes calldata packedCalls,
                uint256 minProfit,
                uint8 bribePercentage
            ) external payable;
        }

        let call = executeUltraCall {
            packedCalls: packed_calls,
            minProfit: min_profit,
            bribePercentage: bribe_percentage,
        };

        Bytes::from(call.abi_encode())
    }

    /// FIX #19: Build packed calldata with proper error handling
    ///
    /// Format: [numCalls(1)][target(20)][value(32)][payloadLen(2)][payload]...
    pub fn build_packed_calldata_safe(
        targets: Vec<Address>,
        payloads: Vec<Bytes>,
        values: Vec<U256>,
    ) -> Result<Bytes, EncodingError> {
        // FIX #19: Validate inputs and return meaningful errors
        if targets.is_empty() {
            return Err(EncodingError::EmptyTargets);
        }
        if targets.len() != payloads.len() || targets.len() != values.len() {
            return Err(EncodingError::ArrayLengthMismatch {
                targets: targets.len(),
                payloads: payloads.len(),
                values: values.len(),
            });
        }
        if targets.len() > 255 {
            return Err(EncodingError::TooManyCalls {
                count: targets.len(),
                max: 255,
            });
        }

        // Pre-allocate to avoid reallocations in hot path
        let estimated_size = 1 + targets.len() * (20 + 32 + 4);
        let mut packed = Vec::with_capacity(estimated_size);

        // Number of calls (1 byte)
        packed.push(targets.len() as u8);

        // Each call
        for i in 0..targets.len() {
            // Target address (20 bytes)
            packed.extend_from_slice(targets[i].as_slice());

            // Value (32 bytes)
            let value_bytes = values[i].to_be_bytes::<32>();
            packed.extend_from_slice(&value_bytes);

            // Payload length (2 bytes, big-endian uint16)
            let payload_len = payloads[i].len();
            if payload_len > 65535 {
                return Err(EncodingError::PayloadTooLarge {
                    index: i,
                    size: payload_len,
                    max: 65535,
                });
            }
            packed.push((payload_len >> 8) as u8);
            packed.push((payload_len & 0xFF) as u8);

            // Payload
            packed.extend_from_slice(&payloads[i]);
        }

        Ok(Bytes::from(packed))
    }

    /// Legacy method that panics on error (for backwards compatibility)
    /// DEPRECATED: Use build_packed_calldata_safe instead
    pub fn build_packed_calldata(
        targets: Vec<Address>,
        payloads: Vec<Bytes>,
        values: Vec<U256>,
    ) -> Bytes {
        match Self::build_packed_calldata_safe(targets, payloads, values) {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::error!("Failed to build packed calldata: {}", e);
                Bytes::new() // Return empty for backwards compatibility
            }
        }
    }

    /// Encode a single ERC20 transfer
    pub fn encode_erc20_transfer(to: Address, amount: U256) -> Bytes {
        sol! {
            function transfer(address to, uint256 amount) external returns (bool);
        }

        let call = transferCall { to, amount };
        Bytes::from(call.abi_encode())
    }

    /// Encode Uniswap V2 swap
    pub fn encode_uniswap_v2_swap(
        amount0_out: U256,
        amount1_out: U256,
        to: Address,
        data: Bytes,
    ) -> Bytes {
        sol! {
            function swap(
                uint256 amount0Out,
                uint256 amount1Out,
                address to,
                bytes calldata data
            ) external;
        }

        let call = swapCall {
            amount0Out: amount0_out,
            amount1Out: amount1_out,
            to,
            data,
        };
        Bytes::from(call.abi_encode())
    }
    /// V2 NEW: Encode executeV4() call - for routes containing V4 pools
    ///
    /// Function signature:
    /// ```solidity
    /// function executeV4(
    ///     bytes calldata v4CallbackData,
    ///     uint256 minProfit,
    ///     uint8 bribePercentage
    /// ) external payable onlyOwner
    /// ```
    pub fn encode_execute_v4(
        v4_callback_data: Bytes,
        min_profit: U256,
        bribe_percentage: u8,
    ) -> Bytes {
        sol! {
            function executeV4(
                bytes calldata v4CallbackData,
                uint256 minProfit,
                uint8 bribePercentage
            ) external payable;
        }

        let call = executeV4Call {
            v4CallbackData: v4_callback_data,
            minProfit: min_profit,
            bribePercentage: bribe_percentage,
        };

        Bytes::from(call.abi_encode())
    }

    /// Encode the WETH free-flash entrypoint, which requires A2 accounting calldata.
    pub fn encode_execute_v4_freeflash(
        v4_callback_data: Bytes,
        min_profit: U256,
        bribe_percentage: u8,
    ) -> Bytes {
        sol! {
            function executeV4FreeFlash(
                bytes calldata v4CallbackData,
                uint256 minProfit,
                uint8 bribePercentage
            ) external payable;
        }

        let call = executeV4FreeFlashCall {
            v4CallbackData: v4_callback_data,
            minProfit: min_profit,
            bribePercentage: bribe_percentage,
        };
        Bytes::from(call.abi_encode())
    }

    /// V2 NEW: Encode executeLiquidation() call - for Aave V3 liquidations
    pub fn encode_execute_liquidation(
        collateral_asset: Address,
        debt_asset: Address,
        user: Address,
        debt_to_cover: U256,
        receive_a_token: bool,
        post_liquidation_calls: Bytes,
        min_profit: U256,
        bribe_percentage: u8,
    ) -> Bytes {
        sol! {
            function executeLiquidation(
                address collateralAsset,
                address debtAsset,
                address user,
                uint256 debtToCover,
                bool receiveAToken,
                bytes calldata postLiquidationCalls,
                uint256 minProfit,
                uint8 bribePercentage
            ) external payable;
        }

        let call = executeLiquidationCall {
            collateralAsset: collateral_asset,
            debtAsset: debt_asset,
            user,
            debtToCover: debt_to_cover,
            receiveAToken: receive_a_token,
            postLiquidationCalls: post_liquidation_calls,
            minProfit: min_profit,
            bribePercentage: bribe_percentage,
        };

        Bytes::from(call.abi_encode())
    }


    /// Encode flash loan request (Balancer)
    pub fn encode_balancer_flash_loan(
        tokens: Vec<Address>,
        amounts: Vec<U256>,
        user_data: Bytes,
    ) -> Bytes {
        sol! {
            function flashLoan(
                address recipient,
                address[] calldata tokens,
                uint256[] calldata amounts,
                bytes calldata userData
            ) external;
        }

        let call = flashLoanCall {
            recipient: Address::ZERO, // Will be replaced by contract
            tokens,
            amounts,
            userData: user_data,
        };
        Bytes::from(call.abi_encode())
    }
}
