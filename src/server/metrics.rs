//! A small HTTP endpoint for monitoring: Prometheus metrics and a health
//! check. It answers `GET /metrics` and `GET /healthz` and nothing else.
//!
//! The endpoint has no authentication and its output includes namespace
//! names, so it should listen on a loopback or otherwise private address.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::handlers::Context;

/// Requests served at once; further connections wait their turn.
const MAX_CONCURRENT: usize = 32;
/// Longest a client may take to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQUEST_BYTES: usize = 8 * 1024;

/// Serve monitoring requests until `shutdown` is cancelled.
pub async fn serve(listener: TcpListener, ctx: Arc<Context>, shutdown: CancellationToken) {
    let slots = Arc::new(Semaphore::new(MAX_CONCURRENT));
    loop {
        let accepted = tokio::select! {
            _ = shutdown.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        let Ok((stream, _)) = accepted else {
            // Out of file descriptors or similar: do not spin.
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let _ = tokio::time::timeout(REQUEST_TIMEOUT, answer(stream, &ctx)).await;
        });
    }
}

async fn answer(mut stream: TcpStream, ctx: &Context) -> std::io::Result<()> {
    let mut request = Vec::new();
    let mut chunk = [0u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") && request.len() < MAX_REQUEST_BYTES {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..n]);
    }

    let request = String::from_utf8_lossy(&request);
    let mut parts = request.lines().next().unwrap_or("").split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let path = target.split('?').next().unwrap_or("");

    let (status, content_type, body) = match (method, path) {
        ("GET", "/metrics") => (
            "200 OK",
            "text/plain; version=0.0.4; charset=utf-8",
            render(ctx),
        ),
        ("GET", "/healthz") if ctx.shutdown.is_cancelled() => (
            "503 Service Unavailable",
            "text/plain; charset=utf-8",
            "shutting down\n".to_string(),
        ),
        ("GET", "/healthz") => ("200 OK", "text/plain; charset=utf-8", "ok\n".to_string()),
        ("GET", _) => (
            "404 Not Found",
            "text/plain; charset=utf-8",
            "not found; try /metrics or /healthz\n".to_string(),
        ),
        _ => (
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            "only GET is supported\n".to_string(),
        ),
    };

    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

/// The server's metrics in the Prometheus text format.
pub fn render(ctx: &Context) -> String {
    let mut out = String::new();
    let totals = ctx.queue.totals();
    let namespaces = ctx.queue.stats_all();

    let mut per_namespace = |name: &str, help: &str, value: &dyn Fn(usize) -> u64| {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge");
        for (i, stats) in namespaces.iter().enumerate() {
            let _ = writeln!(
                out,
                "{name}{{namespace=\"{}\"}} {}",
                escape(&stats.namespace),
                value(i)
            );
        }
    };
    per_namespace(
        "h3x_queue_events",
        "Events stored and not yet acknowledged.",
        &|i| namespaces[i].queued,
    );
    per_namespace(
        "h3x_queue_in_flight",
        "Events delivered to a consumer and awaiting its acknowledgement.",
        &|i| namespaces[i].in_flight,
    );
    per_namespace(
        "h3x_queue_bytes",
        "Stored size of the queued events.",
        &|i| namespaces[i].bytes,
    );
    per_namespace(
        "h3x_dead_letters",
        "Events set aside after exhausting their deliveries.",
        &|i| namespaces[i].dead,
    );

    let mut single = |name: &str, kind: &str, help: &str, value: u64| {
        let _ = writeln!(
            out,
            "# HELP {name} {help}\n# TYPE {name} {kind}\n{name} {value}"
        );
    };
    single(
        "h3x_published_total",
        "counter",
        "Events stored.",
        totals.published,
    );
    single(
        "h3x_delivered_total",
        "counter",
        "Events handed to consumers, counting every delivery.",
        totals.delivered,
    );
    single(
        "h3x_redelivered_total",
        "counter",
        "Deliveries that were not an event's first.",
        totals.redelivered,
    );
    single(
        "h3x_acked_total",
        "counter",
        "Events acknowledged and deleted.",
        totals.acked,
    );
    single(
        "h3x_dead_lettered_total",
        "counter",
        "Events moved to the dead letters.",
        totals.dead_lettered,
    );
    single(
        "h3x_expired_total",
        "counter",
        "Events and dead letters deleted by retention.",
        totals.expired,
    );
    single(
        "h3x_rejected_full_total",
        "counter",
        "Events refused because their namespace was full.",
        totals.rejected_full,
    );
    single(
        "h3x_auth_failures_total",
        "counter",
        "Authentication attempts that were refused.",
        ctx.auth_failures.load(Ordering::Relaxed),
    );
    single(
        "h3x_connections_refused_total",
        "counter",
        "Connections refused because the connection limit was reached.",
        ctx.refused_connections.load(Ordering::Relaxed),
    );
    single(
        "h3x_connections",
        "gauge",
        "Client connections currently open.",
        ctx.connections.load(Ordering::Relaxed) as u64,
    );
    single(
        "h3x_requests_in_progress",
        "gauge",
        "Requests currently being handled, including waiting fetches.",
        ctx.active.load(Ordering::Relaxed) as u64,
    );
    single(
        "h3x_uptime_seconds",
        "gauge",
        "Seconds since the server started.",
        ctx.started.elapsed().as_secs(),
    );
    out
}

/// Escape a label value.
fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}
