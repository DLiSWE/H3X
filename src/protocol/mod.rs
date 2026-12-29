//! Wire protocol: the prost-generated messages plus framing and small helpers.

pub mod frame; // length-delimited framing and size limits
// Generated from proto/h3x.proto by build.rs; left exactly as generated.
#[rustfmt::skip]
pub mod h3x;

use std::time::{SystemTime, UNIX_EPOCH};

use self::h3x::{Error as WireError, ErrorCode, Event, Frame, FrameType, frame::Payload};

/// The only protocol version this build speaks.
pub const PROTO_VERSION: u32 = 1;

/// ALPN protocol identifier negotiated in the TLS handshake.
pub const ALPN: &[u8] = b"h3x/1";

/// Longest namespace or event ID accepted, in bytes.
pub const MAX_NAME_BYTES: usize = 128;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// A namespace is 1 to 128 characters from `A-Z a-z 0-9 . _ : -`.
pub fn valid_namespace(namespace: &str) -> bool {
    !namespace.is_empty()
        && namespace.len() <= MAX_NAME_BYTES
        && namespace
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// An event ID is 1 to 128 printable ASCII characters with no spaces.
pub fn valid_event_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_NAME_BYTES && id.bytes().all(|b| b.is_ascii_graphic())
}

impl Frame {
    /// A frame of `kind` carrying `payload`.
    pub fn new(kind: FrameType, payload: Option<Payload>) -> Self {
        Frame {
            version: PROTO_VERSION,
            stream_id: 0,
            r#type: kind as i32,
            payload,
        }
    }

    /// A NACK or AUTH_ERROR frame with an error code and message.
    pub fn error(kind: FrameType, code: ErrorCode, message: impl Into<String>) -> Self {
        Frame::new(
            kind,
            Some(Payload::Error(WireError {
                code: code as i32,
                message: message.into(),
            })),
        )
    }

    /// The frame's type, or `Unspecified` if the peer sent an unknown value.
    pub fn kind(&self) -> FrameType {
        FrameType::try_from(self.r#type).unwrap_or(FrameType::Unspecified)
    }
}

/// A new unique event ID: a version 7 UUID.
///
/// These start with the time they were made, so events published around the
/// same time have neighbouring IDs. That matters to the server, which keeps
/// an index by ID: neighbouring IDs touch the same few index pages, while
/// random ones (such as version 4 UUIDs) scatter writes across all of it and
/// publish several times slower.
pub fn new_event_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

impl Event {
    /// A new event with a fresh ID and the current time.
    pub fn new(
        namespace: impl Into<String>,
        kind: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Event {
            id: new_event_id(),
            namespace: namespace.into(),
            r#type: kind.into(),
            message: message.into(),
            data: Vec::new(),
            timestamp: (now_ms() / 1000) as i64,
            ..Default::default()
        }
    }

    pub fn with_data(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.data = data.into();
        self
    }

    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_rules() {
        assert!(valid_namespace("orders"));
        assert!(valid_namespace("prod:orders.v2_a-b"));
        assert!(!valid_namespace(""));
        assert!(!valid_namespace("has space"));
        assert!(!valid_namespace("nul\0byte"));
        assert!(!valid_namespace(&"x".repeat(MAX_NAME_BYTES + 1)));
    }

    #[test]
    fn event_id_rules() {
        assert!(valid_event_id("3f0c1c2e-aaaa-bbbb-cccc-000000000000"));
        assert!(!valid_event_id(""));
        assert!(!valid_event_id("a b"));
        assert!(!valid_event_id("a\0b"));
        assert!(!valid_event_id(&"x".repeat(MAX_NAME_BYTES + 1)));
    }

    #[test]
    fn new_event_has_id_and_timestamp() {
        let e = Event::new("ns", "Error", "boom")
            .with_data(*b"{}")
            .with_metadata("k", "v");
        assert!(valid_event_id(&e.id));
        assert!(e.timestamp > 0);
        assert_eq!(e.data, b"{}");
        assert_eq!(e.metadata["k"], "v");
    }
}
