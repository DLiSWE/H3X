//! Server configuration, loaded from a TOML file.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::protocol::valid_namespace;
use crate::state::queue::QueueOptions;
use crate::state::registry::{Registry, hash_token, parse_token_hash};

/// Shortest plaintext token the server will accept in its config.
pub const MIN_TOKEN_CHARS: usize = 16;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Address to listen on (UDP).
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// Directory for the event database.
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    pub tls: TlsConfig,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub storage: StorageConfig,
    /// Monitoring endpoint; absent = none.
    pub metrics: Option<MetricsConfig>,
    #[serde(default)]
    pub clients: Vec<ClientConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    /// PEM file with the server certificate chain, leaf first.
    pub cert: PathBuf,
    /// PEM file with the certificate's private key.
    pub key: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    /// Connections served at once; further ones are refused.
    pub max_connections: u32,
    /// Requests one connection may have in progress at once.
    pub max_streams_per_connection: u32,
    /// A connection with no traffic for this long is closed.
    pub idle_timeout_secs: u64,
    /// How long a fetched event is hidden from other consumers before it is
    /// redelivered if not acked.
    pub visibility_timeout_secs: u64,
    /// Upper bound on how long a fetch may wait for events.
    pub max_fetch_wait_secs: u64,
    /// On shutdown, how long to let in-progress requests finish.
    pub shutdown_grace_secs: u64,
    /// An event delivered this many times without an ack is moved to its
    /// namespace's dead letters instead of being delivered again.
    /// 0 = redeliver forever.
    pub max_deliveries: u32,
    /// Most events one namespace may hold. Publishes beyond it are refused
    /// until consumers catch up. 0 = unlimited.
    pub max_namespace_events: u64,
    /// Most bytes of events one namespace may hold. 0 = unlimited.
    pub max_namespace_bytes: u64,
    /// Queued events and dead letters older than this are deleted.
    /// 0 = keep until acked.
    pub retention_secs: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_connections: 1024,
            max_streams_per_connection: 64,
            idle_timeout_secs: 60,
            visibility_timeout_secs: 30,
            max_fetch_wait_secs: 30,
            shutdown_grace_secs: 5,
            max_deliveries: 0,
            max_namespace_events: 0,
            max_namespace_bytes: 0,
            retention_secs: 0,
        }
    }
}

impl Limits {
    pub fn idle_timeout(&self) -> Duration {
        Duration::from_secs(self.idle_timeout_secs)
    }
    pub fn visibility_timeout(&self) -> Duration {
        Duration::from_secs(self.visibility_timeout_secs)
    }
    pub fn max_fetch_wait(&self) -> Duration {
        Duration::from_secs(self.max_fetch_wait_secs)
    }
    pub fn shutdown_grace(&self) -> Duration {
        Duration::from_secs(self.shutdown_grace_secs)
    }
    /// Queue behaviour for these limits, with the default storage settings.
    pub fn queue_options(&self) -> QueueOptions {
        QueueOptions {
            max_deliveries: self.max_deliveries,
            max_namespace_events: self.max_namespace_events,
            max_namespace_bytes: self.max_namespace_bytes,
            retention: Duration::from_secs(self.retention_secs),
            ..QueueOptions::from(self.visibility_timeout())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsConfig {
    /// TCP address for the HTTP monitoring endpoint (`/metrics`, `/healthz`).
    /// It is unauthenticated: keep it on a loopback or private address.
    pub listen: SocketAddr,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StorageConfig {
    /// true: a publish is confirmed only once it is on disk. false: it is
    /// confirmed once written and reaches the disk within about 50 ms, which
    /// is much faster for one-at-a-time publishers but lets a crash or power
    /// loss drop the last few milliseconds of confirmed events.
    pub sync_publish: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self { sync_publish: true }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientConfig {
    pub id: String,
    /// The client's token in plain text. Use this or `token_sha256`.
    pub token: Option<String>,
    /// SHA-256 of the client's token as 64 hex characters, so the token itself
    /// need not be stored on the server. Use this or `token`.
    pub token_sha256: Option<String>,
    /// Namespaces this client may publish to and consume from.
    pub namespaces: Vec<String>,
}

fn default_listen() -> SocketAddr {
    "127.0.0.1:5000".parse().unwrap()
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("data")
}

impl Config {
    /// Load and validate a config file. Relative paths inside it are resolved
    /// against the directory the file is in.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config file {}", path.display()))?;
        let base = path.parent().unwrap_or(Path::new("."));
        Self::parse(&text, base).with_context(|| format!("invalid config file {}", path.display()))
    }

    /// Parse and validate config text, resolving relative paths against `base`.
    pub fn parse(text: &str, base: &Path) -> Result<Self> {
        let mut config: Config = toml::from_str(text)?;
        config.data_dir = base.join(&config.data_dir);
        config.tls.cert = base.join(&config.tls.cert);
        config.tls.key = base.join(&config.tls.key);
        config.registry()?; // validates the clients
        config.limits.validate()?;
        Ok(config)
    }

    /// How the event queue should behave under this configuration.
    pub fn queue_options(&self) -> QueueOptions {
        QueueOptions {
            sync_publish: self.storage.sync_publish,
            ..self.limits.queue_options()
        }
    }

    /// Settings that differ between `self` (running) and `new` and only take
    /// effect when the server is restarted. Clients and the certificate are
    /// not among them: a reload applies those.
    pub fn restart_only_changes(&self, new: &Config) -> Vec<&'static str> {
        let mut changed = Vec::new();
        if self.listen != new.listen {
            changed.push("listen");
        }
        if self.data_dir != new.data_dir {
            changed.push("data_dir");
        }
        if self.limits != new.limits {
            changed.push("[limits]");
        }
        if self.storage != new.storage {
            changed.push("[storage]");
        }
        if self.metrics != new.metrics {
            changed.push("[metrics]");
        }
        changed
    }

    /// Build the client registry, checking every client entry.
    pub fn registry(&self) -> Result<Registry> {
        if self.clients.is_empty() {
            bail!("no clients configured: add at least one [[clients]] entry");
        }

        let mut registry = Registry::new();
        for client in &self.clients {
            let id = client.id.as_str();
            if id.is_empty() || id.len() > 128 {
                bail!("client id must be 1 to 128 characters (got {:?})", id);
            }

            let hash = match (&client.token, &client.token_sha256) {
                (Some(token), None) => {
                    if token.chars().count() < MIN_TOKEN_CHARS {
                        bail!(
                            "client {id:?}: token is too short; use at least {MIN_TOKEN_CHARS} \
                             characters (`h3x token` generates one)"
                        );
                    }
                    hash_token(token)
                }
                (None, Some(hex)) => parse_token_hash(hex).with_context(|| {
                    format!("client {id:?}: token_sha256 must be 64 hex characters")
                })?,
                (Some(_), Some(_)) => bail!("client {id:?}: set token or token_sha256, not both"),
                (None, None) => bail!("client {id:?}: set token or token_sha256"),
            };

            if client.namespaces.is_empty() {
                bail!("client {id:?}: namespaces must list at least one namespace");
            }
            let mut seen = HashSet::new();
            for namespace in &client.namespaces {
                if !valid_namespace(namespace) {
                    bail!(
                        "client {id:?}: invalid namespace {namespace:?} (use 1 to 128 of \
                         A-Z a-z 0-9 . _ : -)"
                    );
                }
                if !seen.insert(namespace) {
                    bail!("client {id:?}: namespace {namespace:?} is listed twice");
                }
            }

            if !registry.add(id, hash, client.namespaces.clone()) {
                bail!("client id {id:?} is configured more than once");
            }
        }
        Ok(registry)
    }
}

impl Limits {
    fn validate(&self) -> Result<()> {
        if self.max_connections == 0 {
            bail!("limits.max_connections must be at least 1");
        }
        if self.max_streams_per_connection == 0 {
            bail!("limits.max_streams_per_connection must be at least 1");
        }
        if self.idle_timeout_secs == 0 {
            bail!("limits.idle_timeout_secs must be at least 1");
        }
        if self.visibility_timeout_secs == 0 {
            bail!("limits.visibility_timeout_secs must be at least 1");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::h3x::Auth;
    use crate::state::registry::to_hex;

    const BASE: &str = r#"
        listen = "0.0.0.0:7000"
        [tls]
        cert = "cert.pem"
        key = "certs/key.pem"
    "#;

    fn parse(extra: &str) -> Result<Config> {
        Config::parse(&format!("{BASE}\n{extra}"), Path::new("/etc/h3x"))
    }

    fn err(extra: &str) -> String {
        format!("{:#}", parse(extra).unwrap_err())
    }

    #[test]
    fn parses_a_full_config_and_resolves_paths() {
        let config = parse(
            r#"
            [limits]
            visibility_timeout_secs = 5
            [[clients]]
            id = "orders"
            token = "0123456789abcdef"
            namespaces = ["orders", "orders:dead"]
            "#,
        )
        .unwrap();

        assert_eq!(config.listen.port(), 7000);
        assert_eq!(config.data_dir, Path::new("/etc/h3x").join("data"));
        assert_eq!(config.tls.key, Path::new("/etc/h3x").join("certs/key.pem"));
        assert_eq!(config.limits.visibility_timeout_secs, 5);
        assert_eq!(config.limits.max_connections, 1024); // default kept

        let granted = config
            .registry()
            .unwrap()
            .authorize(&Auth {
                client_id: "orders".into(),
                token: "0123456789abcdef".into(),
                namespaces: vec![],
            })
            .unwrap();
        assert!(granted.allows("orders:dead"));
    }

    #[test]
    fn accepts_a_hashed_token() {
        let hex = to_hex(&hash_token("a-long-enough-token"));
        let config = parse(&format!(
            "[[clients]]\nid = \"a\"\ntoken_sha256 = \"{hex}\"\nnamespaces = [\"ns\"]"
        ))
        .unwrap();
        let auth = Auth {
            client_id: "a".into(),
            token: "a-long-enough-token".into(),
            namespaces: vec![],
        };
        assert!(config.registry().unwrap().authorize(&auth).is_some());
    }

    #[test]
    fn rejects_bad_client_entries() {
        assert!(err("").contains("no clients configured"));
        assert!(
            err("[[clients]]\nid=\"a\"\ntoken=\"short\"\nnamespaces=[\"ns\"]")
                .contains("too short")
        );
        assert!(
            err("[[clients]]\nid=\"a\"\nnamespaces=[\"ns\"]").contains("set token or token_sha256")
        );
        assert!(err("[[clients]]\nid=\"a\"\ntoken=\"0123456789abcdef\"\ntoken_sha256=\"00\"\nnamespaces=[\"ns\"]")
            .contains("not both"));
        assert!(
            err("[[clients]]\nid=\"a\"\ntoken_sha256=\"nothex\"\nnamespaces=[\"ns\"]")
                .contains("64 hex")
        );
        assert!(
            err("[[clients]]\nid=\"a\"\ntoken=\"0123456789abcdef\"\nnamespaces=[]")
                .contains("at least one")
        );
        assert!(
            err("[[clients]]\nid=\"a\"\ntoken=\"0123456789abcdef\"\nnamespaces=[\"bad ns\"]")
                .contains("invalid namespace")
        );
        let two = "[[clients]]\nid=\"a\"\ntoken=\"0123456789abcdef\"\nnamespaces=[\"ns\"]\n";
        assert!(err(&format!("{two}{two}")).contains("more than once"));
    }

    #[test]
    fn rejects_unknown_keys_and_zero_limits() {
        let client = "[[clients]]\nid=\"a\"\ntoken=\"0123456789abcdef\"\nnamespaces=[\"ns\"]\n";
        assert!(err(&format!("[limits]\nmax_conections = 5\n{client}")).contains("unknown field"));
        assert!(err(&format!("[limits]\nmax_connections = 0\n{client}")).contains("at least 1"));
    }
}
