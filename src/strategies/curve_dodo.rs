//! Curve & DODO Integration - Key DEXs used by top MEV bots
//! Competitor analysis shows Curve+Uniswap combo is most profitable

use alloy::primitives::{Address, Bytes, U256};
use alloy::sol;
use alloy::sol_types::SolCall;

// Curve StableSwap interface
sol! {
    #[sol(rpc)]
    interface ICurvePool {
        function get_dy(int128 i, int128 j, uint256 dx) external view returns (uint256);
        function exchange(int128 i, int128 j, uint256 dx, uint256 min_dy) external returns (uint256);
        function coins(uint256 i) external view returns (address);
        function balances(uint256 i) external view returns (uint256);
        function A() external view returns (uint256);
        function fee() external view returns (uint256);
    }

    #[sol(rpc)]
    interface ICurveTriCrypto {
        function get_dy(uint256 i, uint256 j, uint256 dx) external view returns (uint256);
        function exchange(uint256 i, uint256 j, uint256 dx, uint256 min_dy, bool use_eth) external payable;
    }
}

// DODO PMM interface
sol! {
    #[sol(rpc)]
    interface IDODO {
        function querySellBase(address trader, uint256 payBaseAmount) external view returns (uint256 receiveQuoteAmount, uint256 mtFee);
        function querySellQuote(address trader, uint256 payQuoteAmount) external view returns (uint256 receiveBaseAmount, uint256 mtFee);
        function sellBase(address to) external returns (uint256 receiveQuoteAmount);
        function sellQuote(address to) external returns (uint256 receiveBaseAmount);
        function _BASE_TOKEN_() external view returns (address);
        function _QUOTE_TOKEN_() external view returns (address);
        function _BASE_RESERVE_() external view returns (uint256);
        function _QUOTE_RESERVE_() external view returns (uint256);
        function _K_() external view returns (uint256);
        function _I_() external view returns (uint256);
    }
}

/// Known Curve pools
pub struct CurvePools;

impl CurvePools {
    // Stablecoin pools (most used by competitors)
    pub const TRIPOOL: Address = Address::new([
        0xbe, 0xbc, 0x44, 0x78, 0x2c, 0x7d, 0xb0, 0xa1, 0xa6, 0x0c, 0xb6, 0xfe, 0x97, 0xd0, 0xb4,
        0x83, 0x03, 0x2f, 0x24, 0xcb,
    ]); // 3pool: DAI/USDC/USDT

    pub const TRICRYPTO2: Address = Address::new([
        0xd5, 0x1a, 0x44, 0xd3, 0xfa, 0xe0, 0x10, 0x29, 0x4c, 0x61, 0x6e, 0xc4, 0x91, 0x13, 0x3d,
        0x3f, 0xf5, 0xe7, 0x51, 0x6b,
    ]); // USDT/WBTC/WETH

    pub const STETH: Address = Address::new([
        0xdc, 0x24, 0x31, 0x6b, 0x9a, 0xe0, 0x28, 0xf1, 0x49, 0x7c, 0x27, 0x5e, 0xb9, 0x19, 0x2a,
        0x33, 0x45, 0x69, 0x34, 0x61,
    ]); // ETH/stETH
}

/// Known DODO pools
pub struct DodoPools;

impl DodoPools {
    pub const USDT_USDC: Address = Address::new([
        0x3a, 0x97, 0x24, 0x79, 0x33, 0x8c, 0x30, 0xbb, 0x45, 0xf5, 0xb8, 0xb6, 0x02, 0xf4, 0x15,
        0x00, 0xbb, 0xef, 0xe1, 0xdd,
    ]);

    pub const WETH_USDC: Address = Address::new([
        0x75, 0xc2, 0x3e, 0xf9, 0x3a, 0xa9, 0xf8, 0x77, 0x42, 0xa1, 0x69, 0x02, 0x01, 0x91, 0xcc,
        0xa6, 0x0f, 0x44, 0x26, 0xf8,
    ]);
}

/// Curve swap encoder
pub struct CurveEncoder;

impl CurveEncoder {
    /// Encode get_dy call for price query
    pub fn encode_get_dy(i: i128, j: i128, dx: U256) -> Bytes {
        let call = ICurvePool::get_dyCall { i, j, dx };
        Bytes::from(call.abi_encode())
    }

    /// Encode exchange call
    pub fn encode_exchange(i: i128, j: i128, dx: U256, min_dy: U256) -> Bytes {
        let call = ICurvePool::exchangeCall { i, j, dx, min_dy };
        Bytes::from(call.abi_encode())
    }

    /// Encode tricrypto exchange
    pub fn encode_tricrypto_exchange(
        i: U256,
        j: U256,
        dx: U256,
        min_dy: U256,
        use_eth: bool,
    ) -> Bytes {
        let call = ICurveTriCrypto::exchangeCall {
            i,
            j,
            dx,
            min_dy,
            use_eth,
        };
        Bytes::from(call.abi_encode())
    }
}

/// DODO swap encoder
pub struct DodoEncoder;

impl DodoEncoder {
    /// Encode sell base token
    pub fn encode_sell_base(to: Address) -> Bytes {
        let call = IDODO::sellBaseCall { to };
        Bytes::from(call.abi_encode())
    }

    /// Encode sell quote token
    pub fn encode_sell_quote(to: Address) -> Bytes {
        let call = IDODO::sellQuoteCall { to };
        Bytes::from(call.abi_encode())
    }

    /// Encode query sell base
    pub fn encode_query_sell_base(trader: Address, amount: U256) -> Bytes {
        let call = IDODO::querySellBaseCall {
            trader,
            payBaseAmount: amount,
        };
        Bytes::from(call.abi_encode())
    }
}

/// Curve pool math (StableSwap)
pub struct CurveMath;

impl CurveMath {
    /// Calculate output amount using StableSwap invariant
    /// This is a simplified version - real implementation needs A parameter
    pub fn get_dy(
        reserves: &[U256],
        i: usize,
        j: usize,
        dx: U256,
        fee_bps: u32,
        amp: U256,
    ) -> U256 {
        if i >= reserves.len() || j >= reserves.len() || i == j {
            return U256::ZERO;
        }

        let _n = reserves.len() as u64;
        let d = Self::get_d(reserves, amp);

        let mut xp = reserves.to_vec();
        xp[i] += dx;

        let y = Self::get_y(i, j, xp[i], &xp, d, amp);
        let dy = xp[j].saturating_sub(y).saturating_sub(U256::from(1u64));

        // Apply fee
        let fee = dy * U256::from(fee_bps) / U256::from(10000u64);
        dy.saturating_sub(fee)
    }

    /// Calculate D (StableSwap invariant)
    fn get_d(reserves: &[U256], amp: U256) -> U256 {
        let n = U256::from(reserves.len() as u64);
        let sum: U256 = reserves.iter().sum();

        if sum == U256::ZERO {
            return U256::ZERO;
        }

        let mut d = sum;
        let ann = amp * n;

        // Newton's method iteration (simplified)
        for _ in 0..255 {
            let mut d_p = d;
            for x in reserves {
                d_p = d_p * d / (*x * n);
            }

            let d_prev = d;
            d = (ann * sum + d_p * n) * d
                / ((ann - U256::from(1u64)) * d + (n + U256::from(1u64)) * d_p);

            if d > d_prev {
                if d - d_prev <= U256::from(1u64) {
                    break;
                }
            } else if d_prev - d <= U256::from(1u64) {
                break;
            }
        }

        d
    }

    /// Get y given x
    fn get_y(i: usize, j: usize, x: U256, xp: &[U256], d: U256, amp: U256) -> U256 {
        let n = U256::from(xp.len() as u64);
        let ann = amp * n;

        let mut c = d;
        let mut s = U256::ZERO;

        for (k, &xp_k) in xp.iter().enumerate() {
            if k == j {
                continue;
            }
            let _x = if k == i { x } else { xp_k };
            s += _x;
            c = c * d / (_x * n);
        }

        c = c * d / (ann * n);
        let b = s + d / ann;

        let mut y = d;
        for _ in 0..255 {
            let y_prev = y;
            y = (y * y + c) / (U256::from(2u64) * y + b - d);

            if y > y_prev {
                if y - y_prev <= U256::from(1u64) {
                    break;
                }
            } else if y_prev - y <= U256::from(1u64) {
                break;
            }
        }

        y
    }
}

/// DODO PMM math
pub struct DodoMath;

impl DodoMath {
    /// Calculate output for selling base token
    /// PMM formula: price = i * (1 - k + k * (B0/B)^2)
    pub fn query_sell_base(
        base_reserve: U256,
        _quote_reserve: U256,
        base_target: U256,
        _quote_target: U256,
        k: U256, // Liquidity parameter (0-1e18)
        i: U256, // Oracle price
        amount_in: U256,
    ) -> U256 {
        if base_reserve == U256::ZERO || k == U256::ZERO {
            return U256::ZERO;
        }

        // Simplified PMM calculation
        let one = U256::from(1_000_000_000_000_000_000u128); // 1e18

        // Price adjustment based on inventory
        let ratio = base_target * one / base_reserve;
        let ratio_sq = ratio * ratio / one;

        let price_adj = one - k + k * ratio_sq / one;
        let effective_price = i * price_adj / one;

        // Output = amount_in * effective_price
        amount_in * effective_price / one
    }
}

/// Integrate Curve/DODO into arbitrage paths
pub struct CurveDodoIntegration {
    pub curve_pools: Vec<(Address, Vec<Address>)>, // (pool, tokens)
    pub dodo_pools: Vec<(Address, Address, Address)>, // (pool, base, quote)
}

impl CurveDodoIntegration {
    pub fn new() -> Self {
        Self {
            curve_pools: vec![
                // 3pool: DAI(0), USDC(1), USDT(2)
                (
                    CurvePools::TRIPOOL,
                    vec![
                        "0x6B175474E89094C44Da98b954EescdeCB5Ae352"
                            .parse()
                            .unwrap_or_default(), // DAI
                        "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
                            .parse()
                            .unwrap_or_default(), // USDC
                        "0xdAC17F958D2ee523a2206206994597C13D831ec7"
                            .parse()
                            .unwrap_or_default(), // USDT
                    ],
                ),
            ],
            dodo_pools: vec![
                (
                    DodoPools::USDT_USDC,
                    "0xdAC17F958D2ee523a2206206994597C13D831ec7"
                        .parse()
                        .unwrap_or_default(), // USDT base
                    "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
                        .parse()
                        .unwrap_or_default(),
                ), // USDC quote
            ],
        }
    }

    /// Get best route through Curve/DODO
    pub fn find_route(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Option<(Address, Bytes, U256)> {
        // Check Curve pools
        for (pool, tokens) in &self.curve_pools {
            let i = tokens.iter().position(|t| *t == token_in);
            let j = tokens.iter().position(|t| *t == token_out);

            if let (Some(i), Some(j)) = (i, j) {
                // Found route through Curve
                let calldata = CurveEncoder::encode_exchange(
                    i as i128,
                    j as i128,
                    amount_in,
                    U256::ZERO, // min_dy set to 0 for simulation
                );
                // Would need to query get_dy for actual output
                return Some((*pool, calldata, amount_in));
            }
        }

        // Check DODO pools
        for (pool, base, quote) in &self.dodo_pools {
            if token_in == *base && token_out == *quote {
                let calldata = DodoEncoder::encode_sell_base(Address::ZERO);
                return Some((*pool, calldata, amount_in));
            } else if token_in == *quote && token_out == *base {
                let calldata = DodoEncoder::encode_sell_quote(Address::ZERO);
                return Some((*pool, calldata, amount_in));
            }
        }

        None
    }
}

impl Default for CurveDodoIntegration {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_curve_encoder() {
        let calldata = CurveEncoder::encode_exchange(0, 1, U256::from(1000u64), U256::from(990u64));
        assert!(!calldata.is_empty());
    }

    #[test]
    fn test_dodo_encoder() {
        let calldata = DodoEncoder::encode_sell_base(Address::repeat_byte(1));
        assert!(!calldata.is_empty());
    }

    #[test]
    fn test_curve_math_simple() {
        // Simple test with balanced pool
        let reserves = vec![
            U256::from(1_000_000_000_000u128), // 1M DAI
            U256::from(1_000_000_000_000u128), // 1M USDC
            U256::from(1_000_000_000_000u128), // 1M USDT
        ];

        let amp = U256::from(100u64);
        let dy = CurveMath::get_dy(&reserves, 0, 1, U256::from(1_000_000u128), 4, amp);

        // Should get approximately 1M output minus fees
        assert!(dy > U256::ZERO);
    }
}
