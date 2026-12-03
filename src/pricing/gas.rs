use alloy::providers::{Provider, RootProvider};
use alloy::transports::http::{Client, Http};
use anyhow::Result;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tracing::{info, debug, warn};

pub struct GasOracle {
    atomic_base_fee_wei: AtomicU64,
    atomic_priority_fee_gwei: AtomicU64,
    provider: Option<Arc<RootProvider>>,
    fallback_provider: Option<Arc<RootProvider>>,
}

impl GasOracle {
    #[inline]
    fn env_f64(name: &str, default: f64, min: f64, max: f64) -> f64 {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .map(|v| v.clamp(min, max))
            .unwrap_or(default)
    }

    #[inline]
    fn bid_profile() -> String {
        std::env::var("BUILDER_BID_PROFILE")
            .unwrap_or_else(|_| "balanced".to_string())
            .to_ascii_lowercase()
    }

    pub fn new(default_prio: u64) -> Self {
        Self {
            atomic_base_fee_wei: AtomicU64::new(20_000_000_000),
            atomic_priority_fee_gwei: AtomicU64::new(default_prio),
            provider: None,
            fallback_provider: None,
        }
    }

    pub fn with_provider(mut self, provider: Arc<RootProvider>) -> Self {
        self.provider = Some(provider);
        self
    }

    pub fn with_fallback_provider(mut self, provider: Arc<RootProvider>) -> Self {
        self.fallback_provider = Some(provider);
        self
    }

    /// SEED: Get initial gas prices immediately on startup
    pub async fn seed_prices(&self) -> Result<()> {
        // V46: Use primary node (Nethermind) as it is proven to be accurate!
        let p_to_use = self.provider.as_ref().or(self.fallback_provider.as_ref());
        
        if let Some(p) = p_to_use {
            match p.get_gas_price().await {
                Ok(gas_price) => {
                    // `eth_gasPrice` is only a startup quote; NewBlock events replace
                    // it with the exact base fee in wei. Keep sub-gwei precision.
                    let initial_gas_price_wei = gas_price.max(1_000_000_000).min(u64::MAX as u128) as u64;
                    self.atomic_base_fee_wei.store(initial_gas_price_wei, Ordering::Relaxed);
                    info!("[GAS-ORACLE] Seeded startup gas quote: {} wei/gas", initial_gas_price_wei);
                }
                Err(e) => {
                    self.atomic_base_fee_wei.store(15_000_000_000, Ordering::Relaxed);
                    info!("[GAS-ORACLE] Using default base fee: 15 gwei (seed error: {})", e);
                }
            }
        }
        Ok(())
    }

    pub fn update_from_block(&self, base_fee: u128) {
        // Store the header's exact value; integer-gwei truncation made low base fees
        // appear as zero and underpriced gas-cost estimates by up to almost 1 gwei.
        self.atomic_base_fee_wei.store(base_fee.min(u64::MAX as u128) as u64, Ordering::Relaxed);
    }

    pub fn get_fees(&self) -> (u128, u128) {
        let base_fee_wei = self.atomic_base_fee_wei.load(Ordering::Relaxed) as u128;
        let priority_fee_gwei = self.atomic_priority_fee_gwei.load(Ordering::Relaxed) as u128;
        (
            base_fee_wei,
            priority_fee_gwei.saturating_mul(1_000_000_000),
        )
    }

    /// ADAPTIVE BRIBE: profile-aware curve with hard cap from env.
    pub fn get_adaptive_bribe_pct(profit_usd: f64) -> f64 {
        let profile = Self::bid_profile();
        let base: f64 = match profile.as_str() {
            "conservative" => {
                if profit_usd < 10.0 { 0.05 } else if profit_usd < 25.0 { 0.08 } else if profit_usd < 100.0 { 0.12 } else if profit_usd < 500.0 { 0.18 } else { 0.25 }
            }
            "aggressive" => {
                if profit_usd < 10.0 { 0.10 } else if profit_usd < 25.0 { 0.15 } else if profit_usd < 100.0 { 0.20 } else if profit_usd < 500.0 { 0.30 } else { 0.40 }
            }
            _ => {
                if profit_usd < 10.0 { 0.08 } else if profit_usd < 25.0 { 0.12 } else if profit_usd < 100.0 { 0.16 } else if profit_usd < 500.0 { 0.24 } else { 0.35 }
            }
        };

        let cap = Self::env_f64("ADAPTIVE_BRIBE_MAX_PCT", 0.50, 0.05, 0.95);
        base.min(cap)
    }

    pub fn calculate_priority_fee(
        &self,
        target_fee: u128,
        profit_eth: f64,
        gas_limit: u64,
        profit_usd: f64,
    ) -> u128 {
        let bribe_pct = Self::get_adaptive_bribe_pct(profit_usd);
        let profit_wei = (profit_eth * 1e18) as u128;
        let bribe_wei = (profit_wei as f64 * bribe_pct) as u128;

        let gas_buffer_mult = Self::env_f64("GAS_LIMIT_BUFFER_MULT", 1.03, 1.00, 1.50);
        let adjusted_gas = ((gas_limit as f64) * gas_buffer_mult).ceil() as u128;
        let computed_priority_fee = if adjusted_gas > 0 {
            bribe_wei / adjusted_gas
        } else {
            0
        };
        // V46: Minimum priority fee is very low now because the network is very quiet
        let min_priority_fee = target_fee.max(100_000_000); // 0.1 gwei
        computed_priority_fee.max(min_priority_fee)
    }
}
