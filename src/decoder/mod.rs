pub mod balancer;
pub mod curve;
pub mod dodo;
pub mod kyber;
pub mod oneinch;
pub mod paraswap;
pub mod types;
pub mod universal_router;
pub mod zerox;

use alloy::primitives::{Address, U256};
use alloy::sol_types::SolCall;

use crate::decoder::balancer::BalancerDecoder;
use crate::decoder::curve::CurveDecoder;
use crate::decoder::dodo::DodoDecoder;
use crate::decoder::kyber::KyberDecoder;
use crate::decoder::oneinch::OneInchDecoder;
use crate::decoder::paraswap::ParaswapDecoder;
use crate::decoder::types::TradeIntent;
use crate::decoder::universal_router::UniversalRouterDecoder;
use crate::decoder::zerox::ZeroXDecoder;

alloy::sol! {
    // Uniswap V2 router family
    function swapExactTokensForTokens(uint amountIn, uint amountOutMin, address[] calldata path, address to, uint deadline) external returns (uint[] memory amounts);
    function swapTokensForExactTokens(uint amountOut, uint amountInMax, address[] calldata path, address to, uint deadline) external returns (uint[] memory amounts);
    function swapExactETHForTokens(uint amountOutMin, address[] calldata path, address to, uint deadline) external payable returns (uint[] memory amounts);
    function swapExactTokensForETH(uint amountIn, uint amountOutMin, address[] calldata path, address to, uint deadline) external returns (uint[] memory amounts);
    function swapTokensForExactETH(uint amountOut, uint amountInMax, address[] calldata path, address to, uint deadline) external returns (uint[] memory amounts);
    function swapETHForExactTokens(uint amountOut, address[] calldata path, address to, uint deadline) external payable returns (uint[] memory amounts);
    function swapExactTokensForTokensSupportingFeeOnTransferTokens(uint amountIn, uint amountOutMin, address[] calldata path, address to, uint deadline) external;
    function swapExactETHForTokensSupportingFeeOnTransferTokens(uint amountOutMin, address[] calldata path, address to, uint deadline) external payable;
    function swapExactTokensForETHSupportingFeeOnTransferTokens(uint amountIn, uint amountOutMin, address[] calldata path, address to, uint deadline) external;
}

alloy::sol! {
    // Uniswap V3 router family
    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 deadline;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 sqrtPriceLimitX96;
    }
    function exactInputSingle(ExactInputSingleParams calldata params) external payable returns (uint256 amountOut);

    struct ExactInputParams {
        bytes path;
        address recipient;
        uint256 deadline;
        uint256 amountIn;
        uint256 amountOutMinimum;
    }
    function exactInput(ExactInputParams calldata params) external payable returns (uint256 amountOut);

    struct ExactOutputSingleParams {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 deadline;
        uint256 amountOut;
        uint256 amountInMaximum;
        uint160 sqrtPriceLimitX96;
    }
    function exactOutputSingle(ExactOutputSingleParams calldata params) external payable returns (uint256 amountIn);

    struct ExactOutputParams {
        bytes path;
        address recipient;
        uint256 deadline;
        uint256 amountOut;
        uint256 amountInMaximum;
    }
    function exactOutput(ExactOutputParams calldata params) external payable returns (uint256 amountIn);
}

alloy::sol! {
    // SwapRouter02 multicall wrappers
    struct ExactInputSingleParams02 {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 sqrtPriceLimitX96;
    }
    function exactInputSingle02(ExactInputSingleParams02 calldata params) external payable returns (uint256 amountOut);
    function multicall_deadline(uint256 deadline, bytes[] calldata data) external payable returns (bytes[] memory results);
    function multicall_prevblock(bytes32 previousBlockhash, bytes[] calldata data) external payable returns (bytes[] memory results);
    function multicall_plain(bytes[] calldata data) external payable returns (bytes[] memory results);
}

alloy::sol! {
    // ERC20 family for basic transfer visibility
    function transfer(address to, uint256 value) external returns (bool);
    function transferFrom(address from, address to, uint256 value) external returns (bool);
}

const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

// Standard selectors to ignore (Noise Reduction)
const SELECTOR_TRANSFER: u32 = 0xa9059cbb;
const SELECTOR_APPROVE: u32 = 0x095ea7b3;
const SELECTOR_TRANSFER_FROM: u32 = 0x23b872dd;

pub struct DeepDecoder;

impl DeepDecoder {
    /// Backward-compatible entrypoint used across the codebase.
    pub fn decode(input: &[u8]) -> Option<TradeIntent> {
        Self::decode_with_context(input, None, U256::ZERO)
    }

    /// Context-aware decode (router/to + msg.value) for more accurate intent extraction.
    pub fn decode_with_context(
        input: &[u8],
        tx_to: Option<Address>,
        tx_value: U256,
    ) -> Option<TradeIntent> {
        if input.len() < 4 {
            return None;
        }

        let selector = u32::from_be_bytes([input[0], input[1], input[2], input[3]]);

        // Noise Suppression: immediately return None for standard ERC20 noise
        if selector == SELECTOR_TRANSFER || selector == SELECTOR_APPROVE || selector == SELECTOR_TRANSFER_FROM {
            return None;
        }

        if let Some(intent) = Self::try_multicall_decode(input) {
            return Some(intent);
        }

        if let Some(intent) = UniversalRouterDecoder::decode(input) {
            return Some(intent);
        }
        if let Some(intent) = OneInchDecoder::decode(input) {
            return Some(intent);
        }
        if let Some(intent) = ZeroXDecoder::decode(input) {
            return Some(intent);
        }

        // New decoders: Balancer, Curve, Dodo, Kyber, Paraswap
        if let Some(intent) = BalancerDecoder::decode(input) {
            return Some(intent);
        }
        if let Some(intent) = CurveDecoder::decode(input) {
            return Some(intent);
        }
        if let Some(intent) = DodoDecoder::decode(input) {
            return Some(intent);
        }
        if let Some(intent) = KyberDecoder::decode(input) {
            return Some(intent);
        }
        if let Some(intent) = ParaswapDecoder::decode(input) {
            return Some(intent);
        }

        if let Ok(call) = swapExactTokensForTokensCall::abi_decode(input) {
            if call.path.len() >= 2 {
                let token_in = call.path[0];
                let token_out = *call.path.last()?;
                if token_in == token_out {
                    return None;
                }
                return Some(TradeIntent {
                    token_in,
                    token_out,
                    amount_in: call.amountIn,
                    min_amount_out: call.amountOutMin,
                    path: call.path.clone(),
                    recipient: call.to,
                    deadline: Some(call.deadline),
                });
            }
        }

        if let Ok(call) = swapTokensForExactTokensCall::abi_decode(input) {
            if call.path.len() >= 2 {
                let token_in = call.path[0];
                let token_out = *call.path.last()?;
                if token_in == token_out {
                    return None;
                }
                return Some(TradeIntent {
                    token_in,
                    token_out,
                    amount_in: call.amountInMax,
                    min_amount_out: call.amountOut,
                    path: call.path,
                    recipient: call.to,
                    deadline: Some(call.deadline),
                });
            }
        }

        if let Ok(call) = swapExactETHForTokensCall::abi_decode(input) {
            if call.path.len() >= 2 {
                let token_out = *call.path.last()?;
                if token_out == WETH {
                    return None;
                }
                return Some(TradeIntent {
                    token_in: WETH,
                    token_out,
                    amount_in: tx_value,
                    min_amount_out: call.amountOutMin,
                    path: call.path,
                    recipient: call.to,
                    deadline: Some(call.deadline),
                });
            }
        }

        if let Ok(call) = swapExactTokensForETHCall::abi_decode(input) {
            if call.path.len() >= 2 {
                let token_in = call.path[0];
                if token_in == WETH {
                    return None;
                }
                return Some(TradeIntent {
                    token_in,
                    token_out: WETH,
                    amount_in: call.amountIn,
                    min_amount_out: call.amountOutMin,
                    path: call.path,
                    recipient: call.to,
                    deadline: Some(call.deadline),
                });
            }
        }

        if let Ok(call) = swapTokensForExactETHCall::abi_decode(input) {
            if call.path.len() >= 2 {
                let token_in = call.path[0];
                if token_in == WETH {
                    return None;
                }
                return Some(TradeIntent {
                    token_in,
                    token_out: WETH,
                    amount_in: call.amountInMax,
                    min_amount_out: call.amountOut,
                    path: call.path,
                    recipient: call.to,
                    deadline: Some(call.deadline),
                });
            }
        }

        if let Ok(call) = swapETHForExactTokensCall::abi_decode(input) {
            if call.path.len() >= 2 {
                let token_out = *call.path.last()?;
                if token_out == WETH {
                    return None;
                }
                return Some(TradeIntent {
                    token_in: WETH,
                    token_out,
                    amount_in: tx_value,
                    min_amount_out: call.amountOut,
                    path: call.path,
                    recipient: call.to,
                    deadline: Some(call.deadline),
                });
            }
        }

        if let Ok(call) =
            swapExactTokensForTokensSupportingFeeOnTransferTokensCall::abi_decode(input)
        {
            if call.path.len() >= 2 {
                return Some(TradeIntent {
                    token_in: call.path[0],
                    token_out: *call.path.last()?,
                    amount_in: call.amountIn,
                    min_amount_out: call.amountOutMin,
                    path: call.path,
                    recipient: call.to,
                    deadline: Some(call.deadline),
                });
            }
        }

        if let Ok(call) =
            swapExactETHForTokensSupportingFeeOnTransferTokensCall::abi_decode(input)
        {
            if call.path.len() >= 2 {
                return Some(TradeIntent {
                    token_in: WETH,
                    token_out: *call.path.last()?,
                    amount_in: tx_value,
                    min_amount_out: call.amountOutMin,
                    path: call.path,
                    recipient: call.to,
                    deadline: Some(call.deadline),
                });
            }
        }

        if let Ok(call) =
            swapExactTokensForETHSupportingFeeOnTransferTokensCall::abi_decode(input)
        {
            if call.path.len() >= 2 {
                return Some(TradeIntent {
                    token_in: call.path[0],
                    token_out: WETH,
                    amount_in: call.amountIn,
                    min_amount_out: call.amountOutMin,
                    path: call.path,
                    recipient: call.to,
                    deadline: Some(call.deadline),
                });
            }
        }

        if let Ok(call) = exactInputSingleCall::abi_decode(input) {
            return Some(TradeIntent {
                token_in: call.params.tokenIn,
                token_out: call.params.tokenOut,
                amount_in: call.params.amountIn,
                min_amount_out: call.params.amountOutMinimum,
                path: vec![call.params.tokenIn, call.params.tokenOut],
                recipient: call.params.recipient,
                deadline: Some(call.params.deadline),
            });
        }

        if let Ok(call) = exactInputCall::abi_decode(input) {
            if let Some((token_in, token_out, path)) =
                UniversalRouterDecoder::decode_v3_path(&call.params.path)
            {
                return Some(TradeIntent {
                    token_in,
                    token_out,
                    amount_in: call.params.amountIn,
                    min_amount_out: call.params.amountOutMinimum,
                    path,
                    recipient: call.params.recipient,
                    deadline: Some(call.params.deadline),
                });
            }
        }

        if let Ok(call) = exactOutputSingleCall::abi_decode(input) {
            return Some(TradeIntent {
                token_in: call.params.tokenIn,
                token_out: call.params.tokenOut,
                amount_in: call.params.amountInMaximum,
                min_amount_out: call.params.amountOut,
                path: vec![call.params.tokenIn, call.params.tokenOut],
                recipient: call.params.recipient,
                deadline: Some(call.params.deadline),
            });
        }

        if let Ok(call) = exactOutputCall::abi_decode(input) {
            if let Some((token_out, token_in, mut path)) =
                UniversalRouterDecoder::decode_v3_path(&call.params.path)
            {
                path.reverse();
                return Some(TradeIntent {
                    token_in,
                    token_out,
                    amount_in: call.params.amountInMaximum,
                    min_amount_out: call.params.amountOut,
                    path,
                    recipient: call.params.recipient,
                    deadline: Some(call.params.deadline),
                });
            }
        }

        if let Ok(call) = exactInputSingle02Call::abi_decode(input) {
            return Some(TradeIntent {
                token_in: call.params.tokenIn,
                token_out: call.params.tokenOut,
                amount_in: call.params.amountIn,
                min_amount_out: call.params.amountOutMinimum,
                path: vec![call.params.tokenIn, call.params.tokenOut],
                recipient: call.params.recipient,
                deadline: None,
            });
        }

        None
    }

    fn try_multicall_decode(input: &[u8]) -> Option<TradeIntent> {
        // V37 AUDIT: Priority decoding for UniversalRouter and Kyber multicalls
        if let Ok(call) = multicall_deadlineCall::abi_decode(input) {
            for inner_data in &call.data {
                if let Some(intent) = Self::decode_inner(inner_data) {
                    return Some(intent);
                }
            }
        }

        if let Ok(call) = multicall_prevblockCall::abi_decode(input) {
            for inner_data in &call.data {
                if let Some(intent) = Self::decode_inner(inner_data) {
                    return Some(intent);
                }
            }
        }

        if let Ok(call) = multicall_plainCall::abi_decode(input) {
            for inner_data in &call.data {
                if let Some(intent) = Self::decode_inner(inner_data) {
                    return Some(intent);
                }
            }
        }

        // Added: Explicit Kyber/UniversalRouter generic decoder fallback
        if let Some(intent) = UniversalRouterDecoder::decode(input) {
            return Some(intent);
        }
        if let Some(intent) = KyberDecoder::decode(input) {
            return Some(intent);
        }

        None
    }

    fn decode_inner(input: &[u8]) -> Option<TradeIntent> {
        if input.len() < 4 {
            return None;
        }

        if let Ok(call) = exactInputSingleCall::abi_decode(input) {
            return Some(TradeIntent {
                token_in: call.params.tokenIn,
                token_out: call.params.tokenOut,
                amount_in: call.params.amountIn,
                min_amount_out: call.params.amountOutMinimum,
                path: vec![call.params.tokenIn, call.params.tokenOut],
                recipient: call.params.recipient,
                deadline: Some(call.params.deadline),
            });
        }

        if let Ok(call) = exactInputSingle02Call::abi_decode(input) {
            return Some(TradeIntent {
                token_in: call.params.tokenIn,
                token_out: call.params.tokenOut,
                amount_in: call.params.amountIn,
                min_amount_out: call.params.amountOutMinimum,
                path: vec![call.params.tokenIn, call.params.tokenOut],
                recipient: call.params.recipient,
                deadline: None,
            });
        }

        if let Ok(call) = exactInputCall::abi_decode(input) {
            if let Some((token_in, token_out, path)) =
                UniversalRouterDecoder::decode_v3_path(&call.params.path)
            {
                return Some(TradeIntent {
                    token_in,
                    token_out,
                    amount_in: call.params.amountIn,
                    min_amount_out: call.params.amountOutMinimum,
                    path,
                    recipient: call.params.recipient,
                    deadline: Some(call.params.deadline),
                });
            }
        }

        if let Ok(call) = exactOutputSingleCall::abi_decode(input) {
            return Some(TradeIntent {
                token_in: call.params.tokenIn,
                token_out: call.params.tokenOut,
                amount_in: call.params.amountInMaximum,
                min_amount_out: call.params.amountOut,
                path: vec![call.params.tokenIn, call.params.tokenOut],
                recipient: call.params.recipient,
                deadline: Some(call.params.deadline),
            });
        }

        if let Ok(call) = exactOutputCall::abi_decode(input) {
            if let Some((token_out, token_in, mut path)) =
                UniversalRouterDecoder::decode_v3_path(&call.params.path)
            {
                path.reverse();
                return Some(TradeIntent {
                    token_in,
                    token_out,
                    amount_in: call.params.amountInMaximum,
                    min_amount_out: call.params.amountOut,
                    path,
                    recipient: call.params.recipient,
                    deadline: Some(call.params.deadline),
                });
            }
        }

        None
    }
}
