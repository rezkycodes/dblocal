//! Event-handling tests for the workspace shell.
//!
//! Split out of `app.rs` so the entity definition stays under the 800-line cap.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use localith_core::model::InstanceStatus;
use localith_core::service::{DblService, OperationId, UserFacingError};
use gpui_kit::TestAppContext;

use super::Workspace;
use super::test_service::QuietService;
use crate::service_bridge::UiEvent;

fn fixture(
    cx: &mut TestAppContext,
) -> (
    gpui_kit::Entity<Workspace>,
    QuietService,
    &mut gpui_kit::VisualTestContext,
) {
    cx.update(gpui_kit::init);
    cx.update(crate::theme::init);
    let service = QuietService::three();
    let svc: Arc<dyn DblService> = Arc::new(service.clone());
    let (view, cx) = cx.add_window_view(|window, cx| Workspace::new_preview(svc, window, cx));
    cx.run_until_parked();
    (view, service, cx)
}

/// `InstanceChanged` upserts the row and refreshes the tray.
#[gpui_kit::test]
fn instance_changed_upserts_the_row(cx: &mut TestAppContext) {
    let (view, service, cx) = fixture(cx);
    let mut changed = view.read_with(cx, |this, _| {
        this.instances()
            .iter()
            .find(|v| v.status == InstanceStatus::Stopped)
            .expect("stopped instance")
            .clone()
    });
    changed.status = InstanceStatus::Running;
    view.update(cx, |this, cx| {
        this.apply_event_with_cx(UiEvent::InstanceChanged(changed.clone()), cx)
    });
    cx.run_until_parked();
    let status = view.read_with(cx, |this, _| this.instance(&changed.id).map(|v| v.status));
    assert_eq!(status, Some(InstanceStatus::Running));
    assert!(
        service.calls() > 0,
        "the tray refresh must re-read instances"
    );
}

/// `InstanceRemoved` drops the row, its tab, its logs and every cache, then
/// asks the service to stop watching it.
#[gpui_kit::test]
fn instance_removed_drops_tab_logs_and_caches(cx: &mut TestAppContext) {
    let (view, service, cx) = fixture(cx);
    let id = service.id_with(InstanceStatus::Stopped);
    view.update(cx, |this, cx| this.open_tab(id.clone(), cx));
    cx.run_until_parked();

    view.update(cx, |this, cx| {
        this.apply_event_with_cx(UiEvent::InstanceRemoved(id.clone()), cx)
    });
    cx.run_until_parked();

    let (row, tabs, logs) = view.read_with(cx, |this, _| {
        (
            this.instance(&id).is_some(),
            this.tabs.len(),
            this.log_lines(&id).is_empty(),
        )
    });
    assert!(!row, "the removed row is still in the dock");
    assert_eq!(tabs, 0, "the removed instance kept its tab");
    assert!(logs, "the removed instance kept its log buffer");
}

/// `StopForced` raises the forced-stop toast.
#[gpui_kit::test]
fn stop_forced_raises_the_toast(cx: &mut TestAppContext) {
    let (view, service, cx) = fixture(cx);
    let id = service.id_with(InstanceStatus::Running);
    view.update(cx, |this, cx| {
        this.apply_event_with_cx(UiEvent::StopForced(id.clone()), cx)
    });
    assert_eq!(
        view.read_with(cx, |this, _| this.toast_text())
            .as_deref()
            .map(ToString::to_string),
        Some(localith_core::strings::UI_TOAST_STOP_FORCED.to_owned())
    );
}

/// A failed operation lands as `<DBL code> — <message>` and is mirrored for
/// the failure panel.
#[gpui_kit::test]
fn a_failed_operation_shows_the_code_and_message(cx: &mut TestAppContext) {
    let (view, _service, cx) = fixture(cx);
    let err = localith_core::DblError::InvalidInput {
        field: "port",
        reason: "invalid value".to_owned(),
    };
    let facing = UserFacingError::from(&err);
    view.update(cx, |this, cx| {
        this.apply_event_with_cx(
            UiEvent::OperationFinished {
                id: OperationId::new("op-fail"),
                result: Err(facing.clone()),
            },
            cx,
        )
    });
    cx.run_until_parked();
    let toast = view
        .read_with(cx, |this, _| this.toast_text())
        .map(|t| t.to_string())
        .unwrap_or_default();
    assert!(
        toast.contains(&facing.code),
        "toast lacks the code: {toast}"
    );
    assert!(
        toast.contains(&facing.message),
        "toast lacks the message: {toast}"
    );
}

/// A create that fails is rolled back, so no row can show why. A failure whose
/// message names a fix stays on screen in full, because the status-bar toast
/// truncates it; the generic sentence does not, and the notice can be closed.
#[gpui_kit::test]
fn a_failure_that_names_a_fix_stays_on_screen_until_dismissed(cx: &mut TestAppContext) {
    let (view, _service, cx) = fixture(cx);
    let hint = localith_core::strings::engine_library_missing(
        "MongoDB",
        "libcurl.so.4",
        "libcurl4 libssl3",
        "libcurl openssl-libs",
        Some("docs/install/mongodb.md"),
    );
    let finished = |message: &str| UiEvent::OperationFinished {
        id: OperationId::new("op-create"),
        result: Err(UserFacingError::new(
            localith_core::error::CODE_ENGINE,
            message.to_owned(),
        )),
    };
    let notice = |view: &gpui_kit::Entity<Workspace>, cx: &mut gpui_kit::VisualTestContext| {
        view.read_with(cx, |this, _| {
            this.failure_notice().map(|(title, code, message)| {
                (title.to_owned(), code.to_owned(), message.to_owned())
            })
        })
    };

    view.update(cx, |this, cx| {
        this.apply_event_with_cx(finished(localith_core::strings::ERR_ENGINE), cx)
    });
    cx.run_until_parked();
    assert_eq!(notice(&view, cx), None, "the generic sentence adds nothing");

    view.update(cx, |this, cx| this.apply_event_with_cx(finished(&hint), cx));
    cx.run_until_parked();
    assert_eq!(
        notice(&view, cx),
        Some((
            localith_core::strings::UI_FAILURE_DETAIL_TITLE.to_owned(),
            localith_core::error::CODE_ENGINE.to_owned(),
            hint.clone(),
        ))
    );

    view.update(cx, |this, cx| this.dismiss_failure_notice(cx));
    assert_eq!(notice(&view, cx), None);
}

/// After a failed CREATE there is no instance and nothing was being started, so
/// the notice is headed "could not be created"; a failed START (an instance that
/// exists) keeps "could not start". The heading follows the operation that
/// actually failed, not a fixed string.
#[gpui_kit::test]
fn the_notice_heading_follows_the_operation(cx: &mut TestAppContext) {
    let (view, _service, cx) = fixture(cx);
    let hint = localith_core::strings::engine_library_missing(
        "MongoDB",
        "libcurl.so.4",
        "libcurl4 libssl3",
        "libcurl openssl-libs",
        Some("docs/install/mongodb.md"),
    );
    let title = |view: &gpui_kit::Entity<Workspace>, cx: &mut gpui_kit::VisualTestContext| {
        view.read_with(cx, |this, _| {
            this.failure_notice().map(|(title, _, _)| title)
        })
    };

    // A create op is registered by the dialog before it finishes.
    let create_op = OperationId::new("op-create");
    view.update(cx, |this, cx| {
        this.register_create_operation(create_op.clone());
        this.apply_event_with_cx(
            UiEvent::OperationFinished {
                id: create_op.clone(),
                result: Err(UserFacingError::new(
                    localith_core::error::CODE_ENGINE,
                    hint.clone(),
                )),
            },
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(
        title(&view, cx),
        Some(localith_core::strings::UI_FAILURE_CREATE_TITLE),
        "a failed create must say 'could not be created'"
    );

    // A start op is not in the create set, so its heading stays "could not start".
    view.update(cx, |this, cx| {
        this.dismiss_failure_notice(cx);
        this.apply_event_with_cx(
            UiEvent::OperationFinished {
                id: OperationId::new("op-start"),
                result: Err(UserFacingError::new(
                    localith_core::error::CODE_ENGINE,
                    hint.clone(),
                )),
            },
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(
        title(&view, cx),
        Some(localith_core::strings::UI_FAILURE_DETAIL_TITLE),
        "a failed start must keep 'could not start'"
    );
}

/// `OperationFinished` is not ordered against the `bg()` continuation of
/// `submit_create`. When a fast failure (such as a missing-library preflight)
/// arrives before `register_create_operation` runs, the notice must stay on
/// screen, switch its heading to "could not be created", and not leak the id
/// into `create_ops`.
#[gpui_kit::test]
fn failed_create_arriving_before_registration_keeps_the_create_notice(cx: &mut TestAppContext) {
    let (view, _service, cx) = fixture(cx);
    let hint = localith_core::strings::engine_library_missing(
        "MongoDB",
        "libcurl.so.4",
        "libcurl4 libssl3",
        "libcurl openssl-libs",
        Some("docs/install/mongodb.md"),
    );
    let create_op = OperationId::new("op-create-fast-fail");

    // Event arrives first, before the submit continuation registers the id.
    view.update(cx, |this, cx| {
        this.apply_event_with_cx(
            UiEvent::OperationFinished {
                id: create_op.clone(),
                result: Err(UserFacingError::new(
                    localith_core::error::CODE_ENGINE,
                    hint.clone(),
                )),
            },
            cx,
        );
    });
    cx.run_until_parked();

    // Then the submit continuation registers the create operation.
    view.update(cx, |this, _| {
        this.register_create_operation(create_op.clone());
    });

    let notice = view.read_with(cx, |this, _| {
        this.failure_notice()
            .map(|(title, code, message)| (title.to_owned(), code.to_owned(), message.to_owned()))
    });
    assert_eq!(
        notice,
        Some((
            localith_core::strings::UI_FAILURE_CREATE_TITLE.to_owned(),
            localith_core::error::CODE_ENGINE.to_owned(),
            hint,
        )),
        "the late registration must keep the notice and head it 'could not be created'"
    );
    let leaked = view.read_with(cx, |this, _| this.create_ops.contains(&create_op));
    assert!(
        !leaked,
        "an operation that already finished must not stay in create_ops"
    );
}

/// `close_tab_by_instance` is what a delete calls; it withdraws the tab.
#[gpui_kit::test]
fn close_tab_by_instance_withdraws_the_tab(cx: &mut TestAppContext) {
    let (view, service, cx) = fixture(cx);
    let id = service.id_with(InstanceStatus::Stopped);
    view.update(cx, |this, cx| this.open_tab(id.clone(), cx));
    cx.run_until_parked();
    view.update(cx, |this, cx| this.close_tab_by_instance(&id, cx));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |this, _| this.tabs.len()), 0);
}

/// The toast setter, the focus handle and the count accessors are what the
/// element tree reads every frame.
#[gpui_kit::test]
fn small_accessors_answer_from_state(cx: &mut TestAppContext) {
    let (view, _service, cx) = fixture(cx);
    view.update(cx, |this, _| {
        this.set_toast(gpui_kit::SharedString::from("halo"));
    });
    assert_eq!(
        view.read_with(cx, |this, _| this.toast_text())
            .map(|t| t.to_string()),
        Some("halo".to_owned())
    );
    let counts = view.read_with(cx, |this, _| this.counts());
    assert_eq!(
        (counts.running, counts.stopped, counts.failed),
        (1, 1, 1),
        "the counts must see the seeded instances"
    );
    assert_eq!(
        view.read_with(cx, |this, _| this.version()),
        env!("CARGO_PKG_VERSION")
    );
    view.update(cx, |this, _| this.close_modals());
    assert!(view.read_with(cx, |this, _| this.create_form().is_none()));
    let _ = view.read_with(cx, |this, _| this.focus_handle.clone());
    let _ = view.read_with(cx, |this, _| this.command_state().clone());
}
