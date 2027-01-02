//! Messages between the command line and the background process: one JSON line
//! each way over a local TCP connection, proven by a token only you can read.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::model::Submission;
use crate::sched::Snapshot;
use crate::store::DaemonInfo;

const MAX_MESSAGE: u64 = 8 * 1024 * 1024;
/// The error when the other end hung up instead of answering.
pub const CLOSED: &str = "the connection closed early";
/// The error of a background process that takes no more tasks, as it is ending.
pub const ENDING: &str = "rtq is ending";

#[derive(Serialize, Deserialize)]
pub enum Request {
    Ping,
    Submit(Box<Submission>),
    /// A task that waits for another. A request of its own, so that an older
    /// background process turns it down instead of starting it too soon.
    SubmitAfter(Box<Submission>),
    /// A task that runs several times, which may also wait for another. A
    /// request of its own, so that an older background process turns it down
    /// instead of running it once.
    SubmitRepeat(Box<Submission>),
    Cancel(u64),
    /// Answered with the ids of matching tasks, closest first. If an older
    /// background process hangs up, the command searches the files instead.
    Search {
        typed: String,
        regex: bool,
        limit: usize,
    },
    /// `id` and `more` add those tasks to the answer even when they are old.
    Snapshot {
        id: Option<u64>,
        /// Apart from `id`, which is all that an older background process knows.
        #[serde(default)]
        more: Vec<u64>,
        finished: usize,
    },
    /// Stops at once, ending the running task. All that an older command
    /// can ask for.
    Shutdown,
    /// Stops once the running task has ended. `force` kills it and puts it
    /// back at the top of the queue; `clear` removes the waiting tasks. A
    /// request of its own, so that an older background process turns it down
    /// instead of killing the task.
    Stop {
        force: bool,
        clear: bool,
    },
    /// Takes back a stop that waits.
    Resume,
    /// Answered with `Ok`, and then one line for each event. See
    /// `Events::subscribe` for `since_ms`.
    Events {
        since_ms: Option<u64>,
    },
}

#[derive(Serialize, Deserialize)]
pub enum Response {
    Ok,
    Submitted(u64),
    Cancelled(String),
    Matches(Vec<u64>),
    Snapshot(Box<Snapshot>),
    Error(String),
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Envelope {
    token: String,
    request: Request,
}

fn read_line(stream: &TcpStream) -> Result<String> {
    let mut line = String::new();
    BufReader::new(stream.take(MAX_MESSAGE)).read_line(&mut line)?;
    if !line.ends_with('\n') {
        bail!(CLOSED);
    }
    Ok(line)
}

fn send(info: &DaemonInfo, request: Request) -> Result<TcpStream> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, info.port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))
        .context("cannot reach the background process")?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let envelope = Envelope {
        token: info.token.clone(),
        request,
    };
    let mut message = serde_json::to_string(&envelope)?;
    message.push('\n');
    stream.write_all(message.as_bytes())?;
    Ok(stream)
}

fn answer(line: &str) -> Result<Response> {
    let response = serde_json::from_str(line)?;
    if let Response::Error(message) = response {
        bail!(message);
    }
    Ok(response)
}

pub fn call(info: &DaemonInfo, request: Request) -> Result<Response> {
    let stream = send(info, request)?;
    answer(&read_line(&stream)?)
}

/// The events as they come, one JSON line each. An empty line says only that
/// the background process is still there.
pub fn listen(info: &DaemonInfo, since_ms: Option<u64>) -> Result<BufReader<TcpStream>> {
    let mut reader = BufReader::new(send(info, Request::Events { since_ms })?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    answer(&line)?;
    Ok(reader)
}

/// Writes one line of what `listen` reads.
pub fn line(mut stream: &TcpStream, line: &str) -> std::io::Result<()> {
    stream.write_all(format!("{line}\n").as_bytes())
}

/// Reads one request. Fails when the token is wrong.
pub fn receive(stream: &TcpStream, token: &str) -> Result<Request> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let envelope: Envelope = serde_json::from_str(&read_line(stream)?)?;
    if envelope.token != token {
        bail!("wrong token");
    }
    Ok(envelope.request)
}

pub fn reply(mut stream: &TcpStream, response: &Response) -> Result<()> {
    let mut message = serde_json::to_string(response)?;
    message.push('\n');
    stream.write_all(message.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::Shutdown;
    use std::thread;

    use super::*;

    /// Two ends of one connection on this machine.
    fn connection() -> (TcpStream, TcpStream) {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (far, _) = listener.accept().unwrap();
        // A message that never comes fails the test instead of hanging it.
        for end in [&near, &far] {
            end.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        }
        (near, far)
    }

    /// What `read_line` makes of `sent` followed by the end of the connection.
    fn read(sent: Vec<u8>) -> Result<String> {
        let (mut near, far) = connection();
        // A large message does not fit in the buffers, so it is written while
        // it is read. Writing fails when the reader stops before the end.
        let writer = thread::spawn(move || {
            let _ = near.write_all(&sent);
            let _ = near.shutdown(Shutdown::Write);
        });
        let result = read_line(&far);
        drop(far);
        writer.join().unwrap();
        result
    }

    /// All that arrives at `end` until the other end is closed.
    fn arrived(mut end: TcpStream) -> String {
        let mut text = String::new();
        end.read_to_string(&mut text).unwrap();
        text
    }

    #[test]
    fn one_line_is_read_and_only_that() {
        assert_eq!(read(b"first\nsecond\n".to_vec()).unwrap(), "first\n");
    }

    #[test]
    fn a_line_cut_off_means_the_connection_closed() {
        for sent in ["", "half a line"] {
            let error = read(sent.into()).unwrap_err();
            assert_eq!(error.to_string(), CLOSED);
        }
    }

    #[test]
    fn a_message_may_be_eight_mebibytes_and_no_more() {
        let line = |bytes: usize| {
            let mut line = vec![b'a'; bytes - 1];
            line.push(b'\n');
            line
        };
        let limit = 8 * 1024 * 1024;
        assert_eq!(read(line(limit)).unwrap().len(), limit);
        let error = read(line(limit + 1)).unwrap_err();
        assert_eq!(error.to_string(), CLOSED);
    }

    #[test]
    fn a_line_is_written_with_its_end() {
        let (near, far) = connection();
        line(&near, "an event").unwrap();
        line(&near, "").unwrap();
        drop(near);
        assert_eq!(arrived(far), "an event\n\n");
    }

    #[test]
    fn a_request_is_taken_only_with_the_right_token() {
        for (token, taken) in [("secret", true), ("guess", false)] {
            let (mut near, far) = connection();
            writeln!(near, r#"{{"token":"{token}","request":{{"Cancel":7}}}}"#).unwrap();
            match receive(&far, "secret") {
                Ok(request) => assert!(taken && matches!(request, Request::Cancel(7))),
                Err(error) => assert!(!taken && error.to_string() == "wrong token"),
            }
        }
    }

    #[test]
    fn a_reply_is_one_line() {
        let (near, far) = connection();
        reply(&near, &Response::Submitted(7)).unwrap();
        drop(near);
        assert_eq!(arrived(far), "{\"Submitted\":7}\n");
    }
}

#[cfg(test)]
mod properties {
    use std::net::TcpListener;
    use std::thread;

    use proptest::prelude::*;

    use super::*;

    const PIECES: &[&str] = &["\n", "\r\n", "\"", "\\", "{", "}", " ", "token", "é"];

    proptest! {
        // Every case opens connections of its own.
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// A call as the command line makes it, answered as the background
        /// process does, keeps every text whole, line breaks included.
        #[test]
        fn what_is_asked_and_answered_arrives_unchanged(
            token in crate::testing::text(PIECES),
            answer in crate::testing::text(PIECES),
            id in any::<u64>(),
        ) {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let info = DaemonInfo {
                pid: 0,
                port: listener.local_addr().unwrap().port(),
                web_port: 0,
                token: token.clone(),
                in_use: Default::default(),
                config_version: 0,
                version: String::new(),
            };
            let sent = answer.clone();
            let server = thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let request = receive(&stream, &token).unwrap();
                assert!(matches!(request, Request::Cancel(asked) if asked == id));
                reply(&stream, &Response::Cancelled(sent)).unwrap();
            });
            let response = call(&info, Request::Cancel(id));
            server.join().unwrap();
            prop_assert!(matches!(response, Ok(Response::Cancelled(got)) if got == answer));
        }
    }
}
