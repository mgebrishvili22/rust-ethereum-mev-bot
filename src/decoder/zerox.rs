//! 0x Exchange Proxy + Paraswap decoder
//!
//! 0x Exchange Proxy:
//!   - transformERC20(inputToken, outputToken, inputTokenAmount, minOutputTokenAmount, transformations)
//!     selector 0x415565b0
//!
//! Paraswap V5:
//!   - simpleSwap(SimpleData)  selector 0x54e3f31b

use crate::decoder::types::TradeIntent;
use alloy::primitives::{Address, U256};
use alloy::sol_types::SolCall;

alloy::sol! {
    // 0x transformERC20
    struct Transformation {
        uint32 deploymentNonce;
        bytes data;
    }
    function transformERC20(address inputToken, address outputToken, uint256 inputTokenAmount, uint256 minOutputTokenAmount, Transformation[] calldata transformations) external payable returns (uint256 outputTokenAmount);

    // Paraswap V5 simpleSwap
    struct SimpleData {
        address fromToken;
        address toToken;
        uint256 fromAmount;
        uint256 toAmount;
        uint256 expectedAmount;
        address[] callees;
        bytes exchangeData;
        uint256[] startIndexes;
        uint256[] values;
        address payable beneficiary;
        address payable partner;
        uint256 feePercent;
        bytes permit;
        uint256 deadline;
        bytes16 uuid;
    }
    function simpleSwap(SimpleData calldata data) external payable returns (uint256 receivedAmount);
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

pub struct ZeroXDecoder;

impl ZeroXDecoder {
    pub fn decode(input: &[u8]) -> Option<TradeIntent> {
        if input.len() < 4 {
            return None;
        }

        // 0x transformERC20 - 0x415565b0
        if let Ok(call) = transformERC20Call::abi_decode(input) {
            let src = normalize_token(call.inputToken);
            let dst = normalize_token(call.outputToken);
            if src != dst {
                return Some(TradeIntent {
                    token_in: src,
                    token_out: dst,
                    amount_in: call.inputTokenAmount,
                    min_amount_out: call.minOutputTokenAmount,
                    path: vec![src, dst],
                    recipient: Address::ZERO,
                    deadline: None,
                });
            }
        }

        // Paraswap V5 simpleSwap - 0x54e3f31b
        if let Ok(call) = simpleSwapCall::abi_decode(input) {
            let src = normalize_token(call.data.fromToken);
            let dst = normalize_token(call.data.toToken);
            if src != dst {
                return Some(TradeIntent {
                    token_in: src,
                    token_out: dst,
                    amount_in: call.data.fromAmount,
                    min_amount_out: call.data.toAmount,
                    path: vec![src, dst],
                    recipient: if call.data.beneficiary != Address::ZERO {
                        call.data.beneficiary
                    } else {
                        Address::ZERO
                    },
                    deadline: Some(call.data.deadline),
                });
            }
        }

        // Paraswap V5 multiSwap - 0x5f575529
        // multiSwap(SellData) where SellData is complex; extract fromToken/toToken from raw bytes
        if input.len() >= 4 + 32 {
            let selector = u32::from_be_bytes([input[0], input[1], input[2], input[3]]);
            if selector == 0x5f575529 {
                // SellData struct is dynamic, starts at an offset
                // Read offset to SellData
                let data_off =
                    u64::from_be_bytes(input[4 + 24..4 + 32].try_into().unwrap_or_default())
                        as usize;
                let data_start = 4 + data_off;
                // SellData: fromToken(32) + fromAmount(32) + toAmount(32) + expectedAmount(32) +
                //           beneficiary(32) + path_offset(32) + ...
                // path contains: to, from, exchanges, etc.
                if data_start + 6 * 32 <= input.len() {
                    let from_token = Address::from_slice(&input[data_start + 12..data_start + 32]);
                    let from_amount = U256::from_be_bytes::<32>(
                        input[data_start + 32..data_start + 64]
                            .try_into()
                            .unwrap_or_default(),
                    );
                    let to_amount = U256::from_be_bytes::<32>(
                        input[data_start + 64..data_start + 96]
                            .try_into()
                            .unwrap_or_default(),
                    );
                    // beneficiary at data_start+128
                    // path offset at data_start+160
                    let path_off_raw = u64::from_be_bytes(
                        input[data_start + 5 * 32 + 24..data_start + 6 * 32]
                            .try_into()
                            .unwrap_or_default(),
                    ) as usize;
                    let path_start = data_start + path_off_raw;
                    // path array: length(32), then each element is an offset to a Route struct
                    // Route struct: to(address), totalNetworkFee(uint256), adapters_offset
                    // To get the final toToken, read the last route's "to" field
                    if path_start + 32 <= input.len() {
                        let path_len = u64::from_be_bytes(
                            input[path_start + 24..path_start + 32]
                                .try_into()
                                .unwrap_or_default(),
                        ) as usize;
                        // Read last route's offset to get toToken
                        if path_len > 0 && path_start + 32 + path_len * 32 <= input.len() {
                            let last_route_off_raw = u64::from_be_bytes(
                                input[path_start + 32 + (path_len - 1) * 32 + 24
                                    ..path_start + 32 + path_len * 32]
                                    .try_into()
                                    .unwrap_or_default(),
                            ) as usize;
                            let last_route_start = path_start + 32 + last_route_off_raw;
                            if last_route_start + 32 <= input.len() {
                                let to_token = Address::from_slice(
                                    &input[last_route_start + 12..last_route_start + 32],
                                );
                                let src = normalize_token(from_token);
                                let dst = normalize_token(to_token);
                                if src != dst && !from_amount.is_zero() {
                                    return Some(TradeIntent {
                                        token_in: src,
                                        token_out: dst,
                                        amount_in: from_amount,
                                        min_amount_out: to_amount,
                                        path: vec![src, dst],
                                        recipient: Address::ZERO,
                                        deadline: None,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        None
    }
}
