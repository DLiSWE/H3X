//! The H3X server: a QUIC endpoint in front of the event queue.

pub mod handlers;
pub mod metrics;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context as _, Result};
use quinn::crypto::rustls::QuicServerConfig;
use quinn::{Endpoint, Incoming, RecvStream, SendStream, TransportConfig, VarInt};
use tokio_util::sync::CancellationToken;

use crate::config::{Config, Limits};
use crate::protocol::h3x::{ErrorCode, Frame, FrameType, frame::Payload};
use crate::state::queue::EventQueue;
use crate::state::registry::{Registry, Session, new_session};
use crate::tls;

use handlers::Context;

/// A bound server, ready to `run`.
pub struct Server {
    endpoint: Endpoint,
    ctx: Arc<Context>,
    metrics: Option<std::net::TcpListener>,
}

/// A way to adjust a server while it runs. Cheap to clone.
#[derive(Clone)]
pub struct ServerHandle {
    endpoint: Endpoint,
    ctx: Arc<Context>,
}

impl ServerHandle {
    /// Replace the set of clients. Connections whose client was removed, or
    /// whose token or namespaces changed, are made to authenticate again.
    pub fn set_clients(&self, registry: Registry) {
        self.ctx.set_registry(registry);
    }

    /// Use a new certificate for connections made from now on. Existing
    /// connections are not disturbed.
    pub fn set_certificate(&self, crypto: rustls::ServerConfig) -> Result<()> {
        self.endpoint
            .set_server_config(Some(quic_config(crypto, &self.ctx.limits)?));
        Ok(())
    }

    /// Apply the parts of `new` that can change while running: the clients
    /// and the TLS certificate. Returns the names of settings that differ
    /// from `running` but need a restart to take effect. Nothing is changed
    /// if `new` cannot be applied.
    pub fn reload(&self, running: &Config, new: &Config) -> Result<Vec<&'static str>> {
        let registry = new.registry()?;
        let crypto = tls::server_crypto(
            tls::load_certs(&new.tls.cert)?,
            tls::load_key(&new.tls.key)?,
        )?;
        self.set_certificate(crypto)?;
        self.set_clients(registry);
        Ok(running.restart_only_changes(new))
    }

    /// The server's metrics in the Prometheus text format.
    pub fn metrics(&self) -> String {
        metrics::render(&self.ctx)
    }
}

/// QUIC settings for the given TLS settings and limits.
fn quic_config(crypto: rustls::ServerConfig, limits: &Limits) -> Result<quinn::ServerConfig> {
    let mut transport = TransportConfig::default();
    transport
        .max_idle_timeout(Some(
            limits
                .idle_timeout()
                .try_into()
                .context("limits.idle_timeout_secs is too large")?,
        ))
        .max_concurrent_bidi_streams(VarInt::from_u32(limits.max_streams_per_connection))
        .max_concurrent_uni_streams(VarInt::from_u32(0));

    let crypto = QuicServerConfig::try_from(crypto).context("unusable TLS configuration")?;
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    server_config.transport_config(Arc::new(transport));
    Ok(server_config)
}

impl Server {
    /// Open the database, load the certificate and bind the listen address
    /// described by `config`.
    pub fn from_config(config: &Config) -> Result<Self> {
        let registry = config.registry()?;
        let crypto = tls::server_crypto(
            tls::load_certs(&config.tls.cert)?,
            tls::load_key(&config.tls.key)?,
        )?;

        std::fs::create_dir_all(&config.data_dir).with_context(|| {
            format!("cannot create data directory {}", config.data_dir.display())
        })?;
        let db_path = config.data_dir.join("h3x.redb");
        let queue = EventQueue::open(&db_path, config.queue_options()).with_context(|| {
            format!(
                "cannot open the event database at {} (is another server using it?)",
                db_path.display()
            )
        })?;

        let server = Self::bind(
            config.listen,
            crypto,
            registry,
            queue,
            config.limits.clone(),
        )?;
        match &config.metrics {
            Some(metrics) => server.with_metrics(metrics.listen),
            None => Ok(server),
        }
    }

    /// Bind `listen` with already-built parts. Port 0 picks a free port; see
    /// `local_addr`.
    pub fn bind(
        listen: SocketAddr,
        crypto: rustls::ServerConfig,
        registry: Registry,
        queue: EventQueue,
        limits: Limits,
    ) -> Result<Self> {
        let server_config = quic_config(crypto, &limits)?;

        let endpoint = Endpoint::server(server_config, listen)
            .with_context(|| format!("cannot listen on {listen} (is the port in use?)"))?;

        Ok(Self {
            endpoint,
            ctx: Context::new(registry, queue, limits),
            metrics: None,
        })
    }

    /// Also serve the HTTP monitoring endpoint (`/metrics`, `/healthz`) on
    /// `listen`. Port 0 picks a free port; see `metrics_addr`.
    pub fn with_metrics(mut self, listen: SocketAddr) -> Result<Self> {
        let listener = std::net::TcpListener::bind(listen).with_context(|| {
            format!("cannot listen on {listen} for metrics (is the port in use?)")
        })?;
        listener.set_nonblocking(true)?;
        self.metrics = Some(listener);
        Ok(self)
    }

    /// The address of the monitoring endpoint, if there is one.
    pub fn metrics_addr(&self) -> Option<SocketAddr> {
        self.metrics.as_ref().and_then(|l| l.local_addr().ok())
    }

    /// A handle for adjusting the server while it runs.
    pub fn handle(&self) -> ServerHandle {
        ServerHandle {
            endpoint: self.endpoint.clone(),
            ctx: self.ctx.clone(),
        }
    }

    /// The address actually bound.
    pub fn local_addr(&self) -> SocketAddr {
        self.endpoint
            .local_addr()
            .expect("a bound endpoint has a local address")
    }

    /// The queue this server serves. Useful for inspection in tests.
    pub fn queue(&self) -> EventQueue {
        self.ctx.queue.clone()
    }

    /// Serve until `shutdown` is cancelled, then shut down gracefully:
    /// stop taking new connections and new work, let requests in progress
    /// finish (up to `limits.shutdown_grace_secs`), close connections and
    /// flush the database.
    pub async fn run(self, shutdown: CancellationToken) -> Result<()> {
        let Self {
            endpoint,
            ctx,
            metrics,
        } = self;
        if let Some(listener) = metrics {
            let listener = tokio::net::TcpListener::from_std(listener)
                .context("cannot serve the metrics endpoint")?;
            tracing::info!(addr = %listener.local_addr()?, "metrics endpoint listening");
            tokio::spawn(metrics::serve(listener, ctx.clone(), shutdown.clone()));
        }
        tracing::info!(addr = %endpoint.local_addr()?, clients = ctx.registry().len(), "server listening");

        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                incoming = endpoint.accept() => match incoming {
                    Some(incoming) => {
                        let slot = ConnectionSlot::take(&ctx);
                        if slot.count > ctx.limits.max_connections as usize {
                            ctx.refused_connections.fetch_add(1, Ordering::Relaxed);
                            tracing::warn!(
                                remote = %incoming.remote_address(),
                                limit = ctx.limits.max_connections,
                                "connection limit reached; refusing"
                            );
                            incoming.refuse();
                            continue;
                        }
                        tokio::spawn(serve_connection(incoming, ctx.clone(), slot));
                    }
                    None => break,
                },
            }
        }

        tracing::info!("shutting down");
        endpoint.set_server_config(None); // refuse new connections
        ctx.shutdown.cancel();

        let deadline = tokio::time::Instant::now() + ctx.limits.shutdown_grace();
        while ctx.active.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        endpoint.close(VarInt::from_u32(0), b"server shutting down");
        let _ = tokio::time::timeout(Duration::from_secs(2), endpoint.wait_idle()).await;

        ctx.queue
            .sync()
            .await
            .context("failed to flush the event database")?;
        tracing::info!("shutdown complete");
        Ok(())
    }
}

/// One connection: complete the handshake, then serve each stream it opens.
/// All of a connection's streams share one auth session.
async fn serve_connection(incoming: Incoming, ctx: Arc<Context>, _slot: ConnectionSlot) {
    let conn = match incoming.await {
        Ok(conn) => conn,
        Err(e) => {
            tracing::debug!(error = %e, "handshake failed");
            return;
        }
    };
    let remote = conn.remote_address();
    tracing::info!(%remote, "connection opened");

    let session = new_session();
    let reason = loop {
        match conn.accept_bi().await {
            Ok((send, recv)) => {
                tokio::spawn(serve_stream(send, recv, session.clone(), ctx.clone()));
            }
            Err(e) => break e,
        }
    };

    // Whatever this connection fetched and never acked goes straight back to
    // the queue instead of waiting out the visibility timeout.
    let released = ctx.queue.release_owner(session.id);
    tracing::info!(%remote, %reason, released, "connection closed");
}

/// One of the `max_connections` places, held for as long as a connection lives.
struct ConnectionSlot {
    ctx: Arc<Context>,
    /// How many connections there were once this one was counted.
    count: usize,
}

impl ConnectionSlot {
    fn take(ctx: &Arc<Context>) -> Self {
        let count = ctx.connections.fetch_add(1, Ordering::SeqCst) + 1;
        Self {
            ctx: ctx.clone(),
            count,
        }
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.ctx.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Counts a request as in progress for as long as it lives.
struct ActiveGuard<'a>(&'a Context);

impl<'a> ActiveGuard<'a> {
    fn new(ctx: &'a Context) -> Self {
        ctx.active.fetch_add(1, Ordering::SeqCst);
        Self(ctx)
    }
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One stream: read request frames and answer each in order until the client
/// finishes the stream or something goes wrong.
async fn serve_stream(
    mut send: SendStream,
    mut recv: RecvStream,
    session: Session,
    ctx: Arc<Context>,
) {
    loop {
        // `read_from` rejects frames over MAX_FRAME_BYTES before allocating.
        let frame = match Frame::read_from(&mut recv).await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(e) => {
                tracing::debug!(error = %e, "bad frame; closing stream");
                let reply = Frame::error(
                    FrameType::Nack,
                    ErrorCode::Invalid,
                    format!("bad frame: {e}"),
                );
                let _ = reply.write_to(&mut send).await;
                break;
            }
        };

        let _active = ActiveGuard::new(&ctx);
        tracing::debug!(kind = ?frame.kind(), "request");
        let outcome = handlers::handle(frame, &session, &ctx).await;

        if let Err(e) = outcome.reply.write_to(&mut send).await {
            tracing::debug!(error = %e, "could not send reply");
            // Events that never reached the client should not sit out the
            // visibility timeout.
            if let Some(Payload::EventsBatch(batch)) = &outcome.reply.payload {
                ctx.queue.release(&batch.events);
            }
            break;
        }
        if outcome.close {
            break;
        }
    }

    let _ = send.finish();
}
