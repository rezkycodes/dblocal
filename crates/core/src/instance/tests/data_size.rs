//! The data size of a MongoDB instance (the Overview's "Data size" card).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::model::{EngineKey, InstanceStatus};
use crate::service::DblService;

use super::harness::{Harness, test_port};

/// The size is read from disk and needs no running server: nested files, such as
/// the WiredTiger journal, count whether the row is stopped or running.
#[test]
fn a_mongodb_data_directory_is_measured_stopped_and_running() {
    let h = Harness::new(EngineKey::Mongodb);
    let spec = h.spec("mongo-sizes", EngineKey::Mongodb, test_port());
    h.create(spec);
    let instance = h.instances().into_iter().next().expect("instance");
    let id = instance.id().clone();
    let before = h.service.data_size(&id).expect("size");
    let journal = h.paths.data_dir(instance.name()).join("journal");
    std::fs::create_dir_all(&journal).expect("journal dir");
    std::fs::write(journal.join("WiredTigerLog.0000000001"), [0_u8; 4096]).expect("journal");

    assert_eq!(instance.status(), InstanceStatus::Stopped);
    assert_eq!(h.service.data_size(&id).expect("stopped"), before + 4096);
    h.store()
        .transition_status(&id, InstanceStatus::Stopped, InstanceStatus::Running)
        .expect("running");
    assert_eq!(h.service.data_size(&id).expect("running"), before + 4096);
}
