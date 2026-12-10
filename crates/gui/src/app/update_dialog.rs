//! The in-app update UI: the title-bar download button and its dialog
//! (`F-PKG-05`).
//!
//! The button sits beside the Settings gear and is drawn only while a newer
//! release is known. Pressing it opens the dialog, which is the one place an
//! update is started, cancelled, retried, restarted, or explained. The same
//! read model drives both, so neither can claim a state the other is not in.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::button::ButtonVariants;
use gpui_kit::component::label::Label;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::{ActiveTheme, Sizable, Theme, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, IntoElement, ParentElement, SharedString, Styled, Window, div, px,
};
use localith_core::strings;

use super::Workspace;
use super::create_dialog::overlay;
use super::update_state::UpdatePhase;
use crate::app::components::icon;

/// The title-bar update button, when a newer release is known.
pub(super) fn title_bar_button(
    workspace: &Workspace,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let state = workspace.update_state();
    if !state.icon_visible() {
        return None;
    }
    // The tooltip names the version, as the icon is the only hint that a newer
    // release exists (`F-PKG-05`).
    let label = state
        .available_version()
        .map(strings::update_tooltip)
        .unwrap_or_else(|| state.headline());
    Some(
        Button::new("title-update")
            .debug_selector(|| "title-update".to_owned())
            .ghost()
            .small()
            .compact()
            .icon(IconName::Download)
            .tooltip(SharedString::from(label.clone()))
            .accessibility_label(SharedString::from(label))
            .on_click(cx.listener(|this, _, window, cx| {
                this.press_update_button(window, cx);
            }))
            .into_any_element(),
    )
}

/// The update dialog.
pub(super) fn render(
    workspace: &Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let state = workspace.update_state();

    let mut body = v_flex().id("update-body").w_full().min_w_0().gap_3();
    body = body.child(
        Label::new(state.headline())
            .id(SharedString::from("update-headline"))
            .text_sm(),
    );

    if matches!(state.phase, UpdatePhase::CannotSelfUpdate) {
        if let Some(reason) = state.cannot_update_reason() {
            body = body.child(
                Label::new(reason.to_owned())
                    .id(SharedString::from("update-cannot-reason"))
                    .text_xs()
                    .text_color(theme.muted_foreground),
            );
        }
        body = body.child(
            Label::new(strings::UI_UPDATE_CANNOT_BODY)
                .id(SharedString::from("update-cannot-body"))
                .text_xs()
                .text_color(theme.muted_foreground),
        );
    }

    if let Some(detail) = state.download_detail() {
        body = body.child(
            Label::new(detail)
                .id(SharedString::from("update-download-detail"))
                .text_xs()
                .font_family(theme.mono_font_family.clone())
                .text_color(theme.muted_foreground),
        );
        body = body.child(
            Progress::new(SharedString::from("update-progress"))
                .value(state.percent().map(f32::from).unwrap_or(0.0))
                .color(theme.progress_bar)
                .h(px(8.))
                .accessibility_label(strings::UI_UPDATE_DOWNLOADING),
        );
    }

    if matches!(
        state.phase,
        UpdatePhase::Verifying | UpdatePhase::Installing
    ) {
        body = body.child(
            Progress::new(SharedString::from("update-progress-busy"))
                .value(100.0)
                .color(theme.progress_bar)
                .h(px(8.))
                .accessibility_label(strings::UI_UPDATE_INSTALLING),
        );
    }

    if let UpdatePhase::Failed { code, message } = &state.phase {
        body = body.child(error_line(code, message, &theme));
    }
    if let Some(err) = &state.restart_error {
        body = body.child(error_line(&err.code, &err.message, &theme));
    }
    if let Some(message) = state.previous_failure() {
        // The persisted note has no `LTH-` code: it is the helper's own
        // sentence, so show it verbatim under the warning colour.
        body = body.child(previous_failure_line(message, &theme));
    }

    body = body.child(actions(workspace, &theme, cx));

    let panel = div()
        .w(px(520.))
        .bg(theme.popover)
        .text_color(theme.popover_foreground)
        .border_1()
        .border_color(theme.border)
        .rounded(px(10.))
        .overflow_hidden()
        .child(
            h_flex()
                .px(px(20.))
                .py(px(14.))
                .border_b_1()
                .border_color(theme.border)
                .justify_between()
                .items_center()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(icon(IconName::Download, 16.0, theme.primary))
                        .child(
                            Label::new(strings::UI_UPDATE_DIALOG_TITLE)
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                        ),
                )
                .child(
                    Button::new("update-close")
                        .ghost()
                        .small()
                        .compact()
                        .label(strings::UI_UPDATE_CLOSE)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.close_update_dialog(cx);
                        })),
                ),
        )
        .child(v_flex().w_full().min_w_0().gap_4().p(px(20.)).child(body));

    overlay(
        "update-overlay",
        "update-panel",
        panel,
        workspace,
        window,
        cx,
    )
}

/// The dialog's button row, one set per phase.
///
/// `Cancel update` and `Open release page` are secondary buttons and `Try
/// again` / `Restart now` is the single primary one, matching the Delete and
/// Create dialogs; a bare label would read as text, not an action.
fn actions(workspace: &Workspace, theme: &Theme, cx: &mut Context<Workspace>) -> AnyElement {
    let state = workspace.update_state();
    let running = state.running();
    let mut row = h_flex().gap_2().items_center().justify_end();

    if state.can_cancel() {
        row = row.child(
            Button::new("update-cancel")
                .secondary()
                .small()
                .label(strings::UI_UPDATE_CANCEL)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.cancel_update(cx);
                })),
        );
    }

    // The release page is the only action a managed install or a build without
    // a signing key can offer, so it becomes the primary button there; whenever
    // a retry or restart is also present it stays secondary (one primary per
    // dialog). Never during a live download.
    if state.offer_release_page() {
        let mut button = Button::new("update-release-page")
            .small()
            .label(strings::UI_UPDATE_RELEASE_PAGE)
            .on_click(cx.listener(|this, _, _, cx| {
                this.open_update_release_page(cx);
            }));
        button = if state.release_page_is_primary() {
            button.primary()
        } else {
            button.secondary()
        };
        row = row.child(button);
    }

    if state.can_restart() {
        row = row.child(
            Button::new("update-restart")
                .primary()
                .small()
                .label(strings::UI_UPDATE_READY_RESTART)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.retry_restart(cx);
                })),
        );
    } else if state.can_retry() && !running {
        row = row.child(
            Button::new("update-retry")
                .primary()
                .small()
                .label(strings::UI_UPDATE_RETRY)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.retry_update(cx);
                })),
        );
    }

    if running {
        row = row.child(
            Label::new(strings::UI_UPDATE_IN_PROGRESS)
                .id(SharedString::from("update-busy"))
                .text_xs()
                .text_color(theme.muted_foreground),
        );
    }

    row.into_any_element()
}

/// A previous run's persisted failure: the helper's own sentence, no `LTH-`
/// code. The dialog headline already says it did not finish, so this line does
/// not repeat it.
fn previous_failure_line(message: &str, theme: &Theme) -> AnyElement {
    h_flex()
        .id("update-previous-failure")
        .w_full()
        .min_w_0()
        .gap_2()
        .items_start()
        .child(div().flex_shrink_0().pt(px(2.)).child(icon(
            IconName::TriangleAlert,
            14.0,
            theme.warning,
        )))
        .child(
            Label::new(message.to_owned())
                .id(SharedString::from("update-previous-failure-body"))
                .flex_1()
                .min_w_0()
                .whitespace_normal()
                .text_xs()
                .text_color(theme.foreground),
        )
        .into_any_element()
}

/// One typed failure line: code plus the message.
fn error_line(code: &str, message: &str, theme: &Theme) -> AnyElement {
    h_flex()
        .id(SharedString::from(format!("update-error-{code}")))
        .w_full()
        .min_w_0()
        .gap_2()
        .items_start()
        .child(div().flex_shrink_0().pt(px(2.)).child(icon(
            IconName::TriangleAlert,
            14.0,
            theme.danger,
        )))
        .child(
            Label::new(format!("{code} — {message}"))
                .id(SharedString::from(format!("update-error-text-{code}")))
                .flex_1()
                .min_w_0()
                .whitespace_normal()
                .text_xs()
                .text_color(theme.danger),
        )
        .into_any_element()
}
