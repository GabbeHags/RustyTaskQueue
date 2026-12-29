//! What tests of several modules need.

use std::io::Write;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use proptest::prelude::*;
use proptest::sample::select;

/// Any text, mostly built from `pieces` that mean something to the parser under
/// test. `any::<String>()` leaves out line breaks and other control characters,
/// and seldom puts together what takes a parser off its usual path.
pub(crate) fn text(pieces: &'static [&'static str]) -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        3 => select(pieces).prop_map(str::to_string),
        1 => any::<char>().prop_map(String::from),
    ];
    proptest::collection::vec(piece, 0..40).prop_map(|pieces| pieces.concat())
}

/// Keep it until the test is over.
pub(crate) struct TimeLimit(#[allow(dead_code)] mpsc::Sender<()>);

/// For a test that waits for a process or a thread: if something it uses is
/// broken, it would wait for ever. This ends the run of the tests instead,
/// which fails it.
pub(crate) fn time_limit() -> TimeLimit {
    let test = thread::current().name().unwrap_or("a test").to_string();
    let (sender, receiver) = mpsc::channel::<()>();
    thread::spawn(move || {
        let waited = receiver.recv_timeout(Duration::from_secs(30));
        if waited == Err(RecvTimeoutError::Timeout) {
            // Not `eprintln`, whose output is lost with the process.
            let _ = writeln!(std::io::stderr(), "{test} did not end in time");
            std::process::exit(101);
        }
    });
    TimeLimit(sender)
}
