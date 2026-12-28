//! Messages between the command line and the background process: one JSON line
//! each way over a local TCP connection, proven by a token only you can read.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::model::Spec;
use crate::sched::Snapshot;
use crate::store::DaemonInfo;

const MAX_MESSAGE: u64 = 8 * 1024 * 1024;
/// The error when the other end hung up instead of answering.
pub const CLOSED: &str = "the connection closed early";

#[derive(Serialize, Deserialize)]
pub enum Request {
    Ping,
    Submit(Box<Spec>),
    /// A task that waits for another. A request of its own, so that an older
    /// background process turns it down instead of starting it too soon.
    SubmitAfter(Box<Spec>),
    Cancel(u64),
    /// `id` and `more` add those tasks to the answer even when they are old.
    Snapshot {
        id: Option<u64>,
        /// Apart from `id`, which is all that an older background process knows.
        #[serde(default)]
        more: Vec<u64>,
        finished: usize,
    },
    Shutdown,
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
    Snapshot(Box<Snapshot>),
    Error(String),
}

#[derive(Serialize, Deserialize)]
struct Envelope {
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
