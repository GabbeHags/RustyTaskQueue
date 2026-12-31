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

use rtq_core::Query;
use rtq_core::daemon::Daemon;
use rtq_core::events::Next;
use rtq_core::journal::Cursor as LogCursor;
use rtq_core::model::Stopping;
use rtq_core::processes::Ask;
use rtq_core::sched::View;
use rtq_core::store::Setting;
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
            // Before the answer, so that the page finds it done when it asks.
            let answering = then.map(|action| {
                let then = match action {
                    Action::Stop => Stopping::Stop,
                    Action::Restart => Stopping::Restart,
                };
                daemon.stop(then, false, false)
            });
            let _ = request.respond(response);
            if let Some(answering) = answering {
                // Lets the answer reach the page before this process ends.
                std::thread::sleep(Duration::from_millis(200));
                drop(answering);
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
}

#[derive(Deserialize)]
struct Search {
    query: String,
    /// Read `query` as a regular expression.
    #[serde(default)]
    regex: bool,
}

/// The most tasks a search on the page shows.
const SEARCH_SHOWN: usize = 50;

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
    }
    match daemon.snapshot(&[id], 0).find(id) {
        Some(view) => json(&Detail {
            view,
            env: daemon.environment(id).unwrap_or_default(),
            variables: daemon.variables(id),
        }),
        None => text(404, format!("{}.", daemon.no_task(id))),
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
        Ok(id) => json(&daemon.script_run(id)),
        Err(_) => text(404, "not found"),
    }
}

/// The scripts of a line of commands joined with `&&`; `null` for other tasks.
fn chain(daemon: &Daemon, id: &str) -> ResponseBox {
    match id.parse::<u64>() {
        Ok(id) => json(&daemon.chain_script(id)),
        Err(_) => text(404, "not found"),
    }
}

/// The script a task's estimator ran; `null` if its line named none.
fn estimator_script(daemon: &Daemon, id: &str) -> ResponseBox {
    match id.parse::<u64>() {
        Ok(id) => json(&daemon.estimator_script(id)),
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

/// The processes a task has started; `null` if none were recorded. With
/// `?show=` only the parts that the page shows.
fn processes(daemon: &Daemon, path: &str) -> ResponseBox {
    let (id, query) = match path.split_once('?') {
        Some((id, query)) => (id, Some(query)),
        None => (path, None),
    };
    let Ok(id) = id.parse::<u64>() else {
        return text(404, "not found");
    };
    match query.and_then(|q| q.strip_prefix("show=")) {
        Some(show) => json(&daemon.process_view(id, &asked(show))),
        None => json(&daemon.processes(id)),
    }
}

/// Reads `r.0,12.200`: from each process, or from the top for `r`, how many
/// of those it started come before the ones wanted. What makes no sense is
/// passed over.
fn asked(show: &str) -> Vec<Ask> {
    show.split(',')
        .filter_map(|part| {
            let (under, from) = part.split_once('.')?;
            let under = match under {
                "r" => None,
                at => Some(at.parse().ok()?),
            };
            let from = from.parse().ok()?;
            Some(Ask { under, from })
        })
        .collect()
}

/// What a task used over time; `null` if it was not recorded.
fn usage(daemon: &Daemon, id: &str) -> ResponseBox {
    match id.parse::<u64>() {
        Ok(id) => json(&daemon.usage(id)),
        Err(_) => text(404, "not found"),
    }
}

/// The output of a task, read from disk as it is sent. `12?from=300` leaves out
/// the first 300 bytes, so a growing log need not be sent again. With `&end=1`,
/// as the task's page asks, no more than the end that `web_log_mb` allows is
/// sent, and headers say where it starts and what the limit is.
fn log(daemon: &Daemon, path: &str) -> ResponseBox {
    let (id, query) = path.split_once('?').unwrap_or((path, "from=0"));
    let (query, end) = match query.strip_suffix("&end=1") {
        Some(query) => (query, true),
        None => (query, false),
    };
    let from = query.strip_prefix("from=").map(str::parse::<u64>);
    let (Ok(id), Some(Ok(from))) = (id.parse::<u64>(), from) else {
        return text(404, "not found");
    };
    let limit = end.then(|| daemon.settings().0.page_log_bytes()).flatten();
    let opened = File::open(daemon.store.log_path(id)).and_then(|mut file| {
        let total = file.metadata()?.len();
        let start = match limit {
            Some(limit) => end_start(&mut file, total, from, limit)?,
            None => from,
        };
        file.seek(SeekFrom::Start(start))?;
        Ok((start, total.saturating_sub(start), file))
    });
    let Ok((start, length, file)) = opened else {
        return text(404, format!("Task {id} has no output."));
    };
    let mut headers = vec![("Content-Type", TEXT.to_string())];
    if end {
        headers.push(("X-Log-Start", start.to_string()));
        headers.push(("X-Log-Limit", limit.unwrap_or(0).to_string()));
    }
    let headers = headers
        .into_iter()
        .filter_map(|(name, value)| Header::from_bytes(name, value).ok())
        .collect();
    // A running task's log grows, so send only what was there just now.
    Response::new(
        StatusCode(200),
        headers,
        file.take(length),
        usize::try_from(length).ok(),
        None,
    )
    .boxed()
}

/// How far past the limit's edge a line break is looked for.
const LINE_SEARCH: u64 = 64 * 1024;

/// Where to start reading a log of `total` bytes, of which the reader has the
/// first `from`, so that at most `limit` bytes are read. Where bytes are left
/// out it starts at a new line, or for a very long line at least not inside a
/// character.
fn end_start(
    log: &mut (impl Read + Seek),
    total: u64,
    from: u64,
    limit: u64,
) -> std::io::Result<u64> {
    if total.saturating_sub(from) <= limit {
        return Ok(from);
    }
    let edge = total - limit;
    // From the byte before the edge, which tells whether a line starts there.
    log.seek(SeekFrom::Start(edge.saturating_sub(1)))?;
    let mut near = Vec::new();
    log.take(limit.min(LINE_SEARCH) + 1)
        .read_to_end(&mut near)?;
    if let Some(at) = near.iter().position(|&byte| byte == b'\n') {
        let start = edge + at as u64;
        // A break that ends the log would leave nothing to show.
        if start < total {
            return Ok(start);
        }
    }
    // The bytes that continue a UTF-8 character, of which there are at most 3.
    let inside = near.iter().skip(1).take(3);
    Ok(edge + inside.take_while(|&&byte| byte & 0xC0 == 0x80).count() as u64)
}

/// How much of rtq's own log one answer holds.
const LOG_PIECE: u64 = 256 * 1024;

/// rtq's own log: its end, with `?file=2&offset=300` what follows that place,
/// or with `?before_file=2&before_offset=300` what comes before it. With it,
/// where the logs are.
fn rtq_log(daemon: &Daemon, query: &str) -> ResponseBox {
    let number = |name: &str| {
        let mut pairs = query.split(['?', '&']).filter_map(|p| p.split_once('='));
        pairs.find(|(key, _)| *key == name)?.1.parse::<u64>().ok()
    };
    let place = |file: &str, offset: &str| {
        number(file)
            .zip(number(offset))
            .map(|(file, offset)| LogCursor { file, offset })
    };
    let read = match place("before_file", "before_offset") {
        Some(before) => daemon.read_log_before(before, LOG_PIECE),
        None => daemon.read_log(place("file", "offset"), LOG_PIECE),
    };
    #[derive(Serialize)]
    struct Answer {
        #[serde(flatten)]
        chunk: rtq_core::journal::Chunk,
        dir: String,
    }
    match read {
        Ok(chunk) => json(&Answer {
            chunk,
            dir: daemon.log_dir().display().to_string(),
        }),
        Err(e) => text(500, format!("cannot read the log: {e}")),
    }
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
        config_error: Option<String>,
    }
    let (config, config_error) = daemon.settings();
    json(&Page {
        queue: daemon.snapshot(&[], 30),
        version: rtq_core::VERSION,
        restart_pending: daemon.restart_pending(&config),
        refresh_secs: config.page_refresh_secs(),
        config_error,
    })
}

/// The tasks that match what is typed in the search box. Asked for with a body,
/// which keeps the words out of addresses.
fn search(daemon: &Daemon, hosts: &[String; 2], request: &mut Request) -> ResponseBox {
    if !from_own_page(hosts, request) {
        return text(403, "forbidden");
    }
    let Some(search) = read_body::<Search>(request) else {
        return text(400, "expected a query");
    };
    let query = match Query::new(&search.query, search.regex) {
        Ok(query) => query,
        // The page shows it in place of the results.
        Err(error) => return text(422, &error),
    };
    let (tasks, total) = daemon.search(&query, SEARCH_SHOWN);
    json(&serde_json::json!({ "tasks": tasks, "total": total }))
}

fn settings(daemon: &Daemon) -> ResponseBox {
    /// A setting and where on this computer it acts.
    #[derive(Serialize)]
    struct Shown {
        #[serde(flatten)]
        setting: Setting,
        paths: Vec<String>,
    }
    let shown: Vec<Shown> = daemon
        .settings()
        .0
        .settings()
        .into_iter()
        .map(|setting| Shown {
            paths: daemon
                .store
                .setting_paths(setting.key)
                .iter()
                .map(|path| path.display().to_string())
                .collect(),
            setting,
        })
        .collect();
    json(&shown)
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
        (Method::Get, "/api/finished") => json(&daemon.snapshot(&[], usize::MAX).finished),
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
        (Method::Get, url) if url.starts_with("/api/chain/") => {
            chain(daemon, &url["/api/chain/".len()..])
        }
        (Method::Get, url) if url.starts_with("/api/estimator-script/") => {
            estimator_script(daemon, &url["/api/estimator-script/".len()..])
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
        (Method::Get, url) if url == "/api/rtq-log" || url.starts_with("/api/rtq-log?") => {
            rtq_log(daemon, &url["/api/rtq-log".len()..])
        }
        (Method::Get, url) if url.starts_with("/log/") => log(daemon, &url["/log/".len()..]),
        (Method::Get, "/api/instance") => json(&serde_json::json!({ "pid": std::process::id() })),
        (Method::Get, "/api/settings") => settings(daemon),
        (Method::Post, "/api/settings") => change(daemon, hosts, request),
        (Method::Post, "/api/search") => search(daemon, hosts, request),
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
    let (config, error) = daemon.settings();
    // The rtq that would take over could not start.
    if let (Action::Restart, Some(error)) = (&control.action, error) {
        return (text(400, error), None);
    }
    // Where the page will be after a restart; 0 when any free port is taken.
    let port = config.web_port;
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

    use rtq_core::processes::Ask;

    use super::{PAGE, asked};

    #[test]
    fn the_parts_of_a_process_tree_are_read_from_the_address() {
        let ask = |under, from| Ask { under, from };
        assert_eq!(
            asked("r.0,12.200,x.1,3,4.y,"),
            [ask(None, 0), ask(Some(12), 200)]
        );
    }

    #[test]
    fn the_page_links_to_the_repository() {
        let link = format!("href=\"{}\"", env!("CARGO_PKG_REPOSITORY"));
        assert!(PAGE.contains(&link), "no {link}");
    }

    /// The graph says how far a task has got, so it is high up and never closed.
    #[test]
    fn the_script_graph_is_an_open_section_below_the_resource_use() {
        let at = |part: &str| PAGE.find(part).unwrap_or_else(|| panic!("no {part}"));
        let graph = at("<section id=\"task-graph\"");
        assert!(at("<section id=\"task-usage\"") < graph);
        assert!(graph < at("<details id=\"task-variables\""));
    }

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

#[cfg(test)]
mod properties {
    use std::io::Cursor;

    use proptest::prelude::*;

    use super::{LINE_SEARCH, end_start};

    /// Log output as a task writes it, piece by piece: short lines, lines with
    /// no end yet and characters of several bytes.
    fn pieces() -> impl Strategy<Value = Vec<String>> {
        prop::collection::vec("([a-zé€😀 ]{0,12}\n?){0,8}", 1..12)
    }

    proptest! {
        /// Reads a growing log as the task's page does.
        #[test]
        fn following_a_log_keeps_its_end(pieces in pieces(), limit in 1u64..200) {
            let mut log = String::new();
            let mut read = 0;
            for piece in pieces {
                log.push_str(&piece);
                let total = log.len() as u64;
                let start = end_start(&mut Cursor::new(log.as_bytes()), total, read, limit).unwrap();
                prop_assert!(start >= read && start <= total);
                prop_assert!(total - start <= limit);
                // Nothing is left out unless there is more than the limit allows.
                if total - read <= limit {
                    prop_assert_eq!(start, read);
                } else {
                    // At most a part of one character short of the limit, unless
                    // it starts at the next line.
                    let at = start as usize;
                    let edge = (total - limit) as usize;
                    prop_assert!(log.is_char_boundary(at));
                    if log.as_bytes()[at - 1] != b'\n' {
                        prop_assert!(at - edge < 4);
                    }
                    // A line that starts within the limit is where it starts.
                    if let Some(found) = log.as_bytes()[edge - 1..log.len() - 1]
                        .iter()
                        .position(|&byte| byte == b'\n')
                    {
                        prop_assert_eq!(at, edge + found);
                    }
                }
                read = total;
            }
        }

        #[test]
        fn a_line_longer_than_the_search_still_fits_the_limit(extra in 1u64..100) {
            let limit = LINE_SEARCH + 10;
            let log = vec![b'x'; (limit + extra) as usize];
            let start = end_start(&mut Cursor::new(&log), log.len() as u64, 0, limit).unwrap();
            prop_assert_eq!(start, extra);
        }
    }
}
