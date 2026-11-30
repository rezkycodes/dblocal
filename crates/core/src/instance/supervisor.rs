//! Background supervision of running instances.
//!
//! Watches processes started or adopted by this service and marks an unexpected
//! death as `Failed` with the log tail diagnosed, never as a silent `Running`.
//!
//! The supervisor only *witnesses* a death; it must never overwrite a state
//! another code path owns. It therefore skips any instance with an operation in
//! flight and writes `Failed` only while the row is still `Running` with the
//! identity that was probed, so a stop (or a restart) that finished between the
//! probe and the write wins.
//!
//! A one-shot process exits before the loop's first tick, so it runs
//! [`witness_deaths`] once while the service opens.

use std::sync::Arc;

use crate::model::{Instance, InstanceStatus};
use crate::process::identity::{ProcessIdentity, ProcessState};

use super::helpers::{
    blocking, db_async, diagnose, emit_changed, failure_info, failure_tail, identity_of,
    log_file_for,
};
use super::service::Inner;

/// Runs forever on the service runtime, polling at `STATUS_POLL_SECS`.
pub(crate) async fn run(inner: Arc<Inner>) {
    loop {
        // Sleep first: reconciliation has just run, so an immediate poll would
        // only repeat it. The interval keeps idle CPU near zero.
        let interval = inner.status_poll;
        tokio::time::sleep(interval).await;
        if inner.is_stopping() {
            inner
                .supervisor_alive
                .store(false, std::sync::atomic::Ordering::SeqCst);
            return;
        }
        tick(&inner).await;
        // Test seam: a completed tick is the boundary a test uses to know that
        // no tick which started before it took the instance lock is still in
        // flight (`the_supervisor_skips_a_running_row...`).
        #[cfg(test)]
        inner
            .supervisor_ticks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

async fn tick(inner: &Arc<Inner>) {
    let Ok(instances) = db_async(inner, |store| store.list_instances()).await else {
        return;
    };
    for instance in instances {
        // Only a settled `Running` row is the supervisor's business. `Starting`
        // belongs to the start operation (which has its own failure handling),
        // `Stopping` to the stop operation, and a busy row to whichever
        // operation holds it.
        if instance.status() != InstanceStatus::Running {
            continue;
        }
        if inner.ops.is_busy(instance.id()) {
            continue;
        }
        let Some(identity) = identity_of(&instance) else {
            continue;
        };
        let probe = Arc::clone(&inner.probe);
        let probed = identity.clone();
        let state = match blocking(move || Ok(probe.validate(&probed))).await {
            Ok(state) => state,
            Err(_) => continue,
        };
        if is_gone(state) {
            let inner = Arc::clone(inner);
            let _ = blocking(move || {
                record_failure(&inner, &instance, &identity);
                Ok(())
            })
            .await;
        }
    }
}

/// An unprovable identity (`Unknown`) is not evidence of a death.
fn is_gone(state: ProcessState) -> bool {
    matches!(state, ProcessState::Absent | ProcessState::Reused)
}

/// Settles every `Running` row whose process is gone, before returning.
///
/// The row gets the status a supervisor that had been running would show:
/// `Failed`. A process that started before this boot ended with the previous
/// session, so its row is `Stopped`, as startup reconciliation would leave it.
///
/// Rows in any other status belong to an operation, possibly in another process,
/// and are left to it and to reconciliation.
pub(crate) fn witness_deaths(inner: &Inner) {
    let instances = match inner.db(|store| store.list_instances()) {
        Ok(instances) => instances,
        Err(err) => {
            tracing::warn!(%err, "could not check for engines that exited");
            return;
        }
    };
    for instance in instances {
        if instance.status() != InstanceStatus::Running {
            continue;
        }
        let Some(identity) = identity_of(&instance) else {
            continue;
        };
        if !is_gone(inner.probe.validate(&identity)) {
            continue;
        }
        let before_boot = inner
            .probe
            .booted_at()
            .is_some_and(|booted| identity.started_at() < booted);
        if before_boot {
            if clear(inner, &instance, &identity, InstanceStatus::Stopped) {
                emit_changed(inner, instance.id());
            }
        } else {
            record_failure(inner, &instance, &identity);
        }
    }
}

/// The compare-and-set is the guard: if anything moved the row after the probe,
/// this loses and nothing is recorded.
///
/// The status and the identity clear are one statement: a terminal row must never
/// be observable with the pid of the process that died, because the next start,
/// `identity_of` and the GUI all read that identity.
fn clear(inner: &Inner, instance: &Instance, dead: &ProcessIdentity, to: InstanceStatus) -> bool {
    inner
        .db(|store| store.clear_dead_process(instance.id(), dead, to))
        .unwrap_or_else(|err| {
            tracing::warn!(instance = %instance.id(), %err, "could not record an engine exit");
            false
        })
}

fn record_failure(inner: &Inner, instance: &Instance, dead: &ProcessIdentity) {
    let id = instance.id().clone();
    let log_path = log_file_for(&inner.paths, instance);
    let tail = failure_tail(&log_path);
    let diagnosis = diagnose(inner, instance.engine(), &tail.join("\n"));

    if !clear(inner, instance, dead, InstanceStatus::Failed) {
        return;
    }

    if let Ok(mut failures) = inner.failures.lock() {
        failures.insert(
            id.clone(),
            failure_info(
                crate::error::CODE_ENGINE,
                crate::strings::ERR_ENGINE.to_owned(),
                diagnosis,
                tail,
            ),
        );
    }
    emit_changed(inner, &id);
}
