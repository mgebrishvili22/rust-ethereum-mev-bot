//! Unified Gas Estimator — Single Source of Truth for All Strategies
//!
//! Replaces scattered gas calculations across:
//!   - atomic_arb.rs: base_gas + hops * gas_per_hop
//!   - flash_loan_arb.rs: BASE_GAS + hops * GAS_PER_HOP
//!   - cyclic.rs: hardcoded 300_000
//!   - backrun/mod.rs: hardcoded 100_000
//!   - multi_hop_finder.rs: path.total_gas (DexType-based)
//!
//! All strategies now call GasEstimator::estimate() for consistent, accurate gas.

use std::collections::HashMap;

/// Dex type for gas estimation
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DexKind {
    UniswapV2,
    UniswapV3,
    UniswapV4,
    SushiSwap,
    Curve,
    Balancer,
    DODO,
    PancakeSwap,
    Maverick,
    FluidDex,
    Bancor,
}

/// Flash loan provider for gas overhead
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FlashProvider {
    None,
    Balancer,       // 0% fee, ~100k gas
    AaveV3,         // 0.09% fee, ~150k gas
    UniswapV3Flash, // pool fee, ~80k gas
}

/// A single hop in a route
#[derive(Debug, Clone)]
pub struct GasHop {
    pub dex: DexKind,
}

/// Complete route for gas estimation
#[derive(Debug, Clone)]
pub struct GasRoute {
    pub hops: Vec<GasHop>,
    pub flash_provider: FlashProvider,
    pub is_bundle: bool,   // true for backrun (victim_tx + our_tx)
    pub is_sandwich: bool, // true for sandwich (frontrun + backrun)
}

impl GasRoute {
    pub fn new(hops: Vec<DexKind>, flash_provider: FlashProvider) -> Self {
        Self {
            hops: hops.into_iter().map(|d| GasHop { dex: d }).collect(),
            flash_provider,
            is_bundle: false,
            is_sandwich: false,
        }
    }

    pub fn with_bundle(mut self) -> Self {
        self.is_bundle = true;
        self
    }

    pub fn with_sandwich(mut self) -> Self {
        self.is_sandwich = true;
        self
    }
}

/// Gas cost breakdown
#[derive(Debug, Clone)]
pub struct GasBreakdown {
    /// Total gas units (with buffer)
    pub total_gas: u64,
    /// Base tx cost (21_000)
    pub base_tx: u64,
    /// Contract call overhead
    pub contract_overhead: u64,
    /// Sum of all swap costs
    pub swap_costs: u64,
    /// Inter-hop transfer costs
    pub transfer_costs: u64,
    /// Flash loan overhead
    pub flash_overhead: u64,
    /// Bundle/sandwich ordering overhead
    pub bundle_overhead: u64,
    /// Safety buffer percentage applied
    pub buffer_pct: f64,
}

/// Unified Gas Estimator
pub struct GasEstimator {
    /// Base tx cost (EIP-1559)
    base_tx_gas: u64,
    /// Contract dispatch overhead (executeUltra SLOAD/SSTORE)
    contract_overhead: u64,
    /// Per-hop dispatch cost in executeUltra
    per_hop_overhead: u64,
    /// ERC20 transfer between hops
    transfer_gas: u64,
    /// Safety buffer multiplier
    buffer_pct: f64,
    /// Gas per swap by DEX type (empirically measured)
    swap_gas: HashMap<DexKind, u64>,
    /// Flash loan overhead by provider
    flash_gas: HashMap<FlashProvider, u64>,
}

impl GasEstimator {
    pub fn new() -> Self {
        let mut swap_gas = HashMap::new();
        swap_gas.insert(DexKind::UniswapV2, 60_000);
        swap_gas.insert(DexKind::UniswapV3, 100_000);
        swap_gas.insert(DexKind::UniswapV4, 110_000);
        swap_gas.insert(DexKind::SushiSwap, 60_000);
        swap_gas.insert(DexKind::Curve, 150_000);
        swap_gas.insert(DexKind::Balancer, 120_000);
        swap_gas.insert(DexKind::DODO, 80_000);
        swap_gas.insert(DexKind::PancakeSwap, 65_000);
        swap_gas.insert(DexKind::Maverick, 90_000);
        swap_gas.insert(DexKind::FluidDex, 70_000);
        swap_gas.insert(DexKind::Bancor, 140_000);

        let mut flash_gas = HashMap::new();
        flash_gas.insert(FlashProvider::None, 0);
        flash_gas.insert(FlashProvider::Balancer, 100_000);
        flash_gas.insert(FlashProvider::AaveV3, 150_000);
        flash_gas.insert(FlashProvider::UniswapV3Flash, 80_000);

        Self {
            base_tx_gas: 21_000,
            contract_overhead: 50_000,
            per_hop_overhead: 10_000,
            transfer_gas: 30_000,
            buffer_pct: 1.15,
            swap_gas,
            flash_gas,
        }
    }

    /// Estimate gas for a complete route
    pub fn estimate(&self, route: &GasRoute) -> GasBreakdown {
        let mut swap_costs: u64 = 0;
        let mut transfer_costs: u64 = 0;

        for (i, hop) in route.hops.iter().enumerate() {
            let swap = self.swap_gas.get(&hop.dex).copied().unwrap_or(100_000);
            swap_costs += swap;
            swap_costs += self.per_hop_overhead;

            if i < route.hops.len() - 1 {
                transfer_costs += self.transfer_gas;
            }
        }

        let flash_overhead = self
            .flash_gas
            .get(&route.flash_provider)
            .copied()
            .unwrap_or(0);

        let mut bundle_overhead: u64 = 0;
        if route.is_bundle {
            bundle_overhead += 25_000;
        }
        if route.is_sandwich {
            bundle_overhead += 30_000;
            bundle_overhead += 200_000;
        }

        let raw_total = self.base_tx_gas
            + self.contract_overhead
            + swap_costs
            + transfer_costs
            + flash_overhead
            + bundle_overhead;

        let total_gas = (raw_total as f64 * self.buffer_pct) as u64;

        GasBreakdown {
            total_gas,
            base_tx: self.base_tx_gas,
            contract_overhead: self.contract_overhead,
            swap_costs,
            transfer_costs,
            flash_overhead,
            bundle_overhead,
            buffer_pct: self.buffer_pct,
        }
    }

    /// Quick estimate for backrun (2-hop: reverse + forward)
    pub fn estimate_backrun(&self, dex_in: DexKind, dex_out: DexKind, flash: FlashProvider) -> u64 {
        let route = GasRoute {
            hops: vec![GasHop { dex: dex_in }, GasHop { dex: dex_out }],
            flash_provider: flash,
            is_bundle: true,
            is_sandwich: false,
        };
        self.estimate(&route).total_gas
    }

    /// Quick estimate for cyclic arb (N-hop round trip)
    pub fn estimate_cyclic(&self, hops: &[DexKind], flash: FlashProvider) -> u64 {
        let route = GasRoute {
            hops: hops.iter().map(|&d| GasHop { dex: d }).collect(),
            flash_provider: flash,
            is_bundle: false,
            is_sandwich: false,
        };
        self.estimate(&route).total_gas
    }

    /// Quick estimate for flash loan arb (2-hop: buy + sell)
    pub fn estimate_flash_arb(
        &self,
        dex_buy: DexKind,
        dex_sell: DexKind,
        flash: FlashProvider,
    ) -> u64 {
        self.estimate_cyclic(&[dex_buy, dex_sell], flash)
    }

    /// Convert DexKind from string (for strategy integration)
    pub fn dex_from_name(name: &str) -> DexKind {
        match name.to_lowercase().as_str() {
            "uniswapv2" | "v2" => DexKind::UniswapV2,
            "uniswapv3" | "v3" => DexKind::UniswapV3,
            "uniswapv4" | "v4" => DexKind::UniswapV4,
            "sushiswap" | "sushi" => DexKind::SushiSwap,
            "curve" => DexKind::Curve,
            "balancer" | "bal" => DexKind::Balancer,
            "dodo" => DexKind::DODO,
            "pancakeswap" | "pancake" => DexKind::PancakeSwap,
            "maverick" => DexKind::Maverick,
            "fluiddex" | "fluid" => DexKind::FluidDex,
            "bancor" => DexKind::Bancor,
            _ => DexKind::UniswapV2,
        }
    }
}

impl Default for GasEstimator {
    fn default() -> Self {
        Self::new()
    }
}

/// Global singleton for all strategies to use
use once_cell::sync::Lazy;
pub static GLOBAL_GAS_ESTIMATOR: Lazy<GasEstimator> = Lazy::new(GasEstimator::new);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cyclic_3hop_v2() {
        let estimator = GasEstimator::new();
        let route = GasRoute {
            hops: vec![
                GasHop {
                    dex: DexKind::UniswapV2,
                },
                GasHop {
                    dex: DexKind::UniswapV2,
                },
                GasHop {
                    dex: DexKind::UniswapV2,
                },
            ],
            flash_provider: FlashProvider::Balancer,
            is_bundle: false,
            is_sandwich: false,
        };
        let breakdown = estimator.estimate(&route);
        assert!(breakdown.total_gas > 0);
        println!("3-hop V2 cyclic: {} gas", breakdown.total_gas);
    }

    #[test]
    fn test_backrun_2hop() {
        let estimator = GasEstimator::new();
        let gas = estimator.estimate_backrun(
            DexKind::UniswapV3,
            DexKind::UniswapV2,
            FlashProvider::Balancer,
        );
        assert!(gas > 0);
        println!("Backrun 2-hop: {} gas", gas);
    }

    #[test]
    fn test_flash_arb() {
        let estimator = GasEstimator::new();
        let gas = estimator.estimate_flash_arb(
            DexKind::UniswapV2,
            DexKind::SushiSwap,
            FlashProvider::AaveV3,
        );
        assert!(gas > 0);
        println!("Flash arb: {} gas", gas);
    }

    #[test]
    fn test_sandwich() {
        let estimator = GasEstimator::new();
        let route = GasRoute {
            hops: vec![
                GasHop {
                    dex: DexKind::UniswapV2,
                },
                GasHop {
                    dex: DexKind::UniswapV2,
                },
            ],
            flash_provider: FlashProvider::Balancer,
            is_bundle: false,
            is_sandwich: true,
        };
        let breakdown = estimator.estimate(&route);
        assert!(breakdown.bundle_overhead > 0);
        println!(
            "Sandwich: {} gas (bundle overhead: {})",
            breakdown.total_gas, breakdown.bundle_overhead
        );
    }
}
