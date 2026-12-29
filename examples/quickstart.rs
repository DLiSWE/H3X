//! A complete producer and consumer in one file.
//!
//! Starts an in-process server on a free port with a throwaway certificate,
//! then publishes a few events and consumes them. Nothing to set up:
//!
//!     cargo run --example quickstart
//!
//! Against a real server you would skip the "server" section and point
//! `ClientConfig` at its address, CA file and your credentials.

use std::time::Duration;

use h3x::config::Limits;
use h3x::state::queue::EventQueue;
use h3x::state::registry::{Registry, hash_token};
use h3x::{Client, ClientConfig, Event, Roots, Server, tls};
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "quickstart-demo-token";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // ---- server -----------------------------------------------------------
    let cert = tls::self_signed(&["127.0.0.1".into()])?;
    let crypto = tls::server_crypto(
        tls::parse_certs(cert.cert_pem.as_bytes())?,
        tls::parse_key(cert.key_pem.as_bytes())?,
    )?;

    let mut registry = Registry::new();
    registry.add("demo", hash_token(TOKEN), vec!["orders".into()]);

    let limits = Limits::default();
    let queue = EventQueue::temporary(limits.visibility_timeout())?;
    let server = Server::bind("127.0.0.1:0".parse()?, crypto, registry, queue, limits)?;
    let addr = server.local_addr();

    let shutdown = CancellationToken::new();
    let server_task = tokio::spawn(server.run(shutdown.clone()));
    println!("server listening on {addr}");

    // ---- client -----------------------------------------------------------
    let config = ClientConfig::new(addr.to_string(), "demo", TOKEN)
        .roots(Roots::Pem(cert.cert_pem.into_bytes()))
        .namespaces(["orders"]);
    let client = Client::connect(config).await?;

    // Publish. Each call returns once the server has the event on disk.
    for n in 1..=3 {
        let event = Event::new("orders", "OrderPlaced", format!("order {n}"))
            .with_data(format!(r#"{{"order_id": {n}}}"#))
            .with_metadata("region", "eu");
        let id = client.publish(event).await?;
        println!("published {id}");
    }

    // Consume. `next` waits for an event; `ack` tells the server it is done.
    // An event that is never acked is delivered again later.
    let mut subscription = client.subscribe(&["orders"]).wait(Duration::from_secs(5));
    for _ in 0..3 {
        let event = subscription.next().await?;
        println!(
            "received  {} {}: {} {}",
            event.id,
            event.r#type,
            event.message,
            String::from_utf8_lossy(&event.data)
        );
        client.ack(&event).await?;
    }

    for stats in client.stats().await? {
        println!("{}: {} queued", stats.namespace, stats.queued);
    }

    client.close().await;
    shutdown.cancel();
    server_task.await??;
    Ok(())
}
