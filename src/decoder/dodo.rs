//! DODO V2 / DODO Proxy decoder
//!
//! DODO V2:
//!   - swap(uint256 amountIn, uint256 minAmountOut, address[] route, bool direction)
//!     selector 0x5e0b947e

use crate::decoder::types::TradeIntent;
use alloy::primitives::{Address, U256};

const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

fn normalize_token(addr: Address) -> Address {
    if addr == Address::ZERO {
        WETH
    } else {
        addr
    }
}

pub struct DodoDecoder;

impl DodoDecoder {
    pub fn decode(input: &[u8]) -> Option<TradeIntent> {
        if input.len() < 4 + 96 {
            return None;
        }

        let selector = u32::from_be_bytes([input[0], input[1], input[2], input[3]]);

        // DODO V2 swap - 0x5e0b947e
        // Parsing: amountIn (32), minAmountOut (32), route[] offset (32), direction (1 + padding)
        if selector == 0x5e0b947e {
            let mut amount_arr = [0u8; 32];
            let mut min_out_arr = [0u8; 32];
            let mut offset_arr = [0u8; 32];
            amount_arr.copy_from_slice(&input[4..36]);
            min_out_arr.copy_from_slice(&input[36..68]);
            offset_arr.copy_from_slice(&input[68..100]);
            let amount_in = U256::from_be_bytes::<32>(amount_arr);
            let min_amount_out = U256::from_be_bytes::<32>(min_out_arr);
            let route_offset = U256::from_be_bytes::<32>(offset_arr).to::<usize>();

            if amount_in.is_zero() {
                return None;
            }

            // Parse route array starting at route_offset
            let route_start = 4 + route_offset;
            if route_start + 32 > input.len() {
                return None;
            }

            let mut route_len_arr = [0u8; 32];
            route_len_arr.copy_from_slice(&input[route_start..route_start + 32]);
            let route_len = U256::from_be_bytes::<32>(route_len_arr).to::<usize>();

            if route_len < 2 {
                return None;
            }

            // Read first and last address from route
            let first_addr_offset = route_start + 32;
            if first_addr_offset + 32 > input.len() {
                return None;
            }
            let token_in = normalize_token(Address::from_slice(
                &input[first_addr_offset + 12..first_addr_offset + 32],
            ));

            let last_addr_offset = first_addr_offset + (route_len - 1) * 32;
            if last_addr_offset + 32 > input.len() {
                return None;
            }
            let token_out = normalize_token(Address::from_slice(
                &input[last_addr_offset + 12..last_addr_offset + 32],
            ));

            return Some(TradeIntent {
                token_in,
                token_out,
                amount_in,
                min_amount_out,
                path: vec![token_in, token_out],
                recipient: Address::ZERO,
                deadline: None,
            });
        }

        None
    }
}
