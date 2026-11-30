//! Engines whose process signal is a hard kill (`signal_stop_is_forced`).
//!
//! For them every signal is reported as a forced stop, and a delete asks the
//! engine to shut down before it signals.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::Ordering;

use crate::model::{DeleteMode, EngineKey, InstanceId, InstanceStatus};
use crate::service::{DblService, ServiceEvent};

use super::created;
use super::harness::{FailAt, Harness, stop_forced_for};

/// A running instance on an engine whose signal is forced when `forced` is set.
fn running(forced: bool) -> (Harness, InstanceId) {
    let h = Harness::new(EngineKey::Postgresql);
    let id = created(&h, "signalled").id().clone();
    let (_op, run) = h.run_call(|| h.service.start_instance(&id));
    assert!(matches!(run.result(), Some(Ok(()))), "{:?}", run.result());
    h.wait_for_status(&id, InstanceStatus::Running);
    h.adapter.forced_signal.store(forced, Ordering::SeqCst);
    (h, id)
}

fn stop(h: &Harness, id: &InstanceId) -> Vec<ServiceEvent> {
    let (_op, run) = h.run_call(|| h.service.stop_instance(id));
    assert!(matches!(run.result(), Some(Ok(()))), "{:?}", run.result());
    run.events
}

fn delete(h: &Harness, id: &InstanceId) -> Vec<ServiceEvent> {
    let (_op, run) = h.run_call(|| h.service.delete_instance(id, DeleteMode::ArchiveData));
    assert!(matches!(run.result(), Some(Ok(()))), "{:?}", run.result());
    run.events
}

#[test]
fn a_signal_after_a_failed_shutdown_is_reported_as_forced() {
    let (h, id) = running(true);
    *h.adapter.fail_at.lock().unwrap() = FailAt::Shutdown;

    let events = stop(&h, &id);

    assert!(stop_forced_for(&events, &id));
    assert_eq!(h.instance(&id).unwrap().status(), InstanceStatus::Stopped);
}

#[test]
fn a_process_that_outlives_an_accepted_shutdown_is_reported_as_forced() {
    // The fake terminator never sees the process exit by itself, so the stop
    // has to signal it.
    let (h, id) = running(true);

    let events = stop(&h, &id);

    assert!(stop_forced_for(&events, &id));
}

#[test]
fn an_unreadable_password_still_stops_the_engine_and_says_so() {
    let (h, id) = running(true);
    h.secrets.unreadable.store(true, Ordering::SeqCst);
    *h.adapter.fail_at.lock().unwrap() = FailAt::Shutdown;

    let events = stop(&h, &id);

    assert!(stop_forced_for(&events, &id));
    assert_eq!(h.instance(&id).unwrap().status(), InstanceStatus::Stopped);
}

#[test]
fn a_clean_signal_is_not_reported_as_forced() {
    let (h, id) = running(false);
    *h.adapter.fail_at.lock().unwrap() = FailAt::Shutdown;

    let events = stop(&h, &id);

    assert!(!stop_forced_for(&events, &id));
}

#[test]
fn deleting_a_running_instance_asks_for_a_shutdown_before_a_forced_signal() {
    let (h, id) = running(true);

    let events = delete(&h, &id);

    assert_eq!(h.adapter.shutdown_calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.terminator.awaits.load(Ordering::SeqCst), 1);
    assert!(stop_forced_for(&events, &id));
}

#[test]
fn deleting_reports_a_forced_stop_when_the_shutdown_failed() {
    let (h, id) = running(true);
    *h.adapter.fail_at.lock().unwrap() = FailAt::Shutdown;

    let events = delete(&h, &id);

    assert!(stop_forced_for(&events, &id));
    assert!(h.instance(&id).is_none());
}

#[test]
fn deleting_with_a_clean_signal_goes_straight_to_the_signal() {
    let (h, id) = running(false);

    let events = delete(&h, &id);

    assert_eq!(h.adapter.shutdown_calls.load(Ordering::SeqCst), 0);
    assert!(!stop_forced_for(&events, &id));
}
