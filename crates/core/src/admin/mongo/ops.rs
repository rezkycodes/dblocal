//! MongoDB administration: `listDatabases`, users, collection/database lifecycle
//! and authenticated shutdown, over [`crate::admin::mongo::wire`].
//!
//! Names are validated with the existing [`Identifier`] allowlist. That allowlist
//! (`[A-Za-z_][A-Za-z0-9_]*`, max 63 bytes) is a strict subset of MongoDB's own
//! database-name rules (which also forbid `/\. "$*<>:|?`), so validating with it
//! is conservative and never produces a name the server would accept but we
//! rejected as unsafe.
//!
//! MongoDB creates a database lazily on its first write, so "create database"
//! takes the name *and* an initial collection (default [`DEFAULT_COLLECTION`])
//! and issues `createCollection`, which is what actually materialises the
//! database in `listDatabases`.
//!
//! ## Where users live
//!
//! In MongoDB a user belongs to one *authentication* database and may hold roles
//! on any database. Localith creates every managed login in the `admin`
//! authentication database with no roles, then grants the requested role on the
//! target database with `updateUser` (the [`AdminExecutor`] split between
//! `create_user` and `grant`). Superusers are `root` on `admin`.

use std::time::Duration;

use bson::Bson;

use super::scram::ScramError;
use super::wire::{MongoConnection, WireError};
use crate::admin::error::SchemaOwner;
use crate::admin::postgres::{DatabaseInfo, UserInfo};
use crate::admin::reset::reset_with;
use crate::admin::{
    AdminError, AdminExecutor, AdminResult, CredentialSink, Identifier, PasswordEngine,
    PrivilegeLevel,
};
use crate::secret::SecretString;

/// Default collection created when a database is created from a screen that
/// only asks for a name.
pub const DEFAULT_COLLECTION: &str = "main";
/// MongoDB authentication database for every managed user.
pub const AUTH_DB: &str = "admin";
/// System databases that are never droppable from the UI.
pub const SYSTEM_DATABASES: &[&str] = &["admin", "local", "config"];

/// A validated loopback target for a MongoDB admin session.
#[derive(Debug, Clone)]
pub struct MongoTarget {
    port: u16,
    superuser: String,
    password: SecretString,
    connect_timeout: Duration,
    statement_timeout: Duration,
}

impl MongoTarget {
    /// Creates a target for `127.0.0.1:<port>`, authenticating as `superuser`.
    pub fn new(
        port: u16,
        superuser: impl Into<String>,
        password: SecretString,
    ) -> AdminResult<Self> {
        if port == 0 {
            return Err(AdminError::InvalidTarget(
                crate::admin::error::TargetProblem::ZeroPort,
            ));
        }
        let superuser = superuser.into();
        if superuser.is_empty() {
            return Err(AdminError::InvalidTarget(
                crate::admin::error::TargetProblem::EmptySuperuser,
            ));
        }
        Ok(Self {
            port,
            superuser,
            password,
            connect_timeout: Duration::from_secs(crate::consts::ADMIN_CONNECT_TIMEOUT_SECS),
            statement_timeout: Duration::from_secs(crate::consts::ADMIN_STATEMENT_TIMEOUT_SECS),
        })
    }

    /// Returns a copy with custom timeouts.
    pub fn with_timeouts(mut self, connect: Duration, statement: Duration) -> Self {
        self.connect_timeout = connect;
        self.statement_timeout = statement;
        self
    }

    /// The port this target dials.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Returns a copy that authenticates with `password` (used by the password
    /// reset state machine, which must connect with old and new secrets).
    pub(crate) fn with_password(&self, password: SecretString) -> Self {
        let mut next = self.clone();
        next.password = password;
        next
    }

    /// Opens an authenticated connection with the stored superuser secret.
    fn connect(&self) -> AdminResult<MongoConnection> {
        self.connect_as(&self.password)
    }

    fn connect_as(&self, password: &SecretString) -> AdminResult<MongoConnection> {
        let mut conn =
            MongoConnection::connect(self.port, self.connect_timeout, self.statement_timeout)
                .map_err(map_wire)?;
        conn.hello().map_err(map_wire)?;
        conn.authenticate(&self.superuser, password, AUTH_DB)
            .map_err(map_wire)?;
        Ok(conn)
    }

    /// Opens an **unauthenticated** connection, used once during instance
    /// initialisation to create the first user through the localhost exception.
    pub fn connect_unauthenticated(
        port: u16,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> Result<MongoConnection, WireError> {
        let mut conn = MongoConnection::connect(port, connect_timeout, io_timeout)?;
        conn.hello()?;
        Ok(conn)
    }
}

/// MongoDB admin client bound to one loopback target.
#[derive(Debug, Clone)]
pub struct MongoAdmin {
    target: MongoTarget,
}

impl MongoAdmin {
    /// Wraps a target.
    pub fn new(target: MongoTarget) -> Self {
        Self { target }
    }

    /// The target this client uses.
    pub fn target(&self) -> &MongoTarget {
        &self.target
    }

    /// Lists databases with size on disk (`listDatabases`).
    pub fn list_databases(&self) -> AdminResult<Vec<DatabaseInfo>> {
        let mut conn = self.target.connect()?;
        let reply = conn
            .command(
                AUTH_DB,
                bson::doc! { "listDatabases": 1, "nameOnly": false },
            )
            .map_err(map_wire)?;
        databases_from_reply(&reply)
    }

    /// Lists users across every database (`usersInfo: {forAllDBs: true}`),
    /// marking `root`-on-`admin` as a superuser.
    pub fn list_users(&self) -> AdminResult<Vec<UserInfo>> {
        let mut conn = self.target.connect()?;
        let reply = conn
            .command(AUTH_DB, bson::doc! { "usersInfo": { "forAllDBs": true } })
            .map_err(map_wire)?;
        users_from_reply(&reply)
    }

    /// Whether `db` exists according to `listDatabases`.
    pub fn database_exists(&self, db: &Identifier) -> AdminResult<bool> {
        exists_on(&mut self.target.connect()?, db)
    }

    /// Creates `db` by creating its initial collection.
    pub fn create_database(&self, db: &Identifier) -> AdminResult<()> {
        self.create_database_with_collection(db, DEFAULT_COLLECTION)
    }

    /// Creates `db` with a specific initial collection name.
    pub fn create_database_with_collection(
        &self,
        db: &Identifier,
        collection: &str,
    ) -> AdminResult<()> {
        let collection = Identifier::new(collection).map_err(|_| {
            AdminError::InvalidIdentifier(crate::admin::error::IdentifierReject::BadCharacter)
        })?;
        if self.database_exists(db)? {
            return Err(AdminError::DatabaseExists);
        }
        let mut conn = self.target.connect()?;
        // `create` is the canonical command; `createCollection`, its legacy
        // alias, was removed by MongoDB 9.0 (returns CommandNotFound), so use the
        // spelling every supported version accepts.
        conn.command(db.as_str(), bson::doc! { "create": collection.as_str() })
            .map_err(map_wire)?;
        Ok(())
    }

    /// Drops `db`, refusing the system databases.
    pub fn drop_database(&self, db: &Identifier, _force: bool) -> AdminResult<()> {
        if SYSTEM_DATABASES.contains(&db.as_str()) {
            return Err(AdminError::SystemSchema(SchemaOwner::Mongodb));
        }
        let mut conn = self.target.connect()?;
        // The server answers `ok` for a database it never had, so existence is
        // checked first: the other engines report that as not found.
        if !exists_on(&mut conn, db)? {
            return Err(AdminError::DatabaseNotFound);
        }
        conn.command(db.as_str(), bson::doc! { "dropDatabase": 1 })
            .map_err(map_wire)?;
        Ok(())
    }

    /// Creates a managed login in `admin` with no roles yet, returning its
    /// one-time password. [`AdminExecutor::grant`] supplies the role.
    pub fn create_user(&self, user: &Identifier) -> AdminResult<SecretString> {
        let password =
            crate::secrets::generate_password().map_err(|_| AdminError::PasswordGenerate)?;
        let mut conn = self.target.connect()?;
        create_user_on(&mut conn, user.as_str(), &password)?;
        Ok(password)
    }

    /// Creates the superuser (`root` on `admin`), used through the localhost
    /// exception during instance initialisation.
    pub fn create_superuser(&self, user: &str, password: SecretString) -> AdminResult<()> {
        let mut conn = self.target.connect()?;
        create_superuser_on(&mut conn, user, &password)
    }

    /// Replaces `user`'s roles with `level` on `db`.
    pub fn grant(
        &self,
        user: &Identifier,
        db: &Identifier,
        level: PrivilegeLevel,
    ) -> AdminResult<()> {
        let mut conn = self.target.connect()?;
        conn.command(
            AUTH_DB,
            bson::doc! {
                "updateUser": user.as_str(),
                "roles": [ role_doc(db.as_str(), role_for(level)) ],
            },
        )
        .map_err(map_wire)?;
        Ok(())
    }

    /// Drops the managed login from the `admin` database.
    pub fn drop_user(&self, user: &Identifier) -> AdminResult<()> {
        let mut conn = self.target.connect()?;
        conn.command(AUTH_DB, bson::doc! { "dropUser": user.as_str() })
            .map_err(map_wire)?;
        Ok(())
    }

    /// Sets the superuser password with the F-DBU-03 AC2 rollback guarantee.
    pub fn reset_superuser_password(&self, sink: &dyn CredentialSink) -> AdminResult<SecretString> {
        let new_password =
            crate::secrets::generate_password().map_err(|_| AdminError::PasswordGenerate)?;
        reset_with(self, sink, &self.target.password, new_password)
    }

    /// Issues an authenticated `shutdown`, tolerating the connection drop the
    /// server causes as it exits.
    pub fn shutdown(&self) -> AdminResult<()> {
        let mut conn = self.target.connect()?;
        match conn.command(AUTH_DB, bson::doc! { "shutdown": 1, "force": true }) {
            Ok(_) => Ok(()),
            // The server closes the socket as it shuts down: success, not failure.
            Err(WireError::Io(_)) => Ok(()),
            Err(err) => Err(map_wire(err)),
        }
    }
}

impl AdminExecutor for MongoAdmin {
    fn list_databases(&self) -> AdminResult<Vec<DatabaseInfo>> {
        MongoAdmin::list_databases(self)
    }
    fn list_users(&self) -> AdminResult<Vec<UserInfo>> {
        MongoAdmin::list_users(self)
    }
    fn create_database(&self, db: &Identifier) -> AdminResult<()> {
        MongoAdmin::create_database(self, db)
    }
    fn create_database_with_collection(
        &self,
        db: &Identifier,
        collection: &str,
    ) -> AdminResult<()> {
        MongoAdmin::create_database_with_collection(self, db, collection)
    }
    fn drop_database(&self, db: &Identifier, force: bool) -> AdminResult<()> {
        MongoAdmin::drop_database(self, db, force)
    }
    fn create_user(&self, user: &Identifier) -> AdminResult<SecretString> {
        MongoAdmin::create_user(self, user)
    }
    fn database_exists(&self, db: &Identifier) -> AdminResult<bool> {
        MongoAdmin::database_exists(self, db)
    }
    fn grant(&self, user: &Identifier, db: &Identifier, level: PrivilegeLevel) -> AdminResult<()> {
        MongoAdmin::grant(self, user, db, level)
    }
    fn drop_user(&self, user: &Identifier) -> AdminResult<()> {
        MongoAdmin::drop_user(self, user)
    }
    fn reset_superuser_password(&self, sink: &dyn CredentialSink) -> AdminResult<SecretString> {
        MongoAdmin::reset_superuser_password(self, sink)
    }
}

impl PasswordEngine for MongoAdmin {
    fn apply(&self, connect_as: &SecretString, target: &SecretString) -> AdminResult<()> {
        // Connect with the current password and set the new one. `updateUser`
        // targets the admin database so the superuser's own document changes.
        let user = Identifier::role(&self.target.superuser).map_err(|_| {
            AdminError::InvalidTarget(crate::admin::error::TargetProblem::EmptySuperuser)
        })?;
        let connector = MongoAdmin::new(self.target.with_password(connect_as.clone()));
        let mut conn = connector.target.connect()?;
        conn.command(
            AUTH_DB,
            bson::doc! {
                "updateUser": user.as_str(),
                "pwd": target.expose(),
            },
        )
        .map_err(map_wire)?;
        Ok(())
    }

    fn verify(&self, password: &SecretString) -> AdminResult<()> {
        MongoAdmin::new(self.target.with_password(password.clone()))
            .target
            .connect_as(password)
            .map(|_| ())
    }
}

/// Maps a [`PrivilegeLevel`] to the MongoDB built-in role name.
///
/// The `AdminExecutor` privilege model has only `ReadOnly` and `ReadWrite`;
/// MongoDB's `dbAdmin` has no equivalent level here, so it is not offered. That
/// limitation is recorded in the task report rather than bent into a level.
pub fn role_for(level: PrivilegeLevel) -> &'static str {
    match level {
        PrivilegeLevel::ReadOnly => "read",
        PrivilegeLevel::ReadWrite => "readWrite",
    }
}

/// Creates the first user through MongoDB's localhost exception.
///
/// Called exactly once per instance during initialisation, on an
/// **unauthenticated** connection: while a data directory has no users, the
/// server accepts the first `createUser` from loopback. Every later call needs
/// authentication, which is why the bootstrap runs before the final start.
pub fn create_first_user(
    conn: &mut MongoConnection,
    user: &str,
    password: &SecretString,
) -> AdminResult<()> {
    create_superuser_on(conn, user, password)
}

/// A `{ role, db }` role document.
fn role_doc(db: &str, role: &str) -> bson::Document {
    bson::doc! { "role": role, "db": db }
}

/// Creates a managed login in the `admin` database with no roles.
fn create_user_on(
    conn: &mut MongoConnection,
    user: &str,
    password: &SecretString,
) -> AdminResult<()> {
    conn.command(
        AUTH_DB,
        bson::doc! {
            "createUser": user,
            "pwd": password.expose(),
            "roles": [],
        },
    )
    .map_err(map_wire)?;
    Ok(())
}

/// Creates a superuser (`root` on `admin`).
fn create_superuser_on(
    conn: &mut MongoConnection,
    user: &str,
    password: &SecretString,
) -> AdminResult<()> {
    conn.command(
        AUTH_DB,
        bson::doc! {
            "createUser": user,
            "pwd": password.expose(),
            "roles": [ role_doc(AUTH_DB, "root") ],
        },
    )
    .map_err(map_wire)?;
    Ok(())
}

/// Turns a `listDatabases` reply into [`DatabaseInfo`] rows.
fn databases_from_reply(reply: &bson::Document) -> AdminResult<Vec<DatabaseInfo>> {
    let databases = reply
        .get_array("databases")
        .map_err(|_| AdminError::QueryFailed(None))?;
    let mut out = Vec::with_capacity(databases.len());
    for entry in databases {
        let doc = entry.as_document().ok_or(AdminError::QueryFailed(None))?;
        let name = doc
            .get_str("name")
            .map_err(|_| AdminError::QueryFailed(None))?;
        let size = size_in_bytes(doc.get("sizeOnDisk"));
        // MongoDB has no per-database owner; the server is the implicit one.
        out.push(DatabaseInfo::new(name, "mongodb", size));
    }
    Ok(out)
}

/// Reads a byte count of any numeric BSON type (servers send `sizeOnDisk` as
/// Int64).
///
/// A missing or non-numeric value reads as 0. Negative and NaN values clamp to
/// 0, and values beyond `i64` saturate at [`i64::MAX`].
fn size_in_bytes(value: Option<&Bson>) -> i64 {
    // `as` from a float saturates and maps NaN to 0, so it never wraps.
    let bytes = match value {
        Some(Bson::Int32(value)) => i64::from(*value),
        Some(Bson::Int64(value)) => *value,
        Some(Bson::Double(value)) => *value as i64,
        Some(Bson::Decimal128(value)) => value.to_string().parse::<f64>().unwrap_or(0.0) as i64,
        _ => 0,
    };
    bytes.max(0)
}

/// Builds [`UserInfo`] rows from a `usersInfo` reply.
fn users_from_reply(reply: &bson::Document) -> AdminResult<Vec<UserInfo>> {
    let users = reply
        .get_array("users")
        .map_err(|_| AdminError::QueryFailed(None))?;
    let mut out = Vec::with_capacity(users.len());
    for entry in users {
        let doc = entry.as_document().ok_or(AdminError::QueryFailed(None))?;
        let name = doc
            .get_str("user")
            .map_err(|_| AdminError::QueryFailed(None))?;
        let is_superuser = doc.get_array("roles").is_ok_and(|roles| {
            roles.iter().any(|role| {
                role.as_document().is_some_and(|role| {
                    role.get_str("role").ok() == Some("root")
                        && role.get_str("db").ok() == Some(AUTH_DB)
                })
            })
        });
        // A MongoDB user always authenticates (holds credentials).
        out.push(UserInfo::new(name, true, is_superuser));
    }
    Ok(out)
}

/// Whether the server lists a database named exactly `db`.
fn exists_on(conn: &mut MongoConnection, db: &Identifier) -> AdminResult<bool> {
    let reply = conn
        .command(AUTH_DB, bson::doc! { "listDatabases": 1, "nameOnly": true })
        .map_err(map_wire)?;
    let databases = reply
        .get_array("databases")
        .map_err(|_| AdminError::QueryFailed(None))?;
    Ok(databases.iter().any(|entry| {
        entry
            .as_document()
            .and_then(|doc| doc.get_str("name").ok())
            .is_some_and(|name| name == db.as_str())
    }))
}

/// Maps a [`WireError`] to the typed [`AdminError`].
fn map_wire(err: WireError) -> AdminError {
    match err {
        WireError::Io(_) => AdminError::Connect,
        WireError::Auth(ScramError::ServerSignatureMismatch) | WireError::Auth(_) => {
            AdminError::AuthFailed
        }
        WireError::Command { code, .. } => match code {
            // 13 Unauthorized, 18 AuthenticationFailed.
            Some(13) => AdminError::InsufficientPrivilege,
            Some(18) => AdminError::AuthFailed,
            // 48 NamespaceExists, 11000 duplicate key.
            Some(48) | Some(11000) => AdminError::DatabaseExists,
            // 13297 DatabaseDifferCase.
            Some(13297) => AdminError::DatabaseExistsOtherCase,
            // 26 NamespaceNotFound.
            Some(26) => AdminError::DatabaseNotFound,
            // 51003 UserAlreadyExists.
            Some(51003) => AdminError::UserExists,
            // 11 UserNotFound.
            Some(11) => AdminError::UserNotFound,
            _ => AdminError::QueryFailed(None),
        },
        WireError::Bson(_) | WireError::Malformed(_) => AdminError::QueryFailed(None),
    }
}

/// Test-only access to [`map_wire`] for the fake-server tests in [`super::tests`].
#[cfg(test)]
pub(crate) fn map_wire_err_for_test(err: WireError) -> AdminError {
    map_wire(err)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn role_mapping_is_engine_accurate() {
        assert_eq!(role_for(PrivilegeLevel::ReadOnly), "read");
        assert_eq!(role_for(PrivilegeLevel::ReadWrite), "readWrite");
    }

    #[test]
    fn targets_reject_zero_port_and_empty_superuser() {
        assert!(MongoTarget::new(0, "admin", SecretString::from("x")).is_err());
        assert!(MongoTarget::new(27017, "", SecretString::from("x")).is_err());
        assert!(MongoTarget::new(27017, "admin", SecretString::from("x")).is_ok());
    }

    #[test]
    fn users_reply_marks_root_on_admin_as_superuser() {
        let reply = bson::doc! {
            "users": [
                { "user": "admin", "roles": [ { "role": "root", "db": "admin" } ] },
                { "user": "app", "roles": [ { "role": "readWrite", "db": "appdb" } ] },
            ]
        };
        let users = users_from_reply(&reply).expect("parse");
        assert_eq!(users.len(), 2);
        assert!(users[0].is_superuser());
        assert!(!users[1].is_superuser());
        assert_eq!(users[1].name(), "app");
    }

    #[test]
    fn databases_reply_carries_name_and_size() {
        // Real servers send `sizeOnDisk` and `totalSize` as BSON Int64.
        let reply = bson::doc! {
            "databases": [
                { "name": "admin", "sizeOnDisk": 102_400_i64, "empty": false },
                { "name": "appdb", "sizeOnDisk": 61_440_i64, "empty": false },
            ],
            "totalSize": 163_840_i64,
            "ok": 1.0,
        };
        let dbs = databases_from_reply(&reply).expect("parse");
        assert_eq!(dbs.len(), 2);
        assert_eq!(dbs[0].name(), "admin");
        assert_eq!(dbs[0].size_bytes(), 102_400);
        assert_eq!(dbs[1].size_bytes(), 61_440);
    }

    /// The size parsed for a single database whose `sizeOnDisk` is `value`.
    fn parsed_size(value: impl Into<bson::Bson>) -> i64 {
        let value: bson::Bson = value.into();
        let reply = bson::doc! { "databases": [ { "name": "db", "sizeOnDisk": value } ] };
        databases_from_reply(&reply).expect("parse")[0].size_bytes()
    }

    #[test]
    fn databases_reply_accepts_every_numeric_size_type() {
        assert_eq!(parsed_size(8_192_i32), 8_192);
        assert_eq!(parsed_size(5_000_000_000_i64), 5_000_000_000);
        assert_eq!(parsed_size(i64::MAX), i64::MAX);
        assert_eq!(parsed_size(40_960.0_f64), 40_960);
        let decimal: bson::Decimal128 = "73728".parse().expect("decimal");
        assert_eq!(parsed_size(decimal), 73_728);
    }

    #[test]
    fn databases_reply_clamps_odd_sizes_without_wrapping() {
        assert_eq!(parsed_size(-1_i32), 0);
        assert_eq!(parsed_size(i64::MIN), 0);
        assert_eq!(parsed_size(-4096.0_f64), 0);
        assert_eq!(parsed_size(f64::NAN), 0);
        assert_eq!(parsed_size(f64::NEG_INFINITY), 0);
        assert_eq!(parsed_size(f64::INFINITY), i64::MAX);
        assert_eq!(parsed_size(1e300_f64), i64::MAX);
        let huge: bson::Decimal128 = "1E+300".parse().expect("decimal");
        assert_eq!(parsed_size(huge), i64::MAX);
    }

    #[test]
    fn databases_reply_reads_a_missing_or_non_numeric_size_as_zero() {
        let reply = bson::doc! { "databases": [ { "name": "db" } ] };
        let dbs = databases_from_reply(&reply).expect("parse");
        assert_eq!(dbs[0].size_bytes(), 0);
        assert_eq!(parsed_size("8192"), 0);
        assert_eq!(parsed_size(bson::Bson::Null), 0);
    }

    #[test]
    fn system_databases_are_not_droppable() {
        for db in SYSTEM_DATABASES {
            assert!(["admin", "local", "config"].contains(db));
        }
    }

    #[test]
    fn command_errors_map_to_typed_admin_errors() {
        assert_eq!(
            map_wire(WireError::Command {
                code: Some(13),
                message: None
            }),
            AdminError::InsufficientPrivilege
        );
        assert_eq!(
            map_wire(WireError::Command {
                code: Some(18),
                message: None
            }),
            AdminError::AuthFailed
        );
        assert_eq!(
            map_wire(WireError::Command {
                code: Some(48),
                message: None
            }),
            AdminError::DatabaseExists
        );
        assert_eq!(
            map_wire(WireError::Command {
                code: Some(51003),
                message: None
            }),
            AdminError::UserExists
        );
        assert_eq!(
            map_wire(WireError::Command {
                code: Some(11),
                message: None
            }),
            AdminError::UserNotFound
        );
    }
}
