//! Durable, ordered event queue on top of redb.
//!
//! Layout (three tables, always updated together in one transaction):
//!
//! * `events`: `{namespace} 0x00 {seq: u64 BE}` -> encoded `Event`
//! * `index`:  `{namespace} 0x00 {event_id}`    -> `seq`
//! * `dead`:   `{namespace} 0x00 {seq: u64 BE}` -> encoded `Event`
//!
//! `seq` is a counter kept in the `meta` table, so a range scan of `events`
//! returns a namespace's events oldest first. `index` is what makes acks and
//! duplicate detection possible by event ID. `dead` holds dead letters: events
//! that were delivered `max_deliveries` times without being acked.
//!
//! All writes go through one writer thread. It takes every request that is
//! waiting, applies them in a single transaction and commits once, so many
//! concurrent publishers share one disk sync (group commit). `enqueue` returns
//! only after that commit: the events are on disk (unless the queue was opened
//! with `sync_publish` off). Acks and other deletions are committed without a
//! sync of their own and reach the disk with the next synced commit, at most
//! `FLUSH_INTERVAL` later: losing one in a crash only means a redelivery.
//!
//! Delivery is at-least-once. A fetched event is "in flight" for the visibility
//! timeout: other fetches skip it. If it is not acked in that time it becomes
//! visible again and is redelivered. Each fetch names an owner (the server
//! uses one per connection); when an owner goes away its in-flight events are
//! released at once rather than waiting out the timeout. In-flight state and
//! delivery counts are kept in memory, so after a restart every unacked event
//! is immediately visible and its count starts again.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use prost::Message;
use redb::{Database, Durability, ReadableTable, Table, TableDefinition};
use tokio::sync::{Notify, oneshot};

use crate::protocol::frame::PER_EVENT_OVERHEAD;
use crate::protocol::h3x::{Event, NamespaceStats};
use crate::protocol::{new_event_id, now_ms};

/// How long a fetched event stays hidden from other fetches by default.
pub const DEFAULT_VISIBILITY_TIMEOUT: Duration = Duration::from_secs(30);

/// A waiting fetch re-checks at least this often, so events whose visibility
/// timeout has expired are picked up without an explicit wake-up.
const WAIT_SLICE: Duration = Duration::from_millis(500);

/// Most requests the writer folds into one transaction.
const MAX_OPS_PER_COMMIT: usize = 512;

/// Longest that committed-but-unsynced changes wait for a disk sync.
const FLUSH_INTERVAL: Duration = Duration::from_millis(50);

/// Most events one retention sweep removes, and most dead letters one requeue
/// or purge request moves, so no single transaction grows without bound.
const MAX_MOVED_PER_OP: usize = 1000;

/// How long an event stays hidden while its move to the dead letters commits.
const DEAD_PENDING: Duration = Duration::from_secs(60);

const EVENTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("events");
const INDEX: TableDefinition<&[u8], u64> = TableDefinition::new("index");
const DEAD: TableDefinition<&[u8], &[u8]> = TableDefinition::new("dead");
const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
const NEXT_SEQ: &str = "next_seq";

#[derive(Debug, Clone, thiserror::Error)]
pub enum QueueError {
    #[error("storage error: {0}")]
    Storage(String),
    #[error("the queue has shut down")]
    Closed,
    /// Storing the events would take the namespace over a configured limit.
    #[error("namespace {namespace:?} is full: {reason}")]
    Full { namespace: String, reason: String },
}

impl QueueError {
    fn storage(e: impl std::fmt::Display) -> Self {
        QueueError::Storage(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, QueueError>;

/// Identifies who fetched an event, so its deliveries can be released together.
pub type Owner = u64;

/// How a queue behaves. `QueueOptions::from(visibility)` gives the defaults.
#[derive(Debug, Clone)]
pub struct QueueOptions {
    /// How long a fetched event is hidden before it is redelivered.
    pub visibility: Duration,
    /// An event delivered this many times without an ack becomes a dead
    /// letter instead of being delivered again. 0 = redeliver forever.
    pub max_deliveries: u32,
    /// Most events a namespace may hold; publishes beyond it are refused.
    /// 0 = unlimited.
    pub max_namespace_events: u64,
    /// Most bytes of events a namespace may hold. 0 = unlimited.
    pub max_namespace_bytes: u64,
    /// Events and dead letters older than this are deleted. Zero = keep
    /// until acked.
    pub retention: Duration,
    /// Whether a publish waits for its own disk sync (true), or is confirmed
    /// once written and synced within `FLUSH_INTERVAL` (false). The second is
    /// much faster for publishers that send one event at a time, at the cost
    /// that a crash can lose the last few milliseconds of confirmed events.
    pub sync_publish: bool,
}

impl From<Duration> for QueueOptions {
    fn from(visibility: Duration) -> Self {
        Self {
            visibility,
            max_deliveries: 0,
            max_namespace_events: 0,
            max_namespace_bytes: 0,
            retention: Duration::ZERO,
            sync_publish: true,
        }
    }
}

impl QueueOptions {
    /// How often the writer looks for expired events, if retention is on.
    fn sweep_interval(&self) -> Option<Duration> {
        (!self.retention.is_zero())
            .then(|| (self.retention / 4).clamp(Duration::from_millis(50), Duration::from_secs(30)))
    }
}

/// Counts since the queue was opened.
#[derive(Debug, Default)]
struct Totals {
    published: AtomicU64,
    delivered: AtomicU64,
    redelivered: AtomicU64,
    acked: AtomicU64,
    dead_lettered: AtomicU64,
    expired: AtomicU64,
    rejected_full: AtomicU64,
}

/// A snapshot of the counts since the queue was opened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueTotals {
    /// Events stored (duplicates of an existing ID not counted).
    pub published: u64,
    /// Events handed to consumers, counting each delivery.
    pub delivered: u64,
    /// Deliveries that were not an event's first.
    pub redelivered: u64,
    pub acked: u64,
    pub dead_lettered: u64,
    /// Events and dead letters removed by retention.
    pub expired: u64,
    /// Events refused because their namespace was full.
    pub rejected_full: u64,
}

struct InFlight {
    owner: Owner,
    /// Hidden from fetches until this time.
    until: Instant,
    /// Times this event has been delivered.
    deliveries: u32,
}

#[derive(Debug, Default, Clone, Copy)]
struct Counters {
    events: u64,
    bytes: u64,
    dead: u64,
}

/// State shared between the writer thread and readers.
struct Shared {
    options: QueueOptions,
    /// Every delivered and not yet acked event, by its `events` key.
    in_flight: Mutex<HashMap<Vec<u8>, InFlight>>,
    /// Per-namespace sizes, kept in step with the tables.
    counters: Mutex<HashMap<String, Counters>>,
    /// Woken when events become available so waiting fetches can re-check.
    arrivals: Notify,
    totals: Totals,
}

/// Where the answer to a request goes.
enum Reply {
    Ids(oneshot::Sender<Result<Vec<String>>>),
    Count(oneshot::Sender<Result<usize>>),
    Unit(oneshot::Sender<Result<()>>),
    Nobody,
}

/// The answer to a request, held until its transaction commits.
enum Answer {
    Ids(Vec<String>),
    Count(usize),
    Unit,
    Refused(QueueError),
}

impl Reply {
    fn fail(self, error: QueueError) {
        match self {
            Reply::Ids(tx) => drop(tx.send(Err(error))),
            Reply::Count(tx) => drop(tx.send(Err(error))),
            Reply::Unit(tx) => drop(tx.send(Err(error))),
            Reply::Nobody => {}
        }
    }

    fn send(self, answer: Answer) {
        match (self, answer) {
            (reply, Answer::Refused(error)) => reply.fail(error),
            (Reply::Ids(tx), Answer::Ids(ids)) => drop(tx.send(Ok(ids))),
            (Reply::Count(tx), Answer::Count(n)) => drop(tx.send(Ok(n))),
            (Reply::Unit(tx), _) => drop(tx.send(Ok(()))),
            (Reply::Nobody, _) => {}
            (reply, _) => reply.fail(QueueError::storage("internal error: mismatched reply")),
        }
    }
}

/// A change for the writer thread to make.
enum Work {
    Enqueue(Vec<Event>),
    /// (namespace, event ID) pairs to delete.
    Ack(Vec<(String, String)>),
    /// `events` keys to move to the dead letters.
    DeadLetter(Vec<Vec<u8>>),
    /// Move dead letters of a namespace back to its queue; no IDs = all.
    DeadRequeue(String, Vec<String>),
    /// Delete dead letters of a namespace; no IDs = all.
    DeadPurge(String, Vec<String>),
    /// Delete everything older than the retention period.
    Expire,
    Sync,
}

impl Work {
    /// Whether the caller is promised that this is on disk when answered.
    fn needs_sync(&self, options: &QueueOptions) -> bool {
        match self {
            Work::Enqueue(_) => options.sync_publish,
            Work::Sync | Work::DeadRequeue(..) => true,
            Work::Ack(_) | Work::DeadLetter(_) | Work::DeadPurge(..) | Work::Expire => false,
        }
    }
}

type Op = (Work, Reply);

#[derive(Clone)]
pub struct EventQueue {
    inner: Arc<Inner>,
}

struct Inner {
    db: Arc<Database>,
    shared: Arc<Shared>,
    /// `None` only while being dropped.
    ops: Option<mpsc::Sender<Op>>,
    writer: Option<JoinHandle<()>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Closing the channel ends the writer; wait for it so the database
        // file is synced and closed by the time the queue is gone.
        self.ops.take();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

fn events_key(namespace: &str, seq: u64) -> Vec<u8> {
    let mut key = prefix(namespace);
    key.extend_from_slice(&seq.to_be_bytes());
    key
}

fn index_key(namespace: &str, event_id: &str) -> Vec<u8> {
    let mut key = prefix(namespace);
    key.extend_from_slice(event_id.as_bytes());
    key
}

/// Every key of `namespace` starts with this...
fn prefix(namespace: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(namespace.len() + 9);
    key.extend_from_slice(namespace.as_bytes());
    key.push(0);
    key
}

/// ...and sorts before this.
fn prefix_end(namespace: &str) -> Vec<u8> {
    let mut key = namespace.as_bytes().to_vec();
    key.push(1);
    key
}

/// The namespace a key belongs to.
fn namespace_of(key: &[u8]) -> &str {
    let end = key.iter().position(|b| *b == 0).unwrap_or(key.len());
    std::str::from_utf8(&key[..end]).unwrap_or("")
}

impl EventQueue {
    /// Open (or create) the queue stored in the file `path`.
    pub fn open(path: impl AsRef<Path>, options: impl Into<QueueOptions>) -> Result<Self> {
        let db = Database::create(path).map_err(QueueError::storage)?;
        Self::from_db(db, options.into())
    }

    /// An in-memory queue that vanishes when dropped. For tests and demos.
    pub fn temporary(options: impl Into<QueueOptions>) -> Result<Self> {
        let db = Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .map_err(QueueError::storage)?;
        Self::from_db(db, options.into())
    }

    fn from_db(db: Database, options: QueueOptions) -> Result<Self> {
        // Create the tables so that readers never find them missing, and
        // measure what is already stored.
        let mut counters: HashMap<String, Counters> = HashMap::new();
        let txn = db.begin_write().map_err(QueueError::storage)?;
        {
            let events = txn.open_table(EVENTS).map_err(QueueError::storage)?;
            for entry in events.iter().map_err(QueueError::storage)? {
                let (key, value) = entry.map_err(QueueError::storage)?;
                let counter = counters
                    .entry(namespace_of(key.value()).to_string())
                    .or_default();
                counter.events += 1;
                counter.bytes += value.value().len() as u64;
            }
            let dead = txn.open_table(DEAD).map_err(QueueError::storage)?;
            for entry in dead.iter().map_err(QueueError::storage)? {
                let (key, _) = entry.map_err(QueueError::storage)?;
                counters
                    .entry(namespace_of(key.value()).to_string())
                    .or_default()
                    .dead += 1;
            }
            txn.open_table(INDEX).map_err(QueueError::storage)?;
            txn.open_table(META).map_err(QueueError::storage)?;
        }
        txn.commit().map_err(QueueError::storage)?;

        let db = Arc::new(db);
        let shared = Arc::new(Shared {
            options,
            in_flight: Mutex::default(),
            counters: Mutex::new(counters),
            arrivals: Notify::new(),
            totals: Totals::default(),
        });
        let (ops, requests) = mpsc::channel();

        let writer = std::thread::Builder::new()
            .name("h3x-queue-writer".into())
            .spawn({
                let (db, shared) = (db.clone(), shared.clone());
                move || writer_loop(&db, &requests, &shared)
            })
            .map_err(QueueError::storage)?;

        Ok(Self {
            inner: Arc::new(Inner {
                db,
                shared,
                ops: Some(ops),
                writer: Some(writer),
            }),
        })
    }

    fn send(&self, work: Work, reply: Reply) -> Result<()> {
        self.inner
            .ops
            .as_ref()
            .ok_or(QueueError::Closed)?
            .send((work, reply))
            .map_err(|_| QueueError::Closed)
    }

    /// The options this queue was opened with.
    pub fn options(&self) -> &QueueOptions {
        &self.inner.shared.options
    }

    /// Store events and return their IDs, in order.
    ///
    /// An event with an empty ID is given a UUID. An event whose ID is already
    /// stored in its namespace is not stored again; its ID is still returned,
    /// so a publisher that retries gets the same answer both times.
    ///
    /// Returns once the events are committed (and, unless `sync_publish` is
    /// off, on disk). All the events of one call are stored together or not at
    /// all; `QueueError::Full` means a namespace limit refused them.
    pub async fn enqueue(&self, events: Vec<Event>) -> Result<Vec<String>> {
        let (reply, done) = oneshot::channel();
        self.send(Work::Enqueue(events), Reply::Ids(reply))?;
        done.await.map_err(|_| QueueError::Closed)?
    }

    /// Delete an acknowledged event. Returns whether it was present.
    pub async fn ack(&self, namespace: &str, event_id: &str) -> Result<bool> {
        let acks = vec![(namespace.to_string(), event_id.to_string())];
        Ok(self.ack_many(acks).await? == 1)
    }

    /// Delete acknowledged events, given as (namespace, event ID) pairs, in
    /// one transaction. Returns how many were present.
    pub async fn ack_many(&self, acks: Vec<(String, String)>) -> Result<usize> {
        self.counted(Work::Ack(acks)).await
    }

    /// Move dead letters of `namespace` back to the end of its queue, with
    /// their delivery counts reset. No IDs means all of them, up to 1000 per
    /// call. Returns how many were moved.
    pub async fn dead_requeue(&self, namespace: &str, event_ids: Vec<String>) -> Result<usize> {
        self.counted(Work::DeadRequeue(namespace.to_string(), event_ids))
            .await
    }

    /// Delete dead letters of `namespace`. No IDs means all of them, up to
    /// 1000 per call. Returns how many were deleted.
    pub async fn dead_purge(&self, namespace: &str, event_ids: Vec<String>) -> Result<usize> {
        self.counted(Work::DeadPurge(namespace.to_string(), event_ids))
            .await
    }

    async fn counted(&self, work: Work) -> Result<usize> {
        let (reply, done) = oneshot::channel();
        self.send(work, Reply::Count(reply))?;
        done.await.map_err(|_| QueueError::Closed)?
    }

    /// Wait until everything written so far, including deletions from acks,
    /// is on disk.
    pub async fn sync(&self) -> Result<()> {
        let (reply, done) = oneshot::channel();
        self.send(Work::Sync, Reply::Unit(reply))?;
        done.await.map_err(|_| QueueError::Closed)?
    }

    /// Delete everything older than the retention period now, rather than at
    /// the next periodic sweep. Does nothing if retention is off.
    pub async fn expire_now(&self) -> Result<()> {
        let (reply, done) = oneshot::channel();
        self.send(Work::Expire, Reply::Unit(reply))?;
        done.await.map_err(|_| QueueError::Closed)?
    }

    /// Take visible events for `namespaces`, oldest first within a namespace,
    /// and mark them in flight, delivered to `owner`, for the visibility
    /// timeout. Each returned event's `delivery` says which delivery this is.
    ///
    /// `limit` caps how many are returned (0 = no limit). `max_bytes` caps
    /// their encoded size as an EventsBatch; what does not fit stays queued.
    pub fn fetch(
        &self,
        owner: Owner,
        namespaces: &[String],
        limit: usize,
        max_bytes: usize,
    ) -> Vec<Event> {
        let mut events = Vec::new();
        if let Err(e) = self.fetch_into(&mut events, owner, namespaces, limit, max_bytes) {
            tracing::error!(error = %e, "queue read failed");
        }
        events
    }

    fn fetch_into(
        &self,
        events: &mut Vec<Event>,
        owner: Owner,
        namespaces: &[String],
        limit: usize,
        max_bytes: usize,
    ) -> Result<()> {
        let shared = &self.inner.shared;
        let max_deliveries = shared.options.max_deliveries;

        // The in-flight lock must be taken before the snapshot. The writer
        // commits a deletion first and clears the event's in-flight entry
        // second, under this lock. Holding it from before the snapshot means
        // that either the snapshot already lacks a deleted event, or its
        // entry is still here to say it was delivered. Taken the other way
        // round, an event acked in between would look like a fresh one and
        // be delivered a second time.
        let mut in_flight = shared.in_flight.lock().unwrap();
        let txn = self.inner.db.begin_read().map_err(QueueError::storage)?;
        let table = txn.open_table(EVENTS).map_err(QueueError::storage)?;

        let now = Instant::now();
        let mut exhausted: Vec<Vec<u8>> = Vec::new();
        let mut redelivered = 0u64;
        let mut used_bytes = 0usize;

        let result = (|| -> Result<()> {
            for namespace in namespaces {
                let (start, end) = (prefix(namespace), prefix_end(namespace));
                let range = table
                    .range::<&[u8]>(start.as_slice()..end.as_slice())
                    .map_err(QueueError::storage)?;

                for entry in range {
                    if limit != 0 && events.len() >= limit {
                        return Ok(());
                    }

                    let (key, value) = entry.map_err(QueueError::storage)?;
                    let (key, value) = (key.value(), value.value());

                    let deliveries = match in_flight.get_mut(key) {
                        Some(flight) if flight.until > now => continue,
                        Some(flight)
                            if max_deliveries != 0 && flight.deliveries >= max_deliveries =>
                        {
                            // Out of attempts: hide it while the writer moves
                            // it to the dead letters.
                            flight.until = now + DEAD_PENDING;
                            exhausted.push(key.to_vec());
                            continue;
                        }
                        Some(flight) => flight.deliveries,
                        None => 0,
                    };

                    let mut event = match Event::decode(value) {
                        Ok(event) => event,
                        Err(e) => {
                            tracing::error!(error = %e, namespace, "undecodable stored event; skipping");
                            continue;
                        }
                    };

                    let cost = value.len() + PER_EVENT_OVERHEAD;
                    if cost > max_bytes {
                        tracing::error!(
                            namespace,
                            event_id = %event.id,
                            bytes = cost,
                            "stored event exceeds the batch size budget; skipping"
                        );
                        continue;
                    }
                    if used_bytes + cost > max_bytes {
                        return Ok(());
                    }

                    used_bytes += cost;
                    event.delivery = deliveries + 1;
                    if deliveries > 0 {
                        redelivered += 1;
                    }
                    in_flight.insert(
                        key.to_vec(),
                        InFlight {
                            owner,
                            until: now + shared.options.visibility,
                            deliveries: deliveries + 1,
                        },
                    );
                    events.push(event);
                }
            }
            Ok(())
        })();
        drop(in_flight);

        shared
            .totals
            .delivered
            .fetch_add(events.len() as u64, Ordering::Relaxed);
        shared
            .totals
            .redelivered
            .fetch_add(redelivered, Ordering::Relaxed);
        if !exhausted.is_empty() {
            let _ = self.send(Work::DeadLetter(exhausted), Reply::Nobody);
        }
        result
    }

    /// Like `fetch`, but if nothing is visible, wait up to `wait` for something
    /// to arrive (or for an in-flight event to time out) before returning empty.
    pub async fn fetch_wait(
        &self,
        owner: Owner,
        namespaces: &[String],
        limit: usize,
        max_bytes: usize,
        wait: Duration,
    ) -> Vec<Event> {
        let deadline = tokio::time::Instant::now() + wait;

        loop {
            // Register for wake-ups before checking, so an enqueue that lands
            // between the check and the await is not missed.
            let arrival = self.inner.shared.arrivals.notified();
            tokio::pin!(arrival);
            arrival.as_mut().enable();

            let events = self.fetch(owner, namespaces, limit, max_bytes);
            let now = tokio::time::Instant::now();
            if !events.is_empty() || now >= deadline {
                return events;
            }

            let slice = (deadline - now).min(WAIT_SLICE);
            let _ = tokio::time::timeout(slice, arrival).await;
        }
    }

    /// Undo a delivery that never reached its consumer, e.g. because the
    /// reply carrying it could not be sent: the events are visible again
    /// right away and the delivery is not counted against them.
    pub fn release(&self, events: &[Event]) {
        let Ok(keys) = self.event_keys(events) else {
            return;
        };
        let shared = &self.inner.shared;
        let now = Instant::now();
        let mut released = 0;
        {
            let mut in_flight = shared.in_flight.lock().unwrap();
            for key in &keys {
                let Some(flight) = in_flight.get_mut(key) else {
                    continue;
                };
                if flight.until <= now {
                    continue;
                }
                released += 1;
                flight.deliveries = flight.deliveries.saturating_sub(1);
                flight.until = now;
                if flight.deliveries == 0 {
                    in_flight.remove(key);
                }
            }
        }
        if released > 0 {
            shared.arrivals.notify_waiters();
        }
    }

    /// The `events` keys of these events, for those still stored.
    fn event_keys(&self, events: &[Event]) -> Result<Vec<Vec<u8>>> {
        let txn = self.inner.db.begin_read().map_err(QueueError::storage)?;
        let index = txn.open_table(INDEX).map_err(QueueError::storage)?;
        let mut keys = Vec::with_capacity(events.len());
        for event in events {
            let id_key = index_key(&event.namespace, &event.id);
            if let Some(seq) = index.get(id_key.as_slice()).map_err(QueueError::storage)? {
                keys.push(events_key(&event.namespace, seq.value()));
            }
        }
        Ok(keys)
    }

    /// Make everything delivered to `owner` and not yet acked visible again
    /// right away. Returns how many events were released. The deliveries
    /// still count against each event's `max_deliveries`.
    pub fn release_owner(&self, owner: Owner) -> usize {
        let shared = &self.inner.shared;
        let max_deliveries = shared.options.max_deliveries;
        let now = Instant::now();
        let mut released = 0;
        let mut exhausted: Vec<Vec<u8>> = Vec::new();
        {
            let mut in_flight = shared.in_flight.lock().unwrap();
            for (key, flight) in in_flight.iter_mut() {
                if flight.owner != owner || flight.until <= now {
                    continue;
                }
                released += 1;
                if max_deliveries != 0 && flight.deliveries >= max_deliveries {
                    // That was its last attempt: set it aside now rather
                    // than when the next fetch comes across it.
                    flight.until = now + DEAD_PENDING;
                    exhausted.push(key.clone());
                } else {
                    flight.until = now;
                }
            }
        }
        if !exhausted.is_empty() {
            let _ = self.send(Work::DeadLetter(exhausted), Reply::Nobody);
        }
        if released > 0 {
            shared.arrivals.notify_waiters();
        }
        released
    }

    /// Dead letters of `namespace`, oldest first, without removing them.
    /// `limit` caps how many (0 = no limit) and `max_bytes` their total size.
    pub fn dead_letters(&self, namespace: &str, limit: usize, max_bytes: usize) -> Vec<Event> {
        let read = || -> Result<Vec<Event>> {
            let txn = self.inner.db.begin_read().map_err(QueueError::storage)?;
            let table = txn.open_table(DEAD).map_err(QueueError::storage)?;
            let (start, end) = (prefix(namespace), prefix_end(namespace));
            let range = table
                .range::<&[u8]>(start.as_slice()..end.as_slice())
                .map_err(QueueError::storage)?;

            let mut events = Vec::new();
            let mut used_bytes = 0;
            for entry in range {
                if limit != 0 && events.len() >= limit {
                    break;
                }
                let (_, value) = entry.map_err(QueueError::storage)?;
                let cost = value.value().len() + PER_EVENT_OVERHEAD;
                if !events.is_empty() && used_bytes + cost > max_bytes {
                    break;
                }
                if let Ok(event) = Event::decode(value.value()) {
                    used_bytes += cost;
                    events.push(event);
                }
            }
            Ok(events)
        };
        read().unwrap_or_else(|e| {
            tracing::error!(error = %e, "queue read failed");
            Vec::new()
        })
    }

    /// Sizes of each of `namespaces`.
    pub fn stats(&self, namespaces: &[String]) -> Vec<NamespaceStats> {
        let all: HashMap<String, NamespaceStats> = self
            .stats_all()
            .into_iter()
            .map(|stats| (stats.namespace.clone(), stats))
            .collect();
        namespaces
            .iter()
            .map(|namespace| {
                all.get(namespace)
                    .cloned()
                    .unwrap_or_else(|| NamespaceStats {
                        namespace: namespace.clone(),
                        ..Default::default()
                    })
            })
            .collect()
    }

    /// Sizes of every namespace that holds anything, sorted by name.
    pub fn stats_all(&self) -> Vec<NamespaceStats> {
        let shared = &self.inner.shared;
        let mut all: HashMap<String, NamespaceStats> = shared
            .counters
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, c)| c.events > 0 || c.dead > 0)
            .map(|(namespace, c)| {
                let stats = NamespaceStats {
                    namespace: namespace.clone(),
                    queued: c.events,
                    in_flight: 0,
                    dead: c.dead,
                    bytes: c.bytes,
                };
                (namespace.clone(), stats)
            })
            .collect();

        let now = Instant::now();
        for (key, flight) in shared.in_flight.lock().unwrap().iter() {
            if flight.until > now
                && let Some(stats) = all.get_mut(namespace_of(key))
            {
                stats.in_flight += 1;
            }
        }

        let mut all: Vec<NamespaceStats> = all.into_values().collect();
        all.sort_by(|a, b| a.namespace.cmp(&b.namespace));
        all
    }

    /// Counts since the queue was opened.
    pub fn totals(&self) -> QueueTotals {
        let t = &self.inner.shared.totals;
        QueueTotals {
            published: t.published.load(Ordering::Relaxed),
            delivered: t.delivered.load(Ordering::Relaxed),
            redelivered: t.redelivered.load(Ordering::Relaxed),
            acked: t.acked.load(Ordering::Relaxed),
            dead_lettered: t.dead_lettered.load(Ordering::Relaxed),
            expired: t.expired.load(Ordering::Relaxed),
            rejected_full: t.rejected_full.load(Ordering::Relaxed),
        }
    }

    /// Total number of queued events across all namespaces (dead letters not
    /// included).
    pub fn len(&self) -> usize {
        let counters = self.inner.shared.counters.lock().unwrap();
        counters.values().map(|c| c.events).sum::<u64>() as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The writer thread: runs until every `EventQueue` handle is dropped.
fn writer_loop(db: &Database, requests: &mpsc::Receiver<Op>, shared: &Shared) {
    let sweep_every = shared.options.sweep_interval();
    let mut next_sweep = sweep_every.map(|every| Instant::now() + every);
    // When the oldest committed-but-unsynced change must reach the disk.
    let mut flush_by: Option<Instant> = None;

    loop {
        // Sleep until there is a request, or a sweep or flush is due.
        let wake = [next_sweep, flush_by].into_iter().flatten().min();
        let first = match wake {
            None => match requests.recv() {
                Ok(op) => Some(op),
                Err(_) => break,
            },
            Some(at) => match requests.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(op) => Some(op),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
        };

        // Group commit: take everything that queued up while the previous
        // commit was on its way to disk.
        let mut ops: Vec<Op> = first.into_iter().collect();
        while !ops.is_empty() && ops.len() < MAX_OPS_PER_COMMIT {
            match requests.try_recv() {
                Ok(op) => ops.push(op),
                Err(_) => break,
            }
        }

        let now = Instant::now();
        if let (Some(at), Some(every)) = (next_sweep, sweep_every)
            && now >= at
        {
            ops.push((Work::Expire, Reply::Nobody));
            next_sweep = Some(now + every);
        }
        let flush_due = flush_by.is_some_and(|by| now >= by);
        if ops.is_empty() && !flush_due {
            continue;
        }

        let sync = flush_due || ops.iter().any(|(work, _)| work.needs_sync(&shared.options));
        match commit(db, ops, shared, sync) {
            Ok((done, effects)) => {
                flush_by = if sync {
                    None
                } else {
                    flush_by.or(Some(now + FLUSH_INTERVAL))
                };
                effects.apply(shared);
                for (reply, answer) in done {
                    reply.send(answer);
                }
            }
            Err((error, replies)) => {
                tracing::error!(%error, "queue commit failed");
                for reply in replies {
                    reply.fail(error.clone());
                }
            }
        }
    }

    // Leave nothing unsynced behind.
    if flush_by.is_some()
        && let Err((error, _)) = commit(db, Vec::new(), shared, true)
    {
        tracing::error!(%error, "final queue flush failed");
    }
}

/// What a committed transaction changed outside the database.
#[derive(Default)]
struct Effects {
    /// Per-namespace change in (events, bytes, dead letters).
    deltas: HashMap<String, (i64, i64, i64)>,
    /// `events` keys that no longer exist.
    gone: Vec<Vec<u8>>,
    arrived: bool,
    published: u64,
    acked: u64,
    dead_lettered: u64,
    expired: u64,
    rejected_full: u64,
}

impl Effects {
    fn delta(&mut self, namespace: &str) -> &mut (i64, i64, i64) {
        if !self.deltas.contains_key(namespace) {
            self.deltas.insert(namespace.to_string(), (0, 0, 0));
        }
        self.deltas.get_mut(namespace).expect("just inserted")
    }

    fn apply(self, shared: &Shared) {
        {
            let mut counters = shared.counters.lock().unwrap();
            for (namespace, (events, bytes, dead)) in self.deltas {
                let c = counters.entry(namespace).or_default();
                c.events = c.events.saturating_add_signed(events);
                c.bytes = c.bytes.saturating_add_signed(bytes);
                c.dead = c.dead.saturating_add_signed(dead);
            }
        }
        if !self.gone.is_empty() {
            let mut in_flight = shared.in_flight.lock().unwrap();
            for key in &self.gone {
                in_flight.remove(key);
            }
        }
        let t = &shared.totals;
        t.published.fetch_add(self.published, Ordering::Relaxed);
        t.acked.fetch_add(self.acked, Ordering::Relaxed);
        t.dead_lettered
            .fetch_add(self.dead_lettered, Ordering::Relaxed);
        t.expired.fetch_add(self.expired, Ordering::Relaxed);
        t.rejected_full
            .fetch_add(self.rejected_full, Ordering::Relaxed);
        if self.arrived {
            shared.arrivals.notify_waiters();
        }
    }
}

type Committed = (Vec<(Reply, Answer)>, Effects);

/// Apply `ops` in one transaction. On failure nothing is applied, and every
/// reply is handed back so its requester can be told.
fn commit(
    db: &Database,
    ops: Vec<Op>,
    shared: &Shared,
    sync: bool,
) -> std::result::Result<Committed, (QueueError, Vec<Reply>)> {
    let mut done: Vec<(Reply, Answer)> = Vec::with_capacity(ops.len());
    let mut effects = Effects::default();
    let mut pending = ops.into_iter();

    let result = (|| -> Result<()> {
        let mut txn = db.begin_write().map_err(QueueError::storage)?;
        txn.set_durability(if sync {
            Durability::Immediate
        } else {
            Durability::None
        });

        {
            let mut tables = Tables {
                events: txn.open_table(EVENTS).map_err(QueueError::storage)?,
                index: txn.open_table(INDEX).map_err(QueueError::storage)?,
                dead: txn.open_table(DEAD).map_err(QueueError::storage)?,
                next_seq: 0,
            };
            let mut meta = txn.open_table(META).map_err(QueueError::storage)?;
            tables.next_seq = meta
                .get(NEXT_SEQ)
                .map_err(QueueError::storage)?
                .map(|v| v.value())
                .unwrap_or(0);
            let first_seq = tables.next_seq;

            for (work, reply) in pending.by_ref() {
                // Keep the reply reachable if a storage call fails below.
                done.push((reply, Answer::Unit));
                let answer = tables.apply(work, shared, &mut effects)?;
                if let Some(last) = done.last_mut() {
                    last.1 = answer;
                }
            }

            if tables.next_seq != first_seq {
                meta.insert(NEXT_SEQ, tables.next_seq)
                    .map_err(QueueError::storage)?;
            }
        }

        txn.commit().map_err(QueueError::storage)
    })();

    match result {
        Ok(()) => Ok((done, effects)),
        Err(error) => {
            let replies = done
                .into_iter()
                .map(|(reply, _)| reply)
                .chain(pending.map(|(_, reply)| reply))
                .collect();
            Err((error, replies))
        }
    }
}

/// The tables of one write transaction.
struct Tables<'txn> {
    events: Table<'txn, &'static [u8], &'static [u8]>,
    index: Table<'txn, &'static [u8], u64>,
    dead: Table<'txn, &'static [u8], &'static [u8]>,
    next_seq: u64,
}

impl Tables<'_> {
    fn apply(&mut self, work: Work, shared: &Shared, effects: &mut Effects) -> Result<Answer> {
        match work {
            Work::Enqueue(events) => self.enqueue(events, shared, effects),
            Work::Ack(acks) => self.ack(acks, effects).map(Answer::Count),
            Work::DeadLetter(keys) => self.dead_letter(keys, effects).map(|_| Answer::Unit),
            Work::DeadRequeue(namespace, ids) => self
                .dead_requeue(&namespace, ids, effects)
                .map(Answer::Count),
            Work::DeadPurge(namespace, ids) => {
                self.dead_purge(&namespace, ids, effects).map(Answer::Count)
            }
            Work::Expire => self.expire(shared, effects).map(|_| Answer::Unit),
            Work::Sync => Ok(Answer::Unit),
        }
    }

    fn enqueue(
        &mut self,
        batch: Vec<Event>,
        shared: &Shared,
        effects: &mut Effects,
    ) -> Result<Answer> {
        if let Some(full) = over_limit(&batch, shared, effects) {
            effects.rejected_full += batch.len() as u64;
            return Ok(Answer::Refused(full));
        }

        let received_ms = now_ms();
        let mut ids = Vec::with_capacity(batch.len());
        for mut event in batch {
            if event.id.is_empty() {
                event.id = new_event_id();
            }
            let id_key = index_key(&event.namespace, &event.id);
            let duplicate = self
                .index
                .get(id_key.as_slice())
                .map_err(QueueError::storage)?
                .is_some();
            if !duplicate {
                event.received_ms = received_ms;
                event.delivery = 0;
                let bytes = event.encode_to_vec();
                let key = events_key(&event.namespace, self.next_seq);
                self.events
                    .insert(key.as_slice(), bytes.as_slice())
                    .map_err(QueueError::storage)?;
                self.index
                    .insert(id_key.as_slice(), self.next_seq)
                    .map_err(QueueError::storage)?;
                self.next_seq += 1;

                let delta = effects.delta(&event.namespace);
                delta.0 += 1;
                delta.1 += bytes.len() as i64;
                effects.published += 1;
                effects.arrived = true;
            }
            ids.push(event.id);
        }
        Ok(Answer::Ids(ids))
    }

    fn ack(&mut self, acks: Vec<(String, String)>, effects: &mut Effects) -> Result<usize> {
        let mut found = 0;
        for (namespace, event_id) in acks {
            let id_key = index_key(&namespace, &event_id);
            let seq = self
                .index
                .remove(id_key.as_slice())
                .map_err(QueueError::storage)?
                .map(|v| v.value());
            let Some(seq) = seq else { continue };

            let key = events_key(&namespace, seq);
            let size = self
                .events
                .remove(key.as_slice())
                .map_err(QueueError::storage)?
                .map(|v| v.value().len());
            let delta = effects.delta(&namespace);
            delta.0 -= 1;
            delta.1 -= size.unwrap_or(0) as i64;
            effects.gone.push(key);
            effects.acked += 1;
            found += 1;
        }
        Ok(found)
    }

    /// Remove one event from the queue, returning its encoded bytes.
    fn take_event(&mut self, key: &[u8], effects: &mut Effects) -> Result<Option<Vec<u8>>> {
        let bytes = self
            .events
            .remove(key)
            .map_err(QueueError::storage)?
            .map(|v| v.value().to_vec());
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let namespace = namespace_of(key);
        if let Ok(event) = Event::decode(bytes.as_slice()) {
            self.index
                .remove(index_key(namespace, &event.id).as_slice())
                .map_err(QueueError::storage)?;
        }
        let delta = effects.delta(namespace);
        delta.0 -= 1;
        delta.1 -= bytes.len() as i64;
        effects.gone.push(key.to_vec());
        Ok(Some(bytes))
    }

    fn dead_letter(&mut self, keys: Vec<Vec<u8>>, effects: &mut Effects) -> Result<()> {
        for key in keys {
            let Some(bytes) = self.take_event(&key, effects)? else {
                continue;
            };
            self.dead
                .insert(key.as_slice(), bytes.as_slice())
                .map_err(QueueError::storage)?;
            effects.delta(namespace_of(&key)).2 += 1;
            effects.dead_lettered += 1;
            tracing::warn!(
                namespace = namespace_of(&key),
                "event exhausted its deliveries and was moved to the dead letters"
            );
        }
        Ok(())
    }

    /// Dead letters of `namespace` chosen by `ids` (none = all), up to the
    /// per-request cap, as (key, decoded event).
    fn chosen_dead(&self, namespace: &str, ids: Vec<String>) -> Result<Vec<(Vec<u8>, Event)>> {
        let ids: HashSet<String> = ids.into_iter().collect();
        let (start, end) = (prefix(namespace), prefix_end(namespace));
        let range = self
            .dead
            .range::<&[u8]>(start.as_slice()..end.as_slice())
            .map_err(QueueError::storage)?;

        let mut chosen = Vec::new();
        for entry in range {
            if chosen.len() >= MAX_MOVED_PER_OP {
                break;
            }
            let (key, value) = entry.map_err(QueueError::storage)?;
            let Ok(event) = Event::decode(value.value()) else {
                continue;
            };
            if ids.is_empty() || ids.contains(&event.id) {
                chosen.push((key.value().to_vec(), event));
            }
        }
        Ok(chosen)
    }

    fn dead_requeue(
        &mut self,
        namespace: &str,
        ids: Vec<String>,
        effects: &mut Effects,
    ) -> Result<usize> {
        let received_ms = now_ms();
        let mut moved = 0;
        for (dead_key, mut event) in self.chosen_dead(namespace, ids)? {
            let id_key = index_key(namespace, &event.id);
            let republished = self
                .index
                .get(id_key.as_slice())
                .map_err(QueueError::storage)?
                .is_some();
            self.dead
                .remove(dead_key.as_slice())
                .map_err(QueueError::storage)?;
            effects.delta(namespace).2 -= 1;
            if republished {
                // The same ID was published again meanwhile; that copy stands.
                continue;
            }

            event.received_ms = received_ms;
            let bytes = event.encode_to_vec();
            let key = events_key(namespace, self.next_seq);
            self.events
                .insert(key.as_slice(), bytes.as_slice())
                .map_err(QueueError::storage)?;
            self.index
                .insert(id_key.as_slice(), self.next_seq)
                .map_err(QueueError::storage)?;
            self.next_seq += 1;

            let delta = effects.delta(namespace);
            delta.0 += 1;
            delta.1 += bytes.len() as i64;
            effects.arrived = true;
            moved += 1;
        }
        Ok(moved)
    }

    fn dead_purge(
        &mut self,
        namespace: &str,
        ids: Vec<String>,
        effects: &mut Effects,
    ) -> Result<usize> {
        let chosen = self.chosen_dead(namespace, ids)?;
        for (key, _) in &chosen {
            self.dead
                .remove(key.as_slice())
                .map_err(QueueError::storage)?;
        }
        effects.delta(namespace).2 -= chosen.len() as i64;
        Ok(chosen.len())
    }

    /// Delete queued events and dead letters older than the retention period.
    fn expire(&mut self, shared: &Shared, effects: &mut Effects) -> Result<()> {
        let retention = shared.options.retention;
        if retention.is_zero() {
            return Ok(());
        }
        let cutoff = now_ms().saturating_sub(retention.as_millis() as u64);
        let namespaces: Vec<String> = shared.counters.lock().unwrap().keys().cloned().collect();

        let mut budget = MAX_MOVED_PER_OP;
        for namespace in &namespaces {
            for key in expired_keys(&self.events, namespace, cutoff, &mut budget)? {
                self.take_event(&key, effects)?;
                effects.expired += 1;
            }
            for key in expired_keys(&self.dead, namespace, cutoff, &mut budget)? {
                self.dead
                    .remove(key.as_slice())
                    .map_err(QueueError::storage)?;
                effects.delta(namespace).2 -= 1;
                effects.expired += 1;
            }
        }
        if effects.expired > 0 {
            tracing::info!(
                count = effects.expired,
                "deleted events older than the retention period"
            );
        }
        Ok(())
    }
}

/// Keys in `namespace` whose events were received before `cutoff`. Events are
/// stored in arrival order, so the scan stops at the first one that is newer.
fn expired_keys(
    table: &Table<'_, &'static [u8], &'static [u8]>,
    namespace: &str,
    cutoff: u64,
    budget: &mut usize,
) -> Result<Vec<Vec<u8>>> {
    let (start, end) = (prefix(namespace), prefix_end(namespace));
    let range = table
        .range::<&[u8]>(start.as_slice()..end.as_slice())
        .map_err(QueueError::storage)?;

    let mut keys = Vec::new();
    for entry in range {
        if *budget == 0 {
            break;
        }
        let (key, value) = entry.map_err(QueueError::storage)?;
        let Ok(event) = Event::decode(value.value()) else {
            continue;
        };
        if event.received_ms == 0 {
            continue; // stored before receive times were recorded
        }
        if event.received_ms >= cutoff {
            break;
        }
        keys.push(key.value().to_vec());
        *budget -= 1;
    }
    Ok(keys)
}

/// Whether storing `batch` would take a namespace over a configured limit,
/// counting what earlier requests in the same transaction already added.
fn over_limit(batch: &[Event], shared: &Shared, effects: &Effects) -> Option<QueueError> {
    let (max_events, max_bytes) = (
        shared.options.max_namespace_events,
        shared.options.max_namespace_bytes,
    );
    if max_events == 0 && max_bytes == 0 {
        return None;
    }

    let mut adding: HashMap<&str, (u64, u64)> = HashMap::new();
    for event in batch {
        let entry = adding.entry(event.namespace.as_str()).or_default();
        entry.0 += 1;
        entry.1 += event.encoded_len() as u64;
    }

    let counters = shared.counters.lock().unwrap();
    for (namespace, (events, bytes)) in adding {
        let stored = counters.get(namespace).copied().unwrap_or_default();
        let (d_events, d_bytes, _) = effects.deltas.get(namespace).copied().unwrap_or_default();
        let have_events = stored.events.saturating_add_signed(d_events);
        let have_bytes = stored.bytes.saturating_add_signed(d_bytes);

        if max_events != 0 && have_events + events > max_events {
            return Some(QueueError::Full {
                namespace: namespace.to_string(),
                reason: format!("it holds {have_events} events and the limit is {max_events}"),
            });
        }
        if max_bytes != 0 && have_bytes + bytes > max_bytes {
            return Some(QueueError::Full {
                namespace: namespace.to_string(),
                reason: format!("it holds {have_bytes} bytes and the limit is {max_bytes}"),
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    const NO_LIMIT: usize = usize::MAX;
    const ME: Owner = 1;
    const OTHER: Owner = 2;

    fn queue() -> EventQueue {
        EventQueue::temporary(Duration::from_secs(30)).unwrap()
    }

    fn options() -> QueueOptions {
        QueueOptions::from(Duration::from_secs(30))
    }

    fn event(namespace: &str, id: &str) -> Event {
        Event {
            id: id.into(),
            namespace: namespace.into(),
            r#type: "Error".into(),
            message: "test".into(),
            ..Default::default()
        }
    }

    fn ns(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn ids(events: &[Event]) -> Vec<&str> {
        events.iter().map(|e| e.id.as_str()).collect()
    }

    fn temp_file(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("h3x-queue-{label}-{}.redb", Uuid::new_v4()))
    }

    #[tokio::test]
    async fn events_come_back_in_arrival_order_not_id_order() {
        let q = queue();
        for id in ["zebra", "apple", "mango", "banana"] {
            q.enqueue(vec![event("ns", id)]).await.unwrap();
        }
        assert_eq!(
            ids(&q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT)),
            ["zebra", "apple", "mango", "banana"]
        );
    }

    #[tokio::test]
    async fn fetched_events_are_hidden_until_acked_or_released() {
        let q = queue();
        q.enqueue(vec![event("ns", "a"), event("ns", "b")])
            .await
            .unwrap();

        let first = q.fetch(ME, &ns(&["ns"]), 1, NO_LIMIT);
        assert_eq!(ids(&first), ["a"]);
        // A second consumer gets the next one, not the same one.
        assert_eq!(ids(&q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT)), ["b"]);
        assert!(q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT).is_empty());

        q.release(&first);
        assert_eq!(ids(&q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT)), ["a"]);

        assert!(q.ack("ns", "a").await.unwrap());
        assert!(q.ack("ns", "b").await.unwrap());
        assert!(!q.ack("ns", "a").await.unwrap());
        assert!(q.is_empty());
    }

    #[tokio::test]
    async fn ack_many_deletes_what_exists_and_counts_it() {
        let q = queue();
        q.enqueue(vec![
            event("ns", "a"),
            event("ns", "b"),
            event("other", "c"),
        ])
        .await
        .unwrap();
        q.fetch(ME, &ns(&["ns", "other"]), 0, NO_LIMIT);

        let pair = |ns: &str, id: &str| (ns.to_string(), id.to_string());
        let deleted = q
            .ack_many(vec![
                pair("ns", "a"),
                pair("other", "c"),
                pair("ns", "missing"),
                pair("ns", "a"),
            ])
            .await
            .unwrap();
        assert_eq!(deleted, 2);
        assert_eq!(q.len(), 1);
        assert_eq!(q.stats(&ns(&["ns"]))[0].in_flight, 1);
    }

    #[tokio::test]
    async fn releasing_an_owner_frees_only_its_deliveries() {
        let q = queue();
        q.enqueue(vec![event("ns", "a"), event("ns", "b"), event("ns", "c")])
            .await
            .unwrap();

        assert_eq!(ids(&q.fetch(ME, &ns(&["ns"]), 2, NO_LIMIT)), ["a", "b"]);
        assert_eq!(ids(&q.fetch(OTHER, &ns(&["ns"]), 0, NO_LIMIT)), ["c"]);
        assert!(q.ack("ns", "a").await.unwrap());

        // ME goes away with "b" unacked: it is visible again, "c" is not.
        assert_eq!(q.release_owner(ME), 1);
        assert_eq!(ids(&q.fetch(OTHER, &ns(&["ns"]), 0, NO_LIMIT)), ["b"]);
        assert_eq!(q.release_owner(ME), 0);
    }

    #[tokio::test]
    async fn unacked_events_are_redelivered_after_the_visibility_timeout() {
        let q = EventQueue::temporary(Duration::from_millis(40)).unwrap();
        q.enqueue(vec![event("ns", "a")]).await.unwrap();

        let first = q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT);
        assert_eq!(first[0].delivery, 1);
        assert!(q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT).is_empty());
        tokio::time::sleep(Duration::from_millis(60)).await;
        let again = q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT);
        assert_eq!(ids(&again), ["a"]);
        assert_eq!(again[0].delivery, 2);

        let totals = q.totals();
        assert_eq!((totals.delivered, totals.redelivered), (2, 1));
    }

    #[tokio::test]
    async fn an_event_out_of_deliveries_becomes_a_dead_letter() {
        let q = EventQueue::temporary(QueueOptions {
            max_deliveries: 2,
            ..options()
        })
        .unwrap();
        q.enqueue(vec![event("ns", "poison"), event("ns", "fine")])
            .await
            .unwrap();

        // Two deliveries that end without an ack...
        for delivery in 1..=2 {
            let got = q.fetch(ME, &ns(&["ns"]), 1, NO_LIMIT);
            assert_eq!((ids(&got), got[0].delivery), (vec!["poison"], delivery));
            assert_eq!(q.release_owner(ME), 1);
        }
        // ...and the third fetch passes it over for the next event.
        assert_eq!(ids(&q.fetch(ME, &ns(&["ns"]), 1, NO_LIMIT)), ["fine"]);
        q.sync().await.unwrap();

        let stats = &q.stats(&ns(&["ns"]))[0];
        assert_eq!((stats.queued, stats.dead), (1, 1));
        assert_eq!(ids(&q.dead_letters("ns", 0, NO_LIMIT)), ["poison"]);
        assert_eq!(q.totals().dead_lettered, 1);
        // It is gone from the queue, so its ID can no longer be acked.
        assert!(!q.ack("ns", "poison").await.unwrap());
    }

    #[tokio::test]
    async fn a_delivery_that_never_reached_the_consumer_is_not_counted() {
        let q = EventQueue::temporary(QueueOptions {
            max_deliveries: 1,
            ..options()
        })
        .unwrap();
        q.enqueue(vec![event("ns", "a")]).await.unwrap();

        for _ in 0..5 {
            let got = q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT);
            assert_eq!(got[0].delivery, 1);
            q.release(&got);
        }
        q.sync().await.unwrap();
        assert!(q.dead_letters("ns", 0, NO_LIMIT).is_empty());
    }

    #[tokio::test]
    async fn dead_letters_can_be_requeued_or_purged() {
        let q = EventQueue::temporary(QueueOptions {
            max_deliveries: 1,
            ..options()
        })
        .unwrap();
        q.enqueue(vec![event("ns", "a"), event("ns", "b"), event("ns", "c")])
            .await
            .unwrap();
        q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT);
        q.release_owner(ME);
        assert!(q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT).is_empty());
        q.sync().await.unwrap();
        assert_eq!(ids(&q.dead_letters("ns", 0, NO_LIMIT)), ["a", "b", "c"]);
        assert_eq!(ids(&q.dead_letters("ns", 2, NO_LIMIT)), ["a", "b"]);

        // Requeue one by ID: it is delivered again, as a first delivery.
        assert_eq!(
            q.dead_requeue("ns", vec!["b".into(), "nope".into()])
                .await
                .unwrap(),
            1
        );
        let got = q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT);
        assert_eq!((ids(&got), got[0].delivery), (vec!["b"], 1));
        assert!(q.ack("ns", "b").await.unwrap());

        assert_eq!(q.dead_purge("ns", vec!["a".into()]).await.unwrap(), 1);
        assert_eq!(ids(&q.dead_letters("ns", 0, NO_LIMIT)), ["c"]);
        // No IDs means all that remain.
        assert_eq!(q.dead_requeue("ns", vec![]).await.unwrap(), 1);
        assert!(q.dead_letters("ns", 0, NO_LIMIT).is_empty());
        assert_eq!(q.dead_purge("ns", vec![]).await.unwrap(), 0);

        let stats = &q.stats(&ns(&["ns"]))[0];
        assert_eq!((stats.queued, stats.dead), (1, 0));
    }

    #[tokio::test]
    async fn a_full_namespace_refuses_publishes_until_it_drains() {
        let q = EventQueue::temporary(QueueOptions {
            max_namespace_events: 3,
            ..options()
        })
        .unwrap();
        q.enqueue(vec![event("ns", "a"), event("ns", "b")])
            .await
            .unwrap();

        // A batch that would overflow is refused whole.
        let refused = q.enqueue(vec![event("ns", "c"), event("ns", "d")]).await;
        assert!(
            matches!(refused, Err(QueueError::Full { ref namespace, .. }) if namespace == "ns")
        );
        assert_eq!(q.len(), 2);
        assert_eq!(q.totals().rejected_full, 2);

        // Other namespaces are unaffected, and one more still fits here.
        q.enqueue(vec![event("other", "x")]).await.unwrap();
        q.enqueue(vec![event("ns", "c")]).await.unwrap();
        assert!(q.enqueue(vec![event("ns", "d")]).await.is_err());

        assert!(q.ack("ns", "a").await.unwrap());
        q.enqueue(vec![event("ns", "d")]).await.unwrap();
    }

    #[tokio::test]
    async fn the_byte_limit_counts_stored_bytes() {
        let size = {
            let mut e = event("ns", "a");
            e.data = vec![0; 1000];
            e.encoded_len() as u64
        };
        let q = EventQueue::temporary(QueueOptions {
            max_namespace_bytes: size * 2 + 100,
            ..options()
        })
        .unwrap();

        for id in ["a", "b"] {
            let mut e = event("ns", id);
            e.data = vec![0; 1000];
            q.enqueue(vec![e]).await.unwrap();
        }
        let mut third = event("ns", "c");
        third.data = vec![0; 1000];
        assert!(matches!(
            q.enqueue(vec![third]).await,
            Err(QueueError::Full { .. })
        ));
        assert!(q.stats(&ns(&["ns"]))[0].bytes >= size * 2);
    }

    #[tokio::test]
    async fn events_older_than_the_retention_period_are_deleted() {
        let q = EventQueue::temporary(QueueOptions {
            retention: Duration::from_millis(300),
            max_deliveries: 1,
            ..options()
        })
        .unwrap();
        q.enqueue(vec![event("ns", "old"), event("ns", "old-dead")])
            .await
            .unwrap();
        // Turn one of them into a dead letter.
        q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT);
        q.ack("ns", "old").await.unwrap();
        q.enqueue(vec![event("ns", "old")]).await.unwrap();
        q.release_owner(ME);
        q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT);
        q.release_owner(ME);
        q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT);
        q.sync().await.unwrap();
        assert!(!q.dead_letters("ns", 0, NO_LIMIT).is_empty());

        tokio::time::sleep(Duration::from_millis(350)).await;
        q.enqueue(vec![event("ns", "new")]).await.unwrap();
        // The periodic sweep runs by itself; asking for one makes the test
        // independent of its timing.
        q.expire_now().await.unwrap();

        assert_eq!(ids(&q.fetch(OTHER, &ns(&["ns"]), 0, NO_LIMIT)), ["new"]);
        assert!(q.dead_letters("ns", 0, NO_LIMIT).is_empty());
        let stats = &q.stats(&ns(&["ns"]))[0];
        assert_eq!((stats.queued, stats.dead), (1, 0));
        assert!(q.totals().expired >= 2);
    }

    #[tokio::test]
    async fn the_retention_sweep_runs_without_being_asked() {
        let q = EventQueue::temporary(QueueOptions {
            retention: Duration::from_millis(200),
            ..options()
        })
        .unwrap();
        q.enqueue(vec![event("ns", "old")]).await.unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !q.is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(q.is_empty(), "the event was never expired");
    }

    #[tokio::test]
    async fn duplicate_ids_are_stored_once_per_namespace() {
        let q = queue();
        assert_eq!(q.enqueue(vec![event("ns", "a")]).await.unwrap(), ["a"]);
        assert_eq!(
            q.enqueue(vec![event("ns", "a"), event("ns", "b")])
                .await
                .unwrap(),
            ["a", "b"]
        );
        // The same ID twice within one call is also stored once.
        assert_eq!(
            q.enqueue(vec![event("ns", "c"), event("ns", "c")])
                .await
                .unwrap(),
            ["c", "c"]
        );
        assert_eq!(q.enqueue(vec![event("other", "a")]).await.unwrap(), ["a"]);
        assert_eq!(q.len(), 4);
        assert_eq!(q.totals().published, 4);
    }

    #[tokio::test]
    async fn event_without_id_gets_one_and_a_receive_time() {
        let q = queue();
        let before = now_ms();
        let assigned = q.enqueue(vec![event("ns", "")]).await.unwrap();
        assert!(!assigned[0].is_empty());
        let got = q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT);
        assert_eq!(got[0].id, assigned[0]);
        assert!(got[0].received_ms >= before);
    }

    #[tokio::test]
    async fn limit_zero_means_unlimited_and_limit_is_a_total() {
        let q = queue();
        for i in 0..5 {
            q.enqueue(vec![
                event("a", &format!("a{i}")),
                event("b", &format!("b{i}")),
            ])
            .await
            .unwrap();
        }
        assert_eq!(q.fetch(ME, &ns(&["a", "b"]), 7, NO_LIMIT).len(), 7);
        assert_eq!(q.fetch(ME, &ns(&["a", "b"]), 0, NO_LIMIT).len(), 3);
    }

    #[tokio::test]
    async fn fetch_only_returns_requested_namespaces() {
        let q = queue();
        q.enqueue(vec![event("a", "1"), event("a:b", "2"), event("ab", "3")])
            .await
            .unwrap();
        assert_eq!(ids(&q.fetch(ME, &ns(&["a"]), 0, NO_LIMIT)), ["1"]);
        assert_eq!(ids(&q.fetch(ME, &ns(&["a:b"]), 0, NO_LIMIT)), ["2"]);
    }

    #[tokio::test]
    async fn byte_budget_bounds_a_batch_and_leaves_the_rest_queued() {
        let q = queue();
        for i in 1..=5 {
            q.enqueue(vec![event("ns", &format!("{i}"))]).await.unwrap();
        }
        let stored = q.stats(&ns(&["ns"]))[0].bytes as usize / 5;
        let one = stored + PER_EVENT_OVERHEAD;

        assert_eq!(ids(&q.fetch(ME, &ns(&["ns"]), 0, one * 2)), ["1", "2"]);
        assert_eq!(
            ids(&q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT)),
            ["3", "4", "5"]
        );
    }

    #[tokio::test]
    async fn stats_count_queued_in_flight_and_bytes() {
        let q = queue();
        q.enqueue(vec![
            event("ns", "a"),
            event("ns", "b"),
            event("other", "c"),
        ])
        .await
        .unwrap();
        q.fetch(ME, &ns(&["ns"]), 1, NO_LIMIT);

        let stats = q.stats(&ns(&["ns", "other", "empty"]));
        assert_eq!((stats[0].queued, stats[0].in_flight), (2, 1));
        assert_eq!((stats[1].queued, stats[1].in_flight), (1, 0));
        assert_eq!((stats[2].queued, stats[2].in_flight), (0, 0));
        assert!(stats[0].bytes > stats[1].bytes && stats[2].bytes == 0);

        let all = q.stats_all();
        assert_eq!(
            all.iter().map(|s| s.namespace.as_str()).collect::<Vec<_>>(),
            ["ns", "other"]
        );
    }

    #[tokio::test]
    async fn fetch_wait_returns_as_soon_as_an_event_arrives() {
        let q = queue();
        let producer = q.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            producer.enqueue(vec![event("ns", "late")]).await.unwrap();
        });

        let started = Instant::now();
        let got = q
            .fetch_wait(ME, &ns(&["ns"]), 0, NO_LIMIT, Duration::from_secs(10))
            .await;
        assert_eq!(ids(&got), ["late"]);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn fetch_wait_gives_up_after_the_wait() {
        let q = queue();
        let started = Instant::now();
        let got = q
            .fetch_wait(ME, &ns(&["ns"]), 0, NO_LIMIT, Duration::from_millis(80))
            .await;
        assert!(got.is_empty());
        assert!(started.elapsed() >= Duration::from_millis(80));
    }

    #[tokio::test]
    async fn events_order_sizes_and_dead_letters_survive_reopening() {
        let path = temp_file("reopen");
        let opts = QueueOptions {
            max_deliveries: 1,
            ..options()
        };

        {
            let q = EventQueue::open(&path, opts.clone()).unwrap();
            q.enqueue(vec![
                event("ns", "first"),
                event("ns", "second"),
                event("ns", "bad"),
            ])
            .await
            .unwrap();
            q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT); // in flight, never acked
            assert!(q.ack("ns", "first").await.unwrap());
            assert!(q.ack("ns", "second").await.unwrap());
            q.release_owner(ME);
            q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT); // "bad" is out of deliveries
            q.enqueue(vec![event("ns", "second")]).await.unwrap();
            // No explicit sync: dropping the queue must flush the acks.
        }

        // Dropping the queue closed the file, so it can be opened again.
        let q = EventQueue::open(&path, opts).unwrap();
        q.enqueue(vec![event("ns", "third")]).await.unwrap();
        let stats = &q.stats(&ns(&["ns"]))[0];
        assert_eq!((stats.queued, stats.dead, stats.in_flight), (2, 1, 0));
        assert!(stats.bytes > 0);
        assert_eq!(ids(&q.dead_letters("ns", 0, NO_LIMIT)), ["bad"]);
        // In-flight state does not survive a restart; the acks do.
        assert_eq!(
            ids(&q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT)),
            ["second", "third"]
        );

        drop(q);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_second_opener_of_the_same_file_is_refused() {
        let path = temp_file("locked");
        let q = EventQueue::open(&path, DEFAULT_VISIBILITY_TIMEOUT).unwrap();
        assert!(EventQueue::open(&path, DEFAULT_VISIBILITY_TIMEOUT).is_err());
        drop(q);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn relaxed_publishes_are_confirmed_and_reach_the_disk() {
        let path = temp_file("relaxed");
        let opts = QueueOptions {
            sync_publish: false,
            ..options()
        };
        {
            let q = EventQueue::open(&path, opts.clone()).unwrap();
            for i in 0..200 {
                q.enqueue(vec![event("ns", &format!("{i:03}"))])
                    .await
                    .unwrap();
            }
            assert_eq!(q.len(), 200);
        }
        let q = EventQueue::open(&path, opts).unwrap();
        assert_eq!(q.len(), 200);
        drop(q);
        let _ = std::fs::remove_file(&path);
    }

    /// Many publishers at once: every event is stored exactly once and each
    /// publisher's own events keep their order.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_publishers_are_group_committed_without_loss() {
        let path = temp_file("concurrent");
        let q = EventQueue::open(&path, DEFAULT_VISIBILITY_TIMEOUT).unwrap();

        let mut tasks = Vec::new();
        for t in 0..16 {
            let q = q.clone();
            tasks.push(tokio::spawn(async move {
                for i in 0..50 {
                    q.enqueue(vec![event("ns", &format!("t{t:02}-{i:03}"))])
                        .await
                        .unwrap();
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }

        let all = q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT);
        assert_eq!(all.len(), 16 * 50);
        for t in 0..16 {
            let mine: Vec<&str> = ids(&all)
                .into_iter()
                .filter(|id| id.starts_with(&format!("t{t:02}-")))
                .collect();
            let mut sorted = mine.clone();
            sorted.sort();
            assert_eq!(mine, sorted, "publisher {t}'s events are out of order");
        }

        drop(q);
        let _ = std::fs::remove_file(&path);
    }

    /// Regression test for a race a load test found: a fetch working from a
    /// snapshot taken just before an ack committed could hand out the event
    /// that ack had deleted. With consumers that ack everything and a long
    /// visibility timeout, no event may ever be delivered twice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn an_acked_event_is_never_delivered_again() {
        let q = queue();
        const EVENTS: usize = 6000;
        for chunk in 0..EVENTS / 100 {
            let batch = (0..100)
                .map(|i| event("ns", &format!("{chunk:03}-{i:03}")))
                .collect();
            q.enqueue(batch).await.unwrap();
        }

        let mut consumers = Vec::new();
        for owner in 1..=8u64 {
            let q = q.clone();
            consumers.push(tokio::spawn(async move {
                let mut seen = Vec::new();
                loop {
                    let got = q.fetch(owner, &ns(&["ns"]), 3, NO_LIMIT);
                    if got.is_empty() {
                        if q.is_empty() {
                            return seen;
                        }
                        tokio::task::yield_now().await;
                        continue;
                    }
                    for e in got {
                        assert_eq!(e.delivery, 1, "{} was delivered again", e.id);
                        q.ack("ns", &e.id).await.unwrap();
                        seen.push(e.id);
                    }
                }
            }));
        }

        let mut all = Vec::new();
        for consumer in consumers {
            all.extend(consumer.await.unwrap());
        }
        let distinct: HashSet<&String> = all.iter().collect();
        assert_eq!(
            all.len(),
            EVENTS,
            "{} duplicate deliveries",
            all.len() - distinct.len()
        );
        assert_eq!(distinct.len(), EVENTS);
    }

    /// Regression test for a failure a load test found with the previous
    /// storage engine: after a large backlog is published and fully acked,
    /// later publishes must still commit promptly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn publishing_still_works_after_a_large_backlog_is_drained() {
        let path = temp_file("churn");
        let q = EventQueue::open(&path, DEFAULT_VISIBILITY_TIMEOUT).unwrap();
        let payload = vec![b'x'; 256];

        for batch in 0..100 {
            let events = (0..500)
                .map(|i| {
                    let mut e = event("ns", &format!("{batch}-{i}"));
                    e.data = payload.clone();
                    e
                })
                .collect();
            q.enqueue(events).await.unwrap();
        }
        loop {
            let batch = q.fetch(ME, &ns(&["ns"]), 500, NO_LIMIT);
            if batch.is_empty() {
                break;
            }
            let acks: Vec<_> = batch
                .iter()
                .map(|e| ("ns".to_string(), e.id.clone()))
                .collect();
            assert_eq!(q.ack_many(acks).await.unwrap(), batch.len());
        }
        assert!(q.is_empty());
        assert_eq!(q.stats(&ns(&["ns"]))[0].bytes, 0);

        for i in 0..200 {
            let publish = q.enqueue(vec![event("ns", &format!("after-{i}"))]);
            tokio::time::timeout(Duration::from_secs(20), publish)
                .await
                .unwrap_or_else(|_| panic!("publish {i} after the drain never completed"))
                .unwrap();
        }
        assert_eq!(q.len(), 200);

        drop(q);
        let _ = std::fs::remove_file(&path);
    }
}
