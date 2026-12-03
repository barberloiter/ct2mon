//! Built-in reverse proxy for OpenAI-compatible servers.
//!
//! Polling `/metrics` only works when the server exports Prometheus counters.
//! Remote APIs and many wrappers export nothing, so the most universal way to
//! observe token usage is to sit in the request path: the client points its
//! `base_url` at this proxy, which forwards each request to the real backend
//! and inspects the response as it streams back.
//!
//! - Non-streaming JSON responses are parsed for the `usage` object.
//! - Server-sent events are parsed line by line while the original bytes are
//!   forwarded unchanged, so streaming latency is not affected.
//! - When `usage` is absent (llama.cpp only sends it when the client asks for
//!   `stream_options.include_usage`), output tokens are estimated from the
//!   generated text and the number of SSE chunks. The estimate is flagged so
//!   the UI can label it.
//!
//! Each client connection is handled on its own thread, so concurrent requests
//! and long streams do not block each other.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::api;

const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 64 * 1024 * 1024;
const MAX_PARSE: usize = 8 * 1024 * 1024;
const MAX_EVENTS: usize = 200;
const UPSTREAM_TIMEOUT_MS: u64 = 300_000;

/// One completed proxied generation request.
#[derive(Clone, Debug)]
pub struct ProxyEvent {
    pub id: u64,
    pub ts: f64,
    pub route: String,
    pub model: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub duration_ms: f64,
    pub status: u16,
    /// True when the server did not report `usage` and token counts are inferred.
    pub estimated: bool,
}

/// Cumulative counters plus the most recent events, snapshotted by the UI.
#[derive(Clone, Debug, Default)]
pub struct ProxySnapshot {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub requests: u64,
    pub errors: u64,
    pub in_flight: u64,
    pub estimated_requests: u64,
    pub last_error: Option<String>,
    pub recent: Vec<ProxyEvent>,
}

#[derive(Default)]
struct ProxyState {
    input_tokens: u64,
    output_tokens: u64,
    requests: u64,
    errors: u64,
    in_flight: u64,
    estimated_requests: u64,
    next_event: u64,
    last_error: Option<String>,
    recent: VecDeque<ProxyEvent>,
}

impl ProxyState {
    fn snapshot(&self) -> ProxySnapshot {
        ProxySnapshot {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            requests: self.requests,
            errors: self.errors,
            in_flight: self.in_flight,
            estimated_requests: self.estimated_requests,
            last_error: self.last_error.clone(),
            recent: self.recent.iter().cloned().collect(),
        }
    }
}

struct Upstream {
    url: String,
    api_key: String,
    include_usage: bool,
}

/// Running proxy server. Dropping the handle stops the accept loop.
pub struct ProxyHandle {
    pub listen: SocketAddr,
    state: Arc<Mutex<ProxyState>>,
    upstream: Arc<Mutex<Upstream>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ProxyHandle {
    pub fn spawn(listen: &str, upstream_url: &str, api_key: &str) -> Result<Self, String> {
        let address = listen
            .to_socket_addrs()
            .map_err(|e| format!("invalid proxy listen address \"{listen}\": {e}"))?
            .next()
            .ok_or_else(|| format!("proxy listen address \"{listen}\" resolved to nothing"))?;
        let listener =
            TcpListener::bind(address).map_err(|e| format!("cannot listen on {listen}: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("cannot configure proxy socket: {e}"))?;
        let listen = listener
            .local_addr()
            .map_err(|e| format!("cannot read proxy address: {e}"))?;

        let state = Arc::new(Mutex::new(ProxyState::default()));
        let upstream = Arc::new(Mutex::new(Upstream {
            url: upstream_url.to_string(),
            api_key: api_key.to_string(),
            include_usage: false,
        }));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_state = state.clone();
        let thread_upstream = upstream.clone();
        let thread_stop = stop.clone();
        let thread = thread::spawn(move || {
            accept_loop(listener, thread_state, thread_upstream, thread_stop);
        });

        Ok(Self {
            listen,
            state,
            upstream,
            stop,
            thread: Some(thread),
        })
    }

    /// Base URL clients should configure (`http://host:port/v1`).
    pub fn base_url(&self) -> String {
        match self.listen.ip() {
            std::net::IpAddr::V4(ip) => format!("http://{ip}:{}/v1", self.listen.port()),
            std::net::IpAddr::V6(ip) => format!("http://[{ip}]:{}/v1", self.listen.port()),
        }
    }

    /// Ask the proxy to request exact usage on streaming responses.
    pub fn set_include_usage(&mut self, enabled: bool) {
        if let Ok(mut upstream) = self.upstream.lock() {
            upstream.include_usage = enabled;
        }
    }

    pub fn set_target(&mut self, upstream_url: &str, api_key: &str) {
        let mut upstream = self.upstream.lock().unwrap();
        if upstream.url != upstream_url {
            // Totals belong to the previous backend; start the new one at zero.
            if let Ok(mut state) = self.state.lock() {
                *state = ProxyState::default();
            }
        }
        upstream.url = upstream_url.to_string();
        upstream.api_key = api_key.to_string();
    }

    pub fn snapshot(&self) -> ProxySnapshot {
        self.state
            .lock()
            .map(|state| state.snapshot())
            .unwrap_or_default()
    }

    /// Zero the cumulative counters, e.g. after switching backends.
    pub fn reset_counters(&self) {
        if let Ok(mut state) = self.state.lock() {
            *state = ProxyState::default();
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ProxyHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn accept_loop(
    listener: TcpListener,
    state: Arc<Mutex<ProxyState>>,
    upstream: Arc<Mutex<Upstream>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let state = state.clone();
                let upstream = upstream.clone();
                thread::spawn(move || handle_client(stream, state, upstream));
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(40));
            }
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

struct RequestHead {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn handle_client(stream: TcpStream, state: Arc<Mutex<ProxyState>>, upstream: Arc<Mutex<Upstream>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    let mut writer = stream;

    let request = match read_request(&mut reader, &mut writer) {
        Ok(Some(request)) => request,
        Ok(None) => return,
        Err(err) => {
            write_error(&mut writer, 400, &err);
            return;
        }
    };

    let route = request_path(&request.target).to_string();
    let counted = is_generation_path(&route);

    if counted {
        if let Ok(mut state) = state.lock() {
            state.in_flight = state.in_flight.saturating_add(1);
        }
    }

    let (url, api_key, include_usage) = match upstream.lock() {
        Ok(upstream) => (
            upstream.url.clone(),
            upstream.api_key.clone(),
            upstream.include_usage,
        ),
        Err(_) => (String::new(), String::new(), false),
    };

    let live_state = if counted { Some(state.clone()) } else { None };
    let result = if url.is_empty() {
        Err("no upstream backend configured".to_string())
    } else {
        relay(
            &mut writer,
            &request.method,
            &request.target,
            &request.headers,
            &request.body,
            &url,
            &api_key,
            include_usage,
            live_state,
        )
    };

    if counted {
        if let Ok(mut state) = state.lock() {
            state.in_flight = state.in_flight.saturating_sub(1);
            match result {
                Ok(outcome) => {
                    // Token totals were already applied (and reconciled) by
                    // the relay while the response streamed.
                    state.requests = state.requests.saturating_add(1);
                    if outcome.status >= 400 {
                        state.errors = state.errors.saturating_add(1);
                        state.last_error = Some(format!("upstream returned HTTP {}", outcome.status));
                    } else {
                        state.last_error = None;
                    }
                    if outcome.estimated && outcome.status < 400 {
                        state.estimated_requests = state.estimated_requests.saturating_add(1);
                    }
                    state.next_event = state.next_event.saturating_add(1);
                    let id = state.next_event;
                    state.recent.push_back(ProxyEvent {
                        id,
                        ts: unix_now(),
                        route,
                        model: outcome.model,
                        input_tokens: outcome.input_tokens,
                        output_tokens: outcome.output_tokens,
                        duration_ms: outcome.duration_ms,
                        status: outcome.status,
                        estimated: outcome.estimated,
                    });
                    while state.recent.len() > MAX_EVENTS {
                        state.recent.pop_front();
                    }
                }
                Err(err) => {
                    state.errors = state.errors.saturating_add(1);
                    state.last_error = Some(err);
                }
            }
        }
    }
}

fn read_request(
    reader: &mut BufReader<TcpStream>,
    writer: &mut TcpStream,
) -> Result<Option<RequestHead>, String> {
    let mut request_line = String::new();
    let read = reader
        .read_line(&mut request_line)
        .map_err(|e| format!("cannot read request: {e}"))?;
    if read == 0 {
        return Ok(None);
    }
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| "malformed request line".to_string())?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| "malformed request line".to_string())?
        .to_string();

    let headers = read_headers(reader)?;
    if headers
        .iter()
        .any(|(key, value)| key == "expect" && value.eq_ignore_ascii_case("100-continue"))
    {
        let _ = writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        let _ = writer.flush();
    }

    let mut body = Vec::new();
    let chunked = headers.iter().any(|(key, value)| {
        key == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked")
    });
    if chunked {
        read_chunked_body(reader, &mut body, MAX_BODY)?;
    } else if let Some(length) = headers
        .iter()
        .find(|(key, _)| key == "content-length")
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
    {
        if length > MAX_BODY {
            return Err("request body is too large".to_string());
        }
        body.resize(length, 0);
        reader
            .read_exact(&mut body)
            .map_err(|e| format!("cannot read request body: {e}"))?;
    }

    Ok(Some(RequestHead {
        method,
        target,
        headers,
        body,
    }))
}

fn read_headers<R: BufRead>(reader: &mut R) -> Result<Vec<(String, String)>, String> {
    let mut headers = Vec::new();
    let mut total = 0usize;
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|e| format!("cannot read headers: {e}"))?;
        if read == 0 {
            return Err("connection closed inside the headers".to_string());
        }
        total += read;
        if total > MAX_HEAD {
            return Err("headers are too large".to_string());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Ok(headers);
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if headers.len() < 128 {
                headers.push((
                    name.trim().to_ascii_lowercase(),
                    value.trim().to_string(),
                ));
            }
        }
    }
}

fn read_chunked_body<R: BufRead>(
    reader: &mut R,
    output: &mut Vec<u8>,
    limit: usize,
) -> Result<(), String> {
    loop {
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| format!("cannot read chunk size: {e}"))?;
        let size_text = line.trim().split(';').next().unwrap_or("0");
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| "invalid chunk size".to_string())?;
        if size == 0 {
            // Consume trailers.
            loop {
                let mut trailer = String::new();
                if reader.read_line(&mut trailer).unwrap_or(0) == 0 {
                    break;
                }
                if trailer.trim().is_empty() {
                    break;
                }
            }
            return Ok(());
        }
        if output.len() + size > limit {
            return Err("request body is too large".to_string());
        }
        let start = output.len();
        output.resize(start + size, 0);
        reader
            .read_exact(&mut output[start..])
            .map_err(|e| format!("cannot read chunk: {e}"))?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|e| format!("cannot read chunk terminator: {e}"))?;
    }
}

struct Outcome {
    status: u16,
    input_tokens: u64,
    output_tokens: u64,
    duration_ms: f64,
    estimated: bool,
    model: Option<String>,
}

fn relay(
    client: &mut TcpStream,
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: &[u8],
    upstream_url: &str,
    api_key: &str,
    include_usage: bool,
    live_state: Option<Arc<Mutex<ProxyState>>>,
) -> Result<Outcome, String> {
    let started = Instant::now();
    let (host, port, base_path) = api::parse_http_url(upstream_url)?;
    let tls = upstream_url.starts_with("https://");
    let path = join_path(&base_path, target);

    let mut upstream = match api::connect(&host, port, tls, 10_000) {
        Ok(stream) => stream,
        Err(err) => {
            write_error(client, 502, &format!("cannot reach upstream: {err}"));
            return Err(err);
        }
    };
    let _ = api::set_timeouts(&mut upstream, UPSTREAM_TIMEOUT_MS);

    let counted = is_generation_path(request_path(target));
    let injected = if include_usage {
        inject_usage(body, target)
    } else {
        None
    };
    let outgoing_body = injected.as_deref().unwrap_or(body);

    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {}\r\n", host_header(&host, port, tls));
    request.push_str("Connection: close\r\n");
    for (name, value) in headers {
        if is_hop_by_hop(name)
            || name == "host"
            || name == "content-length"
            // Token-bearing responses must stay uncompressed so they can be
            // parsed. Other traffic (the web UI's static files) keeps the
            // browser's gzip support.
            || (name == "accept-encoding" && counted)
            || (name == "authorization" && !api_key.is_empty())
        {
            continue;
        }
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    if !api_key.is_empty() {
        request.push_str("Authorization: Bearer ");
        request.push_str(api_key);
        request.push_str("\r\n");
    }
    if !outgoing_body.is_empty() || headers.iter().any(|(name, _)| name == "content-length") {
        request.push_str(&format!("Content-Length: {}\r\n", outgoing_body.len()));
    }
    request.push_str("\r\n");

    if let Err(err) = upstream
        .write_all(request.as_bytes())
        .and_then(|_| upstream.write_all(outgoing_body))
        .and_then(|_| upstream.flush())
    {
        write_error(client, 502, &format!("cannot send to upstream: {err}"));
        return Err(err.to_string());
    }

    let mut upstream_reader = BufReader::new(upstream);
    let mut status_line = String::new();
    if upstream_reader.read_line(&mut status_line).unwrap_or(0) == 0 {
        write_error(client, 502, "upstream closed without a response");
        return Err("upstream closed without a response".to_string());
    }
    let status = match status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
    {
        Some(status) => status,
        None => {
            let message = format!("invalid upstream status line: {status_line}");
            write_error(client, 502, &message);
            return Err(message);
        }
    };

    let upstream_headers = match read_headers(&mut upstream_reader) {
        Ok(headers) => headers,
        Err(err) => {
            write_error(client, 502, &err);
            return Err(err);
        }
    };

    let chunked = upstream_headers.iter().any(|(name, value)| {
        name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked")
    });
    let content_length = upstream_headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.trim().parse::<usize>().ok());
    let is_sse = upstream_headers.iter().any(|(name, value)| {
        name == "content-type" && value.to_ascii_lowercase().contains("text/event-stream")
    });
    let encoded = upstream_headers.iter().any(|(name, value)| {
        name == "content-encoding"
            && !value.eq_ignore_ascii_case("identity")
            && !value.trim().is_empty()
    });

    // Forward the upstream status and headers, but force a close so the client
    // reads the body to EOF even when the upstream used neither length nor
    // chunking.
    let mut writer = ClientWriter::new(client);
    writer.send(status_line.as_bytes());
    for (name, value) in &upstream_headers {
        if matches!(name.as_str(), "connection" | "keep-alive" | "proxy-connection") {
            continue;
        }
        writer.send(format!("{name}: {value}\r\n").as_bytes());
    }
    writer.send(b"Connection: close\r\n\r\n");
    writer.flush();

    let mut parser = Parser::new(is_sse, encoded);
    let mut sink = LiveSink::new(live_state.as_deref(), is_sse && !encoded && status < 400);
    if sink.live {
        // Input tokens are consumed before the first output token; publish
        // them as soon as a streaming response starts.
        sink.start_stream(estimate_request_tokens(body));
    }
    if chunked {
        if let Err(err) =
            stream_chunked(&mut upstream_reader, &mut writer, &mut parser, &mut sink, is_sse)
        {
            if !writer.gone {
                return Err(err);
            }
        }
    } else if let Some(length) = content_length {
        if let Err(err) = stream_length(
            &mut upstream_reader,
            &mut writer,
            &mut parser,
            &mut sink,
            length,
            is_sse,
        ) {
            if !writer.gone {
                return Err(err);
            }
        }
    } else if let Err(err) = stream_to_end(
        &mut upstream_reader,
        &mut writer,
        &mut parser,
        &mut sink,
        is_sse,
    ) {
        if !writer.gone {
            return Err(err);
        }
    }

    let parsed = parser.finish();
    let usage = parsed.usage;
    let failed = status >= 400;
    let (input_tokens, output_tokens, estimated) = if failed {
        (0, 0, false)
    } else if let Some(usage) = usage {
        (usage.prompt, usage.completion, false)
    } else {
        let input = estimate_request_tokens(body);
        let output = estimate_output(&parsed.text, parsed.chunks);
        (input, output, true)
    };
    sink.finish(status, input_tokens, output_tokens);

    Ok(Outcome {
        status,
        input_tokens,
        output_tokens,
        duration_ms: started.elapsed().as_secs_f64() * 1000.0,
        estimated,
        model: parsed.model,
    })
}

struct ClientWriter<'a> {
    stream: &'a mut TcpStream,
    gone: bool,
}

impl<'a> ClientWriter<'a> {
    fn new(stream: &'a mut TcpStream) -> Self {
        Self { stream, gone: false }
    }

    fn send(&mut self, bytes: &[u8]) {
        if !self.gone && self.stream.write_all(bytes).is_err() {
            self.gone = true;
        }
    }

    fn flush(&mut self) {
        if !self.gone && self.stream.flush().is_err() {
            self.gone = true;
        }
    }
}

/// Publishes token counts while an SSE response is still being generated.
///
/// Input tokens are added when the stream starts; output tokens are added as
/// content chunks arrive. At the end, `finish` reconciles the live estimate
/// with the final `usage` (when the server sends one) so the cumulative totals
/// remain exact without double counting.
struct LiveSink<'a> {
    state: Option<&'a Mutex<ProxyState>>,
    live: bool,
    input: u64,
    output: u64,
}

impl<'a> LiveSink<'a> {
    fn new(state: Option<&'a Mutex<ProxyState>>, live: bool) -> Self {
        Self {
            state,
            live,
            input: 0,
            output: 0,
        }
    }

    fn start_stream(&mut self, input_tokens: u64) {
        if !self.live || input_tokens == 0 {
            return;
        }
        if let Some(state) = self.state {
            if let Ok(mut state) = state.lock() {
                state.input_tokens = state.input_tokens.saturating_add(input_tokens);
            }
        }
        self.input = input_tokens;
    }

    fn feed(&mut self, parser: &mut Parser, bytes: &[u8]) {
        parser.feed(bytes);
        if !self.live {
            return;
        }
        let now = parser.live_tokens();
        if now > self.output {
            if let Some(state) = self.state {
                if let Ok(mut state) = state.lock() {
                    state.output_tokens = state.output_tokens.saturating_add(now - self.output);
                }
            }
            self.output = now;
        }
    }

    fn finish(self, status: u16, final_input: u64, final_output: u64) {
        let Some(state) = self.state else {
            return;
        };
        let Ok(mut state) = state.lock() else {
            return;
        };
        if status >= 400 {
            // Nothing should have been published for an error response, but
            // keep the totals consistent if a stream failed mid-flight.
            state.input_tokens = state.input_tokens.saturating_sub(self.input);
            state.output_tokens = state.output_tokens.saturating_sub(self.output);
        } else if self.live {
            adjust_total(&mut state.input_tokens, final_input as i64 - self.input as i64);
            adjust_total(
                &mut state.output_tokens,
                final_output as i64 - self.output as i64,
            );
        } else {
            state.input_tokens = state.input_tokens.saturating_add(final_input);
            state.output_tokens = state.output_tokens.saturating_add(final_output);
        }
    }
}

fn adjust_total(total: &mut u64, delta: i64) {
    if delta >= 0 {
        *total = total.saturating_add(delta as u64);
    } else {
        *total = total.saturating_sub((-delta) as u64);
    }
}

fn stream_chunked<R: BufRead>(
    reader: &mut R,
    writer: &mut ClientWriter,
    parser: &mut Parser,
    sink: &mut LiveSink,
    flush_each: bool,
) -> Result<(), String> {
    loop {
        let mut size_line = String::new();
        reader
            .read_line(&mut size_line)
            .map_err(|e| format!("cannot read chunk size: {e}"))?;
        let size_text = size_line.trim().split(';').next().unwrap_or("0");
        let size =
            usize::from_str_radix(size_text, 16).map_err(|_| "invalid chunk size".to_string())?;
        writer.send(size_line.as_bytes());
        if size == 0 {
            loop {
                let mut trailer = String::new();
                if reader.read_line(&mut trailer).unwrap_or(0) == 0 {
                    break;
                }
                writer.send(trailer.as_bytes());
                if trailer.trim().is_empty() {
                    break;
                }
            }
            writer.flush();
            return Ok(());
        }
        let mut remaining = size;
        while remaining > 0 {
            let take = remaining.min(32 * 1024);
            let mut buffer = vec![0u8; take];
            reader
                .read_exact(&mut buffer)
                .map_err(|e| format!("cannot read chunk: {e}"))?;
            sink.feed(parser, &buffer);
            writer.send(&buffer);
            remaining -= take;
        }
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|e| format!("cannot read chunk terminator: {e}"))?;
        writer.send(&crlf);
        if flush_each {
            writer.flush();
        }
    }
}

fn stream_length<R: Read>(
    reader: &mut R,
    writer: &mut ClientWriter,
    parser: &mut Parser,
    sink: &mut LiveSink,
    length: usize,
    flush_each: bool,
) -> Result<(), String> {
    let mut remaining = length;
    while remaining > 0 {
        let take = remaining.min(32 * 1024);
        let mut buffer = vec![0u8; take];
        reader
            .read_exact(&mut buffer)
            .map_err(|e| format!("cannot read body: {e}"))?;
        sink.feed(parser, &buffer);
        writer.send(&buffer);
        remaining -= take;
        if flush_each {
            writer.flush();
        }
    }
    writer.flush();
    Ok(())
}

fn stream_to_end<R: Read>(
    reader: &mut R,
    writer: &mut ClientWriter,
    parser: &mut Parser,
    sink: &mut LiveSink,
    flush_each: bool,
) -> Result<(), String> {
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|e| format!("cannot read body: {e}"))?;
        if read == 0 {
            writer.flush();
            return Ok(());
        }
        sink.feed(parser, &buffer[..read]);
        writer.send(&buffer[..read]);
        if flush_each {
            writer.flush();
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Usage {
    prompt: u64,
    completion: u64,
}

#[derive(Default)]
struct Parsed {
    usage: Option<Usage>,
    text: String,
    chunks: u64,
    model: Option<String>,
}

enum Parser {
    Json(JsonParser),
    Sse(SseParser),
    Disabled,
}

impl Parser {
    fn new(sse: bool, encoded: bool) -> Self {
        if encoded {
            Parser::Disabled
        } else if sse {
            Parser::Sse(SseParser::default())
        } else {
            Parser::Json(JsonParser::default())
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        match self {
            Parser::Json(parser) => parser.feed(bytes),
            Parser::Sse(parser) => parser.feed(bytes),
            Parser::Disabled => {}
        }
    }

    /// Output tokens observed so far, used for live streaming rates.
    fn live_tokens(&self) -> u64 {
        match self {
            Parser::Sse(parser) => parser.chunks.max(estimate_tokens(&parser.text)),
            Parser::Json(_) | Parser::Disabled => 0,
        }
    }

    fn finish(self) -> Parsed {
        match self {
            Parser::Json(parser) => parser.finish(),
            Parser::Sse(parser) => parser.finish(),
            Parser::Disabled => Parsed::default(),
        }
    }
}

#[derive(Default)]
struct JsonParser {
    body: Vec<u8>,
    truncated: bool,
}

impl JsonParser {
    fn feed(&mut self, bytes: &[u8]) {
        if self.truncated {
            return;
        }
        if self.body.len() + bytes.len() > MAX_PARSE {
            self.truncated = true;
            return;
        }
        self.body.extend_from_slice(bytes);
    }

    fn finish(self) -> Parsed {
        let Ok(value) = serde_json::from_slice::<Value>(&self.body) else {
            return Parsed::default();
        };
        Parsed {
            usage: usage_from(&value),
            text: json_text(&value),
            chunks: 0,
            model: value
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
        }
    }
}

#[derive(Default)]
struct SseParser {
    pending: Vec<u8>,
    usage: Option<Usage>,
    text: String,
    chunks: u64,
    model: Option<String>,
}

impl SseParser {
    fn feed(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        while let Some(index) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=index).collect();
            let line = String::from_utf8_lossy(&line);
            self.handle_line(line.trim_end_matches(['\r', '\n']));
        }
    }

    fn handle_line(&mut self, line: &str) {
        let Some(payload) = line.strip_prefix("data:") else {
            return;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        if self.usage.is_none() {
            self.usage = usage_from(&value);
        }
        if self.model.is_none() {
            self.model = value
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        // Responses API wraps usage in the final `response.completed` event.
        if self.usage.is_none() {
            if let Some(response) = value.get("response") {
                self.usage = usage_from(response);
            }
        }

        let mut text = String::new();
        if let Some(choices) = value.get("choices").and_then(Value::as_array) {
            for choice in choices {
                if let Some(delta) = choice.get("delta") {
                    push_text(delta.get("content"), &mut text);
                    push_text(delta.get("reasoning_content"), &mut text);
                    push_text(delta.get("text"), &mut text);
                }
            }
        }
        if text.is_empty() {
            // Responses API: {"type":"response.output_text.delta","delta":"..."}
            if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                text.push_str(delta);
            }
        }

        if !text.is_empty() {
            self.chunks = self.chunks.saturating_add(1);
            self.text.push_str(&text);
            if self.text.len() > MAX_PARSE {
                // Keep counting chunks, but stop growing the text buffer.
                let cut = self.text.len() - MAX_PARSE;
                self.text.drain(..cut);
            }
        }
    }

    fn finish(self) -> Parsed {
        Parsed {
            usage: self.usage,
            text: self.text,
            chunks: self.chunks,
            model: self.model,
        }
    }
}

fn usage_from(value: &Value) -> Option<Usage> {
    let usage = value.get("usage")?;
    if usage.is_null() || !usage.is_object() {
        return None;
    }
    let prompt = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64);
    let completion = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_u64);
    if prompt.is_none() && completion.is_none() {
        return None;
    }
    Some(Usage {
        prompt: prompt.unwrap_or(0),
        completion: completion.unwrap_or(0),
    })
}

fn json_text(value: &Value) -> String {
    let mut text = String::new();
    if let Some(choices) = value.get("choices").and_then(Value::as_array) {
        for choice in choices {
            push_text(choice.get("text"), &mut text);
            if let Some(message) = choice.get("message") {
                push_text(message.get("content"), &mut text);
                push_text(message.get("reasoning_content"), &mut text);
            }
        }
    }
    if let Some(output) = value.get("output").and_then(Value::as_array) {
        for item in output {
            if let Some(content) = item.get("content").and_then(Value::as_array) {
                for part in content {
                    push_text(part.get("text"), &mut text);
                }
            }
        }
    }
    text
}

fn push_text(value: Option<&Value>, out: &mut String) {
    let Some(value) = value else { return };
    match value {
        Value::String(text) => out.push_str(text),
        Value::Array(parts) => {
            for part in parts {
                match part {
                    Value::String(text) => out.push_str(text),
                    Value::Object(_) => push_text(part.get("text"), out),
                    _ => {}
                }
            }
        }
        Value::Object(_) => push_text(value.get("text"), out),
        _ => {}
    }
}

fn estimate_output(text: &str, chunks: u64) -> u64 {
    estimate_tokens(text).max(chunks)
}

fn estimate_request_tokens(body: &[u8]) -> u64 {
    if body.is_empty() {
        return 0;
    }
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return 0;
    };
    let mut total = 0.0;
    let mut messages = 0u64;
    if let Some(list) = value.get("messages").and_then(Value::as_array) {
        for message in list {
            messages += 1;
            let mut text = String::new();
            push_text(message.get("content"), &mut text);
            total += estimate_tokens(&text) as f64;
        }
    }
    if let Some(prompt) = value.get("prompt") {
        let mut text = String::new();
        push_text(Some(prompt), &mut text);
        total += estimate_tokens(&text) as f64;
    }
    if let Some(input) = value.get("input") {
        let mut text = String::new();
        push_text(Some(input), &mut text);
        total += estimate_tokens(&text) as f64;
    }
    // Chat templates add structural tokens around every message.
    (total + messages as f64 * 4.0 + 3.0).ceil() as u64
}

/// Rough tokenizer-independent estimate: CJK characters count as one token,
/// other characters as roughly four per token.
pub(crate) fn estimate_tokens(text: &str) -> u64 {
    let mut units: f64 = 0.0;
    for character in text.chars() {
        let code = character as u32;
        if is_wide(code) {
            units += 1.0;
        } else if character.is_alphanumeric() {
            units += 0.25;
        } else if !character.is_whitespace() {
            units += 0.5;
        }
    }
    units.ceil() as u64
}

fn is_wide(code: u32) -> bool {
    matches!(
        code,
        0x3000..=0x30FF // CJK punctuation, hiragana, katakana
            | 0x3400..=0x4DBF // CJK extension A
            | 0x4E00..=0x9FFF // CJK unified ideographs
            | 0xAC00..=0xD7AF // Hangul
            | 0xF900..=0xFAFF // CJK compatibility ideographs
            | 0xFF00..=0xFFEF // full-width forms
            | 0x20000..=0x2FA1F // CJK extensions B-F
    )
}

fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "expect"
    )
}

fn host_header(host: &str, port: u16, tls: bool) -> String {
    if (tls && port == 443) || (!tls && port == 80) {
        host.to_string()
    } else {
        format!("{host}:{port}")
    }
}

fn join_path(base: &str, target: &str) -> String {
    let target = if target.starts_with("http://") || target.starts_with("https://") {
        api::parse_http_url(target)
            .map(|(_, _, path)| path)
            .unwrap_or_else(|_| "/".to_string())
    } else {
        target.to_string()
    };
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        target
    } else {
        format!("{base}{target}")
    }
}

/// Ask an OpenAI-compatible server to include exact usage in streaming
/// responses. Only chat/completions are touched, and only when the request is
/// already streaming and has no explicit `stream_options`.
fn inject_usage(body: &[u8], target: &str) -> Option<Vec<u8>> {
    let path = request_path(target).to_ascii_lowercase();
    if !path.ends_with("/completions") {
        return None;
    }
    let mut value = serde_json::from_slice::<Value>(body).ok()?;
    if value.get("stream").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    if value.get("stream_options").is_some() {
        return None;
    }
    value["stream_options"] = serde_json::json!({ "include_usage": true });
    serde_json::to_vec(&value).ok()
}

fn request_path(target: &str) -> &str {
    if target.starts_with("http://") || target.starts_with("https://") {
        return "/";
    }
    target.split('?').next().unwrap_or(target)
}

fn is_generation_path(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.contains("/completions")
        || path.contains("/embeddings")
        || path.ends_with("/responses")
        || path.contains("/responses/")
        || path.contains("/generate")
        || path.contains("/chat")
}

fn write_error(client: &mut TcpStream, status: u16, message: &str) {
    let body = serde_json::json!({
        "error": {
            "message": format!("ct2mon proxy: {message}"),
            "type": "proxy_error",
        }
    })
    .to_string();
    let reason = match status {
        400 => "Bad Request",
        413 => "Payload Too Large",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = client.write_all(head.as_bytes());
    let _ = client.write_all(body.as_bytes());
    let _ = client.flush();
}

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener as StdListener;

    struct MockResponse {
        bytes: Vec<u8>,
    }

    fn response(status: &str, content_type: &str, body: &str) -> MockResponse {
        MockResponse {
            bytes: format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes(),
        }
    }

    fn sse_response(chunks: &[&str], usage: Option<&str>) -> MockResponse {
        let mut body = String::new();
        for chunk in chunks {
            body.push_str("data: ");
            body.push_str(chunk);
            body.push_str("\n\n");
        }
        if let Some(usage) = usage {
            body.push_str("data: ");
            body.push_str(usage);
            body.push_str("\n\n");
        }
        body.push_str("data: [DONE]\n\n");
        response("200 OK", "text/event-stream", &body)
    }

    fn mock_upstream(responses: Vec<MockResponse>) -> (String, JoinHandle<()>) {
        let listener = StdListener::bind("127.0.0.1:0").expect("bind mock upstream");
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                drain_request(&mut stream);
                let _ = stream.write_all(&response.bytes);
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), handle)
    }

    fn drain_request(stream: &mut TcpStream) {
        let Ok(clone) = stream.try_clone() else { return };
        let mut reader = BufReader::new(clone);
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        if content_length > 0 {
            let mut body = vec![0u8; content_length];
            let _ = reader.read_exact(&mut body);
        }
    }

    fn capture_upstream(
        response: MockResponse,
    ) -> (String, std::sync::mpsc::Receiver<String>, JoinHandle<()>) {
        let listener = StdListener::bind("127.0.0.1:0").expect("bind capture upstream");
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request_raw(&mut stream);
            let _ = tx.send(request);
            let _ = stream.write_all(&response.bytes);
            let _ = stream.flush();
        });
        (format!("http://{addr}"), rx, handle)
    }

    fn read_request_raw(stream: &mut TcpStream) -> String {
        let clone = stream.try_clone().unwrap();
        let mut reader = BufReader::new(clone);
        let mut head = String::new();
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            head.push_str(&line);
            if line.trim().is_empty() {
                break;
            }
        }
        let mut body = vec![0u8; length];
        let _ = reader.read_exact(&mut body);
        head.push_str(&String::from_utf8_lossy(&body));
        head
    }

    fn send(proxy: &ProxyHandle, body: &str) -> String {
        let mut stream =
            TcpStream::connect(proxy.listen).expect("connect to proxy");
        let request = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        String::from_utf8_lossy(&response).to_string()
    }

    fn wait_snapshot(proxy: &ProxyHandle, requests: u64) -> ProxySnapshot {
        for _ in 0..200 {
            let snapshot = proxy.snapshot();
            if snapshot.requests >= requests {
                return snapshot;
            }
            thread::sleep(Duration::from_millis(10));
        }
        proxy.snapshot()
    }

    const REQUEST: &str = r#"{"model":"test","messages":[{"role":"user","content":"hello"}],"max_tokens":8}"#;

    #[test]
    fn non_stream_usage_is_counted_exactly() {
        let body = r#"{"model":"test","choices":[{"message":{"content":"hi there"}}],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#;
        let (upstream, server) = mock_upstream(vec![response("200 OK", "application/json", body)]);
        let proxy = ProxyHandle::spawn("127.0.0.1:0", &upstream, "").unwrap();
        let raw = send(&proxy, REQUEST);
        assert!(raw.contains("\"usage\""), "response forwarded: {raw}");
        let snapshot = wait_snapshot(&proxy, 1);
        assert_eq!(snapshot.input_tokens, 11);
        assert_eq!(snapshot.output_tokens, 7);
        assert_eq!(snapshot.estimated_requests, 0);
        server.join().unwrap();
    }

    #[test]
    fn sse_usage_is_counted_exactly() {
        let usage = r#"{"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":9}}"#;
        let (upstream, server) = mock_upstream(vec![sse_response(
            &[
                r#"{"choices":[{"delta":{"content":"a"}}]}"#,
                r#"{"choices":[{"delta":{"content":"b"}}]}"#,
            ],
            Some(usage),
        )]);
        let proxy = ProxyHandle::spawn("127.0.0.1:0", &upstream, "").unwrap();
        let raw = send(&proxy, REQUEST);
        assert!(raw.contains("data: [DONE]"), "stream forwarded: {raw}");
        let snapshot = wait_snapshot(&proxy, 1);
        assert_eq!(snapshot.input_tokens, 20);
        assert_eq!(snapshot.output_tokens, 9);
        assert_eq!(snapshot.estimated_requests, 0);
        server.join().unwrap();
    }

    #[test]
    fn sse_without_usage_is_estimated_and_flagged() {
        let (upstream, server) = mock_upstream(vec![sse_response(
            &[
                r#"{"choices":[{"delta":{"content":"hello"}}]}"#,
                r#"{"choices":[{"delta":{"content":" world"}}]}"#,
                r#"{"choices":[{"delta":{"reasoning_content":"!"}}]}"#,
            ],
            None,
        )]);
        let proxy = ProxyHandle::spawn("127.0.0.1:0", &upstream, "").unwrap();
        send(&proxy, REQUEST);
        let snapshot = wait_snapshot(&proxy, 1);
        assert!(snapshot.output_tokens >= 3, "estimated {}", snapshot.output_tokens);
        assert_eq!(snapshot.estimated_requests, 1);
        assert!(snapshot.recent[0].estimated);
        server.join().unwrap();
    }

    #[test]
    fn include_usage_is_injected_for_streaming_completions() {
        let usage = r#"{"choices":[],"usage":{"prompt_tokens":21,"completion_tokens":8}}"#;
        let (upstream, captured, server) = capture_upstream(sse_response(
            &[r#"{"choices":[{"delta":{"content":"a"}}]}"#],
            Some(usage),
        ));
        let mut proxy = ProxyHandle::spawn("127.0.0.1:0", &upstream, "").unwrap();
        proxy.set_include_usage(true);
        let body = r#"{"model":"test","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
        send(&proxy, body);
        let request = captured.recv().unwrap();
        let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
        let value: Value = serde_json::from_str(body).expect("forwarded JSON body");
        assert_eq!(value["stream_options"]["include_usage"], true);
        let snapshot = wait_snapshot(&proxy, 1);
        assert_eq!(snapshot.input_tokens, 21);
        assert_eq!(snapshot.output_tokens, 8);
        server.join().unwrap();
    }

    #[test]
    fn exact_usage_replaces_live_estimate_without_double_counting() {
        let usage = r#"{"choices":[],"usage":{"prompt_tokens":30,"completion_tokens":5}}"#;
        // Two content chunks are counted live, then the final usage says 5.
        let (upstream, server) = mock_upstream(vec![sse_response(
            &[
                r#"{"choices":[{"delta":{"content":"a"}}]}"#,
                r#"{"choices":[{"delta":{"content":"b"}}]}"#,
            ],
            Some(usage),
        )]);
        let proxy = ProxyHandle::spawn("127.0.0.1:0", &upstream, "").unwrap();
        send(&proxy, REQUEST);
        let snapshot = wait_snapshot(&proxy, 1);
        assert_eq!(snapshot.input_tokens, 30, "input must be reconciled");
        assert_eq!(snapshot.output_tokens, 5, "output must not be 2+5");
        server.join().unwrap();
    }

    #[test]
    fn sse_tokens_are_visible_before_the_stream_ends() {
        let listener = StdListener::bind("127.0.0.1:0").expect("bind slow upstream");
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            drain_request(&mut stream);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            stream
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n")
                .unwrap();
            stream.flush().unwrap();
            // Hold the response open so the test can observe live counters.
            thread::sleep(Duration::from_millis(400));
            stream
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\" second\"}}]}\n\n")
                .unwrap();
            stream.write_all(b"data: [DONE]\n\n").unwrap();
            stream.flush().unwrap();
        });

        let proxy = ProxyHandle::spawn("127.0.0.1:0", &format!("http://{addr}"), "").unwrap();
        let mut stream = TcpStream::connect(proxy.listen).unwrap();
        let request = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{REQUEST}",
            REQUEST.len()
        );
        stream.write_all(request.as_bytes()).unwrap();

        // Read until the first SSE event has been forwarded, then check the
        // snapshot while the upstream is still generating.
        let mut seen = Vec::new();
        let mut buffer = [0u8; 1024];
        while !String::from_utf8_lossy(&seen).contains("first") {
            let read = stream.read(&mut buffer).unwrap();
            assert!(read > 0, "proxy closed before the first chunk");
            seen.extend_from_slice(&buffer[..read]);
        }
        let mid = proxy.snapshot();
        println!(
            "mid-stream: output={} requests={} in_flight={}",
            mid.output_tokens, mid.requests, mid.in_flight
        );
        assert!(mid.output_tokens >= 1, "no live output tokens");
        assert_eq!(mid.requests, 0, "request counted before it finished");
        assert_eq!(mid.in_flight, 1);

        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).unwrap();
        let done = wait_snapshot(&proxy, 1);
        assert!(done.output_tokens >= mid.output_tokens);
        assert_eq!(done.in_flight, 0);
        server.join().unwrap();
    }

    #[test]
    fn concurrent_requests_accumulate() {
        let body = r#"{"choices":[{"message":{"content":"x"}}],"usage":{"prompt_tokens":5,"completion_tokens":3}}"#;
        let responses = (0..4)
            .map(|_| response("200 OK", "application/json", body))
            .collect();
        let (upstream, server) = mock_upstream(responses);
        let proxy = Arc::new(ProxyHandle::spawn("127.0.0.1:0", &upstream, "").unwrap());
        let mut handles = Vec::new();
        for _ in 0..4 {
            let proxy = proxy.clone();
            handles.push(thread::spawn(move || {
                send(&proxy, REQUEST);
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let snapshot = wait_snapshot(&proxy, 4);
        assert_eq!(snapshot.requests, 4);
        assert_eq!(snapshot.input_tokens, 20);
        assert_eq!(snapshot.output_tokens, 12);
        assert_eq!(snapshot.in_flight, 0);
        server.join().unwrap();
    }

    #[test]
    fn non_generation_paths_are_not_counted() {
        let (upstream, server) = mock_upstream(vec![response(
            "200 OK",
            "application/json",
            r#"{"data":[]}"#,
        )]);
        let proxy = ProxyHandle::spawn("127.0.0.1:0", &upstream, "").unwrap();
        let mut stream = TcpStream::connect(proxy.listen).unwrap();
        stream
            .write_all(b"GET /v1/models HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        thread::sleep(Duration::from_millis(50));
        assert_eq!(proxy.snapshot().requests, 0);
        server.join().unwrap();
    }

    #[test]
    fn estimates_handle_cjk_and_ascii() {
        assert!(estimate_tokens("你好世界") >= 4);
        assert!(estimate_tokens("hello world") >= 2);
        assert_eq!(estimate_tokens(""), 0);
    }

    fn sse_usage(body: &str) -> Option<(u64, u64)> {
        for line in body.lines() {
            let Some(payload) = line.trim().strip_prefix("data:") else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(payload.trim()) else {
                continue;
            };
            if let Some(usage) = usage_from(&value) {
                return Some((usage.prompt, usage.completion));
            }
        }
        None
    }

    /// Verifies live counters against a real server without going through the
    /// TUI: read one SSE chunk, then snapshot while generation continues.
    #[test]
    #[ignore]
    fn live_proxy_stream_counts_before_the_response_ends() {
        let upstream = std::env::var("CT2MON_UPSTREAM")
            .unwrap_or_else(|_| "http://127.0.0.1:8080".into());
        let backend = crate::config::Backend {
            name: "live".into(),
            url: upstream.clone(),
            api_key: String::new(),
            mode: crate::config::Mode::Auto,
            model: String::new(),
        };
        let mut probe = api::Connection::new(&upstream).unwrap();
        let model = std::env::var("CT2MON_MODEL").unwrap_or_else(|_| {
            api::list_models(&mut probe, &backend, 5_000)
                .into_iter()
                .find(|name| !name.to_ascii_lowercase().contains("embed"))
                .unwrap_or_default()
        });
        let proxy = ProxyHandle::spawn("127.0.0.1:0", &upstream, "").unwrap();
        let mut stream = TcpStream::connect(proxy.listen).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let body = serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": "Write a long detailed essay about CPUs."}],
            "max_tokens": 200,
            "temperature": 0.2,
            "stream": true,
        })
        .to_string();
        let request = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).unwrap();

        let mut seen = Vec::new();
        let mut buffer = [0u8; 2048];
        while !String::from_utf8_lossy(&seen).contains("\"content\"") {
            let read = stream.read(&mut buffer).unwrap();
            assert!(read > 0, "stream ended before the first content");
            seen.extend_from_slice(&buffer[..read]);
        }
        thread::sleep(Duration::from_millis(500));
        let mid = proxy.snapshot();
        println!(
            "mid-stream: output={} input={} requests={} in_flight={}",
            mid.output_tokens, mid.input_tokens, mid.requests, mid.in_flight
        );
        assert!(mid.output_tokens > 0, "no live token count");
        assert_eq!(mid.requests, 0);

        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).unwrap();
        let done = wait_snapshot(&proxy, 1);
        println!(
            "finished: output={} input={} estimated_requests={}",
            done.output_tokens, done.input_tokens, done.estimated_requests
        );
        assert!(done.output_tokens >= mid.output_tokens);
        assert_eq!(done.in_flight, 0);
    }

    /// Run with:
    ///   CT2MON_UPSTREAM=http://127.0.0.1:8080 cargo test live_proxy -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_proxy_counts_match_server_usage() {
        let upstream = std::env::var("CT2MON_UPSTREAM")
            .unwrap_or_else(|_| "http://127.0.0.1:8080".into());
        let backend = crate::config::Backend {
            name: "live".into(),
            url: upstream.clone(),
            api_key: String::new(),
            mode: crate::config::Mode::Auto,
            model: String::new(),
        };
        let mut probe = api::Connection::new(&upstream).unwrap();
        let model = std::env::var("CT2MON_MODEL").unwrap_or_else(|_| {
            api::list_models(&mut probe, &backend, 5_000)
                .into_iter()
                .find(|name| !name.to_ascii_lowercase().contains("embed"))
                .unwrap_or_default()
        });
        println!("upstream {upstream} model {model}");

        let proxy = ProxyHandle::spawn("127.0.0.1:0", &upstream, "").unwrap();
        let proxy_url = format!("http://{}", proxy.listen);
        println!("proxy base_url {}/v1", proxy_url);
        let mut client = api::Connection::new(&proxy_url).unwrap();

        let request = |stream: bool, include_usage: bool| {
            let mut value = serde_json::json!({
                "model": model,
                "messages": [{"role": "user", "content": "Reply with one short sentence."}],
                "max_tokens": 24,
                "temperature": 0.0,
                "stream": stream,
            });
            if include_usage {
                value["stream_options"] = serde_json::json!({"include_usage": true});
            }
            value.to_string()
        };

        // 1. Non-stream: proxy must equal the server `usage` object.
        let response = client
            .post("/v1/chat/completions", &request(false, false), "", 120_000)
            .expect("non-stream request");
        assert_eq!(response.status, 200, "{}", api::truncate(&response.body, 200));
        let value: Value = serde_json::from_str(&response.body).unwrap();
        let prompt = value["usage"]["prompt_tokens"].as_u64().unwrap();
        let completion = value["usage"]["completion_tokens"].as_u64().unwrap();
        let snapshot = wait_snapshot(&proxy, 1);
        println!(
            "non-stream: server usage in={prompt} out={completion} | proxy in={} out={}",
            snapshot.input_tokens, snapshot.output_tokens
        );
        assert_eq!(snapshot.input_tokens, prompt);
        assert_eq!(snapshot.output_tokens, completion);

        // 2. Streaming without include_usage: server sends no usage, so the
        //    proxy must estimate output tokens and flag them.
        let response = client
            .post("/v1/chat/completions", &request(true, false), "", 120_000)
            .expect("stream request");
        assert_eq!(response.status, 200);
        assert!(response.body.contains("[DONE]"));
        let snapshot2 = wait_snapshot(&proxy, 2);
        let estimated = snapshot2.output_tokens - snapshot.output_tokens;
        println!(
            "stream no usage: estimated out={estimated} (server completion was {completion})"
        );
        assert!(estimated > 0);
        assert!(snapshot2.recent.last().unwrap().estimated);

        // 3. Streaming with include_usage: the final chunk carries usage and
        //    must be counted exactly.
        let response = client
            .post("/v1/chat/completions", &request(true, true), "", 120_000)
            .expect("stream usage request");
        assert_eq!(response.status, 200);
        let (usage_in, usage_out) = sse_usage(&response.body).expect("stream usage chunk");
        let snapshot3 = wait_snapshot(&proxy, 3);
        println!(
            "stream include_usage: server in={usage_in} out={usage_out} | proxy in={} out={}",
            snapshot3.input_tokens - snapshot2.input_tokens,
            snapshot3.output_tokens - snapshot2.output_tokens
        );
        assert_eq!(snapshot3.input_tokens - snapshot2.input_tokens, usage_in);
        assert_eq!(snapshot3.output_tokens - snapshot2.output_tokens, usage_out);

        // 4. Concurrency: two requests in parallel must both be counted.
        let base_in = snapshot3.input_tokens;
        let base_out = snapshot3.output_tokens;
        let mut handles = Vec::new();
        for _ in 0..2 {
            let mut client = api::Connection::new(&proxy_url).unwrap();
            let body = request(false, false);
            handles.push(thread::spawn(move || {
                let response = client
                    .post("/v1/chat/completions", &body, "", 120_000)
                    .expect("concurrent request");
                assert_eq!(response.status, 200);
                let value: Value = serde_json::from_str(&response.body).unwrap();
                (
                    value["usage"]["prompt_tokens"].as_u64().unwrap(),
                    value["usage"]["completion_tokens"].as_u64().unwrap(),
                )
            }));
        }
        let mut expected = (0, 0);
        for handle in handles {
            let usage = handle.join().unwrap();
            expected.0 += usage.0;
            expected.1 += usage.1;
        }
        let snapshot4 = wait_snapshot(&proxy, 5);
        println!(
            "concurrent: server in={} out={} | proxy delta in={} out={}",
            expected.0,
            expected.1,
            snapshot4.input_tokens - base_in,
            snapshot4.output_tokens - base_out
        );
        assert_eq!(snapshot4.input_tokens - base_in, expected.0);
        assert_eq!(snapshot4.output_tokens - base_out, expected.1);
    }
}
