//! Process-wide counts of outbound JSON-RPC methods at Alloy's transport boundary.
//!
//! The middleware reads only method names from outbound request packets. It does
//! not inspect IDs, parameters, response bodies, endpoint URLs, or credentials.

use alloy::rpc::json_rpc::RequestPacket;
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::task::{Context, Poll};
use tower::{Layer, Service};
use tracing::info;

#[derive(Clone, Copy)]
pub enum RpcTransport {
    Http,
    WebSocket,
}

#[derive(Default)]
struct RpcRequestWindow {
    total: u64,
    http_total: u64,
    websocket_total: u64,
    http_by_method: BTreeMap<String, u64>,
    websocket_by_method: BTreeMap<String, u64>,
}

#[derive(Default)]
struct RpcRequestAudit {
    window: parking_lot::Mutex<RpcRequestWindow>,
}

impl RpcRequestAudit {
    fn record(&self, transport: RpcTransport, request: &RequestPacket) {
        let mut window = self.window.lock();
        for method in request.method_names() {
            window.total = window.total.saturating_add(1);
            match transport {
                RpcTransport::Http => {
                    window.http_total = window.http_total.saturating_add(1);
                    *window.http_by_method.entry(method.to_owned()).or_default() += 1;
                }
                RpcTransport::WebSocket => {
                    window.websocket_total = window.websocket_total.saturating_add(1);
                    *window.websocket_by_method.entry(method.to_owned()).or_default() += 1;
                }
            }
        }
    }

    fn emit_window(&self) {
        let snapshot = std::mem::take(&mut *self.window.lock());
        info!(
            "[RPC-REQUESTS] window_secs=60 attempted={} http_attempted={} http_by_method={:?} websocket_attempted={} websocket_by_method={:?}",
            snapshot.total,
            snapshot.http_total,
            snapshot.http_by_method,
            snapshot.websocket_total,
            snapshot.websocket_by_method,
        );
    }
}

static RPC_REQUEST_AUDIT: OnceLock<RpcRequestAudit> = OnceLock::new();

fn shared_audit() -> &'static RpcRequestAudit {
    RPC_REQUEST_AUDIT.get_or_init(RpcRequestAudit::default)
}

/// Create middleware that tags every outbound request with its transport.
/// Reconnected clients share the same process-wide counters.
pub fn layer(transport: RpcTransport) -> RpcAuditLayer {
    RpcAuditLayer {
        transport,
        audit: shared_audit(),
    }
}

/// Emit and reset the process-wide 60-second request window.
pub fn emit_window() {
    shared_audit().emit_window();
}

pub struct RpcAuditLayer {
    transport: RpcTransport,
    audit: &'static RpcRequestAudit,
}

impl<S> Layer<S> for RpcAuditLayer {
    type Service = RpcAuditService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RpcAuditService {
            inner,
            transport: self.transport,
            audit: self.audit,
        }
    }
}

#[derive(Clone)]
pub struct RpcAuditService<S> {
    inner: S,
    transport: RpcTransport,
    audit: &'static RpcRequestAudit,
}

impl<S> Service<RequestPacket> for RpcAuditService<S>
where
    S: Service<RequestPacket>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: RequestPacket) -> Self::Future {
        self.audit.record(self.transport, &request);
        self.inner.call(request)
    }
}
