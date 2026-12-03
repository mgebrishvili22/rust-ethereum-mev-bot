//! Adaptive Scheduler - Dynamically schedules strategy execution based on load

use std::cmp::Ordering;
use std::collections::{BinaryHeap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Notify, RwLock};

/// Task priority level
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskPriority {
    Critical = 4,   // Must execute immediately (liquidations)
    High = 3,       // Time-sensitive (sandwich, backrun)
    Normal = 2,     // Standard (cyclic arb)
    Low = 1,        // Can wait (analysis)
    Background = 0, // When idle
}

/// Scheduled task
#[derive(Debug, Clone)]
pub struct ScheduledTask {
    pub id: u64,
    pub strategy_name: String,
    pub priority: TaskPriority,
    pub deadline: Option<Instant>,
    pub created_at: Instant,
    pub estimated_duration_ms: u64,
}

impl Eq for ScheduledTask {}

impl PartialEq for ScheduledTask {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Ord for ScheduledTask {
    fn cmp(&self, other: &Self) -> Ordering {
        // Higher priority first, then earlier deadline
        match (self.priority as u8).cmp(&(other.priority as u8)) {
            Ordering::Equal => {
                match (&self.deadline, &other.deadline) {
                    (Some(a), Some(b)) => b.cmp(a), // Earlier deadline = higher priority
                    (Some(_), None) => Ordering::Greater,
                    (None, Some(_)) => Ordering::Less,
                    (None, None) => other.created_at.cmp(&self.created_at),
                }
            }
            other => other,
        }
    }
}

impl PartialOrd for ScheduledTask {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Load level assessment
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LoadLevel {
    Idle,       // < 20% capacity
    Light,      // 20-50%
    Normal,     // 50-75%
    Heavy,      // 75-90%
    Overloaded, // > 90%
}

/// Scheduler statistics
#[derive(Debug, Clone, Default)]
pub struct SchedulerStats {
    pub total_scheduled: u64,
    pub total_executed: u64,
    pub total_dropped: u64,
    pub avg_wait_time_ms: f64,
    pub avg_execution_time_ms: f64,
    pub current_queue_size: usize,
}

/// The Adaptive Scheduler
pub struct AdaptiveScheduler {
    /// Priority queue of tasks
    queue: RwLock<BinaryHeap<ScheduledTask>>,

    /// Recent execution history for load assessment
    execution_history: RwLock<VecDeque<(Instant, Duration)>>,

    /// Maximum queue size
    max_queue_size: usize,

    /// Notification for new tasks
    notify: Arc<Notify>,

    /// Next task ID
    next_id: RwLock<u64>,

    /// Stats
    stats: RwLock<SchedulerStats>,

    /// Time window for load calculation (seconds)
    load_window_secs: u64,

    /// Maximum concurrent tasks
    max_concurrent: usize,

    /// Currently running tasks
    running_count: RwLock<usize>,
}

impl AdaptiveScheduler {
    pub fn new(max_queue_size: usize, max_concurrent: usize) -> Self {
        Self {
            queue: RwLock::new(BinaryHeap::new()),
            execution_history: RwLock::new(VecDeque::new()),
            max_queue_size,
            notify: Arc::new(Notify::new()),
            next_id: RwLock::new(0),
            stats: RwLock::new(SchedulerStats::default()),
            load_window_secs: 10,
            max_concurrent,
            running_count: RwLock::new(0),
        }
    }

    /// Schedule a new task
    pub async fn schedule(
        &self,
        strategy_name: &str,
        priority: TaskPriority,
        deadline_ms: Option<u64>,
    ) -> Result<u64, String> {
        let mut queue = self.queue.write().await;

        // Check queue capacity
        if queue.len() >= self.max_queue_size {
            // Try to drop low priority tasks
            if priority as u8 <= TaskPriority::Low as u8 {
                let mut stats = self.stats.write().await;
                stats.total_dropped += 1;
                return Err("Queue full, task dropped".to_string());
            }
            // Remove lowest priority task
            let tasks: Vec<_> = queue.drain().collect();
            let mut new_queue = BinaryHeap::new();
            for task in tasks.into_iter().skip(1) {
                new_queue.push(task);
            }
            *queue = new_queue;
        }

        let mut id = self.next_id.write().await;
        let task_id = *id;
        *id += 1;

        let task = ScheduledTask {
            id: task_id,
            strategy_name: strategy_name.to_string(),
            priority,
            deadline: deadline_ms.map(|ms| Instant::now() + Duration::from_millis(ms)),
            created_at: Instant::now(),
            estimated_duration_ms: 20, // Default estimate
        };

        queue.push(task);

        let mut stats = self.stats.write().await;
        stats.total_scheduled += 1;
        stats.current_queue_size = queue.len();

        self.notify.notify_one();

        Ok(task_id)
    }

    /// Get next task to execute
    pub async fn next_task(&self) -> Option<ScheduledTask> {
        // Check if we can run more tasks
        let running = *self.running_count.read().await;
        if running >= self.max_concurrent {
            return None;
        }

        let mut queue = self.queue.write().await;

        // Remove expired tasks
        let now = Instant::now();
        let tasks: Vec<_> = queue.drain().collect();
        let mut new_queue = BinaryHeap::new();
        let mut dropped = 0;

        for task in tasks {
            if let Some(deadline) = task.deadline {
                if now > deadline {
                    dropped += 1;
                    continue;
                }
            }
            new_queue.push(task);
        }
        *queue = new_queue;

        if dropped > 0 {
            let mut stats = self.stats.write().await;
            stats.total_dropped += dropped;
        }

        let task = queue.pop();

        if task.is_some() {
            *self.running_count.write().await += 1;
            let mut stats = self.stats.write().await;
            stats.current_queue_size = queue.len();
        }

        task
    }

    /// Mark task as completed
    pub async fn complete_task(&self, _task_id: u64, execution_time: Duration) {
        *self.running_count.write().await -= 1;

        // Record execution
        let mut history = self.execution_history.write().await;
        history.push_back((Instant::now(), execution_time));

        // Keep only recent history
        let cutoff = Instant::now() - Duration::from_secs(self.load_window_secs);
        while history.front().map(|(t, _)| *t < cutoff).unwrap_or(false) {
            history.pop_front();
        }

        // Update stats
        let mut stats = self.stats.write().await;
        stats.total_executed += 1;
        let exec_ms = execution_time.as_millis() as f64;
        stats.avg_execution_time_ms =
            (stats.avg_execution_time_ms * (stats.total_executed - 1) as f64 + exec_ms)
                / stats.total_executed as f64;
    }

    /// Assess current load level
    pub async fn assess_load(&self) -> LoadLevel {
        let history = self.execution_history.read().await;
        let queue = self.queue.read().await;
        let running = *self.running_count.read().await;

        // Calculate utilization
        let total_exec_time: u64 = history.iter().map(|(_, d)| d.as_millis() as u64).sum();
        let window_ms = self.load_window_secs * 1000;
        let utilization = (total_exec_time as f64 / window_ms as f64).min(1.0);

        // Factor in queue size and running tasks
        let queue_factor = queue.len() as f64 / self.max_queue_size as f64;
        let running_factor = running as f64 / self.max_concurrent as f64;

        let load_score = utilization * 0.4 + queue_factor * 0.3 + running_factor * 0.3;

        if load_score < 0.2 {
            LoadLevel::Idle
        } else if load_score < 0.5 {
            LoadLevel::Light
        } else if load_score < 0.75 {
            LoadLevel::Normal
        } else if load_score < 0.9 {
            LoadLevel::Heavy
        } else {
            LoadLevel::Overloaded
        }
    }

    /// Wait for next task notification
    pub async fn wait_for_task(&self) {
        self.notify.notified().await;
    }

    /// Get current stats
    pub async fn stats(&self) -> SchedulerStats {
        self.stats.read().await.clone()
    }

    /// Clear queue
    pub async fn clear(&self) {
        self.queue.write().await.clear();
        let mut stats = self.stats.write().await;
        stats.current_queue_size = 0;
    }

    /// Adjust based on load
    pub async fn should_accept_task(&self, priority: TaskPriority) -> bool {
        let load = self.assess_load().await;

        match load {
            LoadLevel::Overloaded => priority as u8 >= TaskPriority::High as u8,
            LoadLevel::Heavy => priority as u8 >= TaskPriority::Normal as u8,
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_priority_ordering() {
        let scheduler = AdaptiveScheduler::new(100, 4);

        scheduler
            .schedule("low", TaskPriority::Low, None)
            .await
            .unwrap();
        scheduler
            .schedule("critical", TaskPriority::Critical, None)
            .await
            .unwrap();
        scheduler
            .schedule("normal", TaskPriority::Normal, None)
            .await
            .unwrap();

        let task1 = scheduler.next_task().await.unwrap();
        assert_eq!(task1.priority, TaskPriority::Critical);

        scheduler
            .complete_task(task1.id, Duration::from_millis(10))
            .await;

        let task2 = scheduler.next_task().await.unwrap();
        assert_eq!(task2.priority, TaskPriority::Normal);
    }

    #[tokio::test]
    async fn test_load_assessment() {
        let scheduler = AdaptiveScheduler::new(100, 4);

        // Should be idle initially
        assert_eq!(scheduler.assess_load().await, LoadLevel::Idle);
    }
}
