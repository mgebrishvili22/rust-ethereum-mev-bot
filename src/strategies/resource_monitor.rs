//! Resource monitoring for MEV bot

use std::sync::Arc;
use tokio::sync::RwLock;

/// Health status of the system
#[derive(Clone, Debug, PartialEq)]
pub enum HealthStatus {
    Healthy,
    Degraded,
    Critical,
    Overloaded,
}

/// Resource statistics
#[derive(Clone, Debug, Default)]
pub struct ResourceStats {
    pub memory_used_mb: usize,
    pub cpu_percent: f64,
    pub active_tasks: usize,
}

/// Shared resource monitor
pub struct SharedResourceMonitor {
    status: RwLock<HealthStatus>,
    stats: RwLock<ResourceStats>,
}

impl SharedResourceMonitor {
    pub fn new() -> Self {
        Self {
            status: RwLock::new(HealthStatus::Healthy),
            stats: RwLock::new(ResourceStats::default()),
        }
    }

    pub async fn get_status(&self) -> HealthStatus {
        self.status.read().await.clone()
    }

    pub async fn health_status(&self) -> HealthStatus {
        self.status.read().await.clone()
    }

    pub async fn is_healthy(&self) -> bool {
        *self.status.read().await == HealthStatus::Healthy
    }

    pub fn recommend(&self, _strategy: &str) -> bool {
        true
    }

    pub fn should_accept(&self, _strategy: &str) -> bool {
        true
    }

    pub async fn stats(&self) -> ResourceStats {
        self.stats.read().await.clone()
    }
}

impl Default for SharedResourceMonitor {
    fn default() -> Self {
        Self::new()
    }
}

/// Resource limits configuration
pub struct ResourceLimits {
    pub max_memory_mb: usize,
    pub max_cpu_percent: f64,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_memory_mb: 1024,
            max_cpu_percent: 80.0,
        }
    }
}

/// Create a shared resource monitor
pub fn create_shared_monitor(_limits: ResourceLimits) -> Arc<SharedResourceMonitor> {
    Arc::new(SharedResourceMonitor::new())
}
