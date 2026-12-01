//! Minimal std-only HTTP `GET /health` client for local model servers (`neywa` / Nativ).

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

const TIMEOUT: Duration = Duration::from_secs(1);
const MAX_RESPONSE_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ServerHealth {
    pub base_url: String,
    pub loaded_model: Option<String>,
    pub effective_context_limit: Option<u64>,
}

/// Queries `GET <base_url>/health` over plain HTTP; returns `None` if non-HTTP, unreachable,
/// non-200, or not JSON.
pub fn fetch_health(base_url: &str) -> Option<ServerHealth> {
    let rest = base_url.strip_prefix("http://")?;
    let (authority, raw_path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = parse_authority(authority)?;
    let address = (host, port).to_socket_addrs().ok()?.next()?;

    let mut stream = TcpStream::connect_timeout(&address, TIMEOUT).ok()?;
    let _ = stream.set_read_timeout(Some(TIMEOUT));
    let _ = stream.set_write_timeout(Some(TIMEOUT));

    let prefix = raw_path.trim_end_matches('/');
    let path = if prefix.is_empty() {
        "/health".to_owned()
    } else {
        format!("/{prefix}/health")
    };
    // shortcut: HTTP/1.0 avoids chunked transfer encoding; switch to HTTP/1.1 if a server requires it.
    let request = format!("GET {path} HTTP/1.0\r\nHost: {authority}\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;

    let mut response = Vec::new();
    stream
        .take(MAX_RESPONSE_BYTES)
        .read_to_end(&mut response)
        .ok()?;
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")?;
    let status_line = std::str::from_utf8(&response[..split])
        .ok()?
        .lines()
        .next()?;
    if status_line.split_whitespace().nth(1) != Some("200") {
        return None;
    }

    let value: Value = serde_json::from_slice(&response[split + 4..]).ok()?;
    value.is_object().then(|| ServerHealth {
        base_url: base_url.to_owned(),
        loaded_model: value["loaded_model"].as_str().map(str::to_owned),
        effective_context_limit: value["effective_context_limit"].as_u64(),
    })
}

fn parse_authority(authority: &str) -> Option<(&str, u16)> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let (host, tail) = after_open.split_once(']')?;
        let port = if tail.is_empty() {
            80
        } else {
            tail.strip_prefix(':')?.parse().ok()?
        };
        return (!host.is_empty()).then_some((host, port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => Some((host, port.parse().ok()?)),
        None if !authority.is_empty() => Some((authority, 80)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    #[test]
    fn parses_health_json_and_ignores_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0u8; 512]);
            let _ = stream.write_all(
                b"HTTP/1.0 200 OK\r\n\r\n{\"loaded_model\":\"qwen3\",\"effective_context_limit\":262144}",
            );
        });
        let health = fetch_health(&format!("http://{address}")).expect("health");
        assert_eq!(health.loaded_model.as_deref(), Some("qwen3"));
        assert_eq!(health.effective_context_limit, Some(262_144));
        assert!(fetch_health("https://127.0.0.1:1").is_none());
    }
}
