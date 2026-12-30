//! Single-owner asynchronous host terminal output writer with single-frame
//! backpressure and bounded shutdown teardown.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;
