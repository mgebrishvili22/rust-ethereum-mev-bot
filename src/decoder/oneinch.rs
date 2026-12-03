//! 1inch V5/V6 AggregationRouter decoder
//!
//! Supports:
//!   - swap(executor, desc, permit, data)           selector 0x12aa3caf
//!   - unoswapTo(recipient, srcToken, amount, minReturn, pools)
//!   - unoswap(srcToken, amount, minReturn, pools)
//!   - clipperSwap / clipperSwapTo

use crate::decoder::types::TradeIntent;
use alloy::primitives::{Address, U256};
use alloy::sol_types::SolCall;

alloy::sol! {
    struct SwapDescription {
        address srcToken;
        address dstToken;
        address srcReceiver;
        address dstReceiver;
        uint256 amount;
        uint256 minReturnAmount;
        uint256 flags;
    }
    function swap(address executor, SwapDescription calldata desc, bytes calldata permit, bytes calldata data) external payable returns (uint256 returnAmount, uint256 spentAmount);

    function unoswap(address srcToken, uint256 amount, uint256 minReturn, uint256[] calldata pools) external payable returns (uint256 returnAmount);

    function unoswapTo(address recipient, address srcToken, uint256 amount, uint256 minReturn, uint256[] calldata pools) external payable returns (uint256 returnAmount);

    function clipperSwap(address clipperExchange, address srcToken, address dstToken, uint256 inputAmount, uint256 outputAmount, uint256 goodUntil, bytes32 r, bytes32 vs) external payable returns (uint256 returnAmount);

    function clipperSwapTo(address clipperExchange, address recipient, address srcToken, address dstToken, uint256 inputAmount, uint256 outputAmount, uint256 goodUntil, bytes32 r, bytes32 vs) external payable returns (uint256 returnAmount);
}

const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const ETH_SENTINEL: Address =
    alloy::primitives::address!("EeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");

fn normalize_token(addr: Address) -> Address {
    if addr == ETH_SENTINEL || addr == Address::ZERO {
        WETH
    } else {
        addr
    }
}

pub struct OneInchDecoder;

impl OneInchDecoder {
    pub fn decode(input: &[u8]) -> Option<TradeIntent> {
        if input.len() < 4 {
            return None;
        }

        // swap(executor, desc, permit, data) - 0x12aa3caf
        if let Ok(call) = swapCall::abi_decode(input) {
            let src = normalize_token(call.desc.srcToken);
            let dst = normalize_token(call.desc.dstToken);
            if src != dst {
                return Some(TradeIntent {
                    token_in: src,
                    token_out: dst,
                    amount_in: call.desc.amount,
                    min_amount_out: call.desc.minReturnAmount,
                    path: vec![src, dst],
                    recipient: call.desc.dstReceiver,
                    deadline: None,
                });
            }
        }

        // unoswapTo - 0xe2c95c82
        if let Ok(call) = unoswapToCall::abi_decode(input) {
            let src = normalize_token(call.srcToken);
            // Skip when src == WETH: output token is in pools[] which we cannot decode here
            if src != WETH {
                return Some(TradeIntent {
                    token_in: src,
                    token_out: WETH,
                    amount_in: call.amount,
                    min_amount_out: call.minReturn,
                    path: vec![src, WETH],
                    recipient: call.recipient,
                    deadline: None,
                });
            }
        }

        // unoswap - 0x0502b1c5
        if let Ok(call) = unoswapCall::abi_decode(input) {
            let src = normalize_token(call.srcToken);
            if src != WETH {
                return Some(TradeIntent {
                    token_in: src,
                    token_out: WETH,
                    amount_in: call.amount,
                    min_amount_out: call.minReturn,
                    path: vec![src, WETH],
                    recipient: Address::ZERO,
                    deadline: None,
                });
            }
        }

        // clipperSwap - 0xb0431182
        if let Ok(call) = clipperSwapCall::abi_decode(input) {
            let src = normalize_token(call.srcToken);
            let dst = normalize_token(call.dstToken);
            if src != dst {
                return Some(TradeIntent {
                    token_in: src,
                    token_out: dst,
                    amount_in: call.inputAmount,
                    min_amount_out: call.outputAmount,
                    path: vec![src, dst],
                    recipient: Address::ZERO,
                    deadline: None,
                });
            }
        }

        // clipperSwapTo - 0x093d4fa5
        if let Ok(call) = clipperSwapToCall::abi_decode(input) {
            let src = normalize_token(call.srcToken);
            let dst = normalize_token(call.dstToken);
            if src != dst {
                return Some(TradeIntent {
                    token_in: src,
                    token_out: dst,
                    amount_in: call.inputAmount,
                    min_amount_out: call.outputAmount,
                    path: vec![src, dst],
                    recipient: call.recipient,
                    deadline: None,
                });
            }
        }

        // === Fallback: Manual selector-based extraction ===
        let selector = u32::from_be_bytes([input[0], input[1], input[2], input[3]]);

        #[allow(clippy::unusual_byte_groupings)]
        match selector {
            // 1inch V5/V6 swap variants - extract from raw bytes if ABI decode failed
            0x12aa3caf => {
                // swap(address executor, SwapDescription calldata desc, bytes permit, bytes data)
                // SwapDescription is all-static (7 fields) -> encoded INLINE
                // Layout: selector(4) + executor(32) + desc.srcToken(32) + desc.dstToken(32) +
                //         desc.srcReceiver(32) + desc.dstReceiver(32) + desc.amount(32) +
                //         desc.minReturnAmount(32) + desc.flags(32) + permit_off(32) + data_off(32)
                if input.len() >= 4 + 32 + 7 * 32 {
                    // Inline encoding: srcToken at byte 36, dstToken at byte 68
                    let src = Address::from_slice(&input[4 + 32 + 12..4 + 32 + 32]); // byte 48..68
                    let dst = Address::from_slice(&input[4 + 64 + 12..4 + 64 + 32]); // byte 80..100
                    let amount = U256::from_be_bytes::<32>(
                        input[4 + 32 + 4 * 32..4 + 32 + 5 * 32]
                            .try_into()
                            .unwrap_or_default(),
                    ); // byte 164..196
                    let min_ret = U256::from_be_bytes::<32>(
                        input[4 + 32 + 5 * 32..4 + 32 + 6 * 32]
                            .try_into()
                            .unwrap_or_default(),
                    ); // byte 196..228
                    let src = normalize_token(src);
                    let dst = normalize_token(dst);
                    if src != dst && !amount.is_zero() {
                        return Some(TradeIntent {
                            token_in: src,
                            token_out: dst,
                            amount_in: amount,
                            min_amount_out: min_ret,
                            path: vec![src, dst],
                            recipient: Address::ZERO,
                            deadline: None,
                        });
                    }
                }
            }
            0xe21fd0e9 => {
                // 1inch V6 swap - more complex struct layout
                // swap((address,address,bytes,(address,address,address[],uint256[],address[],uint256[],address,uint256,uint256,uint256,bytes),bytes))
                // Try to extract srcToken and dstToken from the nested struct
                if input.len() >= 4 + 32 + 32 + 32 + 32 {
                    // The outer tuple has: address executor(32), address srcToken(32?), bytes calldata offset, SwapDescriptionV6 offset, bytes permit offset
                    // Actually these are dynamic, so we need to read offsets
                    // Simpler approach: the desc sub-struct's srcToken and dstToken are the first two address fields
                    // Just scan for the desc offset and read
                    let outer_offset = u64::from_be_bytes(
                        input[4 + 3 * 32 + 24..4 + 4 * 32]
                            .try_into()
                            .unwrap_or_default(),
                    ) as usize;
                    let desc_start = 4 + outer_offset;
                    if desc_start + 2 * 32 <= input.len() {
                        let src = Address::from_slice(&input[desc_start + 12..desc_start + 32]);
                        let dst =
                            Address::from_slice(&input[desc_start + 32 + 12..desc_start + 64]);
                        let src = normalize_token(src);
                        let dst = normalize_token(dst);
                        // Try to find amount - usually at offset +7*32 from desc_start
                        let amount = if desc_start + 8 * 32 <= input.len() {
                            U256::from_be_bytes::<32>(
                                input[desc_start + 7 * 32..desc_start + 8 * 32]
                                    .try_into()
                                    .unwrap_or_default(),
                            )
                        } else {
                            U256::ZERO
                        };
                        let min_ret = if desc_start + 9 * 32 <= input.len() {
                            U256::from_be_bytes::<32>(
                                input[desc_start + 8 * 32..desc_start + 9 * 32]
                                    .try_into()
                                    .unwrap_or_default(),
                            )
                        } else {
                            U256::ZERO
                        };
                        if src != dst && !amount.is_zero() {
                            return Some(TradeIntent {
                                token_in: src,
                                token_out: dst,
                                amount_in: amount,
                                min_amount_out: min_ret,
                                path: vec![src, dst],
                                recipient: Address::ZERO,
                                deadline: None,
                            });
                        }
                    }
                }
            }
            0x0502b1c5 => {
                // unoswap fallback: srcToken(32) + amount(32) + minReturn(32) + pools...
                if input.len() >= 4 + 3 * 32 {
                    let src = Address::from_slice(&input[4 + 12..4 + 32]);
                    let src = normalize_token(src);
                    if src != WETH {
                        let amount = U256::from_be_bytes::<32>(
                            input[4 + 32..4 + 64].try_into().unwrap_or_default(),
                        );
                        let min_ret = U256::from_be_bytes::<32>(
                            input[4 + 64..4 + 96].try_into().unwrap_or_default(),
                        );
                        if !amount.is_zero() {
                            return Some(TradeIntent {
                                token_in: src,
                                token_out: WETH,
                                amount_in: amount,
                                min_amount_out: min_ret,
                                path: vec![src, WETH],
                                recipient: Address::ZERO,
                                deadline: None,
                            });
                        }
                    }
                }
            }
            _ => {}
        }

        None
    }
}
