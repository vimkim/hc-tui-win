//! Windows single-owner asynchronous host terminal output writer with
//! single-frame backpressure and bounded shutdown teardown.
//!
//! Moves blocking console/stdout writes onto one dedicated OS thread backed by
//! a `Mutex<QueueState>` + `Condvar`, keeping at most one rendered frame in
//! flight and bounding control queues and exit drain time.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::app::Probe;
use crate::reader::HostControl;

/// Maximum total queued control bytes (OSC 52, bells, mode sequences) before
/// additional non-teardown control writes return `WouldBlock` rather than
/// growing memory unboundedly while the host is stalled.
const MAX_CONTROL_BYTES: usize = 1024 * 1024;
const MAX_CONTROL_ITEMS: usize = 128;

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
    wake: Condvar,
    done: Condvar,
    reader_control: Mutex<Option<HostControl>>,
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
    /// Spawns the single host-output OS thread writing to `io::stdout()`.
    pub fn spawn_stdout(probe: Arc<Probe>) -> io::Result<Self> {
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
            wake: Condvar::new(),
            done: Condvar::new(),
            reader_control: Mutex::new(None),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name("hc-host-out".into())
            .spawn(move || {
                worker_loop(Box::new(io::stdout()), worker_shared, events_tx, probe);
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

    /// Submits one complete rendered frame without blocking.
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
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Enqueues a host control sequence serialized in FIFO order with frames.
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
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Enqueues reserved teardown bytes that bypass the ordinary control queue
    /// limit during shutdown.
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
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Requests bounded drain and waits at most `budget` for the writer thread
    /// to finish queued teardown writes.
    pub fn finish(&self, budget: Duration) {
        let deadline = Instant::now() + budget;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = Some(match state.shutdown {
            Some(existing) => existing.min(deadline),
            None => deadline,
        });
        let wait_until = state.shutdown.unwrap();
        let already_exited = state.exited;
        self.shared.wake.notify_one();
        if already_exited {
            return;
        }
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

enum NextWork {
    Frame(Vec<u8>),
    Control { bytes: Vec<u8>, arm_reader: bool },
    Teardown(Vec<u8>),
    Exit,
}

fn worker_loop(
    mut out: Box<dyn Write + Send>,
    shared: Arc<Shared>,
    events: mpsc::Sender<HostOutEvent>,
    probe: Arc<Probe>,
) {
    loop {
        let work = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(dl) = state.shutdown
                    && Instant::now() >= dl
                {
                    break NextWork::Exit;
                }
                if state.shutdown.is_some() {
                    if let Some(bytes) = state.teardown.pop_front() {
                        break NextWork::Teardown(bytes);
                    }
                    state.queue.clear();
                    state.control_items = 0;
                    state.control_bytes = 0;
                    state.frame_busy = false;
                    break NextWork::Exit;
                }
                if let Some(unit) = state.queue.pop_front() {
                    match unit {
                        QueuedUnit::Frame(bytes) => break NextWork::Frame(bytes),
                        QueuedUnit::Control { bytes, arm_reader } => {
                            state.control_items = state.control_items.saturating_sub(1);
                            state.control_bytes = state.control_bytes.saturating_sub(bytes.len());
                            break NextWork::Control { bytes, arm_reader };
                        }
                    }
                }
                if let Some(bytes) = state.teardown.pop_front() {
                    break NextWork::Teardown(bytes);
                }
                state = shared.wake.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };

        let (bytes, is_frame) = match work {
            NextWork::Exit => break,
            NextWork::Frame(bytes) => (bytes, true),
            NextWork::Teardown(bytes) => (bytes, false),
            NextWork::Control { bytes, arm_reader } => {
                if arm_reader
                    && let Ok(slot) = shared.reader_control.lock()
                    && let Some(rc) = slot.as_ref()
                {
                    rc.written(&bytes);
                }
                (bytes, false)
            }
        };

        if let Err(err) = write_all_and_flush(&mut *out, &bytes, &probe) {
            record_failure(&shared, &events, err);
            break;
        }

        if is_frame {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.frame_busy = state
                .queue
                .iter()
                .any(|u| matches!(u, QueuedUnit::Frame(_)));
            drop(state);
            // Reserve one slot in the bounded channel for a terminal `Failed`.
            if events.capacity() > 1 {
                let _ = events.try_send(HostOutEvent::FrameDone);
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

fn write_all_and_flush(out: &mut dyn Write, bytes: &[u8], probe: &Probe) -> io::Result<()> {
    let mut offset = 0;
    while offset < bytes.len() {
        match out.write(&bytes[offset..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "host terminal wrote 0 bytes",
                ));
            }
            Ok(n) => {
                offset += n;
                probe.terminal_writes.fetch_add(1, Relaxed);
                probe.terminal_bytes.fetch_add(n as u64, Relaxed);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    out.flush()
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
