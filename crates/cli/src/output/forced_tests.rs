//! A forced stop is said out loud by both waiters.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use localith_core::model::{InstanceId, InstanceStatus};
use localith_core::service::mock::MockService;
use localith_core::service::{OperationId, ServiceEvent};

use super::*;

const OTHER: &str = "00000000-0000-4000-8000-000000000009";

fn id(value: &str) -> InstanceId {
    InstanceId::parse(value).expect("uuid")
}

fn stopped_instance() -> InstanceId {
    id("00000000-0000-4000-8000-000000000002")
}

/// An event stream holding a forced stop of `forced` and the operation's end.
fn events(
    forced: InstanceId,
) -> (
    tokio::sync::broadcast::Sender<ServiceEvent>,
    tokio::sync::broadcast::Receiver<ServiceEvent>,
) {
    let (tx, rx) = tokio::sync::broadcast::channel(16);
    tx.send(ServiceEvent::StopForced { id: forced })
        .expect("send");
    tx.send(ServiceEvent::OperationFinished {
        id: OperationId::new("op-forced"),
        result: Ok(()),
    })
    .expect("send");
    (tx, rx)
}

fn status_wait_output(forced: InstanceId) -> String {
    let (_tx, mut rx) = events(forced);
    let op = OperationId::new("op-forced");
    let instance = stopped_instance();
    let service = MockService::deterministic();
    let mut err = Vec::new();
    // The mock lists no such instance, so the wait ends on the finished event or
    // its short timeout; only the printed lines matter here.
    let _ = wait_for_status_rx(
        &mut rx,
        &service,
        StatusWait {
            op: &op,
            instance_id: &instance,
            ok_statuses: &[InstanceStatus::Stopped],
            timeout: Duration::from_millis(100),
            show_progress: false,
        },
        &mut err,
    );
    String::from_utf8(err).expect("utf-8")
}

#[test]
fn a_stop_prints_that_it_was_forced() {
    assert!(status_wait_output(stopped_instance()).contains(messages::MSG_STOP_FORCED));
}

#[test]
fn another_instance_being_forced_is_not_reported() {
    assert!(!status_wait_output(id(OTHER)).contains(messages::MSG_STOP_FORCED));
}

#[test]
fn a_delete_prints_that_the_stop_was_forced() {
    let instance = stopped_instance();
    let (_tx, mut rx) = events(instance.clone());
    let service = MockService::deterministic();
    let mut err = Vec::new();

    let result = wait_operation_rx(
        &mut rx,
        &OperationId::new("op-forced"),
        &service,
        Target::Id(&instance),
        Completion::Gone,
        &mut err,
        false,
    );

    assert!(result.is_ok());
    assert!(String::from_utf8_lossy(&err).contains(messages::MSG_STOP_FORCED));
}
