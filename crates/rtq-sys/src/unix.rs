use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use crate::{Change, LocalTime, Process};

/// A process group. Unlike a Windows job, it survives if rtq dies.
pub struct ProcessTree {
    group: i32,
    /// Set by `wake`.
    woken: (Mutex<bool>, Condvar),
}

impl ProcessTree {
    pub fn spawn(command: &mut Command) -> io::Result<(Child, ProcessTree)> {
        let child = command.process_group(0).spawn()?;
        let group = child.id() as i32;
        let woken = Default::default();
        Ok((child, ProcessTree { group, woken }))
    }

    pub fn kill(&self) {
        // SAFETY: signalling a process group.
        unsafe { libc::killpg(self.group, libc::SIGKILL) };
    }

    pub fn release(self) {}

    /// Nothing here reports processes as they start, so this only waits,
    /// until `wake` or for the time given.
    pub fn next_change(&self, wait: Duration) -> Option<Change> {
        let (woken, changed) = &self.woken;
        let woken = woken.lock().unwrap_or_else(|e| e.into_inner());
        let (woken, _) = changed
            .wait_timeout_while(woken, wait, |woken| !*woken)
            .unwrap_or_else(|e| e.into_inner());
        woken.then_some(Change::Woken)
    }

    pub fn wake(&self) {
        let (woken, changed) = &self.woken;
        *woken.lock().unwrap_or_else(|e| e.into_inner()) = true;
        changed.notify_all();
    }

    /// Only asked about processes that `next_change` reports.
    pub fn process(&self, _pid: u32) -> Option<Process> {
        None
    }

    /// The processes of the task that have not ended: those in the group,
    /// those in `known` (id and stamp) and what any of these started. A
    /// process that leaves the group is found through its parent, so it is
    /// missed if that ends before the first look. Empty without `/proc`.
    pub fn processes(&self, known: &[(u32, u64)]) -> Vec<Process> {
        self.members(known)
            .into_iter()
            .filter(|seen| !seen.ended)
            .map(|seen| seen.process)
            .collect()
    }

    /// The id and stamp of each process that has not ended.
    pub fn members_now(&self, known: &[(u32, u64)]) -> Vec<(u32, u64)> {
        self.processes(known)
            .iter()
            .map(|p| (p.pid, p.stamp))
            .collect()
    }

    /// The CPU time that the processes of the task have had. That of an
    /// ended one is in its parent's once it has been waited for, and is
    /// lost if something outside the task does that. `None` when there is
    /// no process to ask.
    pub fn cpu_time(&self, known: &[(u32, u64)]) -> Option<Duration> {
        let members = self.members(known);
        let ticks: u64 = members.iter().map(|seen| seen.cpu_ticks).sum();
        (!members.is_empty())
            .then(|| Duration::from_millis(ticks.saturating_mul(1000) / ticks_per_sec()))
    }

    /// The processes of the task, also those that have ended and are not
    /// yet collected.
    fn members(&self, known: &[(u32, u64)]) -> Vec<Seen> {
        let all = all_processes();
        let known: HashSet<(u32, u64)> = known.iter().copied().collect();
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for Seen { process, .. } in all.values() {
            children
                .entry(process.parent)
                .or_default()
                .push(process.pid);
        }
        let mut next: Vec<u32> = all
            .values()
            .filter(|seen| {
                let key = (seen.process.pid, seen.process.stamp);
                seen.group == self.group || known.contains(&key)
            })
            .map(|seen| seen.process.pid)
            .collect();
        let mut members = HashSet::new();
        while let Some(pid) = next.pop() {
            if members.insert(pid) {
                next.extend(children.get(&pid).into_iter().flatten());
            }
        }
        all.into_values()
            .filter(|seen| members.contains(&seen.process.pid))
            .collect()
    }
}

/// A process as `/proc` tells of it.
struct Seen {
    process: Process,
    group: i32,
    /// Ended, and only waiting to be collected.
    ended: bool,
    /// Its own CPU time and that of the children it has waited for.
    cpu_ticks: u64,
}

fn ticks_per_sec() -> u64 {
    // SAFETY: only reads a system value.
    let per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    // -1 means that it cannot be told. It is divided by, so never 0.
    u64::try_from(per_sec).unwrap_or(100).max(1)
}

/// Every process there is, by id.
fn all_processes() -> HashMap<u32, Seen> {
    let per_sec = ticks_per_sec();
    let boot_secs: u64 = fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("btime "))?
                .trim()
                .parse()
                .ok()
        })
        .unwrap_or(0);
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let pid: u32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
            let stat = String::from_utf8_lossy(&stat);
            Some((pid, parse_stat(pid, &stat, boot_secs, per_sec)?))
        })
        .collect()
}

/// Reads `/proc/<pid>/stat`.
fn parse_stat(pid: u32, stat: &str, boot_secs: u64, per_sec: u64) -> Option<Seen> {
    // The name is in parentheses and may itself hold any character.
    let (head, tail) = stat.rsplit_once(')')?;
    let name = head.split_once('(')?.1.to_string();
    let fields: Vec<&str> = tail.split_whitespace().collect();
    let ended = matches!(*fields.first()?, "Z" | "X");
    // `utime`, `stime`, `cutime` and `cstime`.
    let cpu_ticks = fields
        .get(11..15)?
        .iter()
        .filter_map(|n| n.parse::<u64>().ok())
        .sum();
    let parent = fields.get(1)?.parse().ok()?;
    let group = fields.get(2)?.parse().ok()?;
    let stamp: u64 = fields.get(19)?.parse().ok()?;
    let process = Process {
        pid,
        parent,
        stamp,
        started_ms: boot_secs * 1000 + stamp * 1000 / per_sec,
        ended_ms: None,
        name,
    };
    Some(Seen {
        process,
        group,
        ended,
        cpu_ticks,
    })
}

/// The command line of a running process, if it can be read. The
/// arguments are joined, with quotes around those that hold a space.
pub fn command_line(pid: u32) -> Option<String> {
    let bytes = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let line = bytes
        .strip_suffix(&[0])
        .unwrap_or(&bytes)
        .split(|&b| b == 0)
        .map(|arg| {
            let arg = String::from_utf8_lossy(arg);
            if arg.contains(' ') {
                format!("\"{arg}\"")
            } else {
                arg.into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    (!line.is_empty()).then_some(line)
}

/// There are no window messages to handle, so this returns at once.
pub fn run_message_loop(_every_millis: u32, _after: impl FnMut()) {}

/// Nothing to do here: the handles given by `spawn_detached` are real ones.
pub fn close_std_handles() {}

pub fn spawn_detached(mut command: Command) -> io::Result<Child> {
    command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

/// The local time at `ms` since the Unix epoch, by the zone's rules for that
/// moment, so that summer time is right for old times too. `None` for a time
/// too far off to have one.
pub fn local_time(ms: u64) -> Option<LocalTime> {
    let secs = libc::time_t::try_from(ms / 1000).ok()?;
    // SAFETY: a `tm` of zeroes is a valid value, its pointer included.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both point to values that live through the call, and the
    // reentrant form writes nothing else.
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return None;
    }
    // It counts further than any date is written, unlike Windows.
    if tm.tm_year > 9999 - 1900 {
        return None;
    }
    Some(LocalTime {
        year: tm.tm_year + 1900,
        month: tm.tm_mon as u32 + 1,
        day: tm.tm_mday as u32,
        hour: tm.tm_hour as u32,
        minute: tm.tm_min as u32,
        second: tm.tm_sec as u32,
    })
}

// These read `/proc`, which other Unix systems do not have. `test` stands alone
// so that cargo-mutants sees that this is test code and leaves it as it is.
#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests;
