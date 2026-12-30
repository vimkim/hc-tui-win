//! Single-owner asynchronous host terminal output writer with single-frame
//! backpressure and bounded shutdown teardown.
//!
//! `App::run` executes on Tokio's `current_thread` runtime; writing directly
//! to a blocking `stdout` inside `maybe_draw` freezes input, heartbeats, and
//! detach whenever the outer terminal stops reading (for example code-server
//! pausing a web terminal or a stalled SSH link). `HostOut` moves all blocking
//! terminal writes onto one dedicated OS thread backed by an independently
//! opened nonblocking terminal descriptor (when available) + `poll(POLLOUT)` +
//! a wake socket, keeping at most one rendered frame in flight and bounding
//! control queues and exit drain time.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::app::Probe;
use crate::reader::HostControl;

/// Maximum total queued control bytes (OSC 52, bells, mode sequences) before
/// additional non-teardown control writes return `WouldBlock` rather than
/// growing memory unboundedly while the host is wedged.
const MAX_CONTROL_BYTES: usize = 1024 * 1024;
const MAX_CONTROL_ITEMS: usize = 128;

/// Chunk cap used only on the rare fallback path where opening an independent
/// nonblocking terminal descriptor failed and we share stdout's blocking fd.
const FALLBACK_CHUNK_CAP: usize = 4096;

/// Default total teardown drain budget when detaching or restoring modes.
pub const DEFAULT_SHUTDOWN_BUDGET: Duration = Duration::from_millis(350);

/// Asynchronous notifications sent back to `App::run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostOutEvent {
    /// The in-flight rendered frame finished writing; the scheduler may
    /// compose and submit the next coalesced frame.
    FrameDone,
    /// Permanent host output error (broken pipe, hangup, I/O error).
    Failed(String),
}

enum QueuedUnit {
    Frame(Vec<u8>),
    Control { bytes: Vec<u8>, arm_reader: bool },
}

struct QueueState {
    queue: VecDeque<QueuedUnit>,
    frame_busy: bool,
    control_items: usize,
    control_bytes: usize,
    teardown: VecDeque<Vec<u8>>,
    shutdown: Option<Instant>,
    exited: bool,
    error: Option<String>,
}

struct Shared {
    state: Mutex<QueueState>,
    done: Condvar,
    wake: Mutex<UnixStream>,
    reader_control: Mutex<Option<HostControl>>,
}

impl Shared {
    fn wake(&self) {
        if let Ok(mut w) = self.wake.lock() {
            let _ = w.write(&[1]);
        }
    }
}

/// Owning handle for the background writer thread plus the event receiver
/// consumed by `App::run`.
pub struct HostOut {
    handle: HostOutHandle,
    events: Option<mpsc::Receiver<HostOutEvent>>,
    worker: Option<JoinHandle<()>>,
}

/// Cheap cloneable handle shared by `AnsiBackend`, `App` host controls, and
/// `TermGuard`.
#[derive(Clone)]
pub struct HostOutHandle {
    shared: Arc<Shared>,
}

/// `std::io::Write` + `HostSink` adapter for `AnsiBackend` that hands complete
/// rendered frames to `HostOut` without blocking the UI loop.
pub struct HostOutFrameWriter {
    handle: HostOutHandle,
}

impl HostOut {
    /// Opens an independent nonblocking writer fd for `stdout` (via
    /// `ttyname_r` + `fstat` verification so stdout's own `O_NONBLOCK` flag is
    /// never mutated, falling back to a cloned fd if needed) and spawns the
    /// single host-output OS thread.
    pub fn spawn_stdout(probe: Arc<Probe>) -> io::Result<Self> {
        let (fd, nonblocking) = open_independent_stdout()?;
        Self::spawn_fd(fd, nonblocking, probe)
    }

    /// Spawns a `HostOut` writer over an explicitly provided descriptor (used
    /// by deterministic stalled-pipe/PTY tests).
    pub fn spawn_fd(fd: OwnedFd, nonblocking: bool, probe: Arc<Probe>) -> io::Result<Self> {
        let (wake_read, wake_write) = UnixStream::pair()?;
        wake_read.set_nonblocking(true)?;
        wake_write.set_nonblocking(true)?;
        let (events_tx, events_rx) = mpsc::channel(8);
        let shared = Arc::new(Shared {
            state: Mutex::new(QueueState {
                queue: VecDeque::new(),
                frame_busy: false,
                control_items: 0,
                control_bytes: 0,
                teardown: VecDeque::new(),
                shutdown: None,
                exited: false,
                error: None,
            }),
            done: Condvar::new(),
            wake: Mutex::new(wake_write),
            reader_control: Mutex::new(None),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name("hc-host-out".into())
            .spawn(move || {
                worker_loop(fd, nonblocking, wake_read, worker_shared, events_tx, probe);
            })?;
        Ok(Self {
            handle: HostOutHandle { shared },
            events: Some(events_rx),
            worker: Some(worker),
        })
    }

    pub fn handle(&self) -> HostOutHandle {
        self.handle.clone()
    }

    pub fn frame_writer(&self) -> HostOutFrameWriter {
        HostOutFrameWriter {
            handle: self.handle.clone(),
        }
    }

    pub fn take_events(&mut self) -> Option<mpsc::Receiver<HostOutEvent>> {
        self.events.take()
    }

    /// Attaches the input reader's `HostControl` so query/mouse windows arm
    /// immediately before control bytes are written to the terminal.
    pub(crate) fn set_reader_control(&self, control: HostControl) {
        if let Ok(mut slot) = self.handle.shared.reader_control.lock() {
            *slot = Some(control);
        }
    }
}

impl Drop for HostOut {
    fn drop(&mut self) {
        // Bound shutdown wait so Drop can never deadlock if the host stopped
        // reading; if the worker already finished via TermGuard, this returns
        // immediately.
        self.handle.finish(DEFAULT_SHUTDOWN_BUDGET);
        if let Some(worker) = self.worker.take() {
            let exited = self
                .handle
                .shared
                .state
                .lock()
                .map(|s| s.exited)
                .unwrap_or(true);
            if exited {
                let _ = worker.join();
            }
        }
    }
}

impl HostOutHandle {
    /// True while a rendered frame is queued or actively writing.
    pub fn frame_busy(&self) -> bool {
        self.shared
            .state
            .lock()
            .map(|s| s.frame_busy)
            .unwrap_or(false)
    }

    /// Submits one complete rendered frame without blocking. Fails if the
    /// writer already encountered a permanent output error; returns
    /// `WouldBlock` if a previous frame is still in flight.
    pub fn submit_frame(&self, bytes: Vec<u8>) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = &state.error {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.clone()));
        }
        if state.exited {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "host output writer closed",
            ));
        }
        if state.frame_busy {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "host output frame in flight",
            ));
        }
        state.queue.push_back(QueuedUnit::Frame(bytes));
        state.frame_busy = true;
        drop(state);
        self.shared.wake();
        Ok(())
    }

    /// Enqueues a host control sequence (OSC 52, bells, mode changes, queries)
    /// serialized in strict FIFO order with complete frames. Returns
    /// `WouldBlock` once the bounded control queue is full so a wedged host
    /// never stalls input.
    pub fn try_submit_control(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(err) = &state.error {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.clone()));
        }
        if state.exited {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "host output writer closed",
            ));
        }
        if state.control_items >= MAX_CONTROL_ITEMS
            || state.control_bytes.saturating_add(bytes.len()) > MAX_CONTROL_BYTES
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "host control queue full",
            ));
        }
        state.control_items = state.control_items.saturating_add(1);
        state.control_bytes = state.control_bytes.saturating_add(bytes.len());
        state.queue.push_back(QueuedUnit::Control {
            bytes: bytes.to_vec(),
            arm_reader: true,
        });
        drop(state);
        self.shared.wake();
        Ok(())
    }

    /// Enqueues reserved teardown bytes (image releases, terminal restore
    /// sequences) that bypass the ordinary control queue limit during shutdown.
    pub fn submit_teardown(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.exited || state.error.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "host output writer closed",
            ));
        }
        state.teardown.push_back(bytes.to_vec());
        drop(state);
        self.shared.wake();
        Ok(())
    }

    /// Requests bounded drain and waits at most `budget` for the writer thread
    /// to finish queued + teardown writes. Always returns within `budget` even
    /// when the host PTY permanently stops reading.
    pub fn finish(&self, budget: Duration) {
        let deadline = Instant::now() + budget;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = Some(match state.shutdown {
            Some(existing) => existing.min(deadline),
            None => deadline,
        });
        let wait_until = state.shutdown.unwrap();
        let already_exited = state.exited;
        drop(state);
        self.shared.wake();
        if already_exited {
            return;
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while !state.exited {
            let now = Instant::now();
            if now >= wait_until {
                break;
            }
            let remaining = wait_until.saturating_duration_since(now);
            let (guard, timeout) = self
                .shared
                .done
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if timeout.timed_out() {
                break;
            }
        }
    }
}

impl Write for HostOutFrameWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.handle.try_submit_control(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl crate::ansi::HostSink for HostOutFrameWriter {
    fn output_busy(&self) -> bool {
        self.handle.frame_busy()
    }

    fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        self.handle.submit_frame(frame.to_vec())
    }
}

struct ActiveWrite {
    bytes: Vec<u8>,
    offset: usize,
    is_frame: bool,
}

fn worker_loop(
    fd: OwnedFd,
    nonblocking: bool,
    mut wake_read: UnixStream,
    shared: Arc<Shared>,
    events: mpsc::Sender<HostOutEvent>,
    probe: Arc<Probe>,
) {
    let raw_fd = fd.as_raw_fd();
    let wake_fd = wake_read.as_raw_fd();
    let mut drain_buf = [0u8; 64];
    let mut active: Option<ActiveWrite> = None;

    'outer: loop {
        // Pick the next complete unit (control, frame, or teardown) when idle.
        let shutdown_deadline = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(dl) = state.shutdown
                && Instant::now() >= dl
            {
                break 'outer;
            }
            if active.is_none() {
                if state.shutdown.is_some()
                    && let Some(teardown) = state.teardown.pop_front()
                {
                    active = Some(ActiveWrite {
                        bytes: teardown,
                        offset: 0,
                        is_frame: false,
                    });
                } else if state.shutdown.is_some() {
                    // During shutdown, drop unstarted regular frames/controls
                    // once teardown sequences are empty so exit stays bounded.
                    state.queue.clear();
                    state.control_items = 0;
                    state.control_bytes = 0;
                    state.frame_busy = false;
                    break 'outer;
                } else if let Some(unit) = state.queue.pop_front() {
                    match unit {
                        QueuedUnit::Frame(frame) => {
                            active = Some(ActiveWrite {
                                bytes: frame,
                                offset: 0,
                                is_frame: true,
                            });
                        }
                        QueuedUnit::Control { bytes, arm_reader } => {
                            state.control_items = state.control_items.saturating_sub(1);
                            state.control_bytes = state.control_bytes.saturating_sub(bytes.len());
                            if arm_reader
                                && let Ok(slot) = shared.reader_control.lock()
                                && let Some(rc) = slot.as_ref()
                            {
                                rc.written(&bytes);
                            }
                            active = Some(ActiveWrite {
                                bytes,
                                offset: 0,
                                is_frame: false,
                            });
                        }
                    }
                } else if let Some(teardown) = state.teardown.pop_front() {
                    active = Some(ActiveWrite {
                        bytes: teardown,
                        offset: 0,
                        is_frame: false,
                    });
                }
            }
            state.shutdown
        };

        if active.is_none() {
            // Park until new work or shutdown arrives.
            let mut fds = [libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            }];
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, -1) };
            if rc < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break 'outer;
            }
            if fds[0].revents != 0 {
                while matches!(wake_read.read(&mut drain_buf), Ok(n) if n > 0) {}
            }
            continue;
        }

        let timeout_ms = match shutdown_deadline {
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break 'outer;
                }
                rem.as_millis().clamp(1, i32::MAX as u128) as i32
            }
            None => -1,
        };

        let mut fds = [
            libc::pollfd {
                fd: raw_fd,
                events: libc::POLLOUT,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: both pollfds remain valid for the duration of the poll call.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            record_failure(&shared, &events, io::Error::last_os_error());
            break 'outer;
        }
        if fds[1].revents != 0 {
            while matches!(wake_read.read(&mut drain_buf), Ok(n) if n > 0) {}
        }
        if ready == 0 {
            // Timeout fired: re-check shutdown deadline at top of loop.
            continue;
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            record_failure(
                &shared,
                &events,
                io::Error::new(io::ErrorKind::BrokenPipe, "host terminal closed"),
            );
            break 'outer;
        }
        if fds[0].revents & libc::POLLOUT != 0 {
            let cur = active.as_mut().expect("active write present");
            let remaining = &cur.bytes[cur.offset..];
            let slice = if nonblocking {
                remaining
            } else {
                &remaining[..remaining.len().min(FALLBACK_CHUNK_CAP)]
            };
            // SAFETY: raw_fd is owned by `fd` and `slice` is a valid readable buffer.
            let n =
                unsafe { libc::write(raw_fd, slice.as_ptr().cast::<libc::c_void>(), slice.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if matches!(
                    err.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) {
                    continue;
                }
                record_failure(&shared, &events, err);
                break 'outer;
            }
            if n == 0 {
                record_failure(
                    &shared,
                    &events,
                    io::Error::new(io::ErrorKind::WriteZero, "host terminal wrote 0 bytes"),
                );
                break 'outer;
            }
            let written = n as usize;
            probe.terminal_writes.fetch_add(1, Relaxed);
            probe.terminal_bytes.fetch_add(written as u64, Relaxed);
            cur.offset += written;
            if cur.offset >= cur.bytes.len() {
                let finished = active.take().expect("active write present");
                if finished.is_frame {
                    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.frame_busy = state
                        .queue
                        .iter()
                        .any(|u| matches!(u, QueuedUnit::Frame(_)));
                    drop(state);
                    // Reserve one slot in the bounded channel for a terminal
                    // `Failed` event so unconsumed `FrameDone` signals can
                    // never crowd out a permanent host-output failure.
                    if events.capacity() > 1 {
                        let _ = events.try_send(HostOutEvent::FrameDone);
                    }
                }
            }
        }
    }

    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    state.exited = true;
    state.frame_busy = false;
    state.queue.clear();
    state.control_items = 0;
    state.control_bytes = 0;
    shared.done.notify_all();
}

fn record_failure(shared: &Shared, events: &mpsc::Sender<HostOutEvent>, error: io::Error) {
    let msg = error.to_string();
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    if state.error.is_none() {
        state.error = Some(msg.clone());
    }
    state.frame_busy = false;
    state.queue.clear();
    state.control_items = 0;
    state.control_bytes = 0;
    drop(state);
    let _ = events.try_send(HostOutEvent::Failed(msg));
}

/// Opens an independent nonblocking file descriptor pointing to the same
/// terminal as `STDOUT_FILENO` so `stdout`'s own file status flags are never
/// modified. Falls back to duplicating `stdout` in blocking mode when stdout
/// is not a tty or cannot be reopened by path.
fn open_independent_stdout() -> io::Result<(OwnedFd, bool)> {
    use std::os::fd::AsFd;
    let stdout_fd = libc::STDOUT_FILENO;
    if unsafe { libc::isatty(stdout_fd) } == 1
        && let Some(fd) = reopen_tty_nonblocking(stdout_fd)
    {
        return Ok((fd, true));
    }
    let cloned = io::stdout().as_fd().try_clone_to_owned()?;
    Ok((cloned, false))
}

fn reopen_tty_nonblocking(stdout_fd: libc::c_int) -> Option<OwnedFd> {
    let mut orig_stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    if unsafe { libc::fstat(stdout_fd, orig_stat.as_mut_ptr()) } != 0 {
        return None;
    }
    let orig_stat = unsafe { orig_stat.assume_init() };

    let mut name = [0u8; 512];
    if unsafe {
        libc::ttyname_r(
            stdout_fd,
            name.as_mut_ptr().cast::<libc::c_char>(),
            name.len(),
        )
    } != 0
    {
        return None;
    }
    let nul = name.iter().position(|&b| b == 0)?;
    if nul == 0 {
        return None;
    }
    let opened = unsafe {
        libc::open(
            name.as_ptr().cast::<libc::c_char>(),
            libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY,
        )
    };
    if opened < 0 {
        return None;
    }
    // SAFETY: `opened` is a fresh valid descriptor returned by `open`.
    let owned = unsafe { OwnedFd::from_raw_fd(opened) };
    let mut opened_stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    if unsafe { libc::fstat(owned.as_raw_fd(), opened_stat.as_mut_ptr()) } != 0 {
        return None;
    }
    let opened_stat = unsafe { opened_stat.assume_init() };
    if opened_stat.st_dev != orig_stat.st_dev || opened_stat.st_ino != orig_stat.st_ino {
        return None;
    }
    Some(owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::IntoRawFd;

    fn nonblocking_pipe() -> (std::fs::File, OwnedFd) {
        let mut fds = [0 as libc::c_int; 2];
        #[cfg(target_os = "linux")]
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        #[cfg(not(target_os = "linux"))]
        {
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            for fd in fds {
                assert_eq!(
                    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                    0
                );
            }
        }
        unsafe {
            let flags = libc::fcntl(fds[1], libc::F_GETFL);
            assert!(flags >= 0);
            assert_eq!(
                libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK),
                0
            );
            (
                std::fs::File::from_raw_fd(fds[0]),
                OwnedFd::from_raw_fd(fds[1]),
            )
        }
    }

    #[tokio::test]
    async fn stalled_pipe_keeps_submit_nonblocking_serializes_controls_and_resumes_cleanly() {
        let (mut reader, write_fd) = nonblocking_pipe();
        let probe = Arc::new(Probe::default());
        let mut out = HostOut::spawn_fd(write_fd, true, Arc::clone(&probe)).unwrap();
        let mut events = out.take_events().unwrap();
        let handle = out.handle();

        // Submit a payload larger than the Linux/macOS pipe buffer (~64-256 KiB)
        // so the writer thread blocks in poll(POLLOUT) mid-frame.
        let mut frame = Vec::with_capacity(512 * 1024);
        frame.extend_from_slice(b"FRAME-START:");
        frame.resize(512 * 1024 - 10, b'X');
        frame.extend_from_slice(b":FRAME-END");
        let start = Instant::now();
        handle.submit_frame(frame.clone()).unwrap();
        assert!(start.elapsed() < Duration::from_millis(50));
        assert!(handle.frame_busy());

        // Second frame while first is in flight is rejected with WouldBlock.
        assert_eq!(
            handle.submit_frame(b"second".to_vec()).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        // Queue a control sequence while the frame is stalled — must never
        // interleave inside the frame bytes.
        handle.try_submit_control(b"CTRL-AFTER").unwrap();

        // Filling the control queue past its cap returns WouldBlock without blocking.
        let big_ctrl = vec![b'C'; 256 * 1024];
        let mut hit_would_block = false;
        for _ in 0..8 {
            match handle.try_submit_control(&big_ctrl) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    hit_would_block = true;
                    break;
                }
                Err(e) => panic!("unexpected error: {e}"),
            }
        }
        assert!(
            hit_would_block,
            "control queue must bound memory under stall"
        );

        // Drain the pipe on a background thread and verify FrameDone arrives
        // and the first frame's bytes are contiguous (no interleaved controls).
        let expected_len = frame.len() + b"CTRL-AFTER".len();
        let drain = std::thread::spawn(move || {
            let mut got = Vec::new();
            let mut buf = [0u8; 16384];
            while got.len() < expected_len {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => panic!("read failed: {e}"),
                }
            }
            (got, reader)
        });

        let ev = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("FrameDone must arrive after pipe drains");
        assert_eq!(ev, Some(HostOutEvent::FrameDone));
        assert!(!handle.frame_busy());

        let (got, _reader) = drain.join().unwrap();
        assert!(
            got.starts_with(&frame),
            "frame bytes must be intact and uninterrupted"
        );
        assert!(
            got[frame.len()..].starts_with(b"CTRL-AFTER"),
            "control bytes must follow the complete frame"
        );
        assert!(probe.terminal_bytes.load(Relaxed) >= frame.len() as u64);
    }

    #[test]
    fn permanently_wedged_pipe_still_finishes_within_shutdown_budget() {
        let (_reader_never_drains, write_fd) = nonblocking_pipe();
        let probe = Arc::new(Probe::default());
        let out = HostOut::spawn_fd(write_fd, true, probe).unwrap();
        let handle = out.handle();

        handle.submit_frame(vec![b'Z'; 512 * 1024]).unwrap();
        handle.submit_teardown(b"\x1b[?1049l").unwrap();

        let started = Instant::now();
        handle.finish(Duration::from_millis(80));
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(300),
            "bounded shutdown took too long on a wedged pipe: {elapsed:?}"
        );
        // Dropping HostOut after finish must also return immediately.
        let drop_start = Instant::now();
        drop(out);
        assert!(drop_start.elapsed() < Duration::from_millis(100));
        // Keep _reader_never_drains alive until after shutdown completed.
        let _ = _reader_never_drains.into_raw_fd();
    }

    #[tokio::test]
    async fn unconsumed_frame_done_events_never_crowd_out_terminal_failure() {
        // Use a UnixStream pair so `shutdown(Shutdown::Both)` tears down the
        // peer immediately in the kernel even if a sibling test is mid-fork()
        // before exec() applies FD_CLOEXEC.
        let (mut reader, writer) = UnixStream::pair().unwrap();
        writer.set_nonblocking(true).unwrap();
        let write_fd: OwnedFd = writer.into();
        let probe = Arc::new(Probe::default());
        let mut out = HostOut::spawn_fd(write_fd, true, probe).unwrap();
        let mut events = out.take_events().unwrap();
        let handle = out.handle();

        // Drain 12 small frames without reading `events` so the channel fills
        // up to its `FrameDone` cap (capacity - 1).
        for _ in 0..12 {
            handle.submit_frame(b"frame".to_vec()).unwrap();
            let mut buf = [0u8; 5];
            reader.read_exact(&mut buf).unwrap();
            while handle.frame_busy() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }

        // Tear down the peer immediately and submit one more frame to trigger failure.
        let _ = reader.shutdown(std::net::Shutdown::Both);
        drop(reader);
        let submit_res = handle.submit_frame(b"boom".to_vec());

        let mut received = Vec::new();
        let mut timed_out = false;
        let mut saw_failed = false;
        loop {
            match tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
                Ok(Some(ev)) => {
                    let is_failed = matches!(ev, HostOutEvent::Failed(_));
                    received.push(ev);
                    if is_failed {
                        saw_failed = true;
                        break;
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    timed_out = true;
                    break;
                }
            }
        }
        let state = handle.shared.state.lock().unwrap();
        assert!(
            saw_failed,
            "HostOutEvent::Failed must still be delivered after unread FrameDone bursts \
             (submit_res={submit_res:?}, timed_out={timed_out}, received={received:?}, \
             exited={}, error={:?}, frame_busy={}, queue_len={})",
            state.exited,
            state.error,
            state.frame_busy,
            state.queue.len()
        );
    }
}
