//! A scriptable `DblService` for the W4-B handler and render tests.
//!
//! [`QuietService`](super::test_service::QuietService) is deliberately minimal
//! (three instances, no admin). The W4-B screens need per-call answers and
//! counts, so this service stores what the test set and records how often each
//! W4-B call ran. It answers inline and never emits, the same rule that keeps
//! the gpui test scheduler deterministic.

#![cfg(test)]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use localith_core::clients::{ClientKind, DetectedClient, LaunchPlan};
use localith_core::error::Result;
use localith_core::model::{
    ArchivedData, AuthMode, DeleteMode, EngineKey, InstanceId, InstanceName, InstanceSpec,
    InstanceStatus, Port, Runtime,
};
use localith_core::secret::SecretString;
use localith_core::service::{
    CatalogView, DatabaseInfo, DblService, InstanceView, OperationId, PrivilegeLevel, ServiceEvent,
    ServiceResult, UpdateStatus, UriFormat, UserFacingError, UserInfo,
};
use tokio::sync::broadcast;

/// How many times each W4-B call ran.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CallCounts {
    /// `list_databases`.
    pub list_databases: usize,
    /// `list_users`.
    pub list_users: usize,
    /// `create_database`.
    pub create_database: usize,
    /// `drop_database`.
    pub drop_database: usize,
    /// `create_user`.
    pub create_user: usize,
    /// `reset_superuser_password`.
    pub reset_password: usize,
    /// `detect_clients`.
    pub detect_clients: usize,
    /// `open_in_client`.
    pub open_in_client: usize,
    /// `check_update`.
    pub check_update: usize,
    /// `apply_update`.
    pub apply_update: usize,
    /// `check_update_if_due`.
    pub check_due: usize,
    /// `start_update`.
    pub start_update: usize,
    /// `cancel_operation`.
    pub cancel_operation: usize,
    /// `restart_for_update`.
    pub restart_for_update: usize,
    /// `set_auto_update_check`.
    pub set_auto_check: usize,
    /// `take_pending_update_failure`.
    pub take_pending_failure: usize,
    /// `config_view`.
    pub config_view: usize,
    /// `config_apply`.
    pub config_apply: usize,
    /// `config_restore`.
    pub config_restore: usize,
    /// `config_open_raw`.
    pub config_open_raw: usize,
    /// `config_raw_path`.
    pub config_raw_path: usize,
    /// `start_instance`.
    pub start_instance: usize,
    /// `stop_instance`.
    pub stop_instance: usize,
}

/// What each W4-B call answers. Every field is a `Result` so a test can script a
/// failure exactly where it wants one.
#[derive(Clone)]
pub(crate) struct Script {
    /// `list_databases` and `list_users` answer.
    pub databases: ServiceResult<Vec<DatabaseInfo>>,
    /// `list_users` answer, used only when `databases` is `Ok`.
    pub users: ServiceResult<Vec<UserInfo>>,
    /// `create_database` answer.
    pub create_database: ServiceResult<()>,
    /// `drop_database` answer.
    pub drop_database: ServiceResult<()>,
    /// `create_user` answer (the one-time password).
    pub create_user: ServiceResult<SecretString>,
    /// `reset_superuser_password` answer.
    pub reset_password: ServiceResult<SecretString>,
    /// `connection_uri` answer for the reset flow.
    pub uri: ServiceResult<SecretString>,
    /// `detect_clients` answer.
    pub clients: ServiceResult<Vec<DetectedClient>>,
    /// `open_in_client` answer.
    pub launch: ServiceResult<LaunchPlan>,
    /// `check_update` answer.
    pub update: ServiceResult<UpdateStatus>,
    /// `apply_update` answer.
    pub apply_update: ServiceResult<()>,
    /// `check_update_if_due` answer: `Ok(None)` is a quiet check.
    pub check_due: ServiceResult<Option<UpdateStatus>>,
    /// `start_update` answer.
    pub start_update: ServiceResult<OperationId>,
    /// `restart_for_update` answer.
    pub restart: ServiceResult<()>,
    /// `auto_update_check_enabled` answer.
    pub auto_check: bool,
    /// Whether `cancel_operation` fails.
    pub cancel_fails: bool,
    /// The message a previous run persisted, when one did.
    pub pending_failure: Option<String>,
    /// `config_view` answer (the read model the Config tab renders).
    pub config_view: ServiceResult<localith_core::config::ConfigView>,
    /// `config_apply` answer.
    pub config_apply: ServiceResult<localith_core::config::ConfigApplied>,
    /// `config_restore` answer.
    pub config_restore: ServiceResult<()>,
    /// `config_raw_path` answer.
    pub config_raw_path: ServiceResult<std::path::PathBuf>,
    /// `config_open_raw` answer.
    pub config_open_raw: ServiceResult<localith_core::config::OpenCommand>,
    /// `start_instance` answer: when `Err`, the code is returned as an engine
    /// failure (the service's real `start_instance` error shape).
    pub start_instance: ServiceResult<()>,
    /// `stop_instance` answer: when `Err`, the request itself is refused (the
    /// instance is still running and nothing was queued).
    pub stop_instance: ServiceResult<()>,
}

/// The arguments one mutation was called with.
///
/// The GUI's own guarantee (`F-DBU-01` AC3 "never kill a live session") is a
/// constant argument, so a test has to see the value that crossed the seam, not
/// only that the call happened.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Mutations {
    /// `(instance, name, force)` of every `drop_database` call, in order.
    pub drops: Vec<(InstanceId, String, bool)>,
    /// `(instance, name, database, level)` of every `create_user` call.
    pub users: Vec<(InstanceId, String, String, PrivilegeLevel)>,
    /// `(instance, name, initial collection)` of every create call, in order.
    pub creates: Vec<(InstanceId, String, String)>,
    /// `(instance, changes)` of every `config_apply` call, in order.
    pub config_applies: Vec<(InstanceId, Vec<(String, String)>)>,
    /// Instance of every `config_restore` call, in order.
    pub config_restores: Vec<InstanceId>,
    /// Instance of every `config_open_raw` call, in order.
    pub config_opens: Vec<InstanceId>,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            databases: Ok(sample_databases()),
            users: Ok(sample_users()),
            create_database: Ok(()),
            drop_database: Ok(()),
            create_user: Ok(SecretString::new("pwd-user-0001")),
            reset_password: Ok(SecretString::new("pwd-reset-0001")),
            uri: Ok(SecretString::new(
                "postgresql://postgres:pwd-reset-0001@127.0.0.1:5432/postgres",
            )),
            clients: Ok(sample_clients()),
            launch: Ok(LaunchPlan::new(
                "/usr/bin/psql",
                vec!["postgresql://127.0.0.1:5432/postgres".to_owned()],
                Vec::new(),
                None,
                None,
                None,
            )),
            update: Ok(update_available()),
            apply_update: Ok(()),
            check_due: Ok(Some(update_available())),
            start_update: Ok(OperationId::new("op-update")),
            restart: Ok(()),
            auto_check: true,
            cancel_fails: false,
            pending_failure: None,
            config_view: Ok(sample_config_view()),
            config_apply: Ok(sample_config_applied()),
            config_restore: Ok(()),
            config_raw_path: Ok(std::path::PathBuf::from("/mock/pg-run/postgresql.conf")),
            config_open_raw: Ok(localith_core::config::OpenCommand::for_os(
                localith_core::platform::Os::Linux,
                &std::path::PathBuf::from("/mock/pg-run/postgresql.conf"),
            )),
            start_instance: Ok(()),
            stop_instance: Ok(()),
        }
    }
}

/// The Config tab's sample read model: a PostgreSQL instance with editable and
/// read-only rows and no backup yet.
fn sample_config_view() -> localith_core::config::ConfigView {
    use localith_core::config::{ConfigSetting, ConfigView};
    let mut view = ConfigView::new(
        InstanceId::new(),
        EngineKey::Postgresql,
        std::path::PathBuf::from("/mock/pg-run/postgresql.conf"),
    );
    view.settings.push(ConfigSetting {
        key: "max_connections".to_owned(),
        current: Some("100".to_owned()),
        default: "100".to_owned(),
        unit: String::new(),
        restart_required: true,
        description: localith_core::config::messages::DESC_MAX_CONNECTIONS_PG.to_owned(),
        readonly: false,
    });
    view.settings.push(ConfigSetting {
        key: "shared_buffers".to_owned(),
        current: None,
        default: "128MB".to_owned(),
        unit: "bytes".to_owned(),
        restart_required: true,
        description: localith_core::config::messages::DESC_SHARED_BUFFERS.to_owned(),
        readonly: false,
    });
    view.settings.push(ConfigSetting {
        key: "port".to_owned(),
        current: Some("5432".to_owned()),
        default: "5432".to_owned(),
        unit: String::new(),
        restart_required: false,
        description: localith_core::config::messages::READONLY_LABEL.to_owned(),
        readonly: true,
    });
    view
}

/// A successful apply result with a backup taken an hour ago.
fn sample_config_applied() -> localith_core::config::ConfigApplied {
    localith_core::config::ConfigApplied {
        restart_required: true,
        backup: localith_core::config::BackupInfo {
            taken_at: 1_700_000_000,
            taken_at_secs: 1_700_000_000,
            path: std::path::PathBuf::from("/mock/backups/postgresql.conf.1700000000.bak"),
        },
        changed: 2,
    }
}

fn sample_databases() -> Vec<DatabaseInfo> {
    vec![
        DatabaseInfo::new("postgres", "postgres", 8_388_608),
        DatabaseInfo::new("app", "postgres", 1_048_576),
    ]
}

fn sample_users() -> Vec<UserInfo> {
    vec![
        UserInfo::new("postgres", true, true),
        UserInfo::new("app_rw", true, false),
    ]
}

fn sample_clients() -> Vec<DetectedClient> {
    vec![
        DetectedClient::new(
            ClientKind::TablePlus,
            "/usr/bin/tableplus".into(),
            ClientKind::TablePlus.supported_engines(),
        ),
        DetectedClient::new(
            ClientKind::Psql,
            "/usr/bin/psql".into(),
            ClientKind::Psql.supported_engines(),
        ),
    ]
}

fn update_available() -> UpdateStatus {
    UpdateStatus {
        current: "0.8.0".to_owned(),
        available: Some(localith_core::service::AvailableUpdateView {
            version: "0.9.0".to_owned(),
            tag: "v0.9.0".to_owned(),
            release_notes: "Notes".to_owned(),
            release_url: "https://github.com/rezkycodes/localith/releases/tag/v0.9.0".to_owned(),
            asset_name: "localith-linux-x86_64.tar.gz".to_owned(),
            size_bytes: 1024,
            can_self_update: true,
        }),
        install_kind: localith_core::update::InstallKind::PortableTarball {
            exe_path: "/opt/localith/localith".into(),
        },
        package_manager_hint: None,
        cannot_update_reason: None,
    }
}

/// A service whose W4-B answers the test scripts and whose calls it counts.
#[derive(Clone)]
pub(crate) struct ScriptedService {
    instances: Arc<Vec<InstanceView>>,
    script: Arc<Mutex<Script>>,
    counts: Arc<Mutex<CallCounts>>,
    mutations: Arc<Mutex<Mutations>>,
    tx: broadcast::Sender<ServiceEvent>,
}

impl ScriptedService {
    /// One running and one stopped PostgreSQL instance.
    pub(crate) fn new() -> Self {
        Self::with_extra(Vec::new())
    }

    /// The default cast plus one running instance per `(engine, version)`.
    ///
    /// Tests that need an engine the default cast does not have (MongoDB, whose
    /// create-database path also asks for an initial collection) use this so
    /// every other fixture keeps its two-instance shape.
    pub(crate) fn with_extra(extra: Vec<(EngineKey, String)>) -> Self {
        let mut instances = Vec::new();
        for (name, status) in [
            ("pg-run", InstanceStatus::Running),
            ("pg-stop", InstanceStatus::Stopped),
        ] {
            let spec = InstanceSpec::new(
                InstanceName::new(name).expect("name"),
                EngineKey::Postgresql,
                "17.4",
                Some(Port::new(5432).expect("port")),
                AuthMode::Password,
            )
            .expect("spec");
            let instance = localith_core::model::Instance::new(
                &spec,
                InstanceId::new(),
                status,
                std::time::SystemTime::UNIX_EPOCH,
            );
            instances.push(InstanceView::from_instance(&instance));
        }
        for (engine, version) in extra {
            let name = format!("{}-run", engine.as_str());
            let spec = InstanceSpec::new(
                InstanceName::new(name).expect("name"),
                engine,
                version,
                Some(Port::new(engine.canonical_port()).expect("port")),
                AuthMode::Password,
            )
            .expect("spec");
            let instance = localith_core::model::Instance::new(
                &spec,
                InstanceId::new(),
                InstanceStatus::Running,
                std::time::SystemTime::UNIX_EPOCH,
            );
            instances.push(InstanceView::from_instance(&instance));
        }
        let (tx, _) = broadcast::channel(8);
        Self {
            instances: Arc::new(instances),
            script: Arc::new(Mutex::new(Script::default())),
            counts: Arc::new(Mutex::new(CallCounts::default())),
            mutations: Arc::new(Mutex::new(Mutations::default())),
            tx,
        }
    }

    /// One field of the current script, changed in place.
    pub(crate) fn set<T>(&self, f: impl FnOnce(&mut Script) -> T) -> T {
        let mut script = self.script.lock().expect("script lock");
        f(&mut script)
    }

    /// The call counts of the current script, a snapshot.
    pub(crate) fn counts(&self) -> CallCounts {
        *self.counts.lock().expect("counts lock")
    }

    /// The arguments of every mutation so far, a snapshot.
    pub(crate) fn mutations(&self) -> Mutations {
        self.mutations.lock().expect("mutations lock").clone()
    }

    /// The id of the first instance in the given status.
    pub(crate) fn id_with(&self, status: InstanceStatus) -> InstanceId {
        self.instances
            .iter()
            .find(|view| view.status == status)
            .map(|view| view.id.clone())
            .expect("an instance in that status")
    }

    /// The id of the first instance running `engine`.
    pub(crate) fn id_of(&self, engine: EngineKey) -> InstanceId {
        self.instances
            .iter()
            .find(|view| view.engine == engine)
            .map(|view| view.id.clone())
            .expect("an instance of that engine")
    }

    fn bump(&self, f: impl FnOnce(&mut CallCounts)) {
        f(&mut self.counts.lock().expect("counts lock"));
    }
}

impl DblService for ScriptedService {
    fn list_instances(&self) -> Result<Vec<InstanceView>> {
        Ok(self.instances.as_ref().clone())
    }
    fn catalog(&self) -> Result<CatalogView> {
        Ok(CatalogView {
            status: localith_core::model::CatalogStatus::Fresh,
            banner: None,
            engines: Vec::new(),
        })
    }
    fn refresh_catalog(&self, _force: bool) -> Result<OperationId> {
        Ok(OperationId::new("op-refresh"))
    }
    fn validate_spec(&self, _spec: &InstanceSpec) -> Result<()> {
        Ok(())
    }
    fn suggest_port(&self, _engine: EngineKey) -> Result<Port> {
        Port::new(5433)
    }
    fn create_instance(&self, _spec: InstanceSpec) -> Result<OperationId> {
        Ok(OperationId::new("op-create"))
    }
    fn start_instance(&self, _id: &InstanceId) -> Result<OperationId> {
        self.bump(|counts| counts.start_instance += 1);
        let script = self.script.lock().expect("script lock");
        match &script.start_instance {
            Ok(()) => Ok(OperationId::new("op-start")),
            Err(err) => Err(localith_core::DblError::Engine {
                reason: format!("{} — {}", err.code, err.message),
            }),
        }
    }
    fn stop_instance(&self, _id: &InstanceId) -> Result<OperationId> {
        self.bump(|counts| counts.stop_instance += 1);
        let script = self.script.lock().expect("script lock");
        match &script.stop_instance {
            Ok(()) => Ok(OperationId::new("op-stop")),
            Err(err) => Err(localith_core::DblError::Engine {
                reason: format!("{} — {}", err.code, err.message),
            }),
        }
    }
    fn delete_instance(&self, _id: &InstanceId, _mode: DeleteMode) -> Result<OperationId> {
        Ok(OperationId::new("op-del"))
    }
    fn change_port(&self, _id: &InstanceId, _port: Port) -> Result<()> {
        Ok(())
    }
    fn data_size(&self, _id: &InstanceId) -> Result<u64> {
        Ok(4096)
    }
    fn set_autostart(&self, _id: &InstanceId, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn cancel_operation(&self, _id: &OperationId) -> Result<()> {
        self.bump(|counts| counts.cancel_operation += 1);
        let fails = self.script.lock().expect("script lock").cancel_fails;
        if fails {
            return Err(localith_core::DblError::Cancelled {
                operation: "op".to_owned(),
            });
        }
        Ok(())
    }
    fn connection_uri(&self, _id: &InstanceId, _format: UriFormat) -> Result<SecretString> {
        let script = self.script.lock().expect("script lock");
        match &script.uri {
            Ok(uri) => Ok(uri.clone()),
            Err(err) => Err(localith_core::DblError::InvalidInput {
                field: "scripted",
                reason: format!("{} — {}", err.code, err.message),
            }),
        }
    }
    fn tail_logs(&self, _id: &InstanceId, _lines: usize) -> Result<Vec<String>> {
        Ok(vec!["log line".to_owned()])
    }
    fn watch_logs(&self, _id: &InstanceId, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn list_runtimes(&self) -> Result<Vec<Runtime>> {
        Ok(Vec::new())
    }
    fn remove_runtime(&self, _runtime: &str) -> Result<()> {
        Ok(())
    }
    fn list_archives(&self) -> Result<Vec<ArchivedData>> {
        Ok(Vec::new())
    }
    fn purge_archive(&self, _id: &str) -> Result<()> {
        Ok(())
    }
    fn subscribe(&self) -> broadcast::Receiver<ServiceEvent> {
        self.tx.subscribe()
    }

    // --- W4-B: admin ---------------------------------------------------------
    fn list_databases(&self, _id: &InstanceId) -> ServiceResult<Vec<DatabaseInfo>> {
        self.bump(|counts| counts.list_databases += 1);
        let script = self.script.lock().expect("script lock");
        match &script.databases {
            Ok(rows) => Ok(rows.clone()),
            Err(err) => Err(clone_error(err)),
        }
    }
    fn create_database(&self, id: &InstanceId, name: &str) -> ServiceResult<()> {
        self.create_database_with_collection(
            id,
            name,
            localith_core::admin::mongo::ops::DEFAULT_COLLECTION,
        )
    }
    fn create_database_with_collection(
        &self,
        id: &InstanceId,
        name: &str,
        collection: &str,
    ) -> ServiceResult<()> {
        self.bump(|counts| counts.create_database += 1);
        self.mutations
            .lock()
            .expect("mutations lock")
            .creates
            .push((id.clone(), name.to_owned(), collection.to_owned()));
        let script = self.script.lock().expect("script lock");
        script
            .create_database
            .as_ref()
            .map(|_| ())
            .map_err(clone_error)
    }
    fn drop_database(&self, id: &InstanceId, name: &str, force: bool) -> ServiceResult<()> {
        self.bump(|counts| counts.drop_database += 1);
        self.mutations.lock().expect("mutations lock").drops.push((
            id.clone(),
            name.to_owned(),
            force,
        ));
        let script = self.script.lock().expect("script lock");
        script
            .drop_database
            .as_ref()
            .map(|_| ())
            .map_err(clone_error)
    }
    fn list_users(&self, _id: &InstanceId) -> ServiceResult<Vec<UserInfo>> {
        self.bump(|counts| counts.list_users += 1);
        let script = self.script.lock().expect("script lock");
        match &script.users {
            Ok(rows) => Ok(rows.clone()),
            Err(err) => Err(clone_error(err)),
        }
    }
    fn create_user(
        &self,
        id: &InstanceId,
        name: &str,
        db: &str,
        level: PrivilegeLevel,
    ) -> ServiceResult<SecretString> {
        self.bump(|counts| counts.create_user += 1);
        self.mutations.lock().expect("mutations lock").users.push((
            id.clone(),
            name.to_owned(),
            db.to_owned(),
            level,
        ));
        let script = self.script.lock().expect("script lock");
        match &script.create_user {
            Ok(password) => Ok(password.clone()),
            Err(err) => Err(clone_error(err)),
        }
    }
    fn reset_superuser_password(&self, _id: &InstanceId) -> ServiceResult<SecretString> {
        self.bump(|counts| counts.reset_password += 1);
        let script = self.script.lock().expect("script lock");
        match &script.reset_password {
            Ok(password) => Ok(password.clone()),
            Err(err) => Err(clone_error(err)),
        }
    }

    // --- W4-B: updates -------------------------------------------------------
    fn check_update(&self) -> ServiceResult<UpdateStatus> {
        self.bump(|counts| counts.check_update += 1);
        let script = self.script.lock().expect("script lock");
        match &script.update {
            Ok(status) => Ok(status.clone()),
            Err(err) => Err(clone_error(err)),
        }
    }
    fn apply_update(&self) -> ServiceResult<()> {
        self.bump(|counts| counts.apply_update += 1);
        let script = self.script.lock().expect("script lock");
        script
            .apply_update
            .as_ref()
            .map(|_| ())
            .map_err(clone_error)
    }
    fn check_update_if_due(&self) -> ServiceResult<Option<UpdateStatus>> {
        self.bump(|counts| counts.check_due += 1);
        let script = self.script.lock().expect("script lock");
        match &script.check_due {
            Ok(status) => Ok(status.clone()),
            Err(err) => Err(clone_error(err)),
        }
    }
    fn auto_update_check_enabled(&self) -> Result<bool> {
        Ok(self.script.lock().expect("script lock").auto_check)
    }
    fn set_auto_update_check(&self, _enabled: bool) -> Result<()> {
        self.bump(|counts| counts.set_auto_check += 1);
        Ok(())
    }
    fn start_update(&self) -> ServiceResult<OperationId> {
        self.bump(|counts| counts.start_update += 1);
        let script = self.script.lock().expect("script lock");
        match &script.start_update {
            Ok(op) => Ok(op.clone()),
            Err(err) => Err(clone_error(err)),
        }
    }
    fn take_pending_update_failure(&self) -> Result<Option<String>> {
        self.bump(|counts| counts.take_pending_failure += 1);
        // `take_` is one-shot, as the real service is: the note is consumed.
        let message = self
            .script
            .lock()
            .expect("script lock")
            .pending_failure
            .take();
        Ok(message)
    }
    fn restart_for_update(&self) -> ServiceResult<()> {
        self.bump(|counts| counts.restart_for_update += 1);
        let script = self.script.lock().expect("script lock");
        script.restart.as_ref().map(|_| ()).map_err(clone_error)
    }

    // --- W4-B: open in -------------------------------------------------------
    fn detect_clients(&self, _refresh: bool) -> ServiceResult<Vec<DetectedClient>> {
        self.bump(|counts| counts.detect_clients += 1);
        let script = self.script.lock().expect("script lock");
        match &script.clients {
            Ok(clients) => Ok(clients.clone()),
            Err(err) => Err(clone_error(err)),
        }
    }
    fn open_in_client(
        &self,
        _id: &InstanceId,
        _client: ClientKind,
        _dry_run: bool,
    ) -> ServiceResult<LaunchPlan> {
        self.bump(|counts| counts.open_in_client += 1);
        let script = self.script.lock().expect("script lock");
        match &script.launch {
            Ok(plan) => Ok(plan.clone()),
            Err(err) => Err(clone_error(err)),
        }
    }

    // --- Config editor (F-CFG) ----------------------------------------------
    fn config_view(&self, _id: &InstanceId) -> ServiceResult<localith_core::config::ConfigView> {
        self.bump(|counts| counts.config_view += 1);
        let script = self.script.lock().expect("script lock");
        match &script.config_view {
            Ok(view) => Ok(view.clone()),
            Err(err) => Err(clone_error(err)),
        }
    }
    fn config_apply(
        &self,
        id: &InstanceId,
        changes: Vec<(String, String)>,
    ) -> ServiceResult<localith_core::config::ConfigApplied> {
        self.bump(|counts| counts.config_apply += 1);
        self.mutations
            .lock()
            .expect("mutations lock")
            .config_applies
            .push((id.clone(), changes));
        let script = self.script.lock().expect("script lock");
        match &script.config_apply {
            Ok(applied) => Ok(applied.clone()),
            Err(err) => Err(clone_error(err)),
        }
    }
    fn config_restore(&self, id: &InstanceId) -> ServiceResult<()> {
        self.bump(|counts| counts.config_restore += 1);
        self.mutations
            .lock()
            .expect("mutations lock")
            .config_restores
            .push(id.clone());
        let script = self.script.lock().expect("script lock");
        script
            .config_restore
            .as_ref()
            .map(|_| ())
            .map_err(clone_error)
    }
    fn config_raw_path(&self, _id: &InstanceId) -> ServiceResult<std::path::PathBuf> {
        self.bump(|counts| counts.config_raw_path += 1);
        let script = self.script.lock().expect("script lock");
        match &script.config_raw_path {
            Ok(path) => Ok(path.clone()),
            Err(err) => Err(clone_error(err)),
        }
    }
    fn config_open_raw(
        &self,
        id: &InstanceId,
    ) -> ServiceResult<localith_core::config::OpenCommand> {
        self.bump(|counts| counts.config_open_raw += 1);
        self.mutations
            .lock()
            .expect("mutations lock")
            .config_opens
            .push(id.clone());
        let script = self.script.lock().expect("script lock");
        match &script.config_open_raw {
            Ok(command) => Ok(command.clone()),
            Err(err) => Err(clone_error(err)),
        }
    }
}

/// `UserFacingError` is `Clone`, so a scripted failure is returned unchanged.
fn clone_error(err: &UserFacingError) -> UserFacingError {
    err.clone()
}
