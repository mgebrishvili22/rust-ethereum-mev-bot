//! Hot-Swap Manager - Enable/disable strategies at runtime without restart

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Strategy state
#[derive(Debug, Clone, PartialEq)]
pub enum StrategyState {
    Active,
    Paused,
    Disabled,
    Warming,
    Cooling,
}

/// Strategy metadata
#[derive(Debug, Clone)]
pub struct StrategyInfo {
    pub name: String,
    pub state: StrategyState,
    pub priority: u8,
    pub enabled_at: Option<u64>,
    pub disabled_at: Option<u64>,
    pub reason: Option<String>,
}

/// Swap event
#[derive(Debug, Clone)]
pub struct SwapEvent {
    pub strategy: String,
    pub from_state: StrategyState,
    pub to_state: StrategyState,
    pub reason: String,
    pub timestamp: u64,
}

/// The Hot-Swap Manager
pub struct HotSwapManager {
    strategies: RwLock<HashMap<String, StrategyInfo>>,
    active_set: RwLock<HashSet<String>>,
    swap_history: RwLock<Vec<SwapEvent>>,
    default_priority: u8,
}

impl HotSwapManager {
    pub fn new() -> Self {
        Self {
            strategies: RwLock::new(HashMap::new()),
            active_set: RwLock::new(HashSet::new()),
            swap_history: RwLock::new(Vec::new()),
            default_priority: 50,
        }
    }

    /// Register a strategy
    pub async fn register(&self, name: &str, priority: u8) {
        let mut strategies = self.strategies.write().await;
        let mut active = self.active_set.write().await;

        let info = StrategyInfo {
            name: name.to_string(),
            state: StrategyState::Active,
            priority,
            enabled_at: Some(current_timestamp()),
            disabled_at: None,
            reason: None,
        };

        strategies.insert(name.to_string(), info);
        active.insert(name.to_string());
    }

    /// Enable a strategy
    pub async fn enable(&self, name: &str, reason: &str) -> Result<(), String> {
        let mut strategies = self.strategies.write().await;
        let mut active = self.active_set.write().await;

        let info = strategies
            .get_mut(name)
            .ok_or_else(|| format!("Strategy {} not found", name))?;

        let old_state = info.state.clone();
        if old_state == StrategyState::Active {
            return Ok(()); // Already active
        }

        info.state = StrategyState::Warming;
        info.enabled_at = Some(current_timestamp());
        info.reason = Some(reason.to_string());

        // Record swap event
        self.record_swap(name, old_state, StrategyState::Warming, reason)
            .await;

        // Complete warming
        info.state = StrategyState::Active;
        active.insert(name.to_string());

        Ok(())
    }

    /// Disable a strategy
    pub async fn disable(&self, name: &str, reason: &str) -> Result<(), String> {
        let mut strategies = self.strategies.write().await;
        let mut active = self.active_set.write().await;

        let info = strategies
            .get_mut(name)
            .ok_or_else(|| format!("Strategy {} not found", name))?;

        let old_state = info.state.clone();
        if old_state == StrategyState::Disabled {
            return Ok(()); // Already disabled
        }

        info.state = StrategyState::Cooling;
        info.disabled_at = Some(current_timestamp());
        info.reason = Some(reason.to_string());

        // Record swap event
        self.record_swap(name, old_state, StrategyState::Cooling, reason)
            .await;

        // Complete cooling
        info.state = StrategyState::Disabled;
        active.remove(name);

        Ok(())
    }

    /// Pause a strategy temporarily
    pub async fn pause(&self, name: &str, reason: &str) -> Result<(), String> {
        let mut strategies = self.strategies.write().await;
        let mut active = self.active_set.write().await;

        let info = strategies
            .get_mut(name)
            .ok_or_else(|| format!("Strategy {} not found", name))?;

        let old_state = info.state.clone();
        info.state = StrategyState::Paused;
        info.reason = Some(reason.to_string());

        self.record_swap(name, old_state, StrategyState::Paused, reason)
            .await;
        active.remove(name);

        Ok(())
    }

    /// Resume a paused strategy
    pub async fn resume(&self, name: &str, reason: &str) -> Result<(), String> {
        let mut strategies = self.strategies.write().await;
        let mut active = self.active_set.write().await;

        let info = strategies
            .get_mut(name)
            .ok_or_else(|| format!("Strategy {} not found", name))?;

        if info.state != StrategyState::Paused {
            return Err(format!("Strategy {} is not paused", name));
        }

        let old_state = info.state.clone();
        info.state = StrategyState::Active;
        info.reason = Some(reason.to_string());

        self.record_swap(name, old_state, StrategyState::Active, reason)
            .await;
        active.insert(name.to_string());

        Ok(())
    }

    /// Check if strategy is active
    pub async fn is_active(&self, name: &str) -> bool {
        let active = self.active_set.read().await;
        active.contains(name)
    }

    /// Get all active strategies
    pub async fn get_active(&self) -> Vec<String> {
        let active = self.active_set.read().await;
        active.iter().cloned().collect()
    }

    /// Get strategy info
    pub async fn get_info(&self, name: &str) -> Option<StrategyInfo> {
        let strategies = self.strategies.read().await;
        strategies.get(name).cloned()
    }

    /// Get all strategies
    pub async fn get_all(&self) -> Vec<StrategyInfo> {
        let strategies = self.strategies.read().await;
        strategies.values().cloned().collect()
    }

    /// Get swap history
    pub async fn get_history(&self, limit: usize) -> Vec<SwapEvent> {
        let history = self.swap_history.read().await;
        let start = history.len().saturating_sub(limit);
        history[start..].to_vec()
    }

    /// Record a swap event
    async fn record_swap(
        &self,
        strategy: &str,
        from: StrategyState,
        to: StrategyState,
        reason: &str,
    ) {
        let mut history = self.swap_history.write().await;
        history.push(SwapEvent {
            strategy: strategy.to_string(),
            from_state: from,
            to_state: to,
            reason: reason.to_string(),
            timestamp: current_timestamp(),
        });

        // Keep last 1000 events
        if history.len() > 1000 {
            history.remove(0);
        }
    }

    /// Batch enable strategies
    pub async fn batch_enable(&self, names: &[&str], reason: &str) -> Vec<Result<(), String>> {
        let mut results = Vec::new();
        for name in names {
            results.push(self.enable(name, reason).await);
        }
        results
    }

    /// Batch disable strategies
    pub async fn batch_disable(&self, names: &[&str], reason: &str) -> Vec<Result<(), String>> {
        let mut results = Vec::new();
        for name in names {
            results.push(self.disable(name, reason).await);
        }
        results
    }

    /// Disable all strategies
    pub async fn disable_all(&self, reason: &str) {
        let names: Vec<String> = {
            let strategies = self.strategies.read().await;
            strategies.keys().cloned().collect()
        };

        for name in names {
            let _ = self.disable(&name, reason).await;
        }
    }

    /// Enable only specific strategies, disable others
    pub async fn set_active(&self, names: &[&str], reason: &str) {
        let all_names: Vec<String> = {
            let strategies = self.strategies.read().await;
            strategies.keys().cloned().collect()
        };

        let enable_set: HashSet<&str> = names.iter().copied().collect();

        for name in &all_names {
            if enable_set.contains(name.as_str()) {
                let _ = self.enable(name, reason).await;
            } else {
                let _ = self.disable(name, reason).await;
            }
        }
    }

    /// Get count statistics
    pub async fn stats(&self) -> HotSwapStats {
        let strategies = self.strategies.read().await;

        let mut active = 0;
        let mut paused = 0;
        let mut disabled = 0;

        for info in strategies.values() {
            match info.state {
                StrategyState::Active => active += 1,
                StrategyState::Paused => paused += 1,
                StrategyState::Disabled => disabled += 1,
                _ => {}
            }
        }

        HotSwapStats {
            total: strategies.len(),
            active,
            paused,
            disabled,
        }
    }
}

impl Default for HotSwapManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Statistics
#[derive(Debug, Clone)]
pub struct HotSwapStats {
    pub total: usize,
    pub active: usize,
    pub paused: usize,
    pub disabled: usize,
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Shared hot-swap manager
pub type SharedHotSwapManager = Arc<HotSwapManager>;

pub fn create_shared_manager() -> SharedHotSwapManager {
    Arc::new(HotSwapManager::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_register_and_enable() {
        let manager = HotSwapManager::new();

        manager.register("cyclic", 80).await;
        manager.register("sandwich", 70).await;

        assert!(manager.is_active("cyclic").await);
        assert!(manager.is_active("sandwich").await);

        let active = manager.get_active().await;
        assert_eq!(active.len(), 2);
    }

    #[tokio::test]
    async fn test_pause_resume() {
        let manager = HotSwapManager::new();

        manager.register("cyclic", 80).await;

        manager.pause("cyclic", "Testing").await.unwrap();
        assert!(!manager.is_active("cyclic").await);

        manager.resume("cyclic", "Test complete").await.unwrap();
        assert!(manager.is_active("cyclic").await);
    }

    #[tokio::test]
    async fn test_set_active() {
        let manager = HotSwapManager::new();

        manager.register("a", 80).await;
        manager.register("b", 70).await;
        manager.register("c", 60).await;

        manager.set_active(&["a", "c"], "Only a and c").await;

        assert!(manager.is_active("a").await);
        assert!(!manager.is_active("b").await);
        assert!(manager.is_active("c").await);
    }
}
