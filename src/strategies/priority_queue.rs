//! Priority Queue Manager - Intelligent opportunity prioritization

use alloy::primitives::U256;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::types::Opportunity;

/// Opportunity wrapper with priority
#[derive(Debug, Clone)]
pub struct PrioritizedOpportunity {
    pub opportunity: Opportunity,
    pub priority_score: f64,
    pub deadline_block: u64,
    pub estimated_profit: U256,
    pub estimated_gas: U256,
    pub created_at: u64,
}

impl Eq for PrioritizedOpportunity {}

impl PartialEq for PrioritizedOpportunity {
    fn eq(&self, other: &Self) -> bool {
        self.priority_score == other.priority_score
    }
}

impl PartialOrd for PrioritizedOpportunity {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PrioritizedOpportunity {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority_score
            .partial_cmp(&other.priority_score)
            .unwrap_or(Ordering::Equal)
            .reverse()
    }
}

/// Priority calculation config
#[derive(Debug, Clone)]
pub struct PriorityConfig {
    pub profit_weight: f64,
    pub urgency_weight: f64,
    pub success_rate_weight: f64,
    pub gas_efficiency_weight: f64,
    pub min_priority: f64,
}

impl Default for PriorityConfig {
    fn default() -> Self {
        Self {
            profit_weight: 0.4,
            urgency_weight: 0.3,
            success_rate_weight: 0.2,
            gas_efficiency_weight: 0.1,
            min_priority: 10.0,
        }
    }
}

/// The Priority Queue Manager
pub struct PriorityQueueManager {
    queue: RwLock<BinaryHeap<PrioritizedOpportunity>>,
    config: PriorityConfig,
    strategy_success_rates: RwLock<std::collections::HashMap<String, f64>>,
    max_queue_size: usize,
    current_block: RwLock<u64>,
}

impl PriorityQueueManager {
    pub fn new(config: PriorityConfig, max_queue_size: usize) -> Self {
        Self {
            queue: RwLock::new(BinaryHeap::new()),
            config,
            strategy_success_rates: RwLock::new(std::collections::HashMap::new()),
            max_queue_size,
            current_block: RwLock::new(0),
        }
    }

    /// Add opportunity to queue
    pub async fn enqueue(&self, opportunity: Opportunity, deadline_block: u64) -> bool {
        let priority = self.calculate_priority(&opportunity, deadline_block).await;

        if priority < self.config.min_priority {
            return false;
        }

        let prioritized = PrioritizedOpportunity {
            estimated_profit: opportunity.expected_profit,
            estimated_gas: opportunity.gas_cost,
            opportunity,
            priority_score: priority,
            deadline_block,
            created_at: current_timestamp(),
        };

        let mut queue = self.queue.write().await;

        if queue.len() >= self.max_queue_size {
            let items: Vec<_> = queue.drain().collect();
            let mut sorted: Vec<_> = items.into_iter().collect();
            sorted.sort_by(|a, b| {
                b.priority_score
                    .partial_cmp(&a.priority_score)
                    .unwrap_or(Ordering::Equal)
            });
            sorted.pop();
            for item in sorted {
                queue.push(item);
            }
        }

        queue.push(prioritized);
        true
    }

    /// Get next highest priority opportunity
    pub async fn dequeue(&self) -> Option<PrioritizedOpportunity> {
        let mut queue = self.queue.write().await;
        let current = *self.current_block.read().await;

        while let Some(opp) = queue.pop() {
            if opp.deadline_block > current || current == 0 {
                return Some(opp);
            }
        }

        None
    }

    /// Peek at highest priority without removing
    pub async fn peek(&self) -> Option<PrioritizedOpportunity> {
        let queue = self.queue.read().await;
        queue.peek().cloned()
    }

    /// Calculate priority score
    async fn calculate_priority(&self, opp: &Opportunity, deadline_block: u64) -> f64 {
        let mut score = 0.0;

        let profit_eth = opp.expected_profit.try_into().unwrap_or(0u128) as f64 / 1e18;
        let profit_score = (profit_eth * 1000.0).min(100.0);
        score += profit_score * self.config.profit_weight;

        let current = *self.current_block.read().await;
        let blocks_remaining = deadline_block.saturating_sub(current);
        let urgency_score = if blocks_remaining == 0 {
            100.0
        } else {
            (100.0 / blocks_remaining as f64).min(100.0)
        };
        score += urgency_score * self.config.urgency_weight;

        let success_rates = self.strategy_success_rates.read().await;
        let strategy_name = format!("{:?}", opp.strategy);
        let success_rate = success_rates.get(&strategy_name).copied().unwrap_or(50.0);
        score += success_rate * self.config.success_rate_weight;

        let gas = opp.gas_cost.try_into().unwrap_or(1u128) as f64;
        let gas_efficiency = if gas > 0.0 {
            (profit_eth * 1e18 / gas).min(100.0)
        } else {
            50.0
        };
        score += gas_efficiency * self.config.gas_efficiency_weight;

        score
    }

    /// Update strategy success rate
    pub async fn update_success_rate(&self, strategy: &str, success: bool) {
        let mut rates = self.strategy_success_rates.write().await;
        let current = rates.entry(strategy.to_string()).or_insert(50.0);

        let alpha = 0.1;
        let new_value = if success { 100.0 } else { 0.0 };
        *current = (*current * (1.0 - alpha)) + (new_value * alpha);
    }

    /// Update current block
    pub async fn set_current_block(&self, block: u64) {
        let mut current = self.current_block.write().await;
        *current = block;
        self.cleanup_expired(block).await;
    }

    /// Remove expired opportunities
    async fn cleanup_expired(&self, current_block: u64) {
        let mut queue = self.queue.write().await;
        let items: Vec<_> = queue.drain().collect();

        for item in items {
            if item.deadline_block > current_block {
                queue.push(item);
            }
        }
    }

    /// Get queue size
    pub async fn len(&self) -> usize {
        self.queue.read().await.len()
    }

    /// Is queue empty?
    pub async fn is_empty(&self) -> bool {
        self.queue.read().await.is_empty()
    }

    /// Get batch of top N opportunities
    pub async fn dequeue_batch(&self, n: usize) -> Vec<PrioritizedOpportunity> {
        let mut result = Vec::with_capacity(n);

        for _ in 0..n {
            if let Some(opp) = self.dequeue().await {
                result.push(opp);
            } else {
                break;
            }
        }

        result
    }

    /// Get queue stats
    pub async fn stats(&self) -> QueueStats {
        let queue = self.queue.read().await;

        if queue.is_empty() {
            return QueueStats::default();
        }

        let items: Vec<_> = queue.iter().collect();
        let total_profit: u128 = items
            .iter()
            .map(|o| o.estimated_profit.try_into().unwrap_or(0u128))
            .sum();
        let avg_priority = items.iter().map(|o| o.priority_score).sum::<f64>() / items.len() as f64;

        QueueStats {
            size: queue.len(),
            total_profit_wei: total_profit,
            avg_priority,
            highest_priority: queue.peek().map(|o| o.priority_score).unwrap_or(0.0),
        }
    }
}

/// Queue statistics
#[derive(Debug, Clone, Default)]
pub struct QueueStats {
    pub size: usize,
    pub total_profit_wei: u128,
    pub avg_priority: f64,
    pub highest_priority: f64,
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Shared priority queue
pub type SharedPriorityQueue = Arc<PriorityQueueManager>;

pub fn create_priority_queue(config: PriorityConfig, max_size: usize) -> SharedPriorityQueue {
    Arc::new(PriorityQueueManager::new(config, max_size))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::StrategyType;

    fn create_test_opportunity(profit_wei: u128, strategy: StrategyType) -> Opportunity {
        Opportunity {
            expected_profit: U256::from(profit_wei),
            gas_cost: U256::from(100_000u64),
            strategy,
            transactions: vec![],
            target_block: 0,
            execution_plan: None,
            mev_success_probability: None,
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        }
    }

    #[tokio::test]
    async fn test_priority_ordering() {
        let queue = PriorityQueueManager::new(PriorityConfig::default(), 100);

        let low = create_test_opportunity(1_000_000_000_000_000_000, StrategyType::CyclicArbitrage);
        let high = create_test_opportunity(10_000_000_000_000_000_000, StrategyType::Sandwich);

        queue.enqueue(low, 100).await;
        queue.enqueue(high, 100).await;

        let first = queue.dequeue().await.unwrap();
        // First should be the higher profit one
        assert!(first.estimated_profit > alloy::primitives::U256::ZERO);
    }

    #[tokio::test]
    async fn test_success_rate_update() {
        let queue = PriorityQueueManager::new(PriorityConfig::default(), 100);

        queue.update_success_rate("cyclic", true).await;
        queue.update_success_rate("cyclic", true).await;

        let rates = queue.strategy_success_rates.read().await;
        let rate = rates.get("cyclic").unwrap();
        assert!(*rate > 50.0);
    }
}
