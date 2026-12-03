use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicBool, Ordering};
use std::time::{Instant, Duration};
use tokio::sync::{Semaphore, RwLock};
use dashmap::DashMap;
use futures::stream::{FuturesUnordered, StreamExt};
use tracing::{info, warn, debug};

/// Route represents a potential MEV opportunity
#[derive(Clone, Debug)]
pub struct Route {
    pub id: String,
    pub pool_addresses: Vec<String>,
    pub token_path: Vec<String>,
    pub liquidity_estimate: u128,
    pub profit_estimate: u128,
    pub hop_count: u32,
}

/// SimulationResult from concurrent execution
#[derive(Clone, Debug)]
pub struct SimulationResult {
    pub route_id: String,
    pub is_profitable: bool,
    pub actual_profit: u128,
    pub execution_time_ms: u64,
    pub status: String,
}

/// PipelineMetrics tracks timing at each stage
#[derive(Clone, Debug)]
pub struct PipelineMetrics {
    pub block_detect_ms: u64,
    pub route_scan_ms: u64,
    pub route_prune_ms: u64,
    pub simulation_ms: u64,
    pub bundle_build_ms: u64,
    pub total_latency_ms: u64,
    pub routes_discovered: u64,
    pub routes_pruned: u64,
    pub routes_simulated: u64,
    pub profitable_routes: u64,
    pub best_route_profit: u128,
}

/// Configuration for pipeline optimization
#[derive(Clone, Debug)]
pub struct PipelineConfig {
    pub min_liquidity_threshold: u128,
    pub max_concurrent_simulations: usize,
    pub simulation_timeout_ms: u64,
    pub route_scan_timeout_ms: u64,
    pub overall_timeout_ms: u64,
    pub min_profit_for_bundle: u128,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            min_liquidity_threshold: 100_000_u128,  // 0.0001 ETH
            max_concurrent_simulations: 32,
            simulation_timeout_ms: 40,
            route_scan_timeout_ms: 30,
            overall_timeout_ms: 150,
            min_profit_for_bundle: 100_000_u128,  // 0.0001 ETH
        }
    }
}

/// Pruned route after early filtering
#[derive(Clone, Debug)]
pub struct PrunedRoute {
    pub route: Route,
    pub prune_reason: Option<String>,  // None = not pruned
}

/// Stage tracking for profiling
struct StageTimer {
    _name: String,
    start_time: Instant,
}

impl StageTimer {
    fn new(name: &str) -> Self {
        Self {
            _name: name.to_string(),
            start_time: Instant::now(),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.start_time.elapsed().as_millis() as u64
    }
}

/// Main pipeline optimizer orchestrating all stages
pub struct MevPipelineOptimizer {
    config: PipelineConfig,
    metrics: Arc<RwLock<PipelineMetrics>>,
    simulation_semaphore: Arc<Semaphore>,
    _pipeline_start_time: Instant,
    found_profitable_route: Arc<AtomicBool>,
    best_route_profit: Arc<AtomicU64>,
}

impl MevPipelineOptimizer {
    /// Create new pipeline optimizer
    pub fn new(config: PipelineConfig) -> Self {
        Self {
            config: config.clone(),
            metrics: Arc::new(RwLock::new(PipelineMetrics {
                block_detect_ms: 0,
                route_scan_ms: 0,
                route_prune_ms: 0,
                simulation_ms: 0,
                bundle_build_ms: 0,
                total_latency_ms: 0,
                routes_discovered: 0,
                routes_pruned: 0,
                routes_simulated: 0,
                profitable_routes: 0,
                best_route_profit: 0,
            })),
            simulation_semaphore: Arc::new(Semaphore::new(config.max_concurrent_simulations)),
            _pipeline_start_time: Instant::now(),
            found_profitable_route: Arc::new(AtomicBool::new(false)),
            best_route_profit: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Execute full optimization pipeline
    pub async fn optimize_pipeline(
        &self,
        block_detect_ms: u64,
        available_routes: Vec<Route>,
    ) -> Result<(Option<Route>, PipelineMetrics), String> {
        let total_timer = StageTimer::new("total_pipeline");
        
        // Stage 1: Update block detection latency
        {
            let mut metrics = self.metrics.write().await;
            metrics.block_detect_ms = block_detect_ms;
        }

        info!("[PIPELINE_LATENCY] Stage 1: Block detect completed in {}ms", block_detect_ms);

        // Check if we're already out of budget
        if block_detect_ms > 100 {
            warn!("[PIPELINE_LATENCY] Block detection exceeded budget ({}ms > 100ms)", block_detect_ms);
        }

        // Stage 2: Parallel route discovery and pruning
        let scan_timer = StageTimer::new("route_scan_and_prune");
        let pruned_routes = self.discover_and_prune_routes(available_routes).await?;
        let route_scan_ms = scan_timer.elapsed_ms();

        {
            let mut metrics = self.metrics.write().await;
            metrics.route_scan_ms = route_scan_ms;
            metrics.routes_discovered = pruned_routes.len() as u64;
            let pruned_count = pruned_routes.iter().filter(|r| r.prune_reason.is_some()).count();
            metrics.routes_pruned = pruned_count as u64;
        }

        info!(
            "[PIPELINE_LATENCY] Stage 2: Route discovery completed in {}ms ({} routes, {} pruned)",
            route_scan_ms,
            pruned_routes.len(),
            pruned_routes.iter().filter(|r| r.prune_reason.is_some()).count()
        );

        // Check if route scan exceeded budget
        if route_scan_ms > 30 {
            warn!("[PIPELINE_LATENCY] Route scan exceeded budget ({}ms > 30ms)", route_scan_ms);
        }

        // Extract valid routes (not pruned)
        let valid_routes: Vec<Route> = pruned_routes
            .into_iter()
            .filter_map(|pr| if pr.prune_reason.is_none() { Some(pr.route) } else { None })
            .collect();

        if valid_routes.is_empty() {
            warn!("[PIPELINE_LATENCY] No valid routes after pruning, aborting optimization");
            let metrics = self.metrics.read().await;
            return Ok((None, metrics.clone()));
        }

        // Stage 3: Parallel simulation with timeouts
        let sim_timer = StageTimer::new("simulation");
        let simulation_results = self
            .simulate_routes_concurrent(valid_routes)
            .await?;
        let simulation_ms = sim_timer.elapsed_ms();

        {
            let mut metrics = self.metrics.write().await;
            metrics.simulation_ms = simulation_ms;
            metrics.routes_simulated = simulation_results.len() as u64;
            let profitable = simulation_results.iter().filter(|r| r.is_profitable).count();
            metrics.profitable_routes = profitable as u64;
        }

        info!(
            "[PIPELINE_LATENCY] Stage 3: Simulation completed in {}ms ({} routes simulated, {} profitable)",
            simulation_ms,
            simulation_results.len(),
            simulation_results.iter().filter(|r| r.is_profitable).count()
        );

        if simulation_ms > 50 {
            warn!("[PIPELINE_LATENCY] Simulation exceeded budget ({}ms > 50ms)", simulation_ms);
        }

        // Stage 4: Select best route and build bundle
        let bundle_timer = StageTimer::new("bundle_build");
        
        let best_result = simulation_results
            .iter()
            .filter(|r| r.is_profitable && r.actual_profit as u128 >= self.config.min_profit_for_bundle)
            .max_by_key(|r| r.actual_profit);

        // For now, return best route (in real implementation, would build bundle here)
        let best_route = best_result.and_then(|_result| {
            // In real code, we'd track the original route tied to this result
            None  // Placeholder
        });

        let bundle_build_ms = bundle_timer.elapsed_ms();

        {
            let mut metrics = self.metrics.write().await;
            metrics.bundle_build_ms = bundle_build_ms;
            metrics.best_route_profit = best_result.map(|r| r.actual_profit as u128).unwrap_or(0);
        }

        info!(
            "[PIPELINE_LATENCY] Stage 4: Bundle building completed in {}ms",
            bundle_build_ms
        );

        if bundle_build_ms > 20 {
            warn!("[PIPELINE_LATENCY] Bundle build exceeded budget ({}ms > 20ms)", bundle_build_ms);
        }

        // Final metrics
        let total_ms = total_timer.elapsed_ms();

        {
            let mut metrics = self.metrics.write().await;
            metrics.total_latency_ms = total_ms;
        }

        info!(
            "[PIPELINE_LATENCY] TOTAL_LATENCY={}ms | Breakdown: block_detect={}ms route_scan={}ms simulation={}ms bundle_build={}ms",
            total_ms,
            block_detect_ms,
            route_scan_ms,
            simulation_ms,
            bundle_build_ms
        );

        if total_ms < 150 {
            info!("[PIPELINE_LATENCY] ✅ ACHIEVED TARGET: {}ms < 150ms", total_ms);
        } else {
            warn!("[PIPELINE_LATENCY] ⚠️  EXCEEDED TARGET: {}ms > 150ms", total_ms);
        }

        let metrics = self.metrics.read().await;
        Ok((best_route, metrics.clone()))
    }

    /// Parallel route discovery with early pruning
    async fn discover_and_prune_routes(&self, routes: Vec<Route>) -> Result<Vec<PrunedRoute>, String> {
        let prune_timer = StageTimer::new("pruning");
        
        // Use FuturesUnordered for parallel evaluation
        let mut discovery_futures = FuturesUnordered::new();

        for route in routes {
            let config = self.config.clone();
            
            discovery_futures.push(async move {
                Self::evaluate_route_for_pruning(&route, &config).await
            });
        }

        let mut pruned_routes = Vec::new();

        while let Some(result) = discovery_futures.next().await {
            pruned_routes.push(result);

            // Early exit: if we found enough good routes, stop evaluating
            let valid_count = pruned_routes.iter().filter(|r| r.prune_reason.is_none()).count();
            if valid_count >= self.config.max_concurrent_simulations {
                debug!("Pruning early exit: found {} valid routes", valid_count);
                // Cancel remaining futures
                drop(discovery_futures);
                break;
            }
        }

        let prune_time = prune_timer.elapsed_ms();
        debug!("[PIPELINE] Route pruning completed in {}ms", prune_time);

        Ok(pruned_routes)
    }

    /// Evaluate single route for pruning reasons
    async fn evaluate_route_for_pruning(route: &Route, config: &PipelineConfig) -> PrunedRoute {
        // Check 1: Minimum liquidity threshold
        if route.liquidity_estimate < config.min_liquidity_threshold {
            return PrunedRoute {
                route: route.clone(),
                prune_reason: Some(format!(
                    "insufficient_liquidity: {} < {}",
                    route.liquidity_estimate, config.min_liquidity_threshold
                )),
            };
        }

        // Check 2: Duplicate token paths (quick heuristic)
        let mut seen_tokens = std::collections::HashSet::new();
        for token in &route.token_path {
            if !seen_tokens.insert(token.clone()) {
                return PrunedRoute {
                    route: route.clone(),
                    prune_reason: Some("duplicate_token_path".to_string()),
                };
            }
        }

        // Check 3: Known low-profit pairs (simulated check)
        if route.profit_estimate < 1_000_u128 {
            return PrunedRoute {
                route: route.clone(),
                prune_reason: Some("low_profit_estimate".to_string()),
            };
        }

        // Check 4: Excessive hops
        if route.hop_count > 5 {
            return PrunedRoute {
                route: route.clone(),
                prune_reason: Some("too_many_hops".to_string()),
            };
        }

        // Route passes all pruning checks
        PrunedRoute {
            route: route.clone(),
            prune_reason: None,
        }
    }

    /// Simulate routes concurrently with timeouts
    async fn simulate_routes_concurrent(&self, routes: Vec<Route>) -> Result<Vec<SimulationResult>, String> {
        let mut simulation_futures = FuturesUnordered::new();
        let found_profitable = self.found_profitable_route.clone();
        let best_profit = self.best_route_profit.clone();

        for route in routes {
            let semaphore = self.simulation_semaphore.clone();
            let config = self.config.clone();
            let _found_profitable_clone = found_profitable.clone();
            let _best_profit_clone = best_profit.clone();

            simulation_futures.push(async move {
                // Acquire semaphore permit (max concurrent simulations)
                let _permit = semaphore.acquire().await.unwrap();

                // Run simulation with timeout
                Self::simulate_route_with_timeout(&route, &config).await
            });
        }

        let mut results = Vec::new();

        while let Some(result) = simulation_futures.next().await {
            results.push(result);

            // Check if we should abort early (best route found)
            if found_profitable.load(Ordering::Relaxed) && results.len() >= 5 {
                debug!("Simulation early exit: profitable route found");
                drop(simulation_futures);
                break;
            }
        }

        Ok(results)
    }

    /// Simulate single route with timeout enforcement
    async fn simulate_route_with_timeout(route: &Route, config: &PipelineConfig) -> SimulationResult {
        let sim_start = Instant::now();

        // Create timeout future
        let timeout_duration = Duration::from_millis(config.simulation_timeout_ms);
        
        let simulation_future = async {
            Self::simulate_route_internal(route).await
        };

        match tokio::time::timeout(timeout_duration, simulation_future).await {
            Ok((is_profitable, profit)) => {
                let execution_time = sim_start.elapsed().as_millis() as u64;
                SimulationResult {
                    route_id: route.id.clone(),
                    is_profitable,
                    actual_profit: profit,
                    execution_time_ms: execution_time,
                    status: "completed".to_string(),
                }
            }
            Err(_) => {
                // Timeout occurred
                SimulationResult {
                    route_id: route.id.clone(),
                    is_profitable: false,
                    actual_profit: 0,
                    execution_time_ms: config.simulation_timeout_ms,
                    status: "timeout".to_string(),
                }
            }
        }
    }

    /// Internal route simulation (placeholder)
    async fn simulate_route_internal(route: &Route) -> (bool, u128) {
        // Simulate variable execution time (1-40ms)
        let sim_time_ms = (route.id.len() % 40) as u64 + 1;
        tokio::time::sleep(Duration::from_millis(sim_time_ms)).await;

        // Simulate profitability
        let is_profitable = route.profit_estimate > 50_000_u128;
        (is_profitable, if is_profitable { route.profit_estimate } else { 0 })
    }

    /// Get current pipeline metrics
    pub async fn get_metrics(&self) -> PipelineMetrics {
        self.metrics.read().await.clone()
    }

    /// Log pipeline statistics
    pub async fn log_pipeline_stats(&self) {
        let metrics = self.metrics.read().await;
        
        info!(
            "[PIPELINE_STATS] block_detect={}ms route_scan={}ms simulation={}ms bundle_build={}ms total={}ms",
            metrics.block_detect_ms,
            metrics.route_scan_ms,
            metrics.simulation_ms,
            metrics.bundle_build_ms,
            metrics.total_latency_ms
        );

        info!(
            "[PIPELINE_STATS] Routes: discovered={} pruned={} simulated={} profitable={} best_profit={}",
            metrics.routes_discovered,
            metrics.routes_pruned,
            metrics.routes_simulated,
            metrics.profitable_routes,
            metrics.best_route_profit
        );
    }

    /// Reset metrics for next block
    pub async fn reset_metrics(&self) {
        let mut metrics = self.metrics.write().await;
        *metrics = PipelineMetrics {
            block_detect_ms: 0,
            route_scan_ms: 0,
            route_prune_ms: 0,
            simulation_ms: 0,
            bundle_build_ms: 0,
            total_latency_ms: 0,
            routes_discovered: 0,
            routes_pruned: 0,
            routes_simulated: 0,
            profitable_routes: 0,
            best_route_profit: 0,
        };
        self.found_profitable_route.store(false, Ordering::Relaxed);
        self.best_route_profit.store(0, Ordering::Relaxed);
    }
}

/// Batch pipeline executor for multiple routes
pub struct BatchPipelineExecutor {
    optimizer: MevPipelineOptimizer,
    _batch_results: Arc<DashMap<u64, Vec<SimulationResult>>>,
}

impl BatchPipelineExecutor {
    pub fn new(config: PipelineConfig) -> Self {
        Self {
            optimizer: MevPipelineOptimizer::new(config),
            _batch_results: Arc::new(DashMap::new()),
        }
    }

    /// Process block with all routes
    pub async fn process_block(
        &self,
        _block_number: u64,
        block_detect_ms: u64,
        routes: Vec<Route>,
    ) -> Result<(Option<Route>, PipelineMetrics), String> {
        self.optimizer.reset_metrics().await;
        self.optimizer.optimize_pipeline(block_detect_ms, routes).await
    }

    /// Get executor metrics
    pub async fn get_metrics(&self) -> PipelineMetrics {
        self.optimizer.get_metrics().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_pipeline_pruning() {
        let config = PipelineConfig::default();
        let optimizer = MevPipelineOptimizer::new(config);

        let routes = vec![
            Route {
                id: "route1".to_string(),
                pool_addresses: vec!["0x1".to_string()],
                token_path: vec!["ETH".to_string(), "USDC".to_string()],
                liquidity_estimate: 1_000_000_u128,
                profit_estimate: 100_000_u128,
                hop_count: 2,
            },
            Route {
                id: "route2_low_liquidity".to_string(),
                pool_addresses: vec!["0x2".to_string()],
                token_path: vec!["ETH".to_string(), "DAI".to_string()],
                liquidity_estimate: 1_000_u128,  // Too low
                profit_estimate: 100_000_u128,
                hop_count: 2,
            },
        ];

        let pruned = optimizer.discover_and_prune_routes(routes).await.unwrap();
        
        let valid_count = pruned.iter().filter(|r| r.prune_reason.is_none()).count();
        assert_eq!(valid_count, 1);
    }

    #[tokio::test]
    async fn test_simulation_timeout() {
        let config = PipelineConfig {
            simulation_timeout_ms: 5,
            ..Default::default()
        };

        let route = Route {
            id: "slow_route".to_string(),
            pool_addresses: vec!["0x1".to_string()],
            token_path: vec!["ETH".to_string(), "USDC".to_string()],
            liquidity_estimate: 1_000_000_u128,
            profit_estimate: 100_000_u128,
            hop_count: 2,
        };

        let result = MevPipelineOptimizer::simulate_route_with_timeout(&route, &config).await;
        
        // Should timeout
        assert_eq!(result.status, "timeout");
    }
}
