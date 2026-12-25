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

#[derive(Serialize, Deserialize)]
pub enum Request {
    Ping,
    Submit(Box<Spec>),
    Cancel(u64),
    /// `id` adds that task to the answer even when it is old.
    Snapshot {
        id: Option<u64>,
        finished: usize,
    },
    Shutdown,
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
        bail!("the connection closed early");
    }
    Ok(line)
}

pub fn call(info: &DaemonInfo, request: Request) -> Result<Response> {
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
    let response = serde_json::from_str(&read_line(&stream)?)?;
    if let Response::Error(message) = response {
        bail!(message);
    }
    Ok(response)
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
