//! MongoDB client: OP_MSG over loopback `TcpStream` plus SCRAM-SHA-256.
//!
//! Phase A (see `~/.cache/localith-v040/phase-a.md`) chose a hand-rolled client
//! over the official driver: the driver's mandatory `rustls-tls` feature pulls
//! `webpki-roots` (CDLA-Permissive-2.0), which the licence gate rejects, and it
//! would add a second idle tokio runtime to the GUI process. This module speaks
//! the MongoDB wire protocol directly with the `bson` crate, the crypto crates
//! already in the tree, and a plain `std::net::TcpStream`.
//!
//! Layout:
//! - [`scram`] — pure SCRAM-SHA-256 (RFC 7677), unit-tested against the vector.
//! - [`wire`] — OP_MSG framing, hello/handshake, command round-trips.
//! - [`ops`] — the admin operations (`listDatabases`, `createUser`, …).

pub mod ops;
pub mod scram;
pub mod wire;

#[cfg(test)]
pub(crate) mod tests;

pub use ops::{MongoAdmin, MongoTarget, create_first_user};
pub use wire::{MongoConnection, WireError};
