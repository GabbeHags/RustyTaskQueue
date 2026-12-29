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
    ProcessTree, close_std_handles, command_line, local_time, run_message_loop, spawn_detached,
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

/// A moment as the clock and calendar of this machine's time zone show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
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

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// Days from 1970 to a date, counting years from March so that the leap day
    /// is the last one: <https://howardhinnant.github.io/date_algorithms.html>.
    fn days(year: i64, month: i64, day: i64) -> i64 {
        let year = year - i64::from(month <= 2);
        let era = year / 400;
        let yoe = year % 400;
        let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
        era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
    }

    proptest! {
        /// Whatever the zone, its clock is within a day of that in UTC, and
        /// keeps the seconds.
        #[test]
        fn local_time_is_the_time_moved_by_a_zone(ms in 86_400_000u64..7_000_000_000_000) {
            let t = local_time(ms).unwrap();
            let secs = days(t.year.into(), t.month.into(), t.day.into()) * 86_400
                + i64::from(t.hour * 3600 + t.minute * 60 + t.second);
            let moved = secs - (ms / 1000) as i64;
            prop_assert!(moved.abs() <= 86_400, "{t:?}");
            prop_assert_eq!(moved % 60, 0, "{:?}", t);
        }
    }

    #[test]
    fn a_time_past_every_calendar_has_no_local_time() {
        assert_eq!(local_time(u64::MAX), None);
    }
}
