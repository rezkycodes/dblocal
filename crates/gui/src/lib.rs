//! `localith_gui` — the Localith desktop shell.
//!
//! A Zed-style workspace that talks only to `dyn DblService`. The production
//! entry builds a real [`localith_core::service::LocalService`]; the in-memory
//! mock stays behind the `demo` feature for previews and tests.

pub mod app;
pub mod assets;
pub mod contrast;
pub mod format;
pub mod guard;
pub mod logs;
pub mod quit;
pub mod service_bridge;
pub mod theme;
pub mod tray;
pub mod vulkan;

use std::sync::Arc;

use gpui_kit::AppContext as _;
use localith_core::Result;
use localith_core::paths::DblPaths;
use localith_core::service::{DblService, LocalService, ServiceOptions};
use localith_core::single_instance;
use localith_core::strings;

/// Outcome of a GUI launch, so the CLI can pick an exit code.
#[derive(Debug)]
pub enum RunOutcome {
    /// The app ran (or the window could not open here, which the app tolerates).
    Ran,
    /// Another app owns the data home and was asked to show itself; exit 0.
    HandedOff,
    /// Another app owns the data home but did not answer; exit non-zero.
    Unreachable(single_instance::SingleInstanceError),
    /// The startup window could not be shown; the message is already on stderr.
    Failed(String),
}

/// Verifies that every rendered text/background pair in both embedded themes
/// meets WCAG AA (4.5:1). Returns the measured table, or the failing rows.
///
/// The GUI never calls this at runtime; it exists so `cargo xtask ci`, the
/// headless render tests and the final report can print the real numbers.
pub fn verify_theme_contrast() -> std::result::Result<String, String> {
    let (all, failing) = contrast::check_all();
    if failing.is_empty() {
        Ok(contrast::render_table(&all))
    } else {
        Err(contrast::render_table(&failing))
    }
}

/// Launches the Localith GUI.
///
/// Production builds start the real `LocalService` over `DblPaths::from_env()`.
/// Demo builds may opt into the in-memory mock with `LOCALITH_DEMO=1`.
///
/// `F-TRY`: the GUI owns an event loop that must run on the process main
/// thread and needs a display. When either is missing — a headless build box, a
/// test harness thread, or a terminal-only session — this returns `Ok` instead
/// of blocking, so `localith` with no arguments stays usable everywhere the
/// window cannot open. The reason is logged so it is never silently swallowed.
///
/// This is the *unguarded* entry: previews, the demo and tests use it. The real
/// binary calls [`run_guarded`], which first takes the data home.
pub fn run() -> Result<()> {
    run_inner().map(|_| ())
}

/// Launches the Localith GUI as the single app for its data home.
///
/// A second launch never opens a second window, tray or service: it asks the
/// running app to show itself and reports [`RunOutcome::HandedOff`] (exit 0), or
/// [`RunOutcome::Unreachable`] when the running app does not answer (exit
/// non-zero). `restart` marks a post-update relaunch
/// ([`single_instance::RESTART_ARG`]) that may wait out an exiting parent.
pub fn run_guarded(restart: bool) -> RunOutcome {
    // A headless or demo launch never takes the app lock, so it cannot block a
    // real window elsewhere and a test's throwaway HOME never talks to it.
    if let Some(reason) = gui_unavailable_reason() {
        tracing::warn!("localith-gui: not starting the window: {reason}");
        return RunOutcome::Ran;
    }
    #[cfg(feature = "demo")]
    if std::env::var_os("LOCALITH_DEMO").is_some() {
        return match run_inner() {
            Ok(outcome) => outcome,
            Err(err) => RunOutcome::Failed(err.diagnostic()),
        };
    }
    let paths = match DblPaths::from_env() {
        Ok(paths) => paths,
        Err(err) => {
            let message = err.user_message();
            tracing::error!("could not resolve the data home: {message}");
            show_startup_failure(&message);
            return RunOutcome::Failed(message);
        }
    };
    let decision = guard::run_guarded(&paths, restart, guard::ShowPolicy::Show);
    let handle = match decision {
        guard::GuardDecision::HandedOff => return RunOutcome::HandedOff,
        guard::GuardDecision::AlreadyRunning => return RunOutcome::HandedOff,
        guard::GuardDecision::Unreachable(err) => return RunOutcome::Unreachable(err),
        guard::GuardDecision::Primary(handle) => handle,
    };
    match run_with_guard(handle) {
        Ok(outcome) => outcome,
        Err(err) => RunOutcome::Failed(err.diagnostic()),
    }
}

/// Launches the Localith GUI as a login item (F-AUT-01 AC3).
///
/// Opens straight to the tray with no window when a tray host is present; with
/// no tray it runs headless only while flagged instances need starting, and
/// otherwise exits with a clear message. The presentation decision lives in
/// `app::bootstrap`.
pub fn run_autostart() -> Result<()> {
    run_autostart_inner().map(|_| ())
}

/// The guarded login-item launch: an autostart while the app already runs opens
/// no second app and pops no window.
pub fn run_autostart_guarded() -> RunOutcome {
    if let Some(reason) = gui_unavailable_reason() {
        tracing::warn!("localith-gui: not starting the window in autostart mode: {reason}");
        return RunOutcome::Ran;
    }
    #[cfg(feature = "demo")]
    if std::env::var_os("LOCALITH_DEMO").is_some() {
        return match run_autostart_inner() {
            Ok(outcome) => outcome,
            Err(err) => RunOutcome::Failed(err.diagnostic()),
        };
    }
    let paths = match DblPaths::from_env() {
        Ok(paths) => paths,
        Err(err) => {
            let message = err.user_message();
            tracing::error!("could not resolve the data home: {message}");
            return RunOutcome::Failed(message);
        }
    };
    match guard::run_guarded(&paths, false, guard::ShowPolicy::Autostart) {
        guard::GuardDecision::HandedOff | guard::GuardDecision::AlreadyRunning => {
            // A GUI app already runs (maybe tray-only). Start no second app,
            // pop no window, and tell the running app to run its flagged-instance
            // pass, so the single running app owns every engine it starts and the
            // login item stays short-lived.
            eprintln!(
                "{}",
                localith_core::autostart::messages::GUI_ALREADY_RUNNING
            );
            RunOutcome::HandedOff
        }
        guard::GuardDecision::Unreachable(err) => RunOutcome::Unreachable(err),
        guard::GuardDecision::Primary(handle) => match run_autostart_with_guard(handle) {
            Ok(outcome) => outcome,
            Err(err) => RunOutcome::Failed(err.diagnostic()),
        },
    }
}

fn run_inner() -> Result<RunOutcome> {
    if let Some(reason) = gui_unavailable_reason() {
        tracing::warn!("localith-gui: not starting the window: {reason}");
        return Ok(RunOutcome::Ran);
    }
    if let Err(report) = vulkan::preflight() {
        eprintln!("{report}");
        std::process::exit(vulkan::EXIT_VULKAN as i32);
    }
    #[cfg(feature = "demo")]
    if std::env::var_os("LOCALITH_DEMO").is_some() {
        app::run_with_mock()?;
        return Ok(RunOutcome::Ran);
    }
    let (service, notice) = build_real_service()?;
    app::run_with_service_and_notice(service, None, notice)?;
    Ok(RunOutcome::Ran)
}

fn run_autostart_inner() -> Result<RunOutcome> {
    if let Some(reason) = gui_unavailable_reason() {
        tracing::warn!("localith-gui: not starting the window in autostart mode: {reason}");
        return Ok(RunOutcome::Ran);
    }
    if let Err(report) = vulkan::preflight() {
        eprintln!("{report}");
        std::process::exit(vulkan::EXIT_VULKAN as i32);
    }
    #[cfg(feature = "demo")]
    if std::env::var_os("LOCALITH_DEMO").is_some() {
        app::run_autostart_with_service(std::sync::Arc::new(
            localith_core::service::mock::MockService::demo(),
        ))?;
        return Ok(RunOutcome::Ran);
    }
    let (service, notice) = build_real_service()?;
    app::run_autostart_with_service_and_notice(service, None, notice)?;
    Ok(RunOutcome::Ran)
}

/// Opens a real GUI already holding the single-instance guard.
fn run_with_guard(handle: Arc<guard::AppGuardHandle>) -> Result<RunOutcome> {
    if let Err(report) = vulkan::preflight() {
        eprintln!("{report}");
        std::process::exit(vulkan::EXIT_VULKAN as i32);
    }
    let (service, notice) = build_real_service()?;
    app::run_with_service_and_notice(service, Some(handle), notice)?;
    Ok(RunOutcome::Ran)
}

fn run_autostart_with_guard(handle: Arc<guard::AppGuardHandle>) -> Result<RunOutcome> {
    if let Err(report) = vulkan::preflight() {
        eprintln!("{report}");
        std::process::exit(vulkan::EXIT_VULKAN as i32);
    }
    let (service, notice) = build_real_service()?;
    app::run_autostart_with_service_and_notice(service, Some(handle), notice)?;
    Ok(RunOutcome::Ran)
}

/// Builds the production service. On failure it shows a small error window and
/// exits with a non-zero code; it never panics and never leaves a black window.
fn build_real_service() -> Result<(Arc<dyn DblService>, Option<String>)> {
    let migration_notice = match localith_core::migrate::maybe_migrate_from_env() {
        Ok(localith_core::migrate::MigrationOutcome::NotNeeded) => None,
        Ok(localith_core::migrate::MigrationOutcome::Migrated(report)) => {
            let summary = report.format_summary();
            tracing::info!("{summary}");
            eprintln!("{summary}");
            Some(summary)
        }
        Err(err) => {
            let message = err.user_message();
            tracing::error!("data migration failed: {message}");
            show_startup_failure(&message);
            std::process::exit(1);
        }
    };
    let paths = DblPaths::from_env()?;
    match LocalService::new(paths, ServiceOptions::default()) {
        Ok(service) => Ok((Arc::new(service), migration_notice)),
        Err(err) => {
            let message = err.user_message();
            tracing::error!("could not start LocalService: {message}");
            show_startup_failure(&message);
            std::process::exit(1);
        }
    }
}

/// Shows a clear startup-failure message. Falls back to stderr when
/// no display is available.
fn show_startup_failure(message: &str) {
    if gui_unavailable_reason().is_some() {
        eprintln!("{}: {message}", strings::UI_STARTUP_FAILED_TITLE);
        return;
    }
    let message = message.to_owned();
    let app = gpui_kit::platform::application();
    app.run(move |cx: &mut gpui_kit::App| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
        let bounds = gpui_kit::Bounds::centered(
            None,
            gpui_kit::size(gpui_kit::px(560.), gpui_kit::px(220.)),
            cx,
        );
        let options = gpui_kit::WindowOptions {
            window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)),
            window_min_size: Some(gpui_kit::size(gpui_kit::px(420.), gpui_kit::px(180.))),
            app_id: Some("dev.localith.Localith.StartupFailure".to_owned()),
            is_movable: true,
            ..Default::default()
        };
        let text = message.clone();
        let result = cx.open_window(options, move |_, cx| {
            cx.new(|_| StartupFailureView {
                message: text.clone(),
            })
        });
        if result.is_err() {
            eprintln!("{}: {}", strings::UI_STARTUP_FAILED_TITLE, message);
            cx.quit();
        }
    });
}

struct StartupFailureView {
    message: String,
}

impl gpui_kit::Render for StartupFailureView {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        use gpui_kit::prelude::*;
        let theme = <gpui_kit::App as gpui_kit::component::ActiveTheme>::theme(cx);
        gpui_kit::div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p(gpui_kit::px(24.))
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                gpui_kit::div()
                    .text_lg()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(strings::UI_STARTUP_FAILED_TITLE),
            )
            .child(
                gpui_kit::div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(strings::UI_STARTUP_FAILED_BODY),
            )
            .child(gpui_kit::div().text_sm().child(self.message.clone()))
    }
}

/// Why the window cannot be opened here, or `None` when it can.
///
/// Precedence: an explicit headless flag, then the main-thread requirement,
/// then the display check. Each is a real, documented constraint rather than a
/// workaround for a test.
pub fn gui_unavailable_reason() -> Option<String> {
    gui_unavailable_reason_for(
        std::env::var_os("LOCALITH_GUI_HEADLESS").is_some(),
        is_main_thread(),
        std::env::consts::OS,
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        std::env::var_os("DISPLAY").is_some(),
    )
}

/// Pure decision for [`gui_unavailable_reason`], testable on any host OS.
pub fn gui_unavailable_reason_for(
    headless_flag: bool,
    on_main_thread: bool,
    os: &str,
    wayland: bool,
    x11: bool,
) -> Option<String> {
    if headless_flag {
        return Some("LOCALITH_GUI_HEADLESS is set".to_owned());
    }
    if !on_main_thread {
        return Some("the GPUI event loop requires the process main thread".to_owned());
    }
    if !display_available_for_os(os, wayland, x11) {
        return Some("no Wayland or X11 display is available".to_owned());
    }
    None
}

/// Whether the current OS needs an explicit display server variable.
///
/// Linux/BSD need Wayland or X11. Windows and macOS manage the display through
/// the OS window server, so the env-var check does not apply.
pub fn display_available_for_os(os: &str, wayland: bool, x11: bool) -> bool {
    if os_requires_display_env(os) {
        wayland || x11
    } else {
        true
    }
}

/// OSes where GPUI needs a Wayland or X11 display environment variable.
pub fn os_requires_display_env(os: &str) -> bool {
    matches!(os, "linux" | "freebsd" | "dragonfly" | "netbsd" | "openbsd")
}

fn is_main_thread() -> bool {
    std::thread::current().name() == Some("main")
}

#[cfg(test)]
fn has_display() -> bool {
    display_available_for_os(
        std::env::consts::OS,
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        std::env::var_os("DISPLAY").is_some(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_environment_is_detected() {
        // Tests run on a named harness thread, not `main`, so the GUI must
        // refuse to start here: that is exactly the seam the CLI test relies on.
        assert!(gui_unavailable_reason().is_some());
    }

    #[test]
    fn display_presence_reads_the_standard_variables() {
        let _ = has_display();
        let _ = is_main_thread();
    }

    #[test]
    fn display_check_is_os_aware() {
        assert!(os_requires_display_env("linux"));
        assert!(os_requires_display_env("freebsd"));
        assert!(!os_requires_display_env("macos"));
        assert!(!os_requires_display_env("windows"));

        assert!(!display_available_for_os("linux", false, false));
        assert!(display_available_for_os("linux", true, false));
        assert!(display_available_for_os("linux", false, true));
        assert!(display_available_for_os("macos", false, false));
        assert!(display_available_for_os("windows", false, false));
    }

    #[test]
    fn gui_unavailable_reason_is_os_aware() {
        assert!(
            gui_unavailable_reason_for(false, true, "linux", false, false)
                .is_some_and(|r| r.contains("Wayland or X11"))
        );
        assert_eq!(
            gui_unavailable_reason_for(false, true, "macos", false, false),
            None
        );
        assert_eq!(
            gui_unavailable_reason_for(false, true, "windows", false, false),
            None
        );
        assert!(
            gui_unavailable_reason_for(true, true, "windows", false, false)
                .is_some_and(|r| r.contains("LOCALITH_GUI_HEADLESS"))
        );
        assert!(
            gui_unavailable_reason_for(false, false, "windows", false, false)
                .is_some_and(|r| r.contains("main thread"))
        );
    }
}
