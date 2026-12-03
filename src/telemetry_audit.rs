//! Phase 0: Telemetry Integrity
//! 
//! High-fidelity timing, clock synchronization, and event ordering audit.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use quanta::Clock;
use tracing::{info, warn, error};
use tokio::time::interval;

/// High-precision clock using quanta
#[derive(Clone)]
pub struct PrecisionClock {
    clock: Clock,
}

impl PrecisionClock {
    pub fn new() -> Self {
        Self {
            clock: Clock::new(),
        }
    }

    /// Returns the current time in nanoseconds
    pub fn now_ns(&self) -> u64 {
        // quanta::recent() returns an Instant. 
        // For absolute nanoseconds since the clock started:
        self.clock.raw()
    }

    /// Returns the duration since a previous timestamp
    pub fn duration_since(&self, prev_ns: u64) -> Duration {
        Duration::from_nanos(self.now_ns().saturating_sub(prev_ns))
    }
}

/// NTP Offset Monitor to detect clock drift relative to network time
pub struct NtpMonitor {
    offset_ms: Arc<AtomicI64>,
}

impl NtpMonitor {
    pub fn new() -> Self {
        Self {
            offset_ms: Arc::new(AtomicI64::new(0)),
        }
    }

    pub fn get_offset(&self) -> i64 {
        self.offset_ms.load(Ordering::Relaxed)
    }

    pub async fn start_monitoring(&self) {
        let offset_ms = self.offset_ms.clone();
        
        tokio::spawn(async move {
            let mut interval = interval(Duration::from_secs(60));
            loop {
                interval.tick().await;
                match Self::sync_ntp().await {
                    Ok(offset) => {
                        offset_ms.store(offset, Ordering::Relaxed);
                        if offset.abs() > 100 {
                            warn!("[NTP] Significant clock drift detected: {}ms", offset);
                        } else {
                            info!("[NTP] Clock offset: {}ms", offset);
                        }
                    }
                    Err(e) => {
                        error!("[NTP] Failed to sync clock: {}", e);
                    }
                }
            }
        });
    }

    async fn sync_ntp() -> Result<i64, String> {
        // Simple SNTP query using sntpc
        use std::net::UdpSocket;
        use sntpc::{NtpContext, get_time, StdTimestampGen};

        let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
        socket.set_read_timeout(Some(Duration::from_secs(2))).map_err(|e| e.to_string())?;

        let context = NtpContext::new(StdTimestampGen::default());
        
        match get_time("pool.ntp.org:123", &socket, context) {
            Ok(result) => {
                let system_time = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();

                // Epoch-agnostic: sntpc 0.3's sec() returns Unix seconds (~1.78e9),
                // but raw NTP timestamps are seconds-since-1900 (~3.9e9). Only subtract
                // the 1900→1970 offset when the value is clearly in the NTP epoch.
                // (The old unconditional saturating_sub floored Unix values to 0,
                // producing a bogus ~-56-year drift.)
                const NTP_UNIX_OFFSET: u64 = 2_208_988_800;
                let raw = result.sec() as u64;
                let ntp_unix_secs = if raw > NTP_UNIX_OFFSET { raw - NTP_UNIX_OFFSET } else { raw };
                let offset = (ntp_unix_secs as i64) - (system_time as i64);

                Ok(offset * 1000) // Return offset in milliseconds
            }
            Err(e) => Err(format!("{:?}", e)),
        }
    }
}

/// Telemetry Audit Service to verify event ordering and consistency
pub struct TelemetryAudit {
    clock: PrecisionClock,
    last_event_ns: AtomicI64,
}

impl TelemetryAudit {
    pub fn new() -> Self {
        Self {
            clock: PrecisionClock::new(),
            last_event_ns: AtomicI64::new(0),
        }
    }

    /// Record an event and check for ordering violations
    pub fn record_event(&self, name: &str) -> u64 {
        let now = self.clock.now_ns() as i64;
        let last = self.last_event_ns.swap(now, Ordering::SeqCst);
        
        if last > 0 && now < last {
            error!("[AUDIT] Event ordering violation detected: '{}' occurred before previous event! (now={} last={})", name, now, last);
        }
        
        now as u64
    }

    pub fn precision_clock(&self) -> PrecisionClock {
        self.clock.clone()
    }
}
