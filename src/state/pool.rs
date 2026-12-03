use alloy::primitives::{address, Address, U256, U512};
use serde::{Deserialize, Serialize};
use tracing::debug;

const UNI_V2_FACTORY: Address = address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f");
const SUSHI_V2_FACTORY: Address = address!("C0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac");
const PANCAKE_V2_FACTORY: Address = address!("1097053Fd2ea711dad45caCcc45EfF7548fCB362");
const SHIBA_V2_FACTORY: Address = address!("115934131916C8b307965F16adfe49B120912333");
const FRAX_V2_FACTORY: Address = address!("3C351E1af44bF0538Da5738765D9B0E020216960");
const SAFEMOON_V2_FACTORY: Address = address!("1097053Fd2de334bdC51199ad61c0408f72244AF");
pub const UNISWAP_V3_FACTORY: Address =
    address!("1F98431c8aD98523631AE4a59f267346ea31F984");
pub const PANCAKE_V3_FACTORY: Address =
    address!("0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865");

/// Return the fee used by the constant-product V2 model for a recognized factory.
/// Unknown pair implementations must not be assigned a guessed fee.
pub fn supported_v2_factory_fee(factory: Address) -> Option<u32> {
    match factory {
        UNI_V2_FACTORY
        | SUSHI_V2_FACTORY
        | SHIBA_V2_FACTORY
        | FRAX_V2_FACTORY
        | SAFEMOON_V2_FACTORY => Some(30),
        PANCAKE_V2_FACTORY => Some(25),
        _ => None,
    }
}

/// Return whether the deployed executor can authenticate callbacks from this V3 factory.
/// V3-shaped pools from other factories must not be sent to the executor.
pub fn supported_v3_factory(factory: Address) -> bool {
    matches!(factory, UNISWAP_V3_FACTORY | PANCAKE_V3_FACTORY)
}

/// Represents a generic liquidity pool
/// Optimized for memory layout and fast access
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pool {
    pub address: Address,
    pub token0: Address,
    pub token1: Address,
    pub variant: PoolVariant,
    pub last_updated_block: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PoolVariant {
    UniswapV2(UniswapV2Pool),
    UniswapV3(UniswapV3Pool),
    UniswapV4(UniswapV4Pool),
    BalancerV2(BalancerV2Pool),
    Bancor(BancorPool),
    Curve(CurvePool),
    FluidDex(FluidDexPool),
    Dodo(DodoPool),
    Maverick(MaverickPool),
    AaveV3(AaveV3Pool),
    MakerPSM(MakerPSMPool),
    CurveV2(CurveV2Pool),
    CowSwapSettlement(CowSwapPool),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CowSwapPool {
    pub settlement_contract: Address,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurveV2Pool {
    pub coins: Vec<Address>,
    pub balances: Vec<u128>,
    pub price_oracle: Vec<U256>, // price_scale per coin 1..n-1 (1e18-based)
    pub lp_price: U256,
    pub gamma: U256,
    pub mid_fee: u32,
    pub out_fee: u32,
    pub a: u128,
    /// fee_gamma for the dynamic-fee interpolation (1e18-based). serde-default for old caches.
    #[serde(default)]
    pub fee_gamma: U256,
    /// 10^(18-decimals) per coin, normalizes balances before price_scale. serde-default.
    #[serde(default)]
    pub precisions: Vec<U256>,
    /// ABI family used by this pool's `exchange` method. Older persisted records
    /// lack this field and remain non-executable until rediscovered.
    #[serde(default)]
    pub swap_abi_family: Option<CurveV2AbiFamily>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum CurveV2AbiFamily {
    /// Curve CryptoSwap and legacy TriCrypto deployments.
    Legacy,
    /// TriCrypto-NG pools whose `exchange` takes a receiver address.
    TricryptoNg,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MakerPSMPool {
    pub base_token: Address,   // e.g. DAI
    pub peg_token: Address,    // e.g. USDC
    pub fee_in_bps: u32,       // tin (fee for peg -> base)
    pub fee_out_bps: u32,      // tout (fee for base -> peg)
    pub limit: U256,           // Maximum debt ceiling
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AaveV3Pool {
    pub token: Address,
    pub available_liquidity: u128,
    pub total_debt: u128,
    pub borrow_rate_bps: u32,
    pub supply_rate_bps: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaverickPool {
    pub sqrt_price_64x64: U256,
    pub liquidity: u128,
    pub fee: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UniswapV2Pool {
    pub reserve0: u128,
    pub reserve1: u128,
    pub fee: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UniswapV3Pool {
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    pub fee: u32,
    /// Factory provenance required by the executor's callback authentication.
    /// None means legacy/synthetic state and is not executable.
    #[serde(default)]
    pub factory: Option<Address>,
    pub real_reserve0: Option<u128>,
    pub real_reserve1: Option<u128>,
    /// Initialized ticks near current price: (tick, liquidityNet). Populated for HOT pools
    /// so compute_v3_impact can use EXACT tick-crossing math (v3_exact) instead of the
    /// single-tick approximation. Empty → falls back to approximation.
    #[serde(default)]
    pub ticks: Vec<(i32, i128)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UniswapV4Pool {
    pub pool_id: [u8; 32],
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    pub fee: u32,
    pub hook_address: Option<Address>,
    pub tick_spacing: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BalancerV2Pool {
    pub pool_id: [u8; 32],
    pub tokens: Vec<Address>,
    pub balances: Vec<u128>,
    pub weights: Vec<u32>,
    pub swap_fee: u32,
    pub pool_type: BalancerPoolType,
    /// Amplification parameter × 1000 (Balancer AMP_PRECISION).
    /// 0 = not fetched yet; pricing falls back to V2 formula.
    /// Typical: Stable=200000 (A=200), MetaStable=500000 (A=500).
    #[serde(default)]
    pub amp: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BalancerPoolType {
    Weighted,
    Stable,
    MetaStable,
    ComposableStable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BancorPool {
    pub token: Address,
    pub liquidity: u128,
    pub trading_enabled: bool,
    pub trading_fee_ppm: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurvePool {
    pub coins: Vec<Address>,
    pub balances: Vec<u128>,
    pub a: u128,
    pub fee: u32,
    pub pool_type: CurvePoolType,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum CurvePoolType {
    Plain,
    Lending,
    Meta,
    Crypto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FluidDexPool {
    pub reserve0: u128,
    pub reserve1: u128,
    pub fee: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DodoPool {
    pub base_token: Address,
    pub quote_token: Address,
    pub base_reserve: u128,
    pub quote_reserve: u128,
    pub fee_bps: u32,
    pub k: U256,
    pub target0: u128,
    pub last_updated_block: u64,
    }

    impl Pool {
    /// Returns a unique identifier for this pool.
    /// For V4 and Balancer, this is the pool_id; for others, it's the contract address.
    pub fn get_id(&self) -> alloy::primitives::B256 {
        use alloy::primitives::B256;
        match &self.variant {
            PoolVariant::UniswapV4(v4) => B256::from(v4.pool_id),
            PoolVariant::BalancerV2(b) => B256::from(b.pool_id),
            _ => {
                let mut id = [0u8; 32];
                id[12..32].copy_from_slice(self.address.as_slice());
                B256::from(id)
            }
        }
    }

    fn virtual_reserves_from_sqrt_price(
        pool_address: Address,
        sqrt_price_x96: U256,
        pool_label: &str,
    ) -> (u128, u128) {
        const BASE_RESERVE: u128 = 1_000_000_000_000_000_000;
        let max_u128_u512 = U512::from(u128::MAX);

        // sqrtPriceX96 is a Q96 fixed-point value. Squaring it before dividing
        // by 2^192 preserves prices below 1; shifting it first rounded all such
        // prices to zero and discarded most of the precision for prices above 1.
        // Values above 2^195 already imply a quote reserve larger than u128 for
        // this base reserve, so clamp before the U512 multiplication can overflow.
        if sqrt_price_x96 > (U256::from(1u8) << 195usize) {
            debug!(
                pool = ?pool_address,
                kind = pool_label,
                "Clamping virtual reserve approximation: sqrt price implies quote reserve overflow"
            );
            return (BASE_RESERVE, u128::MAX);
        }

        let sqrt_wide = U512::from(sqrt_price_x96);
        let q192 = U512::from(1u8) << 192usize;
        let quote_wide = (U512::from(BASE_RESERVE) * sqrt_wide * sqrt_wide) / q192;
        let quote = if quote_wide > max_u128_u512 {
            debug!(
                pool = ?pool_address,
                kind = pool_label,
                "Clamping virtual reserve approximation: quote reserve overflow"
            );
            u128::MAX
        } else {
            quote_wide.to::<u128>()
        };

        (BASE_RESERVE, quote)
    }

    pub fn get_virtual_reserves(&self) -> (u128, u128) {
        match &self.variant {
            PoolVariant::UniswapV2(v2) => (v2.reserve0, v2.reserve1),
            PoolVariant::UniswapV3(v3) => {
                // If we have real reserves (shadowed), use them
                if let (Some(r0), Some(r1)) = (v3.real_reserve0, v3.real_reserve1) {
                    return (r0, r1);
                }
                // Fallback to sqrtPrice approximation
                Self::virtual_reserves_from_sqrt_price(self.address, v3.sqrt_price_x96, "uniswap_v3")
            }
            PoolVariant::UniswapV4(v4) => {
                Self::virtual_reserves_from_sqrt_price(self.address, v4.sqrt_price_x96, "uniswap_v4")
            }
            PoolVariant::FluidDex(f) => (f.reserve0, f.reserve1),
            PoolVariant::Dodo(d) => (d.base_reserve, d.quote_reserve),
            PoolVariant::Curve(c) => {
                if c.balances.len() >= 2 {
                    (c.balances[0], c.balances[1])
                } else {
                    (0, 0)
                }
            }
            PoolVariant::BalancerV2(b) => {
                if b.balances.len() >= 2 {
                    (b.balances[0], b.balances[1])
                } else {
                    (0, 0)
                }
            }
            PoolVariant::Bancor(ba) => (ba.liquidity, ba.liquidity), // Simplified
            PoolVariant::Maverick(mav) => {
                let bits = 256 - mav.sqrt_price_64x64.leading_zeros();
                let price_root = if bits <= 128 {
                    let v: u128 = mav.sqrt_price_64x64.try_into().unwrap_or(0);
                    v as f64 / 2f64.powi(64)
                } else {
                    let shift = bits - 128;
                    let shifted: u128 = (mav.sqrt_price_64x64 >> shift).try_into().unwrap_or(0);
                    (shifted as f64 * 2f64.powi(shift as i32)) / 2f64.powi(64)
                };
                let r0 = if price_root > 0.0 { (mav.liquidity as f64 / price_root) as u128 } else { 0 };
                let r1 = (mav.liquidity as f64 * price_root) as u128;
                (r0, r1)
            }
            PoolVariant::AaveV3(aave) => (aave.available_liquidity, aave.available_liquidity),
            PoolVariant::MakerPSM(psm) => {
                let limit: u128 = psm.limit.try_into().unwrap_or(u128::MAX);
                (limit, limit)
            }
            PoolVariant::CurveV2(c2) => {
                if c2.balances.len() >= 2 {
                    (c2.balances[0], c2.balances[1])
                } else {
                    (0, 0)
                }
            }
            PoolVariant::CowSwapSettlement(_) => (0, 0),
        }
    }

    pub fn update_v2_reserves(&mut self, r0: u128, r1: u128) {
        match self.variant {
            PoolVariant::UniswapV2(ref mut p) => {
                p.reserve0 = r0;
                p.reserve1 = r1;
            }
            PoolVariant::Curve(ref mut p) => {
                if p.balances.len() >= 2 {
                    p.balances[0] = r0;
                    p.balances[1] = r1;
                }
            }
            PoolVariant::BalancerV2(ref mut p) => {
                if p.balances.len() >= 2 {
                    p.balances[0] = r0;
                    p.balances[1] = r1;
                }
            }
            PoolVariant::FluidDex(ref mut p) => {
                p.reserve0 = r0;
                p.reserve1 = r1;
            }
            PoolVariant::Dodo(ref mut p) => {
                p.base_reserve = r0;
                p.quote_reserve = r1;
            }
            _ => {}
        }
    }

    pub fn update_maverick_state(&mut self, sqrt_price: U256, liq: u128) {
        if let PoolVariant::Maverick(ref mut pool) = self.variant {
            pool.sqrt_price_64x64 = sqrt_price;
            pool.liquidity = liq;
        }
    }

    pub fn update_v3_state(&mut self, sqrt_price: U256, liq: u128, t: i32) {
        if let PoolVariant::UniswapV3(ref mut pool) = self.variant {
            // Tick liquidityNet data is only valid for the slot0/liquidity state
            // it was read alongside. Clear it whenever the active V3 state moves;
            // otherwise exact quotes can combine a new price with stale ranges.
            if pool.sqrt_price_x96 != sqrt_price || pool.liquidity != liq || pool.tick != t {
                pool.ticks.clear();
            }
            pool.sqrt_price_x96 = sqrt_price;
            pool.liquidity = liq;
            pool.tick = t;
        }
    }

    pub fn update_v4_state(&mut self, sqrt_price: U256, liq: u128, t: i32) {
        if let PoolVariant::UniswapV4(ref mut pool) = self.variant {
            pool.sqrt_price_x96 = sqrt_price;
            pool.liquidity = liq;
            pool.tick = t;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::supported_v2_factory_fee;
    use alloy::primitives::{address, Address};

    #[test]
    fn recognized_v2_factories_have_explicit_fees() {
        assert_eq!(
            supported_v2_factory_fee(address!(
                "5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f"
            )),
            Some(30)
        );
        assert_eq!(
            supported_v2_factory_fee(address!(
                "1097053Fd2ea711dad45caCcc45EfF7548fCB362"
            )),
            Some(25)
        );
    }

    #[test]
    fn unknown_v2_factory_is_not_assigned_a_fallback_fee() {
        let unknown = Address::repeat_byte(0x42);
        assert_eq!(supported_v2_factory_fee(unknown), None);
    }
}
