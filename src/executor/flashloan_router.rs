use alloy::primitives::{address, Address, U256};
use alloy::sol_types::SolCall;
use std::fmt;
use tracing::{debug, info};

use crate::types::Opportunity;

// ============================================================================
// Token Addresses
// ============================================================================

// Flash Loan Supported Tokens (2026 Expanded)
pub const AAVE_GHO: Address =
    alloy::primitives::address!("40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f");
pub const AETHLIDO_GHO: Address =
    alloy::primitives::address!("7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0"); // stETH
pub const FRAX: Address = alloy::primitives::address!("853d955aCEf822Db058eb8505911ED77F175b99e");
pub const SDAI: Address = alloy::primitives::address!("83F20F44975D03b1b09e64809B757c47f942BEeA");

pub const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
pub const USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
pub const USDT: Address = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
pub const DAI: Address = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
pub const WBTC: Address = address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");

/// Identifies which flash loan provider to use when building calldata.
/// Maps 1:1 to a request* entry function on MevBotOmniV2.sol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashKind {
    Balancer,
    Aave,
    Spark,
    Maker,
    Morpho,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackedUserDataError {
    LengthMismatch {
        targets: usize,
        payloads: usize,
        values: usize,
    },
    TooManyCalls(usize),
    PayloadTooLarge { index: usize, length: usize },
    EmptyAccountingTokenPath,
    TooManyAccountingTokens(usize),
    BorrowTokenMissing(Address),
}

impl fmt::Display for PackedUserDataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LengthMismatch { targets, payloads, values } => write!(
                f,
                "packed calldata vector length mismatch: targets={targets} payloads={payloads} values={values}"
            ),
            Self::TooManyCalls(count) => write!(f, "packed calldata has {count} calls; maximum is 255"),
            Self::PayloadTooLarge { index, length } => write!(
                f,
                "packed calldata payload {index} has {length} bytes; maximum is {}",
                u16::MAX
            ),
            Self::EmptyAccountingTokenPath => {
                write!(f, "V2 accounting token path is empty")
            }
            Self::TooManyAccountingTokens(count) => write!(
                f,
                "V2 accounting token path has {count} unique tokens; maximum is 16"
            ),
            Self::BorrowTokenMissing(token) => write!(
                f,
                "V2 accounting token path does not include flash borrow token {token:#x}"
            ),
        }
    }
}

impl std::error::Error for PackedUserDataError {}

impl FlashKind {
    pub fn try_from_provider_name(name: &str) -> Option<Self> {
        match name {
            "Balancer" => Some(FlashKind::Balancer),
            "Spark" => Some(FlashKind::Spark),
            "Maker" => Some(FlashKind::Maker),
            "Morpho" | "MorphoBlue" => Some(FlashKind::Morpho),
            s if s.contains("Aave") => Some(FlashKind::Aave),
            _ => None,
        }
    }

    /// Parse from the human-readable provider name set by `flash_loan_arb.rs`.
    /// Legacy fallback; submission paths should use `try_from_provider_name`.
    pub fn from_provider_name(name: &str) -> Self {
        Self::try_from_provider_name(name).unwrap_or(FlashKind::Balancer)
    }

    /// The V1 deployment exposes only Balancer and Aave entry points. Reject
    /// the other providers at the executor boundary instead of silently routing
    /// their calldata through Balancer.
    pub fn supported_by_v1(self) -> bool {
        matches!(self, FlashKind::Balancer | FlashKind::Aave)
    }
}

/// Flash Loan Router - Intelligently selects optimal token for flash borrowing
#[derive(Debug, Clone)]
pub struct FlashLoanRouter;

impl FlashLoanRouter {
    const ACCOUNTED_PACKED_CALLS_VERSION: u8 = 0xA2;
    const MAX_ACCOUNTING_TOKENS: usize = 16;

    fn deduplicate_accounting_tokens(
        token_path: &[Address],
        borrow_token: Address,
    ) -> Result<Vec<Address>, PackedUserDataError> {
        if token_path.is_empty() {
            return Err(PackedUserDataError::EmptyAccountingTokenPath);
        }

        let mut seen = std::collections::HashSet::with_capacity(
            token_path.len().min(Self::MAX_ACCOUNTING_TOKENS + 1),
        );
        let mut tokens = Vec::with_capacity(Self::MAX_ACCOUNTING_TOKENS);
        for token in token_path {
            if seen.insert(*token) {
                tokens.push(*token);
                if tokens.len() > Self::MAX_ACCOUNTING_TOKENS {
                    return Err(PackedUserDataError::TooManyAccountingTokens(tokens.len()));
                }
            }
        }

        if !seen.contains(&borrow_token) {
            return Err(PackedUserDataError::BorrowTokenMissing(borrow_token));
        }
        Ok(tokens)
    }

    pub(crate) fn build_v2_accounted_packed_userdata(
        token_path: &[Address],
        borrow_token: Address,
        targets: &[Address],
        payloads: &[Vec<u8>],
        values: &[U256],
    ) -> Result<Vec<u8>, PackedUserDataError> {
        let accounting_tokens = Self::deduplicate_accounting_tokens(token_path, borrow_token)?;
        let packed_calls = Self::build_packed_userdata(targets, payloads, values)?;
        let mut data = Vec::with_capacity(
            2 + accounting_tokens.len() * 20 + packed_calls.len(),
        );
        data.push(Self::ACCOUNTED_PACKED_CALLS_VERSION);
        data.push(accounting_tokens.len() as u8);
        for token in accounting_tokens {
            data.extend_from_slice(token.as_slice());
        }
        data.extend_from_slice(&packed_calls);
        Ok(data)
    }

    fn build_aave_compatible_v2_params(
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        values: Vec<U256>,
        min_profit: U256,
        bribe_pct: u8,
        token_path: &[Address],
        borrow_token: Address,
    ) -> Result<Vec<u8>, PackedUserDataError> {
        use alloy::sol_types::SolValue;

        let accounting_tokens = Self::deduplicate_accounting_tokens(token_path, borrow_token)?;
        Ok((
            targets,
            payloads,
            values,
            min_profit,
            U256::from(bribe_pct.min(100)),
            accounting_tokens,
        )
            .abi_encode_params())
    }

    /// Select optimal flash loan token based on opportunity path
    /// V37: Actually analyzes the opportunity instead of always returning WETH
    pub fn select_flash_token(opportunity: &Opportunity) -> Address {
        // V37: If the opportunity has an execution plan with flash_loan_token, use it
        if let Some(plan) = &opportunity.execution_plan {
            if let Some(flash_token) = plan.flash_loan_token {
                if flash_token != Address::ZERO {
                    debug!(
                        "Selected flash token from execution plan: {:?}",
                        flash_token
                    );
                    return flash_token;
                }
            }
        }

        // Fallback: analyze token path and select most liquid token
        const WETH_LIQUIDITY: u64 = 100;
        const USDC_LIQUIDITY: u64 = 90;
        const USDT_LIQUIDITY: u64 = 85;
        const DAI_LIQUIDITY: u64 = 80;
        const WBTC_LIQUIDITY: u64 = 75;

        let token_liquidity = [
            (WETH, WETH_LIQUIDITY),
            (USDC, USDC_LIQUIDITY),
            (USDT, USDT_LIQUIDITY),
            (DAI, DAI_LIQUIDITY),
            (WBTC, WBTC_LIQUIDITY),
        ];

        // Return most liquid token as default
        debug!("Selected flash token: WETH (default - most liquid)");
        WETH
    }

    /// Calculate optimal flash loan amount
    pub fn calculate_flash_amount(opportunity: &Opportunity, token: Address) -> U256 {
        // Get estimated input amount from opportunity
        // FIXED: Use execution plan amounts, not profit-based calculation
        // The flash loan amount should be the INPUT amount for the first swap
        let base_amount = if let Some(plan) = &opportunity.execution_plan {
            // FIXED: Use dedicated flash_loan_amount field, not values[0]
            plan.flash_loan_amount
                .unwrap_or_else(|| U256::from(10).pow(U256::from(18)))
        } else {
            // Fallback: estimate based on profit * 100 (typical arb uses 100x input vs profit)
            // FIXED: Cap fallback multiplier to prevent exceeding vault limits
            let multiplier = U256::from(20); // 20x profit, not 100x
            let estimated = opportunity.expected_profit.saturating_mul(multiplier);
            // Cap at 50 ETH equivalent
            let max_fallback = U256::from(50) * U256::from(10).pow(U256::from(18));
            if estimated > max_fallback {
                max_fallback
            } else {
                estimated
            }
        };

        // V37 FIX: Remove any artificial buffers that cause InsufficientRepayment.
        // We borrow EXACTLY what the simulation says we need to trigger the swap.
        // Any profit made during the cycle will naturally cover the 0% Balancer fee.
        let amount_needed = base_amount;

        // V37 FINAL TIER: Remove arbitrary capital caps for institutional dominance.
        // If the simulation confirms profit with $10M+, we take it.
        let max_amount = match token {
            WETH => U256::from(20_000) * U256::from(10).pow(U256::from(18)), // 20k ETH max ($50M+)
            WBTC => U256::from(1_000) * U256::from(10).pow(U256::from(8)),    // 1k WBTC max
            USDC | USDT => U256::from(50_000_000) * U256::from(10).pow(U256::from(6)), // $50M max
            DAI => U256::from(50_000_000) * U256::from(10).pow(U256::from(18)), // $50M max
            _ => U256::from(10_000) * U256::from(10).pow(U256::from(18)),     // 10k ETH equivalent
        };

        if amount_needed > max_amount {
            max_amount
        } else {
            amount_needed
        }
    }

    /// Determine if flash loan is beneficial
    /// CYC6-004: Accept current gas price instead of hardcoding 30 gwei.
    /// Callers should pass the actual base_fee from the gas oracle.
    pub fn should_use_flash_loan(opportunity: &Opportunity, gas_price_wei: u128) -> bool {
        // Balancer flash loans are 0% fee, so always beneficial if available
        let estimated_gas = U256::from(300_000); // ~300k gas for flash loan overhead
        let gas_price = U256::from(gas_price_wei);
        let gas_cost_wei = estimated_gas.saturating_mul(gas_price);

        // Profitable if expected profit > gas cost + 20% safety margin
        let min_profit = gas_cost_wei.saturating_mul(U256::from(120)) / U256::from(100);

        opportunity.expected_profit > min_profit
    }

    /// Build flash loan calldata for Balancer
    pub fn build_balancer_flashloan_calldata(
        token: Address,
        amount: U256,
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        values: Vec<U256>,
        min_profit: U256,
    ) -> Result<Vec<u8>, PackedUserDataError> {
        use alloy::sol;

        sol! {
            function requestBalancerFlashLoan(
                address[] calldata tokens,
                uint256[] calldata amounts,
                bytes calldata userData
            );
        }

        // Balancer callback receiveFlashLoan() expects:
        //   [minProfit:32 bytes][packed calls]
        // not ABI tuple decoding like the Aave path does.
        let packed_calls = Self::build_packed_userdata(&targets, &payloads, &values)?;
        let mut user_data = Vec::with_capacity(32 + packed_calls.len());
        user_data.extend_from_slice(&min_profit.to_be_bytes::<32>());
        user_data.extend_from_slice(&packed_calls);

        // Build full calldata
        let call = requestBalancerFlashLoanCall {
            tokens: vec![token],
            amounts: vec![amount],
            userData: user_data.into(),
        };

        Ok(call.abi_encode())
    }

    /// Build flash loan calldata for Aave
    pub fn build_aave_flashloan_calldata(
        token: Address,
        amount: U256,
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        values: Vec<U256>,
        min_profit: U256,
    ) -> Vec<u8> {
        use alloy::sol;
        use alloy::sol_types::SolValue;

        sol! {
            function requestAaveFlashLoan(
                address[] calldata assets,
                uint256[] calldata amounts,
                bytes calldata params
            );
        }

        // CRITICAL FIX: Use abi_encode_params() NOT abi_encode()!
        // abi_encode() wraps the tuple as a single dynamic token → adds extra 32-byte offset
        // abi_encode_params() produces flat layout matching Solidity's abi.decode(params, (T1,T2,T3,T4))
        // Using abi_encode() caused abi.decode to fail with empty revert 0x in executeOperation
        let params = (targets, payloads, values, min_profit).abi_encode_params();

        let call = requestAaveFlashLoanCall {
            assets: vec![token],
            amounts: vec![amount],
            params: params.into(),
        };

        call.abi_encode()
    }

    /// Build Balancer flash loan calldata for **MevBotOmniV2**. V2 userData adds
    /// the bribe byte and versioned accounting-token path before the packed calls.
    pub fn build_balancer_flashloan_calldata_v2(
        token: Address,
        amount: U256,
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        values: Vec<U256>,
        min_profit: U256,
        bribe_pct: u8,
        token_path: &[Address],
    ) -> Result<Vec<u8>, PackedUserDataError> {
        use alloy::sol;

        sol! {
            function requestBalancerFlashLoan(
                address[] calldata tokens,
                uint256[] calldata amounts,
                bytes calldata userData
            );
        }

        // V2 userData layout: [minProfit:32][bribePct:1][0xA2][tokenCount][tokens][packedCalls]
        let packed_calls = Self::build_v2_accounted_packed_userdata(
            token_path,
            token,
            &targets,
            &payloads,
            &values,
        )?;
        let mut user_data = Vec::with_capacity(33 + packed_calls.len());
        user_data.extend_from_slice(&min_profit.to_be_bytes::<32>());
        user_data.push(bribe_pct.min(100));
        user_data.extend_from_slice(&packed_calls);

        let call = requestBalancerFlashLoanCall {
            tokens: vec![token],
            amounts: vec![amount],
            userData: user_data.into(),
        };

        Ok(call.abi_encode())
    }

    /// Build Aave flash loan calldata for **MevBotOmniV2**. The final params-tuple
    /// field is the deduplicated accounting-token path.
    pub fn build_aave_flashloan_calldata_v2(
        token: Address,
        amount: U256,
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        values: Vec<U256>,
        min_profit: U256,
        bribe_pct: u8,
        token_path: &[Address],
    ) -> Result<Vec<u8>, PackedUserDataError> {
        use alloy::sol;

        sol! {
            function requestAaveFlashLoan(
                address[] calldata assets,
                uint256[] calldata amounts,
                bytes calldata params
            );
        }

        let params = Self::build_aave_compatible_v2_params(
            targets,
            payloads,
            values,
            min_profit,
            bribe_pct,
            token_path,
            token,
        )?;

        let call = requestAaveFlashLoanCall {
            assets: vec![token],
            amounts: vec![amount],
            params: params.into(),
        };

        Ok(call.abi_encode())
    }

    /// Build flash loan calldata for UniswapV3 Flash
    /// UniswapV3 uses flash() on the pool directly: flash(address recipient, uint256 amount0, uint256 amount1, bytes calldata data)
    /// The callback is uniswapV3FlashCallback(token0Owed, token1Owed, data)
    pub fn build_uniswap_v3_flashloan_calldata(
        pool: Address,
        amount0: U256,
        amount1: U256,
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        values: Vec<U256>,
        min_profit: U256,
    ) -> Vec<u8> {
        use alloy::sol;
        use alloy::sol_types::SolValue;

        sol! {
            function requestUniswapV3FlashLoan(
                address pool,
                uint256 amount0,
                uint256 amount1,
                bytes calldata params
            );
        }

        // Pack the swap operations into callback data
        let params = (targets, payloads, values, min_profit).abi_encode_params();

        let call = requestUniswapV3FlashLoanCall {
            pool,
            amount0,
            amount1,
            params: params.into(),
        };

        call.abi_encode()
    }

    /// Multi-token flash loan (for complex paths)
    pub fn build_multi_token_flashloan(
        tokens: Vec<Address>,
        amounts: Vec<U256>,
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        values: Vec<U256>,
        min_profit: U256,
    ) -> Result<Vec<u8>, PackedUserDataError> {
        use alloy::sol;

        sol! {
            function requestBalancerFlashLoan(
                address[] calldata tokens,
                uint256[] calldata amounts,
                bytes calldata userData
            );
        }

        let packed_calls = Self::build_packed_userdata(&targets, &payloads, &values)?;
        let mut user_data = Vec::with_capacity(32 + packed_calls.len());
        user_data.extend_from_slice(&min_profit.to_be_bytes::<32>());
        user_data.extend_from_slice(&packed_calls);

        let call = requestBalancerFlashLoanCall {
            tokens,
            amounts,
            userData: user_data.into(),
        };

        Ok(call.abi_encode())
    }

    /// Get human-readable token name
    pub fn token_name(token: Address) -> &'static str {
        match token {
            WETH => "WETH",
            USDC => "USDC",
            USDT => "USDT",
            DAI => "DAI",
            WBTC => "WBTC",
            _ => "UNKNOWN",
        }
    }

    // ========================================================================
    // V2 contract — central dispatcher (V70)
    // ========================================================================

    /// Choose calldata builder based on `kind` + `v2_mode`. Returns ABI-encoded
    /// calldata for the appropriate request* entry function.
    /// V1 contract (v2_mode=false) only supports Balancer + Aave; Spark/Maker/Morpho
    /// silently fall back to Balancer until V2 is deployed.
    pub fn build_flashloan_calldata(
        kind: FlashKind,
        v2_mode: bool,
        token: Address,
        amount: U256,
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        values: Vec<U256>,
        min_profit: U256,
        bribe_pct: u8,
        token_path: &[Address],
    ) -> Result<Vec<u8>, PackedUserDataError> {
        match (v2_mode, kind) {
            (true, FlashKind::Aave) => Ok(Self::build_aave_flashloan_calldata_v2(
                token, amount, targets, payloads, values, min_profit, bribe_pct, token_path,
            )?),
            (true, FlashKind::Balancer) => Self::build_balancer_flashloan_calldata_v2(
                token, amount, targets, payloads, values, min_profit, bribe_pct, token_path),
            (true, FlashKind::Spark) => Ok(Self::build_spark_flashloan_calldata_v2(
                token, amount, targets, payloads, values, min_profit, bribe_pct, token_path,
            )?),
            (true, FlashKind::Maker) => Self::build_maker_flash_calldata_v2(
                amount, targets, payloads, values, min_profit, bribe_pct, token_path),
            (true, FlashKind::Morpho) => Self::build_morpho_flash_calldata_v2(
                token, amount, targets, payloads, values, min_profit, bribe_pct, token_path),
            // V1 contract: only Balancer + Aave entry functions exist. Fall back to Balancer.
            (false, FlashKind::Aave) => Ok(Self::build_aave_flashloan_calldata(
                token, amount, targets, payloads, values, min_profit,
            )),
            (false, _) => Self::build_balancer_flashloan_calldata(
                token, amount, targets, payloads, values, min_profit),
        }
    }

    // ========================================================================
    // V2 contract — additional flash providers (V69/V70: 5 new providers)
    // ========================================================================

    /// V2 / Spark Lend (Aave V3 fork). Same calldata shape as Aave V2 builder
    /// (selector differs only by function name on the target contract).
    pub fn build_spark_flashloan_calldata_v2(
        token: Address,
        amount: U256,
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        values: Vec<U256>,
        min_profit: U256,
        bribe_pct: u8,
        token_path: &[Address],
    ) -> Result<Vec<u8>, PackedUserDataError> {
        use alloy::sol;

        sol! {
            function requestSparkFlashLoan(
                address[] calldata assets,
                uint256[] calldata amounts,
                bytes calldata params
            );
        }

        let params = Self::build_aave_compatible_v2_params(
            targets,
            payloads,
            values,
            min_profit,
            bribe_pct,
            token_path,
            token,
        )?;

        let call = requestSparkFlashLoanCall {
            assets: vec![token],
            amounts: vec![amount],
            params: params.into(),
        };
        Ok(call.abi_encode())
    }

    /// V2 / Uniswap V3 pool.flash() — borrows from a specific pool.
    /// Caller must have already verified the pool address against CREATE2 (the contract also re-verifies).
    pub fn build_uniswap_v3_flash_calldata_v2(
        pool: Address,
        token0: Address,
        token1: Address,
        fee_tier: u32,
        amount0: U256,
        amount1: U256,
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        values: Vec<U256>,
        min_profit: U256,
        bribe_pct: u8,
        token_path: &[Address],
    ) -> Result<Vec<u8>, PackedUserDataError> {
        use alloy::sol;

        sol! {
            function requestUniV3Flash(
                address pool,
                address token0,
                address token1,
                uint24 fee,
                uint256 amount0,
                uint256 amount1,
                uint256 minProfit,
                uint8 bribePct,
                bytes calldata packedCalls
            );
        }

        let borrow_token = if amount0.is_zero() { token1 } else { token0 };
        let packed = Self::build_v2_accounted_packed_userdata(
            token_path,
            borrow_token,
            &targets,
            &payloads,
            &values,
        )?;
        let call = requestUniV3FlashCall {
            pool,
            token0,
            token1,
            fee: alloy::primitives::Uint::<24, 1>::from(fee_tier),
            amount0,
            amount1,
            minProfit: min_profit,
            bribePct: bribe_pct.min(100),
            packedCalls: packed.into(),
        };
        Ok(call.abi_encode())
    }

    /// V2 / Uniswap V2 + SushiSwap pair.swap flash — fee 30 bps via 1000/997 repayment.
    /// `is_sushi=true` if pair came from SushiSwap factory; false for UniswapV2.
    pub fn build_uniswap_v2_flash_calldata_v2(
        pair: Address,
        borrow_token: Address,
        amount0_out: U256,
        amount1_out: U256,
        is_sushi: bool,
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        values: Vec<U256>,
        min_profit: U256,
        bribe_pct: u8,
        token_path: &[Address],
    ) -> Result<Vec<u8>, PackedUserDataError> {
        use alloy::sol;

        sol! {
            function requestUniV2Flash(
                address pair,
                uint256 amount0Out,
                uint256 amount1Out,
                bool isSushi,
                uint256 minProfit,
                uint8 bribePct,
                bytes calldata packedCalls
            );
        }

        let packed = Self::build_v2_accounted_packed_userdata(
            token_path,
            borrow_token,
            &targets,
            &payloads,
            &values,
        )?;
        let call = requestUniV2FlashCall {
            pair,
            amount0Out: amount0_out,
            amount1Out: amount1_out,
            isSushi: is_sushi,
            minProfit: min_profit,
            bribePct: bribe_pct.min(100),
            packedCalls: packed.into(),
        };
        Ok(call.abi_encode())
    }

    /// V2 / MakerDAO DssFlash — DAI-only, 0 fee, ~unlimited mint.
    /// Token is implicitly DAI inside the contract; we only pass amount.
    pub fn build_maker_flash_calldata_v2(
        amount: U256,
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        values: Vec<U256>,
        min_profit: U256,
        bribe_pct: u8,
        token_path: &[Address],
    ) -> Result<Vec<u8>, PackedUserDataError> {
        use alloy::sol;

        sol! {
            function requestMakerFlash(
                uint256 amount,
                uint256 minProfit,
                uint8 bribePct,
                bytes calldata packedCalls
            );
        }

        let packed = Self::build_v2_accounted_packed_userdata(
            token_path,
            DAI,
            &targets,
            &payloads,
            &values,
        )?;
        let call = requestMakerFlashCall {
            amount,
            minProfit: min_profit,
            bribePct: bribe_pct.min(100),
            packedCalls: packed.into(),
        };
        Ok(call.abi_encode())
    }

    /// V2 / Morpho Blue — multi-token, 0 fee.
    pub fn build_morpho_flash_calldata_v2(
        token: Address,
        assets: U256,
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        values: Vec<U256>,
        min_profit: U256,
        bribe_pct: u8,
        token_path: &[Address],
    ) -> Result<Vec<u8>, PackedUserDataError> {
        use alloy::sol;

        sol! {
            function requestMorphoFlash(
                address token,
                uint256 assets,
                uint256 minProfit,
                uint8 bribePct,
                bytes calldata packedCalls
            );
        }

        let packed = Self::build_v2_accounted_packed_userdata(
            token_path,
            token,
            &targets,
            &payloads,
            &values,
        )?;
        let call = requestMorphoFlashCall {
            token,
            assets,
            minProfit: min_profit,
            bribePct: bribe_pct.min(100),
            packedCalls: packed.into(),
        };
        Ok(call.abi_encode())
    }

    /// Build packed userData for _executePackedMemInternal:
    /// format: [numCalls:1][target:20][value:32][payloadLen:2][payload:N]...
    pub fn build_packed_userdata(
        targets: &[alloy::primitives::Address],
        payloads: &[Vec<u8>],
        values: &[alloy::primitives::U256],
    ) -> Result<Vec<u8>, PackedUserDataError> {
        let num_calls = targets.len();
        if num_calls != payloads.len() || num_calls != values.len() {
            return Err(PackedUserDataError::LengthMismatch {
                targets: num_calls,
                payloads: payloads.len(),
                values: values.len(),
            });
        }
        if num_calls > u8::MAX as usize {
            return Err(PackedUserDataError::TooManyCalls(num_calls));
        }
        for (index, payload) in payloads.iter().enumerate() {
            if payload.len() > u16::MAX as usize {
                return Err(PackedUserDataError::PayloadTooLarge {
                    index,
                    length: payload.len(),
                });
            }
        }

        let capacity = 1 + targets.len() * (20 + 32 + 2) + payloads.iter().map(Vec::len).sum::<usize>();
        let mut data: Vec<u8> = Vec::with_capacity(capacity);
        data.push(num_calls as u8);
        for i in 0..num_calls {
            data.extend_from_slice(targets[i].as_slice()); // 20 bytes address
            let val_bytes: [u8; 32] = values[i].to_be_bytes();
            data.extend_from_slice(&val_bytes); // 32 bytes value
            let payload = &payloads[i];
            let plen = payload.len() as u16;
            data.push((plen >> 8) as u8);
            data.push((plen & 0xff) as u8); // 2 bytes payload length
            data.extend_from_slice(payload); // N bytes payload
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_user_data_prefixes_min_profit_for_balancer_callback() {
        let targets = vec![WETH];
        let payloads = vec![vec![0xde, 0xad, 0xbe, 0xef]];
        let values = vec![U256::from(7u64)];
        let min_profit = U256::from(123456u64);

        let packed_calls = FlashLoanRouter::build_packed_userdata(&targets, &payloads, &values)
            .expect("valid packed fixture");
        let mut user_data = Vec::with_capacity(32 + packed_calls.len());
        user_data.extend_from_slice(&min_profit.to_be_bytes::<32>());
        user_data.extend_from_slice(&packed_calls);

        assert_eq!(&user_data[..32], min_profit.to_be_bytes::<32>().as_slice());
        assert_eq!(user_data[32], 1u8);
        assert_eq!(&user_data[33..53], WETH.as_slice());
        assert_eq!(
            &user_data[53..85],
            U256::from(7u64).to_be_bytes::<32>().as_slice()
        );
        assert_eq!(&user_data[85..87], &[0, 4]);
        assert_eq!(&user_data[87..91], &[0xde, 0xad, 0xbe, 0xef]);
    }

    #[test]
    fn packed_user_data_rejects_mismatched_vectors() {
        let error = FlashLoanRouter::build_packed_userdata(&[WETH], &[], &[U256::ZERO])
            .unwrap_err();
        assert!(matches!(error, PackedUserDataError::LengthMismatch { .. }));
    }

    #[test]
    fn packed_user_data_rejects_more_than_255_calls() {
        let targets = vec![WETH; 256];
        let payloads = vec![Vec::new(); 256];
        let values = vec![U256::ZERO; 256];
        assert_eq!(
            FlashLoanRouter::build_packed_userdata(&targets, &payloads, &values),
            Err(PackedUserDataError::TooManyCalls(256))
        );
    }

    #[test]
    fn packed_user_data_rejects_payload_length_over_u16() {
        let payloads = vec![vec![0u8; u16::MAX as usize + 1]];
        assert_eq!(
            FlashLoanRouter::build_packed_userdata(&[WETH], &payloads, &[U256::ZERO]),
            Err(PackedUserDataError::PayloadTooLarge {
                index: 0,
                length: u16::MAX as usize + 1,
            })
        );
    }

    #[test]
    fn packed_user_data_accepts_max_u16_payload_length() {
        let payloads = vec![vec![0xa5; u16::MAX as usize]];
        let packed = FlashLoanRouter::build_packed_userdata(&[WETH], &payloads, &[U256::ZERO])
            .expect("u16::MAX payload length is representable");
        assert_eq!(&packed[53..55], &[0xff, 0xff]);
        assert_eq!(packed.len(), 1 + 20 + 32 + 2 + u16::MAX as usize);
    }

    #[test]
    fn accounted_v2_packed_layout_deduplicates_cycle_tokens_in_order() {
        use alloy::primitives::address;

        let token_a = address!("0000000000000000000000000000000000000001");
        let token_b = address!("0000000000000000000000000000000000000002");
        let target = address!("0000000000000000000000000000000000000003");
        let payload = vec![0xde, 0xad];
        let packed = FlashLoanRouter::build_v2_accounted_packed_userdata(
            &[token_a, token_b, token_a],
            token_b,
            &[target],
            &[payload.clone()],
            &[U256::from(7u64)],
        )
        .expect("valid cycle path");

        assert_eq!(packed[0], 0xA2);
        assert_eq!(packed[1], 2);
        assert_eq!(&packed[2..22], token_a.as_slice());
        assert_eq!(&packed[22..42], token_b.as_slice());
        assert_eq!(packed[42], 1, "packed swap count must follow token list");
        assert_eq!(&packed[43..63], target.as_slice());
        assert_eq!(&packed[63..95], &U256::from(7u64).to_be_bytes::<32>());
        assert_eq!(&packed[95..97], &[0, 2]);
        assert_eq!(&packed[97..], &payload);
    }

    #[test]
    fn aave_compatible_v2_params_put_accounting_tokens_in_sixth_field() {
        use alloy::primitives::{address, Bytes};
        use alloy::sol_types::SolValue;

        let token_a = address!("0000000000000000000000000000000000000001");
        let token_b = address!("0000000000000000000000000000000000000002");
        let params = FlashLoanRouter::build_aave_compatible_v2_params(
            vec![address!("0000000000000000000000000000000000000003")],
            vec![vec![0xde, 0xad]],
            vec![U256::from(7u64)],
            U256::from(11u64),
            12,
            &[token_a, token_b, token_a],
            token_b,
        )
        .expect("valid cycle path");

        let decoded = <(
            Vec<Address>,
            Vec<Bytes>,
            Vec<U256>,
            U256,
            U256,
            Vec<Address>,
        )>::abi_decode_params(&params)
        .expect("six-field Aave/Spark params tuple");

        assert_eq!(decoded.5, vec![token_a, token_b]);
    }

    #[test]
    fn v2_accounting_path_rejects_empty_oversized_and_missing_borrow_token() {
        use alloy::primitives::address;

        let borrow_token = address!("0000000000000000000000000000000000000001");
        let other_token = address!("0000000000000000000000000000000000000002");
        assert_eq!(
            FlashLoanRouter::deduplicate_accounting_tokens(&[], borrow_token),
            Err(PackedUserDataError::EmptyAccountingTokenPath)
        );
        assert_eq!(
            FlashLoanRouter::deduplicate_accounting_tokens(&[other_token], borrow_token),
            Err(PackedUserDataError::BorrowTokenMissing(borrow_token))
        );

        let too_many = (0u8..17)
            .map(|index| {
                let mut bytes = [0u8; 20];
                bytes[19] = index;
                Address::from(bytes)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            FlashLoanRouter::deduplicate_accounting_tokens(&too_many, too_many[0]),
            Err(PackedUserDataError::TooManyAccountingTokens(17))
        );
    }
}
