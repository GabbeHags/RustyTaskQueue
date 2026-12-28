//! What a set of processes uses of memory and of the GPUs, at one look. CPU
//! time is asked of the `ProcessTree`, as only it knows of ended processes.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

pub use imp::Meter;

/// What the processes use of one GPU.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuUse {
    /// Tells the GPUs apart from one look to the next.
    pub id: String,
    /// The busiest of its engines since the last look, in percent.
    pub busy: f64,
    /// Its own memory in use, in bytes; not the RAM that it shares.
    pub memory: u64,
}

/// One look. `None` is what cannot be measured here.
#[derive(Clone, Debug, Default)]
pub struct Reading {
    /// Bytes of RAM.
    pub memory: Option<u64>,
    /// `memory` counts shared pages, once for each process that has them.
    pub memory_with_shared: bool,
    /// Whether how busy the GPUs are, and their memory, can be told.
    pub busy_measured: bool,
    pub gpu_memory_measured: bool,
    /// The GPUs that the processes use; others are left out.
    pub gpus: Vec<GpuUse>,
}
