//! A tiny MongoDB OP_MSG server, enough to exercise the real client over loopback.
//!
//! Why it exists: the client's `authenticate`, `command` and admin operations all
//! require a live peer, so without one the OP_MSG framing, the SCRAM-SHA-256
//! handshake and the error mapping are never dialled. This fake speaks exactly
//! what the client sends — OP_MSG with a single kind-0 document — plus a
//! **real** server-side SCRAM-SHA-256 exchange (salt, iteration count, server
//! signature), so a test proves the client's proof verifies against an
//! independent implementation, not a canned string.
//!
//! It is `#[cfg(test)]` only and never shipped.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use bson::{Bson, Document};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;
const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

/// One stored user, as the fake server authenticates them.
#[derive(Debug, Clone)]
pub struct FakeUser {
    /// Password cleartext (the fake behaves like the server: it knows it).
    pub password: String,
    /// Roles the user holds, as `(role, db)`.
    pub roles: Vec<(String, String)>,
}

/// What the fake does when an authenticated client sends `shutdown`.
pub type ShutdownHook = Arc<dyn Fn() + Send + Sync>;

/// A running fake MongoDB server. Dropping it stops the accept loop.
pub struct FakeServer {
    port: u16,
    shutdown: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl FakeServer {
    /// Starts a server with one superuser `admin`/`password`.
    pub fn start() -> Self {
        Self::start_with(vec![(
            "admin".to_owned(),
            FakeUser {
                password: "password".to_owned(),
                roles: vec![("root".to_owned(), "admin".to_owned())],
            },
        )])
    }

    /// Starts a server seeded with `users`.
    pub fn start_with(users: Vec<(String, FakeUser)>) -> Self {
        Self::start_with_hook(users, Arc::new(|| {}))
    }

    /// Like [`Self::start_with`], running `on_shutdown` for every `shutdown`
    /// the fake accepts (only an authenticated connection gets that far).
    pub fn start_with_hook(users: Vec<(String, FakeUser)>, on_shutdown: ShutdownHook) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let shutdown = Arc::new(AtomicBool::new(false));
        let store: Arc<Mutex<HashMap<String, FakeUser>>> =
            Arc::new(Mutex::new(users.into_iter().collect()));
        let join = {
            let shutdown = Arc::clone(&shutdown);
            let store = Arc::clone(&store);
            thread::spawn(move || {
                while !shutdown.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            // Windows (and macOS) hand out sockets that inherit the
                            // listener's non-blocking mode; the handler needs blocking reads.
                            stream.set_nonblocking(false).expect("blocking stream");
                            let store = Arc::clone(&store);
                            let hook = Arc::clone(&on_shutdown);
                            thread::spawn(move || serve(stream, &store, &hook));
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Self {
            port,
            shutdown,
            join: Some(join),
        }
    }

    /// The port the fake listens on.
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Serves one connection until it closes.
fn serve(
    mut stream: TcpStream,
    users: &Arc<Mutex<HashMap<String, FakeUser>>>,
    on_shutdown: &ShutdownHook,
) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    // Per-connection auth state: the pending SCRAM conversation.
    let mut pending: Option<Pending> = None;
    let mut authenticated = false;
    loop {
        let reply = match read_op_msg(&mut stream) {
            Ok(Some(command)) => {
                let reply = handle(&command, users, &mut pending, &mut authenticated);
                if authenticated && command_name(&command).as_deref() == Some("shutdown") {
                    on_shutdown();
                }
                reply
            }
            Ok(None) => return,
            Err(_) => return,
        };
        if write_op_msg(&mut stream, &reply).is_err() {
            return;
        }
    }
}

/// Per-connection SCRAM conversation state.
struct Pending {
    user: String,
    server_nonce: String,
    salt: Vec<u8>,
    iterations: u32,
    /// `client-first-bare`.
    client_first_bare: String,
}

/// Handles one command and returns the reply document.
fn handle(
    command: &Document,
    users: &Arc<Mutex<HashMap<String, FakeUser>>>,
    pending: &mut Option<Pending>,
    authenticated: &mut bool,
) -> Document {
    if command.contains_key("hello") || command.contains_key("isMaster") {
        return bson::doc! { "ok": 1.0, "maxWireVersion": 21, "isWritablePrimary": true };
    }
    if command.contains_key("saslStart") {
        return sasl_start(command, users, pending);
    }
    if command.contains_key("saslContinue") {
        return sasl_continue(command, users, pending, authenticated);
    }
    if !*authenticated {
        return unauthorized();
    }
    match command_name(command).as_deref() {
        Some("listDatabases") => list_databases(command),
        Some("usersInfo") => users_info(users),
        // The canonical collection-creation command (the client uses `create`,
        // not the legacy `createCollection` MongoDB 9.0 removed).
        Some("create") => create_collection(command),
        Some("dropDatabase") => bson::doc! { "ok": 1.0 },
        Some("createUser") => create_user(command, users),
        Some("updateUser") => update_user(command, users),
        Some("dropUser") => drop_user(command, users),
        Some("shutdown") => bson::doc! { "ok": 1.0 },
        other => {
            bson::doc! { "ok": 0.0, "code": 59, "errmsg": format!("no such command: {other:?}") }
        }
    }
}

/// Like the server, refuses a database that differs only in letter case from
/// the existing `appdb`.
fn create_collection(command: &Document) -> Document {
    let db = command.get_str("$db").unwrap_or_default();
    if db != "appdb" && db.eq_ignore_ascii_case("appdb") {
        bson::doc! {
            "ok": 0.0,
            "code": 13297,
            "codeName": "DatabaseDifferCase",
            "errmsg": "db already exists with different case",
        }
    } else {
        bson::doc! { "ok": 1.0 }
    }
}

/// The first key of a command that is not `$db`.
fn command_name(command: &Document) -> Option<String> {
    command
        .keys()
        .find(|key| key.as_str() != "$db" && key.as_str() != "$readPreference")
        .cloned()
}

fn unauthorized() -> Document {
    bson::doc! { "ok": 0.0, "code": 13, "errmsg": "command requires authentication" }
}

fn list_databases(command: &Document) -> Document {
    let name_only = command.get_bool("nameOnly").unwrap_or(false);
    let mut databases = vec![
        bson::doc! { "name": "admin", "sizeOnDisk": 40_960_i64, "empty": false },
        bson::doc! { "name": "appdb", "sizeOnDisk": 8_192_i64, "empty": false },
    ];
    if name_only {
        for db in &mut databases {
            db.remove("sizeOnDisk");
            db.remove("empty");
        }
    }
    bson::doc! { "databases": databases, "totalSize": 49_152_i64, "ok": 1.0 }
}

fn users_info(users: &Arc<Mutex<HashMap<String, FakeUser>>>) -> Document {
    let store = users.lock().expect("users");
    let mut rows = Vec::new();
    for (name, user) in store.iter() {
        let roles: Vec<Document> = user
            .roles
            .iter()
            .map(|(role, db)| bson::doc! { "role": role, "db": db })
            .collect();
        rows.push(bson::doc! { "user": name, "db": "admin", "roles": roles });
    }
    bson::doc! { "users": rows, "ok": 1.0 }
}

fn create_user(command: &Document, users: &Arc<Mutex<HashMap<String, FakeUser>>>) -> Document {
    let Some(name) = command.get_str("createUser").ok() else {
        return bson::doc! { "ok": 0.0, "code": 2, "errmsg": "createUser needs a name" };
    };
    let password = command.get_str("pwd").unwrap_or_default().to_owned();
    let mut roles = Vec::new();
    if let Ok(items) = command.get_array("roles") {
        for item in items {
            if let Some(doc) = item.as_document() {
                roles.push((
                    doc.get_str("role").unwrap_or_default().to_owned(),
                    doc.get_str("db").unwrap_or_default().to_owned(),
                ));
            }
        }
    }
    let mut store = users.lock().expect("users");
    if store.contains_key(name) {
        return bson::doc! { "ok": 0.0, "code": 51003, "errmsg": "User already exists" };
    }
    store.insert(name.to_owned(), FakeUser { password, roles });
    bson::doc! { "ok": 1.0 }
}

fn update_user(command: &Document, users: &Arc<Mutex<HashMap<String, FakeUser>>>) -> Document {
    let Some(name) = command.get_str("updateUser").ok() else {
        return bson::doc! { "ok": 0.0, "code": 2, "errmsg": "updateUser needs a name" };
    };
    let mut store = users.lock().expect("users");
    let Some(user) = store.get_mut(name) else {
        return bson::doc! { "ok": 0.0, "code": 11, "errmsg": "User not found" };
    };
    if let Ok(pwd) = command.get_str("pwd") {
        user.password = pwd.to_owned();
    }
    if let Ok(items) = command.get_array("roles") {
        let mut roles = Vec::new();
        for item in items {
            if let Some(doc) = item.as_document() {
                roles.push((
                    doc.get_str("role").unwrap_or_default().to_owned(),
                    doc.get_str("db").unwrap_or_default().to_owned(),
                ));
            }
        }
        user.roles = roles;
    }
    bson::doc! { "ok": 1.0 }
}

fn drop_user(command: &Document, users: &Arc<Mutex<HashMap<String, FakeUser>>>) -> Document {
    let Some(name) = command.get_str("dropUser").ok() else {
        return bson::doc! { "ok": 0.0, "code": 2, "errmsg": "dropUser needs a name" };
    };
    let mut store = users.lock().expect("users");
    if store.remove(name).is_none() {
        return bson::doc! { "ok": 0.0, "code": 11, "errmsg": "User not found" };
    }
    bson::doc! { "ok": 1.0 }
}

/// `saslStart`: parse the client-first message, answer with salt/iterations.
fn sasl_start(
    command: &Document,
    users: &Arc<Mutex<HashMap<String, FakeUser>>>,
    pending: &mut Option<Pending>,
) -> Document {
    let payload = match command.get("payload") {
        Some(Bson::Binary(binary)) => String::from_utf8_lossy(&binary.bytes).into_owned(),
        _ => return bson::doc! { "ok": 0.0, "code": 2, "errmsg": "no payload" },
    };
    // GS2 header `n,,` then `n=<user>,r=<nonce>`.
    let bare = payload.strip_prefix("n,,").unwrap_or(&payload);
    let mut user = String::new();
    let mut client_nonce = String::new();
    for part in bare.split(',') {
        if let Some(value) = part.strip_prefix("n=") {
            user = unescape(value);
        } else if let Some(value) = part.strip_prefix("r=") {
            client_nonce = value.to_owned();
        }
    }
    if !users.lock().expect("users").contains_key(&user) {
        // Localith's client reads a malformed/unknown result as an auth failure.
        return bson::doc! { "ok": 0.0, "code": 18, "errmsg": "Authentication failed" };
    }
    let salt = b"0123456789abcdef".to_vec();
    let iterations = 4096u32;
    let server_nonce = format!("{client_nonce}SRVNONCE");
    let server_first = format!("r={server_nonce},s={},i={iterations}", B64.encode(&salt));
    *pending = Some(Pending {
        user,
        server_nonce,
        salt: salt.clone(),
        iterations,
        client_first_bare: bare.to_owned(),
    });
    bson::doc! {
        "conversationId": 1,
        "done": false,
        "payload": Bson::Binary(bson::Binary { subtype: bson::spec::BinarySubtype::Generic, bytes: server_first.into_bytes() }),
        "ok": 1.0,
    }
}

/// `saslContinue`: verify the client proof, answer with the server signature.
fn sasl_continue(
    command: &Document,
    users: &Arc<Mutex<HashMap<String, FakeUser>>>,
    pending: &mut Option<Pending>,
    authenticated: &mut bool,
) -> Document {
    let Some(state) = pending.take() else {
        return bson::doc! { "ok": 0.0, "code": 17, "errmsg": "no conversation" };
    };
    // A third empty continue just acknowledges the server-final.
    let empty =
        matches!(command.get("payload"), Some(Bson::Binary(binary)) if binary.bytes.is_empty());
    if empty {
        *authenticated = true;
        return bson::doc! { "conversationId": 1, "done": true, "payload": Bson::Binary(bson::Binary { subtype: bson::spec::BinarySubtype::Generic, bytes: Vec::new() }), "ok": 1.0 };
    }
    let payload = match command.get("payload") {
        Some(Bson::Binary(binary)) => String::from_utf8_lossy(&binary.bytes).into_owned(),
        _ => return bson::doc! { "ok": 0.0, "code": 2, "errmsg": "no payload" },
    };
    let password = match users.lock().expect("users").get(&state.user) {
        Some(user) => user.password.clone(),
        None => return bson::doc! { "ok": 0.0, "code": 18, "errmsg": "Authentication failed" },
    };
    // Server reconstructs AuthMessage and checks the client proof.
    let client_final_without_proof = payload.split(",p=").next().unwrap_or_default().to_owned();
    let server_first = format!(
        "r={},s={},i={}",
        state.server_nonce,
        B64.encode(&state.salt),
        state.iterations
    );
    let auth_message = format!(
        "{},{},{}",
        state.client_first_bare, server_first, client_final_without_proof,
    );
    let salted = salted_password(&password, &state.salt, state.iterations);
    let client_key = hmac(&salted, b"Client Key");
    let stored_key = Sha256::digest(client_key);
    let client_signature = hmac(&stored_key, auth_message.as_bytes());
    // Extract the client proof the client sent.
    let proof_b64 = payload.rsplit(",p=").next().unwrap_or_default();
    let Ok(proof) = B64.decode(proof_b64) else {
        return bson::doc! { "ok": 0.0, "code": 18, "errmsg": "Authentication failed" };
    };
    let expected_proof = xor(&client_key, &client_signature);
    if proof != expected_proof {
        return bson::doc! { "ok": 0.0, "code": 18, "errmsg": "Authentication failed" };
    }
    let server_key = hmac(&salted, b"Server Key");
    let server_signature = hmac(&server_key, auth_message.as_bytes());
    *authenticated = true;
    let server_final = format!("v={}", B64.encode(server_signature));
    bson::doc! {
        "conversationId": 1,
        "done": true,
        "payload": Bson::Binary(bson::Binary { subtype: bson::spec::BinarySubtype::Generic, bytes: server_final.into_bytes() }),
        "ok": 1.0,
    }
}

fn unescape(value: &str) -> String {
    value.replace("=2C", ",").replace("=3D", "=")
}

fn salted_password(password: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, iterations, &mut out);
    out
}

fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac key");
    mac.update(message);
    let mut out = [0u8; 32];
    out.copy_from_slice(&mac.finalize().into_bytes());
    out
}

fn xor(a: &[u8], b: &[u8]) -> Vec<u8> {
    a.iter().zip(b.iter()).map(|(x, y)| x ^ y).collect()
}

// --- OP_MSG framing (the server side of what wire.rs sends) ---

fn read_op_msg(stream: &mut TcpStream) -> std::io::Result<Option<Document>> {
    let mut header = [0u8; 16];
    match stream.read_exact(&mut header) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let length = i32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    if length < 21 {
        return Err(std::io::Error::other("short message"));
    }
    let mut rest = vec![0u8; length as usize - 16];
    stream.read_exact(&mut rest)?;
    // rest = flagBits(4) + kind(1) + doc
    let kind = rest[4];
    if kind != 0 {
        return Err(std::io::Error::other("no kind-0 section"));
    }
    let doc = Document::from_reader(&rest[5..]).map_err(std::io::Error::other)?;
    Ok(Some(doc))
}

fn write_op_msg(stream: &mut TcpStream, doc: &Document) -> std::io::Result<()> {
    let body = doc.to_vec().map_err(std::io::Error::other)?;
    let total = 16 + 4 + 1 + body.len();
    let mut message = Vec::with_capacity(total);
    message.extend_from_slice(&(total as i32).to_le_bytes());
    message.extend_from_slice(&1i32.to_le_bytes()); // requestId
    message.extend_from_slice(&0i32.to_le_bytes()); // responseTo
    message.extend_from_slice(&2013i32.to_le_bytes()); // OP_MSG
    message.extend_from_slice(&0u32.to_le_bytes()); // flagBits
    message.push(0); // kind 0
    message.extend_from_slice(&body);
    stream.write_all(&message)?;
    stream.flush()
}

// --- tests against the fake server ---

use crate::admin::{AdminError, Identifier, PrivilegeLevel, SchemaOwner};
use crate::secret::SecretString;

use super::{
    MongoAdmin, MongoTarget,
    ops::{SYSTEM_DATABASES, role_for},
};

fn target(port: u16) -> MongoTarget {
    MongoTarget::new(port, "admin", SecretString::from("password"))
        .expect("target")
        .with_timeouts(Duration::from_secs(2), Duration::from_secs(2))
}

#[test]
fn an_unauthenticated_command_is_refused_with_unauthorized() {
    // The client can open a connection and send a command without authenticating;
    // the server must answer `ok: 0, code: 13`, which maps to InsufficientPrivilege.
    let server = FakeServer::start();
    let mut conn = super::wire::MongoConnection::connect(
        server.port(),
        Duration::from_secs(2),
        Duration::from_secs(2),
    )
    .expect("connect");
    conn.hello().expect("hello");
    let err = conn
        .command("admin", bson::doc! { "listDatabases": 1 })
        .expect_err("unauthenticated listDatabases must fail");
    let mapped = super::ops::map_wire_err_for_test(err);
    assert_eq!(mapped, AdminError::InsufficientPrivilege);
}

#[test]
fn a_wrong_password_fails_authentication() {
    let server = FakeServer::start();
    let mut conn = super::wire::MongoConnection::connect(
        server.port(),
        Duration::from_secs(2),
        Duration::from_secs(2),
    )
    .expect("connect");
    conn.hello().expect("hello");
    let err = conn
        .authenticate("admin", &SecretString::from("wrong"), "admin")
        .expect_err("wrong password must fail");
    // The server rejects a bad proof with `{ok: 0, code: 18}` (AuthenticationFailed),
    // which the client surfaces as a command error the service maps to AuthFailed.
    assert_eq!(
        super::ops::map_wire_err_for_test(err),
        AdminError::AuthFailed
    );
}

#[test]
fn list_databases_reports_sizes_after_authentication() {
    let server = FakeServer::start();
    let admin = MongoAdmin::new(target(server.port()));
    let dbs = admin.list_databases().expect("list");
    assert_eq!(dbs.len(), 2);
    assert_eq!(dbs[0].name(), "admin");
    assert_eq!(dbs[0].size_bytes(), 40_960);
    assert_eq!(dbs[1].size_bytes(), 8_192);
}

#[test]
fn create_grant_and_drop_user_round_trips() {
    let server = FakeServer::start();
    let admin = MongoAdmin::new(target(server.port()));
    let user = Identifier::role("app_user").expect("user");
    let db = Identifier::new("appdb").expect("db");
    let password = admin.create_user(&user).expect("create user");
    assert_eq!(password.expose().len(), 24);
    admin
        .grant(&user, &db, PrivilegeLevel::ReadWrite)
        .expect("grant");
    let users = admin.list_users().expect("users");
    let app = users
        .iter()
        .find(|u| u.name() == "app_user")
        .expect("app present");
    assert!(!app.is_superuser());
    let admin_user = users.iter().find(|u| u.name() == "admin").expect("admin");
    assert!(admin_user.is_superuser());
    admin.drop_user(&user).expect("drop");
    let after = admin.list_users().expect("users after");
    assert!(after.iter().all(|u| u.name() != "app_user"));
}

#[test]
fn a_name_differing_only_in_case_is_reported_as_already_existing() {
    let server = FakeServer::start();
    let admin = MongoAdmin::new(target(server.port()));
    let db = Identifier::new("APPDB").expect("db");
    let error = admin.create_database(&db).expect_err("case clash");
    assert_eq!(error.code(), "LTH-8104", "{error:?}");
    let message = error.user_message();
    assert!(message.contains("already exists"), "{message}");
    assert!(message.contains("letter case"), "{message}");
}

#[test]
fn the_system_database_refusal_names_the_mongodb_databases() {
    let server = FakeServer::start();
    let admin = MongoAdmin::new(target(server.port()));
    for name in ["admin", "local", "config"] {
        let db = Identifier::new(name).expect("db");
        let error = admin.drop_database(&db, false).expect_err(name);
        assert_eq!(error.code(), "LTH-8118");
        let message = error.user_message();
        assert!(message.contains("(admin, local, config)"), "{message}");
        assert!(!message.contains("mysql"), "{message}");
    }
}

#[test]
fn create_database_refuses_an_existing_name() {
    let server = FakeServer::start();
    let admin = MongoAdmin::new(target(server.port()));
    let existing = Identifier::new("appdb").expect("db");
    let err = admin.create_database(&existing).expect_err("exists");
    assert_eq!(err, AdminError::DatabaseExists);
}

#[test]
fn drop_database_reports_a_missing_database_as_not_found() {
    // The server answers `ok` to `dropDatabase` for a name it never had.
    let server = FakeServer::start();
    let admin = MongoAdmin::new(target(server.port()));
    for name in ["missing", "APPDB"] {
        let db = Identifier::new(name).expect("identifier");
        assert_eq!(
            admin.drop_database(&db, false),
            Err(AdminError::DatabaseNotFound),
            "{name}"
        );
    }
}

#[test]
fn drop_database_drops_one_that_exists() {
    let server = FakeServer::start();
    let admin = MongoAdmin::new(target(server.port()));
    let db = Identifier::new("appdb").expect("identifier");
    assert_eq!(admin.drop_database(&db, false), Ok(()));
}

#[test]
fn drop_database_refuses_a_system_database() {
    let server = FakeServer::start();
    let admin = MongoAdmin::new(target(server.port()));
    for name in SYSTEM_DATABASES {
        let db = Identifier::new(name).expect("identifier");
        assert_eq!(
            admin.drop_database(&db, false),
            Err(AdminError::SystemSchema(SchemaOwner::Mongodb))
        );
    }
}

#[test]
fn role_for_covers_the_two_managed_levels() {
    assert_eq!(role_for(PrivilegeLevel::ReadOnly), "read");
    assert_eq!(role_for(PrivilegeLevel::ReadWrite), "readWrite");
}
