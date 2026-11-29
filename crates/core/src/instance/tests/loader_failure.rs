//! A Failed row whose log shows a missing shared library names the library and
//! the packages in the message the GUI renders, and other failures do not.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::model::{EngineKey, InstanceStatus};
use crate::service::DblService;

use super::harness::{Harness, test_port};

const LOADER_LINE: &str = "/rt/bin/mongod: error while loading shared libraries: \
                           libcurl.so.4: cannot open shared object file: No such file or directory";

/// Creates a MongoDB row, marks it Failed with `log` as its log, and returns the
/// failure message a fresh service derives for it.
fn failure_message_for_log(log: &str) -> String {
    let h = Harness::new(EngineKey::Mongodb);
    let spec = h.spec("mongo-dev", EngineKey::Mongodb, test_port());
    h.create(spec);
    let instance = h.instances().into_iter().next().expect("instance");
    let id = instance.id().clone();
    let log_path = h.paths.logs_dir(instance.name()).join("mongod.log");
    std::fs::create_dir_all(log_path.parent().expect("logs dir")).expect("logs dir");
    std::fs::write(&log_path, log).expect("log");
    h.store()
        .transition_status(&id, InstanceStatus::Stopped, InstanceStatus::Failed)
        .expect("failed");
    let restarted = super::harness::restart(&h.paths, std::sync::Arc::clone(&h.procs));
    let view = restarted
        .service
        .list_instances()
        .expect("list")
        .into_iter()
        .find(|view| view.id == id)
        .expect("the row is listed");
    view.failure
        .expect("a Failed row carries a failure")
        .message
}

#[cfg(target_os = "linux")]
#[test]
fn a_missing_library_in_the_log_reaches_the_failure_message() {
    let message = failure_message_for_log(&format!("{LOADER_LINE}\n"));
    assert!(message.contains("libcurl.so.4"), "{message}");
    assert!(
        message.contains("sudo apt install libcurl4 libssl3"),
        "{message}"
    );
    assert!(
        message.contains("sudo dnf install libcurl openssl-libs"),
        "{message}"
    );
    assert!(message.contains("docs/install/mongodb.md"), "{message}");
}

#[test]
fn a_port_conflict_in_the_log_keeps_the_generic_message() {
    let message = failure_message_for_log("Failed to bind: Address already in use\n");
    assert_eq!(message, crate::strings::ERR_ENGINE);
}

#[cfg(target_os = "linux")]
#[test]
fn a_create_that_cannot_load_a_library_ends_with_the_install_hint() {
    let adapter = std::sync::Arc::new(super::harness::ScriptedAdapter::failing(
        EngineKey::Mongodb,
        super::harness::FailAt::InitializeLoader,
    ));
    let h = Harness::with_adapter(adapter, EngineKey::Mongodb);
    let spec = h.spec("mongo-dev", EngineKey::Mongodb, test_port());
    let mut receiver = h.receiver();
    let op = h.service.create_instance(spec).expect("create");
    let run = h.run_on(&mut receiver, op);
    let failure = run
        .result()
        .expect("finished")
        .expect_err("the create fails");
    assert_eq!(failure.code, crate::error::CODE_ENGINE);
    assert!(
        failure.message.contains("libcurl.so.4"),
        "{}",
        failure.message
    );
    assert!(
        failure
            .message
            .contains("sudo apt install libcurl4 libssl3")
    );
    assert!(h.instances().is_empty(), "the failed create is rolled back");
}
