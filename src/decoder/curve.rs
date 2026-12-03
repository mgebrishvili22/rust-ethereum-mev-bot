//! Curve Router / StableSwap decoder
//!
//! Curve Router:
//!   - exchange(uint256 i, uint256 j, uint256 dx, uint256 min_dy)
//!     selector 0x3cb464ba
//!   - exchange_underlying(uint256 i, uint256 j, uint256 dx, uint256 min_dy)
//!     selector 0xfc6b5d8e

use crate::decoder::types::TradeIntent;
use alloy::primitives::{Address, U256};

const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const CRV: Address = alloy::primitives::address!("D533a949740bb3306d119CC777fa900bA034cd52");

fn normalize_token(addr: Address) -> Address {
    if addr == Address::ZERO {
        WETH
    } else {
        addr
    }
}

pub struct CurveDecoder;

impl CurveDecoder {
    pub fn decode(input: &[u8]) -> Option<TradeIntent> {
        if input.len() < 4 + 128 {
            return None;
        }

        let selector = u32::from_be_bytes([input[0], input[1], input[2], input[3]]);

        // exchange - 0x3cb464ba
        if selector == 0x3cb464ba {
            // Parse: dx (32 bytes), min_dy (32 bytes)
            let mut dx_arr = [0u8; 32];
            let mut min_dy_arr = [0u8; 32];
            dx_arr.copy_from_slice(&input[4..36]);
            min_dy_arr.copy_from_slice(&input[36..68]);
            let dx = U256::from_be_bytes::<32>(dx_arr);
            let min_dy = U256::from_be_bytes::<32>(min_dy_arr);
            if dx.is_zero() {
                return None;
            }
            return Some(TradeIntent {
                token_in: CRV,
                token_out: CRV,
                amount_in: dx,
                min_amount_out: min_dy,
                path: vec![CRV, CRV],
                recipient: Address::ZERO,
                deadline: None,
            });
        }

        // exchange_underlying - 0xfc6b5d8e
        if selector == 0xfc6b5d8e {
            let mut dx_arr = [0u8; 32];
            let mut min_dy_arr = [0u8; 32];
            dx_arr.copy_from_slice(&input[4..36]);
            min_dy_arr.copy_from_slice(&input[36..68]);
            let dx = U256::from_be_bytes::<32>(dx_arr);
            let min_dy = U256::from_be_bytes::<32>(min_dy_arr);
            if dx.is_zero() {
                return None;
            }
            return Some(TradeIntent {
                token_in: CRV,
                token_out: CRV,
                amount_in: dx,
                min_amount_out: min_dy,
                path: vec![CRV, CRV],
                recipient: Address::ZERO,
                deadline: None,
            });
        }

        None
    }
}
