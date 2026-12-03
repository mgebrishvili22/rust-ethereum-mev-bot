//! Kyber Network / KyberSwap decoder
//!
//! KyberDmmRouter:
//!   - swapExactTokensForTokens(uint256 amountIn, uint256 amountOutMin, address[] calldata path, address to, uint256 deadline)
//!     selector 0x38ed17c9
//!   - swapExactETHForTokens(uint256 amountOutMin, address[] calldata path, address to, uint256 deadline)
//!     selector 0x7ff36ab5
//!   - swapExactTokensForETH(uint256 amountIn, uint256 amountOutMin, address[] calldata path, address to, uint256 deadline)
//!     selector 0x4a25d94a

use crate::decoder::types::TradeIntent;
use alloy::primitives::{Address, U256};
use alloy::sol_types::SolCall;

alloy::sol! {
    // Kyber DMM Router
    function swapExactTokensForTokens(uint256 amountIn, uint256 amountOutMin, address[] calldata path, address to, uint256 deadline) external returns (uint256[] memory amounts);
    function swapExactETHForTokens(uint256 amountOutMin, address[] calldata path, address to, uint256 deadline) external payable returns (uint256[] memory amounts);
    function swapExactTokensForETH(uint256 amountIn, uint256 amountOutMin, address[] calldata path, address to, uint256 deadline) external returns (uint256[] memory amounts);

    // Kyber Elastic / Aggregator
    // swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160 sqrtPriceLimitX96, bytes data)
    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160 sqrtPriceLimitX96, bytes calldata data) external returns (int256 amount0, int256 amount1);
}

const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

fn normalize_token(addr: Address) -> Address {
    if addr == Address::ZERO {
        WETH
    } else {
        addr
    }
}

pub struct KyberDecoder;

impl KyberDecoder {
    pub fn decode(input: &[u8]) -> Option<TradeIntent> {
        if input.len() < 4 {
            return None;
        }

        let selector = u32::from_be_bytes([input[0], input[1], input[2], input[3]]);

        // Kyber DMM swapExactTokensForTokens - 0x38ed17c9
        if selector == 0x38ed17c9 {
            if let Ok(call) = swapExactTokensForTokensCall::abi_decode(input) {
                if call.path.len() >= 2 {
                    return Some(TradeIntent {
                        token_in: normalize_token(call.path[0]),
                        token_out: normalize_token(*call.path.last().unwrap_or(&Address::ZERO)),
                        amount_in: call.amountIn,
                        min_amount_out: call.amountOutMin,
                        path: call.path.iter().copied().map(normalize_token).collect(),
                        recipient: call.to,
                        deadline: Some(U256::from(call.deadline)),
                    });
                }
            }
        }

        // swapExactETHForTokens - 0x7ff36ab5
        if selector == 0x7ff36ab5 {
            if let Ok(call) = swapExactETHForTokensCall::abi_decode(input) {
                if call.path.len() >= 2 {
                    return Some(TradeIntent {
                        token_in: WETH,
                        token_out: normalize_token(*call.path.last().unwrap_or(&Address::ZERO)),
                        amount_in: U256::ZERO,
                        min_amount_out: call.amountOutMin,
                        path: call.path.iter().copied().map(normalize_token).collect(),
                        recipient: call.to,
                        deadline: Some(U256::from(call.deadline)),
                    });
                }
            }
        }

        // swapExactTokensForETH - 0x4a25d94a
        if selector == 0x4a25d94a {
            if let Ok(call) = swapExactTokensForETHCall::abi_decode(input) {
                if call.path.len() >= 2 {
                    return Some(TradeIntent {
                        token_in: normalize_token(call.path[0]),
                        token_out: WETH,
                        amount_in: call.amountIn,
                        min_amount_out: call.amountOutMin,
                        path: call.path.iter().copied().map(normalize_token).collect(),
                        recipient: call.to,
                        deadline: Some(U256::from(call.deadline)),
                    });
                }
            }
        }

        // swap - 0xac9650d8 (Kyber Elastic)
        if selector == 0xac9650d8 {
            if let Ok(call) = swapCall::abi_decode(input) {
                let amount_abs = if call.amountSpecified < alloy::primitives::I256::ZERO {
                    call.amountSpecified.checked_neg().unwrap_or(alloy::primitives::I256::ZERO)
                } else {
                    call.amountSpecified
                };
                
                let amount_u256 = U256::from_be_slice(&amount_abs.to_be_bytes::<32>());

                return Some(TradeIntent {
                    token_in: Address::ZERO, // Token in/out not directly in params for Elastic pool swap
                    token_out: Address::ZERO, // Needs pool state to determine
                    amount_in: if call.amountSpecified > alloy::primitives::I256::ZERO { amount_u256 } else { U256::ZERO },
                    min_amount_out: if call.amountSpecified < alloy::primitives::I256::ZERO { amount_u256 } else { U256::ZERO },
                    path: vec![],
                    recipient: call.recipient,
                    deadline: None,
                });
            }
        }

        None
    }
}
