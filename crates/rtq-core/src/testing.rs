//! What tests of several modules need.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use proptest::prelude::*;
use proptest::sample::select;

/// A folder of its own for one test, removed afterwards.
pub(crate) struct Folder(PathBuf);

impl Folder {
    pub fn new() -> Folder {
        static MADE: AtomicUsize = AtomicUsize::new(0);
        let made = MADE.fetch_add(1, Ordering::Relaxed);
        let name = format!("rtq-test-{}-{made}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Folder(folder)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Writes a file, with the folders it is in, and says where it is.
    pub fn write(&self, name: &str, text: &str) -> PathBuf {
        let file: PathBuf = self.0.join(name).components().collect();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
        file
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A web server on this computer that gives one answer, and says where it is.
pub(crate) fn serve(status: &str, body: &str) -> String {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", server.local_addr().unwrap());
    let answer = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    thread::spawn(move || {
        let (stream, _) = server.accept().unwrap();
        // All of the question, as closing with some of it unread may lose the
        // answer.
        let mut asked = BufReader::new(&stream);
        let mut line = String::new();
        while asked.read_line(&mut line).unwrap() > 2 {
            line.clear();
        }
        (&stream).write_all(answer.as_bytes()).unwrap();
    });
    url
}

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
