//! H3X: a small, durable event queue served over QUIC.
//!
//! * [`Server`] runs the broker; configure it with a [`Config`] file.
//! * [`Client`] publishes events and consumes them with at-least-once delivery.
//!
//! See the README for a walkthrough and the protocol reference.

pub mod client;
pub mod config;
pub mod protocol;
pub mod server;
pub mod state;
pub mod tls;

pub use client::{Client, ClientConfig, Error, Subscription};
pub use config::Config;
pub use protocol::h3x::{ErrorCode, Event, NamespaceStats};
pub use server::{Server, ServerHandle};
pub use tls::Roots;
