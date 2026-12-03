//! Token-rate monitoring for OpenAI-compatible inference servers.
//!
//! `ct2mon` prefers the dedicated `GET /stats` endpoint of the translation
//! backend. Many OpenAI-compatible servers (llama.cpp, vLLM, SGLang, TGI,
//! TensorRT-LLM, Ollama, ...) do not implement it, but they do export
//! Prometheus metrics on `GET /metrics`. This module reads those cumulative
//! counters and computes throughput client side by differencing successive
//! polls, which is exactly what Prometheus `rate()` and Grafana dashboards do:
//!
//! ```text
//! tokens_per_second = (counter_now - counter_prev) / (timestamp_now - timestamp_prev)
//! ```
//!
//! Because counters are cumulative, the previous scrape is kept in memory per
//! backend. A server restart makes a counter drop; that sample is discarded
//! instead of reported as a negative rate.

use std::collections::HashMap;
use std::time::Instant;

/// Which endpoint family a backend answers.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SourceKind {
    /// Dedicated `GET /stats` endpoint (ct2 translation backend).
    #[default]
    Stats,
    /// Prometheus `GET /metrics` endpoint (llama.cpp, vLLM, SGLang, TGI, ...).
    Prometheus,
    /// `/stats` answered with cumulative totals but no time buckets.
    StatsDelta,
    /// Measured by ct2mon itself with small generation requests.
    Probe,
    /// Counted by the built-in reverse proxy from response usage (or a labeled
    /// estimate when the server does not report usage).
    Proxy,
    /// Polled from llama.cpp `GET /slots`, which reports the number of tokens
    /// decoded so far for the active request.
    Slots,
    /// Reconstructed from local plaintext HTTP SSE packets.
    Capture,
    /// OpenAI-compatible server that exposes neither usage counters nor metrics.
    ModelsOnly,
}

impl SourceKind {
    pub fn label(self) -> &'static str {
        match self {
            SourceKind::Stats => "GET /stats",
            SourceKind::Prometheus => "GET /metrics",
            SourceKind::StatsDelta => "GET /stats totals",
            SourceKind::Probe => "probe",
            SourceKind::Proxy => "proxy",
            SourceKind::Slots => "GET /slots",
            SourceKind::Capture => "capture",
            SourceKind::ModelsOnly => "no usage export",
        }
    }
}

/// How fresh the displayed token rate really is. Shown next to the rate cards
/// so an estimate is never presented as live data.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Precision {
    /// No usable source yet.
    #[default]
    None,
    /// Updated per token / per SSE chunk while generation runs.
    Live,
    /// Sampled counters, about one poll interval old.
    OneSecond,
    /// The server credits counters only when a request finishes.
    AfterRequest,
}

impl Precision {
    pub fn label(self) -> &'static str {
        match self {
            Precision::None => "no data",
            Precision::Live => "live",
            Precision::OneSecond => "1s",
            Precision::AfterRequest => "after request",
        }
    }
}

/// A parsed Prometheus body: every sample plus name-summed totals.
#[derive(Clone, Debug, Default)]
pub struct Metrics {
    /// `(normalised name, labels, value)` for every sample line.
    pub series: Vec<(String, String, f64)>,
    /// Values summed across labels, keyed by normalised name.
    pub totals: HashMap<String, f64>,
    /// Histograms keyed by base name (`name_bucket` / `name_sum` / `name_count`).
    pub histograms: HashMap<String, Histogram>,
}

/// A Prometheus histogram stored as `(upper bound, cumulative count)` pairs.
#[derive(Clone, Debug, Default)]
pub struct Histogram {
    pub buckets: Vec<(f64, f64)>,
    pub sum: Option<f64>,
    pub count: Option<f64>,
}

impl Histogram {
    /// Linear interpolation between bucket bounds, the same approximation
    /// Prometheus `histogram_quantile()` uses. Result in seconds.
    pub fn quantile(&self, q: f64) -> Option<f64> {
        let count = self.count?;
        if count <= 0.0 || self.buckets.is_empty() {
            return None;
        }
        let target = q * count;
        let mut previous_bound = 0.0;
        let mut previous_count = 0.0;
        for (bound, cumulative) in &self.buckets {
            if !bound.is_finite() {
                // "+Inf" bucket cannot resolve a percentile.
                break;
            }
            if *cumulative >= target {
                let span = *cumulative - previous_count;
                if span <= 0.0 {
                    return Some(*bound);
                }
                let fraction = (target - previous_count) / span;
                return Some(previous_bound + fraction * (*bound - previous_bound));
            }
            previous_bound = *bound;
            previous_count = *cumulative;
        }
        self.sum
            .filter(|sum| *sum > 0.0)
            .map(|sum| sum / count)
            .or(Some(previous_bound))
    }

    pub fn mean(&self) -> Option<f64> {
        match (self.sum, self.count) {
            (Some(sum), Some(count)) if count > 0.0 => Some(sum / count),
            _ => None,
        }
    }
}

/// Cumulative values extracted from one `/metrics` scrape.
#[derive(Clone, Debug)]
pub struct Sample {
    pub at: Instant,
    pub input_tokens: Option<f64>,
    pub output_tokens: Option<f64>,
    pub cached_tokens: Option<f64>,
    pub requests: Option<f64>,
    pub errors: Option<f64>,
    pub running: Option<f64>,
    pub waiting: Option<f64>,
    /// Cumulative seconds spent prefilling, when published.
    pub prompt_seconds: Option<f64>,
    /// Cumulative seconds spent generating, when published.
    pub generate_seconds: Option<f64>,
    /// Server-reported instantaneous throughput gauges, when published.
    pub input_gauge: Option<f64>,
    pub output_gauge: Option<f64>,
    pub e2e: Option<Histogram>,
    pub ttft: Option<Histogram>,
    pub per_output_token: Option<Histogram>,
}

impl Sample {
    fn new(at: Instant) -> Self {
        Self {
            at,
            input_tokens: None,
            output_tokens: None,
            cached_tokens: None,
            requests: None,
            errors: None,
            running: None,
            waiting: None,
            prompt_seconds: None,
            generate_seconds: None,
            input_gauge: None,
            output_gauge: None,
            e2e: None,
            ttft: None,
            per_output_token: None,
        }
    }
}

/// Token rates derived from two consecutive samples.
#[derive(Clone, Copy, Debug, Default)]
pub struct Rates {
    pub in_tps: f64,
    pub out_tps: f64,
    /// Seconds covered by the computed rate.
    pub window: f64,
    /// Prefill speed reported by the engine itself (tokens / busy prefill time).
    pub engine_in_tps: Option<f64>,
    /// Decode speed reported by the engine itself (tokens / busy decode time).
    pub engine_out_tps: Option<f64>,
    /// Cache reuse rate in tokens/s, when the server publishes cached counters.
    pub cached_tps: Option<f64>,
    /// Requests completed per second.
    pub req_per_sec: Option<f64>,
    /// Token counts the counters advanced during this window, when known.
    pub input_delta: Option<f64>,
    pub output_delta: Option<f64>,
    /// True when the numbers came from server gauges instead of counter deltas.
    pub reported: bool,
}

/// Token counts one llama.cpp `/slots` poll advanced, plus the running totals.
#[derive(Clone, Copy, Debug, Default)]
pub struct SlotCounts {
    pub input_delta: u64,
    pub output_delta: u64,
    pub cached_delta: u64,
    pub request_delta: u64,
    pub in_flight: u64,
    pub input_total: u64,
    pub output_total: u64,
    pub cached_total: u64,
    pub request_total: u64,
}

/// Progress of one slot as seen by the previous `/slots` poll.
#[derive(Clone, Copy, Debug, Default)]
struct SlotProgress {
    task: u64,
    processing: bool,
    /// Prompt tokens computed so far, excluding the prefix cache.
    processed: u64,
    /// Prefix-cache hit of the current request.
    cached: u64,
    /// Output tokens the engine reported for the current request.
    decoded: u64,
    /// `max_tokens` of the current request, recovered from `n_remain`.
    limit: Option<u64>,
}

impl SlotProgress {
    /// Sequence length before generation: prompt plus prefix cache.
    fn prompt_len(self) -> u64 {
        self.processed + self.cached
    }
}

/// Turns llama.cpp `/slots` polls into monotonic input and output token totals.
///
/// `/slots` describes only the request occupying a slot, and its progress
/// counters reset when that request finishes:
///
/// * `n_prompt_tokens` is the whole sequence length: prefix cache + prompt +
///   tokens generated so far.
/// * `n_prompt_tokens_processed` advances during prefill and then freezes.
/// * `n_prompt_tokens_cache` is the prefix-cache hit, excluded from
///   `llamacpp:prompt_tokens_total` as well.
/// * `next_token[].n_decoded` is the count of accepted generated tokens.
/// * `n_remain` is the remaining budget, so `n_decoded + n_remain` is the
///   request's `max_tokens` while it runs.
///
/// Live counting uses `n_prompt_tokens_processed` and `n_decoded`, the two
/// fields that report real progress. During speculative decoding
/// (`--spec-type draft-mtp`) the sequence also grows with draft tokens that may
/// be rejected, so `n_prompt_tokens` is not used as a live output counter.
///
/// When a request finishes, `n_prompt_tokens` is still the final sequence
/// length while `n_prompt_tokens_processed`, `n_prompt_tokens_cache` and
/// `n_decoded` read zero. That poll settles the request exactly:
/// `n_prompt_tokens + 1` equals the `usage.total_tokens` the same request
/// reports, which recovers the tokens generated between the last poll and
/// completion (up to a whole request when polling was slow).
#[derive(Clone, Debug, Default)]
pub struct SlotTracker {
    slots: HashMap<u64, SlotProgress>,
    input_total: u64,
    output_total: u64,
    cached_total: u64,
    request_total: u64,
}

impl SlotTracker {
    /// Fold one `/slots` body into the running totals.
    pub fn apply(&mut self, body: &str) -> Result<SlotCounts, String> {
        let value: serde_json::Value = serde_json::from_str(body)
            .map_err(|err| format!("failed to parse /slots: {err}"))?;
        let slots = match value.as_array() {
            Some(slots) => slots,
            None => return Err("/slots did not return an array".to_string()),
        };

        let mut counts = SlotCounts::default();
        for slot in slots {
            let id = read_number(slot, "id");
            let task = read_number(slot, "id_task");
            let processing = slot
                .get("is_processing")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let sequence = read_number(slot, "n_prompt_tokens");
            let processed = read_number(slot, "n_prompt_tokens_processed");
            let cached = read_number(slot, "n_prompt_tokens_cache");
            let decoded = decoded_tokens(slot);
            let limit = slot
                .get("next_token")
                .and_then(|value| value.as_array())
                .and_then(|list| list.first())
                .and_then(|entry| entry.get("n_remain"))
                .and_then(|value| value.as_i64())
                .filter(|remain| *remain >= 0)
                .map(|remain| (remain as u64).saturating_add(decoded));

            let previous = self.slots.get(&id).copied().unwrap_or_default();

            if processing {
                counts.in_flight += 1;
                // Progress inside one request only moves forward, so counters
                // that both fall back mean the slot switched to a new request,
                // even when llama.cpp reused the task id and no idle poll was
                // seen in between.
                let restarted = processed < previous.processed && decoded < previous.decoded;
                let switched =
                    !previous.processing || (task != 0 && task != previous.task) || restarted;
                let base = if switched {
                    counts.request_delta += 1;
                    SlotProgress::default()
                } else {
                    previous
                };

                let processed = processed.max(base.processed);
                let cached = cached.max(base.cached);
                let decoded = decoded.max(base.decoded);

                // Prompt tokens are credited as prefill computes them; the
                // prefix cache is tracked apart so totals match
                // `llamacpp:prompt_tokens_total`, which excludes cached prompts.
                counts.input_delta += processed - base.processed;
                counts.cached_delta += cached - base.cached;
                counts.output_delta += decoded - base.decoded;

                self.slots.insert(
                    id,
                    SlotProgress {
                        task,
                        processing: true,
                        processed,
                        cached,
                        decoded,
                        limit: limit.or(base.limit),
                    },
                );
            } else {
                if previous.processing {
                    let (settle_input, settle_output) = Self::settle(&previous, sequence);
                    counts.input_delta += settle_input;
                    counts.output_delta += settle_output;
                }
                self.slots.insert(id, SlotProgress { task, ..Default::default() });
            }
        }

        self.input_total = self.input_total.saturating_add(counts.input_delta);
        self.output_total = self.output_total.saturating_add(counts.output_delta);
        self.cached_total = self.cached_total.saturating_add(counts.cached_delta);
        self.request_total = self.request_total.saturating_add(counts.request_delta);

        counts.input_total = self.input_total;
        counts.output_total = self.output_total;
        counts.cached_total = self.cached_total;
        counts.request_total = self.request_total;
        Ok(counts)
    }

    /// What a finished request produced beyond what the live counters reported,
    /// as `(input tokens, output tokens)`.
    ///
    /// `sequence` is the `n_prompt_tokens` of the poll that found the slot idle:
    /// llama.cpp keeps the final sequence length there, and it is one less than
    /// the `usage.total_tokens` the request reports. Prompt tokens missed while
    /// prefill ran are recovered from the same arithmetic, because the total
    /// minus the generated tokens is the full prompt.
    fn settle(previous: &SlotProgress, sequence: u64) -> (u64, u64) {
        let total = sequence.saturating_add(1);
        let generated = total
            .saturating_sub(previous.prompt_len())
            .min(previous.limit.unwrap_or(u64::MAX));
        let prompt = total.saturating_sub(generated);
        let uncached = prompt.saturating_sub(previous.cached);
        (
            uncached.saturating_sub(previous.processed),
            generated.saturating_sub(previous.decoded),
        )
    }

    /// Forget every slot, e.g. after the backend URL changed.
    pub fn reset(&mut self) {
        self.slots.clear();
        self.input_total = 0;
        self.output_total = 0;
        self.cached_total = 0;
        self.request_total = 0;
    }
}

fn read_number(slot: &serde_json::Value, key: &str) -> u64 {
    slot.get(key)
        .and_then(|value| value.as_u64())
        .unwrap_or(0)
}

/// `next_token` holds one entry per slot in batch mode; sum their `n_decoded`.
fn decoded_tokens(slot: &serde_json::Value) -> u64 {
    slot.get("next_token")
        .and_then(|value| value.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|entry| entry.get("n_decoded").and_then(|value| value.as_u64()))
                .sum()
        })
        .unwrap_or(0)
}

/// Rolling rate state for one backend.
#[derive(Clone, Debug, Default)]
pub struct RateTracker {
    previous: Option<Sample>,
    pub source: SourceKind,
    /// Seconds between the last two usable scrapes.
    pub span: f64,
    /// Exponentially smoothed rates, so counters that only tick when a request
    /// completes (vLLM, TGI) do not render as a sawtooth.
    smooth_in: Option<f64>,
    smooth_out: Option<f64>,
}

const INPUT_TOKEN_CANDIDATES: &[&str] = &[
    "vllm:prompt_tokens_total",
    "sglang:prompt_tokens_total",
    "llamacpp:prompt_tokens_total",
    "llama_cpp:prompt_tokens_total",
    "ollama:prompt_tokens_total",
    "trtllm:request_input_tokens",
    "nvidia_llm:request_input_tokens",
    "genai:prompt_tokens_total",
    "tgi_request_input_length_sum",
    "vllm:request_prompt_tokens_sum",
    "sglang:prompt_tokens",
    "prompt_tokens_total",
    "input_tokens_total",
    "prompt_tokens",
    "input_tokens",
];

const OUTPUT_TOKEN_CANDIDATES: &[&str] = &[
    "vllm:generation_tokens_total",
    "sglang:generation_tokens_total",
    "llamacpp:tokens_predicted_total",
    "llama_cpp:completion_tokens_total",
    "ollama:generation_tokens_total",
    "trtllm:request_output_tokens",
    "nvidia_llm:request_output_tokens",
    "genai:completion_tokens_total",
    "tgi_request_generated_tokens_sum",
    "vllm:request_generation_tokens_sum",
    "sglang:generation_tokens",
    "completion_tokens_total",
    "generation_tokens_total",
    "output_tokens_total",
    "generated_tokens_total",
    "completion_tokens",
    "output_tokens",
];

const CACHED_TOKEN_CANDIDATES: &[&str] = &[
    "llamacpp:prompt_tokens_cached_total",
    "vllm:prompt_tokens_cached_total",
    "vllm:prefix_cache_hits_total",
    "sglang:cached_tokens_total",
    "prompt_tokens_cached_total",
];

const REQUEST_CANDIDATES: &[&str] = &[
    "vllm:request_success_total",
    "sglang:num_requests_total",
    "llamacpp:n_requests_total",
    "ollama:requests_total",
    "trtllm:request_success_total",
    "requests_total",
    "tgi_requests_total",
    "tgi_requests",
];

const ERROR_CANDIDATES: &[&str] = &[
    "llamacpp:requests_failed_total",
    "vllm:request_failure_total",
    "sglang:num_requests_failed_total",
    "ollama:requests_failed_total",
    "errors_total",
    "request_errors_total",
];

const RUNNING_CANDIDATES: &[&str] = &[
    "vllm:num_requests_running",
    "sglang:num_running_reqs",
    "llamacpp:requests_processing",
    "ollama:requests_running",
    "trtllm:num_requests_running",
    "tgi_batch_current_size",
    "num_requests_running",
    "active_requests",
    "in_flight",
];

const WAITING_CANDIDATES: &[&str] = &[
    "vllm:num_requests_waiting",
    "sglang:num_queue_reqs",
    "llamacpp:requests_deferred",
    "trtllm:num_requests_waiting",
    "num_requests_waiting",
    "queued_requests",
];

const PROMPT_SECONDS_CANDIDATES: &[&str] = &[
    "llamacpp:prompt_seconds_total",
    "vllm:request_prefill_time_seconds_sum",
    "sglang:prefill_time_seconds_sum",
    "prompt_seconds_total",
];

const GENERATE_SECONDS_CANDIDATES: &[&str] = &[
    "llamacpp:tokens_predicted_seconds_total",
    "vllm:request_decode_time_seconds_sum",
    "sglang:decode_time_seconds_sum",
    "generate_seconds_total",
];

const INPUT_GAUGE_CANDIDATES: &[&str] = &[
    "llamacpp:prompt_tokens_seconds",
    "vllm:prompt_tokens_seconds",
    "prompt_tokens_per_second",
    "input_tokens_per_second",
];

const OUTPUT_GAUGE_CANDIDATES: &[&str] = &[
    "llamacpp:predicted_tokens_seconds",
    "vllm:generation_tokens_seconds",
    "sglang:gen_throughput",
    "generation_tokens_per_second",
    "output_tokens_per_second",
];

const E2E_HISTOGRAMS: &[&str] = &[
    "vllm:e2e_request_latency_seconds",
    "sglang:e2e_request_latency_seconds",
    "llamacpp:requests_processing_seconds",
    "trtllm:request_latency_seconds",
    "http_request_duration_seconds",
    "request_duration_seconds",
];

const TTFT_HISTOGRAMS: &[&str] = &[
    "vllm:time_to_first_token_seconds",
    "sglang:time_to_first_token_seconds",
    "trtllm:request_first_token_latency_seconds",
    "time_to_first_token_seconds",
];

const PER_OUTPUT_TOKEN_HISTOGRAMS: &[&str] = &[
    "vllm:inter_token_latency_seconds",
    "vllm:request_time_per_output_token_seconds",
    "sglang:inter_token_latency_seconds",
    "trtllm:request_time_per_output_token_seconds",
];

/// True when a body looks like a Prometheus text exposition.
pub fn looks_like_prometheus(body: &str) -> bool {
    let mut samples = 0;
    let mut declared = false;
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("# TYPE ") || line.starts_with("# HELP ") {
            declared = true;
            continue;
        }
        if parse_sample(line).is_some() {
            samples += 1;
        }
        if samples >= 4 {
            break;
        }
    }
    samples >= 2 || (declared && samples >= 1)
}

/// Parse a Prometheus text exposition.
pub fn parse(body: &str) -> Metrics {
    let mut parsed = Metrics::default();
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("#") {
            continue;
        }
        let Some((key, labels, value)) = parse_sample(line) else {
            continue;
        };
        let base = key.strip_suffix("_bucket").map(|base| base.to_string());
        let bound = match base.as_ref() {
            Some(_) => Some(parse_le(&labels)),
            None => None,
        };
        *parsed.totals.entry(key.clone()).or_insert(0.0) += value;

        if let (Some(base), Some(bound)) = (base, bound) {
            parsed
                .histograms
                .entry(base)
                .or_default()
                .buckets
                .push((bound, value));
        } else if let Some(base) = key.strip_suffix("_sum") {
            parsed.histograms.entry(base.to_string()).or_default().sum = Some(value);
        } else if let Some(base) = key.strip_suffix("_count") {
            parsed.histograms.entry(base.to_string()).or_default().count = Some(value);
        }
        parsed.series.push((key, labels, value));
    }
    for histogram in parsed.histograms.values_mut() {
        histogram
            .buckets
            .sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        histogram.buckets.dedup_by(|a, b| a.0 == b.0);
    }
    parsed
}

/// Split `name{labels} value` into its parts.
fn parse_sample(line: &str) -> Option<(String, String, f64)> {
    let split_at = line.rfind(' ')?;
    let (head, tail) = (line[..split_at].trim(), line[split_at + 1..].trim());
    if head.is_empty() || tail.is_empty() {
        return None;
    }
    let value: f64 = tail.parse().ok()?;
    if !value.is_finite() {
        return None;
    }
    let (name, labels) = match head.find('{') {
        Some(index) => (
            normalize(&head[..index]),
            head[index + 1..head.rfind('}').unwrap_or(head.len())].to_string(),
        ),
        None => (normalize(head), String::new()),
    };
    if name.is_empty() {
        return None;
    }
    Some((name, labels, value))
}

/// Lowercase the name and unify `:` with `_` so `vllm:x` and `vllm_x` match.
fn normalize(input: &str) -> String {
    input
        .trim()
        .to_ascii_lowercase()
        .replace(':', "_")
        .replace('-', "_")
}

/// Look up a value by candidate names: exact match first, then suffix match so
/// unknown server prefixes still resolve. Labelled series are summed.
fn lookup(metrics: &Metrics, candidates: &[&str]) -> Option<f64> {
    for candidate in candidates {
        let key = normalize(candidate);
        if let Some(value) = metrics.totals.get(&key) {
            return Some(*value);
        }
    }
    for candidate in candidates {
        let key = normalize(candidate);
        let mut total = 0.0;
        let mut found = false;
        for (name, value) in &metrics.totals {
            if name != &key && name.ends_with(&key) {
                total += *value;
                found = true;
            }
        }
        if found {
            return Some(total);
        }
    }
    None
}

/// Sum samples whose name matches a candidate and whose labels contain `needle`.
fn lookup_labelled(metrics: &Metrics, candidates: &[&str], needle: &str) -> Option<f64> {
    let needle = needle.to_ascii_lowercase();
    for candidate in candidates {
        let key = normalize(candidate);
        let mut total = 0.0;
        let mut found = false;
        for (name, labels, value) in &metrics.series {
            if (name == &key || name.ends_with(&key)) && labels.to_lowercase().contains(&needle) {
                total += *value;
                found = true;
            }
        }
        if found {
            return Some(total);
        }
    }
    None
}

fn find_histogram(metrics: &Metrics, candidates: &[&str]) -> Option<Histogram> {
    for candidate in candidates {
        let key = normalize(candidate);
        if let Some(histogram) = metrics.histograms.get(&key) {
            return Some(histogram.clone());
        }
    }
    for candidate in candidates {
        let key = normalize(candidate);
        for (name, histogram) in &metrics.histograms {
            if name.ends_with(&key) {
                return Some(histogram.clone());
            }
        }
    }
    None
}

fn parse_le(labels: &str) -> f64 {
    for part in labels.split(',') {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        if key.trim() == "le" {
            let value = value.trim().trim_matches('"');
            if value == "+Inf" || value.eq_ignore_ascii_case("inf") {
                return f64::INFINITY;
            }
            return value.parse::<f64>().unwrap_or(f64::INFINITY);
        }
    }
    f64::INFINITY
}

/// Extract the cumulative values ct2mon cares about from one scrape.
pub fn sample(metrics: &Metrics) -> Sample {
    let errors = lookup(metrics, ERROR_CANDIDATES).or_else(|| {
        lookup_labelled(metrics, &["http_requests_total", "grpc_requests_total", "requests_total"], "5xx")
    });

    Sample {
        at: Instant::now(),
        input_tokens: lookup(metrics, INPUT_TOKEN_CANDIDATES),
        output_tokens: lookup(metrics, OUTPUT_TOKEN_CANDIDATES),
        cached_tokens: lookup(metrics, CACHED_TOKEN_CANDIDATES),
        requests: lookup(metrics, REQUEST_CANDIDATES),
        errors,
        running: lookup(metrics, RUNNING_CANDIDATES),
        waiting: lookup(metrics, WAITING_CANDIDATES),
        prompt_seconds: lookup(metrics, PROMPT_SECONDS_CANDIDATES),
        generate_seconds: lookup(metrics, GENERATE_SECONDS_CANDIDATES),
        input_gauge: lookup(metrics, INPUT_GAUGE_CANDIDATES),
        output_gauge: lookup(metrics, OUTPUT_GAUGE_CANDIDATES),
        e2e: find_histogram(metrics, E2E_HISTOGRAMS),
        ttft: find_histogram(metrics, TTFT_HISTOGRAMS),
        per_output_token: find_histogram(metrics, PER_OUTPUT_TOKEN_HISTOGRAMS),
    }
}

impl RateTracker {
    /// Compute rates from a fresh `/metrics` body.
    pub fn update_metrics(&mut self, body: &str) -> Rates {
        self.source = SourceKind::Prometheus;
        let parsed = parse(body);
        let rates = self.apply(sample(&parsed));
        rates
    }

    /// Compute rates from cumulative totals reported by a `/stats` endpoint that
    /// has no time buckets.
    pub fn update_totals(
        &mut self,
        input: Option<f64>,
        output: Option<f64>,
        cached: Option<f64>,
        requests: Option<f64>,
    ) -> Rates {
        self.update_cumulative(SourceKind::StatsDelta, input, output, cached, requests)
    }

    /// Rates from the built-in proxy, which reports cumulative token totals.
    pub fn update_proxy(
        &mut self,
        input: Option<f64>,
        output: Option<f64>,
        requests: Option<f64>,
    ) -> Rates {
        self.update_cumulative(SourceKind::Proxy, input, output, None, requests)
    }

    /// Rates from llama.cpp `/slots`, accumulated by the monitor.
    pub fn update_slots(&mut self, counts: &SlotCounts) -> Rates {
        self.update_cumulative(
            SourceKind::Slots,
            Some(counts.input_total as f64),
            Some(counts.output_total as f64),
            Some(counts.cached_total as f64),
            Some(counts.request_total as f64),
        )
    }

    /// Rates reconstructed from captured plaintext HTTP traffic.
    pub fn update_capture(
        &mut self,
        input: Option<f64>,
        output: Option<f64>,
        requests: Option<f64>,
    ) -> Rates {
        self.update_cumulative(SourceKind::Capture, input, output, None, requests)
    }

    fn update_cumulative(
        &mut self,
        source: SourceKind,
        input: Option<f64>,
        output: Option<f64>,
        cached: Option<f64>,
        requests: Option<f64>,
    ) -> Rates {
        self.source = source;
        let mut current = Sample::new(Instant::now());
        current.input_tokens = input;
        current.output_tokens = output;
        current.cached_tokens = cached;
        current.requests = requests;
        // Keep the previous gauges irrelevant: deltas are authoritative.
        if let Some(previous) = &self.previous {
            current.input_gauge = previous.input_gauge;
            current.output_gauge = previous.output_gauge;
        }
        self.apply(current)
    }

    /// Differenced the current sample against the previous one.
    fn apply(&mut self, current: Sample) -> Rates {
        let Some(previous) = self.previous.clone() else {
            // First scrape: fall back to server gauges when they are non-zero.
            let input = current.input_gauge.unwrap_or(0.0);
            let output = current.output_gauge.unwrap_or(0.0);
            self.previous = Some(current);
            self.span = 0.0;
            return Rates {
                in_tps: input,
                out_tps: output,
                window: 1.0,
                reported: true,
                ..Default::default()
            };
        };

        let span = current.at.duration_since(previous.at).as_secs_f64();
        if span <= 0.0 {
            return Rates::default();
        }
        self.span = span;

        let mut rates = Rates {
            window: span,
            in_tps: delta(previous.input_tokens, current.input_tokens, span).unwrap_or(0.0),
            out_tps: delta(previous.output_tokens, current.output_tokens, span).unwrap_or(0.0),
            input_delta: positive_delta(previous.input_tokens, current.input_tokens),
            output_delta: positive_delta(previous.output_tokens, current.output_tokens),
            cached_tps: delta(previous.cached_tokens, current.cached_tokens, span),
            req_per_sec: delta(previous.requests, current.requests, span),
            engine_in_tps: engine_rate(
                previous.input_tokens,
                current.input_tokens,
                previous.prompt_seconds,
                current.prompt_seconds,
            ),
            engine_out_tps: engine_rate(
                previous.output_tokens,
                current.output_tokens,
                previous.generate_seconds,
                current.generate_seconds,
            ),
            reported: false,
        };

        // A server may only publish instantaneous gauges (no cumulative
        // counters). Prefer real deltas, otherwise use the gauge value.
        if previous.input_tokens.is_none() && previous.output_tokens.is_none() {
            rates.in_tps = current.input_gauge.unwrap_or(0.0);
            rates.out_tps = current.output_gauge.unwrap_or(0.0);
            rates.reported = true;
        }

        // A histogram of seconds per generated token is a cumulative average of
        // decode speed; use it when the server publishes no busy-time counter.
        if rates.engine_out_tps.is_none() {
            rates.engine_out_tps = current
                .per_output_token
                .as_ref()
                .and_then(|hist| hist.mean())
                .filter(|seconds| *seconds > 0.0)
                .map(|seconds| 1.0 / seconds);
        }

        // Counters advance in bursts (vLLM credits tokens when a request
        // finishes), so damp the raw difference with an exponential moving
        // average tuned to the poll interval. The proxy, `/slots` and packet
        // capture already publish tokens as they are generated, so their
        // samples need no damping and should track generation in real time.
        let alpha = if matches!(
            self.source,
            SourceKind::Proxy | SourceKind::Slots | SourceKind::Capture
        ) {
            1.0
        } else {
            (span / (span + SMOOTH_SECONDS)).clamp(0.05, 0.9)
        };
        rates.in_tps = smooth(&mut self.smooth_in, rates.in_tps, alpha);
        rates.out_tps = smooth(&mut self.smooth_out, rates.out_tps, alpha);

        self.previous = Some(current);
        rates
    }

    /// Rates measured by a ct2mon probe request, when the server exports nothing.
    ///
    /// The prompt-token rate is prompt tokens over the whole request, matching
    /// the wall-clock definition used for counter differences.
    pub fn update_probe(&mut self, prompt_tokens: f64, completion_tokens: f64, seconds: f64) -> Rates {
        self.source = SourceKind::Probe;
        let seconds = seconds.max(0.001);
        let alpha = (seconds / (seconds + SMOOTH_SECONDS)).clamp(0.05, 0.9);
        Rates {
            in_tps: smooth(&mut self.smooth_in, prompt_tokens / seconds, alpha),
            out_tps: smooth(&mut self.smooth_out, completion_tokens / seconds, alpha),
            input_delta: Some(prompt_tokens.max(0.0)),
            output_delta: Some(completion_tokens.max(0.0)),
            req_per_sec: Some(1.0 / seconds),
            window: seconds,
            reported: true,
            ..Default::default()
        }
    }

    /// Cumulative values of the most recent scrape, for totals and latency.
    pub fn latest(&self) -> Option<&Sample> {
        self.previous.as_ref()
    }

    /// Forget the baseline, e.g. after the backend URL changed.
    pub fn reset(&mut self) {
        self.previous = None;
        self.span = 0.0;
        self.smooth_in = None;
        self.smooth_out = None;
    }
}

/// How many seconds of history the smoothing keeps.
const SMOOTH_SECONDS: f64 = 4.0;

fn smooth(state: &mut Option<f64>, value: f64, alpha: f64) -> f64 {
    let smoothed = match *state {
        Some(previous) => previous + (value - previous) * alpha,
        None => value,
    };
    *state = Some(smoothed);
    smoothed
}

/// Rate of a cumulative counter; `None` when a reset or a missing series makes
/// the difference meaningless.
fn delta(previous: Option<f64>, current: Option<f64>, span: f64) -> Option<f64> {
    let (previous, current) = (previous?, current?);
    if span <= 0.0 || current < previous {
        return None;
    }
    Some((current - previous) / span)
}

/// Token counts a counter advanced by, ignoring resets.
fn positive_delta(previous: Option<f64>, current: Option<f64>) -> Option<f64> {
    let (previous, current) = (previous?, current?);
    if current < previous {
        return None;
    }
    Some(current - previous)
}

/// Speed relative to the time the engine actually spent busy, which is what
/// "generation speed" means for a single request.
fn engine_rate(
    previous_tokens: Option<f64>,
    current_tokens: Option<f64>,
    previous_seconds: Option<f64>,
    current_seconds: Option<f64>,
) -> Option<f64> {
    let tokens = delta(previous_tokens, current_tokens, 1.0)?;
    let seconds = delta(previous_seconds, current_seconds, 1.0)?;
    if seconds < 0.05 {
        return None;
    }
    Some(tokens / seconds)
}

/// Human-readable hint for a backend that exposes no usage source at all.
pub fn missing_source_hint() -> String {
    "backend exposes no token usage (tried /stats and /metrics); enable the built-in proxy (Settings: x) and point the client base_url at it".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const LLAMA_SCRAPE: &str = concat!(
        "# HELP llamacpp_prompt_tokens_total\n",
        "llamacpp:prompt_tokens_total 1.72878e+06\n",
        "llamacpp:prompt_tokens_cached_total 900000\n",
        "llamacpp:tokens_predicted_total 123456\n",
        "llamacpp:prompt_seconds_total 421.5\n",
        "llamacpp:tokens_predicted_seconds_total 210.25\n",
        "llamacpp:requests_processing 2\n",
        "llamacpp:requests_deferred 1\n",
    );

    #[test]
    fn parses_scientific_notation_and_labels() {
        let metrics = parse(LLAMA_SCRAPE);
        assert!(looks_like_prometheus(LLAMA_SCRAPE));
        assert_eq!(metrics.totals["llamacpp_prompt_tokens_total"], 1_728_780.0);
        assert_eq!(metrics.totals["llamacpp_requests_processing"], 2.0);
    }

    #[test]
    fn counter_deltas_become_token_rates() {
        let mut tracker = RateTracker::default();
        // First scrape only establishes the baseline.
        tracker.update_metrics(LLAMA_SCRAPE);
        let mut next = parse(LLAMA_SCRAPE);
        next.totals
            .insert("llamacpp_prompt_tokens_total".into(), 1_728_780.0 + 400.0);
        next.totals
            .insert("llamacpp_tokens_predicted_total".into(), 123_956.0);
        next.totals
            .insert("llamacpp_tokens_predicted_seconds_total".into(), 212.25);
        let rates = tracker.apply(Sample {
            at: Instant::now() + Duration::from_secs(2),
            ..sample(&next)
        });
        assert_eq!(tracker.source, SourceKind::Prometheus);
        assert!((rates.in_tps - 200.0).abs() < 1.0, "in_tps {}", rates.in_tps);
        assert!((rates.out_tps - 250.0).abs() < 1.0, "out_tps {}", rates.out_tps);
        // 500 generated tokens over 2 busy seconds.
        assert!((rates.engine_out_tps.unwrap_or(0.0) - 250.0).abs() < 1.0);
    }

    #[test]
    fn counter_resets_do_not_produce_negative_rates() {
        let mut tracker = RateTracker::default();
        let rates = tracker.update_totals(Some(100.0), Some(50.0), None, Some(4.0));
        assert_eq!(rates.in_tps, 0.0);
        let rates = tracker.update_totals(Some(10.0), Some(5.0), None, Some(6.0));
        assert_eq!(rates.in_tps, 0.0);
        assert_eq!(rates.out_tps, 0.0);
        assert!(rates.input_delta.is_none());
    }

    #[test]
    fn histogram_quantile_and_mean() {
        let metrics = parse(concat!(
            "vllm:e2e_request_latency_seconds_bucket{le=\"0.1\"} 1\n",
            "vllm:e2e_request_latency_seconds_bucket{le=\"1\"} 4\n",
            "vllm:e2e_request_latency_seconds_bucket{le=\"+Inf\"} 5\n",
            "vllm:e2e_request_latency_seconds_sum 6.5\n",
            "vllm:e2e_request_latency_seconds_count 5\n",
        ));
        let histogram = sample(&metrics)
            .e2e
            .expect("histogram parsed");
        assert_eq!(histogram.count, Some(5.0));
        assert!((histogram.mean().unwrap() - 1.3).abs() < 1e-9);
        let p50 = histogram.quantile(0.5).expect("p50");
        assert!((0.1..=1.0).contains(&p50), "p50 {p50}");
    }

    /// Polls taken from a live llama.cpp server (speculative decoding enabled,
    /// prefix cache warm). The request asked for max_tokens=100 and finished
    /// with usage prompt_tokens=73 (42 cached) and completion_tokens=100.
    const SLOTS_DECODING: &[&str] = &[
        r#"[{"id":0,"id_task":3724,"is_processing":true,"n_prompt_tokens":180,"n_prompt_tokens_processed":0,"n_prompt_tokens_cache":0,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":100,"n_decoded":0}]}]"#,
        r#"[{"id":0,"id_task":3724,"is_processing":true,"n_prompt_tokens":69,"n_prompt_tokens_processed":0,"n_prompt_tokens_cache":42,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":100,"n_decoded":0}]}]"#,
        r#"[{"id":0,"id_task":3724,"is_processing":true,"n_prompt_tokens":69,"n_prompt_tokens_processed":27,"n_prompt_tokens_cache":42,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":100,"n_decoded":0}]}]"#,
        r#"[{"id":0,"id_task":3724,"is_processing":true,"n_prompt_tokens":79,"n_prompt_tokens_processed":31,"n_prompt_tokens_cache":42,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":97,"n_decoded":3}]}]"#,
        r#"[{"id":0,"id_task":3724,"is_processing":true,"n_prompt_tokens":116,"n_prompt_tokens_processed":31,"n_prompt_tokens_cache":42,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":60,"n_decoded":40}]}]"#,
        r#"[{"id":0,"id_task":3724,"is_processing":true,"n_prompt_tokens":166,"n_prompt_tokens_processed":31,"n_prompt_tokens_cache":42,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":10,"n_decoded":90}]}]"#,
        // The request finished between two polls: progress counters are zero
        // while n_prompt_tokens still holds the final sequence length.
        r#"[{"id":0,"id_task":3736,"is_processing":false,"n_prompt_tokens":172,"n_prompt_tokens_processed":0,"n_prompt_tokens_cache":0,"next_token":[{"has_next_token":false,"has_new_line":false,"n_remain":-1,"n_decoded":0}]}]"#,
    ];

    fn apply_all(tracker: &mut SlotTracker, polls: &[&str]) -> SlotCounts {
        let mut last = SlotCounts::default();
        for poll in polls {
            last = tracker.apply(poll).expect("parse slots");
        }
        last
    }

    #[test]
    fn slots_count_live_progress_and_settle_the_finished_request() {
        let mut tracker = SlotTracker::default();
        let counts = apply_all(&mut tracker, SLOTS_DECODING);

        // usage: prompt_tokens=73 of which 42 cached, completion_tokens=100.
        // n_decoded had only reached 90, so the tail is settled at completion.
        assert_eq!(counts.input_total, 31, "uncached prompt tokens");
        assert_eq!(counts.cached_total, 42, "prefix cache");
        assert_eq!(counts.output_total, 100, "generated tokens");
        assert_eq!(counts.request_total, 1, "requests");
        assert_eq!(counts.in_flight, 0);
    }

    #[test]
    fn slots_input_total_matches_metrics_counter_convention() {
        // llamacpp:prompt_tokens_total also excludes cached prompt tokens.
        let mut tracker = SlotTracker::default();
        let first = tracker.apply(SLOTS_DECODING[0]).unwrap();
        assert_eq!(first.input_total, 0, "no prefill progress yet");
        let counts = apply_all(&mut tracker, &SLOTS_DECODING[1..]);
        assert_eq!(counts.input_total, 31);
    }

    #[test]
    fn slots_respect_max_tokens_when_a_prompt_is_only_partly_observed() {
        // Live capture of a max_tokens=4 request: prefill was sampled at 15 of
        // 19 prompt tokens and generation never appeared in a poll, yet the idle
        // slot reported n_prompt_tokens=64 (total_tokens=65).
        let polls = [
            r#"[{"id":0,"id_task":10,"is_processing":true,"n_prompt_tokens":44,"n_prompt_tokens_processed":2,"n_prompt_tokens_cache":42,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":4,"n_decoded":0}]}]"#,
            r#"[{"id":0,"id_task":10,"is_processing":true,"n_prompt_tokens":57,"n_prompt_tokens_processed":15,"n_prompt_tokens_cache":42,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":4,"n_decoded":0}]}]"#,
            r#"[{"id":0,"id_task":12,"is_processing":false,"n_prompt_tokens":64,"n_prompt_tokens_processed":0,"n_prompt_tokens_cache":0,"next_token":[{"has_next_token":false,"has_new_line":false,"n_remain":-1,"n_decoded":0}]}]"#,
        ];
        let mut tracker = SlotTracker::default();
        let counts = apply_all(&mut tracker, &polls);

        // timings: prompt_n=19, predicted_n=4. Without the n_remain budget the
        // settlement would claim eight generated tokens.
        assert_eq!(counts.input_total, 19);
        assert_eq!(counts.cached_total, 42);
        assert_eq!(counts.output_total, 4);
    }

    #[test]
    fn slots_settle_requests_that_stop_at_the_eos_token() {
        // Live capture: max_tokens=200, the model answered in 46 tokens.
        let polls = [
            r#"[{"id":0,"id_task":20,"is_processing":true,"n_prompt_tokens":103,"n_prompt_tokens_processed":0,"n_prompt_tokens_cache":42,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":200,"n_decoded":0}]}]"#,
            r#"[{"id":0,"id_task":20,"is_processing":true,"n_prompt_tokens":103,"n_prompt_tokens_processed":19,"n_prompt_tokens_cache":42,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":200,"n_decoded":0}]}]"#,
            r#"[{"id":0,"id_task":20,"is_processing":true,"n_prompt_tokens":140,"n_prompt_tokens_processed":19,"n_prompt_tokens_cache":42,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":163,"n_decoded":37}]}]"#,
            r#"[{"id":0,"id_task":22,"is_processing":false,"n_prompt_tokens":106,"n_prompt_tokens_processed":0,"n_prompt_tokens_cache":0,"next_token":[{"has_next_token":false,"has_new_line":false,"n_remain":-1,"n_decoded":0}]}]"#,
        ];
        let mut tracker = SlotTracker::default();
        let counts = apply_all(&mut tracker, &polls);

        // usage: prompt_tokens=61 (42 cached), completion_tokens=46.
        assert_eq!(counts.input_total, 19);
        assert_eq!(counts.cached_total, 42);
        assert_eq!(counts.output_total, 46);
        assert_eq!(counts.request_total, 1);
    }

    #[test]
    fn slots_reuse_after_a_request_without_an_idle_poll() {
        // Two consecutive requests on one slot, the second starting before the
        // monitor happened to see the slot idle.
        let polls = [
            r#"[{"id":0,"id_task":30,"is_processing":true,"n_prompt_tokens":15,"n_prompt_tokens_processed":10,"n_prompt_tokens_cache":0,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":3,"n_decoded":5}]}]"#,
            r#"[{"id":0,"id_task":31,"is_processing":true,"n_prompt_tokens":17,"n_prompt_tokens_processed":6,"n_prompt_tokens_cache":0,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":10,"n_decoded":0}]}]"#,
            r#"[{"id":0,"id_task":31,"is_processing":true,"n_prompt_tokens":23,"n_prompt_tokens_processed":17,"n_prompt_tokens_cache":0,"next_token":[{"has_next_token":true,"has_new_line":true,"n_remain":4,"n_decoded":6}]}]"#,
            r#"[{"id":0,"id_task":32,"is_processing":false,"n_prompt_tokens":26,"n_prompt_tokens_processed":0,"n_prompt_tokens_cache":0,"next_token":[{"has_next_token":false,"has_new_line":false,"n_remain":-1,"n_decoded":0}]}]"#,
        ];
        let mut tracker = SlotTracker::default();
        let counts = apply_all(&mut tracker, &polls);

        // First request: 10 prompt tokens, 5 generated. Second: 17 prompt
        // tokens, 10 generated. n_prompt_tokens of each poll is the length of
        // the sequence the slot is holding.
        assert_eq!(counts.input_total, 27);
        assert_eq!(counts.output_total, 15);
        assert_eq!(counts.request_total, 2);
    }

    #[test]
    fn slots_ignore_an_idle_backend() {
        let mut tracker = SlotTracker::default();
        let idle = r#"[{"id":0,"id_task":0,"is_processing":false,"n_prompt_tokens":0,"n_prompt_tokens_processed":0,"n_prompt_tokens_cache":0,"next_token":[{"has_next_token":false,"has_new_line":false,"n_remain":-1,"n_decoded":0}]}]"#;
        for _ in 0..4 {
            let counts = tracker.apply(idle).unwrap();
            assert_eq!(counts.input_total, 0);
            assert_eq!(counts.output_total, 0);
            assert_eq!(counts.request_total, 0);
            assert_eq!(counts.in_flight, 0);
        }
    }

    #[test]
    fn slots_reject_a_response_that_is_not_an_array() {
        let mut tracker = SlotTracker::default();
        assert!(tracker.apply(r#"{"error":"nope"}"#).is_err());
        assert!(tracker.apply("not json").is_err());
    }

    #[test]
    fn probe_rates_use_reported_usage() {
        let mut tracker = RateTracker::default();
        tracker.reset();
        let rates = tracker.update_probe(32.0, 64.0, 2.0);
        assert_eq!(tracker.source, SourceKind::Probe);
        assert!((rates.out_tps - 32.0).abs() < 1.0, "out_tps {}", rates.out_tps);
    }
}
