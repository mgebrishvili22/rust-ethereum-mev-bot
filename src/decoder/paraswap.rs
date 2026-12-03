//! Paraswap V5 decoder
//!
//! More comprehensive decoder than the one in zerox.rs
//!
//! Main functions:
//!   - simpleSwap(SimpleData) - 0x54e3f31b
//!   - multiSwap(SellData) - 0x5f575529
//!   - megaSwap(MegaSwapSellData) - 0x6074484e
//!   - buy(SwapBuyData) - 0x09d571d7
//!   - getDexBalance() - 0x4b5d61ce

use crate::decoder::types::TradeIntent;
use alloy::primitives::{Address, U256};
use alloy::sol_types::SolCall;

alloy::sol! {
    // SimpleSwap - single hop swap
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

    // MultiSwap - multi hop via adapters
    struct SellData {
        address fromToken;
        address toToken;
        uint256 fromAmount;
        uint256 toAmount;
        uint256 expectedAmount;
        address[] callees;
        bytes[] exchangeData;
        uint256[] startIndexes;
        uint256[] values;
        address payable beneficiary;
        address payable partner;
        uint256 feePercent;
        bytes permit;
        uint256 deadline;
        bytes16 uuid;
    }
    function multiSwap(SellData calldata data) external payable returns (uint256 receivedAmount);

    // MegaSwap - even more flexible
    struct MegaSwapSellData {
        address fromToken;
        address toToken;
        uint256 fromAmount;
        uint256 toAmount;
        uint256 expectedAmount;
        address[] callees;
        bytes[] exchangeData;
        uint256[] startIndexes;
        uint256[] values;
        address payable beneficiary;
        address payable partner;
        uint256 feePercent;
        bytes permit;
        uint256 deadline;
        bytes16 uuid;
        uint256[] v;
        bytes32[] r;
        bytes32[] s;
    }
    function megaSwap(MegaSwapSellData calldata data) external payable returns (uint256 receivedAmount);

    // Buy - exact output swap
    struct SwapBuyData {
        address fromToken;
        address toToken;
        uint256 fromAmount;
        uint256 toAmount;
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
    function buy(SwapBuyData calldata data) external payable returns (uint256 receivedAmount);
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

pub struct ParaswapDecoder;

impl ParaswapDecoder {
    pub fn decode(input: &[u8]) -> Option<TradeIntent> {
        if input.len() < 4 {
            return None;
        }

        let selector = u32::from_be_bytes([input[0], input[1], input[2], input[3]]);

        // simpleSwap - 0x54e3f31b
        if selector == 0x54e3f31b {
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
                        deadline: Some(U256::from(call.data.deadline)),
                    });
                }
            }
        }

        // multiSwap - 0x5f575529
        if selector == 0x5f575529 {
            if let Ok(call) = multiSwapCall::abi_decode(input) {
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
                        deadline: Some(U256::from(call.data.deadline)),
                    });
                }
            }
        }

        // megaSwap - 0x6074484e
        if selector == 0x6074484e {
            if let Ok(call) = megaSwapCall::abi_decode(input) {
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
                        deadline: Some(U256::from(call.data.deadline)),
                    });
                }
            }
        }

        // buy - 0x09d571d7 (exact output swap)
        if selector == 0x09d571d7 {
            if let Ok(call) = buyCall::abi_decode(input) {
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
                        deadline: Some(U256::from(call.data.deadline)),
                    });
                }
            }
        }

        None
    }
}
