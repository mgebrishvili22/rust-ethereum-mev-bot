use axum::{
    Router,
    routing::{get, post},
    extract::{State, WebSocketUpgrade, ws::{Message, WebSocket}},
    response::{IntoResponse, Json},
    http::StatusCode,
};
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::broadcast;
use serde::Serialize;
use serde_json::json;
use futures::{SinkExt, StreamExt};
use super::{events::DashboardEvent, state::DashboardState};

/// Shared app state for axum handlers
#[derive(Clone)]
pub struct AppState {
    pub dashboard: Arc<DashboardState>,
    pub event_tx: broadcast::Sender<DashboardEvent>,
    pub kpi: Arc<crate::kpi::KpiTracker>,
    pub state: Arc<crate::state::State>,
    /// Graceful-shutdown signal — send ShutdownCommand to stop axum and trigger restart/exit.
    pub shutdown_tx: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<super::ShutdownCommand>>>>,
}

pub fn build_router(state: AppState) -> Router {
    // Check if built dashboard exists for static serving
    let serve_dir = if std::path::Path::new("dashboard/dist").exists() {
        tracing::info!("[DASHBOARD] Serving built dashboard from dashboard/dist/");
        Some(ServeDir::new("dashboard/dist"))
    } else {
        tracing::info!("[DASHBOARD] No built dashboard found. Run: cd dashboard && npm run build");
        None
    };

    let mut router = Router::new()
        // REST endpoints
        .route("/api/status", get(get_status))
        .route("/api/metrics", get(get_metrics))
        .route("/api/opportunities", get(get_recent_opportunities))
        .route("/api/bundles", get(get_recent_bundles))
        .route("/api/strategies", get(get_strategy_stats))
        .route("/api/kpi", get(get_kpi_snapshot))
        .route("/api/history/kpi", get(get_kpi_history))
        .route("/api/history/attempts", get(get_attempts_summary))
        // WebSocket
        .route("/ws/events", get(ws_handler))
        // Control endpoints
        .route("/api/control/pause", post(pause_bot))
        .route("/api/control/resume", post(resume_bot))
        .route("/api/control/shutdown", post(shutdown_bot))
        .route("/api/control/restart", post(restart_bot))
        // CORS for local dev
        .layer(CorsLayer::permissive())
        .with_state(state);

    // Add static file serving if dashboard is built
    if let Some(serve) = serve_dir {
        router = router.nest_service("/", serve);
    }

    router
}

// ===== REST HANDLERS =====

#[derive(Serialize)]
struct StatusResponse {
    current_block: u64,
    base_fee_gwei: f64,
    uptime_seconds: u64,
    dry_run: bool,
    paused: bool,
    total_pools: usize,
    opportunities_found: u64,
    opportunities_simulated: u64,
    bundles_submitted: u64,
    bundles_accepted: u64,
    bundles_included: u64,
    total_opportunities: u64,
    total_bundles_submitted: u64,
    total_bundles_included: u64,
    mempool_rate: f64,
    total_profit_usd: f64,
    realized_profit_usd: f64,
}

async fn get_status(State(state): State<AppState>) -> Json<StatusResponse> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let uptime_start = state.dashboard.uptime_start_secs.load(Ordering::Relaxed);
    let uptime = now.saturating_sub(uptime_start);

    Json(StatusResponse {
        current_block: state.dashboard.current_block.load(Ordering::Relaxed),
        base_fee_gwei: state.dashboard.base_fee_gwei.load(Ordering::Relaxed) as f64 / 1e9,
        uptime_seconds: uptime,
        dry_run: state.dashboard.dry_run_mode.load(Ordering::Relaxed),
        paused: state.dashboard.bot_paused.load(Ordering::Relaxed),
        total_pools: state.state.pools.len(),
        opportunities_found: state.dashboard.total_opportunities.load(Ordering::Relaxed),
        opportunities_simulated: state.dashboard.opportunities_simulated.load(Ordering::Relaxed),
        bundles_submitted: state.dashboard.total_bundles_submitted.load(Ordering::Relaxed),
        bundles_accepted: state.kpi.broadcast_ok.load(Ordering::Relaxed),
        bundles_included: state.dashboard.total_bundles_included.load(Ordering::Relaxed),
        total_opportunities: state.dashboard.total_opportunities.load(Ordering::Relaxed),
        total_bundles_submitted: state.dashboard.total_bundles_submitted.load(Ordering::Relaxed),
        total_bundles_included: state.dashboard.total_bundles_included.load(Ordering::Relaxed),
        mempool_rate: state.dashboard.get_mempool_rate(),
        total_profit_usd: state.dashboard.total_profit_cents.load(Ordering::Relaxed) as f64 / 100.0,
        realized_profit_usd: state.dashboard.realized_profit_cents.load(Ordering::Relaxed) as f64 / 100.0,
    })
}

#[derive(Serialize)]
struct MetricsResponse {
    signals: u64,
    exec_ok: u64,
    broadcast_ok: u64,
    included: u64,
    included_reverted: u64,
    signal_to_exec_rate: f64,
    exec_to_broadcast_rate: f64,
    broadcast_to_included_rate: f64,
}

async fn get_metrics(State(state): State<AppState>) -> Json<MetricsResponse> {
    let signals = state.kpi.signals.load(Ordering::Relaxed);
    let exec_ok = state.kpi.exec_ok.load(Ordering::Relaxed);
    let broadcast_ok = state.kpi.broadcast_ok.load(Ordering::Relaxed);
    let included = state.kpi.included.load(Ordering::Relaxed);
    let included_reverted = state.kpi.included_reverted.load(Ordering::Relaxed);

    let signal_to_exec = if signals > 0 { exec_ok as f64 / signals as f64 } else { 0.0 };
    let exec_to_broadcast = if exec_ok > 0 { broadcast_ok as f64 / exec_ok as f64 } else { 0.0 };
    let broadcast_to_included = if broadcast_ok > 0 { included as f64 / broadcast_ok as f64 } else { 0.0 };

    Json(MetricsResponse {
        signals,
        exec_ok,
        broadcast_ok,
        included,
        included_reverted,
        signal_to_exec_rate: signal_to_exec,
        exec_to_broadcast_rate: exec_to_broadcast,
        broadcast_to_included_rate: broadcast_to_included,
    })
}

async fn get_recent_opportunities(State(state): State<AppState>) -> Json<Vec<super::state::RecentOpportunity>> {
    let q = state.dashboard.recent_opportunities.read();
    Json(q.iter().cloned().collect())
}

async fn get_recent_bundles(State(state): State<AppState>) -> Json<Vec<super::state::RecentBundle>> {
    let q = state.dashboard.recent_bundles.read();
    Json(q.iter().cloned().collect())
}

#[derive(Serialize)]
struct StrategyStats {
    name: String,
    opportunities_found: u64,
    successes: u64,
    success_rate: f64,
}

async fn get_strategy_stats(State(state): State<AppState>) -> Json<Vec<StrategyStats>> {
    let mut stats: Vec<StrategyStats> = state.dashboard.strategy_stats
        .iter()
        .map(|entry| {
            let (opps, success) = *entry.value();
            let rate = if opps > 0 { success as f64 / opps as f64 } else { 0.0 };
            StrategyStats {
                name: entry.key().clone(),
                opportunities_found: opps,
                successes: success,
                success_rate: rate,
            }
        })
        .collect();
    stats.sort_by(|a, b| b.opportunities_found.cmp(&a.opportunities_found));
    Json(stats)
}

async fn get_kpi_snapshot(State(state): State<AppState>) -> Json<serde_json::Value> {
    let current_block = state.state.latest_block.load(Ordering::Relaxed);
    let snapshot = state.kpi.snapshot(current_block).await;
    Json(json!({
        "signals": snapshot.signals,
        "exec_ok": snapshot.exec_ok,
        "broadcast_ok": snapshot.broadcast_ok,
        "included": snapshot.included,
        "included_reverted": snapshot.included_reverted,
        "signal_to_exec_pct": snapshot.signal_to_exec_pct,
        "exec_to_broadcast_pct": snapshot.exec_to_broadcast_pct,
        "broadcast_to_included_pct": snapshot.broadcast_to_incl_pct,
        "estimated_pnl_usd": snapshot.estimated_pnl_usd,
        "realized_pnl_usd": snapshot.realized_pnl_usd,
        "miss_reasons": {
            "gas": snapshot.miss_gas,
            "stale": snapshot.miss_stale,
            "exec": snapshot.miss_exec,
            "builder": snapshot.miss_builder,
            "reverted": snapshot.miss_reverted,
            "expired": snapshot.miss_expired,
            "fee": snapshot.miss_fee,
        },
    }))
}

// ===== HISTORY ENDPOINTS =====

/// Returns all daily KPI snapshots from data/kpi_YYYY-MM-DD.json files
async fn get_kpi_history(_state: State<AppState>) -> Json<serde_json::Value> {
    let mut days: Vec<serde_json::Value> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("data") {
        let mut paths: Vec<_> = entries
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name().to_string_lossy().starts_with("kpi_")
                    && e.file_name().to_string_lossy().ends_with(".json")
            })
            .map(|e| e.path())
            .collect();
        paths.sort(); // chronological order

        for path in paths {
            let date = path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .trim_start_matches("kpi_")
                .to_string();
            if let Ok(content) = std::fs::read_to_string(&path) {
                if let Ok(mut obj) = serde_json::from_str::<serde_json::Value>(&content) {
                    obj["date"] = serde_json::Value::String(date);
                    days.push(obj);
                }
            }
        }
    }
    Json(serde_json::Value::Array(days))
}

/// Returns aggregated per-strategy stats from last 2000 telemetry attempt records
async fn get_attempts_summary(_state: State<AppState>) -> Json<serde_json::Value> {
    use std::collections::HashMap;

    #[derive(Default)]
    struct StratEntry {
        attempts: u64,
        exec_ok: u64,
        filtered: u64,
        total_net_usd: f64,
        best_net_usd: f64,
    }

    let mut strats: HashMap<String, StratEntry> = HashMap::new();
    let mut recent: Vec<serde_json::Value> = Vec::new();

    let path = "data/telemetry/attempts.jsonl";
    if let Ok(content) = std::fs::read_to_string(path) {
        // read last 2000 lines for performance
        let lines: Vec<&str> = content.lines().collect();
        let start = lines.len().saturating_sub(2000);
        for line in &lines[start..] {
            if let Ok(rec) = serde_json::from_str::<serde_json::Value>(line) {
                let strategy = rec["strategy"].as_str().unwrap_or("unknown").to_string();
                let event = rec["event"].as_str().unwrap_or("");
                let net_usd = rec["net_profit_usd"].as_f64().unwrap_or(0.0);
                let entry = strats.entry(strategy.clone()).or_default();
                entry.attempts += 1;
                if event.contains("ok") || event == "exec_ok" || event == "paper_ok" {
                    entry.exec_ok += 1;
                    entry.total_net_usd += net_usd;
                    if net_usd > entry.best_net_usd { entry.best_net_usd = net_usd; }
                }
                if event.contains("filtered") || event.contains("block") || event.contains("skip") {
                    entry.filtered += 1;
                }
                // collect last 20 distinct opportunity events for live feed
                if recent.len() < 20 && (event == "detected" || event == "gas_ok") {
                    recent.push(serde_json::json!({
                        "ts": rec["ts"],
                        "id": rec["opportunity_id"],
                        "strategy": strategy,
                        "event": event,
                        "net_usd": net_usd,
                        "block": rec["target_block"],
                    }));
                }
            }
        }
    }

    let strategy_stats: Vec<serde_json::Value> = strats.into_iter().map(|(name, e)| {
        serde_json::json!({
            "strategy": name,
            "attempts": e.attempts,
            "exec_ok": e.exec_ok,
            "filtered": e.filtered,
            "exec_rate_pct": if e.attempts > 0 { e.exec_ok as f64 / e.attempts as f64 * 100.0 } else { 0.0 },
            "total_net_usd": e.total_net_usd,
            "best_net_usd": e.best_net_usd,
            "avg_net_usd": if e.exec_ok > 0 { e.total_net_usd / e.exec_ok as f64 } else { 0.0 },
        })
    }).collect();

    Json(serde_json::json!({
        "strategy_stats": strategy_stats,
        "recent": recent,
    }))
}

// ===== WEBSOCKET HANDLER =====

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(socket: WebSocket, state: AppState) {
    let mut rx = state.event_tx.subscribe();
    let (mut sender, mut receiver) = socket.split();

    // Read task: process incoming Ping/Close frames from client.
    // axum auto-replies Pong to Ping, but we must drain the read side
    // or the connection stalls. Also detects client disconnect.
    let mut read_task = tokio::spawn(async move {
        while let Some(Ok(msg)) = receiver.next().await {
            if matches!(msg, Message::Close(_)) {
                break;
            }
        }
    });

    // Server-side ping every 30s to keep the connection alive through NAT/firewalls
    let mut ping_interval = tokio::time::interval(std::time::Duration::from_secs(30));
    ping_interval.tick().await; // consume the immediate first tick

    loop {
        tokio::select! {
            // Broadcast event from bot
            result = rx.recv() => {
                match result {
                    Ok(event) => {
                        let json = match serde_json::to_string(&event) {
                            Ok(j) => j,
                            Err(e) => {
                                tracing::warn!("[DASHBOARD-WS] Serialization error: {}", e);
                                continue;
                            }
                        };
                        if sender.send(Message::Text(json)).await.is_err() {
                            break; // client disconnected
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("[DASHBOARD-WS] Lagged by {} events, continuing", n);
                        continue; // skip missed events, stay connected
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        break; // channel closed, bot shutting down
                    }
                }
            }
            // Periodic ping to keep connection alive
            _ = ping_interval.tick() => {
                if sender.send(Message::Ping(vec![42])).await.is_err() {
                    break; // client gone
                }
            }
            // Client disconnected (read task ended)
            _ = &mut read_task => {
                break;
            }
        }
    }

    // Best-effort close
    let _ = sender.close().await;
}

// ===== CONTROL HANDLERS =====

async fn pause_bot(State(state): State<AppState>) -> StatusCode {
    state.dashboard.bot_paused.store(true, Ordering::SeqCst);
    tracing::info!("[DASHBOARD] Bot paused via control API");
    StatusCode::OK
}

async fn resume_bot(State(state): State<AppState>) -> StatusCode {
    state.dashboard.bot_paused.store(false, Ordering::SeqCst);
    tracing::info!("[DASHBOARD] Bot resumed via control API");
    StatusCode::OK
}

async fn shutdown_bot(State(state): State<AppState>) -> StatusCode {
    tracing::warn!("[DASHBOARD] ⚠️  Bot SHUTDOWN requested via control API");
    // Clear the env flag so start_server knows this is a clean shutdown (not restart).
    std::env::remove_var("_DASHBOARD_SHUTDOWN_CMD");
    if let Some(tx) = state.shutdown_tx.lock().await.take() {
        let _ = tx.send(super::ShutdownCommand::Shutdown);
    }
    StatusCode::OK
}

async fn restart_bot(State(state): State<AppState>) -> StatusCode {
    tracing::warn!("[DASHBOARD] 🔄 Bot RESTART requested via control API");
    // Set a flag so start_server knows to launch restart.bat after graceful shutdown.
    std::env::set_var("_DASHBOARD_SHUTDOWN_CMD", "restart");
    if let Some(tx) = state.shutdown_tx.lock().await.take() {
        let _ = tx.send(super::ShutdownCommand::Restart);
    }
    StatusCode::OK
}
