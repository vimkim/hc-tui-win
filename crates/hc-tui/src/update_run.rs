//! The in-client installer: the pipeline the update runs (spec 5.1), its
//! process-group spawn and signals, and the post-install `--version`
//! check (spec 5.3). Everything runs as a local `sh -c` on this machine —
//! never through the core and never on a remote endpoint.

#[cfg(unix)]
use std::io::{BufRead, BufReader};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
#[cfg(unix)]
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use tokio::sync::mpsc;

use crate::app::update_flow::UpdateEvent;
use crate::update_install::shell_quote;

/// The official installer, the same script `hc-tui --upgrade` runs.
pub(crate) const INSTALL_URL: &str = "https://followcat.github.io/hc-tui/install.sh";
/// The binary check after a zero exit (spec 5.3).
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Poll cadence of the installer process supervisor while waiting for natural
/// exit; cancellation wakes it immediately via condvar.
#[cfg(unix)]
const SUPERVISOR_POLL: Duration = Duration::from_millis(20);

/// One installer run, fully resolved before anything is spawned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The pipeline handed to `sh -c`.
    pub pipeline: String,
    /// The three variables the pipeline sets before `sh`.
    pub env: Vec<(&'static str, String)>,
    /// The echoed command, wrapped with `\` continuations.
    pub echo: Vec<String>,
    /// The binary the installer writes and the check runs.
    pub bin: PathBuf,
}

/// The pipeline for installing `latest` into `dir`: pinned version,
/// no core, and an explicit directory.
pub(crate) fn plan(dir: &Path, latest: &str) -> Plan {
    let version = format!("v{latest}");
    let quoted_version = shell_quote(&version);
    let dir_text = dir.display().to_string();
    let quoted = shell_quote(&dir_text);
    Plan {
        pipeline: format!(
            "curl -fsSL {INSTALL_URL} | HC_TUI_VERSION={quoted_version} HC_TUI_SKIP_CORE=1 HC_TUI_INSTALL_DIR={quoted} sh"
        ),
        env: vec![
            ("HC_TUI_VERSION", version.clone()),
            ("HC_TUI_SKIP_CORE", "1".to_owned()),
            ("HC_TUI_INSTALL_DIR", dir_text),
        ],
        echo: vec![
            format!("$ curl -fsSL {INSTALL_URL} \\"),
            format!("  | HC_TUI_VERSION={quoted_version} HC_TUI_SKIP_CORE=1 \\"),
            format!("    HC_TUI_INSTALL_DIR={quoted} sh"),
        ],
        bin: dir.join("hc-tui"),
    }
}

#[cfg(unix)]
struct GateState {
    /// `Some(pgid)` strictly while the group-leader child has NOT yet been
    /// reaped. Cleared to `None` inside the exact same mutex acquisition as
    /// the `try_wait()` that reaps the child, so neither UI cancellation nor
    /// `App::drop` nor grace escalation can ever signal a recycled PGID.
    pgid: Option<i32>,
    cancel_deadline: Option<Instant>,
    killed: bool,
}

#[cfg(unix)]
struct GroupSupervisor {
    gate: Mutex<GateState>,
    wake: Condvar,
}

#[cfg(unix)]
/// Owned handle to a supervised installer process group. All signalling and
/// `SIGKILL` escalation serialize against child reaping inside the supervisor.
#[derive(Clone)]
pub(crate) struct GroupHandle {
    supervisor: Arc<GroupSupervisor>,
}

#[cfg(unix)]
impl GroupHandle {
    /// Current live (unreaped) process-group id, if still running.
    #[cfg(test)]
    pub(crate) fn pgid(&self) -> Option<i32> {
        self.supervisor
            .gate
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .pgid
    }

    /// Requests cancellation: delivers `SIGTERM` to the process group under
    /// the lifecycle lock if unreaped, and arms the supervisor's `SIGKILL`
    /// escalation after `grace` if the child is still unreaped.
    pub(crate) fn cancel(&self, grace: Duration) {
        self.cancel_inner(grace);
    }

    /// Synchronous best-effort cancellation for `Drop` paths where the Tokio
    /// runtime may already be unwinding.
    pub(crate) fn cancel_sync(&self) {
        self.cancel_inner(Duration::from_secs(2));
    }

    fn cancel_inner(&self, grace: Duration) {
        let mut state = self
            .supervisor
            .gate
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let Some(pgid) = state.pgid else {
            return;
        };
        if state.cancel_deadline.is_none() {
            state.cancel_deadline = Some(Instant::now() + grace);
            // Hold `gate` across the non-blocking `kill` syscall so reaping
            // cannot run until the signal has been delivered.
            signal_group(pgid, libc::SIGTERM);
        }
        self.supervisor.wake.notify_all();
    }
}

#[cfg(unix)]
/// Starts `sh -c script` in its own process group under a dedicated process
/// supervisor that owns child reaping, output pipe draining, and cancellation
/// `SIGKILL` escalation.
pub(crate) fn spawn_group(
    script: &str,
    events: mpsc::Sender<UpdateEvent>,
    generation: u64,
) -> std::io::Result<GroupHandle> {
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg(script)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pgid = i32::try_from(child.id()).ok().filter(|&id| id > 0);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let supervisor = Arc::new(GroupSupervisor {
        gate: Mutex::new(GateState {
            pgid,
            cancel_deadline: None,
            killed: false,
        }),
        wake: Condvar::new(),
    });
    let sup = Arc::clone(&supervisor);
    let child_slot = Arc::new(Mutex::new(Some(child)));
    let thread_child = Arc::clone(&child_slot);
    std::thread::Builder::new()
        .name("hc-install-sup".into())
        .spawn(move || {
            if let Some(child) = thread_child
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .take()
            {
                supervise_child(child, stdout, stderr, events, generation, sup);
            }
        })
        .inspect_err(|_| {
            // Reap the child synchronously if the supervisor thread could not start.
            if let Some(pgid) = pgid {
                signal_group(pgid, libc::SIGKILL);
            }
            if let Some(mut child) = child_slot
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .take()
            {
                let _ = child.wait();
            }
        })?;
    Ok(GroupHandle { supervisor })
}

#[cfg(unix)]
fn supervise_child(
    mut child: std::process::Child,
    stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
    events: mpsc::Sender<UpdateEvent>,
    generation: u64,
    supervisor: Arc<GroupSupervisor>,
) {
    let out_tx = events.clone();
    let out_thread = stdout.and_then(|pipe| {
        std::thread::Builder::new()
            .name("hc-install-out".into())
            .spawn(move || stream_lines_blocking(pipe, out_tx, generation))
            .ok()
    });
    let err_tx = events.clone();
    let err_thread = stderr.and_then(|pipe| {
        std::thread::Builder::new()
            .name("hc-install-err".into())
            .spawn(move || stream_lines_blocking(pipe, err_tx, generation))
            .ok()
    });

    let (status, cancel_deadline, killed, reaped_pgid) = loop {
        let mut state = supervisor
            .gate
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        match child.try_wait() {
            Ok(Some(status)) => {
                // Reaped: invalidate PGID atomically before releasing `gate`
                // so neither late cancellation nor `App::drop` can ever signal
                // after the OS is free to recycle this PID/PGID.
                let pgid = state.pgid.take();
                break (Ok(status), state.cancel_deadline, state.killed, pgid);
            }
            Err(err) => {
                let pgid = state.pgid.take();
                break (Err(err), state.cancel_deadline, state.killed, pgid);
            }
            Ok(None) => {}
        }

        let wait_dur = if let Some(deadline) = state.cancel_deadline {
            let now = Instant::now();
            if now >= deadline {
                if !state.killed {
                    if let Some(pgid) = state.pgid {
                        signal_group(pgid, libc::SIGKILL);
                    }
                    state.killed = true;
                }
                SUPERVISOR_POLL
            } else {
                deadline.saturating_duration_since(now).min(SUPERVISOR_POLL)
            }
        } else {
            SUPERVISOR_POLL
        };
        let _ = supervisor.wake.wait_timeout(state, wait_dur);
    };

    // If cancellation was requested and the leader exited before SIGKILL
    // escalation (e.g. the shell died on SIGTERM while a child ignored SIGTERM),
    // wait out the remaining grace while the process group still has live
    // members (which pins the PGID in POSIX) and escalate to SIGKILL once.
    if let (Some(deadline), false, Some(pgid)) = (cancel_deadline, killed, reaped_pgid) {
        while group_alive(pgid) {
            let now = Instant::now();
            if now >= deadline {
                signal_group(pgid, libc::SIGKILL);
                break;
            }
            std::thread::sleep(deadline.saturating_duration_since(now).min(SUPERVISOR_POLL));
        }
    }

    // Wait for pipe drainers on normal completion so all output precedes
    // `Exited`. On explicit cancellation, skip blocking on any orphaned pipe
    // writer because the UI has already discarded this generation.
    if cancel_deadline.is_none() {
        if let Some(handle) = out_thread {
            let _ = handle.join();
        }
        if let Some(handle) = err_thread {
            let _ = handle.join();
        }
    }
    let code = status.ok().and_then(|status| status.code());
    let _ = events.blocking_send(UpdateEvent::Exited { generation, code });
}

#[cfg(unix)]
/// Each line of one pipe becomes an `Output` event until it closes.
fn stream_lines_blocking<R: std::io::Read>(
    pipe: R,
    events: mpsc::Sender<UpdateEvent>,
    generation: u64,
) {
    let reader = BufReader::new(pipe);
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if events
            .blocking_send(UpdateEvent::Output { generation, line })
            .is_err()
        {
            break;
        }
    }
}

#[cfg(unix)]
/// Sends `signal` to every process in group `pgid`. A group that is
/// already gone is not an error.
pub(crate) fn signal_group(pgid: i32, signal: i32) {
    if pgid > 0 {
        // SAFETY: `kill` takes plain integers; a negative pid addresses a
        // process group and has no memory effects. Every caller holds the
        // supervisor's `gate` mutex while the group leader is still unreaped.
        unsafe {
            libc::kill(-pgid, signal);
        }
    }
}

#[cfg(unix)]
/// Whether group `pgid` still has a live member.
pub(crate) fn group_alive(pgid: i32) -> bool {
    pgid > 0 && unsafe { libc::kill(-pgid, 0) == 0 }
}

#[cfg(not(unix))]
#[derive(Clone)]
pub(crate) struct GroupHandle;

#[cfg(not(unix))]
impl GroupHandle {
    pub(crate) fn cancel(&self, _grace: Duration) {}
    pub(crate) fn cancel_sync(&self) {}
}

#[cfg(not(unix))]
pub(crate) fn spawn_group(
    _script: &str,
    _events: mpsc::Sender<UpdateEvent>,
    _generation: u64,
) -> std::io::Result<GroupHandle> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "in-client sh installer is not supported on Windows",
    ))
}

/// Runs `<bin> --version` with a three-second bound and returns its
/// trimmed stdout, or `None` if it cannot run, exits badly or times out.
pub(crate) async fn probe_version(bin: PathBuf) -> Option<String> {
    let output = tokio::time::timeout(
        PROBE_TIMEOUT,
        tokio::process::Command::new(&bin)
            .arg("--version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(all(unix, test))]
#[path = "update_run_tests.rs"]
mod tests;
