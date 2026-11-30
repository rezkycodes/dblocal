//! What a one-shot process sees for an engine that died while nothing watched.
//!
//! A CLI command reads the rows right after the service opens, long before
//! background reconciliation can finish, so a service asked to witness deaths
//! settles dead `Running` rows before `new` returns.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::model::{
    AuthMode, EngineKey, Instance, InstanceId, InstanceName, InstanceSpec, InstanceStatus, Port,
};
use crate::paths::DblPaths;
use crate::process::identity::ProcessIdentity;
use crate::process::probe::ProcessProbe;
use crate::service::{DblService, LocalService, ServiceOptions};
use crate::store::Store;

use super::harness::{FakeProcs, FakeSecrets, test_port};

const EXE: &str = "/fake/engine/bin/postgres";

struct Home {
    _dir: tempfile::TempDir,
    paths: DblPaths,
    procs: Arc<FakeProcs>,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = DblPaths::with_root(dir.path());
        let home = Self {
            _dir: dir,
            paths,
            procs: Arc::new(FakeProcs::new()),
        };
        // The first open creates the database the rows are seeded into.
        drop(home.open(false));
        home
    }

    /// A service over this home with background work off, so only what `new`
    /// itself does is observed.
    fn open(&self, witness_deaths: bool) -> LocalService {
        let options = ServiceOptions {
            probe: Some(Arc::clone(&self.procs) as Arc<dyn ProcessProbe + Send + Sync>),
            secrets: Some(Arc::new(FakeSecrets::new())),
            auto_start: Some(false),
            witness_deaths,
            ..ServiceOptions::default()
        };
        LocalService::new(self.paths.clone(), options).expect("service")
    }

    fn store(&self) -> Store {
        Store::open(&self.paths).expect("store")
    }

    fn seed(&self, status: InstanceStatus, identity: &ProcessIdentity) -> InstanceId {
        let id = InstanceId::new();
        let spec = InstanceSpec::new(
            InstanceName::new("witnessed").expect("name"),
            EngineKey::Postgresql,
            "18.7",
            Some(Port::new(test_port()).expect("port")),
            AuthMode::Password,
        )
        .expect("spec");
        let row = Instance::new(&spec, id.clone(), status, SystemTime::now()).with_process(
            identity.pid(),
            identity.started_at(),
            identity.exe().to_path_buf(),
        );
        self.store().insert_instance(&row).expect("insert");
        id
    }

    fn dead(&self) -> ProcessIdentity {
        let identity = self.procs.spawn(EXE);
        self.procs.kill(identity.pid());
        identity
    }

    fn row(&self, id: &InstanceId) -> Instance {
        self.store().get_instance(id).expect("read").expect("row")
    }
}

#[test]
fn a_dead_engine_reads_as_failed_as_soon_as_the_service_opens() {
    let home = Home::new();
    let id = home.seed(InstanceStatus::Running, &home.dead());

    let service = home.open(true);

    let view = service.list_instances().expect("list").remove(0);
    assert_eq!(view.status, InstanceStatus::Failed);
    assert!(view.failure.is_some(), "a crash carries its diagnosis");
    assert_eq!(home.row(&id).pid(), None, "the dead identity is forgotten");
}

#[test]
fn a_live_engine_stays_running() {
    let home = Home::new();
    let identity = home.procs.spawn(EXE);
    let id = home.seed(InstanceStatus::Running, &identity);

    let _service = home.open(true);

    assert_eq!(home.row(&id).status(), InstanceStatus::Running);
    assert_eq!(home.row(&id).pid(), Some(identity.pid()));
}

#[test]
fn an_engine_that_predates_this_boot_reads_as_stopped() {
    let home = Home::new();
    let identity = home.dead();
    let id = home.seed(InstanceStatus::Running, &identity);
    home.procs
        .set_booted_at(identity.started_at() + Duration::from_secs(60));

    let _service = home.open(true);

    assert_eq!(home.row(&id).status(), InstanceStatus::Stopped);
    assert_eq!(home.row(&id).pid(), None);
}

#[test]
fn rows_owned_by_another_operation_are_left_alone() {
    for status in [
        InstanceStatus::Starting,
        InstanceStatus::Stopping,
        InstanceStatus::Initializing,
        InstanceStatus::Deleting,
    ] {
        let home = Home::new();
        let identity = home.dead();
        let id = home.seed(status, &identity);

        let _service = home.open(true);

        assert_eq!(home.row(&id).status(), status);
        assert_eq!(home.row(&id).pid(), Some(identity.pid()));
    }
}

#[test]
fn a_service_that_was_not_asked_to_witness_changes_nothing_on_open() {
    let home = Home::new();
    let id = home.seed(InstanceStatus::Running, &home.dead());

    let _service = home.open(false);

    assert_eq!(home.row(&id).status(), InstanceStatus::Running);
}

#[test]
fn a_death_never_overwrites_a_row_that_was_restarted_meanwhile() {
    // Another process stopped and restarted the instance between the probe and
    // the write: the row is `Running` again, with a different process.
    let home = Home::new();
    let old = home.dead();
    let new = home.procs.spawn(EXE);
    let id = home.seed(InstanceStatus::Running, &new);

    let won = home
        .store()
        .clear_dead_process(&id, &old, InstanceStatus::Failed)
        .expect("write");

    assert!(!won);
    assert_eq!(home.row(&id).status(), InstanceStatus::Running);
    assert_eq!(home.row(&id).pid(), Some(new.pid()));
}

#[test]
fn stopping_a_crashed_instance_reports_that_nothing_is_running() {
    let home = Home::new();
    home.seed(InstanceStatus::Running, &home.dead());
    let service = home.open(true);
    let id = service.list_instances().expect("list").remove(0).id;

    let refused = service.stop_instance(&id).expect_err("nothing to stop");

    assert!(
        matches!(
            refused,
            crate::DblError::InvalidTransition {
                from: "stopped",
                ..
            }
        ),
        "{refused:?}"
    );
    assert_eq!(home.row(&id).status(), InstanceStatus::Failed);
}
