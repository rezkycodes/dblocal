//! MongoDB OP_MSG wire protocol over a loopback `TcpStream`.
//!
//! Every message Localith sends is one OP_MSG (opcode 2013) with a single
//! kind-0 section carrying the command BSON document. Replies are parsed back
//! into a [`bson::Document`], including the `saslContinue` conversation and the
//! `{ok: 0, errmsg, code}` error shape. No compression, no TLS: the engine binds
//! loopback only (AGENTS.md invariant 1) and the transport is a local socket.
//!
//! The connection is deliberately synchronous: every core adapter call
//! (`health_check`, `shutdown`, admin ops) already runs inside
//! [`crate::instance::helpers::blocking`], so there is no async runtime to drive
//! here and no second tokio runtime in the GUI process (Phase A finding).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use bson::{Bson, Document};

use super::scram::{ScramClient, ScramError};
use crate::secret::SecretString;

/// OP_MSG opcode.
const OP_MSG: i32 = 2013;
/// Maximum message size Localith accepts from the server, in bytes.
///
/// A loopback admin session never receives a large payload; this bound stops a
/// hostile or confused peer from asking us to allocate without limit.
const MAX_MESSAGE_BYTES: usize = 48 * 1024 * 1024;

/// Wire-protocol failure.
#[derive(Debug)]
#[non_exhaustive]
pub enum WireError {
    /// The socket could not be reached or the peer closed it.
    Io(std::io::Error),
    /// The framing was invalid (bad length, opcode, or truncated body).
    Malformed(&'static str),
    /// The server answered `{ok: 0, ...}`.
    Command {
        /// The server's `code`, if present.
        code: Option<i32>,
        /// The server's `errmsg`, if present.
        message: Option<String>,
    },
    /// SCRAM authentication failed before a command could run.
    Auth(ScramError),
    /// A BSON document failed to serialise or deserialise.
    Bson(bson::error::Error),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "socket error: {err}"),
            Self::Malformed(what) => write!(f, "malformed MongoDB reply: {what}"),
            Self::Command { code, message } => {
                let code = code.map_or_else(|| "?".to_owned(), |c| c.to_string());
                write!(
                    f,
                    "server rejected the command (code {code}): {}",
                    message.as_deref().unwrap_or("no message")
                )
            }
            Self::Auth(err) => write!(f, "authentication failed: {err}"),
            Self::Bson(err) => write!(f, "bson error: {err}"),
        }
    }
}

impl std::error::Error for WireError {}

impl From<std::io::Error> for WireError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<bson::error::Error> for WireError {
    fn from(err: bson::error::Error) -> Self {
        Self::Bson(err)
    }
}

impl From<ScramError> for WireError {
    fn from(err: ScramError) -> Self {
        Self::Auth(err)
    }
}

/// A live, authenticated OP_MSG connection to one mongod.
#[derive(Debug)]
pub struct MongoConnection {
    stream: TcpStream,
    request_id: i32,
}

impl MongoConnection {
    /// Dials `127.0.0.1:<port>` with the given timeouts.
    ///
    /// Only the loopback literal is ever dialled: the caller passes a port, and
    /// the address is fixed here, so a hostile instance row cannot redirect the
    /// connection off-host.
    pub fn connect(
        port: u16,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> Result<Self, WireError> {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let stream = TcpStream::connect_timeout(&addr, connect_timeout)?;
        stream.set_read_timeout(Some(io_timeout))?;
        stream.set_write_timeout(Some(io_timeout))?;
        stream.set_nodelay(true)?;
        Ok(Self {
            stream,
            request_id: 0,
        })
    }

    /// Runs the SCRAM-SHA-256 handshake as `username`/`password` against `db`.
    ///
    /// MongoDB's flow is exactly two round-trips: `saslStart` carries the
    /// client-first message and returns the server-first message; `saslContinue`
    /// carries the client-final message (with proof) and returns the
    /// server-final signature with `done: true`. The server signature is verified
    /// before the handshake is accepted.
    pub fn authenticate(
        &mut self,
        username: &str,
        password: &SecretString,
        auth_db: &str,
    ) -> Result<(), WireError> {
        let mut scram = ScramClient::new(username, password);
        let client_first = scram.client_first_message();

        let start = self.command(
            auth_db,
            bson::doc! {
                "saslStart": 1,
                "mechanism": "SCRAM-SHA-256",
                "payload": binary(client_first.into_bytes()),
                "autoAuthorize": 1,
            },
        )?;
        let conversation_id = start
            .get_i32("conversationId")
            .map_err(|_| WireError::Malformed("saslStart without conversationId"))?;
        let server_first = binary_payload(&start)?;

        let client_final = scram.handle_server_first(&server_first)?;

        let reply = self.command(
            auth_db,
            bson::doc! {
                "saslContinue": 1,
                "conversationId": conversation_id,
                "payload": binary(client_final.into_bytes()),
            },
        )?;
        let server_final = binary_payload(&reply)?;
        scram.handle_server_final(&server_final)?;

        // A third empty `saslContinue` is required by some server versions to
        // drive `done` to true; send it only if the server has not finished.
        if !reply.get_bool("done").unwrap_or(false) {
            let final_id = reply
                .get_i32("conversationId")
                .map_err(|_| WireError::Malformed("saslContinue without conversationId"))?;
            let _ = self.command(
                auth_db,
                bson::doc! {
                    "saslContinue": 1,
                    "conversationId": final_id,
                    "payload": binary(Vec::new()),
                },
            )?;
        }
        Ok(())
    }

    /// Runs one command against `db` and returns the reply document.
    ///
    /// `$db` is injected here, so callers pass the command body without it.
    pub fn command(&mut self, db: &str, mut command: Document) -> Result<Document, WireError> {
        command.insert("$db", db);
        let reply = self.round_trip(&command)?;
        check_ok(&reply)?;
        Ok(reply)
    }

    /// Sends one command and returns the raw reply without checking `ok`.
    ///
    /// Used by the handshake, where `hello` legitimately omits `ok` semantics we
    /// do not care about, and by `saslContinue` where a `{ok: 1, done: ...}` is
    /// read field by field.
    pub fn round_trip(&mut self, command: &Document) -> Result<Document, WireError> {
        let body = command.to_vec()?;
        self.send_op_msg(&body)?;
        self.read_op_msg()
    }

    fn send_op_msg(&mut self, body: &[u8]) -> Result<(), WireError> {
        self.request_id = self.request_id.wrapping_add(1);
        // Message = header(16) + flags(4) + kind byte(1) + section(1 doc).
        let section_len = body.len();
        if section_len + 21 > MAX_MESSAGE_BYTES {
            return Err(WireError::Malformed("command too large to send"));
        }
        let total = 16 + 4 + 1 + section_len;
        let mut message = Vec::with_capacity(total);
        message.extend_from_slice(&(total as i32).to_le_bytes());
        message.extend_from_slice(&self.request_id.to_le_bytes());
        message.extend_from_slice(&0i32.to_le_bytes()); // responseTo
        message.extend_from_slice(&OP_MSG.to_le_bytes());
        0u32.to_le_bytes().iter().for_each(|b| message.push(*b)); // flagBits
        message.push(0); // section kind 0
        message.extend_from_slice(body);
        self.stream.write_all(&message)?;
        self.stream.flush()?;
        Ok(())
    }

    fn read_op_msg(&mut self) -> Result<Document, WireError> {
        let mut header = [0u8; 16];
        self.stream.read_exact(&mut header)?;
        let length = i32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let opcode = i32::from_le_bytes([header[12], header[13], header[14], header[15]]);
        if length < 16 {
            return Err(WireError::Malformed("reply length below header size"));
        }
        let length = length as usize;
        if length > MAX_MESSAGE_BYTES {
            return Err(WireError::Malformed("reply exceeds the accepted maximum"));
        }
        if opcode != OP_MSG {
            return Err(WireError::Malformed("reply is not OP_MSG"));
        }
        let mut rest = vec![0u8; length - 16];
        self.stream.read_exact(&mut rest)?;
        // rest = flagBits(4) + sections
        if rest.len() < 5 {
            return Err(WireError::Malformed("reply body too short"));
        }
        let kind = rest[4];
        if kind != 0 {
            return Err(WireError::Malformed("reply has no kind-0 section"));
        }
        let doc_bytes = &rest[5..];
        let doc = Document::from_reader(doc_bytes)?;
        Ok(doc)
    }

    /// Sends the initial `hello` handshake (no auth) and returns the reply.
    ///
    /// Used both as a readiness probe and as the first message of an
    /// authenticated session, which MongoDB requires before `saslStart`.
    pub fn hello(&mut self) -> Result<Document, WireError> {
        let reply = self.round_trip(&bson::doc! {
            "hello": 1,
            "$db": "admin",
        })?;
        check_ok(&reply)?;
        Ok(reply)
    }
}

/// Builds a generic-subtype BSON binary value from raw bytes.
fn binary(bytes: Vec<u8>) -> Bson {
    Bson::Binary(bson::Binary {
        subtype: bson::spec::BinarySubtype::Generic,
        bytes,
    })
}

/// Reads `payload` as raw bytes from a `saslStart`/`saslContinue` reply.
fn binary_payload(reply: &Document) -> Result<String, WireError> {
    match reply.get("payload") {
        Some(Bson::Binary(binary)) => String::from_utf8(binary.bytes.clone())
            .map_err(|_| WireError::Malformed("SCRAM payload is not UTF-8")),
        _ => Err(WireError::Malformed("reply has no binary payload")),
    }
}

/// Turns `{ok: 0, code, errmsg}` into [`WireError::Command`].
fn check_ok(reply: &Document) -> Result<(), WireError> {
    let ok = match reply.get("ok") {
        Some(Bson::Double(value)) => *value,
        Some(Bson::Int32(value)) => f64::from(*value),
        Some(Bson::Int64(value)) => *value as f64,
        _ => 0.0,
    };
    if ok == 1.0 {
        return Ok(());
    }
    let code = reply.get_i32("code").ok();
    let message = reply.get_str("errmsg").ok().map(str::to_owned);
    Err(WireError::Command { code, message })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn check_ok_accepts_double_and_integer_ok() {
        assert!(check_ok(&bson::doc! { "ok": 1.0 }).is_ok());
        assert!(check_ok(&bson::doc! { "ok": 1i32 }).is_ok());
        assert!(check_ok(&bson::doc! { "ok": 1i64 }).is_ok());
    }

    #[test]
    fn check_ok_reports_code_and_message_on_failure() {
        let err = check_ok(&bson::doc! { "ok": 0.0, "code": 13, "errmsg": "not authorized" })
            .unwrap_err();
        match err {
            WireError::Command { code, message } => {
                assert_eq!(code, Some(13));
                assert_eq!(message.as_deref(), Some("not authorized"));
            }
            other => panic!("expected command error, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_ok_field_is_a_failure() {
        assert!(check_ok(&bson::doc! { "foo": 1 }).is_err());
    }
}
