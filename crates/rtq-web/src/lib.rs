//! The web page, served to this computer alone. It shows the queue and the
//! task logs and changes the settings; it cannot add, stop or reorder tasks.

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::net::Ipv4Addr;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use serde::Deserialize;
use tiny_http::{Header, Method, Request, Response, ResponseBox, Server, StatusCode};

use rtq_core::daemon::Daemon;

const PAGE: &str = include_str!("index.html");

/// Starts the server and returns the port it got.
pub fn start(daemon: Arc<Daemon>, wanted: u16) -> Result<u16> {
    let server = Server::http((Ipv4Addr::LOCALHOST, wanted))
        .or_else(|_| Server::http((Ipv4Addr::LOCALHOST, 0)))
        .map_err(|e| anyhow!("cannot start the web page: {e}"))?;
    let port = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| anyhow!("the web server has no port"))?
        .port();
    std::thread::spawn(move || {
        let hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
        for mut request in server.incoming_requests() {
            let mut response = answer(&daemon, &hosts, &mut request);
            for (name, value) in [
                ("Cache-Control", "no-store"),
                // A log must be shown as text, whatever it looks like.
                ("X-Content-Type-Options", "nosniff"),
                // No other site may put this page in a frame and lure clicks.
                ("X-Frame-Options", "DENY"),
            ] {
                if let Ok(header) = Header::from_bytes(name, value) {
                    response.add_header(header);
                }
            }
            let _ = request.respond(response);
        }
    });
    Ok(port)
}

#[derive(Deserialize)]
struct Change {
    key: String,
    value: String,
    /// Set once the person has agreed to what the change deletes.
    #[serde(default)]
    confirmed: bool,
}

fn header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

const TEXT: &str = "text/plain; charset=utf-8";

fn reply(status: u16, kind: &str, body: impl Into<Vec<u8>>) -> ResponseBox {
    let mut response: Response<Cursor<Vec<u8>>> =
        Response::from_data(body.into()).with_status_code(status);
    if let Ok(header) = Header::from_bytes("Content-Type", kind) {
        response.add_header(header);
    }
    response.boxed()
}

fn text(status: u16, body: impl Into<String>) -> ResponseBox {
    reply(status, TEXT, body.into())
}

fn json(value: &impl serde::Serialize) -> ResponseBox {
    match serde_json::to_vec(value) {
        Ok(body) => reply(200, "application/json", body),
        Err(e) => text(500, e.to_string()),
    }
}

/// One task with everything the page shows about it.
fn task(daemon: &Daemon, id: &str) -> ResponseBox {
    let Ok(id) = id.parse::<u64>() else {
        return text(404, "not found");
    };
    match daemon.snapshot(Some(id), 0).find(id) {
        Some(view) => json(view),
        None => text(404, format!("There is no task {id}.")),
    }
}

/// The output of a task, read from disk as it is sent. `12?from=300` leaves out
/// the first 300 bytes, so a growing log need not be sent again.
fn log(daemon: &Daemon, path: &str) -> ResponseBox {
    let (id, from) = path.split_once("?from=").unwrap_or((path, "0"));
    let (Ok(id), Ok(from)) = (id.parse::<u64>(), from.parse::<u64>()) else {
        return text(404, "not found");
    };
    let opened = File::open(daemon.store.log_path(id)).and_then(|mut file| {
        let length = file.metadata()?.len().saturating_sub(from);
        file.seek(SeekFrom::Start(from))?;
        Ok((length, file))
    });
    let Ok((length, file)) = opened else {
        return text(404, format!("Task {id} has no output."));
    };
    let kind = Header::from_bytes("Content-Type", TEXT)
        .into_iter()
        .collect();
    // A running task's log grows, so send only what was there just now.
    Response::new(
        StatusCode(200),
        kind,
        file.take(length),
        usize::try_from(length).ok(),
        None,
    )
    .boxed()
}

fn settings(daemon: &Daemon) -> ResponseBox {
    match daemon.store.config() {
        Ok(config) => json(&config.settings()),
        Err(e) => text(500, format!("{e:#}")),
    }
}

fn answer(daemon: &Daemon, hosts: &[String; 2], request: &mut Request) -> ResponseBox {
    // Refusing other host names stops a website from reading the queue by
    // pointing its own domain at 127.0.0.1.
    if !header(request, "Host").is_some_and(|host| hosts.iter().any(|x| x == host)) {
        return text(403, "forbidden");
    }
    match (request.method(), request.url()) {
        (Method::Get, "/") => reply(200, "text/html; charset=utf-8", PAGE),
        (Method::Get, "/api/queue") => json(&daemon.snapshot(None, 30)),
        (Method::Get, "/api/finished") => json(&daemon.snapshot(None, usize::MAX).finished),
        (Method::Get, url) if url.starts_with("/api/task/") => {
            task(daemon, &url["/api/task/".len()..])
        }
        (Method::Get, url) if url.starts_with("/log/") => log(daemon, &url["/log/".len()..]),
        (Method::Get, "/api/settings") => settings(daemon),
        (Method::Post, "/api/settings") => change(daemon, hosts, request),
        (Method::Get, _) => text(404, "not found"),
        _ => text(403, "forbidden"),
    }
}

fn change(daemon: &Daemon, hosts: &[String; 2], request: &mut Request) -> ResponseBox {
    // Any website can make a browser send a request here. The browser says
    // which site it came from, and will not send JSON across sites unasked.
    let own_page = header(request, "Origin")
        .and_then(|origin| origin.strip_prefix("http://"))
        .is_some_and(|origin| hosts.iter().any(|x| x == origin));
    let is_json = header(request, "Content-Type") == Some("application/json");
    if !own_page || !is_json {
        return text(403, "forbidden");
    }
    let mut body = String::new();
    if let Err(e) = request.as_reader().take(4096).read_to_string(&mut body) {
        return text(400, e.to_string());
    }
    let Ok(change) = serde_json::from_str::<Change>(&body) else {
        return text(400, "expected a key and a value");
    };
    if !change.confirmed {
        match daemon.store.deletion_warning(&change.key, &change.value) {
            Ok(Some(warning)) => return text(409, warning),
            Ok(None) => {}
            Err(e) => return text(400, format!("{e:#}")),
        }
    }
    match daemon.store.set_config(&change.key, &change.value) {
        Ok(()) => settings(daemon),
        Err(e) => text(400, format!("{e:#}")),
    }
}
