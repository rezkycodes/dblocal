//! Process bootstrap: open the window and hand it a `Workspace`.
//!
//! The app-level runtime (service, tray, event bridge, quit state) outlives any
//! single window so F-TRY-02 works on Linux where `cx.hide()` is a no-op: closing
//! the window with a tray present closes the window but keeps the process alive,
//! and "Open Localith" opens a fresh window attached to the same service.

use std::sync::Arc;

use gpui_kit::component::{Root, TitleBar};
use gpui_kit::{
    App, AppContext as _, BorrowAppContext, Global, QuitMode, WindowAppearance, WindowBounds,
    WindowHandle, WindowKind, WindowOptions, px, size,
};
use localith_core::service::DblService;

use super::Workspace;
use super::tray_paths::handle_tray_action;

/// App-level runtime shared by all windows.
pub struct AppRuntime {
    pub service: Arc<dyn DblService>,
    pub tray: crate::tray::TrayHandle,
    pub events: flume::Receiver<crate::service_bridge::UiEvent>,
    pub main_window: Option<WindowHandle<Root>>,
    pub workspace: Option<gpui_kit::Entity<Workspace>>,
    window_closed_sub: Option<gpui_kit::Subscription>,
    /// The single-instance guard, held for the process lifetime so the data
    /// home stays owned. `None` for an unguarded (demo/preview) launch.
    guard: Option<Arc<crate::guard::AppGuardHandle>>,
    /// Optional one-time startup notice (e.g. migration outcome) shown in the
    /// status bar toast when the main window first opens.
    startup_notice: Option<String>,
}

impl Global for AppRuntime {}

/// Counts quit requests for headless assertions (the test platform's `quit()`
/// is a no-op, so "the app asked to quit" must be observable).
#[derive(Default)]
pub struct QuitLedger {
    requests: std::sync::atomic::AtomicUsize,
}

impl Global for QuitLedger {}

/// The single quit path: record the request, release the tray, then ask the
/// platform to quit.
///
/// Releasing the tray first removes the icon from the shell (Windows
/// `NIM_DELETE`, macOS `removeStatusItem`) instead of leaving a ghost icon that
/// only disappears on hover.
pub(crate) fn request_app_quit(cx: &mut App) {
    if cx.has_global::<QuitLedger>() {
        cx.update_global::<QuitLedger, _>(|ledger, _| {
            ledger
                .requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
    }
    if cx.has_global::<AppRuntime>() {
        cx.update_global::<AppRuntime, _>(|runtime, _| runtime.tray.shutdown());
    }
    cx.quit();
}

/// How many times this app asked to quit (tests only).
#[cfg(test)]
pub fn quit_requests(cx: &App) -> usize {
    cx.try_global::<QuitLedger>()
        .map(|ledger| ledger.requests.load(std::sync::atomic::Ordering::SeqCst))
        .unwrap_or(0)
}

impl AppRuntime {
    pub fn new(service: Arc<dyn DblService>) -> Self {
        Self::with_guard(service, None)
    }

    /// The guarded production constructor: the runtime holds the single-instance
    /// guard so the data home stays owned, and serves show requests.
    pub fn with_guard(
        service: Arc<dyn DblService>,
        guard: Option<Arc<crate::guard::AppGuardHandle>>,
    ) -> Self {
        crate::tray::enable_for_app();
        let events = crate::service_bridge::spawn_bridge(service.clone());
        let tray_start = crate::tray::start_tray();
        Self {
            service,
            tray: tray_start.handle,
            events,
            main_window: None,
            workspace: None,
            window_closed_sub: None,
            guard,
            startup_notice: None,
        }
    }

    /// Test constructor that spawns the real bridge (so `subscribe` is counted)
    /// with a fake tray, and no display.
    #[cfg(test)]
    pub fn new_for_test_with_bridge(
        service: Arc<dyn DblService>,
        tray: crate::tray::TrayHandle,
    ) -> Self {
        let events = crate::service_bridge::spawn_bridge(service.clone());
        Self::new_for_test(service, tray, events)
    }

    #[cfg(test)]
    pub fn new_for_test(
        service: Arc<dyn DblService>,
        tray: crate::tray::TrayHandle,
        events: flume::Receiver<crate::service_bridge::UiEvent>,
    ) -> Self {
        Self {
            service,
            tray,
            events,
            main_window: None,
            workspace: None,
            window_closed_sub: None,
            guard: None,
            startup_notice: None,
        }
    }

    pub fn tray_available(&self) -> bool {
        self.tray.is_available()
    }

    pub fn refresh_tray(&mut self, views: &[localith_core::service::InstanceView]) -> bool {
        self.tray.refresh(views)
    }

    /// The single-instance show signal, when this launch holds the guard.
    pub fn show_signal(&self) -> Option<crate::guard::ShowSignal> {
        self.guard.as_ref().map(|guard| guard.signal().clone())
    }
}

/// Opens the GUI with the in-memory demo service.
#[cfg(feature = "demo")]
pub(crate) fn run_with_mock() -> localith_core::Result<()> {
    let service: Arc<dyn DblService> = Arc::new(localith_core::service::mock::MockService::demo());
    run_with_service(service)
}

/// Opens the GUI against any [`DblService`] implementation.
pub fn run_with_service(service: Arc<dyn DblService>) -> localith_core::Result<()> {
    run_with_service_mode(service, LaunchMode::Normal, None, None)
}

/// Opens the GUI already holding the single-instance guard for this data home.
pub fn run_with_service_guarded(
    service: Arc<dyn DblService>,
    guard: Arc<crate::guard::AppGuardHandle>,
) -> localith_core::Result<()> {
    run_with_service_mode(service, LaunchMode::Normal, Some(guard), None)
}

/// Opens the GUI with an optional one-time startup notice (e.g. migration summary).
pub fn run_with_service_and_notice(
    service: Arc<dyn DblService>,
    guard: Option<Arc<crate::guard::AppGuardHandle>>,
    startup_notice: Option<String>,
) -> localith_core::Result<()> {
    run_with_service_mode(service, LaunchMode::Normal, guard, startup_notice)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchMode {
    Normal,
    LoginAutostart,
}

/// Opens the GUI as a login item: tray-only, no window on success (F-AUT-01 AC3).
///
/// If no tray is available the process keeps running headless only while at
/// least one flagged instance was started; otherwise it exits with a clear
/// message instead of surprising the user with a window.
pub fn run_autostart_with_service(service: Arc<dyn DblService>) -> localith_core::Result<()> {
    run_with_service_mode(service, LaunchMode::LoginAutostart, None, None)
}

/// Opens the GUI as a login item already holding the single-instance guard.
pub fn run_autostart_with_service_guarded(
    service: Arc<dyn DblService>,
    guard: Arc<crate::guard::AppGuardHandle>,
) -> localith_core::Result<()> {
    run_with_service_mode(service, LaunchMode::LoginAutostart, Some(guard), None)
}

/// Opens the GUI as a login item with an optional startup notice.
pub fn run_autostart_with_service_and_notice(
    service: Arc<dyn DblService>,
    guard: Option<Arc<crate::guard::AppGuardHandle>>,
    startup_notice: Option<String>,
) -> localith_core::Result<()> {
    run_with_service_mode(service, LaunchMode::LoginAutostart, guard, startup_notice)
}

/// Rewrites this user's existing login item with the current body, if it is one
/// this product wrote and an older build left it outdated.
///
/// This runs once per app start on a background thread, because it may spawn
/// `systemctl --user`; the GUI never waits on it and a failure is only logged.
/// It never creates or enables a login item, so a user who does not use autostart
/// sees no change.
///
/// In tests it is a no-op: the test platform runs `run_with_service_mode` many
/// times, and touching the developer's real login item from a test is exactly
/// what the development rules forbid.
#[cfg(not(test))]
fn spawn_login_item_refresh() {
    let builder = std::thread::Builder::new().name("localith-login-item-refresh".to_owned());
    let spawned = builder.spawn(
        || match localith_core::autostart::refresh_host_login_item() {
            Ok(localith_core::autostart::UpgradeOutcome::Upgraded) => {
                tracing::info!("login item refreshed to the current unit body");
            }
            Ok(localith_core::autostart::UpgradeOutcome::Unrecognised) => {
                tracing::warn!(
                    "the existing login item was not written by this version; it was left unchanged"
                );
            }
            Ok(_) => {}
            Err(err) => tracing::warn!("could not refresh the login item: {err}"),
        },
    );
    if let Err(err) = spawned {
        tracing::warn!("could not start the login-item refresh thread: {err}");
    }
}

/// No-op in tests; see the `not(test)` definition.
#[cfg(test)]
fn spawn_login_item_refresh() {}

fn run_with_service_mode(
    service: Arc<dyn DblService>,
    mode: LaunchMode,
    guard: Option<Arc<crate::guard::AppGuardHandle>>,
    startup_notice: Option<String>,
) -> localith_core::Result<()> {
    gpui_kit::platform::application()
        .with_assets(crate::assets::LocalithAssets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
            super::actions::bind_keys(cx);

            let mut runtime = AppRuntime::with_guard(service.clone(), guard);
            runtime.startup_notice = startup_notice;
            let tray_available = runtime.tray_available();
            cx.set_global(runtime);
            cx.set_global(QuitLedger::default());
            cx.set_quit_mode(if tray_available {
                QuitMode::Explicit
            } else {
                QuitMode::LastWindowClosed
            });

            start_app_loops(cx);
            start_show_loop(cx);
            spawn_login_item_refresh();

            match mode {
                LaunchMode::Normal => {
                    if let Err(err) = open_main_window(cx) {
                        tracing::error!("could not open the main window: {err:#}");
                        request_app_quit(cx);
                    }
                }
                LaunchMode::LoginAutostart => {
                    handle_login_autostart(service.clone(), tray_available, cx);
                }
            }
        });
    Ok(())
}

/// Watches the single-instance channel and acts on each request.
///
/// A second launch sends `show <version>` or `autostart <version>`:
///
/// - `show`: open the window (if it was closed to the tray) and activate it. When
///   the sender's version is newer than this binary (the file was replaced from
///   outside the app), the window also carries a one-time notice that Localith must
///   be restarted to use the new version — never a remote quit, never a second
///   process.
/// - `autostart`: run the login-instance pass for the flagged instances **without
///   opening or raising a window**. This is what a login item does when it finds
///   the app already running and cannot start children of its own.
fn start_show_loop(cx: &mut App) {
    let Some(signal) = cx
        .try_global::<AppRuntime>()
        .and_then(AppRuntime::show_signal)
    else {
        return;
    };
    let rx = signal.receiver();
    let service = cx.global::<AppRuntime>().service.clone();
    cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| {
        while let Ok(request) = rx.recv_async().await {
            cx.update(|cx| {
                handle_show_request(&request, service.clone(), cx);
            });
        }
    })
    .detach();
}

/// Acts on one request from another launch. Split out so a test can drive it
/// without a spawned async task.
///
/// Choosing by verb keeps a `show` from ever starting engines and an `autostart`
/// from ever popping a window.
pub(crate) fn handle_show_request(
    request: &localith_core::single_instance::ShowRequest,
    service: Arc<dyn DblService>,
    cx: &mut App,
) {
    match request {
        localith_core::single_instance::ShowRequest::Autostart { version } => {
            eprintln!("single-instance: autostart request received (peer {version})");
            start_flagged_instances(service, cx);
        }
        localith_core::single_instance::ShowRequest::Show { version } => {
            show_for_peer(version, cx);
        }
    }
}

/// Handles one accepted show request on the GPUI thread.
fn show_for_peer(peer_version: &str, cx: &mut App) {
    // A line the headless proof greps (stderr reaches the caller's log; the GUI
    // has no tracing subscriber in a release build). One app, one show served.
    eprintln!("single-instance: show request received (peer {peer_version})");
    if let Err(err) = open_main_window(cx) {
        tracing::warn!("could not show the window for a second launch: {err:#}");
    }
    // A newer launcher means the file was replaced from outside the app.
    if localith_core::single_instance::newer_version(peer_version, env!("CARGO_PKG_VERSION"))
        && let Some(ws) = cx
            .try_global::<AppRuntime>()
            .and_then(|runtime| runtime.workspace.clone())
    {
        eprintln!("single-instance: restart required, the on-disk version {peer_version} is newer");
        ws.update(cx, |this, cx| {
            this.notice_restart_required(peer_version, cx);
            cx.notify();
        });
    }
}

fn handle_login_autostart(service: Arc<dyn DblService>, tray_available: bool, cx: &mut App) {
    // D4: a working tray means no window (AC3). Without a tray the window is the
    // only UI, so open it (the PRD F-TRY-01 AC3 fallback) — never leave an
    // invisible process that nothing can quit. The decision is written to stderr
    // so a login-mode run leaves a trace in the journal (`journalctl --user -u
    // localith`) before any tracing subscriber is installed.
    match localith_core::autostart::decide_gui_presentation(tray_available) {
        localith_core::autostart::GuiPresentation::TrayOnly => {
            eprintln!("{}", localith_core::autostart::messages::GUI_TRAY_ONLY);
        }
        localith_core::autostart::GuiPresentation::Window => match open_main_window(cx) {
            Ok(_) => eprintln!("{}", localith_core::autostart::messages::GUI_WINDOW_OPENED),
            Err(err) => {
                eprintln!(
                    "{}: {err:#}",
                    localith_core::autostart::messages::GUI_WINDOW_FAILED
                );
                request_app_quit(cx);
            }
        },
    }

    // Start flagged instances and observe each via the shared pass (D1).
    start_flagged_instances(service, cx);
}

fn start_flagged_instances(service: Arc<dyn DblService>, cx: &mut App) {
    let svc = service;
    cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| {
        let views = cx
            .background_spawn({
                let svc = svc.clone();
                async move { svc.list_instances().unwrap_or_default() }
            })
            .await;
        let targets = localith_core::autostart::flagged_targets(&views);
        if targets.is_empty() {
            return;
        }
        // `start_targets` waits for every start inside its own workers, so the
        // browser is not left with rows stuck at `starting` (D1). A failed start
        // arrives as the ordinary `failed` status the tray and window render.
        let _ = cx
            .background_spawn(async move {
                if let Err(err) = localith_core::autostart::start_targets(&svc, &targets) {
                    tracing::warn!(
                        "autostart pass could not run: [{}] {}",
                        err.code(),
                        err.user_message()
                    );
                }
            })
            .await;
    })
    .detach();
}

/// Starts the app-level loops. This is the only place the app wires its event
/// consumers: one bridge, one tray-action pump (R3).
pub fn start_app_loops(cx: &mut App) {
    start_app_event_loop(cx);
    start_tray_action_pump(cx);
}

/// Single app-level event loop: consumes the one bridge, refreshes tray, and
/// forwards events to the live workspace when present. Drops events when no
/// window is open so the channel stays bounded (R3).
pub fn start_app_event_loop(cx: &mut App) {
    let (events, service) = {
        let runtime = cx.global::<AppRuntime>();
        (runtime.events.clone(), runtime.service.clone())
    };
    cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| {
        while let Ok(event) = events.recv_async().await {
            let closed = matches!(event, crate::service_bridge::UiEvent::Closed);
            let should_refresh_tray = matches!(
                event,
                crate::service_bridge::UiEvent::InstanceChanged(_)
                    | crate::service_bridge::UiEvent::InstanceRemoved(_)
                    | crate::service_bridge::UiEvent::Resync
                    | crate::service_bridge::UiEvent::CatalogUpdated
            );
            if should_refresh_tray {
                refresh_tray_from_service(service.clone(), cx).await;
            }
            cx.update(|cx| {
                let ws = cx
                    .try_global::<AppRuntime>()
                    .and_then(|r| r.workspace.clone());
                if let Some(ws) = ws {
                    ws.update(cx, |this, cx| this.apply_event_with_cx(event, cx));
                }
            });
            if closed {
                break;
            }
        }
    })
    .detach();
}

async fn refresh_tray_from_service(service: Arc<dyn DblService>, cx: &mut gpui_kit::AsyncApp) {
    let views = cx
        .background_spawn(async move { service.list_instances().unwrap_or_default() })
        .await;
    cx.update(|cx| {
        if cx.has_global::<AppRuntime>() {
            cx.update_global::<AppRuntime, _>(|runtime, _| {
                runtime.refresh_tray(&views);
            });
        }
    });
}

/// App-level tray action pump: forward to workspace when open, else handle.
pub fn start_tray_action_pump(cx: &mut App) {
    let actions_rx = cx.global::<AppRuntime>().tray.subscribe_actions();
    cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| {
        while let Ok(action) = actions_rx.recv_async().await {
            cx.update(|cx| {
                handle_tray_action(action, cx);
            });
        }
        tracing::debug!("tray action pump stopped: channel closed");
    })
    .detach();
}

/// Decision: with a tray present, closing the window should close it and keep
/// the process alive; without a tray, the quit flow handles the close.
pub fn window_close_should_close(has_tray: bool) -> bool {
    has_tray
}

/// Decision: if a main window already exists, focus it instead of opening a
/// second one.
pub fn should_focus_existing_main_window(has_main_window: bool) -> bool {
    has_main_window
}

pub(crate) fn open_main_window(cx: &mut App) -> anyhow::Result<WindowHandle<Root>> {
    if let Some(handle) = cx.try_global::<AppRuntime>().and_then(|r| r.main_window)
        && should_focus_existing_main_window(true)
    {
        match handle.update(cx, |_, window, _| window.activate_window()) {
            Ok(()) => return Ok(handle),
            Err(err) => {
                tracing::warn!(
                    "main window handle was stale ({err:#}); clearing and opening a fresh window"
                );
                clear_main_window(cx);
            }
        }
    }

    ensure_window_closed_observer(cx);

    let bounds = gpui_kit::Bounds::centered(None, size(px(1280.), px(820.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(900.), px(600.))),
        app_id: Some("dev.localith.Localith".to_owned()),
        ..TitleBar::window_options()
    };
    let _ = WindowKind::Normal;

    let handle = cx.open_window(options, move |window, cx| {
        let workspace = cx.new(|cx| Workspace::new(window, cx));
        let startup_notice = cx.update_global::<AppRuntime, _>(|runtime, _| {
            runtime.workspace = Some(workspace.clone());
            runtime.startup_notice.take()
        });
        if let Some(notice) = startup_notice {
            workspace.update(cx, |this, cx| this.set_startup_notice(&notice, cx));
        }
        let weak = workspace.downgrade();
        window.on_window_should_close(cx, move |_window, cx| {
            handle_window_should_close(weak.clone(), cx)
        });
        cx.new(|cx| Root::new(workspace, window, cx))
    })?;

    cx.update_global::<AppRuntime, _>(|runtime, _| {
        runtime.main_window = Some(handle);
    });
    cx.activate(true);
    Ok(handle)
}

/// Window-close decision, extracted for headless tests (R4).
pub fn handle_window_should_close(weak: gpui_kit::WeakEntity<Workspace>, cx: &mut App) -> bool {
    if let Some(workspace) = weak.upgrade() {
        workspace.update(cx, |this, cx| {
            this.handle_window_close_request(cx);
        });
        let has_tray = cx
            .try_global::<AppRuntime>()
            .is_some_and(|r| r.tray_available());
        if window_close_should_close(has_tray) {
            clear_main_window(cx);
            return true;
        }
        return false;
    }
    true
}

pub(crate) fn clear_main_window(cx: &mut App) {
    if cx.has_global::<AppRuntime>() {
        cx.update_global::<AppRuntime, _>(|runtime, _| {
            runtime.main_window = None;
            runtime.workspace = None;
        });
    }
}

/// Ensures `AppRuntime` drops `main_window` and `workspace` whenever GPUI
/// closes the main window — even when a close path calls `window.remove_window()`
/// directly and bypasses `on_window_should_close`.
fn ensure_window_closed_observer(cx: &mut App) {
    let needs_sub = cx
        .try_global::<AppRuntime>()
        .is_some_and(|r| r.window_closed_sub.is_none());
    if !needs_sub {
        return;
    }
    let sub = cx.on_window_closed(|cx, window_id| {
        let is_main = cx
            .try_global::<AppRuntime>()
            .and_then(|r| r.main_window)
            .is_some_and(|h| h.window_id() == window_id);
        if is_main {
            clear_main_window(cx);
        }
    });
    cx.update_global::<AppRuntime, _>(|runtime, _| {
        runtime.window_closed_sub = Some(sub);
    });
}

/// Returns whether a system appearance is dark.
pub fn appearance_is_dark(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}
