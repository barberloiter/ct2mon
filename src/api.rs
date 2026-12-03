use crate::config::Backend;
use crate::metrics::looks_like_prometheus;
use serde::Deserialize;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(feature = "tls")]
use std::sync::OnceLock;

#[cfg(feature = "tls")]
use rustls::ClientConfig;
#[cfg(feature = "tls")]
use rustls::pki_types::ServerName;

/// Statistics reported by a ct2 translation backend (`GET /stats`).
#[derive(Deserialize, Clone, Debug, Default)]
pub struct Recent {
    pub ts: f64,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub route: String,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub duration_ms: f64,
    #[serde(default)]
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
    /// Requests waiting in a server queue, when the backend publishes one.
    #[serde(default)]
    pub queued: Option<u64>,
    /// Model the backend is serving, from `/v1/models`.
    #[serde(default)]
    pub model: Option<String>,
    pub latency_p50_ms: f64,
    pub latency_p95_ms: f64,
    #[serde(default)]
    pub recent: Vec<Recent>,
    #[serde(default)]
    pub buckets: Vec<Vec<i64>>,
}

impl Snapshot {
    pub fn has_buckets(&self) -> bool {
        self.buckets.iter().any(|bucket| bucket.len() >= 3)
    }
}

pub struct Response {
    pub status: u16,
    pub body: String,
}

pub(crate) enum Stream {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Tls(rustls::StreamOwned<rustls::ClientConnection, TcpStream>),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(inner) => inner.read(buf),
            #[cfg(feature = "tls")]
            Stream::Tls(inner) => inner.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(inner) => inner.write(buf),
            #[cfg(feature = "tls")]
            Stream::Tls(inner) => inner.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Plain(inner) => inner.flush(),
            #[cfg(feature = "tls")]
            Stream::Tls(inner) => inner.flush(),
        }
    }
}

/// Buffered socket. Reads are ours, not a throwaway `BufReader`, so bytes the
/// server pipelined after a response survive until the next request. Losing
/// them would break a one-second poll against keep-alive servers such as
/// llama.cpp, which is why rates previously never appeared.
struct Buffered {
    inner: Stream,
    buffer: Vec<u8>,
    position: usize,
}

impl Buffered {
    fn new(inner: Stream) -> Self {
        Self {
            inner,
            buffer: Vec::new(),
            position: 0,
        }
    }

    fn fill(&mut self) -> Result<usize, String> {
        if self.position >= self.buffer.len() {
            self.buffer.clear();
            self.position = 0;
        }
        if self.position >= self.buffer.len() {
            self.buffer.resize(16_384, 0);
            let read = self
                .inner
                .read(&mut self.buffer)
                .map_err(|e| format!("failed to read response: {e}"))?;
            self.buffer.truncate(read);
            if read == 0 {
                return Err("server closed the connection".to_string());
            }
        }
        Ok(self.buffer.len() - self.position)
    }

    fn read_line(&mut self) -> Result<String, String> {
        let mut line = Vec::new();
        loop {
            if self.position >= self.buffer.len() {
                let read = self.fill()?;
                if read == 0 {
                    break;
                }
            }
            let byte = self.buffer[self.position];
            self.position += 1;
            if byte == b'\n' {
                break;
            }
            line.push(byte);
            if line.len() > 65_536 {
                return Err("response header line is too long".to_string());
            }
        }
        Ok(String::from_utf8_lossy(&line).to_string())
    }

    fn read_exact(&mut self, count: usize) -> Result<Vec<u8>, String> {
        let mut data = vec![0u8; count];
        let mut filled = 0;
        while filled < count {
            if self.position >= self.buffer.len() {
                let read = self.fill()?;
                if read == 0 {
                    return Err("connection closed inside the response body".to_string());
                }
            }
            let take = (count - filled).min(self.buffer.len() - self.position);
            data[filled..filled + take]
                .copy_from_slice(&self.buffer[self.position..self.position + take]);
            self.position += take;
            filled += take;
        }
        Ok(data)
    }

    fn read_to_end(&mut self) -> Result<Vec<u8>, String> {
        let mut body = self.buffer[self.position..].to_vec();
        self.position = self.buffer.len();
        loop {
            match self.fill() {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    body.extend_from_slice(&self.buffer[self.position..]);
                    self.position = self.buffer.len();
                }
            }
        }
        Ok(body)
    }
}

/// A reusable HTTP/1.1 connection to one backend.
pub struct Connection {
    host: String,
    port: u16,
    tls: bool,
    stream: Option<Buffered>,
}

impl Connection {
    pub fn new(url: &str) -> Result<Self, String> {
        let (host, port, _) = parse_http_url(url)?;
        Ok(Self {
            host,
            port,
            tls: url.starts_with("https://"),
            stream: None,
        })
    }

    pub fn get(&mut self, path: &str, api_key: &str, timeout_ms: u64) -> Result<Response, String> {
        self.request("GET", path, None, api_key, timeout_ms)
    }

    /// Send a JSON body; used by the active speed probe.
    pub fn post(
        &mut self,
        path: &str,
        json: &str,
        api_key: &str,
        timeout_ms: u64,
    ) -> Result<Response, String> {
        self.request("POST", path, Some(json), api_key, timeout_ms)
    }

    /// Reconnect on failure and retry once, so a server that closes idle
    /// keep-alive sockets does not show a failed poll every other second.
    fn request(
        &mut self,
        method: &str,
        path: &str,
        json: Option<&str>,
        api_key: &str,
        timeout_ms: u64,
    ) -> Result<Response, String> {
        match self.try_request(method, path, json, api_key, timeout_ms) {
            Ok(response) => Ok(response),
            Err(first) => {
                self.stream = None;
                self.try_request(method, path, json, api_key, timeout_ms)
                    .map_err(|second| format!("{first}; retry: {second}"))
            }
        }
    }

    fn try_request(
        &mut self,
        method: &str,
        path: &str,
        json: Option<&str>,
        api_key: &str,
        timeout_ms: u64,
    ) -> Result<Response, String> {
        if self.stream.is_none() {
            self.stream = Some(Buffered::new(connect(
                &self.host,
                self.port,
                self.tls,
                timeout_ms,
            )?));
        }
        let stream = self.stream.as_mut().unwrap();
        let _ = set_timeouts(&mut stream.inner, timeout_ms);

        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}:{}\r\nAccept: */*\r\nConnection: keep-alive\r\n",
            self.host, self.port
        );
        if !api_key.is_empty() {
            request.push_str(&format!("Authorization: Bearer {api_key}\r\n"));
        }
        if let Some(body) = json {
            request.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            ));
        }
        request.push_str("\r\n");

        stream
            .inner
            .write_all(request.as_bytes())
            .map_err(|e| format!("failed to send request: {e}"))?;
        if let Some(body) = json {
            stream
                .inner
                .write_all(body.as_bytes())
                .map_err(|e| format!("failed to send request body: {e}"))?;
        }
        stream
            .inner
            .flush()
            .map_err(|e| format!("failed to send request: {e}"))?;

        let status_line = stream.read_line()?;
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| format!("invalid response line: {status_line}"))?;

        let mut chunked = false;
        let mut content_length: Option<usize> = None;
        let mut close = false;
        loop {
            let line = stream.read_line()?;
            if line.trim().is_empty() {
                break;
            }
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
                chunked = true;
            } else if lower.starts_with("content-length:") {
                content_length = line
                    .split(':')
                    .nth(1)
                    .and_then(|value| value.trim().parse().ok());
            } else if lower.starts_with("connection:") && lower.contains("close") {
                close = true;
            }
        }

        let body = if chunked {
            let mut data = Vec::new();
            loop {
                let size_line = stream.read_line()?;
                let size = usize::from_str_radix(
                    size_line.trim().split(';').next().unwrap_or("0"),
                    16,
                )
                .map_err(|e| format!("invalid chunk size: {e}"))?;
                if size == 0 {
                    break;
                }
                data.extend_from_slice(&stream.read_exact(size)?);
                let _ = stream.read_exact(2);
            }
            data
        } else if let Some(length) = content_length {
            stream.read_exact(length)?
        } else {
            close = true;
            stream.read_to_end()?
        };

        if close {
            self.stream = None;
        }

        Ok(Response {
            status,
            body: String::from_utf8_lossy(&body).to_string(),
        })
    }
}

pub(crate) fn connect(host: &str, port: u16, tls: bool, timeout_ms: u64) -> Result<Stream, String> {
    let address = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("failed to parse address: {e}"))?
        .next()
        .ok_or_else(|| "address resolved to nothing".to_string())?;
    let socket = TcpStream::connect_timeout(&address, Duration::from_millis(timeout_ms))
        .map_err(|e| format!("connect failed: {e}"))?;
    if !tls {
        return Ok(Stream::Plain(socket));
    }
    #[cfg(feature = "tls")]
    {
        let name = ServerName::try_from(host.to_string())
            .map_err(|e| format!("invalid TLS host {host}: {e}"))?;
        let client = rustls::ClientConnection::new(tls_config(), name)
            .map_err(|e| format!("TLS setup failed: {e}"))?;
        Ok(Stream::Tls(rustls::StreamOwned::new(client, socket)))
    }
    #[cfg(not(feature = "tls"))]
    {
        let _ = socket;
        Err("built without TLS support; use an http:// address".to_string())
    }
}

#[cfg(feature = "tls")]
fn tls_config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore::from_iter(
                webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
            );
            let mut config = ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            config.alpn_protocols = vec!["http/1.1".as_bytes().to_vec()];
            Arc::new(config)
        })
        .clone()
}

pub(crate) fn set_timeouts(stream: &mut Stream, timeout_ms: u64) -> std::io::Result<()> {
    let timeout = Some(Duration::from_millis(timeout_ms));
    match stream {
        Stream::Plain(socket) => {
            socket.set_read_timeout(timeout)?;
            socket.set_write_timeout(timeout)?;
        }
        #[cfg(feature = "tls")]
        Stream::Tls(inner) => {
            inner.get_mut().set_read_timeout(timeout)?;
            inner.get_mut().set_write_timeout(timeout)?;
        }
    }
    Ok(())
}

/// `GET /stats` of a ct2 translation backend.
pub fn fetch_stats(
    connection: &mut Connection,
    backend: &Backend,
    timeout_ms: u64,
) -> Result<Snapshot, String> {
    let response = connection.get("/stats?seconds=300", &backend.api_key, timeout_ms)?;
    if response.status == 404 {
        return Err("no /stats endpoint".to_string());
    }
    if response.status != 200 {
        return Err(format!(
            "HTTP {}: {}",
            response.status,
            truncate(&response.body, 120)
        ));
    }
    serde_json::from_str(&response.body).map_err(|e| format!("failed to parse /stats: {e}"))
}

/// `GET /metrics` of a Prometheus-capable inference server. `Ok(None)` means the
/// server answered but does not expose Prometheus metrics.
pub fn fetch_metrics(
    connection: &mut Connection,
    backend: &Backend,
    timeout_ms: u64,
) -> Result<Option<String>, String> {
    let response = connection.get("/metrics", &backend.api_key, timeout_ms)?;
    if response.status == 404 {
        return Ok(None);
    }
    if response.status == 401 || response.status == 403 {
        return Err(format!(
            "metrics rejected with HTTP {} (check the API key)",
            response.status
        ));
    }
    if response.status != 200 {
        return Err(format!("metrics returned HTTP {}", response.status));
    }
    if looks_like_prometheus(&response.body) {
        Ok(Some(response.body))
    } else {
        Ok(None)
    }
}

/// Model ids reported by `GET /v1/models`.
pub fn list_models(connection: &mut Connection, backend: &Backend, timeout_ms: u64) -> Vec<String> {
    #[derive(Deserialize)]
    struct Model {
        id: String,
    }
    #[derive(Deserialize)]
    struct List {
        #[serde(default)]
        data: Vec<Model>,
    }
    match connection.get("/v1/models", &backend.api_key, timeout_ms) {
        Ok(response) if response.status == 200 => serde_json::from_str::<List>(&response.body)
            .map(|list| list.data.into_iter().map(|model| model.id).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// True when the backend answers `/stats` and `/metrics`, in that order.
/// Used once per backend to decide where token usage should come from.
pub fn endpoint_support(
    connection: &mut Connection,
    backend: &Backend,
    timeout_ms: u64,
) -> (bool, bool) {
    let stats = match connection.get("/stats?seconds=300", &backend.api_key, timeout_ms) {
        Ok(response) => {
            response.status == 200 && serde_json::from_str::<Snapshot>(&response.body).is_ok()
        }
        Err(_) => false,
    };
    let metrics = match connection.get("/metrics", &backend.api_key, timeout_ms) {
        Ok(response) => response.status == 200 && looks_like_prometheus(&response.body),
        Err(_) => false,
    };
    (stats, metrics)
}

/// Recognised inference server families. Only used for display and for
/// choosing the most precise source; unknown servers still work.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ServiceKind {
    LlamaCpp,
    Vllm,
    Tgi,
    Sglang,
    Ollama,
    Ct2,
    #[default]
    OpenAi,
    Unknown,
}

impl ServiceKind {
    pub fn label(self) -> &'static str {
        match self {
            ServiceKind::LlamaCpp => "llama.cpp",
            ServiceKind::Vllm => "vLLM",
            ServiceKind::Tgi => "TGI",
            ServiceKind::Sglang => "SGLang",
            ServiceKind::Ollama => "Ollama",
            ServiceKind::Ct2 => "ct2",
            ServiceKind::OpenAi => "OpenAI-compatible",
            ServiceKind::Unknown => "unknown",
        }
    }
}

/// What a backend exposes, discovered once per connection.
#[derive(Clone, Copy, Debug)]
pub struct Capabilities {
    pub service: ServiceKind,
    pub has_stats: bool,
    pub has_metrics: bool,
    /// llama.cpp `/slots` is available (live per-token counters).
    pub has_slots: bool,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            service: ServiceKind::Unknown,
            has_stats: false,
            has_metrics: false,
            has_slots: false,
        }
    }
}

fn classify_metrics(body: &str) -> ServiceKind {
    let lower = body.to_ascii_lowercase();
    if lower.contains("llamacpp:") {
        ServiceKind::LlamaCpp
    } else if lower.contains("vllm:") {
        ServiceKind::Vllm
    } else if lower.contains("tgi_") || lower.contains("text_generation_inference") {
        ServiceKind::Tgi
    } else if lower.contains("sglang:") || lower.contains("sglang_") {
        ServiceKind::Sglang
    } else if lower.contains("ollama_") || lower.contains("ollama:") {
        ServiceKind::Ollama
    } else {
        ServiceKind::Unknown
    }
}

/// Probe a backend once and report which endpoints it really answers.
///
/// Every request has a short timeout and failures are ignored, so a backend
/// that does not implement an endpoint never blocks the monitor.
pub fn detect_capabilities(
    connection: &mut Connection,
    backend: &Backend,
    timeout_ms: u64,
) -> Capabilities {
    let timeout_ms = timeout_ms.min(1_500);
    let mut caps = Capabilities::default();

    // llama.cpp: `/props` is cheap and identifies the family even when
    // `/slots` has been disabled.
    let props = connection.get("/props", &backend.api_key, timeout_ms);
    if let Ok(response) = &props {
        if response.status == 200
            && (response.body.contains("default_generation_settings")
                || response.body.contains("build_info"))
        {
            caps.service = ServiceKind::LlamaCpp;
        }
    }

    // `/slots` is the only endpoint that exposes per-token progress.
    if let Ok(response) = connection.get("/slots", &backend.api_key, timeout_ms) {
        if response.status == 200 {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&response.body) {
                if value.is_array() {
                    caps.has_slots = true;
                    if caps.service == ServiceKind::Unknown {
                        caps.service = ServiceKind::LlamaCpp;
                    }
                }
            }
        }
    }

    if let Ok(response) = connection.get("/metrics", &backend.api_key, timeout_ms) {
        if response.status == 200 && looks_like_prometheus(&response.body) {
            caps.has_metrics = true;
            if caps.service == ServiceKind::Unknown {
                caps.service = classify_metrics(&response.body);
            }
        }
    }

    // Stop early for llama.cpp: it never exposes ct2 `/stats`, and probing it
    // only adds latency.
    if caps.service == ServiceKind::LlamaCpp {
        return caps;
    }

    if caps.service == ServiceKind::Unknown || caps.service == ServiceKind::Ollama {
        if let Ok(response) = connection.get("/api/tags", &backend.api_key, timeout_ms) {
            if response.status == 200 && response.body.contains("\"models\"") {
                caps.service = ServiceKind::Ollama;
            }
        }
    }

    if let Ok(response) = connection.get("/stats?seconds=300", &backend.api_key, timeout_ms) {
        if response.status == 200 && serde_json::from_str::<Snapshot>(&response.body).is_ok() {
            caps.has_stats = true;
            if caps.service == ServiceKind::Unknown {
                caps.service = ServiceKind::Ct2;
            }
        }
    }

    if caps.service == ServiceKind::Unknown {
        if let Ok(response) = connection.get("/v1/models", &backend.api_key, timeout_ms) {
            if response.status == 200 {
                caps.service = ServiceKind::OpenAi;
            }
        }
    }

    caps
}

/// `GET /slots` of llama.cpp. The body is returned raw: the UI computes
/// per-slot deltas so it can show live generation speed.
pub fn fetch_slots(
    connection: &mut Connection,
    backend: &Backend,
    timeout_ms: u64,
) -> Result<String, String> {
    let response = connection.get("/slots", &backend.api_key, timeout_ms)?;
    if response.status == 404 {
        return Err("no /slots endpoint".to_string());
    }
    if response.status != 200 {
        return Err(format!("slots returned HTTP {}", response.status));
    }
    Ok(response.body)
}

/// One measured generation request, used when a server publishes no usage.
pub struct ProbeOutcome {
    /// Wall seconds from sending the request to reading the last byte.
    pub seconds: f64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// True when both counts came from the response `usage` object.
    pub usage_reported: bool,
    pub route: &'static str,
}

/// Measure generation speed against a server that exports no counters by
/// issuing a small generation request and dividing the reported usage by the
/// elapsed time. `/v1/chat/completions` first, `/v1/completions` as a fallback,
/// so any OpenAI-compatible server works.
pub fn probe_request(
    connection: &mut Connection,
    backend: &Backend,
    model: &str,
    max_tokens: u64,
    timeout_ms: u64,
) -> Result<ProbeOutcome, String> {
    let chat = serde_json::json!({
        "model": model,
        "messages": [{ "role": "user", "content": PROBE_PROMPT }],
        "max_tokens": max_tokens,
        "temperature": 0.0,
        "stream": false,
    })
    .to_string();

    match timed_post(connection, backend, "/v1/chat/completions", &chat, max_tokens, timeout_ms) {
        Ok(outcome) => return Ok(outcome),
        Err(Some(status)) if status == 404 || status == 405 => {}
        Err(Some(status)) => {
            return Err(format!("probe returned HTTP {status}"));
        }
        Err(None) => {}
    }

    let completion = serde_json::json!({
        "model": model,
        "prompt": PROBE_PROMPT,
        "max_tokens": max_tokens,
        "temperature": 0.0,
        "stream": false,
    })
    .to_string();

    match timed_post(
        connection,
        backend,
        "/v1/completions",
        &completion,
        max_tokens,
        timeout_ms,
    ) {
        Ok(outcome) => Ok(outcome),
        Err(Some(status)) => Err(format!("probe returned HTTP {status}")),
        Err(None) => Err(format!("probe request failed (model \"{model}\")")),
    }
}

const PROBE_PROMPT: &str = "Reply with one short sentence.";

fn timed_post(
    connection: &mut Connection,
    backend: &Backend,
    path: &'static str,
    body: &str,
    max_tokens: u64,
    timeout_ms: u64,
) -> Result<ProbeOutcome, Option<u16>> {
    let started = Instant::now();
    let response = connection
        .post(path, body, &backend.api_key, timeout_ms)
        .map_err(|_| None)?;
    let seconds = started.elapsed().as_secs_f64();
    if response.status != 200 {
        return Err(Some(response.status));
    }

    #[derive(Deserialize)]
    struct Usage {
        #[serde(default)]
        prompt_tokens: u64,
        #[serde(default)]
        completion_tokens: u64,
    }
    #[derive(Deserialize)]
    struct Completion {
        #[serde(default)]
        usage: Option<Usage>,
    }

    let max_tokens = max_tokens.max(1);
    let parsed: Completion = serde_json::from_str(&response.body).unwrap_or(Completion { usage: None });
    let usage_reported = parsed.usage.is_some();
    let completion_tokens = parsed
        .usage
        .as_ref()
        .map(|usage| usage.completion_tokens)
        .filter(|count| *count > 0)
        .unwrap_or(max_tokens);
    let prompt_tokens = parsed.usage.as_ref().map(|usage| usage.prompt_tokens).unwrap_or(0);

    Ok(ProbeOutcome {
        seconds: seconds.max(0.001),
        prompt_tokens,
        completion_tokens,
        usage_reported,
        route: path,
    })
}

pub fn truncate(text: &str, limit: usize) -> String {
    let trimmed: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        format!("{trimmed}...")
    } else {
        trimmed
    }
}

pub fn parse_http_url(url: &str) -> Result<(String, u16, String), String> {
    let (rest, default_port) = if let Some(rest) = url.strip_prefix("https://") {
        (rest, 443)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (rest, 80)
    } else {
        return Err("only http:// and https:// addresses are supported".to_string());
    };
    let (host_port, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) => (
            host.to_string(),
            port
                .parse::<u16>()
                .map_err(|_| format!("invalid port: {port}"))?,
        ),
        None => (host_port.to_string(), default_port),
    };
    if host.is_empty() {
        return Err("address is missing a host name".into());
    }
    Ok((host, port, path.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Mode;
    use crate::metrics::RateTracker;
    use serde_json::Value;
    use std::thread;
    use std::time::{Duration, Instant};

    fn live_backend() -> Backend {
        Backend {
            name: "live".into(),
            url: std::env::var("CT2MON_UPSTREAM")
                .unwrap_or_else(|_| "http://127.0.0.1:8080".into()),
            api_key: String::new(),
            mode: Mode::Auto,
            model: String::new(),
        }
    }

    fn live_model(connection: &mut Connection, backend: &Backend) -> String {
        std::env::var("CT2MON_MODEL").unwrap_or_else(|_| {
            list_models(connection, backend, 5_000)
                .into_iter()
                .find(|name| !name.to_ascii_lowercase().contains("embed"))
                .unwrap_or_default()
        })
    }

    fn scrape(connection: &mut Connection, backend: &Backend) -> String {
        fetch_metrics(connection, backend, 5_000)
            .expect("fetch metrics")
            .expect("server exports metrics")
    }

    /// Run with:
    ///   CT2MON_UPSTREAM=http://127.0.0.1:8080 cargo test live_metrics -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_metrics_rates_match_server_timings() {
        let backend = live_backend();
        let mut connection = Connection::new(&backend.url).unwrap();
        let (has_stats, has_metrics) = endpoint_support(&mut connection, &backend, 5_000);
        println!("upstream {} stats={has_stats} metrics={has_metrics}", backend.url);
        assert!(has_metrics, "no Prometheus /metrics at {}", backend.url);
        let model = live_model(&mut connection, &backend);
        println!("model: {model}");

        let before = scrape(&mut connection, &backend);
        let mut tracker = RateTracker::default();
        tracker.update_metrics(&before);

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let body = serde_json::json!({
            "model": model,
            "messages": [{
                "role": "user",
                "content": format!("Write one short sentence about the number {nonce}.")
            }],
            "max_tokens": 32,
            "temperature": 0.0,
            "stream": false,
        })
        .to_string();

        let started = Instant::now();
        let response = connection
            .post("/v1/chat/completions", &body, "", 120_000)
            .expect("request");
        let elapsed = started.elapsed().as_secs_f64();
        assert_eq!(response.status, 200, "body {}", truncate(&response.body, 200));
        let value: Value = serde_json::from_str(&response.body).unwrap();
        let usage = &value["usage"];
        let prompt_tokens = usage["prompt_tokens"].as_u64().unwrap();
        let completion_tokens = usage["completion_tokens"].as_u64().unwrap();
        let timings = &value["timings"];
        let predicted_n = timings["predicted_n"].as_u64().unwrap_or(0);
        let predicted_per_second = timings["predicted_per_second"].as_f64().unwrap_or(0.0);
        let cache_n = timings["cache_n"].as_u64().unwrap_or(0);

        // llama.cpp updates counters when the request finishes; a short settle
        // avoids scraping in the gap between the last byte and the update.
        thread::sleep(Duration::from_millis(200));
        let after = scrape(&mut connection, &backend);
        let rates = tracker.update_metrics(&after);
        let output_delta = rates.output_delta.unwrap_or(0.0);
        let input_delta = rates.input_delta.unwrap_or(0.0);

        println!(
            "usage: prompt={prompt_tokens} completion={completion_tokens} cache_n={cache_n} | \
             timings: predicted_n={predicted_n} predicted={predicted_per_second:.2} tok/s | \
             metrics delta: input={input_delta:.0} output={output_delta:.0} | \
             ct2mon: wall in={:.1} out={:.1} tok/s · engine out={:?} tok/s | \
             request wall {elapsed:.3}s",
            rates.in_tps,
            rates.out_tps,
            rates.engine_out_tps.map(|v| format!("{v:.1}")),
        );

        assert_eq!(output_delta as u64, completion_tokens);
        if cache_n == 0 {
            assert_eq!(input_delta as u64, prompt_tokens);
        } else {
            // prompt_tokens_total excludes prefix-cache hits, like timings.prompt_n.
            let prompt_n = timings["prompt_n"].as_u64().unwrap_or(input_delta as u64);
            assert_eq!(input_delta as u64, prompt_n);
        }
        if predicted_per_second > 0.0 {
            let engine = rates.engine_out_tps.unwrap_or(0.0);
            let error = (engine - predicted_per_second).abs() / predicted_per_second;
            println!("engine rate error vs timings: {:.2}%", error * 100.0);
            assert!(error < 0.05, "engine {engine} vs server {predicted_per_second}");
        }
    }

    /// One completion request driven while `/slots` is polled at the cadence the
    /// dashboard worker uses, so the samples come from the same code path the UI
    /// renders.
    struct LiveWatch {
        response: Response,
        /// Output rate of every poll, paired with the requests the slot reported
        /// busy at that moment.
        samples: Vec<(f64, u64)>,
        counts: crate::metrics::SlotCounts,
    }

    fn watch_slots(prompt: &str, max_tokens: u64) -> LiveWatch {
        let backend = live_backend();
        let mut connection = Connection::new(&backend.url).unwrap();
        let caps = detect_capabilities(&mut connection, &backend, 2_000);
        assert!(caps.has_slots, "no GET /slots at {}", backend.url);
        let model = live_model(&mut connection, &backend);
        let body = serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": max_tokens,
            "temperature": 0.0,
            "stream": false,
        })
        .to_string();

        // A llama.cpp server with one slot serialises requests, so a request
        // left over from another test would be counted into this one. Wait for
        // the slot to be idle.
        for _ in 0..40 {
            let idle = fetch_slots(&mut connection, &backend, 2_000)
                .expect("fetch slots")
                .contains("\"is_processing\":false");
            if idle {
                break;
            }
            thread::sleep(Duration::from_millis(250));
        }

        // The completion runs on its own connection while the monitor polls.
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn({
            let url = backend.url.clone();
            let api_key = backend.api_key.clone();
            move || {
                let result = Connection::new(&url)
                    .and_then(|mut client| client.post("/v1/chat/completions", &body, &api_key, 120_000));
                let _ = tx.send(result);
            }
        });

        let mut slots = crate::metrics::SlotTracker::default();
        let mut tracker = RateTracker::default();
        let mut samples = Vec::new();
        let mut previous_total = 0u64;
        let mut previous_at = std::time::Instant::now();
        let response = loop {
            let body = fetch_slots(&mut connection, &backend, 2_000).expect("fetch slots");
            let counts = slots.apply(&body).expect("parse slots");
            let now = std::time::Instant::now();
            let out_tps = tracker.update_slots(&counts).out_tps;
            if std::env::var("CT2MON_TRACE").is_ok() {
                println!(
                    "poll: dt={:.3} delta={} in_flight={} total={} out_tps={:.1}",
                    now.duration_since(previous_at).as_secs_f64(),
                    counts.output_total - previous_total,
                    counts.in_flight,
                    counts.output_total,
                    out_tps,
                );
            }
            previous_at = now;
            previous_total = counts.output_total;
            samples.push((out_tps, counts.in_flight));
            if let Ok(result) = rx.try_recv() {
                break result.expect("completion request");
            }
            thread::sleep(Duration::from_millis(250));
        };

        // The next poll finds the slot idle, which is where a finished request
        // is settled against its final sequence length.
        let body = fetch_slots(&mut connection, &backend, 2_000).expect("fetch slots");
        let counts = slots.apply(&body).expect("parse slots");
        LiveWatch {
            response,
            samples,
            counts,
        }
    }

    fn usage_of(response: &Response) -> Value {
        assert_eq!(
            response.status,
            200,
            "body {}",
            truncate(&response.body, 200)
        );
        serde_json::from_str(&response.body).expect("json response")
    }

    /// Run with:
    ///   CT2MON_UPSTREAM=http://127.0.0.1:8080 cargo test live_slots -- --ignored --nocapture
    ///
    /// `/slots` totals must match the usage the same request reports.
    #[test]
    #[ignore]
    fn live_slots_totals_match_server_usage() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let watch = watch_slots(
            &format!("Explain in a few sentences why {nonce} is a prime number."),
            120,
        );
        let value = usage_of(&watch.response);
        let usage = &value["usage"];
        let timings = &value["timings"];
        let prompt_tokens = usage["prompt_tokens"].as_u64().unwrap();
        let completion_tokens = usage["completion_tokens"].as_u64().unwrap();
        let cached_tokens = usage
            .get("prompt_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .and_then(|value| value.as_u64())
            .unwrap_or(0);

        println!(
            "usage: prompt={prompt_tokens} cached={cached_tokens} completion={completion_tokens} | \
             timings: prompt_n={} cache_n={} predicted_n={} predicted={:.2} tok/s | \
             /slots: input={} cached={} output={} requests={} | polls={}",
            timings["prompt_n"].as_u64().unwrap_or(0),
            timings["cache_n"].as_u64().unwrap_or(0),
            timings["predicted_n"].as_u64().unwrap_or(0),
            timings["predicted_per_second"].as_f64().unwrap_or(0.0),
            watch.counts.input_total,
            watch.counts.cached_total,
            watch.counts.output_total,
            watch.counts.request_total,
            watch.samples.len(),
        );

        assert_eq!(watch.counts.output_total, completion_tokens, "generated tokens");
        assert_eq!(
            watch.counts.input_total + watch.counts.cached_total,
            prompt_tokens,
            "prompt tokens including the prefix cache"
        );
        assert_eq!(watch.counts.request_total, 1, "requests");
    }

    /// Run with:
    ///   CT2MON_UPSTREAM=http://127.0.0.1:8080 cargo test live_slots_rate -- --ignored --nocapture
    ///
    /// The point of `/slots`: a decode rate that moves while the request is still
    /// generating, which `/metrics` cannot offer because llama.cpp credits its
    /// counters when a request finishes.
    #[test]
    #[ignore]
    fn live_slots_rate_tracks_generation_in_real_time() {
        let watch = watch_slots("Describe how a river delta forms, in one paragraph.", 150);
        let value = usage_of(&watch.response);
        let timings = &value["timings"];
        let completion_tokens = value["usage"]["completion_tokens"].as_u64().unwrap();
        let predicted = timings["predicted_per_second"].as_f64().unwrap_or(0.0);

        // Polls taken while the request was running and the rate was non-zero.
        let live: Vec<f64> = watch
            .samples
            .iter()
            .filter(|(_, in_flight)| *in_flight > 0)
            .map(|(out_tps, _)| *out_tps)
            .filter(|out_tps| *out_tps > 0.0)
            .collect();
        println!(
            "predicted_per_second={predicted:.2} completion_tokens={completion_tokens} | \
             live out_tps samples: {:?}",
            live.iter().map(|v| format!("{v:.1}")).collect::<Vec<_>>()
        );

        // Tokens had to be visible while the request was still running.
        assert!(
            live.len() >= 3,
            "only {} live samples, /slots is not updating per token",
            live.len()
        );
        let partial = watch
            .samples
            .iter()
            .any(|(out_tps, in_flight)| *in_flight > 0 && *out_tps > 0.0);
        assert!(partial, "no live token progress before completion");

        let mut sorted = live.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median = sorted[sorted.len() / 2];
        if predicted > 0.0 {
            let error = (median - predicted).abs() / predicted;
            println!("median live rate {median:.1} tok/s vs server {predicted:.1} tok/s: {:.1}% off", error * 100.0);
            assert!(error < 0.25, "live rate {median} vs server {predicted}");
        }
    }
}
