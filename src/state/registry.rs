//! Who may connect, and which namespaces each client may use.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::RwLock;

use crate::protocol::h3x::Auth;

pub type TokenHash = [u8; 32];

/// SHA-256 of a token. The registry only ever holds this, never the token.
pub fn hash_token(token: &str) -> TokenHash {
    Sha256::digest(token.as_bytes()).into()
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Parse a 64-character hex SHA-256 digest.
pub fn parse_token_hash(hex: &str) -> Option<TokenHash> {
    let hex = hex.trim();
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

struct Client {
    token_hash: TokenHash,
    namespaces: Vec<String>,
}

/// The set of registered clients. Read-only once built; a config reload
/// replaces the whole set.
#[derive(Default)]
pub struct Registry {
    clients: HashMap<String, Client>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a client. Returns `false` if the ID was already registered
    /// (the earlier registration is kept).
    pub fn add(
        &mut self,
        client_id: impl Into<String>,
        token_hash: TokenHash,
        namespaces: Vec<String>,
    ) -> bool {
        let client_id = client_id.into();
        if self.clients.contains_key(&client_id) {
            return false;
        }
        self.clients.insert(
            client_id,
            Client {
                token_hash,
                namespaces,
            },
        );
        true
    }

    pub fn len(&self) -> usize {
        self.clients.len()
    }

    pub fn is_empty(&self) -> bool {
        self.clients.is_empty()
    }

    /// Check an Auth frame.
    ///
    /// The client ID must be registered and the token must match. The grant
    /// covers the namespaces the client asked for, all of which must be
    /// registered to it; asking for none grants every namespace it has.
    ///
    /// The token comparison is constant-time and is also performed (against a
    /// dummy) for unknown client IDs, so response timing does not reveal
    /// whether a client ID exists.
    pub fn authorize(&self, auth: &Auth) -> Option<Granted> {
        let presented = hash_token(&auth.token);
        let client = self.clients.get(&auth.client_id);

        let expected = client.map(|c| c.token_hash).unwrap_or([0u8; 32]);
        let token_ok: bool = presented.ct_eq(&expected).into();
        let client = client.filter(|_| token_ok)?;

        let namespaces: HashSet<String> = if auth.namespaces.is_empty() {
            client.namespaces.iter().cloned().collect()
        } else {
            if auth
                .namespaces
                .iter()
                .any(|ns| !client.namespaces.contains(ns))
            {
                return None;
            }
            auth.namespaces.iter().cloned().collect()
        };

        Some(Granted {
            client_id: auth.client_id.clone(),
            namespaces,
            token_hash: client.token_hash,
        })
    }

    /// Whether a grant made earlier would still be made now: the client is
    /// still registered with the same token and still has every namespace
    /// it was granted. Used after the registry is replaced by a config reload.
    pub fn still_grants(&self, granted: &Granted) -> bool {
        self.clients.get(&granted.client_id).is_some_and(|client| {
            bool::from(client.token_hash.ct_eq(&granted.token_hash))
                && granted
                    .namespaces
                    .iter()
                    .all(|ns| client.namespaces.contains(ns))
        })
    }
}

/// What a successful Auth grants: who the peer is and which namespaces it may use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Granted {
    pub client_id: String,
    pub namespaces: HashSet<String>,
    /// Hash of the token the client proved it holds.
    token_hash: TokenHash,
}

impl Granted {
    pub fn allows(&self, namespace: &str) -> bool {
        self.namespaces.contains(namespace)
    }
}

/// State of one QUIC connection, shared by all of its streams.
pub struct SessionState {
    /// Unique per connection; identifies it as the owner of fetched events.
    pub id: u64,
    /// `None` until an Auth frame succeeds on this connection.
    pub granted: RwLock<Option<Granted>>,
}

pub type Session = Arc<SessionState>;

pub fn new_session() -> Session {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    Arc::new(SessionState {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        granted: RwLock::new(None),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Registry {
        let mut r = Registry::new();
        assert!(r.add("a", hash_token("secret"), vec!["ns1".into(), "ns2".into()]));
        r
    }

    fn auth(client_id: &str, token: &str, namespaces: &[&str]) -> Auth {
        Auth {
            client_id: client_id.into(),
            token: token.into(),
            namespaces: namespaces.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn grants_only_the_requested_namespaces() {
        let g = registry()
            .authorize(&auth("a", "secret", &["ns1"]))
            .unwrap();
        assert!(g.allows("ns1"));
        assert!(!g.allows("ns2"));
    }

    #[test]
    fn empty_request_grants_all_registered_namespaces() {
        let g = registry().authorize(&auth("a", "secret", &[])).unwrap();
        assert!(g.allows("ns1") && g.allows("ns2"));
    }

    #[test]
    fn rejects_bad_token_unknown_client_and_foreign_namespace() {
        let r = registry();
        assert!(r.authorize(&auth("a", "wrong", &["ns1"])).is_none());
        assert!(r.authorize(&auth("a", "", &["ns1"])).is_none());
        assert!(r.authorize(&auth("b", "secret", &["ns1"])).is_none());
        assert!(
            r.authorize(&auth("a", "secret", &["ns1", "other"]))
                .is_none()
        );
    }

    #[test]
    fn an_unknown_client_cannot_match_the_dummy_hash() {
        // The dummy comparison value is all zeroes; no token hashes to that.
        let r = Registry::new();
        assert!(r.authorize(&auth("ghost", "", &[])).is_none());
    }

    #[test]
    fn duplicate_client_ids_are_refused() {
        let mut r = registry();
        assert!(!r.add("a", hash_token("other"), vec![]));
        assert!(r.authorize(&auth("a", "secret", &[])).is_some());
    }

    #[test]
    fn token_hash_hex_round_trips() {
        let hash = hash_token("secret");
        assert_eq!(parse_token_hash(&to_hex(&hash)), Some(hash));
        assert_eq!(parse_token_hash("abc"), None);
        assert_eq!(parse_token_hash(&"zz".repeat(32)), None);
    }
}
