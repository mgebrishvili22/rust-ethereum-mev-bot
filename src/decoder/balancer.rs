//! Balancer Vault decoder
//!
//! Balancer V2 Vault:
//!   - swap((assetIn, assetOut, userData)[], (principalAsset, returnAsset)[], maxAssetIn, minAssetOut)
//!     selector 0x945b4799
//!
//! Batch Swap:
//!   - batchSwap((kind, assetIn, assetOut, amount, userData)[], swaps[], funds)
//!     selector 0x2e4dbe8c

use crate::decoder::types::TradeIntent;
use alloy::primitives::{Address, U256};
use alloy::sol_types::SolCall;

alloy::sol! {
    // Balancer Vault single swap
    struct SingleSwap {
        bytes32 poolId;
        uint8 kind; // 0 = GIVEN_IN, 1 = GIVEN_OUT
        address assetIn;
        address assetOut;
        uint256 amount;
        bytes userData;
    }
    struct FundManagement {
        address sender;
        bool fromInternalBalance;
        address payable recipient;
        bool toInternalBalance;
    }
    function swap(SingleSwap calldata singleSwap, FundManagement calldata funds, uint256 limit, uint256 deadline) external payable returns (uint256 amountOut);

    // Batch swap
    struct BatchSwapStep {
        bytes32 poolId;
        uint256 assetInIndex;
        uint256 assetOutIndex;
        uint256 amount;
        bytes userData;
    }
    struct Asset {
        address asset;
        uint256 limit;
        uint256 deadline;
        bool useInternalBalance;
    }
    struct BatchSwap {
        uint8 kind;
        BatchSwapStep[] swaps;
        Asset[] assets;
        FundManagement funds;
        int256[] limits;
        uint256 deadline;
    }
    function batchSwap(uint8 kind, BatchSwapStep[] calldata swaps, Asset[] calldata assets, FundManagement calldata funds, int256[] calldata limits, uint256 deadline) external payable returns (int256[] memory assetDeltas);
}

const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

fn normalize_token(addr: Address) -> Address {
    if addr == Address::ZERO {
        WETH
    } else {
        addr
    }
}

pub struct BalancerDecoder;

impl BalancerDecoder {
    pub fn decode(input: &[u8]) -> Option<TradeIntent> {
        if input.len() < 4 {
            return None;
        }

        // Balancer swap - 0x945b4799
        if let Ok(call) = swapCall::abi_decode(input) {
            let src = normalize_token(call.singleSwap.assetIn);
            let dst = normalize_token(call.singleSwap.assetOut);
            if src != dst {
                return Some(TradeIntent {
                    token_in: src,
                    token_out: dst,
                    amount_in: call.singleSwap.amount,
                    min_amount_out: U256::from(call.limit),
                    path: vec![src, dst],
                    recipient: call.funds.recipient,
                    deadline: Some(U256::from(call.deadline)),
                });
            }
        }

        // Batch swap - 0x2e4dbe8c
        if let Ok(call) = batchSwapCall::abi_decode(input) {
            // Find first non-zero amount swap for token pair
            for step in &call.swaps {
                if !step.amount.is_zero() {
                    // Need assets array to map indices to addresses
                    let in_idx = step.assetInIndex.to::<usize>();
                    let out_idx = step.assetOutIndex.to::<usize>();
                    if in_idx < call.assets.len() && out_idx < call.assets.len() {
                        let src = normalize_token(call.assets[in_idx].asset);
                        let dst = normalize_token(call.assets[out_idx].asset);
                        if src != dst {
                            return Some(TradeIntent {
                                token_in: src,
                                token_out: dst,
                                amount_in: step.amount,
                                min_amount_out: U256::ZERO,
                                path: vec![src, dst],
                                recipient: call.funds.recipient,
                                deadline: Some(U256::from(call.deadline)),
                            });
                        }
                    }
                }
            }
        }

        None
    }
}
