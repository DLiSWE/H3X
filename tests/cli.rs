//! Drives the real `h3x` binary the way a user would: init, start the server,
//! publish, tail, and survive the server being killed.

use std::io::{BufRead, BufReader};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_h3x");

/// A scratch directory that is removed when the test ends.
struct Workspace(PathBuf);

impl Workspace {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("h3x-cli-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `h3x` run in `dir`, with no H3X_* settings leaking in from the developer's
/// own environment: everything must come from the files `init` wrote.
fn h3x(dir: &Path) -> Command {
    let mut command = Command::new(BIN);
    command.current_dir(dir);
    for (name, _) in std::env::vars() {
        if name.starts_with("H3X_") {
            command.env_remove(name);
        }
    }
    command
}

fn run(dir: &Path, args: &[&str]) -> Output {
    h3x(dir).args(args).output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

/// Run a command that must succeed and return its stdout.
fn ok(dir: &Path, args: &[&str]) -> String {
    let output = run(dir, args);
    assert!(
        output.status.success(),
        "`h3x {}` failed:\n{}",
        args.join(" "),
        stderr(&output)
    );
    stdout(&output)
}

/// A UDP port for a test server.
///
/// Asking the OS for "any free port" and then releasing it is not safe here:
/// the clients these tests run get their own ports from the same pool, and
/// one of them can take the port before the server binds it. So ports come
/// from a range the OS does not hand out by itself, each used at most once
/// per test run.
fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(0);
    const BASE: u16 = 20_000;
    const SPAN: u16 = 10_000;

    let start = (std::process::id() % u32::from(SPAN)) as u16;
    loop {
        let offset = NEXT.fetch_add(1, Ordering::Relaxed);
        let port = BASE + (start.wrapping_add(offset.wrapping_mul(7))) % SPAN;
        if UdpSocket::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

/// A running `h3x server`, killed (not shut down) when dropped.
struct ServerProcess(Child);

impl ServerProcess {
    /// Start the server and wait until it reports that it is listening.
    fn start(dir: &Path) -> Self {
        let mut child = h3x(dir)
            .arg("server")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let log = BufReader::new(child.stderr.take().unwrap());
        let (ready, is_ready) = mpsc::channel();
        std::thread::spawn(move || {
            let mut seen = String::new();
            for line in log.lines().map_while(Result::ok) {
                seen.push_str(&line);
                seen.push('\n');
                if line.contains("server listening") {
                    let _ = ready.send(Ok(()));
                    // Keep draining so the server never blocks on a full pipe.
                    continue;
                }
            }
            let _ = ready.send(Err(seen));
        });

        match is_ready.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(())) => Self(child),
            Ok(Err(log)) => panic!("server exited before listening:\n{log}"),
            Err(_) => panic!("server did not start listening in time"),
        }
    }

    fn kill(mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn init(dir: &Path, port: u16) {
    let listen = format!("127.0.0.1:{port}");
    let out = ok(
        dir,
        &[
            "init",
            "--listen",
            &listen,
            "--namespace",
            "orders",
            "--client-id",
            "shop",
        ],
    );
    assert!(out.contains("h3x.toml"), "{out}");
    for file in ["h3x.toml", "cert.pem", "key.pem", ".env"] {
        assert!(dir.join(file).exists(), "{file} was not created");
    }
}

#[test]
fn a_new_user_can_init_serve_publish_and_tail() {
    let workspace = Workspace::new("walkthrough");
    let dir = workspace.0.as_path();
    init(dir, free_port());

    // The server config holds a hash, never the token itself.
    let env = std::fs::read_to_string(dir.join(".env")).unwrap();
    let token = env
        .lines()
        .find_map(|line| line.strip_prefix("H3X_CLIENT_TOKEN="))
        .unwrap();
    assert!(
        !std::fs::read_to_string(dir.join("h3x.toml"))
            .unwrap()
            .contains(token)
    );

    // init refuses to clobber an existing setup.
    let again = run(dir, &["init"]);
    assert!(!again.status.success());
    assert!(stderr(&again).contains("already exists"));

    let _server = ServerProcess::start(dir);

    let first = ok(
        dir,
        &[
            "publish",
            "-t",
            "OrderPlaced",
            "-m",
            "order 1",
            "--data",
            "{\"total\":12.5}",
            "--meta",
            "region=eu",
        ],
    );
    assert_eq!(first.len(), 36, "expected a UUID, got {first:?}");
    assert_eq!(
        ok(dir, &["publish", "-m", "order 2", "--id", "second"]),
        "second"
    );
    // Same ID again: accepted, stored once.
    assert_eq!(
        ok(dir, &["publish", "-m", "order 2 retry", "--id", "second"]),
        "second"
    );

    let stats = ok(dir, &["stats"]);
    let row: Vec<&str> = stats.lines().nth(1).unwrap().split_whitespace().collect();
    assert_eq!(row[..4], ["orders", "2", "0", "0"], "{stats}");

    // Events come out oldest first, with everything that went in.
    let lines = ok(dir, &["tail", "--json", "--count", "2"]);
    let events: Vec<serde_json::Value> = lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[0]["id"], first.as_str());
    assert_eq!(events[0]["type"], "OrderPlaced");
    assert_eq!(events[0]["message"], "order 1");
    assert_eq!(events[0]["data"], "{\"total\":12.5}");
    assert_eq!(events[0]["metadata"]["region"], "eu");
    assert_eq!(events[1]["id"], "second");
    assert_eq!(events[1]["message"], "order 2");

    // tail acknowledged them, so the queue is empty.
    let stats = ok(dir, &["stats"]);
    assert!(
        stats
            .lines()
            .nth(1)
            .unwrap()
            .split_whitespace()
            .take(4)
            .eq(["orders", "0", "0", "0"]),
        "{stats}"
    );

    assert!(ok(dir, &["ping", "--count", "1"]).contains("pong from"));

    let bench = ok(dir, &["bench", "--events", "300", "--batch", "50"]);
    assert!(bench.contains("publish: 300 events"), "{bench}");
    assert!(bench.contains("consume: 300 events"), "{bench}");
}

#[test]
fn mistakes_get_clear_errors() {
    let workspace = Workspace::new("errors");
    let dir = workspace.0.as_path();

    // No config yet.
    let no_config = run(dir, &["server"]);
    assert!(!no_config.status.success());
    assert!(
        stderr(&no_config).contains("h3x init"),
        "{}",
        stderr(&no_config)
    );

    init(dir, free_port());
    let _server = ServerProcess::start(dir);

    let wrong_token = h3x(dir)
        .args(["stats"])
        .env("H3X_CLIENT_TOKEN", "not-the-right-token")
        .output()
        .unwrap();
    assert!(!wrong_token.status.success());
    assert!(
        stderr(&wrong_token).contains("authentication rejected"),
        "{}",
        stderr(&wrong_token)
    );

    let wrong_namespace = run(dir, &["publish", "-n", "billing", "-m", "x"]);
    assert!(!wrong_namespace.status.success());
    assert!(
        stderr(&wrong_namespace).contains("not authorized for namespace"),
        "{}",
        stderr(&wrong_namespace)
    );

    // A certificate the client was not told to trust.
    let other = Workspace::new("other-ca");
    init(other.0.as_path(), free_port());
    let other_ca = other.0.join("cert.pem");
    let untrusted = run(dir, &["stats", "--ca", other_ca.to_str().unwrap()]);
    assert!(!untrusted.status.success());
    assert!(
        stderr(&untrusted).contains("could not connect"),
        "{}",
        stderr(&untrusted)
    );

    // A config the server cannot use.
    std::fs::write(
        dir.join("broken.toml"),
        "listen = \"127.0.0.1:1\"\n[tls]\ncert=\"cert.pem\"\nkey=\"key.pem\"\n",
    )
    .unwrap();
    let broken = run(dir, &["server", "--config", "broken.toml"]);
    assert!(!broken.status.success());
    assert!(
        stderr(&broken).contains("no clients configured"),
        "{}",
        stderr(&broken)
    );

    // A second server on the same database and port.
    let second = run(dir, &["server"]);
    assert!(!second.status.success());
}

#[test]
fn acknowledged_publishes_survive_the_server_being_killed() {
    let workspace = Workspace::new("durability");
    let dir = workspace.0.as_path();
    init(dir, free_port());

    let server = ServerProcess::start(dir);
    for n in 0..20 {
        ok(
            dir,
            &[
                "publish",
                "-m",
                &format!("event {n}"),
                "--id",
                &format!("id-{n}"),
            ],
        );
    }
    // Deliver three and ack them; deliver three more without acking.
    ok(dir, &["tail", "--count", "3"]);
    ok(dir, &["tail", "--count", "3", "--no-ack"]);

    // No graceful shutdown: the process just dies.
    server.kill();
    let _server = ServerProcess::start(dir);

    // Everything not acked is still there, in order, including the three
    // that had been delivered but not acked.
    let lines = ok(dir, &["tail", "--json", "--count", "17"]);
    let ids: Vec<String> = lines
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let expected: Vec<String> = (3..20).map(|n| format!("id-{n}")).collect();
    assert_eq!(ids, expected);
}

/// An operator's view of a poison message: it is set aside after the
/// configured number of deliveries, can be inspected, retried and deleted.
#[test]
fn dead_letters_can_be_listed_requeued_and_purged() {
    let workspace = Workspace::new("dead");
    let dir = workspace.0.as_path();
    init(dir, free_port());

    // Allow each event two deliveries.
    let config_path = dir.join("h3x.toml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    assert!(config.contains("max_deliveries = 0"));
    std::fs::write(
        &config_path,
        config.replace("max_deliveries = 0", "max_deliveries = 2"),
    )
    .unwrap();
    let _server = ServerProcess::start(dir);

    ok(dir, &["publish", "-m", "poison", "--id", "bad"]);
    ok(dir, &["publish", "-m", "healthy", "--id", "good"]);

    // Two looks without an ack use up the first event's deliveries...
    for _ in 0..2 {
        let seen = ok(dir, &["tail", "--no-ack", "--count", "1"]);
        assert!(seen.contains("poison"), "{seen}");
    }
    // ...so the next consumer gets the event behind it.
    let seen = ok(dir, &["tail", "--count", "1"]);
    assert!(seen.contains("healthy"), "{seen}");

    let stats = ok(dir, &["stats"]);
    let row: Vec<&str> = stats.lines().nth(1).unwrap().split_whitespace().collect();
    assert_eq!(row[..4], ["orders", "0", "0", "1"], "{stats}");

    let listed = ok(dir, &["dead", "list"]);
    assert!(
        listed.contains("poison") && listed.contains("id=bad"),
        "{listed}"
    );

    // Choosing nothing is refused rather than guessed at.
    assert!(!run(dir, &["dead", "requeue"]).status.success());

    assert_eq!(
        ok(dir, &["dead", "requeue", "--id", "bad"]),
        "requeued 1 dead letter(s) in \"orders\""
    );
    let seen = ok(dir, &["tail", "--no-ack", "--count", "1"]);
    assert!(seen.contains("poison"), "{seen}");
    ok(dir, &["tail", "--no-ack", "--count", "1"]);
    // Out of deliveries again: the next consumer is not held up by it.
    ok(dir, &["publish", "-m", "healthy again"]);
    let seen = ok(dir, &["tail", "--count", "1"]);
    assert!(seen.contains("healthy again"), "{seen}");
    // This time delete it.
    assert_eq!(
        ok(dir, &["dead", "purge", "--all"]),
        "deleted 1 dead letter(s) in \"orders\""
    );
    assert!(ok(dir, &["dead", "list"]).contains("no dead letters"));
}

/// Editing the config file while the server runs adds a client, with no
/// restart; a broken edit is ignored and the server keeps serving.
#[test]
fn clients_added_to_the_config_file_can_connect_without_a_restart() {
    let workspace = Workspace::new("reload");
    let dir = workspace.0.as_path();
    init(dir, free_port());
    let _server = ServerProcess::start(dir);
    ok(dir, &["publish", "-m", "before"]);

    let newcomer = [
        "--client-id",
        "reports",
        "--token",
        "reports-token-0123456789",
    ];
    let ping_as_newcomer = || {
        let mut args = vec!["ping", "--count", "1"];
        args.extend(newcomer);
        run(dir, &args)
    };
    assert!(!ping_as_newcomer().status.success());

    let config_path = dir.join("h3x.toml");
    let original = std::fs::read_to_string(&config_path).unwrap();

    // A broken file must not take the server down or lock anyone out.
    std::fs::write(&config_path, "this is not valid = [toml").unwrap();
    std::thread::sleep(Duration::from_secs(3));
    ok(dir, &["publish", "-m", "during a broken config"]);

    let added = format!(
        "{original}\n[[clients]]\nid = \"reports\"\ntoken = \"reports-token-0123456789\"\nnamespaces = [\"orders\"]\n"
    );
    std::fs::write(&config_path, added).unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !ping_as_newcomer().status.success() {
        assert!(
            std::time::Instant::now() < deadline,
            "the new client was never accepted"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    // The original client is still welcome.
    let seen = ok(dir, &["tail", "--count", "2"]);
    assert!(
        seen.contains("before") && seen.contains("during a broken config"),
        "{seen}"
    );
}

#[test]
fn the_benchmark_runs_and_leaves_the_namespace_empty() {
    let workspace = Workspace::new("bench");
    let dir = workspace.0.as_path();
    init(dir, free_port());
    let _server = ServerProcess::start(dir);

    let report = ok(
        dir,
        &["bench", "--events", "600", "--batch", "50", "--size", "128"],
    );
    assert!(
        report.contains("publish: 600 events") && report.contains("consume: 600 events"),
        "{report}"
    );

    let stats = ok(dir, &["stats"]);
    assert!(
        stats
            .lines()
            .nth(1)
            .unwrap()
            .split_whitespace()
            .take(4)
            .eq(["orders", "0", "0", "0"]),
        "{stats}"
    );
}
