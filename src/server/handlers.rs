//! Request handling: one request frame in, one reply frame out.
//!
//! Nothing here touches the network, so the whole protocol can be tested by
//! calling `handle` directly.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use prost::Message;
use tokio_util::sync::CancellationToken;

use crate::config::Limits;
use crate::protocol::frame::{MAX_BATCH_BYTES, MAX_EVENT_BYTES};
use crate::protocol::h3x::{
    AckEvent, Affected, DeadLetters, ErrorCode, Event, EventsBatch, FetchEvents, Frame, FrameType,
    Ping, Pong, Stats, frame::Payload,
};
use crate::protocol::{PROTO_VERSION, now_ms, valid_event_id, valid_namespace};
use crate::state::queue::{EventQueue, Owner, QueueError};
use crate::state::registry::{Granted, Registry, Session};

/// Everything a request handler needs; shared by all connections.
pub struct Context {
    /// Replaced as a whole when the configuration is reloaded.
    registry: RwLock<Arc<Registry>>,
    pub queue: EventQueue,
    pub limits: Limits,
    /// Cancelled when the server starts shutting down.
    pub shutdown: CancellationToken,
    /// Requests currently being handled.
    pub active: AtomicUsize,
    /// Connections currently open.
    pub connections: AtomicUsize,
    /// Connections refused because `max_connections` was reached.
    pub refused_connections: AtomicU64,
    /// Auth frames that were refused.
    pub auth_failures: AtomicU64,
    pub started: Instant,
}

impl Context {
    pub fn new(registry: Registry, queue: EventQueue, limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            registry: RwLock::new(Arc::new(registry)),
            queue,
            limits,
            shutdown: CancellationToken::new(),
            active: AtomicUsize::new(0),
            connections: AtomicUsize::new(0),
            refused_connections: AtomicU64::new(0),
            auth_failures: AtomicU64::new(0),
            started: Instant::now(),
        })
    }

    /// The clients currently allowed to connect.
    pub fn registry(&self) -> Arc<Registry> {
        self.registry.read().unwrap().clone()
    }

    /// Replace the set of clients. Connections whose client was removed, or
    /// whose token or namespaces no longer match, must authenticate again.
    pub fn set_registry(&self, registry: Registry) {
        *self.registry.write().unwrap() = Arc::new(registry);
    }
}

/// The reply to one request, and whether the stream should be closed after it.
pub struct Outcome {
    pub reply: Frame,
    pub close: bool,
}

impl Outcome {
    fn reply(reply: Frame) -> Self {
        Self {
            reply,
            close: false,
        }
    }

    fn nack(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::reply(Frame::error(FrameType::Nack, code, message))
    }

    fn unauthenticated(message: &str) -> Self {
        Self {
            reply: Frame::error(FrameType::AuthError, ErrorCode::Unauthenticated, message),
            close: true,
        }
    }
}

/// Handle one request frame from a connection whose auth state is `session`.
pub async fn handle(frame: Frame, session: &Session, ctx: &Context) -> Outcome {
    let stream_id = frame.stream_id;
    let mut outcome = dispatch(frame, session, ctx).await;
    outcome.reply.stream_id = stream_id;
    outcome
}

async fn dispatch(frame: Frame, session: &Session, ctx: &Context) -> Outcome {
    if frame.version != PROTO_VERSION {
        return Outcome::nack(
            ErrorCode::Invalid,
            format!(
                "unsupported protocol version {} (this server speaks {PROTO_VERSION})",
                frame.version
            ),
        );
    }

    let kind = frame.kind();

    if kind == FrameType::Auth {
        return auth(frame, session, ctx).await;
    }

    // Clone the grant out so the session lock is not held while handling.
    let Some(granted) = session.granted.read().await.clone() else {
        return Outcome::unauthenticated("authenticate before sending other requests");
    };
    // The clients may have been changed by a config reload since this
    // connection authenticated.
    if !ctx.registry().still_grants(&granted) {
        *session.granted.write().await = None;
        return Outcome::unauthenticated(
            "this client's credentials or namespaces were changed; authenticate again",
        );
    }

    let accepts_new_work = !matches!(
        kind,
        FrameType::Event | FrameType::EventsBatch | FrameType::FetchEvents
    ) || !ctx.shutdown.is_cancelled();
    if !accepts_new_work {
        return Outcome::nack(ErrorCode::Unavailable, "server is shutting down");
    }

    match (kind, frame.payload) {
        (FrameType::Ping, payload) => ping(payload),
        (FrameType::Event, Some(Payload::Event(event))) => publish_one(event, &granted, ctx).await,
        (FrameType::EventsBatch, Some(Payload::EventsBatch(batch))) => {
            publish_batch(batch, &granted, ctx).await
        }
        (FrameType::FetchEvents, Some(Payload::FetchEvents(request))) => {
            fetch(request, session.id, &granted, ctx).await
        }
        (FrameType::AckEvent, Some(Payload::AckEvent(ack))) => {
            ack_events(vec![ack], &granted, ctx).await
        }
        (FrameType::AckBatch, Some(Payload::AckBatch(batch))) => {
            ack_events(batch.acks, &granted, ctx).await
        }
        (FrameType::Stats, _) => stats(&granted, ctx),
        (
            FrameType::DeadList | FrameType::DeadRequeue | FrameType::DeadPurge,
            Some(Payload::DeadLetters(request)),
        ) => dead_letters(kind, request, &granted, ctx).await,
        (
            FrameType::DeadList
            | FrameType::DeadRequeue
            | FrameType::DeadPurge
            | FrameType::Event
            | FrameType::EventsBatch
            | FrameType::FetchEvents
            | FrameType::AckEvent
            | FrameType::AckBatch,
            _,
        ) => Outcome::nack(
            ErrorCode::Invalid,
            format!("{kind:?} frame is missing its payload"),
        ),
        (other, _) => Outcome::nack(
            ErrorCode::Invalid,
            format!("{other:?} is not a request this server handles"),
        ),
    }
}

async fn auth(frame: Frame, session: &Session, ctx: &Context) -> Outcome {
    let Some(Payload::Auth(auth)) = frame.payload else {
        return Outcome::unauthenticated("Auth frame is missing its payload");
    };

    match ctx.registry().authorize(&auth) {
        Some(granted) => {
            tracing::info!(client_id = %granted.client_id, namespaces = ?granted.namespaces, "client authenticated");
            *session.granted.write().await = Some(granted);
            Outcome::reply(Frame::new(FrameType::AuthAck, None))
        }
        None => {
            tracing::warn!(client_id = %auth.client_id, "authentication failed");
            ctx.auth_failures.fetch_add(1, Ordering::Relaxed);
            *session.granted.write().await = None;
            // Deliberately does not say which part was wrong.
            Outcome::unauthenticated(
                "invalid client id or token, or a requested namespace is not permitted",
            )
        }
    }
}

fn ping(payload: Option<Payload>) -> Outcome {
    let pong = match payload {
        Some(Payload::Ping(Ping { timestamp_ms, seq })) => Some(Payload::Pong(Pong {
            echo_timestamp_ms: timestamp_ms,
            server_time_ms: now_ms(),
            seq,
        })),
        _ => None,
    };
    Outcome::reply(Frame::new(FrameType::Pong, pong))
}

/// Why a request is refused: the error code and message for the NACK.
type Refusal = (ErrorCode, String);

impl From<Refusal> for Outcome {
    fn from((code, message): Refusal) -> Self {
        Outcome::nack(code, message)
    }
}

/// Check that the server may store this event.
fn check_event(event: &Event, granted: &Granted) -> Result<(), Refusal> {
    if !valid_namespace(&event.namespace) {
        return Err((
            ErrorCode::Invalid,
            format!("invalid namespace {:?}", event.namespace),
        ));
    }
    if !granted.allows(&event.namespace) {
        return Err((
            ErrorCode::Forbidden,
            format!("not authorized for namespace {:?}", event.namespace),
        ));
    }
    if !event.id.is_empty() && !valid_event_id(&event.id) {
        return Err((
            ErrorCode::Invalid,
            "event id must be 1 to 128 printable ASCII characters without spaces".into(),
        ));
    }
    let size = event.encoded_len();
    if size > MAX_EVENT_BYTES {
        return Err((
            ErrorCode::TooLarge,
            format!("event is {size} bytes; the limit is {MAX_EVENT_BYTES}"),
        ));
    }
    Ok(())
}

/// Store events; returns once they are committed.
async fn store(events: Vec<Event>, ctx: &Context) -> Result<Vec<String>, Refusal> {
    ctx.queue.enqueue(events).await.map_err(|e| match e {
        QueueError::Full { .. } => (ErrorCode::QueueFull, e.to_string()),
        _ => {
            tracing::error!(error = %e, "failed to store events");
            (
                ErrorCode::Internal,
                "the server could not store the event".to_string(),
            )
        }
    })
}

async fn publish_one(event: Event, granted: &Granted, ctx: &Context) -> Outcome {
    if let Err(refusal) = check_event(&event, granted) {
        return refusal.into();
    }
    let namespace = event.namespace.clone();

    match store(vec![event], ctx).await {
        Ok(mut ids) => Outcome::reply(Frame::new(
            FrameType::AckEvent,
            Some(Payload::AckEvent(AckEvent {
                namespace,
                event_id: ids.pop().unwrap_or_default(),
            })),
        )),
        Err(refusal) => refusal.into(),
    }
}

/// All or nothing: if any event is refused, none is stored.
async fn publish_batch(batch: EventsBatch, granted: &Granted, ctx: &Context) -> Outcome {
    for (i, event) in batch.events.iter().enumerate() {
        if let Err((code, message)) = check_event(event, granted) {
            return Outcome::nack(code, format!("event {i} of the batch: {message}"));
        }
    }

    match store(batch.events, ctx).await {
        Ok(_) => Outcome::reply(Frame::new(FrameType::Ack, None)),
        Err(refusal) => refusal.into(),
    }
}

async fn fetch(request: FetchEvents, owner: Owner, granted: &Granted, ctx: &Context) -> Outcome {
    if request.namespaces.is_empty() {
        return Outcome::nack(ErrorCode::Invalid, "FetchEvents names no namespaces");
    }
    // Refuse the whole request if it names a namespace this connection was not
    // granted, so a client never mistakes a partial answer for a full one.
    if let Some(denied) = request.namespaces.iter().find(|ns| !granted.allows(ns)) {
        return Outcome::nack(
            ErrorCode::Forbidden,
            format!("not authorized for namespace {denied:?}"),
        );
    }

    let wait = Duration::from_millis(request.wait_ms.into()).min(ctx.limits.max_fetch_wait());
    let limit = request.limit as usize;

    // A waiting fetch ends early, empty, when the server starts shutting down.
    let events = tokio::select! {
        events = ctx.queue.fetch_wait(owner, &request.namespaces, limit, MAX_BATCH_BYTES, wait) => events,
        _ = ctx.shutdown.cancelled() => Vec::new(),
    };

    Outcome::reply(Frame::new(
        FrameType::EventsBatch,
        Some(Payload::EventsBatch(EventsBatch { events })),
    ))
}

/// Delete acked events. All or nothing: if any names a namespace this
/// connection was not granted, none is deleted.
async fn ack_events(acks: Vec<AckEvent>, granted: &Granted, ctx: &Context) -> Outcome {
    if let Some(denied) = acks.iter().find(|ack| !granted.allows(&ack.namespace)) {
        return Outcome::nack(
            ErrorCode::Forbidden,
            format!("not authorized for namespace {:?}", denied.namespace),
        );
    }

    let acks = acks
        .into_iter()
        .map(|ack| (ack.namespace, ack.event_id))
        .collect();
    // Acking an event that is already gone succeeds: acks are idempotent.
    match ctx.queue.ack_many(acks).await {
        Ok(_) => Outcome::reply(Frame::new(FrameType::Ack, None)),
        Err(e) => {
            tracing::error!(error = %e, "failed to delete acked events");
            Outcome::nack(ErrorCode::Internal, "the server could not record the ack")
        }
    }
}

/// List, requeue or purge the dead letters of one namespace.
async fn dead_letters(
    kind: FrameType,
    request: DeadLetters,
    granted: &Granted,
    ctx: &Context,
) -> Outcome {
    let namespace = request.namespace.as_str();
    if !granted.allows(namespace) {
        return Outcome::nack(
            ErrorCode::Forbidden,
            format!("not authorized for namespace {namespace:?}"),
        );
    }

    let changed = match kind {
        FrameType::DeadList => {
            let events = ctx
                .queue
                .dead_letters(namespace, request.limit as usize, MAX_BATCH_BYTES);
            return Outcome::reply(Frame::new(
                FrameType::EventsBatch,
                Some(Payload::EventsBatch(EventsBatch { events })),
            ));
        }
        FrameType::DeadRequeue => ctx.queue.dead_requeue(namespace, request.event_ids).await,
        _ => ctx.queue.dead_purge(namespace, request.event_ids).await,
    };

    match changed {
        Ok(count) => Outcome::reply(Frame::new(
            FrameType::Affected,
            Some(Payload::Affected(Affected {
                count: count as u64,
            })),
        )),
        Err(e) => {
            tracing::error!(error = %e, "dead letter operation failed");
            Outcome::nack(
                ErrorCode::Internal,
                "the server could not change the dead letters",
            )
        }
    }
}

fn stats(granted: &Granted, ctx: &Context) -> Outcome {
    let mut namespaces: Vec<String> = granted.namespaces.iter().cloned().collect();
    namespaces.sort();
    Outcome::reply(Frame::new(
        FrameType::StatsReply,
        Some(Payload::Stats(Stats {
            namespaces: ctx.queue.stats(&namespaces),
        })),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::h3x::{Auth, Error as WireError};
    use crate::state::registry::{hash_token, new_session};

    const TOKEN: &str = "a-long-enough-token";

    async fn ctx() -> Arc<Context> {
        let mut registry = Registry::new();
        registry.add("alice", hash_token(TOKEN), vec!["ns".into(), "ns2".into()]);
        let queue = EventQueue::temporary(Duration::from_secs(30)).unwrap();
        queue.enqueue(vec![event("other", "theirs")]).await.unwrap();
        Context::new(registry, queue, Limits::default())
    }

    fn event(namespace: &str, id: &str) -> Event {
        Event {
            id: id.into(),
            namespace: namespace.into(),
            ..Default::default()
        }
    }

    fn auth_frame(token: &str, namespaces: &[&str]) -> Frame {
        Frame::new(
            FrameType::Auth,
            Some(Payload::Auth(Auth {
                client_id: "alice".into(),
                token: token.into(),
                namespaces: namespaces.iter().map(|s| s.to_string()).collect(),
            })),
        )
    }

    fn publish(namespace: &str, id: &str) -> Frame {
        Frame::new(FrameType::Event, Some(Payload::Event(event(namespace, id))))
    }

    fn fetch_frame(namespaces: &[&str], wait_ms: u32) -> Frame {
        Frame::new(
            FrameType::FetchEvents,
            Some(Payload::FetchEvents(FetchEvents {
                namespaces: namespaces.iter().map(|s| s.to_string()).collect(),
                limit: 0,
                wait_ms,
            })),
        )
    }

    fn ack_frame(namespace: &str, id: &str) -> Frame {
        Frame::new(
            FrameType::AckEvent,
            Some(Payload::AckEvent(AckEvent {
                namespace: namespace.into(),
                event_id: id.into(),
            })),
        )
    }

    fn code(frame: &Frame) -> ErrorCode {
        match &frame.payload {
            Some(Payload::Error(WireError { code, .. })) => ErrorCode::try_from(*code).unwrap(),
            other => panic!("expected an error payload, got {other:?}"),
        }
    }

    fn batch_ids(frame: Frame) -> Vec<String> {
        match frame.payload {
            Some(Payload::EventsBatch(b)) => b.events.into_iter().map(|e| e.id).collect(),
            other => panic!("expected an EventsBatch, got {other:?}"),
        }
    }

    /// A session already authenticated for `namespaces`.
    async fn authed(ctx: &Context, namespaces: &[&str]) -> Session {
        let session = new_session();
        let out = handle(auth_frame(TOKEN, namespaces), &session, ctx).await;
        assert_eq!(out.reply.kind(), FrameType::AuthAck);
        session
    }

    #[tokio::test]
    async fn everything_but_auth_is_refused_before_auth() {
        let ctx = ctx().await;
        let session = new_session();

        for frame in [
            publish("ns", "a"),
            fetch_frame(&["ns"], 0),
            ack_frame("ns", "a"),
            Frame::new(FrameType::Ping, None),
            Frame::new(FrameType::Stats, None),
        ] {
            let out = handle(frame, &session, &ctx).await;
            assert_eq!(out.reply.kind(), FrameType::AuthError);
            assert_eq!(code(&out.reply), ErrorCode::Unauthenticated);
            assert!(out.close);
        }
        assert_eq!(ctx.queue.len(), 1);
    }

    #[tokio::test]
    async fn failed_auth_closes_the_stream_and_clears_an_earlier_grant() {
        let ctx = ctx().await;
        let session = authed(&ctx, &["ns"]).await;

        let out = handle(auth_frame("wrong-token-entirely", &["ns"]), &session, &ctx).await;
        assert_eq!(out.reply.kind(), FrameType::AuthError);
        assert!(out.close);

        let out = handle(fetch_frame(&["ns"], 0), &session, &ctx).await;
        assert_eq!(out.reply.kind(), FrameType::AuthError);
    }

    #[tokio::test]
    async fn publish_fetch_ack_round_trip() {
        let ctx = ctx().await;
        let session = authed(&ctx, &[]).await;

        let out = handle(publish("ns", "e1"), &session, &ctx).await;
        assert_eq!(out.reply.kind(), FrameType::AckEvent);
        assert!(matches!(&out.reply.payload, Some(Payload::AckEvent(a)) if a.event_id == "e1"));

        let out = handle(fetch_frame(&["ns"], 0), &session, &ctx).await;
        assert_eq!(batch_ids(out.reply), ["e1"]);

        // In flight: a second fetch does not see it.
        let out = handle(fetch_frame(&["ns"], 0), &session, &ctx).await;
        assert!(batch_ids(out.reply).is_empty());

        let out = handle(ack_frame("ns", "e1"), &session, &ctx).await;
        assert_eq!(out.reply.kind(), FrameType::Ack);
        // Acking again is fine.
        let out = handle(ack_frame("ns", "e1"), &session, &ctx).await;
        assert_eq!(out.reply.kind(), FrameType::Ack);
        assert_eq!(ctx.queue.len(), 1); // only the pre-seeded "other" event
    }

    #[tokio::test]
    async fn a_closed_connection_gives_its_unacked_events_back() {
        let ctx = ctx().await;
        let leaving = authed(&ctx, &["ns"]).await;
        let staying = authed(&ctx, &["ns"]).await;
        handle(publish("ns", "e1"), &leaving, &ctx).await;

        let out = handle(fetch_frame(&["ns"], 0), &leaving, &ctx).await;
        assert_eq!(batch_ids(out.reply), ["e1"]);
        let out = handle(fetch_frame(&["ns"], 0), &staying, &ctx).await;
        assert!(batch_ids(out.reply).is_empty());

        // What the server does when the first connection closes.
        ctx.queue.release_owner(leaving.id);

        let out = handle(fetch_frame(&["ns"], 0), &staying, &ctx).await;
        assert_eq!(batch_ids(out.reply), ["e1"]);
    }

    #[tokio::test]
    async fn a_batch_ack_deletes_everything_or_nothing() {
        use crate::protocol::h3x::AckBatch;

        let ctx = ctx().await;
        let session = authed(&ctx, &["ns"]).await;
        for id in ["a", "b", "c"] {
            handle(publish("ns", id), &session, &ctx).await;
        }
        let batch = |pairs: &[(&str, &str)]| {
            let acks = pairs
                .iter()
                .map(|(namespace, id)| AckEvent {
                    namespace: namespace.to_string(),
                    event_id: id.to_string(),
                })
                .collect();
            Frame::new(
                FrameType::AckBatch,
                Some(Payload::AckBatch(AckBatch { acks })),
            )
        };
        let before = ctx.queue.len();

        // One ack for a namespace outside the grant spoils the whole batch.
        let out = handle(batch(&[("ns", "a"), ("other", "theirs")]), &session, &ctx).await;
        assert_eq!(code(&out.reply), ErrorCode::Forbidden);
        assert_eq!(ctx.queue.len(), before);

        let out = handle(
            batch(&[("ns", "a"), ("ns", "b"), ("ns", "gone")]),
            &session,
            &ctx,
        )
        .await;
        assert_eq!(out.reply.kind(), FrameType::Ack);
        assert_eq!(ctx.queue.len(), before - 2);

        let out = handle(batch(&[]), &session, &ctx).await;
        assert_eq!(out.reply.kind(), FrameType::Ack);
    }

    #[tokio::test]
    async fn publishing_without_an_id_assigns_one() {
        let ctx = ctx().await;
        let session = authed(&ctx, &["ns"]).await;

        let out = handle(publish("ns", ""), &session, &ctx).await;
        let Some(Payload::AckEvent(ack)) = out.reply.payload else {
            panic!("expected AckEvent");
        };
        assert!(valid_event_id(&ack.event_id));
    }

    #[tokio::test]
    async fn namespaces_outside_the_grant_are_forbidden() {
        let ctx = ctx().await;
        // Registered for ns and ns2, but this connection asked only for ns.
        let session = authed(&ctx, &["ns"]).await;

        for frame in [
            publish("other", "x"),
            publish("ns2", "x"),
            fetch_frame(&["other"], 0),
            fetch_frame(&["ns", "other"], 0),
            ack_frame("other", "theirs"),
        ] {
            let out = handle(frame, &session, &ctx).await;
            assert_eq!(out.reply.kind(), FrameType::Nack);
            assert_eq!(code(&out.reply), ErrorCode::Forbidden);
            assert!(!out.close);
        }
        assert_eq!(ctx.queue.len(), 1);
    }

    #[tokio::test]
    async fn invalid_requests_get_a_reason() {
        let ctx = ctx().await;
        let session = authed(&ctx, &["ns"]).await;

        let mut wrong_version = publish("ns", "a");
        wrong_version.version = 2;
        let mut oversized = event("ns", "big");
        oversized.data = vec![0u8; MAX_EVENT_BYTES + 1];

        let cases = [
            (wrong_version, ErrorCode::Invalid),
            (publish("bad namespace", "a"), ErrorCode::Invalid),
            (publish("ns", "bad id"), ErrorCode::Invalid),
            (fetch_frame(&[], 0), ErrorCode::Invalid),
            (Frame::new(FrameType::Event, None), ErrorCode::Invalid),
            (Frame::new(FrameType::Pong, None), ErrorCode::Invalid),
            (
                Frame::new(FrameType::Event, Some(Payload::Event(oversized))),
                ErrorCode::TooLarge,
            ),
        ];
        for (frame, expected) in cases {
            let out = handle(frame, &session, &ctx).await;
            assert_eq!(out.reply.kind(), FrameType::Nack);
            assert_eq!(code(&out.reply), expected);
        }
        assert_eq!(ctx.queue.len(), 1);
    }

    #[tokio::test]
    async fn a_batch_is_stored_whole_or_not_at_all() {
        let ctx = ctx().await;
        let session = authed(&ctx, &["ns"]).await;
        let batch = |events: Vec<Event>| {
            Frame::new(
                FrameType::EventsBatch,
                Some(Payload::EventsBatch(EventsBatch { events })),
            )
        };

        let out = handle(
            batch(vec![event("ns", "a"), event("other", "b")]),
            &session,
            &ctx,
        )
        .await;
        assert_eq!(code(&out.reply), ErrorCode::Forbidden);
        assert_eq!(ctx.queue.len(), 1);

        let out = handle(
            batch(vec![event("ns", "a"), event("ns", "b")]),
            &session,
            &ctx,
        )
        .await;
        assert_eq!(out.reply.kind(), FrameType::Ack);
        assert_eq!(ctx.queue.len(), 3);
    }

    #[tokio::test]
    async fn a_waiting_fetch_is_woken_by_a_publish() {
        let ctx = ctx().await;
        let session = authed(&ctx, &["ns"]).await;

        let publisher = {
            let (ctx, session) = (ctx.clone(), session.clone());
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                handle(publish("ns", "late"), &session, &ctx).await;
            })
        };

        let started = std::time::Instant::now();
        let out = handle(fetch_frame(&["ns"], 10_000), &session, &ctx).await;
        assert_eq!(batch_ids(out.reply), ["late"]);
        assert!(started.elapsed() < Duration::from_secs(3));
        publisher.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_ends_waiting_fetches_and_refuses_new_work_but_takes_acks() {
        let ctx = ctx().await;
        let session = authed(&ctx, &["ns"]).await;
        handle(publish("ns", "a"), &session, &ctx).await;
        handle(fetch_frame(&["ns"], 0), &session, &ctx).await;

        let waiting = {
            let (ctx, session) = (ctx.clone(), session.clone());
            tokio::spawn(async move { handle(fetch_frame(&["ns"], 30_000), &session, &ctx).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        ctx.shutdown.cancel();

        let out = tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .unwrap()
            .unwrap();
        assert!(batch_ids(out.reply).is_empty());

        let out = handle(publish("ns", "b"), &session, &ctx).await;
        assert_eq!(code(&out.reply), ErrorCode::Unavailable);
        let out = handle(ack_frame("ns", "a"), &session, &ctx).await;
        assert_eq!(out.reply.kind(), FrameType::Ack);
    }

    #[tokio::test]
    async fn stats_cover_only_granted_namespaces_and_stream_id_is_echoed() {
        let ctx = ctx().await;
        let session = authed(&ctx, &[]).await;
        handle(publish("ns", "a"), &session, &ctx).await;

        let mut request = Frame::new(FrameType::Stats, None);
        request.stream_id = 42;
        let out = handle(request, &session, &ctx).await;
        assert_eq!(out.reply.stream_id, 42);

        let Some(Payload::Stats(stats)) = out.reply.payload else {
            panic!("expected Stats");
        };
        let seen: Vec<(&str, u64)> = stats
            .namespaces
            .iter()
            .map(|s| (s.namespace.as_str(), s.queued))
            .collect();
        assert_eq!(seen, [("ns", 1), ("ns2", 0)]);
    }
}
