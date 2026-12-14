//! Finding, starting and restarting the daemon process.
//!
//! A frozen daemon cannot answer an RPC restart, so this path is strictly
//! process-level: the daemon records its PID, the UI terminates that process
//! (or falls back to the image name) and starts a fresh one.

use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;

use siphon_shared::riffle::quic;

#[cfg(debug_assertions)]
pub const APP_ID: &str = "com.iken.siphon.debug";
#[cfg(not(debug_assertions))]
pub const APP_ID: &str = "com.iken.siphon";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn endpoint() -> String {
    siphon_shared::riffle::admin_endpoint(APP_ID)
}

/// This client's QUIC identity: the certificate a paired daemon remembers.
///
/// Made on first use and stable across restarts, exactly like the daemon's: a
/// new key is a fresh pairing on every daemon this client talks to, so the file
/// is never regenerated on purpose. It lives in the app data directory beside
/// the avatar cache, not in the daemon's state directory, because it is this
/// client's own.
///
/// Runs on the RPC worker or the pairing screen, never the frame loop: it is a
/// one-off file read that may generate a key the first time.
pub fn identity() -> Result<quic::Identity, quic::Error> {
    quic::Identity::load_or_create_client(&siphon_shared::riffle::data_dir(APP_ID))
}

/// Whether the daemon's admin endpoint accepts a connection.
#[must_use]
pub fn reachable() -> bool {
    siphon_shared::riffle::probe(&endpoint())
}

/// Starts the daemon when the UI comes up and nothing is listening yet.
pub fn ensure_running() {
    if !reachable() {
        start();
    }
}

/// Stops the daemon for good: tray Quit and window-close exit run this
/// synchronously before the UI goes away, so the daemon is down (or
/// force-killed) by the time the process exits — quitting the UI never
/// leaves a headless daemon holding the recordings. The common case is
/// one probe: SIGTERM lands and the endpoint closes within a beat; the
/// waits are only for a frozen daemon, which gets the by-name kill.
pub fn stop() {
    tracing::info!(target: "service", "stopping the daemon");
    terminate();
    for _ in 0..STOP_WAITS {
        if !reachable() {
            tracing::info!(target: "service", "daemon stopped");
            return;
        }
        std::thread::sleep(RETRY);
    }
    tracing::warn!(target: "service", "daemon still listening, killing by name");
    kill_by_name();
    for _ in 0..KILL_WAITS {
        if !reachable() {
            tracing::info!(target: "service", "daemon stopped");
            return;
        }
        std::thread::sleep(RETRY);
    }
    tracing::error!(target: "service", "daemon did not stop");
}

/// Force-restarts the daemon. Runs on its own thread: the UI thread must never
/// block, and a frozen daemon may take a few seconds to go away.
pub fn restart() {
    tracing::info!(target: "service", "restarting the daemon");
    terminate();
    let mut phase = Phase::Stopping { waits: STOP_WAITS };
    loop {
        let probe = if reachable() {
            Probe::Reachable
        } else {
            Probe::Closed
        };
        let (next, step) = phase.step(probe);
        phase = next;
        match step {
            Step::Wait => std::thread::sleep(RETRY),
            Step::Kill => {
                tracing::warn!(target: "service", "daemon still listening, killing by name");
                kill_by_name();
            }
            Step::Start => start(),
            Step::Done => {
                tracing::info!(target: "service", "daemon is up");
                return;
            }
            Step::GiveUp => {
                tracing::error!(target: "service", "daemon did not come up after restart");
                return;
            }
        }
    }
}

/// How long between probes of the daemon endpoint.
const RETRY: Duration = Duration::from_millis(100);
/// Probes before concluding the terminated daemon is still up.
const STOP_WAITS: u32 = 40;
/// Probes after the forced kill before trying to start anyway.
const KILL_WAITS: u32 = 20;
/// Probes per start attempt.
const START_WAITS: u32 = 40;
/// Start attempts before giving up.
const START_ATTEMPTS: u32 = 3;

/// One probe of the daemon's admin endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Probe {
    Reachable,
    Closed,
}

/// What the driver does after a transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Wait,
    Kill,
    Start,
    Done,
    GiveUp,
}

/// Where a daemon restart is.
///
/// The transitions are pure (`step`), so the retry policy is tested without
/// spawning a process; `restart` is only the driver that performs the I/O each
/// `Step` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The daemon answered after a start.
    Running,
    /// Terminated, waiting for the endpoint to close.
    Stopping { waits: u32 },
    /// Still up after the wait, force-killed, waiting again.
    Killing { waits: u32 },
    /// Spawned, waiting for the endpoint.
    Starting { attempt: u32, waits: u32 },
    /// Every attempt was spent.
    Failed,
}

impl Phase {
    /// Consume one probe and return the next phase and what to do.
    const fn step(self, probe: Probe) -> (Self, Step) {
        match (self, probe) {
            (Self::Stopping { .. }, Probe::Closed) | (Self::Killing { waits: 0 }, _) => (
                Self::Starting {
                    attempt: 1,
                    waits: 0,
                },
                Step::Start,
            ),
            (Self::Stopping { waits: 0 }, Probe::Reachable) => {
                (Self::Killing { waits: KILL_WAITS }, Step::Kill)
            }
            (Self::Stopping { waits }, Probe::Reachable) => {
                (Self::Stopping { waits: waits - 1 }, Step::Wait)
            }
            (Self::Killing { waits }, _) => (Self::Killing { waits: waits - 1 }, Step::Wait),
            (Self::Starting { .. }, Probe::Reachable) => (Self::Running, Step::Done),
            (Self::Starting { attempt, waits }, Probe::Closed) if waits < START_WAITS => (
                Self::Starting {
                    attempt,
                    waits: waits + 1,
                },
                Step::Wait,
            ),
            (Self::Starting { attempt, .. }, Probe::Closed) if attempt < START_ATTEMPTS => (
                Self::Starting {
                    attempt: attempt + 1,
                    waits: 0,
                },
                Step::Start,
            ),
            (Self::Starting { .. }, Probe::Closed) => (Self::Failed, Step::GiveUp),
            // Running and Failed are terminal.
            (phase, _) => (phase, Step::Done),
        }
    }
}

/// Spawns the daemon next to this executable (or `SIPHON_DAEMON`).
pub fn start() {
    let path = daemon_path();
    let mut command = Command::new(&path);
    command.arg("daemon").stdin(Stdio::null());
    inherit_log(&mut command);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;

        command.creation_flags(CREATE_NO_WINDOW);
    }
    // Its own process group, so a Ctrl-C on the UI — or the terminal that started
    // it being closed — is not also a signal to the daemon this UI started.
    #[cfg(not(windows))]
    {
        use std::os::unix::process::CommandExt as _;

        command.process_group(0);
    }
    match command.spawn() {
        Ok(child) => tracing::info!(
            target: "service",
            "started {} (pid {})",
            path.display(),
            child.id()
        ),
        Err(error) => tracing::error!(
            target: "service",
            "failed to start {}: {error}",
            path.display()
        ),
    }
}

/// Points the child's stdout and stderr at the daemon's log file.
///
/// The daemon logs through tracing, which writes to that file itself; this
/// catches what bypasses it — the message a panic prints before `abort`, and
/// anything a startup warning writes before the subscriber exists.
fn inherit_log(command: &mut Command) {
    let path = siphon_shared::riffle::log_path(APP_ID);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let opened = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path);
    match opened {
        Ok(file) => {
            let copy = file.try_clone();
            command.stdout(Stdio::from(file));
            match copy {
                Ok(copy) => {
                    command.stderr(Stdio::from(copy));
                }
                Err(error) => {
                    tracing::warn!(target: "service", %error, "daemon stderr is discarded");
                    command.stderr(Stdio::null());
                }
            }
        }
        Err(error) => {
            tracing::warn!(
                target: "service",
                path = %path.display(),
                %error,
                "cannot open the daemon log; its output is discarded"
            );
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
}

fn terminate() {
    let Some(pid) = read_pid() else {
        tracing::warn!(target: "service", "no daemon pid file");
        kill_by_name();
        return;
    };
    if terminate_pid(pid) {
        tracing::info!(target: "service", "terminated daemon pid {pid}");
    } else {
        tracing::warn!(target: "service", "could not terminate pid {pid}");
        kill_by_name();
    }
}

fn pid_path() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(APP_ID)
        .join("daemon.pid")
}

fn read_pid() -> Option<u32> {
    std::fs::read_to_string(pid_path())
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[cfg(windows)]
fn terminate_pid(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::OpenProcess;
    use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
    use windows_sys::Win32::System::Threading::PROCESS_TERMINATE;
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
    use windows_sys::Win32::System::Threading::TerminateProcess;

    // SAFETY: the returned handle is owned by this function and closed below.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return false;
    }
    let mut buffer = [0u16; 1024];
    let mut length = u32::try_from(buffer.len()).unwrap_or(0);
    // SAFETY: the buffer is live and `length` starts at its capacity.
    let read =
        unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &raw mut length) };
    let path = String::from_utf16_lossy(&buffer[..usize::try_from(length).unwrap_or(0)]);
    // A stale PID may have been reused: only kill the daemon image.
    let is_daemon = read != 0 && path.to_ascii_lowercase().ends_with("siphon-daemon.exe");
    if !is_daemon {
        // SAFETY: the handle is valid and owned here.
        unsafe { CloseHandle(handle) };
        return false;
    }
    // SAFETY: the handle is valid and owned here.
    let terminated = unsafe { TerminateProcess(handle, 1) };
    // SAFETY: the handle is valid and owned here.
    unsafe { CloseHandle(handle) };
    terminated != 0
}

#[cfg(not(windows))]
fn terminate_pid(pid: u32) -> bool {
    // A stale PID may have been reused: only stop the daemon image. `/proc`
    // names the executable the pid is actually running, symlink and all.
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"));
    let is_daemon =
        exe.is_ok_and(|path| path.file_name().is_some_and(|name| name == "siphon-daemon"));
    if !is_daemon {
        return false;
    }
    Command::new("kill")
        .arg(pid.to_string())
        .status()
        .is_ok_and(|status| status.success())
}

fn kill_by_name() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;

        let _ = Command::new("taskkill")
            .args(["/IM", "siphon-daemon.exe", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        // `-x` matches the process name exactly, so nothing else named with
        // "daemon" in it is a candidate; this is the force path, hence `-9`.
        let _ = Command::new("pkill")
            .args(["-9", "-x", "siphon-daemon"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn daemon_path() -> PathBuf {
    if let Some(path) = std::env::var_os("SIPHON_DAEMON") {
        return PathBuf::from(path);
    }
    let name = if cfg!(windows) {
        "siphon-daemon.exe"
    } else {
        "siphon-daemon"
    };
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(name)))
        .unwrap_or_else(|| PathBuf::from(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_endpoint_starts_the_daemon() {
        assert_eq!(
            Phase::Stopping { waits: 5 }.step(Probe::Closed),
            (
                Phase::Starting {
                    attempt: 1,
                    waits: 0
                },
                Step::Start
            )
        );
    }

    #[test]
    fn a_live_endpoint_is_waited_out_then_killed() {
        let (phase, step) = Phase::Stopping { waits: 1 }.step(Probe::Reachable);
        assert_eq!((phase, step), (Phase::Stopping { waits: 0 }, Step::Wait));

        let (phase, step) = phase.step(Probe::Reachable);
        assert_eq!(
            (phase, step),
            (Phase::Killing { waits: KILL_WAITS }, Step::Kill)
        );

        // After the forced kill the start is tried even if the endpoint still
        // answers: the spawn loop is what decides whether it comes up.
        let (phase, step) = Phase::Killing { waits: 0 }.step(Probe::Reachable);
        assert_eq!(
            (phase, step),
            (
                Phase::Starting {
                    attempt: 1,
                    waits: 0
                },
                Step::Start
            )
        );
    }

    #[test]
    fn a_start_succeeds_on_the_first_answer() {
        assert_eq!(
            Phase::Starting {
                attempt: 2,
                waits: 7
            }
            .step(Probe::Reachable),
            (Phase::Running, Step::Done)
        );
    }

    #[test]
    fn a_start_retries_three_attempts_then_fails() {
        let mut phase = Phase::Starting {
            attempt: 1,
            waits: 0,
        };
        for _ in 0..START_WAITS {
            let (next, step) = phase.step(Probe::Closed);
            assert_eq!(step, Step::Wait);
            phase = next;
        }
        assert_eq!(
            phase.step(Probe::Closed),
            (
                Phase::Starting {
                    attempt: 2,
                    waits: 0
                },
                Step::Start
            )
        );

        assert_eq!(
            Phase::Starting {
                attempt: START_ATTEMPTS,
                waits: START_WAITS
            }
            .step(Probe::Closed),
            (Phase::Failed, Step::GiveUp)
        );
        assert_eq!(
            Phase::Failed.step(Probe::Reachable),
            (Phase::Failed, Step::Done)
        );
    }

    #[test]
    fn a_restart_always_terminates() {
        // An endpoint that answers forever still runs out of waits and attempts.
        let mut phase = Phase::Stopping { waits: STOP_WAITS };
        for _ in 0..10_000 {
            let (next, step) = phase.step(Probe::Reachable);
            phase = next;
            if matches!(step, Step::Done | Step::GiveUp) {
                assert!(matches!(phase, Phase::Running | Phase::Failed));
                return;
            }
        }
        panic!("the restart phase did not terminate");
    }
}
