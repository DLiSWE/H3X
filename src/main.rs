//! The `h3x` command: run a server, and publish to or consume from one.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use tokio_util::sync::CancellationToken;

use h3x::state::registry::{hash_token, to_hex};
use h3x::{Client, ClientConfig, Config, Event, Roots, Server, tls};

#[derive(Parser)]
#[command(
    name = "h3x",
    version,
    about = "A small, durable event queue served over QUIC"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a ready-to-run setup: config file, TLS certificate and client settings
    Init(InitArgs),
    /// Run the server
    Server {
        /// Path to the config file
        #[arg(short, long, env = "H3X_CONFIG", default_value = "h3x.toml")]
        config: PathBuf,
    },
    /// Generate a random client token and its SHA-256 for the config file
    Token,
    /// Publish one event
    Publish(PublishArgs),
    /// Print events as they arrive, acknowledging each one
    Tail(TailArgs),
    /// Measure round-trip time to the server
    Ping {
        #[command(flatten)]
        conn: ConnArgs,
        /// Number of pings to send
        #[arg(short, long, default_value_t = 4)]
        count: u32,
    },
    /// Show how many events are queued in each of your namespaces
    Stats {
        #[command(flatten)]
        conn: ConnArgs,
    },
    /// Inspect, retry or delete dead letters: events that were delivered the
    /// server's max_deliveries times without being acknowledged
    Dead {
        #[command(subcommand)]
        action: DeadAction,
    },
    /// Publish then consume a burst of events and report throughput
    Bench(BenchArgs),
}

#[derive(Subcommand)]
enum DeadAction {
    /// Print dead letters, oldest first, leaving them where they are
    List {
        #[command(flatten)]
        target: DeadArgs,
        /// Print one JSON object per line
        #[arg(long)]
        json: bool,
        /// Show at most this many
        #[arg(short, long, default_value_t = 100)]
        limit: u32,
    },
    /// Put dead letters back in their queue for another round of deliveries
    Requeue {
        #[command(flatten)]
        target: DeadArgs,
        #[command(flatten)]
        which: DeadSelection,
    },
    /// Delete dead letters for good
    Purge {
        #[command(flatten)]
        target: DeadArgs,
        #[command(flatten)]
        which: DeadSelection,
    },
}

#[derive(Args)]
struct DeadArgs {
    #[command(flatten)]
    conn: ConnArgs,
    /// Namespace whose dead letters to act on
    #[arg(short, long, env = "H3X_CLIENT_NAMESPACE")]
    namespace: String,
}

#[derive(Args)]
#[group(required = true, multiple = false)]
struct DeadSelection {
    /// ID of a dead letter to act on (repeatable)
    #[arg(long = "id")]
    ids: Vec<String>,
    /// Act on every dead letter in the namespace
    #[arg(long)]
    all: bool,
}

#[derive(Args)]
struct InitArgs {
    /// Directory to create the files in
    #[arg(long, default_value = ".")]
    dir: PathBuf,
    /// Address the server will listen on. Use 0.0.0.0:5000 to accept remote clients
    #[arg(long, default_value = "127.0.0.1:5000")]
    listen: SocketAddr,
    /// Extra host name or IP address clients will connect to (repeatable).
    /// localhost, 127.0.0.1 and ::1 are always included
    #[arg(long = "host")]
    hosts: Vec<String>,
    /// ID of the first client
    #[arg(long, default_value = "default")]
    client_id: String,
    /// Namespace the first client may use
    #[arg(long, default_value = "default")]
    namespace: String,
    /// Overwrite existing files
    #[arg(long)]
    force: bool,
}

/// How to reach the server. Every option can also come from the environment
/// or a `.env` file.
#[derive(Args)]
struct ConnArgs {
    /// Server address as host:port
    #[arg(long, env = "H3X_ADDR", default_value = "127.0.0.1:5000")]
    addr: String,
    /// PEM file with the CA (or self-signed server certificate) to trust.
    /// Without it, the public web CAs are trusted
    #[arg(long, env = "H3X_CA")]
    ca: Option<PathBuf>,
    /// Name the server certificate must match, if different from the host in --addr
    #[arg(long, env = "H3X_SERVER_NAME")]
    server_name: Option<String>,
    /// Client ID registered on the server
    #[arg(long, env = "H3X_CLIENT_ID")]
    client_id: String,
    /// Client token. Prefer the environment variable to the flag, which is
    /// visible to other users in the process list
    #[arg(long, env = "H3X_CLIENT_TOKEN", hide_env_values = true)]
    token: String,
}

impl ConnArgs {
    async fn connect(&self) -> Result<Client> {
        let mut config = ClientConfig::new(&self.addr, &self.client_id, &self.token);
        if let Some(ca) = &self.ca {
            config = config.roots(Roots::File(ca.clone()));
        }
        if let Some(name) = &self.server_name {
            config = config.server_name(name);
        }
        Ok(Client::connect(config).await?)
    }
}

#[derive(Args)]
struct PublishArgs {
    #[command(flatten)]
    conn: ConnArgs,
    /// Namespace to publish to
    #[arg(short, long, env = "H3X_CLIENT_NAMESPACE")]
    namespace: String,
    /// Event type, e.g. OrderPlaced
    #[arg(short = 't', long = "type", default_value = "Event")]
    kind: String,
    /// Short human-readable description
    #[arg(short, long, default_value = "")]
    message: String,
    /// Payload as text
    #[arg(long, conflicts_with = "data_file")]
    data: Option<String>,
    /// Read the payload from this file
    #[arg(long)]
    data_file: Option<PathBuf>,
    /// Metadata as key=value (repeatable)
    #[arg(long = "meta", value_parser = parse_key_value)]
    metadata: Vec<(String, String)>,
    /// Event ID. Publishing the same ID twice stores it once. Random if omitted
    #[arg(long)]
    id: Option<String>,
}

#[derive(Args)]
struct TailArgs {
    #[command(flatten)]
    conn: ConnArgs,
    /// Namespace to read from (repeatable)
    #[arg(
        short,
        long = "namespace",
        env = "H3X_CLIENT_NAMESPACE",
        required = true
    )]
    namespaces: Vec<String>,
    /// Print one JSON object per line
    #[arg(long)]
    json: bool,
    /// Do not acknowledge events: they stay queued and are delivered again
    /// after the server's visibility timeout. Each look still counts as a
    /// delivery towards the server's max_deliveries
    #[arg(long)]
    no_ack: bool,
    /// Exit after this many events
    #[arg(short, long)]
    count: Option<u64>,
}

#[derive(Args)]
struct BenchArgs {
    #[command(flatten)]
    conn: ConnArgs,
    /// Namespace to use. It must be empty: the benchmark consumes everything in it
    #[arg(short, long, env = "H3X_CLIENT_NAMESPACE")]
    namespace: String,
    /// Number of events
    #[arg(long, default_value_t = 10_000)]
    events: usize,
    /// Payload bytes per event
    #[arg(long, default_value_t = 256)]
    size: usize,
    /// Events per request
    #[arg(long, default_value_t = 200)]
    batch: usize,
}

fn parse_key_value(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some((key, value)) if !key.is_empty() => Ok((key.to_string(), value.to_string())),
        _ => Err(format!("expected key=value, got {s:?}")),
    }
}

#[tokio::main]
async fn main() {
    // Settings may live in a .env file in this directory or one above it.
    // A missing file is normal; one that cannot be parsed is worth knowing about.
    if let Err(e) = dotenvy::dotenv()
        && !e.not_found()
    {
        eprintln!("warning: ignoring .env file: {e}");
    }
    let cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("H3X_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    if let Err(e) = run(cli.command).await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

async fn run(command: Command) -> Result<()> {
    match command {
        Command::Init(args) => init(args),
        Command::Server { config } => server(&config).await,
        Command::Token => {
            let token = new_token();
            println!("token:        {token}");
            println!("token_sha256: {}", to_hex(&hash_token(&token)));
            println!();
            println!("Put token_sha256 in the server's config and give the token to the client.");
            Ok(())
        }
        Command::Publish(args) => publish(args).await,
        Command::Tail(args) => tail(args).await,
        Command::Ping { conn, count } => {
            let client = conn.connect().await?;
            for seq in 1..=count {
                let rtt = client.ping().await?;
                println!(
                    "pong from {} seq={seq} time={:.2}ms",
                    conn.addr,
                    rtt.as_secs_f64() * 1000.0
                );
                if seq < count {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
            client.close().await;
            Ok(())
        }
        Command::Stats { conn } => {
            let client = conn.connect().await?;
            let stats = client.stats().await?;
            let width = stats
                .iter()
                .map(|s| s.namespace.len())
                .max()
                .unwrap_or(0)
                .max(9);
            println!(
                "{:width$}  {:>8}  {:>9}  {:>6}  {:>10}",
                "NAMESPACE", "QUEUED", "IN FLIGHT", "DEAD", "SIZE"
            );
            for s in stats {
                println!(
                    "{:width$}  {:>8}  {:>9}  {:>6}  {:>10}",
                    s.namespace,
                    s.queued,
                    s.in_flight,
                    s.dead,
                    human_bytes(s.bytes)
                );
            }
            client.close().await;
            Ok(())
        }
        Command::Dead { action } => dead(action).await,
        Command::Bench(args) => bench(args).await,
    }
}

async fn dead(action: DeadAction) -> Result<()> {
    match action {
        DeadAction::List {
            target,
            json,
            limit,
        } => {
            let client = target.conn.connect().await?;
            let events = client.dead_letters(&target.namespace, limit).await?;
            for event in &events {
                if json {
                    println!("{}", event_json(event));
                } else {
                    println!("{}", event_line(event));
                }
            }
            if events.is_empty() && !json {
                println!("no dead letters in {:?}", target.namespace);
            }
            client.close().await;
        }
        DeadAction::Requeue { target, which } => {
            let client = target.conn.connect().await?;
            let moved = client.requeue_dead(&target.namespace, &which.ids).await?;
            println!("requeued {moved} dead letter(s) in {:?}", target.namespace);
            client.close().await;
        }
        DeadAction::Purge { target, which } => {
            let client = target.conn.connect().await?;
            let deleted = client.purge_dead(&target.namespace, &which.ids).await?;
            println!("deleted {deleted} dead letter(s) in {:?}", target.namespace);
            client.close().await;
        }
    }
    Ok(())
}

/// A byte count as a short human-readable size.
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// A 256-bit random token as hex.
fn new_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn write_new(path: &Path, contents: &str, force: bool) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "{} already exists (use --force to overwrite)",
            path.display()
        );
    }
    std::fs::write(path, contents).with_context(|| format!("cannot write {}", path.display()))
}

fn init(args: InitArgs) -> Result<()> {
    if !h3x::protocol::valid_namespace(&args.namespace) {
        bail!(
            "invalid namespace {:?} (use 1 to 128 of A-Z a-z 0-9 . _ : -)",
            args.namespace
        );
    }
    if args.client_id.is_empty() || args.client_id.contains(['"', '\\', '\n']) {
        bail!("invalid client id {:?}", args.client_id);
    }

    std::fs::create_dir_all(&args.dir)
        .with_context(|| format!("cannot create {}", args.dir.display()))?;
    let dir = args
        .dir
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", args.dir.display()))?;
    // Windows canonical paths carry a `\\?\` prefix that other tools reject.
    let dir = PathBuf::from(dir.to_string_lossy().trim_start_matches(r"\\?\"));

    let config_path = dir.join("h3x.toml");
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    let env_path = dir.join(".env");

    for path in [&config_path, &cert_path, &key_path] {
        if path.exists() && !args.force {
            bail!(
                "{} already exists (use --force to overwrite)",
                path.display()
            );
        }
    }

    let mut hosts = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    for host in args.hosts {
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    let cert = tls::self_signed(&hosts)?;
    let token = new_token();

    let config = format!(
        r#"# H3X server configuration. Paths are relative to this file.

# UDP address to listen on. Use "0.0.0.0:5000" to accept remote clients.
listen = "{listen}"

# Where the event database lives.
data_dir = "data"

[tls]
# Certificate chain (leaf first) and private key, PEM.
# `h3x init` generated a self-signed pair valid for: {hosts}
# For production, use a certificate from your CA; clients then need no --ca.
cert = "cert.pem"
key = "key.pem"

[limits]
max_connections = 1024
max_streams_per_connection = 64
idle_timeout_secs = 60
# A fetched event that is not acked within this time is delivered again.
visibility_timeout_secs = 30
max_fetch_wait_secs = 30
shutdown_grace_secs = 5
# An event delivered this many times without an ack is set aside as a dead
# letter (see `h3x dead --help`) instead of being delivered again.
# 0 = redeliver forever.
max_deliveries = 0
# Most events and bytes one namespace may hold; publishes beyond either are
# refused until consumers catch up. 0 = unlimited.
max_namespace_events = 0
max_namespace_bytes = 0
# Queued events and dead letters older than this are deleted. 0 = keep.
retention_secs = 0

[storage]
# true: a publish is confirmed only once it is on disk.
# false: confirmed once written, on disk within about 50 ms. Much faster for
# publishers that send one event at a time, but a crash or power loss can
# drop the last few milliseconds of confirmed events.
sync_publish = true

# Uncomment for an HTTP monitoring endpoint: Prometheus metrics at /metrics
# and a health check at /healthz. It has no authentication, so keep it on a
# loopback or private address.
# [metrics]
# listen = "127.0.0.1:9090"

# One entry per client. Generate credentials with `h3x token`.
# Changes to the clients, and to the certificate files, are picked up within
# a few seconds without a restart; everything else needs one.
[[clients]]
id = "{client_id}"
# SHA-256 of the client's token, so the token itself is not stored here.
# (`token = "..."` with the plain token also works.)
token_sha256 = "{token_hash}"
namespaces = ["{namespace}"]
"#,
        listen = args.listen,
        hosts = hosts.join(", "),
        client_id = args.client_id,
        token_hash = to_hex(&hash_token(&token)),
        namespace = args.namespace,
    );

    write_new(&cert_path, &cert.cert_pem, args.force)?;
    write_new(&key_path, &cert.key_pem, args.force)?;
    restrict_to_owner(&key_path);
    write_new(&config_path, &config, args.force)?;

    let client_addr = if args.listen.ip().is_unspecified() {
        format!("127.0.0.1:{}", args.listen.port())
    } else {
        args.listen.to_string()
    };
    let env = format!(
        "H3X_ADDR={client_addr}\nH3X_CA=\"{}\"\nH3X_CLIENT_ID=\"{}\"\nH3X_CLIENT_TOKEN={token}\nH3X_CLIENT_NAMESPACE={}\n",
        // Forward slashes: backslashes are escape characters in .env files,
        // and Windows accepts either.
        cert_path.to_string_lossy().replace('\\', "/"),
        args.client_id,
        args.namespace,
    );

    println!("Created:");
    println!("  {}  server configuration", config_path.display());
    println!(
        "  {}  self-signed certificate ({})",
        cert_path.display(),
        hosts.join(", ")
    );
    println!(
        "  {}  its private key - keep this secret",
        key_path.display()
    );

    if env_path.exists() && !args.force {
        println!();
        println!(
            "{} already exists, so it was left alone.",
            env_path.display()
        );
        println!("Client commands need these settings (in that file or the environment):");
        println!();
        print!("{env}");
    } else {
        std::fs::write(&env_path, &env)
            .with_context(|| format!("cannot write {}", env_path.display()))?;
        restrict_to_owner(&env_path);
        println!(
            "  {}  client settings, including the client token",
            env_path.display()
        );
    }

    println!();
    println!("Next, from {}:", dir.display());
    println!("  h3x server                                  start the server");
    println!("  h3x publish -t Greeting -m \"hello world\"    publish an event");
    println!("  h3x tail                                    watch events arrive");
    Ok(())
}

/// Make a secret file readable only by its owner, where the OS supports it.
fn restrict_to_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

async fn server(config_path: &Path) -> Result<()> {
    if !config_path.exists() {
        bail!(
            "config file {} not found. Run `h3x init` to create one, or pass --config",
            config_path.display()
        );
    }
    let config = Config::load(config_path)?;
    let server = Server::from_config(&config)?;

    let shutdown = CancellationToken::new();
    tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            shutdown_signal().await;
            shutdown.cancel();
        }
    });
    tokio::spawn(watch_config(
        config_path.to_path_buf(),
        config,
        server.handle(),
        shutdown.clone(),
    ));

    server.run(shutdown).await
}

/// How often the config file and certificate are checked for changes.
const RELOAD_POLL: Duration = Duration::from_secs(2);

/// Size and modification time of the files a reload reads, to notice changes.
fn fingerprint(config_path: &Path, config: &Config) -> Vec<Option<(u64, std::time::SystemTime)>> {
    [config_path, &config.tls.cert, &config.tls.key]
        .into_iter()
        .map(|path| {
            let meta = std::fs::metadata(path).ok()?;
            Some((meta.len(), meta.modified().ok()?))
        })
        .collect()
}

/// Apply changes to the clients and the certificate while the server runs:
/// whenever the config file or certificate files change, and on SIGHUP.
async fn watch_config(
    config_path: PathBuf,
    mut running: Config,
    handle: h3x::ServerHandle,
    shutdown: CancellationToken,
) {
    let mut seen = fingerprint(&config_path, &running);
    loop {
        let asked = tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = reload_signal() => true,
            _ = tokio::time::sleep(RELOAD_POLL) => false,
        };
        let now = fingerprint(&config_path, &running);
        if !asked && now == seen {
            continue;
        }
        seen = now;

        let reloaded = Config::load(&config_path)
            .and_then(|new| handle.reload(&running, &new).map(|restart| (new, restart)));
        match reloaded {
            Ok((new, restart_only)) => {
                tracing::info!(clients = new.clients.len(), "configuration reloaded");
                if !restart_only.is_empty() {
                    tracing::warn!(
                        settings = restart_only.join(", "),
                        "these settings changed but only take effect after a restart"
                    );
                }
                // What is now in effect: the new clients and certificate,
                // everything else as it was at start-up.
                running.clients = new.clients;
                running.tls = new.tls;
                seen = fingerprint(&config_path, &running);
            }
            Err(e) => {
                tracing::error!(
                    "could not reload the configuration; keeping the current one: {e:#}"
                );
            }
        }
    }
}

/// Resolves when the operator asks for a reload (SIGHUP). Never, where
/// there is no such signal.
async fn reload_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::hangup()) {
            Ok(mut hangup) => {
                hangup.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    }
    #[cfg(not(unix))]
    std::future::pending::<()>().await
}

/// Resolves on Ctrl+C, or on SIGTERM where that exists.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).expect("can listen for SIGTERM");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn publish(args: PublishArgs) -> Result<()> {
    let data = match (&args.data, &args.data_file) {
        (Some(text), _) => text.clone().into_bytes(),
        (None, Some(path)) => {
            std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?
        }
        (None, None) => Vec::new(),
    };

    let mut event = Event::new(&args.namespace, &args.kind, &args.message).with_data(data);
    if let Some(id) = args.id {
        event.id = id;
    }
    for (key, value) in args.metadata {
        event = event.with_metadata(key, value);
    }

    let client = args.conn.connect().await?;
    let id = client.publish(event).await?;
    client.close().await;
    println!("{id}");
    Ok(())
}

async fn tail(args: TailArgs) -> Result<()> {
    let client = args.conn.connect().await?;
    let mut subscription = client.subscribe(&args.namespaces);
    let mut seen = 0u64;

    loop {
        if let Some(count) = args.count {
            // Do not take more from the queue than will be printed.
            subscription.set_batch((count - seen).min(32) as u32);
        }
        let event = tokio::select! {
            event = subscription.next() => event?,
            _ = tokio::signal::ctrl_c() => break,
        };

        if args.json {
            println!("{}", event_json(&event));
        } else {
            println!("{}", event_line(&event));
        }
        if !args.no_ack {
            client.ack(&event).await?;
        }

        seen += 1;
        if args.count.is_some_and(|count| seen >= count) {
            break;
        }
    }

    client.close().await;
    Ok(())
}

fn event_line(event: &Event) -> String {
    let mut line = format!(
        "{} [{}] {}: {}",
        rfc3339(event.timestamp),
        event.namespace,
        event.r#type,
        event.message
    );
    if !event.data.is_empty() {
        match std::str::from_utf8(&event.data) {
            Ok(text) => line.push_str(&format!("  data={text}")),
            Err(_) => line.push_str(&format!("  data=<{} bytes>", event.data.len())),
        }
    }
    let mut metadata: Vec<_> = event.metadata.iter().collect();
    metadata.sort();
    for (key, value) in metadata {
        line.push_str(&format!("  {key}={value}"));
    }
    line.push_str(&format!("  id={}", event.id));
    if event.delivery > 1 {
        line.push_str(&format!("  delivery={}", event.delivery));
    }
    line
}

fn event_json(event: &Event) -> String {
    let mut object = serde_json::json!({
        "id": event.id,
        "namespace": event.namespace,
        "type": event.r#type,
        "message": event.message,
        "timestamp": event.timestamp,
        "metadata": event.metadata,
        "received_ms": event.received_ms,
        "delivery": event.delivery,
    });
    // Text payloads are shown as text; anything else as hex.
    match std::str::from_utf8(&event.data) {
        Ok(text) => object["data"] = text.into(),
        Err(_) => object["data_hex"] = to_hex(&event.data).into(),
    }
    object.to_string()
}

/// Format Unix seconds as an RFC 3339 UTC timestamp.
fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let time = secs.rem_euclid(86_400);

    // Days since the epoch to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);

    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3600,
        time % 3600 / 60,
        time % 60
    )
}

async fn bench(args: BenchArgs) -> Result<()> {
    if args.events == 0 || args.batch == 0 {
        bail!("--events and --batch must be at least 1");
    }
    let client = args.conn.connect().await?;

    let queued = client
        .stats()
        .await?
        .into_iter()
        .find(|s| s.namespace == args.namespace)
        .map(|s| s.queued);
    match queued {
        None => bail!(
            "this client is not authorized for namespace {:?}",
            args.namespace
        ),
        Some(0) => {}
        Some(n) => bail!(
            "namespace {:?} holds {n} event(s); the benchmark would consume them. Use an empty namespace",
            args.namespace
        ),
    }

    let payload = vec![b'x'; args.size];
    println!(
        "{} events, {} byte payload, {} per request, against {}",
        args.events, args.size, args.batch, args.conn.addr
    );

    let started = Instant::now();
    let mut sent = 0usize;
    while sent < args.events {
        let n = args.batch.min(args.events - sent);
        let batch = (0..n)
            .map(|_| Event::new(&args.namespace, "Bench", "").with_data(payload.clone()))
            .collect();
        client.publish_batch(batch).await?;
        sent += n;
    }
    report("publish", args.events, started.elapsed());

    let started = Instant::now();
    let mut received = 0usize;
    while received < args.events {
        let batch = client
            .fetch(
                &[&args.namespace],
                args.batch as u32,
                Duration::from_secs(5),
            )
            .await?;
        if batch.is_empty() {
            bail!("only {received} of {} events came back", args.events);
        }
        client.ack_all(&batch).await?;
        received += batch.len();
    }
    report("consume", received, started.elapsed());

    client.close().await;
    Ok(())
}

fn report(what: &str, events: usize, elapsed: Duration) {
    println!(
        "{what}: {events} events in {:.2}s ({:.0} events/s)",
        elapsed.as_secs_f64(),
        events as f64 / elapsed.as_secs_f64().max(f64::EPSILON)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn timestamps_format_as_rfc3339() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_735_689_599), "2024-12-31T23:59:59Z");
        assert_eq!(rfc3339(-1), "1969-12-31T23:59:59Z");
    }

    #[test]
    fn key_value_parsing() {
        assert_eq!(parse_key_value("a=b").unwrap(), ("a".into(), "b".into()));
        assert_eq!(
            parse_key_value("a=b=c").unwrap(),
            ("a".into(), "b=c".into())
        );
        assert_eq!(parse_key_value("a=").unwrap(), ("a".into(), "".into()));
        assert!(parse_key_value("novalue").is_err());
        assert!(parse_key_value("=b").is_err());
    }

    #[test]
    fn event_rendering() {
        let mut event = Event::new("orders", "OrderPlaced", "order 42")
            .with_data(*b"{\"n\":1}")
            .with_metadata("region", "eu");
        event.id = "abc".into();
        event.timestamp = 0;

        assert_eq!(
            event_line(&event),
            "1970-01-01T00:00:00Z [orders] OrderPlaced: order 42  data={\"n\":1}  region=eu  id=abc"
        );

        let json: serde_json::Value = serde_json::from_str(&event_json(&event)).unwrap();
        assert_eq!(json["type"], "OrderPlaced");
        assert_eq!(json["data"], "{\"n\":1}");
        assert_eq!(json["metadata"]["region"], "eu");

        event.data = vec![0xff, 0x00];
        let json: serde_json::Value = serde_json::from_str(&event_json(&event)).unwrap();
        assert_eq!(json["data_hex"], "ff00");
        assert!(event_line(&event).contains("data=<2 bytes>"));
    }

    #[test]
    fn generated_tokens_are_long_and_distinct() {
        let (a, b) = (new_token(), new_token());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }
}
