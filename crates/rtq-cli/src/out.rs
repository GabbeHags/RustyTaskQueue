//! Everything the command line prints goes through here.
//!
//! A reader may take only the start of the output and close the pipe, as `head`
//! does. `println!` panics then. Here the rest of the output is dropped and the
//! command still does all its work: `cancel` cancels every task it was given.

use std::fmt::Arguments;
use std::io::{self, ErrorKind, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};

static CLOSED: AtomicBool = AtomicBool::new(false);

/// Whether a reader has gone away, so that waiting for more to print is no use.
pub fn closed() -> bool {
    CLOSED.load(Ordering::Relaxed)
}

fn note<T>(result: &io::Result<T>) {
    if matches!(result, Err(e) if e.kind() == ErrorKind::BrokenPipe) {
        CLOSED.store(true, Ordering::Relaxed);
    }
}

fn write(mut to: impl Write, name: &str, text: Arguments) {
    let result = to.write_fmt(text);
    note(&result);
    if let Err(e) = result
        && e.kind() != ErrorKind::BrokenPipe
    {
        // As `println!` does: output must not get lost without a word.
        panic!("failed printing to {name}: {e}");
    }
}

pub fn stdout(text: Arguments) {
    write(io::stdout().lock(), "stdout", text);
}

pub fn stderr(text: Arguments) {
    write(io::stderr().lock(), "stderr", text);
}

/// Copies a file, such as a log, to standard output. A closed pipe is not an
/// error here either.
pub fn copy(from: &mut impl Read) -> io::Result<u64> {
    let mut to = io::stdout().lock();
    let result = io::copy(from, &mut to).and_then(|copied| to.flush().map(|()| copied));
    note(&result);
    match result {
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(0),
        result => result,
    }
}

/// `println!`, but for a reader that may have gone away.
macro_rules! say {
    ($($arg:tt)*) => {
        $crate::out::stdout(format_args!("{}\n", format_args!($($arg)*)))
    };
}

/// `eprintln!`, but for a reader that may have gone away.
macro_rules! tell {
    ($($arg:tt)*) => {
        $crate::out::stderr(format_args!("{}\n", format_args!($($arg)*)))
    };
}

pub(crate) use {say, tell};
