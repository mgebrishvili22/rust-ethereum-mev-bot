#![allow(dead_code)]

pub mod events;
pub mod server;
pub mod state;

use std::sync::Arc;
use tokio::sync::broadcast;
use self::events::DashboardEvent;
use self::state::DashboardState;

/// Channel capacity: 1024 events. If the web server falls behind,
/// old events are dropped (broadcast::RecvError::Lagged) which is fine
/// since the dashboard will catch up via REST polling.
const CHANNEL_CAPACITY: usize = 1024;

/// Sent through the shutdown oneshot channel from control API handlers.
#[derive(Debug)]
pub enum ShutdownCommand {
    Shutdown,
    Restart,
}

/// Initialize dashboard infrastructure. Returns:
/// - broadcast::Sender for the hot path to emit events
/// - Arc<DashboardState> for shared state
pub fn init() -> (broadcast::Sender<DashboardEvent>, Arc<DashboardState>) {
    let (tx, _) = broadcast::channel(CHANNEL_CAPACITY);
    let state = DashboardState::new();
    (tx, state)
}

/// Start the dashboard web server on a background task.
/// Uses axum graceful shutdown so the port is released cleanly before restart/shutdown.
pub async fn start_server(
    dashboard_state: Arc<DashboardState>,
    event_tx: broadcast::Sender<DashboardEvent>,
    kpi: Arc<crate::kpi::KpiTracker>,
    state: Arc<crate::state::State>,
    port: u16,
) {
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<ShutdownCommand>();
    let shutdown_tx = Arc::new(tokio::sync::Mutex::new(Some(shutdown_tx)));

    let app_state = server::AppState {
        dashboard: dashboard_state,
        event_tx,
        kpi,
        state,
        shutdown_tx,
    };
    let router = server::build_router(app_state);
    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("[DASHBOARD] Web server starting on http://{}", addr);

    // Retry binding â€” on restart the old process / zombie sockets may hold the port briefly.
    // Retry for up to 90 seconds (Windows zombie sockets can linger for ~60s).
    let listener = {
        let mut attempts = 0u32;
        const MAX_ATTEMPTS: u32 = 90;
        loop {
            match tokio::net::TcpListener::bind(addr).await {
                Ok(l) => break l,
                Err(e) if attempts < MAX_ATTEMPTS => {
                    attempts += 1;
                    if attempts == 1 || attempts % 10 == 0 {
                        tracing::warn!("[DASHBOARD] Port {} busy (attempt {}/{}): {}. Waiting...", port, attempts, MAX_ATTEMPTS, e);
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                Err(e) => {
                    tracing::error!("[DASHBOARD] Failed to bind port {} after {} attempts: {}", port, MAX_ATTEMPTS, e);
                    return;
                }
            }
        }
    };

    tracing::info!("[DASHBOARD] Listening on port {}", port);

    // Serve with graceful shutdown so the port is released before exit/restart.
    let _ = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        })
        .await;

    // axum has shut down â€” port is now fully released. Determine what to do next.
    // Read the shutdown command that was sent (stored in a side-channel via env or the fact
    // that we simply need to check what happened; here we retrieve it from a shared flag
    // that the handler set BEFORE sending the oneshot).
    // We use a simple env-var trick set by the handler before triggering shutdown.
    let command = std::env::var("_DASHBOARD_SHUTDOWN_CMD").unwrap_or_default();

    if command == "restart" {
        tracing::info!("[DASHBOARD] Graceful shutdown complete â€” launching restart.bat");
        launch_restart_bat(port);
    } else {
        tracing::info!("[DASHBOARD] Graceful shutdown complete â€” process exiting");
    }
    std::process::exit(0);
}

/// Write and launch a bat file that re-launches the bot after the current port is fully released.
/// Uses 'start /min' so the bat runs in an independent process with no inherited sockets.
fn launch_restart_bat(_port: u16) {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("[DASHBOARD] Cannot get exe path for restart: {}", e);
            return;
        }
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let bat_path = cwd.join("data").join("restart_bot.bat");
    let log_path = cwd.join("data").join("restart_bot.log");
    let exe_win = exe.display().to_string().replace('/', "\\");
    let log_win = log_path.display().to_string().replace('/', "\\");
    let cwd_win = cwd.display().to_string().replace('/', "\\");

    // Read .env file to get authoritative values for critical settings.
    // This prevents DRY_RUN=true from leaking across restarts when the user's
    // .env file says DRY_RUN=false.
    let mut dotenv_overrides = std::collections::HashMap::new();
    if let Ok(content) = std::fs::read_to_string(cwd.join(".env")) {
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') { continue; }
            if let Some((k, v)) = line.split_once('=') {
                dotenv_overrides.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
    }

    let mut env_lines = String::new();
    let mut written_keys = std::collections::HashSet::new();

    // First: write .env overrides for critical keys that should NOT leak from runtime
    for key in &["DRY_RUN", "PAPER_EXECUTION", "CONFIRM_LIVE_TRADING", "DASHBOARD_PORT"] {
        if let Some(val) = dotenv_overrides.get(*key) {
            let safe_v = val.replace('"', "\"\"");
            env_lines.push_str(&format!("SET \"{}={}\"\n", key, safe_v));
            written_keys.insert(key.to_string());
        }
    }

    // Then: copy remaining env vars from runtime (for non-critical settings)
    for (k, v) in std::env::vars() {
        if written_keys.contains(&k) { continue; }
        if k == "_DASHBOARD_SHUTDOWN_CMD" { continue; }
        if k.starts_with("DRY_RUN") || k.starts_with("DASHBOARD") || k.starts_with("NO_TUI")
            || k.starts_with("CONFIRM") || k.starts_with("MAX_") || k.starts_with("MIN_")
            || k.starts_with("ENABLE_") || k.starts_with("BOT_") || k.starts_with("ETH_")
            || k.starts_with("PRIVATE_KEY") || k.starts_with("NETHERMIND") || k.starts_with("WS_")
            || k.starts_with("PAPER_EXECUTION")
        {
            let safe_v = v.replace('"', "\"\"");
            env_lines.push_str(&format!("SET \"{}={}\"\n", k, safe_v));
        }
    }

    // The port is already released (graceful shutdown complete), so no wait needed.
    // A small safety sleep ensures the OS fully purges the socket from the table.
    let bat_content = format!(
        "@echo off\n\
         TIMEOUT /T 3 /NOBREAK >NUL\n\
         CD /D \"{cwd}\"\n\
         {env_lines}\
         SET \"BOT_RESTART_DELAY_MS=0\"\n\
         \"{exe}\" 1>> \"{log}\" 2>&1\n",
        cwd = cwd_win,
        env_lines = env_lines,
        exe = exe_win,
        log = log_win
    );

    if let Err(e) = std::fs::write(&bat_path, bat_content) {
        tracing::error!("[DASHBOARD] Failed to write restart.bat: {}", e);
        return;
    }

    let bat_str = bat_path.display().to_string();
    match std::process::Command::new("cmd.exe")
        .args(["/C", "start", "/min", "", &bat_str])
        .spawn()
    {
        Ok(_) => tracing::info!("[DASHBOARD] restart.bat launched"),
        Err(e) => tracing::error!("[DASHBOARD] Failed to launch restart.bat: {}", e),
    }
}

/// Background task that consumes dashboard events and updates state.
/// This keeps the DashboardState ring buffers and counters synced from the broadcast channel.
pub async fn run_event_consumer(
    dashboard_state: Arc<DashboardState>,
    event_tx: broadcast::Sender<DashboardEvent>,
) {
    let mut rx = event_tx.subscribe();
    let mut save_block_counter: u64 = 0;

    loop {
        match rx.recv().await {
            Ok(event) => {
                match event {
                    DashboardEvent::NewBlock { block_number, base_fee_gwei, .. } => {
                        dashboard_state.current_block.store(block_number, std::sync::atomic::Ordering::Relaxed);
                        // store as wei for later f64 gwei conversion in server
                        dashboard_state.base_fee_gwei.store((base_fee_gwei * 1e9) as u64, std::sync::atomic::Ordering::Relaxed);
                        // Persist state to disk every 10 blocks
                        save_block_counter += 1;
                        if save_block_counter % 10 == 0 {
                            dashboard_state.save_to_disk();
                        }
                    }
                    DashboardEvent::MempoolRate { txs_per_second, .. } => {
                        dashboard_state.set_mempool_rate(txs_per_second);
                    }
                    DashboardEvent::BundleSubmitted { .. } => {
                        dashboard_state.total_bundles_submitted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    DashboardEvent::BundleIncluded { profit_usd, .. } => {
                        dashboard_state.total_bundles_included.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let cents = (profit_usd * 100.0) as u64;
                        dashboard_state.realized_profit_cents.fetch_add(cents, std::sync::atomic::Ordering::Relaxed);
                    }
                    DashboardEvent::ProfitUpdate { total_profit_usd, .. } => {
                        let cents = (total_profit_usd * 100.0) as u64;
                        dashboard_state.total_profit_cents.store(cents, std::sync::atomic::Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!("[DASHBOARD] Event consumer lagged by {} events, continuing", n);
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => {
                tracing::info!("[DASHBOARD] Event channel closed, consumer exiting");
                // Final save before exit
                dashboard_state.save_to_disk();
                break;
            }
        }
    }
}

