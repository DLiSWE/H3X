//! End-to-end tests: a real server and real clients talking QUIC on localhost.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use h3x::config::Limits;
use h3x::protocol::frame::MAX_EVENT_BYTES;
use h3x::protocol::h3x::{FetchEvents, Frame, FrameType, frame::Payload};
use h3x::state::queue::EventQueue;
use h3x::state::registry::{Registry, hash_token};
use h3x::{Client, ClientConfig, Error, ErrorCode, Event, Roots, Server, tls};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const ALICE_TOKEN: &str = "alice-secret-token-0001";
const BOB_TOKEN: &str = "bob-secret-token-000002";

/// alice may use `orders` and `audit`; bob may use `billing`.
fn registry() -> Registry {
    let mut registry = Registry::new();
    registry.add(
        "alice",
        hash_token(ALICE_TOKEN),
        vec!["orders".into(), "audit".into()],
    );
    registry.add("bob", hash_token(BOB_TOKEN), vec!["billing".into()]);
    registry
}

struct TestServer {
    addr: SocketAddr,
    cert_pem: String,
    key_pem: String,
    queue: EventQueue,
    handle: h3x::ServerHandle,
    metrics_addr: SocketAddr,
    shutdown: CancellationToken,
    task: JoinHandle<anyhow::Result<()>>,
}

impl TestServer {
    async fn start() -> Self {
        Self::start_with(Limits::default()).await
    }

    async fn start_with(limits: Limits) -> Self {
        let cert = tls::self_signed(&["localhost".into(), "127.0.0.1".into()]).unwrap();
        let queue = EventQueue::temporary(limits.queue_options()).unwrap();
        Self::launch(
            "127.0.0.1:0".parse().unwrap(),
            cert.cert_pem,
            cert.key_pem,
            queue,
            limits,
        )
        .await
    }

    /// Start a server on `addr`. Retries briefly, since a port a previous
    /// server just released can take a moment to become free.
    async fn launch(
        addr: SocketAddr,
        cert_pem: String,
        key_pem: String,
        queue: EventQueue,
        limits: Limits,
    ) -> Self {
        let mut attempts = 0;
        let server = loop {
            let crypto = tls::server_crypto(
                tls::parse_certs(cert_pem.as_bytes()).unwrap(),
                tls::parse_key(key_pem.as_bytes()).unwrap(),
            )
            .unwrap();
            match Server::bind(addr, crypto, registry(), queue.clone(), limits.clone()) {
                Ok(server) => break server.with_metrics("127.0.0.1:0".parse().unwrap()).unwrap(),
                Err(e) if attempts < 50 => {
                    attempts += 1;
                    let _ = e;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("could not bind {addr}: {e:#}"),
            }
        };

        let addr = server.local_addr();
        let handle = server.handle();
        let metrics_addr = server.metrics_addr().unwrap();
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(server.run(shutdown.clone()));
        Self {
            addr,
            cert_pem,
            key_pem,
            queue,
            handle,
            metrics_addr,
            shutdown,
            task,
        }
    }

    /// Shut down gracefully and wait for the server to finish.
    async fn stop(self) -> (SocketAddr, String, String, EventQueue) {
        self.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("server did not shut down in time")
            .unwrap()
            .unwrap();
        (self.addr, self.cert_pem, self.key_pem, self.queue)
    }

    fn config(&self, client_id: &str, token: &str) -> ClientConfig {
        ClientConfig::new(self.addr.to_string(), client_id, token)
            .roots(Roots::Pem(self.cert_pem.clone().into_bytes()))
            .connect_timeout(Duration::from_secs(3))
            .request_timeout(Duration::from_secs(5))
    }

    async fn alice(&self) -> Client {
        Client::connect(self.config("alice", ALICE_TOKEN))
            .await
            .unwrap()
    }

    async fn bob(&self) -> Client {
        Client::connect(self.config("bob", BOB_TOKEN))
            .await
            .unwrap()
    }
}

fn event(namespace: &str, n: usize) -> Event {
    Event::new(namespace, "Test", format!("event {n}"))
}

const NO_WAIT: Duration = Duration::ZERO;

fn messages(events: &[Event]) -> Vec<&str> {
    events.iter().map(|e| e.message.as_str()).collect()
}

#[tokio::test]
async fn publish_fetch_ack_in_order() {
    let server = TestServer::start().await;
    let client = server.alice().await;

    let mut published = Vec::new();
    for n in 0..5 {
        published.push(client.publish(event("orders", n)).await.unwrap());
    }

    let stats = client.stats().await.unwrap();
    let orders = stats.iter().find(|s| s.namespace == "orders").unwrap();
    assert_eq!((orders.queued, orders.in_flight), (5, 0));

    let fetched = client.fetch(&["orders"], 0, NO_WAIT).await.unwrap();
    assert_eq!(
        fetched.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
        published
    );
    assert_eq!(
        messages(&fetched),
        ["event 0", "event 1", "event 2", "event 3", "event 4"]
    );
    assert_eq!(fetched[0].r#type, "Test");
    assert!(fetched[0].timestamp > 0);

    client.ack(&fetched[0]).await.unwrap();
    client.ack_all(&fetched[1..]).await.unwrap();
    client.ack(&fetched[0]).await.unwrap(); // acking twice is harmless

    assert!(
        client
            .fetch(&["orders"], 0, NO_WAIT)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(server.queue.is_empty());
    assert!(client.ping().await.unwrap() < Duration::from_secs(1));
    client.close().await;
}

#[tokio::test]
async fn event_payload_and_metadata_survive_the_round_trip() {
    let server = TestServer::start().await;
    let client = server.alice().await;

    let sent = Event::new("orders", "OrderPlaced", "order 42")
        .with_data(br#"{"total": 12.5}"#.to_vec())
        .with_metadata("region", "eu")
        .with_metadata("unicode", "caf\u{e9} \u{1F680}");
    client.publish(sent.clone()).await.unwrap();

    let before = h3x::protocol::now_ms();
    let mut got = client.fetch(&["orders"], 0, NO_WAIT).await.unwrap();
    // The server adds when it received the event and which delivery this is.
    assert_eq!(got[0].delivery, 1);
    assert!(got[0].received_ms > 0 && got[0].received_ms <= before);
    got[0].received_ms = 0;
    got[0].delivery = 0;
    assert_eq!(got, [sent]);
}

#[tokio::test]
async fn bad_credentials_are_rejected_at_connect() {
    let server = TestServer::start().await;

    let wrong_token = Client::connect(server.config("alice", "not-alices-token-at-all")).await;
    assert!(
        matches!(wrong_token, Err(Error::Auth(_))),
        "{:?}",
        wrong_token.err()
    );

    let unknown_client = Client::connect(server.config("mallory", ALICE_TOKEN)).await;
    assert!(matches!(unknown_client, Err(Error::Auth(_))));

    // alice's token does not unlock a namespace that is not hers.
    let foreign =
        Client::connect(server.config("alice", ALICE_TOKEN).namespaces(["billing"])).await;
    assert!(matches!(foreign, Err(Error::Auth(_))));
}

#[tokio::test]
async fn clients_are_confined_to_their_namespaces() {
    let server = TestServer::start().await;
    let alice = server.alice().await;
    let bob = server.bob().await;

    alice.publish(event("orders", 1)).await.unwrap();

    let forbidden = |result: Result<_, Error>| {
        matches!(
            result,
            Err(Error::Rejected {
                code: ErrorCode::Forbidden,
                ..
            })
        )
    };
    assert!(forbidden(
        bob.fetch(&["orders"], 0, NO_WAIT).await.map(|_| ())
    ));
    assert!(forbidden(bob.publish(event("orders", 2)).await.map(|_| ())));
    assert!(forbidden(bob.ack_id("orders", "anything").await));
    assert!(forbidden(
        alice.publish(event("billing", 3)).await.map(|_| ())
    ));

    // A connection that asked for one namespace is held to it, even though
    // the client is registered for more.
    let narrow = Client::connect(server.config("alice", ALICE_TOKEN).namespaces(["audit"]))
        .await
        .unwrap();
    assert!(forbidden(
        narrow.fetch(&["orders"], 0, NO_WAIT).await.map(|_| ())
    ));
    assert_eq!(narrow.stats().await.unwrap().len(), 1);

    assert_eq!(server.queue.len(), 1);
    assert!(
        bob.fetch(&["billing"], 0, NO_WAIT)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn invalid_events_are_refused_with_a_reason() {
    let server = TestServer::start().await;
    let client = server.alice().await;

    let mut bad_id = event("orders", 1);
    bad_id.id = "has a space".into();
    match client.publish(bad_id).await {
        Err(Error::Rejected {
            code: ErrorCode::Invalid,
            message,
        }) => {
            assert!(message.contains("event id"), "{message}")
        }
        other => panic!("expected Invalid, got {other:?}"),
    }

    let too_big = event("orders", 2).with_data(vec![0u8; MAX_EVENT_BYTES + 1]);
    assert!(matches!(
        client.publish(too_big).await,
        Err(Error::Rejected {
            code: ErrorCode::TooLarge,
            ..
        })
    ));

    // The connection is still good afterwards.
    client.publish(event("orders", 3)).await.unwrap();
    assert_eq!(server.queue.len(), 1);
}

#[tokio::test]
async fn publishing_the_same_id_twice_stores_it_once() {
    let server = TestServer::start().await;
    let client = server.alice().await;

    let original = event("orders", 1);
    let first = client.publish(original.clone()).await.unwrap();
    let second = client.publish(original.clone()).await.unwrap();
    assert_eq!(first, second);
    client
        .publish_batch(vec![original, event("orders", 2)])
        .await
        .unwrap();

    assert_eq!(
        client.fetch(&["orders"], 0, NO_WAIT).await.unwrap().len(),
        2
    );
}

#[tokio::test]
async fn a_waiting_subscriber_gets_an_event_as_soon_as_it_is_published() {
    let server = TestServer::start().await;
    let consumer = Arc::new(server.alice().await);
    let producer = server.alice().await;

    let waiting = {
        let consumer = consumer.clone();
        tokio::spawn(async move {
            let mut subscription = consumer.subscribe(&["orders", "audit"]);
            let event = subscription.next().await.unwrap();
            consumer.ack(&event).await.unwrap();
            (event, Instant::now())
        })
    };

    tokio::time::sleep(Duration::from_millis(200)).await;
    let published_at = Instant::now();
    producer.publish(event("audit", 7)).await.unwrap();

    let (event, received_at) = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("subscriber never received the event")
        .unwrap();
    assert_eq!(event.message, "event 7");
    // Pushed by the long-poll, not found by a later poll.
    assert!(received_at.duration_since(published_at) < Duration::from_millis(400));
    assert!(server.queue.is_empty());
}

#[tokio::test]
async fn competing_consumers_never_receive_the_same_event() {
    let server = TestServer::start().await;
    let producer = server.alice().await;
    producer
        .publish_batch((0..200).map(|n| event("orders", n)).collect())
        .await
        .unwrap();

    let mut workers = Vec::new();
    for _ in 0..4 {
        let client = server.alice().await;
        workers.push(tokio::spawn(async move {
            let mut mine = Vec::new();
            loop {
                let batch = client.fetch(&["orders"], 10, NO_WAIT).await.unwrap();
                if batch.is_empty() {
                    return mine;
                }
                client.ack_all(&batch).await.unwrap();
                mine.extend(batch.into_iter().map(|e| e.id));
            }
        }));
    }

    let mut all = Vec::new();
    for worker in workers {
        all.extend(worker.await.unwrap());
    }
    assert_eq!(all.len(), 200, "an event was delivered twice or lost");
    assert_eq!(all.iter().collect::<HashSet<_>>().len(), 200);
    assert!(server.queue.is_empty());
}

#[tokio::test]
async fn an_unacked_event_is_redelivered_after_the_visibility_timeout() {
    let limits = Limits {
        visibility_timeout_secs: 1,
        ..Limits::default()
    };
    let server = TestServer::start_with(limits).await;
    let client = server.alice().await;
    let id = client.publish(event("orders", 1)).await.unwrap();

    let first = client.fetch(&["orders"], 0, NO_WAIT).await.unwrap();
    assert_eq!(first.len(), 1);
    // Not acked: hidden for now...
    assert!(
        client
            .fetch(&["orders"], 0, NO_WAIT)
            .await
            .unwrap()
            .is_empty()
    );

    // ...and a waiting fetch gets it back once the timeout passes.
    let started = Instant::now();
    let again = client
        .fetch(&["orders"], 0, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].id, id);
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn a_consumer_that_disconnects_gives_its_unacked_events_back_at_once() {
    // Default 30s visibility timeout: only the disconnect can explain a
    // prompt redelivery.
    let server = TestServer::start().await;
    let producer = server.alice().await;
    producer
        .publish_batch((0..5).map(|n| event("orders", n)).collect())
        .await
        .unwrap();

    let quitter = server.alice().await;
    let taken = quitter.fetch(&["orders"], 0, NO_WAIT).await.unwrap();
    assert_eq!(taken.len(), 5);
    quitter.ack(&taken[0]).await.unwrap();

    // Another consumer is already waiting when the first one goes away.
    let waiting = {
        let other = server.alice().await;
        tokio::spawn(async move { other.fetch(&["orders"], 0, Duration::from_secs(20)).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    quitter.close().await;

    let redelivered = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("events were not released when their consumer disconnected")
        .unwrap()
        .unwrap();
    assert_eq!(
        messages(&redelivered),
        ["event 1", "event 2", "event 3", "event 4"]
    );
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn large_backlogs_arrive_in_frame_sized_batches_in_order() {
    let server = TestServer::start().await;
    let client = server.alice().await;

    // 12 events of ~1 MiB: a 4 MiB frame holds three of them.
    let payload = vec![7u8; 1024 * 1024];
    let events: Vec<Event> = (0..12)
        .map(|n| event("orders", n).with_data(payload.clone()))
        .collect();
    let ids = client.publish_batch(events).await.unwrap();

    let mut received = Vec::new();
    let mut batches = 0;
    loop {
        let batch = client.fetch(&["orders"], 0, NO_WAIT).await.unwrap();
        if batch.is_empty() {
            break;
        }
        assert!(
            batch.len() <= 3,
            "batch of {} would not fit in a frame",
            batch.len()
        );
        assert!(batch.iter().all(|e| e.data == payload));
        client.ack_all(&batch).await.unwrap();
        received.extend(batch.into_iter().map(|e| e.id));
        batches += 1;
    }
    assert_eq!(received, ids);
    assert!(batches >= 4);
}

#[tokio::test]
async fn many_small_events_survive_batch_publish_and_drain() {
    let server = TestServer::start().await;
    let client = server.alice().await;

    let ids = client
        .publish_batch((0..2500).map(|n| event("orders", n)).collect())
        .await
        .unwrap();

    let mut received = Vec::new();
    loop {
        let batch = client.fetch(&["orders"], 500, NO_WAIT).await.unwrap();
        if batch.is_empty() {
            break;
        }
        client.ack_all(&batch).await.unwrap();
        received.extend(batch.into_iter().map(|e| e.id));
    }
    assert_eq!(received, ids);
}

fn temp_dir(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("h3x-e2e-{label}-{}", uuid::Uuid::new_v4()))
}

#[tokio::test]
async fn events_and_clients_survive_a_server_restart() {
    let dir = temp_dir("restart").with_extension("redb"); // the database file
    let limits = Limits::default();
    let cert = tls::self_signed(&["127.0.0.1".into()]).unwrap();

    let queue = EventQueue::open(&dir, limits.visibility_timeout()).unwrap();
    let server = TestServer::launch(
        "127.0.0.1:0".parse().unwrap(),
        cert.cert_pem,
        cert.key_pem,
        queue,
        limits.clone(),
    )
    .await;

    let client = Arc::new(server.alice().await);
    client.publish(event("orders", 1)).await.unwrap();
    // Fetched but never acked: must come back after the restart.
    assert_eq!(
        client.fetch(&["orders"], 0, NO_WAIT).await.unwrap().len(),
        1
    );

    // A subscriber that is mid-wait when the server goes away.
    let subscriber = {
        let client = client.clone();
        tokio::spawn(async move {
            let mut subscription = client.subscribe(&["audit"]);
            subscription.next().await.unwrap()
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Stop the server and close its database, as a real restart would.
    let (addr, cert_pem, key_pem, queue) = server.stop().await;
    drop(queue);

    let queue = EventQueue::open(&dir, limits.visibility_timeout()).unwrap();
    let server = TestServer::launch(addr, cert_pem, key_pem, queue, limits).await;

    // The same client object reconnects by itself.
    client.publish(event("orders", 2)).await.unwrap();
    let after = client.fetch(&["orders"], 0, NO_WAIT).await.unwrap();
    assert_eq!(messages(&after), ["event 1", "event 2"]);

    // And the subscriber rides out the restart too.
    client.publish(event("audit", 3)).await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(15), subscriber)
        .await
        .expect("subscriber did not recover from the restart")
        .unwrap();
    assert_eq!(event.message, "event 3");

    let (_, _, _, queue) = server.stop().await;
    drop(queue);
    let _ = std::fs::remove_file(&dir);
}

#[tokio::test]
async fn shutdown_is_prompt_even_with_a_fetch_waiting() {
    let server = TestServer::start().await;
    let client = Arc::new(server.alice().await);

    let waiting = {
        let client = client.clone();
        tokio::spawn(async move { client.fetch(&["orders"], 0, Duration::from_secs(30)).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;

    let started = Instant::now();
    server.stop().await;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "shutdown took {:?}",
        started.elapsed()
    );

    // The waiting fetch was answered (empty), not left hanging.
    let result = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    assert!(result.unwrap().is_empty());

    // With the server gone, requests fail with a retryable error.
    let err = client.publish(event("orders", 1)).await.unwrap_err();
    assert!(err.is_retryable(), "{err:?}");
}

#[tokio::test]
async fn a_server_with_an_untrusted_certificate_is_refused() {
    let server = TestServer::start().await;
    let someone_else = tls::self_signed(&["127.0.0.1".into()]).unwrap();

    let config = server
        .config("alice", ALICE_TOKEN)
        .roots(Roots::Pem(someone_else.cert_pem.into_bytes()));
    assert!(matches!(
        Client::connect(config).await,
        Err(Error::Connect { .. })
    ));

    // The public web roots do not vouch for a self-signed certificate either.
    let config = server.config("alice", ALICE_TOKEN).roots(Roots::WebPki);
    assert!(matches!(
        Client::connect(config).await,
        Err(Error::Connect { .. })
    ));

    // Nor is the certificate valid for a different host name.
    let config = server
        .config("alice", ALICE_TOKEN)
        .server_name("example.com");
    assert!(matches!(
        Client::connect(config).await,
        Err(Error::Connect { .. })
    ));
}

#[tokio::test]
async fn connections_beyond_the_limit_are_refused() {
    let limits = Limits {
        max_connections: 2,
        ..Limits::default()
    };
    let server = TestServer::start_with(limits).await;

    let first = server.alice().await;
    let _second = server.alice().await;
    let third = Client::connect(server.config("alice", ALICE_TOKEN)).await;
    assert!(
        matches!(third, Err(Error::Connect { .. })),
        "{:?}",
        third.err()
    );

    // Closing one frees a slot.
    first.close().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    server.alice().await;
}

/// A raw QUIC connection, for sending things the client library never would.
async fn raw_connection(server: &TestServer) -> (quinn::Endpoint, quinn::Connection) {
    let crypto = tls::client_crypto(&Roots::Pem(server.cert_pem.clone().into_bytes())).unwrap();
    let mut endpoint = quinn::Endpoint::client("0.0.0.0:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(tls::quic_client_config(crypto).unwrap());
    let conn = endpoint
        .connect(server.addr, "127.0.0.1")
        .unwrap()
        .await
        .unwrap();
    (endpoint, conn)
}

async fn read_reply(recv: &mut quinn::RecvStream) -> Option<Frame> {
    tokio::time::timeout(Duration::from_secs(5), Frame::read_from(recv))
        .await
        .expect("timed out waiting for the server")
        .unwrap()
}

#[tokio::test]
async fn hostile_input_is_refused_without_harming_the_server() {
    let server = TestServer::start().await;
    server
        .alice()
        .await
        .publish(event("orders", 1))
        .await
        .unwrap();
    let (_endpoint, conn) = raw_connection(&server).await;

    // A request before authenticating gets AUTH_ERROR and nothing else.
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    let fetch = Frame::new(
        FrameType::FetchEvents,
        Some(Payload::FetchEvents(FetchEvents {
            namespaces: vec!["orders".into()],
            limit: 0,
            wait_ms: 0,
        })),
    );
    fetch.write_to(&mut send).await.unwrap();
    let reply = read_reply(&mut recv).await.unwrap();
    assert_eq!(reply.kind(), FrameType::AuthError);
    assert!(
        read_reply(&mut recv).await.is_none(),
        "stream should be closed"
    );

    // A frame declaring 1 GiB is refused before any of it is buffered.
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&[0x80, 0x80, 0x80, 0x80, 0x04])
        .await
        .unwrap();
    let reply = read_reply(&mut recv).await.unwrap();
    assert_eq!(reply.kind(), FrameType::Nack);

    // Bytes that are not a frame at all.
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&[0x05, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF])
        .await
        .unwrap();
    let reply = read_reply(&mut recv).await.unwrap();
    assert_eq!(reply.kind(), FrameType::Nack);

    // A peer that speaks the wrong ALPN protocol cannot even connect.
    let mut crypto = tls::client_crypto(&Roots::Pem(server.cert_pem.clone().into_bytes())).unwrap();
    crypto.alpn_protocols = vec![b"h3".to_vec()];
    let mut endpoint = quinn::Endpoint::client("0.0.0.0:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(tls::quic_client_config(crypto).unwrap());
    assert!(
        endpoint
            .connect(server.addr, "127.0.0.1")
            .unwrap()
            .await
            .is_err()
    );

    // After all that the server still works and nothing was delivered.
    let client = server.alice().await;
    assert_eq!(
        client.fetch(&["orders"], 0, NO_WAIT).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn an_event_nobody_can_process_ends_up_in_the_dead_letters() {
    let server = TestServer::start_with(Limits {
        max_deliveries: 2,
        ..Limits::default()
    })
    .await;
    let producer = server.alice().await;
    producer.publish(event("orders", 1)).await.unwrap();
    producer.publish(event("orders", 2)).await.unwrap();

    // Two consumers in a row take the first event and die without acking it.
    for delivery in 1..=2 {
        let consumer = server.alice().await;
        let got = consumer
            .fetch(&["orders"], 1, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(messages(&got), ["event 1"]);
        assert_eq!(got[0].delivery, delivery);
        consumer.close().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // The third is given the next event instead: the queue is not blocked.
    let consumer = server.alice().await;
    let got = consumer
        .fetch(&["orders"], 10, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(messages(&got), ["event 2"]);
    consumer.ack_all(&got).await.unwrap();

    let stats = consumer.stats().await.unwrap();
    let orders = stats.iter().find(|s| s.namespace == "orders").unwrap();
    assert_eq!((orders.queued, orders.dead), (0, 1));

    let dead = consumer.dead_letters("orders", 0).await.unwrap();
    assert_eq!(messages(&dead), ["event 1"]);

    // Another client's namespaces are off limits here too.
    let denied = consumer.dead_letters("billing", 0).await;
    assert!(matches!(
        denied,
        Err(Error::Rejected {
            code: ErrorCode::Forbidden,
            ..
        })
    ));
    assert!(consumer.purge_dead("billing", &[]).await.is_err());

    // Requeued, it is delivered again from a clean slate and can be acked.
    assert_eq!(consumer.requeue_dead("orders", &[]).await.unwrap(), 1);
    let got = consumer
        .fetch(&["orders"], 10, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!((messages(&got), got[0].delivery), (vec!["event 1"], 1));
    consumer.ack_all(&got).await.unwrap();
    assert!(consumer.dead_letters("orders", 0).await.unwrap().is_empty());
    assert_eq!(consumer.purge_dead("orders", &[]).await.unwrap(), 0);
}

#[tokio::test]
async fn a_full_namespace_pushes_back_on_publishers() {
    let server = TestServer::start_with(Limits {
        max_namespace_events: 5,
        ..Limits::default()
    })
    .await;
    let client = server.alice().await;
    client
        .publish_batch((0..5).map(|n| event("orders", n)).collect())
        .await
        .unwrap();

    let refused = client.publish(event("orders", 5)).await;
    let Err(Error::Rejected { code, message }) = refused else {
        panic!("expected the publish to be refused, got {refused:?}");
    };
    assert_eq!(code, ErrorCode::QueueFull);
    assert!(message.contains("orders"), "unhelpful message: {message}");
    // A different namespace still has room.
    client.publish(event("audit", 0)).await.unwrap();

    let got = client.fetch(&["orders"], 2, Duration::ZERO).await.unwrap();
    client.ack_all(&got).await.unwrap();
    client.publish(event("orders", 5)).await.unwrap();
}

#[tokio::test]
async fn expired_events_are_never_delivered() {
    let server = TestServer::start_with(Limits {
        retention_secs: 1,
        ..Limits::default()
    })
    .await;
    let client = server.alice().await;
    client.publish(event("orders", 1)).await.unwrap();

    tokio::time::sleep(Duration::from_millis(1600)).await;
    client.publish(event("orders", 2)).await.unwrap();

    let got = client
        .fetch(&["orders"], 10, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(messages(&got), ["event 2"]);
}

/// A plain HTTP GET, returning the status line and the body.
async fn http_get(addr: SocketAddr, path: &str) -> (String, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (head.lines().next().unwrap().to_string(), body.to_string())
}

/// The value of an unlabelled or exactly-labelled metric line.
fn metric(body: &str, name: &str) -> f64 {
    body.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(' ')?.parse().ok())
        .unwrap_or_else(|| panic!("metric {name} not found in:\n{body}"))
}

#[tokio::test]
async fn the_monitoring_endpoint_reports_health_and_queue_metrics() {
    let server = TestServer::start().await;
    let client = server.alice().await;
    client
        .publish_batch((0..5).map(|n| event("orders", n)).collect())
        .await
        .unwrap();
    let got = client.fetch(&["orders"], 2, NO_WAIT).await.unwrap();
    client.ack(&got[0]).await.unwrap();
    assert!(
        Client::connect(server.config("alice", "the-wrong-token-entirely"))
            .await
            .is_err()
    );

    let (status, body) = http_get(server.metrics_addr, "/healthz").await;
    assert_eq!(
        (status.as_str(), body.as_str()),
        ("HTTP/1.1 200 OK", "ok\n")
    );

    let (status, body) = http_get(server.metrics_addr, "/metrics").await;
    assert_eq!(status, "HTTP/1.1 200 OK");
    assert_eq!(
        metric(&body, r#"h3x_queue_events{namespace="orders"}"#),
        4.0
    );
    assert_eq!(
        metric(&body, r#"h3x_queue_in_flight{namespace="orders"}"#),
        1.0
    );
    assert_eq!(
        metric(&body, r#"h3x_dead_letters{namespace="orders"}"#),
        0.0
    );
    assert!(metric(&body, r#"h3x_queue_bytes{namespace="orders"}"#) > 0.0);
    assert_eq!(metric(&body, "h3x_published_total"), 5.0);
    assert_eq!(metric(&body, "h3x_delivered_total"), 2.0);
    assert_eq!(metric(&body, "h3x_acked_total"), 1.0);
    assert_eq!(metric(&body, "h3x_auth_failures_total"), 1.0);
    assert_eq!(metric(&body, "h3x_connections"), 1.0);
    // The same text is available in-process.
    assert!(server.handle.metrics().contains("h3x_uptime_seconds"));

    let (status, _) = http_get(server.metrics_addr, "/anything-else").await;
    assert_eq!(status, "HTTP/1.1 404 Not Found");
}

#[tokio::test]
async fn changing_the_clients_takes_effect_without_a_restart() {
    let server = TestServer::start().await;
    let alice = server.alice().await;
    let bob = server.bob().await;
    alice.publish(event("orders", 1)).await.unwrap();
    bob.publish(event("billing", 1)).await.unwrap();

    // New configuration: alice's token is rotated, bob is untouched and
    // carol is new.
    let mut clients = Registry::new();
    clients.add(
        "alice",
        hash_token("alice-rotated-token-0002"),
        vec!["orders".into(), "audit".into()],
    );
    clients.add("bob", hash_token(BOB_TOKEN), vec!["billing".into()]);
    clients.add(
        "carol",
        hash_token("carol-secret-token-0003"),
        vec!["orders".into()],
    );
    server.handle.set_clients(clients);

    // bob's connection carries on undisturbed.
    bob.publish(event("billing", 2)).await.unwrap();

    // alice's open connection no longer counts, and her old token is refused.
    let stale = alice.publish(event("orders", 2)).await;
    assert!(matches!(stale, Err(Error::Auth(_))), "got {stale:?}");
    assert!(
        Client::connect(server.config("alice", ALICE_TOKEN))
            .await
            .is_err()
    );

    // The rotated token and the new client both work at once.
    let alice = Client::connect(server.config("alice", "alice-rotated-token-0002"))
        .await
        .unwrap();
    alice.publish(event("orders", 3)).await.unwrap();
    let carol = Client::connect(server.config("carol", "carol-secret-token-0003"))
        .await
        .unwrap();
    let got = carol.fetch(&["orders"], 10, NO_WAIT).await.unwrap();
    assert_eq!(messages(&got), ["event 1", "event 3"]);
}

#[tokio::test]
async fn a_new_certificate_is_served_to_new_connections_only() {
    let server = TestServer::start().await;
    let before = server.alice().await;

    let renewed = tls::self_signed(&["localhost".into(), "127.0.0.1".into()]).unwrap();
    server
        .handle
        .set_certificate(
            tls::server_crypto(
                tls::parse_certs(renewed.cert_pem.as_bytes()).unwrap(),
                tls::parse_key(renewed.key_pem.as_bytes()).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();

    // The connection made before the change keeps working.
    before.publish(event("orders", 1)).await.unwrap();

    // A new client trusting only the old certificate is now refused...
    assert!(
        Client::connect(server.config("alice", ALICE_TOKEN))
            .await
            .is_err()
    );
    // ...and one trusting the new certificate gets in.
    let config = server
        .config("alice", ALICE_TOKEN)
        .roots(Roots::Pem(renewed.cert_pem.into_bytes()));
    let after = Client::connect(config).await.unwrap();
    assert_eq!(
        after.fetch(&["orders"], 10, NO_WAIT).await.unwrap().len(),
        1
    );
}
