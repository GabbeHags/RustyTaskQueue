//! The system calls rtq needs, behind a safe interface: process trees and what
//! they use, starting the background process and the Windows message loop.
//!
//! All unsafe code of the project is in this crate. Nothing it offers is unsafe
//! to call. The code of each system is in a file of its own, and both offer what
//! is listed here.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

mod usage;

pub use imp::{
    ProcessTree, close_std_handles, command_line, confirm, run_message_loop, spawn_detached,
};
pub use usage::{GpuUse, Meter, Reading};

/// A process of a task, as it was at one look.
#[derive(Debug)]
pub struct Process {
    pub pid: u32,
    /// The id of the process that started it.
    pub parent: u32,
    /// Tells it apart from a later process that is given the same id, and
    /// orders processes by when they started.
    pub stamp: u64,
    pub started_ms: u64,
    /// Set if it had already ended when it was looked at.
    pub ended_ms: Option<u64>,
    pub name: String,
}

/// What `ProcessTree::next_change` saw happen.
#[derive(Debug)]
pub enum Change {
    /// A process was started, with this id.
    Started(u32),
    /// The process with this id ended.
    Ended(u32),
    /// `ProcessTree::wake` was called.
    Woken,
}
