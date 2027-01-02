//! What tests of several modules need.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use proptest::prelude::*;
use proptest::sample::select;
use tempfile::TempDir;

use crate::model::{Spec, State, Task};
use crate::store::Store;

/// The spec of a task that runs `command`, a program and its arguments. A test
/// that needs more fills it in: `Spec { after, ..spec(&["make"]) }`.
pub(crate) fn spec(command: &[&str]) -> Spec {
    Spec {
        command: command.iter().map(|word| word.to_string()).collect(),
        ..Spec::default()
    }
}

/// The spec of a task that runs `line` in a shell.
pub(crate) fn shell_spec(line: &str) -> Spec {
    Spec {
        shell: true,
        ..spec(&[line])
    }
}

/// A task in `state`, with what rtq would have filled in by then.
pub(crate) fn task(id: u64, state: State, spec: Spec) -> Task {
    let mut task = Task::new(id, spec);
    set_state(&mut task, state);
    task
}

/// Puts a task in `state`, adds what that state needs and takes away what it
/// cannot have. A time or exit code that the task has and may keep is kept.
pub(crate) fn set_state(task: &mut Task, state: State) {
    task.state = state;
    match state {
        State::Queued => task.set_started(None),
        // One that was cancelled while it waited never started.
        State::Cancelled => {}
        _ if task.started_ms.is_none() => task.set_started(Some(task.submitted_ms)),
        _ => {}
    }
    if !state.is_finished() {
        task.finished_ms = None;
        task.finished_at = None;
    } else {
        if task.finished_ms.is_none() {
            task.set_finished(task.started_ms.unwrap_or(task.submitted_ms));
        }
        task.spec.forget_env();
    }
    task.exit_code = match state {
        State::Succeeded => Some(0),
        State::Failed => task.exit_code.filter(|&code| code != 0).or(Some(1)),
        State::Cancelled => task.exit_code,
        State::Queued | State::Running | State::Interrupted => None,
    };
}

/// A folder of its own for one test, removed afterwards.
pub(crate) struct Folder(TempDir);

impl Folder {
    pub fn new() -> Folder {
        Folder(TempDir::with_prefix("rtq-test-").unwrap())
    }

    /// A folder that holds these files, each a name and its text.
    pub fn with(files: &[(&str, &str)]) -> Folder {
        let folder = Folder::new();
        for (name, text) in files {
            folder.write(name, text);
        }
        folder
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }

    /// The queue whose files are in this folder.
    pub fn store(&self) -> Store {
        Store {
            home: self.path().to_path_buf(),
        }
    }

    /// Writes a file, with the folders it is in, and says where it is.
    pub fn write(&self, name: &str, text: &str) -> PathBuf {
        let file: PathBuf = self.path().join(name).components().collect();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
        file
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

/// One answer of a server that stands in for another.
#[derive(Clone)]
pub(crate) struct Answer(Vec<u8>);

impl Answer {
    fn new(status: &str, headers: &str, length: usize, body: &[u8]) -> Answer {
        let head = format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {length}\r\nConnection: close\r\n\r\n"
        );
        Answer([head.as_bytes(), body].concat())
    }

    pub fn ok(body: &[u8]) -> Answer {
        Answer::new("200 OK", "", body.len(), body)
    }

    pub fn status(status: &str) -> Answer {
        Answer::new(status, "", 0, b"")
    }

    pub fn moved(to: &str) -> Answer {
        Answer::new("302 Found", &format!("Location: {to}\r\n"), 0, b"")
    }

    /// Ends after `sent` bytes of `body`, as a broken connection does.
    pub fn cut_off_after(body: &[u8], sent: usize) -> Answer {
        Answer::new("200 OK", "", body.len(), &body[..sent])
    }

    pub fn cut_off(body: &[u8]) -> Answer {
        Answer::cut_off_after(body, body.len() - 1)
    }
}

/// A web server on this computer that answers by path, any number of times, and
/// says where it is. Other paths are not found. It ends with the tests.
pub(crate) fn serve_paths(answers: Vec<(String, Answer)>) -> String {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", server.local_addr().unwrap());
    thread::spawn(move || {
        for stream in server.incoming() {
            let stream = stream.unwrap();
            let mut asked = BufReader::new(&stream);
            let mut first = String::new();
            asked.read_line(&mut first).unwrap();
            let mut line = String::new();
            while asked.read_line(&mut line).unwrap() > 2 {
                line.clear();
            }
            let path = first.split(' ').nth(1).unwrap_or_default();
            let answer = answers.iter().find(|(p, _)| p == path);
            let answer = answer.map_or(Answer::status("404 Not Found"), |(_, a)| a.clone());
            // The one that asked may have given up.
            let _ = (&stream).write_all(&answer.0);
        }
    });
    url
}
