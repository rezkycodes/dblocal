//! The failure card: a failure whose message names a fix, spelled out in full.
//!
//! The Overview shows it for a `Failed` instance. A create that fails is rolled
//! back and leaves no row, so the same card also appears under the title bar
//! until the user closes it; the status-bar toast truncates such a message.
//! The heading follows the operation: a failed create says "could not be
//! created", a failed start/restart says "could not start".

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::label::Label;
use gpui_kit::component::{ActiveTheme, Sizable, Theme, h_flex, v_flex};
use gpui_kit::{Context, Div, IntoElement, ParentElement, Styled, div, px};
use localith_core::service::{OperationId, UserFacingError};
use localith_core::strings;

use super::components::{banner, icon};
use super::{InnerTab, Workspace};

/// Which operation produced a failure notice, picking its heading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureKind {
    /// A failed create: the instance was rolled back, nothing was started.
    Create,
    /// A failed start or restart: an instance exists and was being started.
    Start,
}

impl FailureKind {
    /// The heading this operation's failure shows.
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Create => strings::UI_FAILURE_CREATE_TITLE,
            Self::Start => strings::UI_FAILURE_DETAIL_TITLE,
        }
    }
}

/// A failure naming a fix, kept with the operation that produced it so the
/// heading matches the verb ("could not be created" vs "could not start").
#[derive(Debug, Clone)]
pub(crate) struct FailureNotice {
    /// The operation that failed, used to reconcile a create registration that
    /// arrives after `OperationFinished`.
    pub operation: OperationId,
    /// The failure the service reported.
    pub error: UserFacingError,
    /// Which operation produced it.
    pub kind: FailureKind,
}

/// The danger card with the heading, the DBL code and the whole message.
pub(super) fn card(title: &str, code: &str, message: &str, theme: &Theme) -> Div {
    banner(theme.danger)
        .child(icon(
            gpui_kit::assets::IconName::TriangleAlert,
            20.0,
            theme.danger,
        ))
        .child(
            v_flex()
                .flex_1()
                .min_w(px(280.))
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            Label::new(title.to_owned())
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                        )
                        .child(
                            Label::new(code.to_owned())
                                .text_xs()
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground),
                        ),
                )
                .child(
                    Label::new(message.to_owned())
                        .text_xs()
                        .text_color(theme.foreground),
                ),
        )
}

impl Workspace {
    /// The failure to spell out under the title bar, if any: its heading, code
    /// and message.
    ///
    /// `None` while the open instance's Overview already shows the same text.
    pub(crate) fn failure_notice(&self) -> Option<(&'static str, &str, &str)> {
        let notice = self.failure_notice.as_ref()?;
        let on_overview = self
            .tabs
            .selected_tab()
            .filter(|tab| tab.inner == InnerTab::Overview)
            .and_then(|tab| self.instance(&tab.instance))
            .and_then(crate::format::failure_detail)
            .is_some_and(|(_, message)| message == notice.error.message);
        (!on_overview).then_some((
            notice.kind.title(),
            notice.error.code.as_str(),
            notice.error.message.as_str(),
        ))
    }

    /// Records that `op` was started by the create dialog.
    ///
    /// `OperationFinished` is not ordered against the `bg()` continuation that
    /// returns `op`: if the failure notice for `op` already arrived, re-title
    /// it as a failed create instead of leaking `op` into `create_ops`.
    pub(crate) fn register_create_operation(&mut self, op: OperationId) {
        if let Some(notice) = self
            .failure_notice
            .as_mut()
            .filter(|notice| notice.operation == op)
        {
            notice.kind = FailureKind::Create;
        } else {
            self.create_ops.insert(op);
        }
    }

    /// Closes the notice.
    pub(crate) fn dismiss_failure_notice(&mut self, cx: &mut Context<Self>) {
        self.failure_notice = None;
        cx.notify();
    }

    /// The notice strip with its close button.
    pub(super) fn failure_notice_el(&self, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        let (title, code, message) = self.failure_notice()?;
        let theme = cx.theme().clone();
        let close = Button::new("failure-notice-close")
            .label(strings::UI_CLOSE)
            .small()
            .ghost()
            .on_click(cx.listener(|this, _, _, cx| this.dismiss_failure_notice(cx)));
        Some(
            div()
                .w_full()
                .flex_none()
                .px(px(12.))
                .py(px(8.))
                .child(card(title, code, message, &theme).child(close))
                .into_any_element(),
        )
    }
}
