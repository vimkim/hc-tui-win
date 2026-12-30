//! Windows console input reader with lossless backpressure, cancellable
//! Win32 event waits, resize notifications, and UTF-8/VT framing.
//!
//! Windows console handling derived in part from herdr-core
//! `platform/windows.rs` (Apache-2.0).

use std::collections::VecDeque;
use std::io;
use std::mem::zeroed;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::{Notify, mpsc};
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::ReadFile;
use windows_sys::Win32::System::Console::{
    GetConsoleMode, GetStdHandle, INPUT_RECORD, KEY_EVENT, PeekConsoleInputW, ReadConsoleInputW,
    STD_INPUT_HANDLE, WINDOW_BUFFER_SIZE_EVENT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects,
};

use crate::app::{Probe, UiEvent};
use crate::host::HostReply;
use crate::raw_events::{Decoded, events_from_framed_chunks};
use crate::raw_input::RawInputByteFramer;

const COLORS: u8 = 1;
const APPEARANCE: u8 = 2;
const CELL_SIZE: u8 = 4;
const MOUSE_CHANGED: u8 = 8;

/// Wrapper so a Win32 event `OwnedHandle` can live inside `Arc<Control>`.
struct WakeEvent(OwnedHandle);

// SAFETY: A Win32 event handle can be signaled from any thread via `SetEvent`.
unsafe impl Send for WakeEvent {}
unsafe impl Sync for WakeEvent {}

impl WakeEvent {
    fn new() -> io::Result<Self> {
        // Auto-reset event: each wake consumes exactly one signal.
        let handle = unsafe { CreateEventW(null(), 0, 0, null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle) }))
    }

    fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.0.as_raw_handle() as HANDLE);
        }
    }

    fn raw(&self) -> HANDLE {
        self.0.as_raw_handle() as HANDLE
    }
}

struct Control {
    stopped: AtomicBool,
    queries: AtomicU8,
    mouse_capture: AtomicBool,
    cell_query: bool,
    failure: Mutex<Option<String>>,
    wake: WakeEvent,
    changed: Notify,
}

impl Control {
    fn new(wake: WakeEvent, cell_query: bool) -> Self {
        Self {
            stopped: AtomicBool::new(false),
            queries: AtomicU8::new(0),
            mouse_capture: AtomicBool::new(false),
            cell_query,
            failure: Mutex::new(None),
            wake,
            changed: Notify::new(),
        }
    }

    fn wake(&self) {
        self.wake.signal();
        self.changed.notify_one();
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.wake();
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn queries_sent(&self) {
        let flags = COLORS | APPEARANCE | if self.cell_query { CELL_SIZE } else { 0 };
        self.queries.fetch_or(flags, Ordering::AcqRel);
        self.wake();
    }

    fn written(&self, bytes: &[u8]) {
        let contains = |sequence: &[u8]| bytes.windows(sequence.len()).any(|part| part == sequence);
        let last_pos = |sequence: &[u8]| {
            bytes
                .windows(sequence.len())
                .rposition(|part| part == sequence)
        };
        let mut flags = 0;
        if contains(b"\x1b]10;?") || contains(b"\x1b]11;?") {
            flags |= COLORS;
        }
        if contains(crate::host::SCHEME_QUERY.as_bytes()) {
            flags |= APPEARANCE;
        }
        if contains(b"\x1b[16t") {
            flags |= CELL_SIZE;
        }
        match (last_pos(b"\x1b[?1003h"), last_pos(b"\x1b[?1003l")) {
            (Some(on), Some(off)) => {
                self.mouse_capture.store(on > off, Ordering::Release);
                flags |= MOUSE_CHANGED;
            }
            (Some(_), None) => {
                self.mouse_capture.store(true, Ordering::Release);
                flags |= MOUSE_CHANGED;
            }
            (None, Some(_)) => {
                self.mouse_capture.store(false, Ordering::Release);
                flags |= MOUSE_CHANGED;
            }
            (None, None) => {}
        }
        if flags != 0 {
            self.queries.fetch_or(flags, Ordering::AcqRel);
            self.wake();
        }
    }

    fn mouse_capture(&self) -> bool {
        self.mouse_capture.load(Ordering::Acquire)
    }

    fn take_queries(&self) -> u8 {
        self.queries.swap(0, Ordering::AcqRel)
    }

    fn fail(&self, error: io::Error) {
        *self.failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(error.to_string());
    }

    fn failure(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn send<T>(&self, sender: &mpsc::Sender<T>, value: T) -> Delivery<T> {
        match sender.try_send(value) {
            Ok(()) => Delivery::Sent,
            Err(mpsc::error::TrySendError::Closed(_)) => Delivery::Closed,
            Err(mpsc::error::TrySendError::Full(value)) => {
                let permit = futures_lite::future::block_on(async {
                    tokio::select! {
                        biased;
                        _ = self.changed.notified() => None,
                        permit = sender.reserve() => Some(permit),
                    }
                });
                match permit {
                    Some(Ok(permit)) => {
                        permit.send(value);
                        Delivery::Sent
                    }
                    Some(Err(_)) => Delivery::Closed,
                    None => Delivery::Interrupted(value),
                }
            }
        }
    }
}

enum Delivery<T> {
    Sent,
    Closed,
    Interrupted(T),
}

/// Drop also stops and joins the input worker, even with a full consumer.
pub struct Reader {
    pub ui: mpsc::Receiver<UiEvent>,
    pub replies: mpsc::Receiver<HostReply>,
    control: Arc<Control>,
    input: Option<JoinHandle<()>>,
}

/// Output controls arm the single reader's reply windows and mouse timing.
#[derive(Clone)]
pub(crate) struct HostControl(Arc<Control>);

impl HostControl {
    pub(crate) fn written(&self, bytes: &[u8]) {
        self.0.written(bytes);
    }
}

impl Reader {
    pub(crate) fn host_control(&self) -> HostControl {
        HostControl(Arc::clone(&self.control))
    }

    pub fn stop(&mut self) {
        self.control.stop();
        if let Some(task) = self.input.take() {
            let _ = task.join();
        }
    }

    /// Arm reply windows without stopping the input worker.
    pub fn queries_sent(&self) {
        self.control.queries_sent();
    }

    /// The caller reports an input failure after restoring terminal modes.
    pub fn failure(&self) -> Option<String> {
        self.control.failure()
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn spawn_reader(
    capacity: usize,
    mouse_capture: bool,
    queries_pending: bool,
    cell_size_pending: bool,
    probe: Arc<Probe>,
) -> io::Result<Reader> {
    if capacity == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "zero input capacity",
        ));
    }
    let (ui_tx, ui) = mpsc::channel(capacity);
    let (reply_tx, replies) = mpsc::channel(capacity);
    let wake = WakeEvent::new()?;
    let control = Arc::new(Control::new(wake, cell_size_pending));
    let mut reader = Reader {
        ui,
        replies,
        control,
        input: None,
    };
    let worker_control = Arc::clone(&reader.control);
    let settings = Settings {
        mouse_capture,
        queries_pending,
        cell_size_pending,
        probe,
    };
    reader.input = Some(
        std::thread::Builder::new()
            .name("hc-raw-input".into())
            .spawn(move || {
                if let Err(error) = run(&worker_control, ui_tx, reply_tx, settings) {
                    worker_control.fail(error);
                }
                worker_control.stop();
            })?,
    );
    Ok(reader)
}

struct Settings {
    mouse_capture: bool,
    queries_pending: bool,
    cell_size_pending: bool,
    probe: Arc<Probe>,
}

fn is_modifier_vk(vk: u16) -> bool {
    matches!(vk, 0x10..=0x12 | 0x14 | 0x5B | 0x5C | 0x90 | 0x91 | 0xA0..=0xA5)
}

fn count_stdin_read(probe: &Probe, read: &io::Result<usize>) {
    use std::sync::atomic::Ordering::Relaxed;
    probe.stdin_reads.fetch_add(1, Relaxed);
    let empty = match read {
        Ok(count) => *count == 0,
        Err(error) => matches!(
            error.kind(),
            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
        ),
    };
    if empty {
        probe.stdin_empty_reads.fetch_add(1, Relaxed);
    }
}

fn run(
    control: &Control,
    ui: mpsc::Sender<UiEvent>,
    replies: mpsc::Sender<HostReply>,
    settings: Settings,
) -> io::Result<()> {
    let stdin: HANDLE = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let wake = control.wake.raw();
    let mut framer = RawInputByteFramer::for_host_input();
    let mut probed_flags = None;
    let mut primary_attributes = false;
    let mut mouse_capture = settings.mouse_capture;
    if settings.queries_pending {
        framer.host_color_query_sent();
        framer.host_appearance_query_sent();
        framer.host_graphics_probe_sent();
        framer.enable_host_color_scheme_change_tracking();
        framer.enable_host_appearance_query_on_focus();
    }
    if settings.cell_size_pending {
        framer.host_cell_size_query_sent();
    }
    let mut pending = VecDeque::new();
    let mut resize: Option<(u16, u16)> = None;
    let mut deadline: Option<Instant> = None;
    let mut chunk = [0u8; 8192];
    let mut eof = false;
    // Wait briefly between checking console events; stops also wake instantly.
    loop {
        if control.stopped() {
            return Ok(());
        }
        let flags = control.take_queries();
        if flags & MOUSE_CHANGED != 0 {
            mouse_capture = control.mouse_capture();
        }
        if flags & COLORS != 0 {
            framer.host_color_query_sent();
        }
        if flags & APPEARANCE != 0 {
            framer.host_appearance_query_sent();
        }
        if flags & CELL_SIZE != 0 {
            framer.host_cell_size_query_sent();
        }
        if let Some((cols, rows)) = resize {
            match control.send(&ui, UiEvent::Resize { cols, rows }) {
                Delivery::Sent => resize = None,
                Delivery::Closed => return Ok(()),
                Delivery::Interrupted(_) => continue,
            }
        }
        if let Some(event) = pending.pop_front() {
            let delivery = match event {
                Decoded::Ui(event) => match control.send(&ui, event) {
                    Delivery::Sent => Delivery::Sent,
                    Delivery::Closed => Delivery::Closed,
                    Delivery::Interrupted(event) => Delivery::Interrupted(Decoded::Ui(event)),
                },
                Decoded::Reply(reply) => match control.send(&replies, reply) {
                    Delivery::Sent => Delivery::Sent,
                    Delivery::Closed => Delivery::Closed,
                    Delivery::Interrupted(reply) => Delivery::Interrupted(Decoded::Reply(reply)),
                },
            };
            match delivery {
                Delivery::Sent => {}
                Delivery::Closed => return Ok(()),
                Delivery::Interrupted(event) => pending.push_front(event),
            }
            continue;
        }
        if eof {
            return Ok(());
        }
        let timeout_ms = deadline.map_or(INFINITE, |at| {
            let rem = at.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                0
            } else {
                rem.as_millis().clamp(1, u32::MAX as u128 - 1) as u32
            }
        });
        let handles = [wake, stdin];
        let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout_ms) };
        if wait == WAIT_OBJECT_0 {
            continue;
        }
        if wait == WAIT_TIMEOUT {
            pending.extend(events_from_framed_chunks(framer.flush_timeout()));
            deadline = framer.needs_timeout().then(|| {
                Instant::now() + Duration::from_millis(framer.held_input_flush_timeout_ms() as u64)
            });
            continue;
        }
        if wait != WAIT_OBJECT_0 + 1 {
            return Err(io::Error::last_os_error());
        }

        // On a Windows console handle, drain non-VT / modifier-only / resize
        // records first because `ReadFile` would block waiting for a printable
        // character or VT sequence.
        let mut mode = 0u32;
        if unsafe { GetConsoleMode(stdin, &mut mode) } != 0 {
            let mut events: [INPUT_RECORD; 64] = unsafe { zeroed() };
            let mut count = 0u32;
            if unsafe {
                PeekConsoleInputW(stdin, events.as_mut_ptr(), events.len() as u32, &mut count)
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            let n = count as usize;
            let mut saw_resize = false;
            let lead = events[..n]
                .iter()
                .position(|rec| {
                    if rec.EventType == WINDOW_BUFFER_SIZE_EVENT as u16 {
                        saw_resize = true;
                        false
                    } else if rec.EventType == KEY_EVENT as u16 {
                        let key = unsafe { rec.Event.KeyEvent };
                        let ch = unsafe { key.uChar.UnicodeChar };
                        key.bKeyDown != 0 && (ch != 0 || !is_modifier_vk(key.wVirtualKeyCode))
                    } else {
                        false
                    }
                })
                .unwrap_or(n);
            if lead > 0 {
                let mut used = 0u32;
                let _ = unsafe {
                    ReadConsoleInputW(stdin, events.as_mut_ptr(), lead as u32, &mut used)
                };
                if saw_resize
                    && let Ok(size) = crossterm::terminal::size()
                    && size.0 > 0
                    && size.1 > 0
                {
                    resize = Some(size);
                }
                continue;
            }
            if saw_resize
                && let Ok(size) = crossterm::terminal::size()
                && size.0 > 0
                && size.1 > 0
            {
                resize = Some(size);
            }
        }

        let mut got = 0u32;
        let ok = unsafe {
            ReadFile(
                stdin,
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                &mut got,
                std::ptr::null_mut(),
            )
        };
        let read_res = if ok != 0 {
            Ok(got as usize)
        } else {
            Err(io::Error::last_os_error())
        };
        count_stdin_read(&settings.probe, &read_res);
        match read_res {
            Ok(0) => {
                pending.extend(events_from_framed_chunks(framer.finish()));
                eof = true;
            }
            Ok(count) => {
                let chunks = framer.push(&chunk[..count]);
                if let Some(reason) = framer.take_rejection() {
                    pending.push_back(Decoded::Ui(UiEvent::InputRejected(reason)));
                }
                let events = events_from_framed_chunks(chunks);
                for event in &events {
                    match event {
                        Decoded::Reply(HostReply::KeyboardFlags(flags)) if !primary_attributes => {
                            probed_flags = Some(*flags)
                        }
                        Decoded::Reply(HostReply::PrimaryDeviceAttributes) => {
                            primary_attributes = true
                        }
                        _ => {}
                    }
                }
                framer.set_host_escape_disambiguation_active(
                    primary_attributes && probed_flags.is_some_and(|flags| flags & 1 != 0),
                );
                pending.extend(events);
                deadline = framer.needs_timeout().then(|| {
                    Instant::now()
                        + Duration::from_millis(framer.idle_flush_timeout_ms(mouse_capture) as u64)
                });
            }
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                pending.extend(events_from_framed_chunks(framer.finish()));
                eof = true;
            }
            Err(err) => return Err(err),
        }
    }
}
