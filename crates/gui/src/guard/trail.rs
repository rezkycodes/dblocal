//! Test support: a timeline of what a guard test did, so a failure says where it
//! stopped, how long each step took, whether the listener was still serving, and
//! whether the machine itself froze.
//!
//! `a_bad_peer_does_not_take_the_listener_down` once failed on a CI runner with
//! only `NoAnswer { waited_ms: 3000 }`: no step, no timing, no listener state. A
//! frozen runner, a dead listener and a lost request all look the same through
//! that message, so this module records enough to tell them apart:
//!
//! - every step with its start offset, duration and outcome;
//! - [`Watchdog`], a thread that sleeps 10 ms in a loop and records every sleep
//!   that overran by 250 ms or more. A stall of the whole process freezes the
//!   watchdog too, so an overrun that overlaps the failed step shows the step ran
//!   on a frozen process; no overrun means the process kept running and the
//!   stall, if any, was inside the listener or the exchange;
//! - the listener's state ([`ListenerState`]), and a post-mortem exchange with a
//!   generous budget that says whether the channel still answers.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use interprocess::local_socket::Stream;
use localith_core::single_instance::ShowRequest;

use super::{AppGuardHandle, ListenerState};

/// How long the watchdog sleeps between looks at the clock.
const TICK: Duration = Duration::from_millis(10);
/// The smallest overrun of a tick the watchdog writes down.
const STALL_NOTED: Duration = Duration::from_millis(250);
/// Pause between connection attempts, like the real second launch.
const CONNECT_POLL: Duration = Duration::from_millis(20);

/// Records every stretch where the whole process stopped running.
pub struct Watchdog {
    stop: Arc<AtomicBool>,
    /// `(start offset, overrun)` of each noted stall.
    stalls: Arc<Mutex<Vec<(Duration, Duration)>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watchdog {
    pub fn start(origin: Instant) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stalls = Arc::new(Mutex::new(Vec::new()));
        let (flag, log) = (Arc::clone(&stop), Arc::clone(&stalls));
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                let before = Instant::now();
                std::thread::sleep(TICK);
                let overrun = before.elapsed().saturating_sub(TICK);
                if overrun >= STALL_NOTED
                    && let Ok(mut log) = log.lock()
                {
                    log.push((before.saturating_duration_since(origin), overrun));
                }
            }
        });
        Self {
            stop,
            stalls,
            thread: Some(thread),
        }
    }

    /// Every noted stall as text; those that overlap `window` (start and end
    /// offsets of the failed step) are marked.
    fn describe(&self, window: (Duration, Duration)) -> String {
        match self.stalls.lock() {
            Ok(stalls) if stalls.is_empty() => {
                "none (the 10 ms watchdog never overran by 250 ms: the process kept running)"
                    .to_owned()
            }
            Ok(stalls) => stalls
                .iter()
                .map(|(at, overrun)| {
                    let during = *at <= window.1 && *at + *overrun >= window.0;
                    format!(
                        "{} ms at +{} ms{}",
                        overrun.as_millis(),
                        at.as_millis(),
                        if during {
                            " (during the failed step)"
                        } else {
                            ""
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join(", "),
            Err(_) => "unknown (the stall log was poisoned)".to_owned(),
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One finished step.
struct Row {
    at: Duration,
    name: String,
    took: Duration,
    outcome: String,
}

/// What a test did so far, plus the means to explain a failure.
pub struct Trail {
    origin: Instant,
    dir: PathBuf,
    rows: Vec<Row>,
    watchdog: Watchdog,
}

impl Trail {
    pub fn start(dir: &Path) -> Self {
        let origin = Instant::now();
        Self {
            origin,
            dir: dir.to_path_buf(),
            rows: Vec::new(),
            watchdog: Watchdog::start(origin),
        }
    }

    fn record(&mut self, started: Instant, name: &str, outcome: &str) {
        self.rows.push(Row {
            at: started.saturating_duration_since(self.origin),
            name: name.to_owned(),
            took: started.elapsed(),
            outcome: outcome.to_owned(),
        });
    }

    /// Runs one step. A failure stops the test with the whole report.
    pub fn step<T>(
        &mut self,
        name: &str,
        handle: &AppGuardHandle,
        run: impl FnOnce() -> Result<T, String>,
    ) -> T {
        let started = Instant::now();
        match run() {
            Ok(value) => {
                self.record(started, name, "ok");
                value
            }
            Err(why) => {
                self.record(started, name, &format!("FAILED: {why}"));
                self.fail(name, &why, handle)
            }
        }
    }

    /// Stops the test with the report.
    fn fail(&self, name: &str, why: &str, handle: &AppGuardHandle) -> ! {
        panic!("{}", self.report(name, why, handle));
    }

    fn report(&self, failed_step: &str, why: &str, handle: &AppGuardHandle) -> String {
        // After a freeze this thread and the watchdog wake together. Give the
        // watchdog a few ticks to write its entry before it is read.
        std::thread::sleep(TICK * 3);
        let window = self
            .rows
            .last()
            .map_or((Duration::ZERO, Duration::ZERO), |row| {
                (row.at, row.at + row.took)
            });
        let mut text = format!(
            "step '{failed_step}' failed: {why}\n\nsteps (offset from the test start, duration):\n"
        );
        for row in &self.rows {
            text.push_str(&format!(
                "  +{:>6.1} ms  {:>8.1} ms  {}: {}\n",
                ms(row.at),
                ms(row.took),
                row.name,
                row.outcome
            ));
        }
        let probe_started = Instant::now();
        let probe = exchange(&self.dir, Duration::from_secs(10));
        text.push_str(&format!(
            "\nlistener now: {}\nprocess stalls during the test: {}\npost-mortem exchange (10 s budget, took {:.1} ms): {}\n\
             Reading it: 'exited' or a post-mortem that cannot connect means the listener died; a \
             stall during the failed step means the whole process was frozen; a post-mortem that \
             answers quickly with no stall means the listener or the exchange was slow or lost \
             the request, which is a defect to chase.\n",
            handle.listener_state(),
            self.watchdog.describe(window),
            ms(probe_started.elapsed()),
            match probe {
                Ok(stages) => format!("answered ({stages})"),
                Err(stages) => format!("FAILED ({stages})"),
            },
        ));
        text
    }

    /// Whether the listener has ended, for a test that asserts it has not.
    pub fn listener_alive(handle: &AppGuardHandle) -> Result<(), String> {
        match handle.listener_state() {
            ListenerState::Serving => Ok(()),
            other => Err(format!("the listener is {other}")),
        }
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// Connects to the home's channel. Blocking.
#[cfg(unix)]
pub fn connect(dir: &Path) -> std::io::Result<Stream> {
    use interprocess::local_socket::{ConnectOptions, GenericFilePath, ToFsName as _};
    let sock = dir.join(localith_core::single_instance::socket_name());
    ConnectOptions::new()
        .name(sock.as_path().to_fs_name::<GenericFilePath>()?)
        .connect_sync()
}

/// Connects to the home's channel over the same derived pipe name the app binds.
#[cfg(windows)]
pub fn connect(dir: &Path) -> std::io::Result<Stream> {
    use interprocess::local_socket::{ConnectOptions, GenericNamespaced, ToNsName as _};
    let home = dir.parent().unwrap_or(dir);
    let name = format!(
        "{}-{}",
        localith_core::single_instance::PIPE_PREFIX,
        localith_core::single_instance::home_key(home)
    );
    ConnectOptions::new()
        .name(name.as_str().to_ns_name::<GenericNamespaced>()?)
        .connect_sync()
}

/// Writes `bytes` to `stream` and flushes.
pub fn send(stream: &Stream, bytes: &[u8]) -> Result<(), String> {
    let mut writer = stream;
    writer
        .write_all(bytes)
        .and_then(|()| writer.flush())
        .map_err(|err| format!("write failed: {err}"))
}

/// Reads one reply line within `budget`. The read runs on a helper thread (pipe
/// read timeouts are not available on Windows), so a missing reply is a
/// timeout, never a hang.
pub fn read_reply(stream: Stream, budget: Duration) -> Result<String, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = &stream;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        let outcome = loop {
            match reader.read(&mut byte) {
                Ok(0) if line.is_empty() => {
                    break Err("the listener closed the connection without a reply".to_owned());
                }
                Ok(0) => break Ok(String::from_utf8_lossy(&line).into_owned()),
                Ok(_) if byte[0] == b'\n' => {
                    break Ok(String::from_utf8_lossy(&line).into_owned());
                }
                Ok(_) => line.push(byte[0]),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => break Err(format!("read failed: {err}")),
            }
        };
        let _ = tx.send(outcome);
    });
    rx.recv_timeout(budget)
        .unwrap_or_else(|_| Err(format!("no reply within {} ms", budget.as_millis())))
}

/// A second launch's exchange done by hand, one stage at a time: connect (retried
/// every 20 ms until `budget` runs out, like the real client), write `show`, wait
/// for the reply. Either way the text carries each stage's duration; an `Err`
/// names the stage that failed first.
pub fn exchange(dir: &Path, budget: Duration) -> Result<String, String> {
    let started = Instant::now();
    let deadline = started + budget;
    let mut attempts = 0u32;
    let stream = loop {
        attempts += 1;
        match connect(dir) {
            Ok(stream) => break stream,
            Err(err) if Instant::now() >= deadline => {
                return Err(format!(
                    "stage connect: no connection within {:.0} ms after {attempts} attempts, \
                     last error: {err}",
                    ms(started.elapsed())
                ));
            }
            Err(_) => std::thread::sleep(CONNECT_POLL),
        }
    };
    let connected = started.elapsed();
    let timing = |stage: &str, since: Duration| format!("{stage} {:.1} ms", ms(since));
    let request = ShowRequest::show(env!("CARGO_PKG_VERSION")).encode();
    if let Err(why) = send(&stream, &request) {
        return Err(format!(
            "stage write after {}: {why}",
            timing("connect", connected)
        ));
    }
    let written = started.elapsed();
    let remaining = deadline.saturating_duration_since(Instant::now());
    match read_reply(stream, remaining.max(Duration::from_millis(1))) {
        Ok(reply) if reply == "ok" => Ok(format!(
            "{}, {}, {}",
            timing("connect", connected),
            timing("write at", written),
            timing("reply at", started.elapsed())
        )),
        Ok(reply) => Err(format!(
            "stage reply: expected 'ok', got '{reply}' after {}, {}",
            timing("connect", connected),
            timing("write at", written)
        )),
        Err(why) => Err(format!(
            "stage reply: {why} after {}, {}",
            timing("connect", connected),
            timing("write at", written)
        )),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::*;
    use crate::guard::{GuardDecision, ShowPolicy, run_guarded_at};

    /// A served home, its IPC directory and a trail over it.
    fn fixture() -> (tempfile::TempDir, Arc<AppGuardHandle>, Trail) {
        let home = tempfile::tempdir().expect("home");
        let dir = home.path().join("ipc");
        let trail = Trail::start(&dir);
        let GuardDecision::Primary(handle) = run_guarded_at(&dir, false, ShowPolicy::Show) else {
            panic!("the first launch owns the home");
        };
        (home, handle, trail)
    }

    fn note_stall(trail: &Trail, at: Duration, overrun: Duration) {
        trail.watchdog.stalls.lock().unwrap().push((at, overrun));
    }

    fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| {
                payload
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
            })
            .unwrap_or_default()
    }

    #[test]
    fn a_failure_stops_the_test_with_the_whole_report() {
        let (_home, handle, mut trail) = fixture();
        let stopped = catch_unwind(AssertUnwindSafe(|| {
            trail.step("probe", &handle, || Err::<(), _>("boom".to_owned()))
        }))
        .expect_err("the step must stop the test");
        let report = panic_text(stopped);
        assert!(report.contains("step 'probe' failed: boom"), "{report}");
        assert!(report.contains("listener now: serving"), "{report}");
        assert!(
            report.contains("process stalls during the test: none"),
            "{report}"
        );
        assert!(report.contains("post-mortem exchange"), "{report}");
        assert!(report.contains("probe: FAILED: boom"), "{report}");
    }

    #[test]
    fn a_stall_that_overlaps_the_failed_step_is_marked() {
        let (_home, handle, mut trail) = fixture();
        note_stall(&trail, Duration::ZERO, Duration::from_secs(5));
        note_stall(&trail, Duration::from_secs(900), Duration::from_millis(300));
        let report = panic_text(
            catch_unwind(AssertUnwindSafe(|| {
                trail.step("probe", &handle, || Err::<(), _>("frozen".to_owned()))
            }))
            .expect_err("the step must stop the test"),
        );
        assert!(
            report.contains("5000 ms at +0 ms (during the failed step), 300 ms at +900000 ms"),
            "{report}"
        );
        assert!(!report.contains("300 ms at +900000 ms (during"), "{report}");
    }

    #[test]
    fn a_running_process_leaves_the_watchdog_quiet() {
        let origin = Instant::now();
        let watchdog = Watchdog::start(origin);
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            watchdog
                .describe((Duration::ZERO, origin.elapsed()))
                .starts_with("none"),
            "a process that kept running has nothing to report"
        );
    }

    #[test]
    fn the_exchange_by_hand_reaches_a_live_listener_and_names_a_stage_when_it_cannot() {
        let (_home, handle, trail) = fixture();
        let stages = exchange(&trail.dir, Duration::from_secs(5)).expect("a live listener answers");
        assert!(
            stages.contains("connect") && stages.contains("reply at"),
            "{stages}"
        );
        drop(handle);

        let nowhere = tempfile::tempdir().expect("empty home");
        let why = exchange(&nowhere.path().join("ipc"), Duration::from_millis(100))
            .expect_err("nobody listens there");
        assert!(why.starts_with("stage connect:"), "{why}");
    }
}
