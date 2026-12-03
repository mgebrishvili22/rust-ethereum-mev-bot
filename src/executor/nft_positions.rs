//! NFT Position Manager Encoder (2026 Competitive Edge)
//!
//! This is how TOP MEV bots do JIT Liquidity:
//! 1. MINT: Create concentrated liquidity NFT position
//! 2. WAIT: Let victim swap execute against our liquidity
//! 3. BURN: Destroy NFT and collect fees + principal
//!
//! The NFT is temporary - exists for 1-2 blocks only!
//!
//! Key addresses:
//! - V3 NonfungiblePositionManager: 0xC36442b4a4522E871399CD717aBDD847Ab11FE88
//! - V3Utils (Revert Finance): 0x80C7DD17B01855a6D2347444a0FCC36136a314de

use alloy::primitives::{Address, Bytes, U256};
use alloy::sol_types::SolCall;

/// V3 NonfungiblePositionManager address
pub const V3_POSITION_MANAGER: Address =
    alloy::primitives::address!("C36442b4a4522E871399CD717aBDD847Ab11FE88");

/// V3Utils for advanced position management
pub const V3_UTILS: Address =
    alloy::primitives::address!("80C7DD17B01855a6D2347444a0FCC36136a314de");

/// Encoder for NFT Position operations
pub struct NftPositionEncoder;

impl NftPositionEncoder {

    /// Encode ERC20 approve (needed before minting to allow NPM to pull tokens)
    pub fn encode_approve(_token: Address, spender: Address, amount: U256) -> Bytes {
        alloy::sol! {
            function approve(address spender, uint256 amount) external returns (bool);
        }
        let call = approveCall { spender, amount };
        Bytes::from(call.abi_encode())
    }

    /// Encode MINT - Create new liquidity position NFT
    ///
    /// This is the FIRST step of JIT:
    /// - Creates a new NFT representing concentrated liquidity
    /// - Position is typically 1-tick wide for maximum fee capture
    pub fn encode_mint(
        token0: Address,
        token1: Address,
        fee: u32, // Fee tier: 500, 3000, 10000
        tick_lower: i32,
        tick_upper: i32,
        amount0_desired: U256,
        amount1_desired: U256,
        amount0_min: U256,
        amount1_min: U256,
        recipient: Address,
        deadline: U256,
    ) -> Bytes {
        alloy::sol! {
            struct MintParams {
                address token0;
                address token1;
                uint24 fee;
                int24 tickLower;
                int24 tickUpper;
                uint256 amount0Desired;
                uint256 amount1Desired;
                uint256 amount0Min;
                uint256 amount1Min;
                address recipient;
                uint256 deadline;
            }

            function mint(MintParams calldata params) external payable returns (
                uint256 tokenId,
                uint128 liquidity,
                uint256 amount0,
                uint256 amount1
            );
        }

        let params = MintParams {
            token0,
            token1,
            fee: fee.try_into().unwrap_or(3000u32.try_into().unwrap()),
            tickLower: tick_lower.try_into().unwrap_or(0i32.try_into().unwrap()),
            tickUpper: tick_upper.try_into().unwrap_or(0i32.try_into().unwrap()),
            amount0Desired: amount0_desired,
            amount1Desired: amount1_desired,
            amount0Min: amount0_min,
            amount1Min: amount1_min,
            recipient,
            deadline,
        };

        let call = mintCall { params };
        Bytes::from(call.abi_encode())
    }

    /// Encode BURN - Destroy position and return tokens to pool
    ///
    /// This is step 2 of closing JIT position:
    /// - Burns liquidity from the position
    /// - Tokens are sent to the pool (must call collect after)
    pub fn encode_decrease_liquidity(
        token_id: U256,
        liquidity: u128,
        amount0_min: U256,
        amount1_min: U256,
        deadline: U256,
    ) -> Bytes {
        alloy::sol! {
            struct DecreaseLiquidityParams {
                uint256 tokenId;
                uint128 liquidity;
                uint256 amount0Min;
                uint256 amount1Min;
                uint256 deadline;
            }

            function decreaseLiquidity(DecreaseLiquidityParams calldata params) external payable returns (
                uint256 amount0,
                uint256 amount1
            );
        }

        let params = DecreaseLiquidityParams {
            tokenId: token_id,
            liquidity,
            amount0Min: amount0_min,
            amount1Min: amount1_min,
            deadline,
        };

        let call = decreaseLiquidityCall { params };
        Bytes::from(call.abi_encode())
    }

    /// Encode COLLECT - Withdraw tokens from burned position
    ///
    /// Final step: Collect the tokens (principal + fees earned)
    pub fn encode_collect(
        token_id: U256,
        recipient: Address,
        amount0_max: u128,
        amount1_max: u128,
    ) -> Bytes {
        alloy::sol! {
            struct CollectParams {
                uint256 tokenId;
                address recipient;
                uint128 amount0Max;
                uint128 amount1Max;
            }

            function collect(CollectParams calldata params) external payable returns (
                uint256 amount0,
                uint256 amount1
            );
        }

        let params = CollectParams {
            tokenId: token_id,
            recipient,
            amount0Max: amount0_max,
            amount1Max: amount1_max,
        };

        let call = collectCall { params };
        Bytes::from(call.abi_encode())
    }

    /// Encode BURN NFT - Final cleanup (destroys the empty NFT)
    ///
    /// After decreaseLiquidity + collect, the NFT is empty.
    /// Burn it to get gas refund and clean up.
    pub fn encode_burn(token_id: U256) -> Bytes {
        alloy::sol! {
            function burn(uint256 tokenId) external payable;
        }

        let call = burnCall { tokenId: token_id };
        Bytes::from(call.abi_encode())
    }

    /// Encode MULTICALL - Batch multiple operations in one tx
    ///
    /// This is how pros do it:
    /// multicall([decreaseLiquidity, collect, burn]) = atomic JIT exit
    pub fn encode_multicall(calls: Vec<Bytes>, deadline: U256) -> Bytes {
        alloy::sol! {
            function multicall(uint256 deadline, bytes[] calldata data) external payable returns (bytes[] memory results);
        }

        let data: Vec<alloy::primitives::Bytes> = calls.into_iter().collect();
        let call = multicallCall { deadline, data };
        Bytes::from(call.abi_encode())
    }

    /// Create complete JIT Entry bundle (mint position)
    pub fn create_jit_entry(
        token0: Address,
        token1: Address,
        fee: u32,
        current_tick: i32,
        tick_spacing: i32,
        amount0: U256,
        amount1: U256,
        recipient: Address,
    ) -> Bytes {
        // Create 1-tick wide position around current price
        let tick_lower = current_tick - tick_spacing;
        let tick_upper = current_tick + tick_spacing;

        // Use current block timestamp + 5 minutes
        let deadline = U256::from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 300,
        );

        Self::encode_mint(
            token0,
            token1,
            fee,
            tick_lower,
            tick_upper,
            amount0,
            amount1,
            U256::ZERO, // amount0_min = 0 (MEV bots accept slippage)
            U256::ZERO, // amount1_min = 0
            recipient,
            deadline,
        )
    }

    /// Create complete JIT Exit bundle (decrease + collect + burn)
    pub fn create_jit_exit(token_id: U256, liquidity: u128, recipient: Address) -> Bytes {
        let deadline = U256::from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 300,
        );

        let decrease =
            Self::encode_decrease_liquidity(token_id, liquidity, U256::ZERO, U256::ZERO, deadline);

        let collect = Self::encode_collect(token_id, recipient, u128::MAX, u128::MAX);

        let burn = Self::encode_burn(token_id);

        Self::encode_multicall(vec![decrease, collect, burn], deadline)
    }
}

/// JIT Liquidity full cycle helper
pub struct JitCycle {
    pub token_id: Option<U256>,
    pub pool: Address,
    pub token0: Address,
    pub token1: Address,
    pub fee: u32,
    pub tick_lower: i32,
    pub tick_upper: i32,
    pub liquidity: u128,
}

impl JitCycle {
    pub fn new(pool: Address, token0: Address, token1: Address, fee: u32) -> Self {
        Self {
            token_id: None,
            pool,
            token0,
            token1,
            fee,
            tick_lower: 0,
            tick_upper: 0,
            liquidity: 0,
        }
    }

    /// Calculate optimal tick range for JIT (1-tick concentrated)
    pub fn calculate_ticks(&mut self, current_tick: i32, tick_spacing: i32) {
        // Align to tick spacing
        let aligned_tick = (current_tick / tick_spacing) * tick_spacing;
        self.tick_lower = aligned_tick;
        self.tick_upper = aligned_tick + tick_spacing;
    }

    /// Estimate liquidity needed to capture given swap amount
    pub fn estimate_liquidity(&self, swap_amount: U256, _sqrt_price_x96: U256) -> u128 {
        // L = amount * sqrt(price) for token0->token1 swaps
        // Simplified: use swap_amount as base
        let liquidity = swap_amount * U256::from(2); // 2x to ensure coverage
        liquidity.try_into().unwrap_or(u128::MAX / 2)
    }
}
