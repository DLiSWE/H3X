//! Durable, ordered event queue on top of redb.
//!
//! Layout (two tables, always updated together in one transaction):
//!
//! * `events`: `{namespace} 0x00 {seq: u64 BE}` -> encoded `Event`
//! * `index`:  `{namespace} 0x00 {event_id}`    -> `seq: u64 BE`
//!
//! `seq` is a counter kept in the `meta` table, so a range scan of `events`
//! returns a namespace's events oldest first. `index` is what makes acks and
//! duplicate detection possible by event ID.
//!
//! All writes go through one writer thread. It takes every request that is
//! waiting, applies them in a single transaction and commits once, so many
//! concurrent publishers share one disk sync (group commit). `enqueue` returns
//! only after that commit: the events are on disk.
//!
//! Delivery is at-least-once. A fetched event is "in flight" for the visibility
//! timeout: other fetches skip it. If it is not acked in that time it becomes
//! visible again and is redelivered. Each fetch names an owner (the server
//! uses one per connection); when an owner goes away its in-flight events are
//! released at once rather than waiting out the timeout. In-flight state is
//! kept in memory, so after a restart every unacked event is immediately
//! visible.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use prost::Message;
use redb::{Database, Durability, ReadableTable, ReadableTableMetadata, TableDefinition};
use tokio::sync::{Notify, oneshot};
use uuid::Uuid;

use crate::protocol::frame::PER_EVENT_OVERHEAD;
use crate::protocol::h3x::{Event, NamespaceStats};

/// How long a fetched event stays hidden from other fetches by default.
pub const DEFAULT_VISIBILITY_TIMEOUT: Duration = Duration::from_secs(30);

/// A waiting fetch re-checks at least this often, so events whose visibility
/// timeout has expired are picked up without an explicit wake-up.
const WAIT_SLICE: Duration = Duration::from_millis(500);

/// Most requests the writer folds into one transaction.
const MAX_OPS_PER_COMMIT: usize = 512;

const EVENTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("events");
const INDEX: TableDefinition<&[u8], u64> = TableDefinition::new("index");
const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
const NEXT_SEQ: &str = "next_seq";

#[derive(Debug, Clone, thiserror::Error)]
pub enum QueueError {
    #[error("storage error: {0}")]
    Storage(String),
    #[error("the queue has shut down")]
    Closed,
}

impl QueueError {
    fn storage(e: impl std::fmt::Display) -> Self {
        QueueError::Storage(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, QueueError>;

/// Identifies who fetched an event, so its deliveries can be released together.
pub type Owner = u64;

struct InFlight {
    owner: Owner,
    until: Instant,
}

type InFlightMap = Mutex<HashMap<Vec<u8>, InFlight>>;

/// A request to the writer thread.
enum Op {
    Enqueue(Vec<Event>, oneshot::Sender<Result<Vec<String>>>),
    /// (namespace, event ID) pairs to delete.
    Ack(Vec<(String, String)>, oneshot::Sender<Result<usize>>),
    Sync(oneshot::Sender<Result<()>>),
}

/// The result of one `Op`, held until the transaction it was part of commits.
enum Done {
    Enqueued(Vec<String>, oneshot::Sender<Result<Vec<String>>>),
    /// The `events` keys that were deleted.
    Acked(Vec<Vec<u8>>, oneshot::Sender<Result<usize>>),
    Synced(oneshot::Sender<Result<()>>),
}

#[derive(Clone)]
pub struct EventQueue {
    inner: Arc<Inner>,
}

struct Inner {
    db: Arc<Database>,
    in_flight: Arc<InFlightMap>,
    /// Woken on every enqueue so waiting fetches can re-check.
    arrivals: Arc<Notify>,
    visibility: Duration,
    /// `None` only while being dropped.
    ops: Option<mpsc::Sender<Op>>,
    writer: Option<JoinHandle<()>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Closing the channel ends the writer; wait for it so the database
        // file is closed by the time the queue is gone.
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

impl EventQueue {
    /// Open (or create) the queue stored in the file `path`.
    pub fn open(path: impl AsRef<Path>, visibility: Duration) -> Result<Self> {
        let db = Database::create(path).map_err(QueueError::storage)?;
        Self::from_db(db, visibility)
    }

    /// An in-memory queue that vanishes when dropped. For tests and demos.
    pub fn temporary(visibility: Duration) -> Result<Self> {
        let db = Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .map_err(QueueError::storage)?;
        Self::from_db(db, visibility)
    }

    fn from_db(db: Database, visibility: Duration) -> Result<Self> {
        // Create the tables so that readers never find them missing.
        let txn = db.begin_write().map_err(QueueError::storage)?;
        txn.open_table(EVENTS).map_err(QueueError::storage)?;
        txn.open_table(INDEX).map_err(QueueError::storage)?;
        txn.open_table(META).map_err(QueueError::storage)?;
        txn.commit().map_err(QueueError::storage)?;

        let db = Arc::new(db);
        let in_flight: Arc<InFlightMap> = Arc::default();
        let arrivals = Arc::new(Notify::new());
        let (ops, requests) = mpsc::channel();

        let writer = std::thread::Builder::new()
            .name("h3x-queue-writer".into())
            .spawn({
                let (db, in_flight, arrivals) = (db.clone(), in_flight.clone(), arrivals.clone());
                move || writer_loop(&db, &requests, &in_flight, &arrivals)
            })
            .map_err(QueueError::storage)?;

        Ok(Self {
            inner: Arc::new(Inner {
                db,
                in_flight,
                arrivals,
                visibility,
                ops: Some(ops),
                writer: Some(writer),
            }),
        })
    }

    fn send(&self, op: Op) -> Result<()> {
        self.inner
            .ops
            .as_ref()
            .ok_or(QueueError::Closed)?
            .send(op)
            .map_err(|_| QueueError::Closed)
    }

    /// Store events durably and return their IDs, in order.
    ///
    /// An event with an empty ID is given a UUID. An event whose ID is already
    /// stored in its namespace is not stored again; its ID is still returned,
    /// so a publisher that retries gets the same answer both times.
    ///
    /// Returns once the events are committed to disk. All the events of one
    /// call are stored together or not at all.
    pub async fn enqueue(&self, events: Vec<Event>) -> Result<Vec<String>> {
        let (reply, done) = oneshot::channel();
        self.send(Op::Enqueue(events, reply))?;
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
        let (reply, done) = oneshot::channel();
        self.send(Op::Ack(acks, reply))?;
        done.await.map_err(|_| QueueError::Closed)?
    }

    /// Wait until everything written so far, including deletions from acks,
    /// is on disk.
    pub async fn sync(&self) -> Result<()> {
        let (reply, done) = oneshot::channel();
        self.send(Op::Sync(reply))?;
        done.await.map_err(|_| QueueError::Closed)?
    }

    /// Take visible events for `namespaces`, oldest first within a namespace,
    /// and mark them in flight, delivered to `owner`, for the visibility timeout.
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
        let txn = self.inner.db.begin_read().map_err(QueueError::storage)?;
        let table = txn.open_table(EVENTS).map_err(QueueError::storage)?;

        let now = Instant::now();
        let mut in_flight = self.inner.in_flight.lock().unwrap();
        let mut used_bytes = 0usize;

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

                if in_flight.get(key).is_some_and(|f| f.until > now) {
                    continue;
                }

                let event = match Event::decode(value) {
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
                in_flight.insert(
                    key.to_vec(),
                    InFlight {
                        owner,
                        until: now + self.inner.visibility,
                    },
                );
                events.push(event);
            }
        }

        Ok(())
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
            let arrival = self.inner.arrivals.notified();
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

    /// Make fetched events visible again right away, e.g. because the reply
    /// carrying them could not be sent.
    pub fn release(&self, events: &[Event]) {
        let Ok(keys) = self.event_keys(events) else {
            return;
        };
        let released = {
            let mut in_flight = self.inner.in_flight.lock().unwrap();
            keys.iter()
                .filter(|key| in_flight.remove(*key).is_some())
                .count()
        };
        if released > 0 {
            self.inner.arrivals.notify_waiters();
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
    /// right away. Returns how many events were released.
    pub fn release_owner(&self, owner: Owner) -> usize {
        let released = {
            let mut in_flight = self.inner.in_flight.lock().unwrap();
            let before = in_flight.len();
            in_flight.retain(|_, f| f.owner != owner);
            before - in_flight.len()
        };
        if released > 0 {
            self.inner.arrivals.notify_waiters();
        }
        released
    }

    /// Queue depth for each of `namespaces`.
    pub fn stats(&self, namespaces: &[String]) -> Vec<NamespaceStats> {
        let mut all: Vec<NamespaceStats> = namespaces
            .iter()
            .map(|namespace| NamespaceStats {
                namespace: namespace.clone(),
                ..Default::default()
            })
            .collect();
        if let Err(e) = self.count_into(&mut all) {
            tracing::error!(error = %e, "queue read failed");
        }
        all
    }

    fn count_into(&self, all: &mut [NamespaceStats]) -> Result<()> {
        let txn = self.inner.db.begin_read().map_err(QueueError::storage)?;
        let table = txn.open_table(EVENTS).map_err(QueueError::storage)?;
        let now = Instant::now();
        let in_flight = self.inner.in_flight.lock().unwrap();

        for stats in all {
            let (start, end) = (prefix(&stats.namespace), prefix_end(&stats.namespace));
            let range = table
                .range::<&[u8]>(start.as_slice()..end.as_slice())
                .map_err(QueueError::storage)?;
            for entry in range {
                let (key, _) = entry.map_err(QueueError::storage)?;
                stats.queued += 1;
                if in_flight.get(key.value()).is_some_and(|f| f.until > now) {
                    stats.in_flight += 1;
                }
            }
        }
        Ok(())
    }

    /// Total number of stored events across all namespaces.
    pub fn len(&self) -> usize {
        let count = || -> Result<u64> {
            let txn = self.inner.db.begin_read().map_err(QueueError::storage)?;
            let table = txn.open_table(EVENTS).map_err(QueueError::storage)?;
            table.len().map_err(QueueError::storage)
        };
        count().unwrap_or(0) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The writer thread: runs until every `EventQueue` handle is dropped.
fn writer_loop(
    db: &Database,
    requests: &mpsc::Receiver<Op>,
    in_flight: &InFlightMap,
    arrivals: &Notify,
) {
    while let Ok(first) = requests.recv() {
        // Group commit: take everything that queued up while the previous
        // commit was on its way to disk.
        let mut ops = vec![first];
        while ops.len() < MAX_OPS_PER_COMMIT {
            match requests.try_recv() {
                Ok(op) => ops.push(op),
                Err(_) => break,
            }
        }

        match commit(db, ops) {
            Ok(done) => {
                let mut arrived = false;
                for outcome in done {
                    match outcome {
                        Done::Enqueued(ids, reply) => {
                            arrived = true;
                            let _ = reply.send(Ok(ids));
                        }
                        Done::Acked(keys, reply) => {
                            {
                                let mut in_flight = in_flight.lock().unwrap();
                                for key in &keys {
                                    in_flight.remove(key);
                                }
                            }
                            let _ = reply.send(Ok(keys.len()));
                        }
                        Done::Synced(reply) => {
                            let _ = reply.send(Ok(()));
                        }
                    }
                }
                if arrived {
                    arrivals.notify_waiters();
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
}

/// Something that must be told if the transaction it was part of fails.
enum Waiter {
    Enqueue(oneshot::Sender<Result<Vec<String>>>),
    Ack(oneshot::Sender<Result<usize>>),
    Sync(oneshot::Sender<Result<()>>),
}

impl Waiter {
    fn fail(self, error: QueueError) {
        match self {
            Waiter::Enqueue(reply) => drop(reply.send(Err(error))),
            Waiter::Ack(reply) => drop(reply.send(Err(error))),
            Waiter::Sync(reply) => drop(reply.send(Err(error))),
        }
    }
}

impl Done {
    fn into_waiter(self) -> Waiter {
        match self {
            Done::Enqueued(_, reply) => Waiter::Enqueue(reply),
            Done::Acked(_, reply) => Waiter::Ack(reply),
            Done::Synced(reply) => Waiter::Sync(reply),
        }
    }
}

impl Op {
    fn into_waiter(self) -> Waiter {
        match self {
            Op::Enqueue(_, reply) => Waiter::Enqueue(reply),
            Op::Ack(_, reply) => Waiter::Ack(reply),
            Op::Sync(reply) => Waiter::Sync(reply),
        }
    }
}

/// Apply `ops` in one transaction. On failure nothing is applied, and every
/// requester is handed back so it can be told.
fn commit(
    db: &Database,
    ops: Vec<Op>,
) -> std::result::Result<Vec<Done>, (QueueError, Vec<Waiter>)> {
    // Publishes and explicit syncs must reach the disk before we answer.
    // A batch of acks alone need not: losing one means a redelivery, which
    // at-least-once delivery already allows.
    let durable = ops.iter().any(|op| !matches!(op, Op::Ack(..)));

    let mut done: Vec<Done> = Vec::with_capacity(ops.len());
    let mut pending = ops.into_iter();

    let result = (|| -> Result<()> {
        let mut txn = db.begin_write().map_err(QueueError::storage)?;
        txn.set_durability(if durable {
            Durability::Immediate
        } else {
            Durability::Eventual
        });

        {
            let mut events = txn.open_table(EVENTS).map_err(QueueError::storage)?;
            let mut index = txn.open_table(INDEX).map_err(QueueError::storage)?;
            let mut meta = txn.open_table(META).map_err(QueueError::storage)?;
            let mut next_seq = meta
                .get(NEXT_SEQ)
                .map_err(QueueError::storage)?
                .map(|v| v.value())
                .unwrap_or(0);

            for op in pending.by_ref() {
                match op {
                    Op::Enqueue(batch, reply) => {
                        // Keep the reply reachable if a storage call fails below.
                        done.push(Done::Enqueued(Vec::with_capacity(batch.len()), reply));
                        for mut event in batch {
                            if event.id.is_empty() {
                                event.id = Uuid::new_v4().to_string();
                            }
                            let id_key = index_key(&event.namespace, &event.id);
                            let duplicate = index
                                .get(id_key.as_slice())
                                .map_err(QueueError::storage)?
                                .is_some();
                            if !duplicate {
                                let key = events_key(&event.namespace, next_seq);
                                events
                                    .insert(key.as_slice(), event.encode_to_vec().as_slice())
                                    .map_err(QueueError::storage)?;
                                index
                                    .insert(id_key.as_slice(), next_seq)
                                    .map_err(QueueError::storage)?;
                                next_seq += 1;
                            }
                            if let Some(Done::Enqueued(ids, _)) = done.last_mut() {
                                ids.push(event.id);
                            }
                        }
                    }
                    Op::Ack(acks, reply) => {
                        done.push(Done::Acked(Vec::with_capacity(acks.len()), reply));
                        for (namespace, event_id) in acks {
                            let id_key = index_key(&namespace, &event_id);
                            let seq = index
                                .remove(id_key.as_slice())
                                .map_err(QueueError::storage)?
                                .map(|v| v.value());
                            if let Some(seq) = seq {
                                let key = events_key(&namespace, seq);
                                events.remove(key.as_slice()).map_err(QueueError::storage)?;
                                if let Some(Done::Acked(removed, _)) = done.last_mut() {
                                    removed.push(key);
                                }
                            }
                        }
                    }
                    Op::Sync(reply) => done.push(Done::Synced(reply)),
                }
            }

            meta.insert(NEXT_SEQ, next_seq)
                .map_err(QueueError::storage)?;
        }

        txn.commit().map_err(QueueError::storage)
    })();

    match result {
        Ok(()) => Ok(done),
        Err(error) => {
            let waiters = done
                .into_iter()
                .map(Done::into_waiter)
                .chain(pending.map(Op::into_waiter))
                .collect();
            Err((error, waiters))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_LIMIT: usize = usize::MAX;
    const ME: Owner = 1;
    const OTHER: Owner = 2;

    fn queue() -> EventQueue {
        EventQueue::temporary(Duration::from_secs(30)).unwrap()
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

        assert_eq!(q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT).len(), 1);
        assert!(q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT).is_empty());
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(ids(&q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT)), ["a"]);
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
    }

    #[tokio::test]
    async fn event_without_id_gets_one() {
        let q = queue();
        let assigned = q.enqueue(vec![event("ns", "")]).await.unwrap();
        assert!(!assigned[0].is_empty());
        assert_eq!(q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT)[0].id, assigned[0]);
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
        let one = event("ns", "1").encoded_len() + PER_EVENT_OVERHEAD;

        assert_eq!(ids(&q.fetch(ME, &ns(&["ns"]), 0, one * 2)), ["1", "2"]);
        assert_eq!(
            ids(&q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT)),
            ["3", "4", "5"]
        );
    }

    #[tokio::test]
    async fn stats_count_queued_and_in_flight() {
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
    async fn events_and_their_order_survive_reopening() {
        let path = temp_file("reopen");

        {
            let q = EventQueue::open(&path, DEFAULT_VISIBILITY_TIMEOUT).unwrap();
            q.enqueue(vec![event("ns", "first"), event("ns", "second")])
                .await
                .unwrap();
            q.fetch(ME, &ns(&["ns"]), 0, NO_LIMIT); // in flight, never acked
            assert!(q.ack("ns", "first").await.unwrap());
            q.sync().await.unwrap();
        }

        // Dropping the queue closed the file, so it can be opened again.
        let q = EventQueue::open(&path, DEFAULT_VISIBILITY_TIMEOUT).unwrap();
        q.enqueue(vec![event("ns", "third")]).await.unwrap();
        // In-flight state does not survive a restart; the ack does.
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
