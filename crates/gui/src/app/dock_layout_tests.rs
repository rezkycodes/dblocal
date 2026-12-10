//! Layout regression test for the sidebar (dock).
//!
//! The RUNTIMES section is the last block in the sidebar: it sits directly above
//! the status bar. The removed wide "New instance" footer button used to sit
//! below it (with a `Ctrl` `N` key hint); this test keeps it from coming back and
//! proves the "+" entry points are the only create affordances left there.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use gpui_kit::component::Root;
use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext, px, size};
use localith_core::service::{DblService, mock::MockService};

use super::Workspace;

const WINDOW_WIDTH: f32 = 1280.0;
const WINDOW_HEIGHT: f32 = 820.0;

/// Draws a few frames so every debug selector is recorded, then parks.
fn settle(cx: &mut VisualTestContext) {
    for _ in 0..3 {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
    }
}

/// `debug_bounds` takes a `&'static str`.
fn bounds(
    cx: &mut VisualTestContext,
    selector: &'static str,
) -> gpui_kit::Bounds<gpui_kit::Pixels> {
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing debug bounds for {selector}"))
}

#[gpui_kit::test]
fn the_sidebar_ends_with_the_runtimes_section(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    cx.update(crate::theme::init);
    let service: Arc<dyn DblService> = Arc::new(MockService::demo());
    let (_view, cx) = cx.add_window_view(move |window, cx| {
        let workspace = cx.new(|cx| Workspace::preview(service, window, cx));
        Root::new(workspace, window, cx)
    });
    cx.simulate_resize(size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT)));
    cx.run_until_parked();
    settle(cx);

    let sidebar = bounds(cx, "sidebar");
    let runtimes = bounds(cx, "sidebar-runtimes");
    // The sidebar pads its content by 8px all round; with nothing below RUNTIMES
    // the section's bottom lands on that padding line, just above the status bar.
    let gap = sidebar.bottom().as_f32() - runtimes.bottom().as_f32();
    assert!(
        gap <= 20.0,
        "the RUNTIMES section must be the last block in the sidebar, directly above the \
         status bar; its bottom is {gap:.1}px above the sidebar bottom, which leaves room \
         for a wide footer button (the removed 'New instance' button was ~34px tall)"
    );
    // A runtimes row is present, so the section really rendered its content.
    assert!(
        (runtimes.bottom().as_f32() - runtimes.top().as_f32()) > 0.0,
        "the RUNTIMES section must paint its rows"
    );
}

/// The two "+" buttons stay the create affordances: the sidebar `INSTANCES`
/// header button and the title-bar button. Both are visible with a filtered
/// list too, and clicking the sidebar one opens the dialog.
#[gpui_kit::test]
fn the_plus_buttons_remain_the_create_entry_points(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    cx.update(crate::theme::init);
    let service: Arc<dyn DblService> = Arc::new(MockService::demo());
    // `add_window_view` hands back the `Root`; keep the `Workspace` beside it.
    let holder: std::rc::Rc<std::cell::RefCell<Option<gpui_kit::Entity<Workspace>>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let holder_for_build = holder.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        // The filtered preview keeps only rows matching "pg-", so the instance
        // tree is a reduced list rather than the full one.
        let workspace = cx.new(|cx| Workspace::preview_filtered(service, window, cx));
        *holder_for_build.borrow_mut() = Some(workspace.clone());
        Root::new(workspace, window, cx)
    });
    cx.simulate_resize(size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT)));
    cx.run_until_parked();
    settle(cx);
    let view = holder.borrow().clone().expect("workspace built");

    // Both "+" buttons render while the list is filtered.
    assert!(
        cx.debug_bounds("dock-new").is_some(),
        "the sidebar INSTANCES '+' button must stay with a filtered list"
    );
    assert!(
        cx.debug_bounds("title-new").is_some(),
        "the title-bar '+' button must stay with a filtered list"
    );

    // Clicking the sidebar "+" opens the create dialog (no footer button needed).
    let at = cx
        .debug_bounds("dock-new")
        .expect("dock-new bounds")
        .center();
    cx.simulate_click(at, gpui_kit::Modifiers::none());
    cx.run_until_parked();
    assert!(
        view.read_with(cx, |this, _| this.create_form().is_some()),
        "the sidebar '+' must open the create dialog"
    );
}
