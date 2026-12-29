# H3X

A small, durable event queue served over QUIC, written in Rust.

Producers publish events into a namespace. The server stores them on disk and hands them, oldest first, to consumers, which acknowledge each one when it has been processed. An event that is not acknowledged is delivered again.

- **Durable**: a publish is confirmed only after the event is on disk.
- **At-least-once delivery**: unacknowledged events are redelivered, and a consumer that disconnects gives its events back at once.
- **Dead letters**: an event that keeps failing can be set aside after a set number of deliveries, then inspected, retried or deleted.
- **Bounded**: optional per-namespace size limits push back on publishers, and optional retention deletes old events.
- **Encrypted and authenticated**: TLS 1.3 over QUIC, a token per client, and each client confined to the namespaces it was granted.
- **Operable**: Prometheus metrics and a health check, clients and certificates changed without a restart, a Dockerfile.
- **One binary**: server, admin commands and a command-line client are all `h3x`. There is also a Rust client library.

It is a single-node broker. Read [Limitations](#limitations) before depending on it.

## Install

You need a [Rust toolchain](https://rustup.rs) (1.88 or newer). No other tools are required; the Protocol Buffers compiler is bundled.

```sh
cargo install --path .
```

This puts `h3x` on your path. To run it without installing, use `cargo run --release --` in place of `h3x` below.

## Quick start

Create a working setup in the current directory:

```sh
h3x init
```

This writes four files:

| File | What it is |
| --- | --- |
| `h3x.toml` | Server configuration, with one client already registered |
| `cert.pem`, `key.pem` | A self-signed TLS certificate for `localhost` |
| `.env` | That client's settings, read automatically by the `h3x` client commands |

Start the server:

```sh
h3x server
```

In a second terminal, in the same directory, publish an event and read it back:

```sh
h3x publish --type OrderPlaced --message "order 1001" --data '{"total": 42}'
h3x tail
```

`tail` prints each event and acknowledges it, then keeps waiting for more. Stop it with Ctrl+C. Other commands worth knowing:

```sh
h3x stats        # queued, in-flight and dead-letter counts for each of your namespaces
h3x dead list    # events set aside after too many failed deliveries
h3x ping         # round-trip time to the server
h3x bench        # publish and consume a burst, report throughput (needs an empty namespace)
```

Every command has `--help`.

## How delivery works

1. **Publish.** The server replies once the event is committed to disk. If the publisher gives the event an ID, publishing the same ID again in that namespace stores nothing new, so a publisher that is unsure whether a publish succeeded can simply retry.
2. **Fetch.** A consumer asks for events from one or more namespaces. Within a namespace they arrive in the order they were published. Fetched events become *in flight*: no other consumer receives them.
3. **Ack.** The consumer acknowledges each event when it is done with it, and the server deletes it.
4. **Redelivery.** An in-flight event that is not acknowledged within the visibility timeout (30 seconds by default) becomes available again. If the consumer's connection closes, its in-flight events are released immediately.

Each delivered event carries a `delivery` number: 1 the first time, 2 on the first redelivery, and so on.

The consequence is that a consumer can see the same event more than once: after a crash, a slow handler or a lost acknowledgement. Handlers must tolerate that, for example by keying their work on the event ID.

Several consumers may read the same namespace; each event goes to one of them. With more than one consumer, or after a redelivery, strict ordering is not guaranteed.

### Dead letters

By default an event is redelivered until something acknowledges it, so one event that always crashes its consumer is retried forever. Set `max_deliveries` in the server's `[limits]` to stop that: an event delivered that many times without an acknowledgement is moved to its namespace's dead letters, and the events behind it carry on.

```sh
h3x dead list                 # see what was set aside
h3x dead requeue --id <id>    # put one back for another round of deliveries
h3x dead requeue --all
h3x dead purge --all          # delete them for good
```

A consumer that disconnects or times out has used up one delivery for every event it was holding, including ones it had fetched but not yet started on. Leave some headroom: a `max_deliveries` of 5 to 10 is typical. Reading with `h3x tail --no-ack` counts as a delivery too.

### Limits and retention

- `max_namespace_events` and `max_namespace_bytes` cap what one namespace may hold. A publish that would exceed either is refused with a `QUEUE_FULL` error, and nothing already stored is dropped. Publishers should wait and retry.
- `retention_secs` deletes queued events and dead letters older than that, acknowledged or not.

All three are off (0) by default.

## Using it from Rust

Add the crate to your project (by path or git URL; it is not published on crates.io):

```toml
[dependencies]
h3x = { path = "../h3x" }
tokio = { version = "1", features = ["full"] }
```

```rust
use h3x::{Client, ClientConfig, Event, Roots};

#[tokio::main]
async fn main() -> Result<(), h3x::Error> {
    let config = ClientConfig::new("localhost:5000", "default", "the-client-token")
        .roots(Roots::File("cert.pem".into()))
        .namespaces(["orders"]);
    let client = Client::connect(config).await?;

    // Produce.
    let event = Event::new("orders", "OrderPlaced", "order 1001")
        .with_data(r#"{"total": 42}"#)
        .with_metadata("region", "eu");
    let id = client.publish(event).await?;
    println!("published {id}");

    // Consume.
    let mut subscription = client.subscribe(&["orders"]);
    loop {
        let event = subscription.next().await?;
        println!("{} {}", event.r#type, event.message);
        client.ack(&event).await?;
    }
}
```

The client reconnects and signs in again by itself when the connection drops, and a subscription keeps retrying with backoff while the server is away. `publish_batch`, `fetch` and `ack_all` handle many events per round trip, and `dead_letters`, `requeue_dead` and `purge_dead` manage dead letters.

Let `Event::new` or the server choose event IDs unless you need your own. The generated IDs are time-ordered (UUID version 7), which the server's ID index handles several times faster than random ones.

[examples/quickstart.rs](examples/quickstart.rs) is a complete program that starts a server in-process and runs a producer and a consumer against it:

```sh
cargo run --example quickstart
```

## Server configuration

`h3x server` reads `h3x.toml` from the current directory, or the file given with `--config` or `H3X_CONFIG`. Paths in the file are relative to the file. Unknown keys are an error.

```toml
listen = "127.0.0.1:5000"   # UDP. Use "0.0.0.0:5000" to accept remote clients.
data_dir = "data"           # the database is data/h3x.redb

[tls]
cert = "cert.pem"           # certificate chain, leaf first
key = "key.pem"

[limits]
max_connections = 1024
max_streams_per_connection = 64
idle_timeout_secs = 60
visibility_timeout_secs = 30   # unacked events are redelivered after this
max_fetch_wait_secs = 30       # longest a fetch may wait for events
shutdown_grace_secs = 5        # time given to requests in progress on shutdown
max_deliveries = 0             # deliveries before an event becomes a dead letter; 0 = no limit
max_namespace_events = 0       # most events per namespace; 0 = unlimited
max_namespace_bytes = 0        # most bytes per namespace; 0 = unlimited
retention_secs = 0             # delete events older than this; 0 = keep until acked

[storage]
sync_publish = true            # see "Durability and speed" below

[metrics]                      # optional; leave out for no monitoring endpoint
listen = "127.0.0.1:9090"

[[clients]]
id = "billing"
token_sha256 = "…"             # from `h3x token`
namespaces = ["orders", "invoices"]
```

### Clients and tokens

Each `[[clients]]` entry is one credential and the namespaces it may publish to and read from. To add one:

```sh
h3x token
```

prints a new random token and its SHA-256. Put the hash in the config as `token_sha256` and give the token to the client. The server notices the change within a few seconds; no restart is needed. Storing the hash means the config file does not contain anything a reader could sign in with. (`token = "…"` with the plain token, at least 16 characters, is accepted too.)

Namespaces and event IDs may be up to 128 characters. Namespaces use letters, digits and `. _ : -`.

### TLS

`h3x init` creates a self-signed certificate, and clients are told to trust exactly that certificate with `--ca cert.pem` (`H3X_CA`). Use `h3x init --host queue.example.com` to include the name or address remote clients will connect to.

With a certificate from a public CA, clients need no `--ca`: they trust the usual web roots by default.

### Changing the configuration while running

The server re-reads its config file and certificate files when they change (it checks every two seconds, and on `SIGHUP` on Unix). Two things are applied live:

- **Clients.** New clients can connect at once. A connection whose client was removed, or whose token or namespaces were changed, is made to sign in again with the new credentials.
- **The certificate.** New connections get the new certificate; existing ones are not disturbed. A renewal tool only has to replace the files.

Every other setting needs a restart, and the server logs a warning naming the ones that changed. If the new file is invalid, the server logs the error and keeps running on what it had.

### Durability and speed

With `sync_publish = true`, the default, a publish is confirmed only after a disk sync, so a confirmed event survives a crash or power loss. Publishers running at the same time, and batches, share syncs; a single publisher sending one event at a time is limited by how fast the disk syncs.

With `sync_publish = false`, a publish is confirmed once written and reaches the disk within about 50 ms. That is several times faster for one-at-a-time publishers. The cost is that if the server process is killed or the machine loses power, the events confirmed in those last milliseconds can be lost. A normal shutdown loses nothing.

Acknowledgements are never synced one by one in either mode: losing one in a crash only means the event is delivered again.

## Client settings

The `publish`, `tail`, `ping`, `stats` and `bench` commands take these as flags or environment variables. A `.env` file in the current directory is loaded automatically.

| Flag | Variable | Meaning |
| --- | --- | --- |
| `--addr` | `H3X_ADDR` | Server as `host:port` (default `127.0.0.1:5000`) |
| `--ca` | `H3X_CA` | PEM file with the CA or self-signed certificate to trust |
| `--server-name` | `H3X_SERVER_NAME` | Name the certificate must match, if not the host in `--addr` |
| `--client-id` | `H3X_CLIENT_ID` | Client ID from the server config |
| `--token` | `H3X_CLIENT_TOKEN` | The client's token. Prefer the variable: flags are visible in the process list |
| `-n`, `--namespace` | `H3X_CLIENT_NAMESPACE` | Namespace to use |

Useful options: `publish --id` (for safe retries), `--data-file`, `--meta key=value`; `tail --json` (one JSON object per line), `--count N` (exit after N events), `--no-ack` (look without consuming).

## Running it

- **Network.** QUIC runs over UDP. Open the listen port for UDP in firewalls and security groups.
- **Shutdown.** On Ctrl+C or SIGTERM the server stops accepting work, lets requests in progress finish (up to `shutdown_grace_secs`), and closes. Killing it outright loses nothing that was confirmed to a publisher.
- **Logs** go to standard error. Set `H3X_LOG` to `debug`, `info` (the default), `warn` or `error`.
- **Monitoring.** With a `[metrics]` section, the server answers plain HTTP on that address: `/metrics` in the Prometheus text format and `/healthz` (200 while serving, 503 while shutting down). Metrics cover queue depth, in-flight events, bytes and dead letters per namespace, plus totals for published, delivered, redelivered, acknowledged, dead-lettered, expired and refused events, authentication failures and open connections. The endpoint has no authentication and shows namespace names, so keep it on a loopback or private address.
- **Backups.** Stop the server and copy `data/h3x.redb`.
- **One server per data directory.** A second server pointed at the same database refuses to start.
- **Sizes.** A single event may be up to about 4 MiB.

### Docker

```sh
docker build -t h3x .
docker volume create h3x-data
docker run --rm -v h3x-data:/var/lib/h3x h3x init --listen 0.0.0.0:5000 --host queue.example.com
docker run -d --name h3x -p 5000:5000/udp -v h3x-data:/var/lib/h3x h3x
```

The first `run` writes the config, certificate and client settings into the volume; the second starts the server. Note the `/udp` on the port. `docker stop` shuts the server down cleanly. To try it from inside the container: `docker exec h3x h3x publish --message hello`.

## Protocol

Clients open a QUIC connection with ALPN `h3x/1`. Each request is one Protocol Buffers `Frame`, length-prefixed, on its own bidirectional stream, and gets exactly one `Frame` in reply. The first request on a connection must be `AUTH`. The messages and the request/reply table are in [proto/h3x.proto](proto/h3x.proto), which is all another language needs to implement a client.

## Development

```sh
cargo test                                  # unit, end-to-end and CLI tests
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The end-to-end tests in [tests/e2e.rs](tests/e2e.rs) run a real server and real clients over the loopback interface; [tests/cli.rs](tests/cli.rs) drives the built binary the way a new user would.

| Path | Contents |
| --- | --- |
| `proto/h3x.proto` | Wire format |
| `src/protocol/` | Generated messages, framing, validation |
| `src/state/queue.rs` | The durable queue |
| `src/state/registry.rs` | Clients, tokens and sessions |
| `src/server/` | Connection handling, request handlers, metrics endpoint |
| `src/client/` | Client library |
| `src/config.rs`, `src/tls.rs` | Configuration and TLS setup |
| `src/main.rs` | The `h3x` command |

## Limitations

- **Single node.** There is no replication or failover. If the machine or its disk is lost, so are the queued events.
- **Throughput.** Measured on the development machine (Windows, SSD, 256-byte events, one client; see `h3x bench`):

  | | Publish | Consume |
  | --- | --- | --- |
  | 500 events per request | about 63,000/s | about 137,000/s |
  | One event per request | about 600/s | about 2,400/s |
  | One event per request, `sync_publish = false` | about 2,600/s | about 1,800/s |

  One-at-a-time publishing with the default settings is limited by disk syncs. Event IDs you choose yourself, if they are random rather than roughly increasing, make publishing and acknowledging several times slower once the queue is large.
- **In-flight state and delivery counts are in memory.** After a server restart, every unacknowledged event is immediately available again and its delivery count starts from zero.
- **Dead-lettering is coarse.** A delivery is counted when an event is handed to a consumer, so events a crashed consumer was holding but had not started on are counted too.
- **No ordering guarantee across redeliveries or multiple consumers**, and no fan-out: each event goes to one consumer.
- **Most settings need a restart.** Only clients and the certificate are reloaded live.
- **TLS has no post-quantum key exchange.** The crypto backend is `ring`, chosen because it builds with nothing but a Rust toolchain; the alternative needs extra build tools on Windows.
- **Databases from earlier versions** of this project (the `sled` format) are not read.

## License

MIT
