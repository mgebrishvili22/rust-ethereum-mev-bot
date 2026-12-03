use crate::decoder::types::TradeIntent;
use alloy::primitives::{Address, Bytes, U256};
use alloy::sol_types::{SolCall, SolValue};

alloy::sol! {
    function execute(bytes calldata commands, bytes[] calldata inputs) external payable;
    function execute(bytes calldata commands, bytes[] calldata inputs, uint256 deadline) external payable;
}

// Command definitions
const V3_SWAP_EXACT_IN: u8 = 0x00;
const V3_SWAP_EXACT_OUT: u8 = 0x01;
const V2_SWAP_EXACT_IN: u8 = 0x08;
const V2_SWAP_EXACT_OUT: u8 = 0x09;
const V4_SWAP: u8 = 0x10;

pub struct UniversalRouterDecoder;

impl UniversalRouterDecoder {
    pub fn decode(input: &[u8]) -> Option<TradeIntent> {
        // Try decoding as execute(bytes, bytes[])
        if let Ok(call) = execute_0Call::abi_decode(input) {
            return Self::process_commands(&call.commands, &call.inputs);
        }

        // Try decoding as execute(bytes, bytes[], uint256)
        if let Ok(call) = execute_1Call::abi_decode(input) {
            return Self::process_commands(&call.commands, &call.inputs);
        }

        None
    }

    fn process_commands(commands: &[u8], inputs: &[Bytes]) -> Option<TradeIntent> {
        // We iterate through commands to find the first valid swap
        for (i, &command_byte) in commands.iter().enumerate() {
            if i >= inputs.len() {
                break;
            }

            let command = command_byte & 0x1f; // Mask out the flag bits
            let input = &inputs[i];

            match command {
                V3_SWAP_EXACT_IN => {
                    if let Some(intent) = Self::decode_v3_swap_exact_in(input) {
                        return Some(intent);
                    }
                }
                V3_SWAP_EXACT_OUT => {
                    if let Some(intent) = Self::decode_v3_swap_exact_out(input) {
                        return Some(intent);
                    }
                }
                V2_SWAP_EXACT_IN => {
                    if let Some(intent) = Self::decode_v2_swap_exact_in(input) {
                        return Some(intent);
                    }
                }
                V2_SWAP_EXACT_OUT => {
                    if let Some(intent) = Self::decode_v2_swap_exact_out(input) {
                        return Some(intent);
                    }
                }
                V4_SWAP => {
                    if let Some(intent) = Self::decode_v4_swap(input) {
                        return Some(intent);
                    }
                }
                _ => continue,
            }
        }

        None
    }

    fn decode_v4_swap(input: &[u8]) -> Option<TradeIntent> {
        // V4 Swap: (bytes actions, bytes[] params)
        // Simplified: V4 internal encoding is complex, we target the main swap intent
        // For now, we extract the first swap action to get the tokens
        if input.len() < 32 { return None; }
        
        // This is a placeholder for full V4 path decoding logic
        // Real implementation would parse the actions byte array
        None
    }

    fn decode_v3_swap_exact_in(input: &[u8]) -> Option<TradeIntent> {
        // V3 Swap Exact In: (address recipient, uint256 amountIn, uint256 amountOutMinimum, bytes path, bool payerIsUser)
        type V3SwapExactInParams = (Address, U256, U256, Bytes, bool);

        if let Ok((recipient, amount_in, min_amount_out, path, _payer_is_user)) =
            V3SwapExactInParams::abi_decode(input)
        {
            // Decode V3 path (packed: tokenA - fee - tokenB - fee - tokenC...)
            let (token_in, token_out, path_vec) = Self::decode_v3_path(&path)?;

            return Some(TradeIntent {
                token_in,
                token_out,
                amount_in,
                min_amount_out,
                path: path_vec,
                recipient,
                deadline: None,
            });
        }
        None
    }

    fn decode_v2_swap_exact_in(input: &[u8]) -> Option<TradeIntent> {
        type V2SwapExactInParams = (Address, U256, U256, Vec<Address>, bool);

        if let Ok((recipient, amount_in, min_amount_out, path, _payer_is_user)) =
            V2SwapExactInParams::abi_decode(input)
        {
            if path.len() < 2 {
                return None;
            }

            let token_in = path[0];
            let token_out = *path.last()?;

            if token_in == token_out {
                return None;
            }

            return Some(TradeIntent {
                token_in,
                token_out,
                amount_in,
                min_amount_out,
                path: path.clone(),
                recipient,
                deadline: None,
            });
        }
        None
    }

    fn decode_v3_swap_exact_out(input: &[u8]) -> Option<TradeIntent> {
        // V3 Swap Exact Out: (address recipient, uint256 amountOut, uint256 amountInMaximum, bytes path, bool payerIsUser)
        type V3SwapExactOutParams = (Address, U256, U256, Bytes, bool);

        if let Ok((recipient, amount_out, max_amount_in, path, _payer_is_user)) =
            V3SwapExactOutParams::abi_decode(input)
        {
            // Decode V3 path (packed: tokenA - fee - tokenB - fee - tokenC...)
            let (token_in, token_out, path_vec) = Self::decode_v3_path(&path)?;

            return Some(TradeIntent {
                token_in,
                token_out,
                amount_in: max_amount_in, // For exact out, amount_in is the maximum
                min_amount_out: amount_out, // For exact out, this is the exact amount out
                path: path_vec,
                recipient,
                deadline: None,
            });
        }
        None
    }

    fn decode_v2_swap_exact_out(input: &[u8]) -> Option<TradeIntent> {
        type V2SwapExactOutParams = (Address, U256, U256, Vec<Address>, bool);

        if let Ok((recipient, amount_out, max_amount_in, path, _payer_is_user)) =
            V2SwapExactOutParams::abi_decode(input)
        {
            if path.len() < 2 {
                return None;
            }

            let token_in = path[0];
            let token_out = *path.last()?;

            if token_in == token_out {
                return None;
            }

            return Some(TradeIntent {
                token_in,
                token_out,
                amount_in: max_amount_in,
                min_amount_out: amount_out,
                path: path.clone(),
                recipient,
                deadline: None,
            });
        }
        None
    }

    pub(crate) fn decode_v3_path(path: &[u8]) -> Option<(Address, Address, Vec<Address>)> {
        if path.len() < 43 {
            return None;
        }

        let mut addresses = Vec::new();
        let mut i = 0;

        while i + 20 <= path.len() {
            let addr = Address::from_slice(&path[i..i + 20]);
            addresses.push(addr);
            i += 20;

            if i >= path.len() {
                break;
            }

            i += 3;
        }

        if addresses.len() < 2 {
            return None;
        }

        let (token_in, token_out) = (*addresses.first()?, *addresses.last()?);

        if token_in == token_out || token_in == Address::ZERO || token_out == Address::ZERO {
            return None;
        }

        let first_bytes = token_in.as_slice();
        let last_bytes = token_out.as_slice();
        if first_bytes[0] == 0 && last_bytes[0] == 0 {
            return None;
        }

        Some((token_in, token_out, addresses))
    }
}
