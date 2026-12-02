use crate::config::Backend;
use serde::Deserialize;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Recent {
    pub ts: f64,
    pub endpoint: String,
    pub route: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub duration_ms: f64,
    pub status: u16,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Snapshot {
    pub started_at: f64,
    pub uptime_sec: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub requests: u64,
    pub errors: u64,
    pub in_flight: u64,
    pub latency_p50_ms: f64,
    pub latency_p95_ms: f64,
    pub recent: Vec<Recent>,
    pub buckets: Vec<Vec<i64>>,
}

pub fn fetch(backend: &Backend, timeout_ms: u64) -> Result<Snapshot, String> {
    let url = format!("{}/stats?seconds=300", backend.url.trim_end_matches('/'));
    let body = http_get(&url, &backend.api_key, timeout_ms)?;
    serde_json::from_str(&body).map_err(|e| format!("failed to parse /stats: {e}"))
}

fn http_get(url: &str, api_key: &str, timeout_ms: u64) -> Result<String, String> {
    let (host, port, path) = parse_http_url(url)?;
    let address = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("failed to parse address: {e}"))?
        .next()
        .ok_or_else(|| "address resolved to nothing".to_string())?;
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(timeout_ms))
        .map_err(|e| format!("connect failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(timeout_ms)));

    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAuthorization: Bearer {api_key}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("failed to send request: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .map_err(|e| format!("failed to read response: {e}"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("invalid response line: {status_line}"))?;

    let mut chunked = false;
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| format!("failed to read response headers: {e}"))?;
        if line == "\r\n" || line.is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
            chunked = true;
        } else if lower.starts_with("content-length:") {
            content_length = line
                .split(':')
                .nth(1)
                .and_then(|v| v.trim().parse().ok());
        }
    }

    let mut body = Vec::new();
    if chunked {
        loop {
            let mut size_line = String::new();
            reader
                .read_line(&mut size_line)
                .map_err(|e| format!("failed to read chunk: {e}"))?;
            let size = usize::from_str_radix(size_line.trim().split(';').next().unwrap_or("0"), 16)
                .map_err(|e| format!("invalid chunk size: {e}"))?;
            if size == 0 {
                break;
            }
            let mut chunk = vec![0u8; size];
            reader
                .read_exact(&mut chunk)
                .map_err(|e| format!("failed to read chunk data: {e}"))?;
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
    } else if let Some(length) = content_length {
        body.resize(length, 0);
        reader
            .read_exact(&mut body)
            .map_err(|e| format!("failed to read response body: {e}"))?;
    } else {
        reader
            .read_to_end(&mut body)
            .map_err(|e| format!("failed to read response body: {e}"))?;
    }

    if status != 200 {
        return Err(format!(
            "HTTP {status}: {}",
            String::from_utf8_lossy(&body).chars().take(120).collect::<String>()
        ));
    }
    String::from_utf8(body).map_err(|e| format!("response is not UTF-8: {e}"))
}

fn parse_http_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| "only http:// addresses are supported".to_string())?;
    let (host_port, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) => (
            host.to_string(),
            port.parse::<u16>()
                .map_err(|_| format!("invalid port: {port}"))?,
        ),
        None => (host_port.to_string(), 80),
    };
    if host.is_empty() {
        return Err("address is missing a host name".into());
    }
    Ok((host, port, path.to_string()))
}
