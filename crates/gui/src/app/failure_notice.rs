//! The failure card: a failure whose message names a fix, spelled out in full.
//!
//! The Overview shows it for a `Failed` instance. A create that fails is rolled
//! back and leaves no row, so the same card also appears under the title bar
//! until the user closes it; the status-bar toast truncates such a message.

use dblocal_core::strings;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::label::Label;
use gpui_kit::component::{ActiveTheme, Sizable, Theme, h_flex, v_flex};
use gpui_kit::{Context, Div, IntoElement, ParentElement, Styled, div, px};

use super::components::{banner, icon};
use super::{InnerTab, Workspace};

/// The danger card with the heading, the DBL code and the whole message.
pub(super) fn card(code: &str, message: &str, theme: &Theme) -> Div {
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
                            Label::new(strings::UI_FAILURE_DETAIL_TITLE)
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
    /// The failure to spell out under the title bar, if any.
    ///
    /// `None` while the open instance's Overview already shows the same text.
    pub(crate) fn failure_notice(&self) -> Option<(&str, &str)> {
        let notice = self.failure_notice.as_ref()?;
        let on_overview = self
            .tabs
            .selected_tab()
            .filter(|tab| tab.inner == InnerTab::Overview)
            .and_then(|tab| self.instance(&tab.instance))
            .and_then(crate::format::failure_detail)
            .is_some_and(|(_, message)| message == notice.message);
        (!on_overview).then_some((notice.code.as_str(), notice.message.as_str()))
    }

    /// Closes the notice.
    pub(crate) fn dismiss_failure_notice(&mut self, cx: &mut Context<Self>) {
        self.failure_notice = None;
        cx.notify();
    }

    /// The notice strip with its close button.
    pub(super) fn failure_notice_el(&self, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        let (code, message) = self.failure_notice()?;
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
                .child(card(code, message, &theme).child(close))
                .into_any_element(),
        )
    }
}
