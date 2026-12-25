//! The view-only web page, served to this computer alone.

use std::net::Ipv4Addr;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use tiny_http::{Header, Method, Response, Server};

use crate::daemon::Daemon;

const PAGE: &str = include_str!("web/index.html");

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
        for request in server.incoming_requests() {
            // Refusing other host names stops a website from reading the queue
            // by pointing its own domain at 127.0.0.1.
            let local = request
                .headers()
                .iter()
                .any(|h| h.field.equiv("Host") && hosts.iter().any(|x| h.value.as_str() == x));
            let (status, kind, body) = if !local || *request.method() != Method::Get {
                (403, "text/plain", "forbidden".to_string())
            } else {
                match request.url() {
                    "/" => (200, "text/html; charset=utf-8", PAGE.to_string()),
                    "/api/queue" => match serde_json::to_string(&daemon.snapshot(None, 30)) {
                        Ok(json) => (200, "application/json", json),
                        Err(e) => (500, "text/plain", e.to_string()),
                    },
                    _ => (404, "text/plain", "not found".to_string()),
                }
            };
            let mut response = Response::from_string(body).with_status_code(status);
            for (name, value) in [("Content-Type", kind), ("Cache-Control", "no-store")] {
                if let Ok(header) = Header::from_bytes(name, value) {
                    response.add_header(header);
                }
            }
            let _ = request.respond(response);
        }
    });
    Ok(port)
}
