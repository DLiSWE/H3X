//! The H3X server: a QUIC endpoint in front of the event queue.

pub mod handlers;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context as _, Result};
use quinn::{Connecting, Endpoint, RecvStream, SendStream, TransportConfig, VarInt};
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
        let queue =
            EventQueue::open(&db_path, config.limits.visibility_timeout()).with_context(|| {
                format!(
                    "cannot open the event database at {} (is another server using it?)",
                    db_path.display()
                )
            })?;

        Self::bind(
            config.listen,
            crypto,
            registry,
            queue,
            config.limits.clone(),
        )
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

        let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        server_config
            .transport_config(Arc::new(transport))
            .concurrent_connections(limits.max_connections);

        let endpoint = Endpoint::server(server_config, listen)
            .with_context(|| format!("cannot listen on {listen} (is the port in use?)"))?;

        Ok(Self {
            endpoint,
            ctx: Context::new(registry, queue, limits),
        })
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
        let Self { endpoint, ctx } = self;
        tracing::info!(addr = %endpoint.local_addr()?, clients = ctx.registry.len(), "server listening");

        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                incoming = endpoint.accept() => match incoming {
                    Some(connecting) => {
                        tokio::spawn(serve_connection(connecting, ctx.clone()));
                    }
                    None => break,
                },
            }
        }

        tracing::info!("shutting down");
        endpoint.reject_new_connections();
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
async fn serve_connection(connecting: Connecting, ctx: Arc<Context>) {
    let conn = match connecting.await {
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

    let _ = send.finish().await;
}
