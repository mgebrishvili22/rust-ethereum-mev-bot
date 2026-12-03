//! DEX Fee and Gas Cost Calculator
//!
//! Accurately calculates ALL costs for multi-hop trades:
//! - Trading fees per DEX (buy/sell spread)
//! - Gas costs per swap type
//! - Flash loan fees
//! - Total cost aggregation

use crate::state::pool::{Pool, PoolVariant};
use alloy::primitives::Address;

/// DEX Fee Tiers (in basis points, 1 bp = 0.01%)
#[derive(Debug, Clone, Copy)]
pub enum DexFee {
    /// Uniswap V2: 0.30% (30 bps)
    UniswapV2,
    /// Uniswap V3 0.01% (1 bp) - stablecoin pairs
    UniswapV3_1,
    /// Uniswap V3 0.05% (5 bps) - stable pairs
    UniswapV3_5,
    /// Uniswap V3 0.30% (30 bps) - standard pairs
    UniswapV3_30,
    /// Uniswap V3 1.00% (100 bps) - exotic pairs
    UniswapV3_100,
    /// Uniswap V4 (dynamic, usually 0.05-0.30%)
    UniswapV4(u32),
    /// SushiSwap: 0.30%
    SushiSwap,
    /// Curve: 0.04% (4 bps) for stableswap
    Curve,
    /// Balancer: 0.10-3.00% (weighted pools)
    Balancer(u32),
    /// PancakeSwap: 0.25%
    PancakeSwap,
    /// FluidDex: dynamic fee
    FluidDex(u32),
    /// Custom fee in basis points
    Custom(u32),
}

impl DexFee {
    /// Get fee in basis points (1 bp = 0.01%)
    pub fn basis_points(&self) -> u32 {
        match self {
            DexFee::UniswapV2 => 30,
            DexFee::UniswapV3_1 => 1,
            DexFee::UniswapV3_5 => 5,
            DexFee::UniswapV3_30 => 30,
            DexFee::UniswapV3_100 => 100,
            DexFee::UniswapV4(fee) => *fee,
            DexFee::SushiSwap => 30,
            DexFee::Curve => 4,
            DexFee::Balancer(fee) => *fee,
            DexFee::PancakeSwap => 25,
            DexFee::FluidDex(fee) => *fee,
            DexFee::Custom(fee) => *fee,
        }
    }

    /// Get fee as decimal (0.003 for 0.30%)
    pub fn as_decimal(&self) -> f64 {
        self.basis_points() as f64 / 10_000.0
    }

    /// Calculate fee amount for a given input
    pub fn calculate_fee(&self, amount_in: u128) -> u128 {
        (amount_in * self.basis_points() as u128) / 10_000
    }

    /// Calculate output after fee deduction
    pub fn amount_after_fee(&self, amount_in: u128) -> u128 {
        amount_in - self.calculate_fee(amount_in)
    }
}

/// Gas costs per DEX type (in gas units)
#[derive(Debug, Clone, Copy)]
pub struct DexGasCost {
    pub swap_gas: u64,
    pub approval_gas: u64,
    pub transfer_gas: u64,
}

impl DexGasCost {
    pub const UNISWAP_V2: Self = Self {
        swap_gas: 43_000, // Optimized MEV contract (assembly swap)
        approval_gas: 0,  // Pre-approved in contract
        transfer_gas: 0,  // Internal routing
    };

    pub const UNISWAP_V3: Self = Self {
        swap_gas: 75_000, // Optimized V3 exactInput callback
        approval_gas: 0,
        transfer_gas: 0,
    };

    pub const UNISWAP_V4: Self = Self {
        swap_gas: 95_000, // V4 singleton swap (cheaper than V3)
        approval_gas: 0,
        transfer_gas: 0,
    };

    pub const CURVE: Self = Self {
        swap_gas: 110_000, // Curve exchange_underlying
        approval_gas: 0,
        transfer_gas: 0,
    };

    pub const BALANCER: Self = Self {
        swap_gas: 85_000, // Balancer batchSwap single
        approval_gas: 0,
        transfer_gas: 0,
    };

    pub const SUSHISWAP: Self = Self {
        swap_gas: 43_000,
        approval_gas: 0,
        transfer_gas: 0,
    };

    pub const FLUIDDEX: Self = Self {
        swap_gas: 75_000,
        approval_gas: 0,
        transfer_gas: 0,
    };
}

/// Flash loan fee rates (in basis points)
#[derive(Debug, Clone, Copy)]
pub enum FlashLoanProvider {
    /// Balancer V2 Vault: 0% fee
    Balancer,
    /// Aave V3: 0.05% (5 bps) - premium markets
    AaveV3Premium,
    /// Aave V3: 0.09% (9 bps) - standard
    AaveV3,
    /// Aave V2: 0.09% (9 bps)
    AaveV2,
    /// dYdX: 0% + 2 wei (DEPRECATED on mainnet — kept for fee math)
    DyDx,
    /// Uniswap V3 Flash via pool.flash() — fee equals pool tier (500/3000/10000 bps)
    UniswapV3Flash(u32),
    /// Uniswap V2 / SushiSwap pair flash swap — 30 bps (router-style 997/1000)
    UniswapV2Flash,
    /// MakerDAO DssFlash — DAI only, 0 fee, ~unlimited mint
    MakerDai,
    /// Morpho Blue flash — multi-token, 0 fee
    MorphoBlue,
    /// Spark Lend (Aave V3 fork) — 0 bps fee
    Spark,
}

impl FlashLoanProvider {
    /// Get flash loan fee in basis points
    pub fn fee_bps(&self) -> u32 {
        match self {
            FlashLoanProvider::Balancer => 0,
            FlashLoanProvider::AaveV3Premium => 5,
            FlashLoanProvider::AaveV3 => 9,
            FlashLoanProvider::AaveV2 => 9,
            FlashLoanProvider::DyDx => 0,
            FlashLoanProvider::UniswapV3Flash(fee) => *fee,
            FlashLoanProvider::UniswapV2Flash => 30,
            FlashLoanProvider::MakerDai => 0,
            FlashLoanProvider::MorphoBlue => 0,
            FlashLoanProvider::Spark => 0,
        }
    }

    /// Get gas cost for flash loan
    pub fn gas_cost(&self) -> u64 {
        match self {
            FlashLoanProvider::Balancer => 28_000, // Optimized callback
            FlashLoanProvider::AaveV3Premium => 55_000,
            FlashLoanProvider::AaveV3 => 55_000,
            FlashLoanProvider::AaveV2 => 70_000,
            FlashLoanProvider::DyDx => 35_000,
            FlashLoanProvider::UniswapV3Flash(_) => 40_000,
            FlashLoanProvider::UniswapV2Flash => 30_000,
            FlashLoanProvider::MakerDai => 45_000,    // ERC-3156 + DAI mint
            FlashLoanProvider::MorphoBlue => 38_000,
            FlashLoanProvider::Spark => 50_000,        // Aave V3 fork, similar overhead
        }
    }

    /// Calculate flash loan fee
    pub fn calculate_fee(&self, amount: u128) -> u128 {
        (amount * self.fee_bps() as u128) / 10_000
    }
}

/// Single hop in a multi-hop trade
#[derive(Debug, Clone)]
pub struct TradeHop {
    pub pool: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub dex_fee: DexFee,
    pub gas_cost: DexGasCost,
    pub amount_in: u128,
}

impl TradeHop {
    /// Calculate output amount after fees
    pub fn expected_output(&self, amount_in: u128) -> u128 {
        self.dex_fee.amount_after_fee(amount_in)
    }

    /// Get total gas for this hop
    pub fn total_gas(&self) -> u64 {
        self.gas_cost.swap_gas + self.gas_cost.transfer_gas
    }
}

/// Complete multi-hop trade cost calculator
#[derive(Debug)]
pub struct MultiHopCostCalculator {
    pub hops: Vec<TradeHop>,
    pub flash_loan: Option<FlashLoanProvider>,
    pub gas_price_wei: u128,
    pub eth_price_usd: f64,
}

impl MultiHopCostCalculator {
    pub fn new(gas_price_wei: u128, eth_price_usd: f64) -> Self {
        Self {
            hops: Vec::new(),
            flash_loan: None,
            gas_price_wei,
            eth_price_usd,
        }
    }

    /// Add a hop to the trade
    pub fn add_hop(&mut self, hop: TradeHop) {
        self.hops.push(hop);
    }

    /// Set flash loan provider
    pub fn with_flash_loan(mut self, provider: FlashLoanProvider) -> Self {
        self.flash_loan = Some(provider);
        self
    }

    /// Calculate total trading fees across all hops
    pub fn total_trading_fees(&self, initial_amount: u128) -> u128 {
        let mut current = initial_amount;
        let mut total_fees = 0u128;

        for hop in &self.hops {
            let fee = hop.dex_fee.calculate_fee(current);
            total_fees += fee;
            current = current.saturating_sub(fee);
        }

        total_fees
    }

    /// Calculate final output after all hops and fees.
    ///
    /// ⚠️ WARNING: This function ONLY applies fee deductions, NOT actual AMM pool math.
    /// It does NOT simulate constant product, concentrated liquidity, or curve math.
    /// For accurate profit calculation, use `compute_pool_impact()` + `simulate_swap()` instead.
    /// This function is only suitable for quick cost estimation, not go/no-go decisions.
    pub fn final_output(&self, initial_amount: u128) -> u128 {
        let mut current = initial_amount;

        for hop in &self.hops {
            current = hop.dex_fee.amount_after_fee(current);
        }

        current
    }

    /// Calculate total gas cost (in gas units)
    pub fn total_gas_units(&self) -> u64 {
        let mut total = 50_000u64; // Base contract call overhead

        // Flash loan gas if used
        if let Some(provider) = &self.flash_loan {
            total += provider.gas_cost();
        }

        // Each hop's gas
        for hop in &self.hops {
            total += hop.total_gas();
        }

        // 20% safety buffer
        total * 120 / 100
    }

    /// Calculate total gas cost in wei
    pub fn total_gas_cost_wei(&self) -> u128 {
        self.total_gas_units() as u128 * self.gas_price_wei
    }

    /// Calculate total gas cost in USD
    pub fn total_gas_cost_usd(&self) -> f64 {
        let cost_eth = self.total_gas_cost_wei() as f64 / 1e18;
        cost_eth * self.eth_price_usd
    }

    /// Calculate flash loan fee in wei
    pub fn flash_loan_fee_wei(&self, loan_amount: u128) -> u128 {
        match &self.flash_loan {
            Some(provider) => provider.calculate_fee(loan_amount),
            None => 0,
        }
    }

    /// Calculate ALL costs combined
    pub fn total_costs(&self, initial_amount: u128) -> TradeCosts {
        let trading_fees = self.total_trading_fees(initial_amount);
        let gas_cost = self.total_gas_cost_wei();
        let flash_loan_fee = self.flash_loan_fee_wei(initial_amount);

        let total = trading_fees + gas_cost + flash_loan_fee;

        TradeCosts {
            trading_fees_wei: trading_fees,
            gas_cost_wei: gas_cost,
            flash_loan_fee_wei: flash_loan_fee,
            total_cost_wei: total,
            total_cost_usd: (total as f64 / 1e18) * self.eth_price_usd,
            gas_units: self.total_gas_units(),
            num_hops: self.hops.len(),
        }
    }

    /// Calculate net profit after ALL costs
    pub fn net_profit(&self, initial_amount: u128) -> i128 {
        let final_output = self.final_output(initial_amount);
        let costs = self.total_costs(initial_amount);

        // Gross profit = final output - initial
        let gross = final_output as i128 - initial_amount as i128;

        // Net = gross - gas - flash loan fee
        // (trading fees already deducted in final_output)
        gross - costs.gas_cost_wei as i128 - costs.flash_loan_fee_wei as i128
    }

    /// Check if trade is profitable
    pub fn is_profitable(&self, initial_amount: u128, min_profit_wei: u128) -> bool {
        let net = self.net_profit(initial_amount);
        net > min_profit_wei as i128
    }
}

/// Detailed breakdown of all costs
#[derive(Debug, Clone)]
pub struct TradeCosts {
    /// Total trading fees across all DEXes (in wei)
    pub trading_fees_wei: u128,
    /// Total gas cost (in wei)
    pub gas_cost_wei: u128,
    /// Flash loan fee (in wei)
    pub flash_loan_fee_wei: u128,
    /// Sum of all costs (in wei)
    pub total_cost_wei: u128,
    /// Total cost in USD
    pub total_cost_usd: f64,
    /// Total gas units used
    pub gas_units: u64,
    /// Number of hops
    pub num_hops: usize,
}

impl TradeCosts {
    /// Get cost per hop
    pub fn cost_per_hop(&self) -> u128 {
        if self.num_hops == 0 {
            0
        } else {
            self.total_cost_wei / self.num_hops as u128
        }
    }

    /// Get breakdown as percentages
    pub fn breakdown_percentages(&self) -> (f64, f64, f64) {
        let total = self.total_cost_wei as f64;
        if total == 0.0 {
            return (0.0, 0.0, 0.0);
        }

        (
            self.trading_fees_wei as f64 / total * 100.0,
            self.gas_cost_wei as f64 / total * 100.0,
            self.flash_loan_fee_wei as f64 / total * 100.0,
        )
    }
}

/// Helper to detect DEX type and fee from Pool
pub fn detect_dex_fee(pool: &Pool) -> DexFee {
    match &pool.variant {
        PoolVariant::UniswapV2(v2) => {
            if v2.fee > 0 {
                DexFee::Custom(v2.fee)
            } else {
                DexFee::UniswapV2
            }
        }
        PoolVariant::UniswapV3(v3) => {
            match v3.fee {
                100 => DexFee::UniswapV3_1,
                500 => DexFee::UniswapV3_5,
                3000 => DexFee::UniswapV3_30,
                10000 => DexFee::UniswapV3_100,
                other => DexFee::Custom(other / 100), // Convert from millionths to bps
            }
        }
        PoolVariant::UniswapV4(_) => DexFee::UniswapV4(30), // Default 0.3%
        PoolVariant::Curve(_) => DexFee::Curve,
        PoolVariant::FluidDex(f) => DexFee::FluidDex(f.fee),
        PoolVariant::BalancerV2(b) => DexFee::Balancer(if b.swap_fee > 0 { b.swap_fee } else { 30 }),
        PoolVariant::Bancor(_) => DexFee::Custom(30),
        PoolVariant::Dodo(d) => DexFee::Custom(d.fee_bps),
        PoolVariant::Maverick(m) => DexFee::Custom(m.fee / 100),
        PoolVariant::AaveV3(a) => DexFee::Custom(a.borrow_rate_bps),
        PoolVariant::MakerPSM(p) => DexFee::Custom(p.fee_in_bps),
        PoolVariant::CurveV2(c) => DexFee::Custom(c.mid_fee),
        PoolVariant::CowSwapSettlement(_) => DexFee::Custom(0),
    }
}

/// Helper to get gas cost for pool type
pub fn get_gas_cost(pool: &Pool) -> DexGasCost {
    match &pool.variant {
        PoolVariant::UniswapV2(_) => DexGasCost::UNISWAP_V2,
        PoolVariant::UniswapV3(_) => DexGasCost::UNISWAP_V3,
        PoolVariant::UniswapV4(_) => DexGasCost::UNISWAP_V4,
        PoolVariant::Curve(_) => DexGasCost::CURVE,
        PoolVariant::FluidDex(_) => DexGasCost::FLUIDDEX,
        PoolVariant::BalancerV2(_) => DexGasCost::BALANCER,
        PoolVariant::Bancor(_) => DexGasCost::BALANCER,
        PoolVariant::Dodo(_) => DexGasCost::FLUIDDEX, // Similar gas to FluidDex (~180k)
        PoolVariant::Maverick(_) => DexGasCost::UNISWAP_V3,
        PoolVariant::AaveV3(_) => DexGasCost::BALANCER,
        PoolVariant::MakerPSM(_) => DexGasCost::UNISWAP_V2,
        PoolVariant::CurveV2(_) => DexGasCost::CURVE,
        PoolVariant::CowSwapSettlement(_) => DexGasCost::UNISWAP_V3,
    }
}

/// Quick cost estimate for a 3-hop cyclic arbitrage
pub fn estimate_cyclic_costs(
    pools: [&Pool; 3],
    amount_in: u128,
    gas_price_wei: u128,
    eth_price_usd: f64,
    use_balancer_flash: bool,
) -> TradeCosts {
    let mut calc = MultiHopCostCalculator::new(gas_price_wei, eth_price_usd);

    if use_balancer_flash {
        calc = calc.with_flash_loan(FlashLoanProvider::Balancer);
    }

    for pool in pools {
        let hop = TradeHop {
            pool: pool.address,
            token_in: pool.token0,
            token_out: pool.token1,
            dex_fee: detect_dex_fee(pool),
            gas_cost: get_gas_cost(pool),
            amount_in,
        };
        calc.add_hop(hop);
    }

    calc.total_costs(amount_in)
}
