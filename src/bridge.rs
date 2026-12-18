/// Local HTTP bridge that browser extensions can talk to.
/// Listens on 127.0.0.1:16800 and provides /ping and /download endpoints.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

/// Request from browser extension to start a download.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct DownloadRequest {
    pub url: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub cookies: String,
    #[serde(default)]
    pub referrer: String,
    #[serde(default)]
    pub is_video: bool,
}

/// Response sent back to the browser extension.
#[derive(Clone, Debug, serde::Serialize)]
pub struct DownloadResponse {
    pub status: String,
}

/// Start the HTTP bridge on 127.0.0.1:16800.
/// Received download requests are pushed into `queue`.
/// Returns the address the bridge is listening on.
/// Start the HTTP bridge on 127.0.0.1:16800.
///
/// Returns the address the bridge listens on. When another copy of SwiftChunk
/// already holds the port, that copy serves the browser, so this copy does
/// not listen and the address stays the same.
pub fn start_bridge(queue: Arc<Mutex<Vec<DownloadRequest>>>) -> std::net::SocketAddr {
    let address: std::net::SocketAddr = "127.0.0.1:16800".parse().expect("valid bridge address");
    start_bridge_on(queue, address)
}

/// Start the bridge on a given address. Used by the tests so two bridges can
/// run on the same machine without fighting over the port.
pub fn start_bridge_on(
    queue: Arc<Mutex<Vec<DownloadRequest>>>,
    address: std::net::SocketAddr,
) -> std::net::SocketAddr {
    let listener = match TcpListener::bind(address) {
        Ok(listener) => listener,
        Err(err) => {
            // Port already in use - the other copy of SwiftChunk is running.
            eprintln!(
                "SwiftChunk: port 16800 is already in use ({err}). The other copy serves the browser."
            );
            return address;
        }
    };

    let queue_clone = queue.clone();
    thread::spawn(move || {
        for stream_in in listener.incoming() {
            let Ok(mut stream) = stream_in else { continue };
            let queue = Arc::clone(&queue_clone);
            thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                // Read until the header and the full body arrive. A POST body
                // can be split over several TCP packets (long cookie strings).
                let mut raw: Vec<u8> = Vec::new();
                let mut buf = [0u8; 8192];
                let mut content_length: Option<usize> = None;
                let mut header_end: Option<usize> = None;
                loop {
                    let n = match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    raw.extend_from_slice(&buf[..n]);
                    if raw.len() > 2 * 1024 * 1024 {
                        break;
                    }
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let text = String::from_utf8_lossy(&raw[..pos]);
                            content_length = text.lines().find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                if name.trim().eq_ignore_ascii_case("content-length") {
                                    value.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            });
                        }
                    }
                    if let Some(end) = header_end {
                        let needed = content_length.unwrap_or(0);
                        if raw.len() >= end + needed {
                            break;
                        }
                    }
                }
                if raw.is_empty() {
                    return;
                }
                let text = String::from_utf8_lossy(&raw).into_owned();
                // Parse: "GET /ping HTTP/1.1" or "POST /download\r\n...\r\n..."
                let first_line = text.lines().next().unwrap_or("");
                let method = first_line.split_whitespace().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("");

                let cors = "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: POST, GET, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\n";

                if method == "OPTIONS" || method == "GET" && path == "/ping" {
                    let body = r#"{"status":"ok","app":"SwiftChunk"}"#;
                    let len = body.len();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\n{cors}Content-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}"
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    return;
                }

                if method == "POST" && path == "/download" {
                    // Find body after headers "\r\n\r\n"
                    let header_end = text.find("\r\n\r\n");
                    let body = if let Some(pos) = header_end {
                        text[pos + 4..].to_string()
                    } else {
                        String::new()
                    };

                    // Deserialize JSON body
                    let req = match serde_json::from_str::<DownloadRequest>(&body) {
                        Ok(r) => r,
                        Err(_) => {
                            let body = r#"{"error":"invalid json"}"#;
                            let len = body.len();
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\n{cors}Content-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}"
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            return;
                        }
                    };

                    // Push into queue for the downloader to pick up.
                    // A poisoned lock can only happen after a panic
                    // elsewhere, so take it back and keep serving.
                    let mut queued = queue
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    queued.push(req.clone());

                    let body = serde_json::to_string(&DownloadResponse { status: "received".to_string() }).expect("JSON serialization should succeed");
                    let len = body.len();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\n{cors}Content-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}"
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    return;
                }

                // 404 / 405
                let body = r#"{"error":"not found"}"#;
                let len = body.len();
                let resp = format!(
                    "HTTP/1.1 404 Not Found\r\n{cors}Content-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}"
                );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });

    address
}


