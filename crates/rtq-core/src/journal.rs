//! rtq's own log: what it did and what went wrong in it, not the output of
//! tasks. Command lines and variables are left out of it, as of events.
//!
//! The file written to is `rtq.log`. Once it is full it is renamed to
//! `rtq.<n>.log`, with `n` counting up, so that a reader's place in a file
//! stays good when it is renamed.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::Serialize;

/// Longer messages are cut, so that no one line fills a log.
const LONGEST: usize = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warning,
    Error,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warning => "warning",
            Level::Error => "error",
        }
    }
}

/// When a new log is started, and how many older ones are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The size a log is not to grow past; `None` for one log that only grows.
    pub bytes: Option<u64>,
    /// How many older logs are kept; 0 keeps all.
    pub keep: u64,
}

/// A place in the log: a byte in the file with that number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub file: u64,
    pub offset: u64,
}

/// Whole lines of the log, and where they start and end.
#[derive(Debug, Serialize)]
pub struct Chunk {
    pub text: String,
    /// Where to read on from.
    pub file: u64,
    pub offset: u64,
    /// Where to read back from.
    pub start_file: u64,
    pub start_offset: u64,
    /// Whether there is anything before the start.
    pub older: bool,
}

pub struct Journal {
    dir: PathBuf,
    /// Keeps a line and a rotation whole, also for a reader.
    busy: Mutex<()>,
}

impl Journal {
    pub fn new(dir: PathBuf) -> Journal {
        Journal {
            dir,
            busy: Mutex::new(()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn busy(&self) -> MutexGuard<'_, ()> {
        self.busy.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn current(&self) -> PathBuf {
        self.dir.join("rtq.log")
    }

    fn older(&self, number: u64) -> PathBuf {
        self.dir.join(format!("rtq.{number}.log"))
    }

    /// The numbers of the older logs, oldest first.
    fn numbers(&self) -> Vec<u64> {
        let mut numbers: Vec<u64> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .filter_map(|e| {
                let name = e.ok()?.file_name();
                let number = name.to_str()?.strip_prefix("rtq.")?.strip_suffix(".log")?;
                number.parse().ok()
            })
            .collect();
        numbers.sort_unstable();
        numbers
    }

    /// Adds a line, after starting a new log if this one would grow too large.
    pub fn write(
        &self,
        level: Level,
        message: &str,
        limits: Limits,
        now_ms: u64,
    ) -> io::Result<()> {
        let line = line(level, message, now_ms);
        let _busy = self.busy();
        fs::create_dir_all(&self.dir)?;
        let path = self.current();
        let size = fs::metadata(&path).map_or(0, |m| m.len());
        if let Some(most) = limits.bytes
            && size > 0
            && size + line.len() as u64 > most
        {
            let number = self.numbers().last().map_or(1, |n| n + 1);
            // Someone may hold the file in a way that forbids it. The line is
            // then worth more than the limit.
            if fs::rename(&path, self.older(number)).is_ok() {
                self.delete_over(limits.keep);
            }
        }
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(line.as_bytes())
    }

    /// Deletes the older logs that are over the number to keep.
    pub fn prune(&self, keep: u64) {
        let _busy = self.busy();
        self.delete_over(keep);
    }

    fn delete_over(&self, keep: u64) {
        let numbers = self.numbers();
        for &number in &numbers[..over(numbers.len(), keep)] {
            let _ = fs::remove_file(self.older(number));
        }
    }

    /// How many more logs a change of the limits deletes at once.
    pub fn would_delete(&self, old: Limits, new: Limits) -> usize {
        let _busy = self.busy();
        let numbers = self.numbers().len();
        let size = fs::metadata(self.current()).map_or(0, |m| m.len());
        // With the current log over the new size, the next line starts another.
        let goes = |limits: Limits| {
            let full = limits.bytes.is_some_and(|most| size >= most);
            over(numbers + usize::from(full), limits.keep)
        };
        goes(new).saturating_sub(goes(old))
    }

    /// Whole lines from `from` on, or without it the end of the log. At most
    /// `most` bytes, except that one longer line is given by itself.
    pub fn read(&self, from: Option<Cursor>, most: u64) -> io::Result<Chunk> {
        let _busy = self.busy();
        let files = self.files();
        let current = files.last().map_or(1, |(n, _)| *n);
        // A place past the end is one from before the logs were removed.
        let from = match from.filter(|from| from.file <= current) {
            Some(from) => from,
            None => {
                let end = Cursor {
                    file: current,
                    offset: u64::MAX,
                };
                back(&files, end, most)?
            }
        };
        lines(&files, from, None, most)
    }

    /// The lines just before `before`, over as many files as it takes to fill
    /// `most` bytes, so that a new log is no break in what is read.
    pub fn read_before(&self, before: Cursor, most: u64) -> io::Result<Chunk> {
        let _busy = self.busy();
        let files = self.files();
        let start = back(&files, before, most)?;
        lines(&files, start, Some(before), u64::MAX)
    }

    /// Every log with its number, oldest first; the one written to is last.
    fn files(&self) -> Vec<(u64, PathBuf)> {
        let older = self.numbers();
        let current = older.last().map_or(1, |n| n + 1);
        older
            .iter()
            .map(|&n| (n, self.older(n)))
            .chain([(current, self.current())])
            .collect()
    }
}

/// Whole lines from `from` on, up to `until` and up to `most` bytes.
fn lines(
    files: &[(u64, PathBuf)],
    from: Cursor,
    until: Option<Cursor>,
    most: u64,
) -> io::Result<Chunk> {
    let before_start = |(number, path): &(u64, PathBuf)| {
        *number < from.file && fs::metadata(path).is_ok_and(|m| m.len() > 0)
    };
    let mut chunk = Chunk {
        text: String::new(),
        file: from.file,
        offset: from.offset,
        start_file: from.file,
        start_offset: from.offset,
        older: files.iter().any(before_start)
            || (from.offset > 0 && files.iter().any(|(n, _)| *n == from.file)),
    };
    for (number, path) in files.iter().filter(|(n, _)| *n >= from.file) {
        if until.is_some_and(|until| *number > until.file) {
            break;
        }
        // The file asked for may have been deleted since.
        let mut offset = if *number == from.file { from.offset } else { 0 };
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if offset > file.metadata()?.len() {
            offset = 0;
        }
        let mut file = BufReader::new(file);
        file.seek(SeekFrom::Start(offset))?;
        let mut line = Vec::new();
        loop {
            (chunk.file, chunk.offset) = (*number, offset);
            if until.is_some_and(|until| *number == until.file && offset >= until.offset) {
                break;
            }
            line.clear();
            file.read_until(b'\n', &mut line)?;
            if !line.ends_with(b"\n") {
                break;
            }
            let size = (chunk.text.len() + line.len()) as u64;
            if !chunk.text.is_empty() && size > most {
                return Ok(chunk);
            }
            chunk.text.push_str(&String::from_utf8_lossy(&line));
            offset += line.len() as u64;
        }
    }
    Ok(chunk)
}

/// How many of `have` older logs are over the number to keep.
fn over(have: usize, keep: u64) -> usize {
    match keep {
        0 => 0,
        keep => have.saturating_sub(usize::try_from(keep).unwrap_or(usize::MAX)),
    }
}

/// Where the `most` bytes before `before` start, at the start of a line. A line
/// longer than that is taken whole.
fn back(files: &[(u64, PathBuf)], before: Cursor, most: u64) -> io::Result<Cursor> {
    let mut left = most;
    let mut start = before;
    for (number, path) in files.iter().rev().filter(|(n, _)| *n <= before.file) {
        let mut size = fs::metadata(path).map_or(0, |m| m.len());
        if *number == before.file {
            size = size.min(before.offset);
        }
        if size <= left {
            left -= size;
            start = Cursor {
                file: *number,
                offset: 0,
            };
            continue;
        }
        // From the byte before the edge, which tells whether a line starts
        // there.
        let edge = size - left;
        let mut file = BufReader::new(File::open(path)?);
        file.seek(SeekFrom::Start(edge.saturating_sub(1)))?;
        let mut skipped = Vec::new();
        file.by_ref().read_until(b'\n', &mut skipped)?;
        let mut offset = edge.saturating_sub(1) + skipped.len() as u64;
        // No line starts within the limit, and nothing is taken yet: the line
        // is looked for further back.
        if offset >= size && left == most {
            offset = last_line(&mut file, size, most)?;
        }
        if offset < size {
            start = Cursor {
                file: *number,
                offset,
            };
        }
        break;
    }
    Ok(start)
}

/// Where the line that ends at `end` starts.
fn last_line(file: &mut (impl Read + Seek), end: u64, step: u64) -> io::Result<u64> {
    let mut far = step.max(1);
    loop {
        far = far.saturating_mul(2);
        let from = end.saturating_sub(far);
        file.seek(SeekFrom::Start(from))?;
        let mut near = Vec::new();
        // Without the break that ends the line itself.
        file.by_ref().take(end - from - 1).read_to_end(&mut near)?;
        if let Some(at) = near.iter().rposition(|&byte| byte == b'\n') {
            return Ok(from + at as u64 + 1);
        }
        if from == 0 {
            return Ok(0);
        }
    }
}

/// One line of the log.
fn line(level: Level, message: &str, now_ms: u64) -> String {
    // A message of several lines would look like several, without their times.
    let message: String = message
        .chars()
        .take(LONGEST)
        .map(|c| match c {
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => ' ',
            c => c,
        })
        .collect();
    format!("{} {} {message}\n", Time(now_ms), level.label())
}

/// A time in UTC, as `2026-01-31T23:59:59Z`. The local zone is not to be had
/// without more dependencies, and the web page shows it as local time.
struct Time(u64);

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.0 / 1000;
        let (days, day) = (secs / 86_400, secs % 86_400);
        // Days to a date, counting years from March so that the leap day is
        // the last one: <https://howardhinnant.github.io/date_algorithms.html>.
        let z = days + 719_468;
        let era = z / 146_097;
        let doe = z % 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let date = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + u64::from(month <= 2);
        write!(
            f,
            "{year:04}-{month:02}-{date:02}T{:02}:{:02}:{:02}Z",
            day / 3600,
            day / 60 % 60,
            day % 60
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> Journal {
        let dir = std::env::temp_dir().join(format!("rtq-journal-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Journal::new(dir)
    }

    #[test]
    fn a_time_is_written_as_a_date_and_time_in_utc() {
        for (ms, text) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400_000, "2000-02-29T00:00:00Z"),
            (1_735_689_599_999, "2024-12-31T23:59:59Z"),
            (1_798_496_415_000, "2026-12-28T22:20:15Z"),
        ] {
            assert_eq!(Time(ms).to_string(), text);
        }
    }

    #[test]
    fn a_full_log_is_rotated_and_only_so_many_are_kept() {
        let journal = scratch("rotate");
        // Room for one line of this length.
        let limits = Limits {
            bytes: Some(40),
            keep: 2,
        };
        for n in 1..=5 {
            journal
                .write(Level::Info, &format!("line {n}"), limits, 0)
                .unwrap();
        }
        assert_eq!(journal.numbers(), [3, 4]);
        let all = journal.read(None, 1000).unwrap();
        let ends: Vec<&str> = all.text.lines().map(|l| &l[l.len() - 6..]).collect();
        assert_eq!(ends, ["line 3", "line 4", "line 5"]);

        let lower = Limits { keep: 1, ..limits };
        assert_eq!(journal.would_delete(limits, lower), 1);
        assert_eq!(journal.would_delete(lower, limits), 0);
        journal.prune(1);
        assert_eq!(journal.numbers(), [4]);
        fs::remove_dir_all(journal.dir).unwrap();
    }

    #[test]
    fn a_message_of_several_lines_is_written_as_one() {
        let text = line(Level::Warning, "bad config\n  at line 2\r\n", 0);
        assert_eq!(
            text,
            "1970-01-01T00:00:00Z warning bad config   at line 2  \n"
        );
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::*;

    #[derive(Clone, Debug)]
    enum Step {
        Write(String),
        Read,
    }

    fn steps() -> impl Strategy<Value = Vec<Step>> {
        let message = "[a-zé€😀 \n]{0,60}".prop_map(Step::Write);
        prop::collection::vec(prop_oneof![3 => message, 1 => Just(Step::Read)], 1..40)
    }

    fn limits() -> impl Strategy<Value = Limits> {
        (prop::option::of(1u64..300), 0u64..4).prop_map(|(bytes, keep)| Limits { bytes, keep })
    }

    // Each case writes files, so fewer are tried than usual.
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Writes and reads as rtq and its page do, with rotations between.
        #[test]
        fn the_log_keeps_its_newest_lines_within_the_limits(
            steps in steps(),
            limits in limits(),
            most in 1u64..400,
        ) {
            let journal = tests_dir();
            let mut written = String::new();
            let mut followed = String::new();
            let mut at = None;
            for (n, step) in steps.iter().enumerate() {
                match step {
                    Step::Write(message) => {
                        let message = format!("{n} {message}");
                        journal.write(Level::Info, &message, limits, 0).unwrap();
                        written.push_str(&line(Level::Info, &message, 0));
                    }
                    Step::Read => {
                        // All that is new, in as many pieces as it takes.
                        loop {
                            let chunk = journal.read(at, most).unwrap();
                            prop_assert!(
                                chunk.text.len() as u64 <= most
                                    || chunk.text.lines().count() == 1
                            );
                            at = Some(Cursor { file: chunk.file, offset: chunk.offset });
                            if chunk.text.is_empty() {
                                break;
                            }
                            followed.push_str(&chunk.text);
                        }
                    }
                }
            }

            let numbers = journal.numbers();
            if limits.keep > 0 {
                prop_assert!(numbers.len() as u64 <= limits.keep);
            }
            let mut kept = String::new();
            for path in numbers.iter().map(|&n| journal.older(n)).chain([journal.current()]) {
                let text = fs::read_to_string(path).unwrap_or_default();
                if let Some(limit) = limits.bytes {
                    prop_assert!(text.len() as u64 <= limit || text.lines().count() == 1);
                }
                kept.push_str(&text);
            }
            // What is left is the newest lines, and all of them if nothing is
            // to be deleted.
            prop_assert!(written.ends_with(&kept));
            if limits.keep == 0 || limits.bytes.is_none() {
                prop_assert_eq!(&kept, &written);
            }
            // A reader gets whole lines in order, each once, and misses none
            // unless they were deleted.
            let mut rest = written.as_str();
            for line in followed.split_inclusive('\n') {
                let found = rest.find(line);
                prop_assert!(found.is_some(), "{line}");
                rest = &rest[found.unwrap_or(0) + line.len()..];
            }
            if limits.keep == 0 && steps.iter().any(|s| matches!(s, Step::Read)) {
                prop_assert!(written.contains(&followed));
            }
            let _ = fs::remove_dir_all(&journal.dir);
        }

        /// Opens the log and asks for older lines until there are none.
        #[test]
        fn reading_back_gives_every_kept_line_once_across_rotations(
            messages in prop::collection::vec("[a-zé€😀 ]{0,60}", 0..40),
            limits in limits(),
            most in 1u64..400,
        ) {
            let journal = tests_dir();
            for message in &messages {
                journal.write(Level::Info, message, limits, 0).unwrap();
            }
            let mut chunk = journal.read(None, most).unwrap();
            let mut seen = chunk.text.clone();
            while chunk.older {
                let before = Cursor {
                    file: chunk.start_file,
                    offset: chunk.start_offset,
                };
                chunk = journal.read_before(before, most).unwrap();
                prop_assert!(!chunk.text.is_empty());
                prop_assert!(
                    chunk.text.len() as u64 <= most || chunk.text.lines().count() == 1
                );
                seen.insert_str(0, &chunk.text);
            }
            let kept: String = journal
                .files()
                .iter()
                .map(|(_, path)| fs::read_to_string(path).unwrap_or_default())
                .collect();
            prop_assert_eq!(seen, kept);
            let _ = fs::remove_dir_all(&journal.dir);
        }
    }

    fn tests_dir() -> Journal {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let case = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rtq-journal-case-{case}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Journal::new(dir)
    }
}
