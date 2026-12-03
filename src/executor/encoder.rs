#![allow(unused)]
use alloy::primitives::aliases::U24;
use alloy::primitives::{keccak256, Address, Bytes, U256};
use alloy::sol_types::{SolCall, SolValue};
use anyhow::Result;
use crate::state::pool::CurveV2AbiFamily;

alloy::sol! {
    interface ICurveV2CryptoSwap {
        function exchange(uint256 i, uint256 j, uint256 dx, uint256 min_dy) external returns (uint256);
    }
    interface ICurveV2LegacyTriCrypto {
        function exchange(uint256 i, uint256 j, uint256 dx, uint256 min_dy, bool use_eth) external payable;
    }
    interface ICurveV2TricryptoNg {
        function exchange(uint256 i, uint256 j, uint256 dx, uint256 min_dy, address receiver) external returns (uint256);
    }
}

// Define the Solidity interface for the Arbitrage Contract
alloy::sol! {
    #[derive(Debug)]
    interface FlashLoanArbitrage {
        /// Executes an atomic arbitrage operation
        /// @param targets The addresses of the pools/contracts to interact with
        /// @param payloads The calldata for each interaction
        /// @param amounts The amounts involved (optional, depending on contract logic)
        /// @param bribe_amount The amount of ETH to pay to block.coinbase
        function atomic_arb(
            address[] memory targets,
            bytes[] memory payloads,
            uint256[] memory amounts,
            uint256 bribe_amount
        ) external payable;
    }
}

pub struct ArbitrageEncoder;

pub struct SwapEncoder;

impl ArbitrageEncoder {
    /// Encodes the calldata for the atomic_arb function
    pub fn encode_atomic_arb(
        targets: Vec<Address>,
        payloads: Vec<Bytes>,
        amounts: Vec<U256>,
        bribe_amount: U256,
    ) -> Bytes {
        let call = FlashLoanArbitrage::atomic_arbCall {
            targets,
            payloads,
            amounts,
            bribe_amount,
        };

        Bytes::from(call.abi_encode())
    }

    /// Encodes a Uniswap V2 swap payload
    /// This is a helper to generate the payload for the `payloads` array
    pub fn encode_uniswap_v2_swap(
        amount0_out: U256,
        amount1_out: U256,
        to: Address,
        data: Bytes,
    ) -> Bytes {
        // swap(uint amount0Out, uint amount1Out, address to, bytes calldata data)
        alloy::sol! {
            function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data);
        }

        let call = swapCall {
            amount0Out: amount0_out,
            amount1Out: amount1_out,
            to,
            data,
        };

        Bytes::from(call.abi_encode())
    }
}

impl SwapEncoder {
    pub fn encode_erc20_transfer(to: Address, amount: U256) -> Bytes {
        alloy::sol! {
            function transfer(address to, uint256 amount) external returns (bool);
        }

        let call = transferCall { to, amount };
        Bytes::from(call.abi_encode())
    }

    pub fn encode_erc20_approve(spender: Address, amount: U256) -> Bytes {
        alloy::sol! {
            function approve(address spender, uint256 amount) external returns (bool);
        }

        let call = approveCall { spender, amount };
        Bytes::from(call.abi_encode())
    }

    pub fn encode_uniswap_v2_swap(
        amount0_out: U256,
        amount1_out: U256,
        to: Address,
        data: Bytes,
    ) -> Bytes {
        ArbitrageEncoder::encode_uniswap_v2_swap(amount0_out, amount1_out, to, data)
    }

    pub fn encode_uniswap_v3_swap(
        recipient: Address,
        zero_for_one: bool,
        amount_specified: i128,
        sqrt_price_limit_x96: U256,
        data: Bytes,
    ) -> Bytes {
        let selector = &keccak256("swap(address,bool,int256,uint160,bytes)".as_bytes())[..4];
        let params = (
            recipient,
            zero_for_one,
            amount_specified,
            sqrt_price_limit_x96,
            data,
        )
            .abi_encode_params();
        let mut out = Vec::with_capacity(4 + params.len());
        out.extend_from_slice(selector);
        out.extend_from_slice(&params);
        Bytes::from(out)
    }

    pub fn encode_v3_callback_data(token0: Address, token1: Address, fee: U24) -> Bytes {
        Bytes::from((token0, token1, fee).abi_encode_params())
    }

    pub fn encode_uniswap_v4_swap(
        pool_key: (Address, Address, U24, i32, Address),
        zero_for_one: bool,
        amount_specified: i128,
        sqrt_price_limit_x96: U256,
        hook_data: Bytes,
    ) -> Bytes {
        let selector = &keccak256(
            "swap((address,address,uint24,int24,address),(bool,int256,uint160),bytes)".as_bytes(),
        )[..4];
        let params = (
            (pool_key.0, pool_key.1, pool_key.2, pool_key.3, pool_key.4),
            (zero_for_one, amount_specified, sqrt_price_limit_x96),
            hook_data,
        )
            .abi_encode_params();
        let mut out = Vec::with_capacity(4 + params.len());
        out.extend_from_slice(selector);
        out.extend_from_slice(&params);
        Bytes::from(out)
    }

    /// Universal Router (V4-capable, mainnet `0x66a9893c…`) exact-input single V4 swap.
    ///
    /// Returns the calldata to call ON the Universal Router. The contract must have
    /// transferred `amount_in` of `currency_in` to the router BEFORE this call —
    /// SETTLE_ALL pays the pool from the router's balance, so no Permit2 is needed.
    /// TAKE_ALL returns the output (`currency_out`) to the caller (our contract).
    /// The UR manages the V4 PoolManager unlock internally, so from our contract's
    /// side this is a plain external call — no executeV4/unlock context required.
    pub fn encode_ur_v4_exact_in_single(
        currency0: Address,
        currency1: Address,
        fee: U24,
        tick_spacing: i32,
        hooks: Address,
        zero_for_one: bool,
        amount_in: u128,
        amount_out_min: u128,
        currency_in: Address,
        currency_out: Address,
        deadline: U256,
    ) -> Bytes {
        use alloy::primitives::aliases::I24;
        alloy::sol! {
            struct PoolKey { address currency0; address currency1; uint24 fee; int24 tickSpacing; address hooks; }
            struct ExactInputSingleParams { PoolKey poolKey; bool zeroForOne; uint128 amountIn; uint128 amountOutMinimum; bytes hookData; }
            function execute(bytes commands, bytes[] inputs, uint256 deadline) external payable;
        }

        let key = PoolKey {
            currency0,
            currency1,
            fee,
            tickSpacing: I24::try_from(tick_spacing).unwrap_or(I24::ZERO),
            hooks,
        };
        let swap = ExactInputSingleParams {
            poolKey: key,
            zeroForOne: zero_for_one,
            amountIn: amount_in,
            amountOutMinimum: amount_out_min,
            hookData: Bytes::new(),
        };

        // V4Router action IDs: SWAP_EXACT_IN_SINGLE=0x06, SETTLE=0x0b, TAKE_ALL=0x0f.
        // We use SETTLE (not SETTLE_ALL) with payerIsUser=false so the router pays the
        // pool from the balance we pre-transferred to it — SETTLE_ALL would instead try
        // to pull from the caller via Permit2 (→ AllowanceExpired 0xd81b2f2e).
        let actions = Bytes::from(vec![0x06u8, 0x0b, 0x0f]);
        let swap_bytes = Bytes::from(swap.abi_encode());
        // SETTLE: (Currency currency, uint256 amount, bool payerIsUser=false).
        let settle_bytes = Bytes::from((currency_in, U256::from(amount_in), false).abi_encode_params());
        // TAKE_ALL: (Currency currency, uint256 minAmount) → output to the caller.
        let take_bytes = Bytes::from((currency_out, U256::from(amount_out_min)).abi_encode_params());
        let params: Vec<Bytes> = vec![swap_bytes, settle_bytes, take_bytes];

        // V4_SWAP command input = abi.encode(bytes actions, bytes[] params).
        let v4_input = Bytes::from((actions, params).abi_encode_params());

        // Universal Router commands = [V4_SWAP = 0x10]; inputs = [v4_input].
        let commands = Bytes::from(vec![0x10u8]);
        let inputs: Vec<Bytes> = vec![v4_input];

        Bytes::from(executeCall { commands, inputs, deadline }.abi_encode())
    }

    /// V4 free-flash: take `amount` of `currency` out of the PoolManager to `to`.
    /// Creates a negative currency delta (debt) that must be settled before unlock ends.
    /// Selector verified on-chain: take(address,address,uint256) = 0x0b0d9c09.
    pub fn encode_v4_take(currency: Address, to: Address, amount: U256) -> Bytes {
        alloy::sol! {
            function take(address currency, address to, uint256 amount) external;
        }
        Bytes::from(takeCall { currency, to, amount }.abi_encode())
    }

    /// V4 free-flash: snapshot the PoolManager's reserve of `currency` so a subsequent
    /// settle() can compute how much was paid in. Selector: sync(address) = 0xa5841194.
    pub fn encode_v4_sync(currency: Address) -> Bytes {
        alloy::sol! {
            function sync(address currency) external;
        }
        Bytes::from(syncCall { currency }.abi_encode())
    }

    /// V4 free-flash: settle the synced currency (credits delta by the amount transferred
    /// to the PoolManager since sync). Selector: settle() = 0x11da60b4.
    pub fn encode_v4_settle() -> Bytes {
        alloy::sol! {
            function settle() external payable returns (uint256);
        }
        Bytes::from(settleCall {}.abi_encode())
    }

    pub fn encode_curve_swap(i: i128, j: i128, dx: U256, min_dy: U256) -> Bytes {
        alloy::sol! {
            function exchange(int128 i, int128 j, uint256 dx, uint256 minDy) external returns (uint256);
        }

        let call = exchangeCall {
            i,
            j,
            dx,
            minDy: min_dy,
        };

        Bytes::from(call.abi_encode())
    }

    /// Encode a CryptoSwap exchange only when its discovered ABI family and coin
    /// count agree. Legacy CryptoSwap has a 4-argument 2-coin ABI; legacy
    /// TriCrypto adds `use_eth`; TriCrypto-NG adds a receiver address.
    pub fn encode_curve_v2_swap(
        abi_family: CurveV2AbiFamily,
        coin_count: usize,
        i: U256,
        j: U256,
        dx: U256,
        min_dy: U256,
        receiver: Address,
    ) -> Option<Bytes> {
        let calldata = match (abi_family, coin_count) {
            (CurveV2AbiFamily::Legacy, 2) => ICurveV2CryptoSwap::exchangeCall {
                i, j, dx, min_dy,
            }
            .abi_encode(),
            (CurveV2AbiFamily::Legacy, 3) => ICurveV2LegacyTriCrypto::exchangeCall {
                i,
                j,
                dx,
                min_dy,
                use_eth: false,
            }
            .abi_encode(),
            (CurveV2AbiFamily::TricryptoNg, 3) => ICurveV2TricryptoNg::exchangeCall {
                i,
                j,
                dx,
                min_dy,
                receiver,
            }
            .abi_encode(),
            _ => return None,
        };
        Some(Bytes::from(calldata))
    }

    pub fn encode_balancer_swap(
        pool_id: [u8; 32],
        kind: u8,
        asset_in: Address,
        asset_out: Address,
        amount: U256,
        user_data: Bytes,
        sender: Address,
        recipient: Address,
    ) -> Bytes {
        alloy::sol! {
            struct SingleSwap {
                bytes32 poolId;
                uint8 kind;
                address assetIn;
                address assetOut;
                uint256 amount;
                bytes userData;
            }

            struct FundManagement {
                address sender;
                bool fromInternalBalance;
                address recipient;
                bool toInternalBalance;
            }

            function swap(
                SingleSwap calldata singleSwap,
                FundManagement calldata funds,
                uint256 limit,
                uint256 deadline
            ) external payable returns (uint256);
        }

        let single_swap = SingleSwap {
            poolId: pool_id.into(),
            kind,
            assetIn: asset_in,
            assetOut: asset_out,
            amount,
            userData: user_data,
        };

        let funds = FundManagement {
            sender,
            fromInternalBalance: false,
            recipient,
            toInternalBalance: false,
        };

        let call = swapCall {
            singleSwap: single_swap,
            funds,
            limit: U256::ZERO,
            deadline: U256::MAX,
        };

        Bytes::from(call.abi_encode())
    }

    pub fn encode_arb_helper_v2_swap(token_in: Address, pair: Address, to: Address) -> Bytes {
        alloy::sol! {
            function v2SwapAllBalance(address tokenIn, address pair, address to) external;
        }

        let call = v2SwapAllBalanceCall {
            tokenIn: token_in,
            pair,
            to,
        };

        Bytes::from(call.abi_encode())
    }

    pub fn encode_arb_helper_v3_swap(
        pool: Address,
        token_in: Address,
        zero_for_one: bool,
        sqrt_price_limit: U256,
        token_a: Address,
        token_b: Address,
        fee: U24,
        to: Address,
    ) -> Bytes {
        let selector = &keccak256(
            "v3SwapAllBalance(address,address,bool,uint160,address,address,uint24,address)"
                .as_bytes(),
        )[..4];
        let params = (
            pool,
            token_in,
            zero_for_one,
            sqrt_price_limit,
            token_a,
            token_b,
            fee,
            to,
        )
            .abi_encode_params();
        let mut out = Vec::with_capacity(4 + params.len());
        out.extend_from_slice(selector);
        out.extend_from_slice(&params);
        Bytes::from(out)
    }

    /// Bancor V3/V4 swap encoding
    /// Bancor uses a network router: tradeBySourcePath or tradeByTargetPath
    /// For direct pool swap: swap(tokenIn, amountIn, minAmountOut, target)
    pub fn encode_bancor_swap(
        token_in: Address,
        token_out: Address,
        amount_in: U256,
        min_amount_out: U256,
        recipient: Address,
    ) -> Bytes {
        // Bancor V3 uses trade function on the network contract
        // For simplicity, we encode a generic swap call that the Bancor pool understands
        // swap(address tokenFrom, address tokenTo, uint256 amount, uint256 minReturn, address target)
        let selector = &keccak256("swap(address,address,uint256,uint256,address)".as_bytes())[..4];
        let params =
            (token_in, token_out, amount_in, min_amount_out, recipient).abi_encode_params();
        let mut out = Vec::with_capacity(4 + params.len());
        out.extend_from_slice(selector);
        out.extend_from_slice(&params);
        Bytes::from(out)
    }
}
