//! The H3X client library.
//!
//! ```no_run
//! # async fn demo() -> Result<(), h3x::Error> {
//! use h3x::{Client, ClientConfig, Event, Roots};
//!
//! let config = ClientConfig::new("localhost:5000", "orders-service", "my-secret-token")
//!     .roots(Roots::File("cert.pem".into()))
//!     .namespaces(["orders"]);
//! let client = Client::connect(config).await?;
//!
//! client.publish(Event::new("orders", "OrderPlaced", "order 42")).await?;
//!
//! let mut subscription = client.subscribe(&["orders"]);
//! loop {
//!     let event = subscription.next().await?;
//!     println!("{}: {}", event.r#type, event.message);
//!     client.ack(&event).await?;
//! }
//! # }
//! ```
//!
//! A `Client` reconnects and re-authenticates by itself when the connection
//! drops, and retries the interrupted request once. Publishing is safe to
//! retry because the server stores each event ID at most once.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use prost::Message;
use quinn::{Connection, Endpoint, TransportConfig};
use tokio::sync::Mutex;

use crate::protocol::frame::{MAX_BATCH_BYTES, MAX_EVENT_BYTES, PER_EVENT_OVERHEAD};
use crate::protocol::h3x::{
    AckBatch, AckEvent, Auth, DeadLetters, ErrorCode, Event, EventsBatch, FetchEvents, Frame,
    FrameType, NamespaceStats, Ping, frame::Payload,
};
use crate::protocol::now_ms;
use crate::tls::{self, Roots};

/// Most events sent in one publish request, whatever their size.
const MAX_EVENTS_PER_PUBLISH: usize = 1000;

/// Most acks sent in one request.
const MAX_ACKS_PER_REQUEST: usize = 1000;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid client configuration: {0}")]
    Config(String),
    #[error("could not connect to {addr}: {reason}")]
    Connect { addr: String, reason: String },
    #[error("authentication rejected: {0}")]
    Auth(String),
    #[error("server refused the request ({code:?}): {message}")]
    Rejected { code: ErrorCode, message: String },
    #[error("connection lost: {0}")]
    Connection(String),
    #[error("no reply within {0:?}")]
    Timeout(Duration),
    #[error("unexpected reply from server: {0}")]
    Protocol(String),
}

impl Error {
    /// Whether trying again later could succeed without changing anything.
    pub fn is_retryable(&self) -> bool {
        match self {
            Error::Connect { .. } | Error::Connection(_) | Error::Timeout(_) => true,
            Error::Rejected { code, .. } => {
                matches!(code, ErrorCode::Internal | ErrorCode::Unavailable)
            }
            Error::Config(_) | Error::Auth(_) | Error::Protocol(_) => false,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// How to reach and authenticate to a server.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Server address as `host:port`.
    pub addr: String,
    /// Name the server's certificate must be valid for. Defaults to the host
    /// part of `addr`.
    pub server_name: Option<String>,
    /// Certificate authorities trusted to identify the server.
    pub roots: Roots,
    pub client_id: String,
    pub token: String,
    /// Namespaces to use on this connection. Empty means every namespace the
    /// server has registered for this client.
    pub namespaces: Vec<String>,
    pub connect_timeout: Duration,
    /// How long to wait for a reply (on top of any fetch wait).
    pub request_timeout: Duration,
}

impl ClientConfig {
    pub fn new(
        addr: impl Into<String>,
        client_id: impl Into<String>,
        token: impl Into<String>,
    ) -> Self {
        Self {
            addr: addr.into(),
            server_name: None,
            roots: Roots::default(),
            client_id: client_id.into(),
            token: token.into(),
            namespaces: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(10),
        }
    }

    pub fn roots(mut self, roots: Roots) -> Self {
        self.roots = roots;
        self
    }

    pub fn server_name(mut self, name: impl Into<String>) -> Self {
        self.server_name = Some(name.into());
        self
    }

    pub fn namespaces<I, S>(mut self, namespaces: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.namespaces = namespaces.into_iter().map(Into::into).collect();
        self
    }

    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// The host part of `addr`, without port or IPv6 brackets.
    fn host(&self) -> Result<&str> {
        let (host, port) = self
            .addr
            .rsplit_once(':')
            .ok_or_else(|| Error::Config(format!("address {:?} is not host:port", self.addr)))?;
        if host.is_empty() || port.parse::<u16>().is_err() {
            return Err(Error::Config(format!(
                "address {:?} is not host:port",
                self.addr
            )));
        }
        Ok(host.trim_start_matches('[').trim_end_matches(']'))
    }
}

struct Live {
    // Kept alive for as long as the connection is in use.
    _endpoint: Endpoint,
    conn: Connection,
}

/// A connection to an H3X server. Cheap to share by reference between tasks.
pub struct Client {
    config: ClientConfig,
    quic: quinn::ClientConfig,
    server_name: String,
    live: Mutex<Option<Live>>,
}

impl Client {
    /// Connect and authenticate. Fails if the server cannot be reached or
    /// rejects the credentials.
    pub async fn connect(config: ClientConfig) -> Result<Self> {
        if config.client_id.is_empty() {
            return Err(Error::Config("client id is empty".into()));
        }
        if config.token.is_empty() {
            return Err(Error::Config("token is empty".into()));
        }
        let server_name = match &config.server_name {
            Some(name) => name.clone(),
            None => config.host()?.to_string(),
        };

        let crypto =
            tls::client_crypto(&config.roots).map_err(|e| Error::Config(format!("{e:#}")))?;
        let mut transport = TransportConfig::default();
        transport
            .keep_alive_interval(Some(Duration::from_secs(10)))
            .max_idle_timeout(Some(
                Duration::from_secs(30)
                    .try_into()
                    .expect("30s is a valid timeout"),
            ));
        let mut quic =
            tls::quic_client_config(crypto).map_err(|e| Error::Config(format!("{e:#}")))?;
        quic.transport_config(Arc::new(transport));

        let client = Self {
            config,
            quic,
            server_name,
            live: Mutex::new(None),
        };
        client.connection().await?;
        Ok(client)
    }

    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    /// The live connection, establishing and authenticating a new one if the
    /// last one is gone.
    async fn connection(&self) -> Result<Connection> {
        let mut live = self.live.lock().await;
        if let Some(current) = live.as_ref()
            && current.conn.close_reason().is_none()
        {
            return Ok(current.conn.clone());
        }

        let fresh = self.dial().await?;
        let conn = fresh.conn.clone();
        *live = Some(fresh);
        Ok(conn)
    }

    /// Forget `conn` so the next request reconnects.
    async fn invalidate(&self, conn: &Connection) {
        let mut live = self.live.lock().await;
        if live
            .as_ref()
            .is_some_and(|l| l.conn.stable_id() == conn.stable_id())
        {
            conn.close(0u32.into(), b"reconnecting");
            *live = None;
        }
    }

    async fn dial(&self) -> Result<Live> {
        let addr = &self.config.addr;
        let connect_error = |reason: String| Error::Connect {
            addr: addr.clone(),
            reason,
        };

        let remote: SocketAddr = tokio::net::lookup_host(addr.as_str())
            .await
            .map_err(|e| connect_error(format!("cannot resolve address: {e}")))?
            .next()
            .ok_or_else(|| connect_error("address resolved to nothing".into()))?;

        let local: SocketAddr = if remote.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        }
        .parse()
        .expect("valid wildcard address");
        let endpoint = Endpoint::client(local).map_err(|e| connect_error(e.to_string()))?;

        let connecting = endpoint
            .connect_with(self.quic.clone(), remote, &self.server_name)
            .map_err(|e| connect_error(e.to_string()))?;
        let conn = tokio::time::timeout(self.config.connect_timeout, connecting)
            .await
            .map_err(|_| {
                connect_error(format!(
                    "no answer within {:?} (is the server running and reachable over UDP?)",
                    self.config.connect_timeout
                ))
            })?
            .map_err(|e| connect_error(e.to_string()))?;

        let auth = Frame::new(
            FrameType::Auth,
            Some(Payload::Auth(Auth {
                client_id: self.config.client_id.clone(),
                token: self.config.token.clone(),
                namespaces: self.config.namespaces.clone(),
            })),
        );
        let reply = tokio::time::timeout(self.config.request_timeout, exchange(&conn, &[auth]))
            .await
            .map_err(|_| Error::Timeout(self.config.request_timeout))?
            .map_err(Error::Connection)?
            .pop();

        match reply {
            Some(reply) if reply.kind() == FrameType::AuthAck => Ok(Live {
                _endpoint: endpoint,
                conn,
            }),
            Some(reply) => Err(match refusal(&reply) {
                Some((_, message)) => Error::Auth(message),
                None => Error::Protocol(format!("{:?} in reply to Auth", reply.kind())),
            }),
            None => Err(Error::Protocol("no reply to Auth".into())),
        }
    }

    /// Send `frames` on one stream and return one reply per frame. If the
    /// connection fails, reconnect and try once more.
    async fn request(&self, frames: &[Frame], timeout: Duration) -> Result<Vec<Frame>> {
        let mut last_error = String::new();

        for _attempt in 0..2 {
            let conn = self.connection().await?;
            match tokio::time::timeout(timeout, exchange(&conn, frames)).await {
                Ok(Ok(replies)) => {
                    for reply in &replies {
                        check(reply)?;
                    }
                    return Ok(replies);
                }
                Ok(Err(reason)) => {
                    self.invalidate(&conn).await;
                    last_error = reason;
                }
                Err(_) => {
                    self.invalidate(&conn).await;
                    return Err(Error::Timeout(timeout));
                }
            }
        }

        Err(Error::Connection(last_error))
    }

    async fn request_one(&self, frame: Frame, timeout: Duration) -> Result<Frame> {
        self.request(&[frame], timeout)
            .await?
            .pop()
            .ok_or_else(|| Error::Protocol("no reply".into()))
    }

    /// Publish one event and return its ID once the server has it on disk.
    /// An event with an empty ID is given a UUID first.
    pub async fn publish(&self, mut event: Event) -> Result<String> {
        prepare(&mut event)?;
        let reply = self
            .request_one(
                Frame::new(FrameType::Event, Some(Payload::Event(event))),
                self.config.request_timeout,
            )
            .await?;

        match reply.payload {
            Some(Payload::AckEvent(ack)) if reply.r#type == FrameType::AckEvent as i32 => {
                Ok(ack.event_id)
            }
            _ => Err(unexpected(&reply, "Event")),
        }
    }

    /// Publish many events and return their IDs, in order.
    ///
    /// Events are sent in as few requests as fit the frame size limit. Each
    /// request is stored all-or-nothing, but a failure part-way leaves earlier
    /// requests stored; publishing the same events again is safe.
    pub async fn publish_batch(&self, mut events: Vec<Event>) -> Result<Vec<String>> {
        for event in &mut events {
            prepare(event)?;
        }
        let ids: Vec<String> = events.iter().map(|e| e.id.clone()).collect();

        let mut chunk = Vec::new();
        let mut chunk_bytes = 0usize;
        for event in events {
            let cost = event.encoded_len() + PER_EVENT_OVERHEAD;
            if !chunk.is_empty()
                && (chunk_bytes + cost > MAX_BATCH_BYTES || chunk.len() >= MAX_EVENTS_PER_PUBLISH)
            {
                self.publish_chunk(std::mem::take(&mut chunk)).await?;
                chunk_bytes = 0;
            }
            chunk_bytes += cost;
            chunk.push(event);
        }
        if !chunk.is_empty() {
            self.publish_chunk(chunk).await?;
        }

        Ok(ids)
    }

    async fn publish_chunk(&self, events: Vec<Event>) -> Result<()> {
        let frame = Frame::new(
            FrameType::EventsBatch,
            Some(Payload::EventsBatch(EventsBatch { events })),
        );
        let reply = self.request_one(frame, self.config.request_timeout).await?;
        expect(&reply, FrameType::Ack, "EventsBatch")
    }

    /// Take up to `limit` queued events (0 = no limit) from `namespaces`,
    /// oldest first. If none are queued, wait up to `wait` for one to arrive.
    ///
    /// Fetched events are hidden from other consumers until acked; if not
    /// acked within the server's visibility timeout they are delivered again.
    pub async fn fetch<S: AsRef<str>>(
        &self,
        namespaces: &[S],
        limit: u32,
        wait: Duration,
    ) -> Result<Vec<Event>> {
        let frame = Frame::new(
            FrameType::FetchEvents,
            Some(Payload::FetchEvents(FetchEvents {
                namespaces: namespaces.iter().map(|s| s.as_ref().to_string()).collect(),
                limit,
                wait_ms: wait.as_millis().min(u32::MAX as u128) as u32,
            })),
        );
        let reply = self
            .request_one(frame, wait + self.config.request_timeout)
            .await?;

        match reply.payload {
            Some(Payload::EventsBatch(batch)) if reply.r#type == FrameType::EventsBatch as i32 => {
                Ok(batch.events)
            }
            _ => Err(unexpected(&reply, "FetchEvents")),
        }
    }

    /// Tell the server an event has been processed, so it is deleted and not
    /// delivered again. Acking an event twice is harmless.
    pub async fn ack(&self, event: &Event) -> Result<()> {
        self.ack_id(&event.namespace, &event.id).await
    }

    pub async fn ack_id(&self, namespace: &str, event_id: &str) -> Result<()> {
        let reply = self
            .request_one(ack_frame(namespace, event_id), self.config.request_timeout)
            .await?;
        expect(&reply, FrameType::Ack, "AckEvent")
    }

    /// Ack several events at once. Much cheaper than acking them one by
    /// one: the server deletes each request's events in a single transaction.
    pub async fn ack_all(&self, events: &[Event]) -> Result<()> {
        for chunk in events.chunks(MAX_ACKS_PER_REQUEST) {
            let acks = chunk
                .iter()
                .map(|event| AckEvent {
                    namespace: event.namespace.clone(),
                    event_id: event.id.clone(),
                })
                .collect();
            let frame = Frame::new(
                FrameType::AckBatch,
                Some(Payload::AckBatch(AckBatch { acks })),
            );
            let reply = self.request_one(frame, self.config.request_timeout).await?;
            expect(&reply, FrameType::Ack, "AckBatch")?;
        }
        Ok(())
    }

    /// Round-trip time to the server.
    pub async fn ping(&self) -> Result<Duration> {
        let started = Instant::now();
        let frame = Frame::new(
            FrameType::Ping,
            Some(Payload::Ping(Ping {
                timestamp_ms: now_ms(),
                seq: 0,
            })),
        );
        let reply = self.request_one(frame, self.config.request_timeout).await?;
        expect(&reply, FrameType::Pong, "Ping")?;
        Ok(started.elapsed())
    }

    /// Queue depth of each namespace granted to this connection.
    pub async fn stats(&self) -> Result<Vec<NamespaceStats>> {
        let reply = self
            .request_one(
                Frame::new(FrameType::Stats, None),
                self.config.request_timeout,
            )
            .await?;
        match reply.payload {
            Some(Payload::Stats(stats)) if reply.r#type == FrameType::StatsReply as i32 => {
                Ok(stats.namespaces)
            }
            _ => Err(unexpected(&reply, "Stats")),
        }
    }

    /// Dead letters of `namespace`, oldest first: events that were delivered
    /// the server's `max_deliveries` times without being acked. They stay
    /// where they are. `limit` 0 means as many as fit in one reply.
    pub async fn dead_letters(&self, namespace: &str, limit: u32) -> Result<Vec<Event>> {
        let frame = dead_frame(FrameType::DeadList, namespace, &[], limit);
        let reply = self.request_one(frame, self.config.request_timeout).await?;
        match reply.payload {
            Some(Payload::EventsBatch(batch)) if reply.kind() == FrameType::EventsBatch => {
                Ok(batch.events)
            }
            _ => Err(unexpected(&reply, "DeadList")),
        }
    }

    /// Put dead letters back at the end of their queue for another round of
    /// deliveries. No IDs means all of them. Returns how many were moved.
    pub async fn requeue_dead(&self, namespace: &str, event_ids: &[String]) -> Result<u64> {
        self.change_dead(FrameType::DeadRequeue, namespace, event_ids)
            .await
    }

    /// Delete dead letters for good. No IDs means all of them. Returns how
    /// many were deleted.
    pub async fn purge_dead(&self, namespace: &str, event_ids: &[String]) -> Result<u64> {
        self.change_dead(FrameType::DeadPurge, namespace, event_ids)
            .await
    }

    async fn change_dead(
        &self,
        kind: FrameType,
        namespace: &str,
        event_ids: &[String],
    ) -> Result<u64> {
        let mut total = 0;
        // The server acts on a bounded number per request; when asked for
        // "all", keep going until nothing is left.
        loop {
            let frame = dead_frame(kind, namespace, event_ids, 0);
            let reply = self.request_one(frame, self.config.request_timeout).await?;
            let count = match reply.payload {
                Some(Payload::Affected(affected)) if reply.kind() == FrameType::Affected => {
                    affected.count
                }
                _ => return Err(unexpected(&reply, "dead letter request")),
            };
            total += count;
            if count == 0 || !event_ids.is_empty() {
                return Ok(total);
            }
        }
    }

    /// A never-ending stream of events from `namespaces`. See `Subscription`.
    pub fn subscribe<S: AsRef<str>>(&self, namespaces: &[S]) -> Subscription<'_> {
        Subscription {
            client: self,
            namespaces: namespaces.iter().map(|s| s.as_ref().to_string()).collect(),
            buffer: VecDeque::new(),
            batch: 32,
            wait: Duration::from_secs(20),
            backoff: Backoff::default(),
        }
    }

    /// Close the connection, letting the server know. The client can still be
    /// used afterwards; it will reconnect.
    pub async fn close(&self) {
        if let Some(live) = self.live.lock().await.take() {
            live.conn.close(0u32.into(), b"client closing");
            live._endpoint.wait_idle().await;
        }
    }
}

/// Events from one or more namespaces, one at a time, forever.
///
/// `next` waits for an event, riding out server restarts and network drops by
/// reconnecting with exponential backoff. It only returns an error that
/// retrying cannot fix, such as rejected credentials.
///
/// Call `Client::ack` once an event is processed. An event that is not acked
/// within the server's visibility timeout is delivered again, possibly to
/// another consumer, so keep `batch` small if handling an event is slow.
pub struct Subscription<'a> {
    client: &'a Client,
    namespaces: Vec<String>,
    buffer: VecDeque<Event>,
    batch: u32,
    wait: Duration,
    backoff: Backoff,
}

impl Subscription<'_> {
    /// Most events to take from the server per request (default 32).
    pub fn batch(mut self, batch: u32) -> Self {
        self.batch = batch.max(1);
        self
    }

    /// Change how many events the next fetch asks for. Useful for a consumer
    /// that is about to stop: events fetched but never processed go back to
    /// the queue with a delivery counted against them.
    pub fn set_batch(&mut self, batch: u32) {
        self.batch = batch.max(1);
    }

    /// How long each request waits on the server for events (default 20s).
    pub fn wait(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }

    pub async fn next(&mut self) -> Result<Event> {
        loop {
            if let Some(event) = self.buffer.pop_front() {
                return Ok(event);
            }

            match self
                .client
                .fetch(&self.namespaces, self.batch, self.wait)
                .await
            {
                Ok(events) => {
                    self.backoff.reset();
                    self.buffer.extend(events);
                }
                Err(e) if e.is_retryable() => {
                    let delay = self.backoff.next_delay();
                    tracing::warn!(error = %e, retry_in = ?delay, "fetch failed; will retry");
                    tokio::time::sleep(delay).await;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// Exponential backoff with jitter: 100ms doubling to a 10s ceiling, each
/// delay scaled by a random factor between 0.5 and 1.
#[derive(Debug, Default)]
pub struct Backoff {
    failures: u32,
}

impl Backoff {
    const BASE: Duration = Duration::from_millis(100);
    const MAX: Duration = Duration::from_secs(10);

    pub fn reset(&mut self) {
        self.failures = 0;
    }

    pub fn next_delay(&mut self) -> Duration {
        let ceiling = Self::BASE
            .saturating_mul(1u32 << self.failures.min(16))
            .min(Self::MAX);
        self.failures = self.failures.saturating_add(1);
        ceiling.mul_f64(0.5 + fastrand::f64() / 2.0)
    }
}

/// Give the event an ID if it has none and check it is small enough to send.
fn prepare(event: &mut Event) -> Result<()> {
    if event.id.is_empty() {
        event.id = crate::protocol::new_event_id();
    }
    let size = event.encoded_len();
    if size > MAX_EVENT_BYTES {
        return Err(Error::Rejected {
            code: ErrorCode::TooLarge,
            message: format!("event is {size} bytes; the limit is {MAX_EVENT_BYTES}"),
        });
    }
    Ok(())
}

fn dead_frame(kind: FrameType, namespace: &str, event_ids: &[String], limit: u32) -> Frame {
    Frame::new(
        kind,
        Some(Payload::DeadLetters(DeadLetters {
            namespace: namespace.to_string(),
            event_ids: event_ids.to_vec(),
            limit,
        })),
    )
}

fn ack_frame(namespace: &str, event_id: &str) -> Frame {
    Frame::new(
        FrameType::AckEvent,
        Some(Payload::AckEvent(AckEvent {
            namespace: namespace.to_string(),
            event_id: event_id.to_string(),
        })),
    )
}

/// Open a stream, send `frames`, and read one reply for each.
async fn exchange(conn: &Connection, frames: &[Frame]) -> std::result::Result<Vec<Frame>, String> {
    let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;

    for frame in frames {
        frame.write_to(&mut send).await.map_err(|e| e.to_string())?;
    }

    let mut replies = Vec::with_capacity(frames.len());
    for _ in frames {
        match Frame::read_from(&mut recv)
            .await
            .map_err(|e| e.to_string())?
        {
            Some(reply) => {
                // A refusal that closes the stream is the last reply we get.
                let closing = reply.kind() == FrameType::AuthError;
                replies.push(reply);
                if closing {
                    break;
                }
            }
            None => return Err("server closed the stream without replying".into()),
        }
    }

    let _ = send.finish();
    Ok(replies)
}

/// The error code and message of a NACK or AUTH_ERROR frame.
fn refusal(frame: &Frame) -> Option<(ErrorCode, String)> {
    if !matches!(frame.kind(), FrameType::Nack | FrameType::AuthError) {
        return None;
    }
    Some(match &frame.payload {
        Some(Payload::Error(e)) => (
            ErrorCode::try_from(e.code).unwrap_or(ErrorCode::Unspecified),
            e.message.clone(),
        ),
        _ => (ErrorCode::Unspecified, "no reason given".to_string()),
    })
}

/// Turn a refusal frame into the matching error.
fn check(reply: &Frame) -> Result<()> {
    match refusal(reply) {
        None => Ok(()),
        Some((_, message)) if reply.kind() == FrameType::AuthError => Err(Error::Auth(message)),
        Some((code, message)) => Err(Error::Rejected { code, message }),
    }
}

fn expect(reply: &Frame, kind: FrameType, request: &str) -> Result<()> {
    if reply.kind() == kind {
        Ok(())
    } else {
        Err(unexpected(reply, request))
    }
}

fn unexpected(reply: &Frame, request: &str) -> Error {
    Error::Protocol(format!("{:?} in reply to {request}", reply.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_to_a_ceiling_and_resets() {
        let mut backoff = Backoff::default();
        let first = backoff.next_delay();
        assert!(first >= Duration::from_millis(50) && first <= Duration::from_millis(100));

        for _ in 0..40 {
            backoff.next_delay();
        }
        let capped = backoff.next_delay();
        assert!(capped >= Duration::from_secs(5) && capped <= Duration::from_secs(10));

        backoff.reset();
        assert!(backoff.next_delay() <= Duration::from_millis(100));
    }

    #[test]
    fn host_is_taken_from_the_address() {
        let host = |addr: &str| {
            ClientConfig::new(addr, "id", "token")
                .host()
                .map(str::to_string)
        };
        assert_eq!(host("example.com:5000").unwrap(), "example.com");
        assert_eq!(host("127.0.0.1:5000").unwrap(), "127.0.0.1");
        assert_eq!(host("[::1]:5000").unwrap(), "::1");
        assert!(host("example.com").is_err());
        assert!(host(":5000").is_err());
        assert!(host("example.com:port").is_err());
    }

    #[test]
    fn only_transient_errors_are_retryable() {
        let rejected = |code| Error::Rejected {
            code,
            message: String::new(),
        };
        assert!(Error::Connection("reset".into()).is_retryable());
        assert!(Error::Timeout(Duration::from_secs(1)).is_retryable());
        assert!(rejected(ErrorCode::Unavailable).is_retryable());
        assert!(rejected(ErrorCode::Internal).is_retryable());
        assert!(!rejected(ErrorCode::Forbidden).is_retryable());
        assert!(!rejected(ErrorCode::TooLarge).is_retryable());
        assert!(!Error::Auth("no".into()).is_retryable());
    }

    #[test]
    fn oversized_events_are_refused_before_sending() {
        let mut event = Event::new("ns", "T", "m").with_data(vec![0u8; MAX_EVENT_BYTES + 1]);
        assert!(matches!(
            prepare(&mut event),
            Err(Error::Rejected {
                code: ErrorCode::TooLarge,
                ..
            })
        ));
    }
}
