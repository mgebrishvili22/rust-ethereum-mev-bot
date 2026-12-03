use tracing::debug;

/// FIX #21: Bribe Optimizer with lower minimum (5% instead of 10%)
/// and better gas estimation
pub struct BribeOptimizer {
    /// Historical success rates by bribe percentage
    success_history: std::sync::RwLock<Vec<(u8, bool)>>,
}

impl BribeOptimizer {
    pub fn new() -> Self {
        Self {
            success_history: std::sync::RwLock::new(Vec::with_capacity(1000)),
        }
    }

    /// Calculate optimal bribe percentage based on:
    /// - Current gas price (higher gas = need more bribe to be competitive)
    /// - Competition level (0-10 scale)
    /// - Expected profit (higher profit = can afford more bribe)
    ///
    /// Returns: bribe percentage (5-99%)
    /// FIX #21: Min bribe lowered from 10% to 5% for low-competition scenarios
    pub fn calculate_optimal_bribe(
        &self,
        current_gas_gwei: u64,
        competition_level: u8,
        expected_profit_eth: f64,
    ) -> u8 {
        // Base bribe: 50% of profit
        let base_bribe = 50u8;
        
        // Gas adjustment: +1% per 10 gwei above 30
        let gas_adjustment = if current_gas_gwei > 30 {
            ((current_gas_gwei - 30) / 10) as i8
        } else {
            0
        };
        
        // Competition adjustment: +5% per competition level
        let competition_adjustment = (competition_level as i8) * 5;
        
        // Profit adjustment: if profit is very high, we can afford more bribe
        let profit_adjustment = if expected_profit_eth > 1.0 {
            10i8 // +10% for >1 ETH profit
        } else if expected_profit_eth > 0.1 {
            5i8 // +5% for >0.1 ETH profit
        } else {
            0i8
        };
        
        // Calculate final bribe
        let adjusted = (base_bribe as i8)
            .saturating_add(gas_adjustment)
            .saturating_add(competition_adjustment)
            .saturating_add(profit_adjustment);
        
        // FIX #21: Clamp to 5-99% (lowered min from 10%)
        let bribe = adjusted.clamp(5, 99) as u8;
        
        debug!(
            " Bribe calculation: base={}, gas_adj={}, comp_adj={}, profit_adj={} -> {}%",
            base_bribe, gas_adjustment, competition_adjustment, profit_adjustment, bribe
        );
        
        bribe
    }

    /// Record the result of a bundle submission for learning
    pub fn record_result(&self, bribe_percentage: u8, success: bool) {
        if let Ok(mut history) = self.success_history.write() {
            history.push((bribe_percentage, success));
            // Keep only last 1000 results
            if history.len() > 1000 {
                history.remove(0);
            }
        }
    }

    /// Get historical success rate for a given bribe percentage
    pub fn success_rate(&self, bribe_percentage: u8) -> Option<f64> {
        if let Ok(history) = self.success_history.read() {
            let matching: Vec<_> = history
                .iter()
                .filter(|(b, _)| (*b as i8 - bribe_percentage as i8).abs() <= 5)
                .collect();
            
            if matching.len() >= 10 {
                let successes = matching.iter().filter(|(_, s)| *s).count();
                return Some(successes as f64 / matching.len() as f64);
            }
        }
        None
    }
}

impl Default for BribeOptimizer {
    fn default() -> Self {
        Self::new()
    }
}
