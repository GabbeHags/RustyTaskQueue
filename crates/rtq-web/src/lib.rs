//! The web page, served to this computer alone. It shows the queue and the task
//! logs, changes the settings and stops or restarts rtq; it cannot add, cancel
//! or reorder tasks.

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use tiny_http::{Header, Method, Request, Response, ResponseBox, Server, StatusCode};

use rtq_core::client;
use rtq_core::daemon::Daemon;
use rtq_core::events::Next;
use rtq_core::sched::View;
use rtq_core::variables::Variable;

const PAGE: &str = include_str!("index.html");
/// How often a quiet event stream is written to.
const STILL_HERE: Duration = Duration::from_secs(10);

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
            // Stays open, so it is answered apart from the rest.
            if *request.method() == Method::Get && request.url() == "/api/events" {
                events(&daemon, &hosts, request);
                continue;
            }
            let (mut response, then) = match (request.method(), request.url()) {
                (Method::Post, "/api/control") => control(&daemon, &hosts, &mut request),
                _ => (answer(&daemon, &hosts, &mut request), None),
            };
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
            if let Some(action) = then {
                // Lets the answer reach the page before this process ends.
                std::thread::sleep(Duration::from_millis(200));
                match action {
                    Action::Stop => daemon.shutdown(),
                    Action::Restart => daemon.restart(),
                }
            }
        }
    });
    Ok(port)
}

/// Sends the events to one page, as server-sent events, on a thread of its own.
fn events(daemon: &Daemon, hosts: &[String; 2], request: Request) {
    // Another site could not read them, but is not to hold connections either.
    let own_origin = header(&request, "Origin").is_none_or(|origin| {
        hosts
            .iter()
            .any(|host| origin.strip_prefix("http://") == Some(host))
    });
    if !own_host(hosts, &request) || !own_origin {
        let _ = request.respond(text(403, "forbidden"));
        return;
    }
    let events = daemon.subscribe(None);
    let mut page = request.into_writer();
    std::thread::spawn(move || {
        let mut send = |text: &str| {
            page.write_all(text.as_bytes())
                .and_then(|()| page.flush())
                .is_ok()
        };
        // Without a length: it ends when the connection does. A page that lost
        // it asks again after `retry` milliseconds.
        let mut open = send(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\n\
             X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\nretry: 2000\n\n",
        );
        while open {
            open = match events.next(STILL_HERE) {
                Next::Event(event) => serde_json::to_string(&event)
                    .is_ok_and(|json| send(&format!("data: {json}\n\n"))),
                // A comment, which also finds out that the page is gone.
                Next::Idle => send(":\n\n"),
                Next::Closed => false,
            };
        }
    });
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Stop,
    Restart,
}

#[derive(Deserialize)]
struct Control {
    action: Action,
    /// Set once the person has agreed to what happens to the tasks.
    #[serde(default)]
    confirmed: bool,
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
    #[derive(Serialize)]
    struct Detail<'a> {
        #[serde(flatten)]
        view: &'a View,
        env: Vec<(String, Option<String>)>,
        variables: Vec<Variable>,
        exit_text: Option<String>,
    }
    match daemon.snapshot(Some(id), 0).find(id) {
        Some(view) => json(&Detail {
            view,
            env: daemon.environment(id).unwrap_or_default(),
            variables: daemon.variables(id),
            exit_text: daemon.exit_text(id),
        }),
        None => text(404, format!("There is no task {id}.")),
    }
}

/// The tasks a task was resubmitted from and as.
fn resubmits(daemon: &Daemon, id: &str) -> ResponseBox {
    match id.parse::<u64>() {
        Ok(id) => json(&daemon.resubmits(id)),
        Err(_) => text(404, "not found"),
    }
}

/// What differs from the task it was resubmitted from; `null` if there is
/// nothing to compare with.
fn compare(daemon: &Daemon, id: &str) -> ResponseBox {
    match id.parse::<u64>() {
        Ok(id) => json(&daemon.compare(id)),
        Err(_) => text(404, "not found"),
    }
}

/// The script a task runs; `null` if its command names none.
fn script(daemon: &Daemon, id: &str) -> ResponseBox {
    match id.parse::<u64>() {
        Ok(id) => json(&daemon.script(id)),
        Err(_) => text(404, "not found"),
    }
}

/// How far a task has got through its scripts; `null` if it runs none.
fn graph(daemon: &Daemon, id: &str) -> ResponseBox {
    match id.parse::<u64>() {
        Ok(id) => json(&daemon.graph(id)),
        Err(_) => text(404, "not found"),
    }
}

/// The env file of a task; `null` if it was given none.
fn env_file(daemon: &Daemon, id: &str) -> ResponseBox {
    match id.parse::<u64>() {
        Ok(id) => json(&daemon.env_file(id)),
        Err(_) => text(404, "not found"),
    }
}

/// The refusal file a task was checked against; `null` if there was none.
fn refusal(daemon: &Daemon, id: &str) -> ResponseBox {
    match id.parse::<u64>() {
        Ok(id) => json(&daemon.refusal(id)),
        Err(_) => text(404, "not found"),
    }
}

/// The processes a task has started; `null` if none were recorded.
fn processes(daemon: &Daemon, id: &str) -> ResponseBox {
    match id.parse::<u64>() {
        Ok(id) => json(&daemon.processes(id)),
        Err(_) => text(404, "not found"),
    }
}

/// What a task used over time; `null` if it was not recorded.
fn usage(daemon: &Daemon, id: &str) -> ResponseBox {
    match id.parse::<u64>() {
        Ok(id) => json(&daemon.usage(id)),
        Err(_) => text(404, "not found"),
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

/// The queue as the page shows it. The version and the refresh time come with
/// every answer, so a page left open follows an update or a changed setting.
fn queue(daemon: &Daemon) -> ResponseBox {
    #[derive(Serialize)]
    struct Page<T> {
        #[serde(flatten)]
        queue: T,
        version: &'static str,
        refresh_secs: u64,
        restart_pending: Vec<&'static str>,
    }
    // Settings that cannot be read say nothing about a restart.
    let config = daemon.store.config().ok();
    json(&Page {
        queue: daemon.snapshot(None, 30),
        version: rtq_core::VERSION,
        restart_pending: config
            .as_ref()
            .map_or_else(Vec::new, |config| daemon.restart_pending(config)),
        refresh_secs: config.unwrap_or_default().page_refresh_secs(),
    })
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
    if !own_host(hosts, request) {
        return text(403, "forbidden");
    }
    match (request.method(), request.url()) {
        (Method::Get, "/") => reply(200, "text/html; charset=utf-8", PAGE),
        (Method::Get, "/api/queue") => queue(daemon),
        (Method::Get, "/api/finished") => json(&daemon.snapshot(None, usize::MAX).finished),
        (Method::Get, url) if url.starts_with("/api/task/") => {
            task(daemon, &url["/api/task/".len()..])
        }
        (Method::Get, url) if url.starts_with("/api/resubmits/") => {
            resubmits(daemon, &url["/api/resubmits/".len()..])
        }
        (Method::Get, url) if url.starts_with("/api/compare/") => {
            compare(daemon, &url["/api/compare/".len()..])
        }
        (Method::Get, url) if url.starts_with("/api/env-file/") => {
            env_file(daemon, &url["/api/env-file/".len()..])
        }
        (Method::Get, url) if url.starts_with("/api/script/") => {
            script(daemon, &url["/api/script/".len()..])
        }
        (Method::Get, url) if url.starts_with("/api/graph/") => {
            graph(daemon, &url["/api/graph/".len()..])
        }
        (Method::Get, url) if url.starts_with("/api/refusal/") => {
            refusal(daemon, &url["/api/refusal/".len()..])
        }
        (Method::Get, url) if url.starts_with("/api/processes/") => {
            processes(daemon, &url["/api/processes/".len()..])
        }
        (Method::Get, url) if url.starts_with("/api/usage/") => {
            usage(daemon, &url["/api/usage/".len()..])
        }
        (Method::Get, url) if url.starts_with("/log/") => log(daemon, &url["/log/".len()..]),
        (Method::Get, "/api/instance") => json(&serde_json::json!({ "pid": std::process::id() })),
        (Method::Get, "/api/settings") => settings(daemon),
        (Method::Post, "/api/settings") => change(daemon, hosts, request),
        (Method::Get, _) => text(404, "not found"),
        _ => text(403, "forbidden"),
    }
}

fn own_host(hosts: &[String; 2], request: &Request) -> bool {
    header(request, "Host").is_some_and(|host| hosts.iter().any(|x| x == host))
}

/// Whether a change asked for comes from the page itself.
///
/// Any website can make a browser send a request here. The browser says which
/// site it came from, and will not send JSON across sites unasked.
fn from_own_page(hosts: &[String; 2], request: &Request) -> bool {
    let own_host = |host: &str| hosts.iter().any(|x| x == host);
    header(request, "Host").is_some_and(own_host)
        && header(request, "Origin")
            .and_then(|origin| origin.strip_prefix("http://"))
            .is_some_and(own_host)
        && header(request, "Content-Type") == Some("application/json")
}

/// The JSON a request carries, if it has the expected shape.
fn read_body<T: serde::de::DeserializeOwned>(request: &mut Request) -> Option<T> {
    let mut body = String::new();
    request
        .as_reader()
        .take(4096)
        .read_to_string(&mut body)
        .ok()?;
    serde_json::from_str(&body).ok()
}

/// Stops or restarts rtq, after the answer has been sent.
fn control(
    daemon: &Daemon,
    hosts: &[String; 2],
    request: &mut Request,
) -> (ResponseBox, Option<Action>) {
    if !from_own_page(hosts, request) {
        return (text(403, "forbidden"), None);
    }
    let Some(control) = read_body::<Control>(request) else {
        return (text(400, "expected an action"), None);
    };
    if !control.confirmed {
        let queue = daemon.snapshot(None, 0);
        let warn = match control.action {
            Action::Stop => client::stop_warning,
            Action::Restart => client::restart_warning,
        };
        let lost = queue.lost_by_stopping();
        if let Some(warning) = warn(queue.running.len(), queue.waiting.len(), lost) {
            return (text(409, warning), None);
        }
    }
    // Where the page will be after a restart; 0 when any free port is taken.
    let port = daemon.store.config().map_or(0, |config| config.web_port);
    let answer = json(&serde_json::json!({ "pid": std::process::id(), "port": port }));
    (answer, Some(control.action))
}
fn change(daemon: &Daemon, hosts: &[String; 2], request: &mut Request) -> ResponseBox {
    if !from_own_page(hosts, request) {
        return text(403, "forbidden");
    }
    let Some(change) = read_body::<Change>(request) else {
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
        Ok(()) => {
            daemon.notice();
            settings(daemon)
        }
        Err(e) => text(400, format!("{e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use rtq_core::model::State;

    use super::PAGE;

    /// A state without a color would leave its card with no left edge.
    #[test]
    fn every_state_has_a_color() {
        for state in [
            State::Queued,
            State::Running,
            State::Succeeded,
            State::Failed,
            State::Cancelled,
            State::Interrupted,
        ] {
            let class = format!(".{}", state.label());
            assert!(
                PAGE.lines().any(|line| {
                    line.split_once('{').is_some_and(|(selectors, rules)| {
                        selectors.split(',').any(|x| x.trim() == class)
                            && rules.contains("--state:")
                    })
                }),
                "no color for {class}"
            );
        }
    }
}
