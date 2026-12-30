use std::cmp::Ordering;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::backend::Backend as RatatuiBackend;
use ratatui::Terminal;

use crate::api::{self, Recent, Snapshot};
use crate::capture::Sniffer;
use crate::config::{config_path, Backend, Config, Mode};
use crate::metrics::{self, RateTracker, SourceKind};
use crate::module::{self, ModuleSpec};
use crate::proc::{ProcInfo, ProcSampler};
use crate::proxy::ProxyHandle;
use crate::system::{SystemSampler, SystemStats};
use crate::ui;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Dashboard,
    Requests,
    System,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Url,
    Key,
    Name,
    Model,
    Poll,
    Proc,
    Probe,
    ProxyListen,
    Filter,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Cpu,
    Mem,
    Rss,
    Gpu0,
    Gpu1,
    Gpu2,
    Net,
    Read,
    Write,
    Pid,
    User,
    Name,
}

impl SortKey {
    pub fn next(self) -> Self {
        match self {
            SortKey::Cpu => SortKey::Mem,
            SortKey::Mem => SortKey::Rss,
            SortKey::Rss => SortKey::Gpu0,
            SortKey::Gpu0 => SortKey::Gpu1,
            SortKey::Gpu1 => SortKey::Gpu2,
            SortKey::Gpu2 => SortKey::Net,
            SortKey::Net => SortKey::Read,
            SortKey::Read => SortKey::Write,
            SortKey::Write => SortKey::Pid,
            SortKey::Pid => SortKey::User,
            SortKey::User => SortKey::Name,
            SortKey::Name => SortKey::Cpu,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortKey::Cpu => "CPU",
            SortKey::Mem => "MEM",
            SortKey::Rss => "RSS",
            SortKey::Gpu0 => "GPU0",
            SortKey::Gpu1 => "GPU1",
            SortKey::Gpu2 => "GPU2",
            SortKey::Net => "NET",
            SortKey::Read => "READ",
            SortKey::Write => "WRITE",
            SortKey::Pid => "PID",
            SortKey::User => "USER",
            SortKey::Name => "COMMAND",
        }
    }

    pub fn default_desc(self) -> bool {
        !matches!(self, SortKey::Pid | SortKey::User | SortKey::Name)
    }
}

pub struct InputState {
    pub field: Field,
    pub buffer: String,
}

/// Pending signal confirmation for the process table (`k` kill / `t` stop).
/// The signal is only sent once the user confirms the prompt.
pub struct ConfirmState {
    pub pid: u32,
    pub cmd: String,
    /// True sends SIGKILL (kill); false sends SIGTERM (stop).
    pub force: bool,
}

/// One point of the dashboard history and the CSV export.
pub struct Sample {
    pub ts: u64,
    pub in_tps: f64,
    pub out_tps: f64,
    pub in_flight: u64,
    pub p50: f64,
    pub p95: f64,
    pub errors: u64,
}

/// What the worker thread is currently reading from the backend.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    Stats,
    Metrics,
    Slots,
    Capture,
    Probe,
    /// The backend exposes no usage endpoint and probe mode is off.
    Unavailable,
}

impl Source {
    pub fn kind(self) -> SourceKind {
        match self {
            Source::Stats => SourceKind::Stats,
            Source::Metrics => SourceKind::Prometheus,
            Source::Slots => SourceKind::Slots,
            Source::Capture => SourceKind::Capture,
            Source::Probe => SourceKind::Probe,
            Source::Unavailable => SourceKind::ModelsOnly,
        }
    }
}

pub struct Target {
    pub backend: Backend,
    pub poll_ms: u64,
    pub probe_ms: u64,
    pub probe_tokens: u64,
    pub enabled: bool,
}

/// Messages from the polling thread to the UI thread. Raw payloads: all rate
/// math happens on the UI side so a single tracker owns the counter baseline.
pub enum Update {
    Snapshot(Snapshot),
    Metrics(String),
    Slots(String),
    Probe {
        seconds: f64,
        prompt_tokens: u64,
        completion_tokens: u64,
        route: &'static str,
        /// False when the server reported no `usage` and the counts are assumed.
        measured: bool,
    },
    Models(Vec<String>),
    Source {
        source: SourceKind,
        service: api::ServiceKind,
        note: String,
    },
    Error(String),
}

const POLL_TIMEOUT_MS: u64 = 2_000;
/// llama.cpp `/slots` is cheap; poll it fast enough to look live.
const SLOTS_POLL_MS: u64 = 250;
/// Slowest repaint interval when nothing changed: keeps the screen alive
/// without rebuilding the widget tree on every poll tick.
const IDLE_REDRAW_MS: u64 = 1_000;


pub struct App {
    pub config: Config,
    /// Dashboard module selection coming from the command line. `None` means
    /// "use the config file"; `Esc` clears it at runtime.
    pub dashboard_override: Option<Vec<&'static ModuleSpec>>,
    pub snapshot: Option<Snapshot>,
    pub error: Option<String>,
    pub samples: VecDeque<Sample>,
    pub activity: VecDeque<Recent>,
    pub system: SystemStats,
    pub monitoring: bool,
    pub tab: Tab,
    pub selected: usize,
    pub input: Option<InputState>,
    /// Confirmation prompt for killing/stopping a process (System page).
    pub confirm: Option<ConfirmState>,
    pub status: Option<(String, Instant)>,
    pub in_tps: f64,
    pub out_tps: f64,
    pub engine_in_tps: Option<f64>,
    pub engine_out_tps: Option<f64>,
    /// Prompt tokens served from the engine prefix cache, per second.
    pub cached_tps: Option<f64>,
    /// Requests completed per second, when the backend counts them.
    pub req_per_sec: Option<f64>,
    pub rate_window: f64,
    pub source: SourceKind,
    pub source_note: String,
    /// Detected backend family, shown next to the active source.
    pub service: api::ServiceKind,
    /// How fresh the displayed rates really are (live / 1s / after request).
    pub precision: metrics::Precision,
    pub models: Vec<String>,
    pub procs: Vec<ProcInfo>,
    pub proc_selected: usize,
    pub sort_key: SortKey,
    pub sort_desc: bool,
    pub filter: String,
    /// Filter+sort result for the process table: indices into `procs`.
    /// Rebuilt only when the list, the filter, or the sort order changes,
    /// instead of re-sorting every row on every frame.
    proc_order: Vec<usize>,
    proc_order_dirty: bool,
    /// Set whenever something visible changed. The render loop draws on this
    /// flag instead of rebuilding the whole widget tree every poll tick.
    dirty: bool,
    sampler: SystemSampler,
    tracker: RateTracker,
    target: Arc<Mutex<Target>>,
    rx: mpsc::Receiver<Update>,
    proc_rx: mpsc::Receiver<Vec<ProcInfo>>,
    /// Current sampling interval of the process sampler thread, shared so `P` on
    /// Settings takes effect without restarting the thread.
    proc_cadence: Arc<AtomicU64>,
    last_sys: Instant,
    /// Built-in reverse proxy, when enabled in the config.
    pub proxy: Option<ProxyHandle>,
    /// True when the latest proxy samples contain estimated token counts.
    pub proxy_estimated: bool,
    proxy_last_event: u64,
    slots: metrics::SlotTracker,
    /// Packet-capture fallback, running while the chosen source is capture.
    capture_sniffer: Option<Sniffer>,
}

impl App {
    pub fn new(dashboard_override: Option<Vec<&'static ModuleSpec>>) -> Self {
        let mut config = Config::load();
        if config.backends.is_empty() {
            config.backends = Config::default().backends;
        }
        config.active = config.active.min(config.backends.len() - 1);
        let backend = config.backends[config.active].clone();

        // The proxy is a second token source: when it runs, the poller stops so
        // counter deltas and proxy totals cannot be mixed in one tracker.
        let mut proxy = None;
        let mut startup_error = None;
        let mut source = SourceKind::Stats;
        let mut source_note = String::new();
        if config.proxy.enabled {
            match ProxyHandle::spawn(&config.proxy.listen, &backend.url, &backend.api_key) {
                Ok(mut handle) => {
                    handle.set_include_usage(config.proxy.include_usage);
                    source = SourceKind::Proxy;
                    source_note = format!(
                        "proxy {} -> {} (client base_url {})",
                        handle.listen,
                        backend.url,
                        handle.base_url()
                    );
                    proxy = Some(handle);
                }
                Err(err) => startup_error = Some(err),
            }
        }
        let proxy_active = proxy.is_some();

        let target = Arc::new(Mutex::new(Target {
            backend,
            poll_ms: config.poll_ms,
            probe_ms: config.probe_ms,
            probe_tokens: config.probe_tokens,
            enabled: !proxy_active,
        }));
        let rx = spawn_worker(target.clone());

        let (proc_tx, proc_rx) = mpsc::channel();
        // The process page samples `ps`-style data plus `ss` and GPU counters, so it
        // runs on its own cadence (`proc_ms`) instead of following the UI poll rate.
        // Sleeping in short slices lets a changed interval take effect immediately.
        let proc_cadence = Arc::new(AtomicU64::new(config.proc_ms));
        {
            let proc_cadence = proc_cadence.clone();
            thread::spawn(move || {
                let mut sampler = ProcSampler::new();
                loop {
                    // Sample right away so the page is populated on startup, then
                    // wait out the configured interval before the next sample.
                    let list = sampler.sample();
                    if proc_tx.send(list).is_err() {
                        return;
                    }
                    let target = proc_cadence.load(AtomicOrdering::Relaxed);
                    let mut slept = 0u64;
                    while slept < target {
                        let step = target.saturating_sub(slept).min(200);
                        thread::sleep(Duration::from_millis(step));
                        slept += step;
                    }
                }
            });
        }

        let mut sampler = SystemSampler::new();
        sampler.set_backend_port(config.backends[config.active].port());

        Self {
            config,
            dashboard_override,
            snapshot: None,
            error: startup_error,
            samples: VecDeque::new(),
            activity: VecDeque::new(),
            system: SystemStats::default(),
            monitoring: true,
            tab: Tab::Dashboard,
            selected: 0,
            input: None,
            confirm: None,
            status: None,
            in_tps: 0.0,
            out_tps: 0.0,
            engine_in_tps: None,
            engine_out_tps: None,
            cached_tps: None,
            req_per_sec: None,
            rate_window: 0.0,
            source,
            source_note,
            service: api::ServiceKind::Unknown,
            precision: if proxy_active {
                metrics::Precision::Live
            } else {
                metrics::Precision::None
            },
            models: Vec::new(),
            procs: Vec::new(),
            proc_selected: 0,
            sort_key: SortKey::Cpu,
            sort_desc: true,
            filter: String::new(),
            proc_order: Vec::new(),
            proc_order_dirty: true,
            dirty: true,
            sampler,
            tracker: RateTracker::default(),
            target,
            rx,
            proc_rx,
            proc_cadence,
            last_sys: Instant::now() - Duration::from_secs(2),
            proxy,
            proxy_estimated: false,
            proxy_last_event: 0,
            slots: metrics::SlotTracker::default(),
            capture_sniffer: None,
        }
    }

    pub fn run<B: RatatuiBackend>(&mut self, terminal: &mut Terminal<B>) -> io::Result<()> {
        // Rebuilding the whole widget tree costs real CPU on a busy machine,
        // so a frame is drawn only when something changed (`dirty`), plus a
        // slow fallback so the screen recovers from anything that
        // desynchronised it (a resize that raced a draw, terminal corruption).
        let mut last_draw = Instant::now() - Duration::from_millis(IDLE_REDRAW_MS);
        loop {
            if self.dirty || last_draw.elapsed() >= Duration::from_millis(IDLE_REDRAW_MS) {
                terminal.draw(|frame| ui::draw(frame, self))?;
                last_draw = Instant::now();
                self.dirty = false;
            }
            if event::poll(Duration::from_millis(80))? {
                match event::read()? {
                    Event::Key(key) => {
                        if key.kind == KeyEventKind::Press && self.handle_key(key) {
                            return Ok(());
                        }
                        self.dirty = true;
                    }
                    // Resize and anything else: repaint so the layout follows.
                    _ => self.dirty = true,
                }
            }
            if self.drain() {
                self.dirty = true;
            }
            self.sample_system();
        }
    }

    /// Apply everything the worker threads sent. Returns true when at least
    /// one update was applied, so the caller knows to repaint.
    fn drain(&mut self) -> bool {
        let mut changed = false;
        while let Ok(update) = self.rx.try_recv() {
            // While the proxy owns the token counters, ignore late polling
            // updates (a runtime toggle can leave one queued).
            if self.proxy.is_some()
                && matches!(
                    &update,
                    Update::Snapshot(_)
                        | Update::Metrics(_)
                        | Update::Slots(_)
                        | Update::Probe { .. }
                        | Update::Source { .. }
                )
            {
                continue;
            }
            changed = true;
            match update {
                Update::Snapshot(snapshot) => self.apply_stats(snapshot),
                Update::Metrics(body) => self.apply_metrics(body),
                Update::Slots(body) => self.apply_slots(&body),
                Update::Probe {
                    seconds,
                    prompt_tokens,
                    completion_tokens,
                    route,
                    measured,
                } => self.apply_probe(seconds, prompt_tokens, completion_tokens, route, measured),
                Update::Models(models) => self.models = models,
                Update::Source {
                    source,
                    service,
                    note,
                } => {
                    if source != self.source || service != self.service {
                        // Never difference totals from two different sources.
                        self.tracker = RateTracker::default();
                        self.in_tps = 0.0;
                        self.out_tps = 0.0;
                    }
                    self.source = source;
                    self.service = service;
                    self.source_note = note;
                    self.precision = precision_for(source, service);
                    if source != SourceKind::Slots {
                        self.slots.reset();
                    }
                    self.sync_capture_sniffer(source);
                }
                Update::Error(err) => self.error = Some(err),
            }
        }
        while let Ok(list) = self.proc_rx.try_recv() {
            changed = true;
            self.procs = list;
            self.proc_order_dirty = true;
            if self.proc_selected >= self.procs.len() {
                self.proc_selected = self.procs.len().saturating_sub(1);
            }
        }
        changed
    }

    /// ct2 translation backend: use its per-second buckets when present.
    fn apply_stats(&mut self, snapshot: Snapshot) {
        let now_secs = unix_now() as i64;
        let window = 5i64;
        let mut input_sum = 0i64;
        let mut output_sum = 0i64;
        let bucketed = snapshot.has_buckets();
        for bucket in &snapshot.buckets {
            if bucket.len() >= 5 && bucket[0] > now_secs - window {
                input_sum += bucket[1];
                output_sum += bucket[2];
            }
        }
        if bucketed {
            self.source = SourceKind::Stats;
            self.in_tps = input_sum.max(0) as f64 / window as f64;
            self.out_tps = output_sum.max(0) as f64 / window as f64;
            self.rate_window = window as f64;
            self.engine_in_tps = None;
            self.engine_out_tps = None;
            self.cached_tps = None;
            self.req_per_sec = None;
        } else {
            // A /stats endpoint without buckets: difference its totals.
            let rates = self.tracker.update_totals(
                Some(snapshot.input_tokens as f64),
                Some(snapshot.output_tokens as f64),
                None,
                Some(snapshot.requests as f64),
            );
            self.apply_rates(&rates);
        }

        self.activity.clear();
        for item in snapshot.recent.iter().take(60) {
            self.activity.push_back(item.clone());
        }
        self.error = None;
        self.snapshot = Some(snapshot);
        self.push_history();
    }

    /// Prometheus counters: differenced by the tracker into tokens/second.
    fn apply_metrics(&mut self, body: String) {
        let rates = self.tracker.update_metrics(&body);
        self.apply_rates(&rates);

        let sample = self.tracker.latest().cloned();
        if let Some(sample) = sample {
            let snapshot = self.snapshot_from_metrics(&sample, &rates);
            let span_ms = rates.window * 1000.0;
            let input_delta = rates.input_delta.unwrap_or(0.0).max(0.0) as u64;
            let output_delta = rates.output_delta.unwrap_or(0.0).max(0.0) as u64;
            if input_delta > 0 || output_delta > 0 {
                self.activity.push_front(Recent {
                    ts: unix_now() as f64,
                    endpoint: "aggregate".into(),
                    route: "counter delta".into(),
                    input_tokens: input_delta,
                    output_tokens: output_delta,
                    duration_ms: span_ms,
                    status: 200,
                });
            }
            trim(&mut self.activity, 60);
            self.error = None;
            self.snapshot = Some(snapshot);
        } else {
            self.error = Some("no token counters in /metrics".to_string());
        }
        self.push_history();
    }

    /// llama.cpp `/slots`: monotonic per-token input and output totals.
    fn apply_slots(&mut self, body: &str) {
        let counts = match self.slots.apply(body) {
            Ok(counts) => counts,
            Err(err) => {
                self.error = Some(err);
                return;
            }
        };

        let rates = self.tracker.update_slots(&counts);
        self.apply_rates(&rates);

        // Update the snapshot in place: cloning it (request log, buckets)
        // every poll was pure allocation churn.
        let model = self.models.first().cloned();
        let snapshot = self.snapshot.get_or_insert_with(Snapshot::default);
        snapshot.input_tokens = counts.input_total;
        snapshot.output_tokens = counts.output_total;
        snapshot.requests = counts.request_total;
        snapshot.in_flight = counts.in_flight;
        snapshot.model = model;
        self.error = None;
        self.push_history();
    }

    /// Rates measured by our own probe request.
    fn apply_probe(
        &mut self,
        seconds: f64,
        prompt_tokens: u64,
        completion_tokens: u64,
        route: &'static str,
        measured: bool,
    ) {
        let rates = self.tracker.update_probe(prompt_tokens as f64, completion_tokens as f64, seconds);
        self.source = SourceKind::Probe;
        self.apply_rates(&rates);
        if !measured {
            self.status = Some(("server reported no usage: probe counts are assumed".into(), Instant::now()));
        }

        self.activity.push_front(Recent {
            ts: unix_now() as f64,
            endpoint: "ct2mon probe".into(),
            route: route.into(),
            input_tokens: prompt_tokens,
            output_tokens: completion_tokens,
            duration_ms: seconds * 1000.0,
            status: 200,
        });
        trim(&mut self.activity, 60);

        let snapshot = self.snapshot.get_or_insert_with(Snapshot::default);
        snapshot.in_flight = snapshot.in_flight.max(1);
        snapshot.requests = snapshot.requests.saturating_add(1);
        snapshot.output_tokens = snapshot.output_tokens.saturating_add(completion_tokens);
        snapshot.input_tokens = snapshot.input_tokens.saturating_add(prompt_tokens);
        snapshot.latency_p95_ms = seconds * 1000.0;
        snapshot.latency_p50_ms = seconds * 1000.0;
        self.error = None;
        self.push_history();
    }

    fn apply_rates(&mut self, rates: &metrics::Rates) {
        self.in_tps = rates.in_tps;
        self.out_tps = rates.out_tps;
        self.rate_window = rates.window;
        self.engine_in_tps = rates.engine_in_tps;
        self.engine_out_tps = rates.engine_out_tps;
        self.cached_tps = rates.cached_tps;
        self.req_per_sec = rates.req_per_sec;
        self.source = self.tracker.source;
        self.precision = precision_for(self.source, self.service);
    }

    fn snapshot_from_metrics(&mut self, sample: &metrics::Sample, rates: &metrics::Rates) -> Snapshot {
        let mut snapshot = Snapshot::default();
        snapshot.input_tokens = sample.input_tokens.unwrap_or(0.0).max(0.0) as u64;
        snapshot.output_tokens = sample.output_tokens.unwrap_or(0.0).max(0.0) as u64;
        snapshot.requests = sample.requests.unwrap_or(0.0).max(0.0) as u64;
        snapshot.errors = sample.errors.unwrap_or(0.0).max(0.0) as u64;
        snapshot.in_flight = sample.running.unwrap_or(0.0).max(0.0) as u64;
        snapshot.queued = sample
            .waiting
            .filter(|value| *value > 0.0)
            .map(|value| value as u64);

        // Latency: prefer a server histogram, otherwise derive it from the
        // counters we already differenced.
        if let Some(hist) = sample.e2e.as_ref().or(sample.ttft.as_ref()) {
            snapshot.latency_p50_ms = hist.quantile(0.5).unwrap_or(0.0) * 1000.0;
            snapshot.latency_p95_ms = hist.quantile(0.95).unwrap_or(0.0) * 1000.0;
        }
        if snapshot.latency_p50_ms == 0.0 {
            if let Some(req_per_sec) = rates.req_per_sec {
                if req_per_sec > 0.0 {
                    snapshot.latency_p50_ms = 1000.0 / req_per_sec;
                }
            }
        }
        snapshot.model = self.models.first().cloned();
        snapshot
    }

    fn push_history(&mut self) {
        // Copy the few fields the history needs: cloning the whole snapshot
        // (request log, stat buckets) ran on every single poll.
        let (in_flight, p50, p95, errors) = match &self.snapshot {
            Some(snapshot) => (
                snapshot.in_flight,
                snapshot.latency_p50_ms,
                snapshot.latency_p95_ms,
                snapshot.errors,
            ),
            None => (0, 0.0, 0.0, 0),
        };
        self.samples.push_back(Sample {
            ts: unix_now(),
            in_tps: self.in_tps,
            out_tps: self.out_tps,
            in_flight,
            p50,
            p95,
            errors,
        });
        while self.samples.len() > 3600 {
            self.samples.pop_front();
        }
    }

    fn sample_system(&mut self) {
        if self.last_sys.elapsed() >= Duration::from_millis(1000) {
            self.system = self.sampler.sample();
            self.sample_proxy();
            self.sample_capture();
            self.last_sys = Instant::now();
            self.dirty = true;
        }
        if let Some((_, at)) = &self.status {
            if at.elapsed() > Duration::from_secs(4) {
                self.status = None;
                self.dirty = true;
            }
        }
    }

    /// Fold the proxy's cumulative counters into the same rate tracker the
    /// polling sources use. Runs once per second.
    fn sample_proxy(&mut self) {
        if !self.monitoring {
            return;
        }
        let Some(proxy) = self.proxy.as_ref() else {
            return;
        };
        let snapshot = proxy.snapshot();

        let rates = self.tracker.update_proxy(
            Some(snapshot.input_tokens as f64),
            Some(snapshot.output_tokens as f64),
            Some(snapshot.requests as f64),
        );
        self.apply_rates(&rates);

        let mut fresh: Vec<&crate::proxy::ProxyEvent> = snapshot
            .recent
            .iter()
            .filter(|event| event.id > self.proxy_last_event)
            .collect();
        fresh.sort_by_key(|event| event.id);
        for event in fresh {
            self.proxy_last_event = self.proxy_last_event.max(event.id);
            self.activity.push_front(Recent {
                ts: event.ts,
                endpoint: if event.estimated {
                    "proxy (est.)".into()
                } else {
                    "proxy".into()
                },
                route: event.route.clone(),
                input_tokens: event.input_tokens,
                output_tokens: event.output_tokens,
                duration_ms: event.duration_ms,
                status: event.status,
            });
        }
        trim(&mut self.activity, 60);

        let durations: Vec<f64> = snapshot
            .recent
            .iter()
            .rev()
            .take(50)
            .map(|event| event.duration_ms)
            .collect();

        // Update the snapshot in place instead of cloning it every second.
        let current = self.snapshot.get_or_insert_with(Snapshot::default);
        current.input_tokens = snapshot.input_tokens;
        current.output_tokens = snapshot.output_tokens;
        current.requests = snapshot.requests;
        current.errors = snapshot.errors;
        current.in_flight = snapshot.in_flight;
        current.latency_p50_ms = percentile(&durations, 0.50);
        current.latency_p95_ms = percentile(&durations, 0.95);
        if current.model.is_none() {
            current.model = snapshot
                .recent
                .iter()
                .rev()
                .find_map(|event| event.model.clone());
        }
        self.proxy_estimated = snapshot
            .recent
            .iter()
            .rev()
            .take(8)
            .any(|event| event.estimated)
            || (snapshot.requests > 0 && snapshot.estimated_requests == snapshot.requests);
        self.error = snapshot.last_error;
        self.push_history();
    }

    /// Fold the packet-capture counters into the same tracker. Runs once per
    /// second while the chosen source is capture.
    fn sample_capture(&mut self) {
        if !self.monitoring {
            return;
        }
        let Some(sniffer) = self.capture_sniffer.as_ref() else {
            return;
        };
        let Some(counts) = sniffer.poll() else {
            return;
        };
        let rates = self.tracker.update_capture(
            Some(counts.input_tokens as f64),
            Some(counts.output_tokens as f64),
            Some(counts.requests as f64),
        );
        self.apply_rates(&rates);

        // Update the snapshot in place instead of cloning it every second.
        let model = self.models.first().cloned();
        let current = self.snapshot.get_or_insert_with(Snapshot::default);
        current.input_tokens = counts.input_tokens;
        current.output_tokens = counts.output_tokens;
        current.requests = counts.requests;
        if current.model.is_none() {
            current.model = model;
        }
        self.push_history();
    }

    /// Start or stop the packet-capture fallback in response to source
    /// changes. Capture is exclusive: while it runs, the HTTP poller is left
    /// idle (see the `Source::Capture` arm), so tokens are never counted by
    /// two sources at once.
    fn sync_capture_sniffer(&mut self, source: SourceKind) {
        let want = source == SourceKind::Capture;
        if !want {
            if let Some(mut sniffer) = self.capture_sniffer.take() {
                sniffer.stop();
            }
            return;
        }
        if self.capture_sniffer.is_some() {
            return;
        }
        let Some(backend) = self.config.backends.get(self.config.active) else {
            return;
        };
        if backend.url.starts_with("https://") {
            self.error = Some(
                "capture cannot parse HTTPS traffic: use proxy or a plaintext HTTP backend"
                    .to_string(),
            );
            return;
        }
        let Ok((host, port)) = api::parse_http_url(&backend.url).map(|(h, p, _)| (h, p)) else {
            return;
        };
        match Sniffer::spawn(&host, port) {
            Ok(sniffer) => self.capture_sniffer = Some(sniffer),
            Err(err) => self.error = Some(err),
        }
    }

    /// Modules currently shown on the Dashboard. CLI selectors override the
    /// config for this run; they are never written back to disk.
    pub fn dashboard_modules(&self) -> Vec<&'static ModuleSpec> {
        match &self.dashboard_override {
            Some(modules) => modules.clone(),
            None => module::modules_from_ids(&self.config.dashboard.module_ids()),
        }
    }

    /// Dashboard rows to draw. A `dashboard.rows` layout in the config is used
    /// verbatim; otherwise the flat module list is grouped into the usual
    /// graph/token/text rows.
    pub fn dashboard_rows(&self) -> Vec<module::ModuleRow> {
        match &self.dashboard_override {
            Some(modules) => {
                module::rows_from_sections(modules, self.config.dashboard.max_columns)
            }
            None => match self.config.dashboard.row_ids() {
                Some(rows) => module::rows_from_config(&rows),
                None => module::rows_from_sections(
                    &self.dashboard_modules(),
                    self.config.dashboard.max_columns,
                ),
            },
        }
    }

    pub fn is_filtered(&self) -> bool {
        self.dashboard_override.is_some()
    }

    /// Processes to draw, filtered and sorted. The filter+sort result is
    /// cached as indices into `procs` and rebuilt only when the list, the
    /// filter, or the sort order changes: sorting every row on every frame
    /// was the largest per-draw cost on the System page.
    pub fn filtered_sorted(&mut self) -> Vec<&ProcInfo> {
        if self.proc_order_dirty {
            self.rebuild_proc_order();
        }
        self.proc_order
            .iter()
            .filter_map(|index| self.procs.get(*index))
            .collect()
    }

    fn rebuild_proc_order(&mut self) {
        let needle = self.filter.trim().to_lowercase();
        let mut order: Vec<usize> = self
            .procs
            .iter()
            .enumerate()
            .filter(|(_, proc_info)| {
                needle.is_empty()
                    || proc_info.cmd.to_lowercase().contains(&needle)
                    || proc_info.user.to_lowercase().contains(&needle)
            })
            .map(|(index, _)| index)
            .collect();
        let procs = &self.procs;
        let desc = self.sort_desc;
        let key = self.sort_key;
        order.sort_by(|a, b| {
            let order = compare_proc(&procs[*a], &procs[*b], key);
            if desc {
                order.reverse()
            } else {
                order
            }
        });
        self.proc_order = order;
        self.proc_order_dirty = false;
    }

    /// Hide the terminal window to the taskbar. The Ctrl+Shift+Esc shortcut
    /// (`ct2mon-launch`) raises it again; sampling keeps running meanwhile.
    fn minimize_window(&mut self) {
        let ok = crate::wm::minimize_window();
        if !ok {
            self.status = Some((
                "cannot minimize here (no window manager route); press Ctrl+C or Q to quit"
                    .into(),
                Instant::now(),
            ));
        }
    }

    /// Open the confirmation prompt for signalling the selected process.
    /// `force` selects SIGKILL (kill); otherwise SIGTERM (stop). PID 1 and
    /// ct2mon itself are never offered.
    fn ask_signal(&mut self, force: bool) {
        let selected = self.proc_selected;
        let list = self.filtered_sorted();
        let Some(proc_info) = list.get(selected) else {
            return;
        };
        let pid = proc_info.pid;
        let cmd = proc_info.cmd.clone();
        if pid == 1 {
            self.status = Some(("refusing to signal pid 1".into(), Instant::now()));
            return;
        }
        if pid == std::process::id() {
            self.status = Some(("refusing to signal ct2mon itself".into(), Instant::now()));
            return;
        }
        self.confirm = Some(ConfirmState {
            pid,
            cmd,
            force,
        });
    }

    fn handle_confirm(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                if let Some(state) = self.confirm.take() {
                    self.send_signal(state.pid, state.force);
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.confirm = None;
            }
            _ => {}
        }
    }

    fn send_signal(&mut self, pid: u32, force: bool) {
        let (sig, name) = if force {
            (libc::SIGKILL, "SIGKILL")
        } else {
            (libc::SIGTERM, "SIGTERM")
        };
        let result = unsafe { libc::kill(pid as libc::pid_t, sig) };
        if result == 0 {
            self.status = Some((format!("sent {name} to pid {pid}"), Instant::now()));
        } else {
            let err = std::io::Error::last_os_error();
            self.status = Some((
                format!("cannot send {name} to pid {pid}: {err}"),
                Instant::now(),
            ));
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if self.input.is_some() {
            self.handle_input(key);
            return false;
        }
        // Ctrl+C always quits, even inside a text prompt-free view. Raw mode turns
        // it into a key event, so it must be handled explicitly.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return true;
        }
        // An open kill/stop prompt takes every key until it is answered.
        if self.confirm.is_some() {
            self.handle_confirm(key);
            return false;
        }
        if self.dashboard_override.is_some() {
            match key.code {
                KeyCode::Esc => return true,
                KeyCode::Tab | KeyCode::BackTab => return false,
                KeyCode::Char(c) if c.is_ascii_digit() => return false,
                _ => {}
            }
        }
        if self.tab == Tab::System {
            match key.code {
                KeyCode::Char('s') => {
                    self.sort_key = self.sort_key.next();
                    self.sort_desc = self.sort_key.default_desc();
                    self.proc_selected = 0;
                    self.proc_order_dirty = true;
                    return false;
                }
                KeyCode::Char('r') => {
                    self.sort_desc = !self.sort_desc;
                    self.proc_order_dirty = true;
                    return false;
                }
                KeyCode::Char('/') => {
                    self.open_input(Field::Filter);
                    return false;
                }
                // k kills the selected process outright, t stops it gracefully;
                // both ask for confirmation first (see ask_signal).
                KeyCode::Char('k') => {
                    self.ask_signal(true);
                    return false;
                }
                KeyCode::Char('t') => {
                    self.ask_signal(false);
                    return false;
                }
                KeyCode::Up => {
                    self.proc_selected = self.proc_selected.saturating_sub(1);
                    return false;
                }
                KeyCode::Down => {
                    let len = self.filtered_sorted().len();
                    if self.proc_selected + 1 < len {
                        self.proc_selected += 1;
                    }
                    return false;
                }
                KeyCode::PageUp => {
                    self.proc_selected = self.proc_selected.saturating_sub(10);
                    return false;
                }
                KeyCode::PageDown => {
                    let len = self.filtered_sorted().len();
                    self.proc_selected = (self.proc_selected + 10).min(len.saturating_sub(1));
                    return false;
                }
                _ => {}
            }
        }
        match key.code {
            // q hides the monitor so it keeps sampling in the taskbar; the
            // Ctrl+Shift+Esc shortcut (ct2mon-launch) raises it again. Q and
            // Ctrl+C still quit.
            KeyCode::Char('q') => {
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    return true;
                }
                self.minimize_window();
                return false;
            }
            KeyCode::Char('Q') => return true,
            // Esc closes the monitor outright; an open prompt still uses it to cancel.
            KeyCode::Esc => return true,
            KeyCode::Tab => {
                self.tab = match self.tab {
                    Tab::Dashboard => Tab::Requests,
                    Tab::Requests => Tab::System,
                    Tab::System => Tab::Settings,
                    Tab::Settings => Tab::Dashboard,
                }
            }
            KeyCode::BackTab => {
                self.tab = match self.tab {
                    Tab::Dashboard => Tab::Settings,
                    Tab::Requests => Tab::Dashboard,
                    Tab::System => Tab::Requests,
                    Tab::Settings => Tab::System,
                }
            }
            KeyCode::Char('1') => self.tab = Tab::Dashboard,
            KeyCode::Char('2') => self.tab = Tab::Requests,
            KeyCode::Char('3') => self.tab = Tab::System,
            KeyCode::Char('4') => self.tab = Tab::Settings,
            KeyCode::Char('s') => {
                self.monitoring = !self.monitoring;
                self.target.lock().unwrap().enabled = self.monitoring && self.proxy.is_none();
                if !self.monitoring {
                    // Drop the baseline so resuming does not show a burst.
                    self.tracker.reset();
                }
                let msg = if self.monitoring {
                    "monitoring enabled"
                } else {
                    "monitoring paused"
                };
                self.status = Some((msg.into(), Instant::now()));
            }
            KeyCode::Char('e') => self.export_csv(),
            KeyCode::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                }
            }
            KeyCode::Down => {
                if self.selected + 1 < self.config.backends.len() {
                    self.selected += 1;
                }
            }
            KeyCode::Char('a') => {
                let index = self.config.backends.len() + 1;
                let default = Config::default();
                let api_key = default.backends[0].api_key.clone();
                self.config.backends.push(Backend {
                    name: format!("backend{index}"),
                    url: "http://127.0.0.1:8085".into(),
                    api_key,
                    mode: Mode::Auto,
                    model: String::new(),
                });
                self.selected = self.config.backends.len() - 1;
                self.open_input(Field::Url);
            }
            KeyCode::Char('d') => {
                if self.config.backends.len() > 1 {
                    self.config.backends.remove(self.selected);
                    if self.config.active >= self.config.backends.len() {
                        self.config.active = self.config.backends.len() - 1;
                    }
                    if self.selected >= self.config.backends.len() {
                        self.selected = self.config.backends.len() - 1;
                    }
                    self.config.save();
                    self.reset_view();
                }
            }
            KeyCode::Char('u') => self.open_input(Field::Url),
            KeyCode::Char('k') => self.open_input(Field::Key),
            KeyCode::Char('n') => self.open_input(Field::Name),
            KeyCode::Char('p') => self.open_input(Field::Poll),
            KeyCode::Char('m') => {
                let index = self.selected_index();
                self.config.backends[index].mode = self.config.backends[index].mode.next();
                self.config.save();
                self.reset_view();
                let mode = self.config.backends[index].mode.label();
                self.status = Some((format!("source mode: {mode}"), Instant::now()));
            }
            KeyCode::Char('o') => self.open_input(Field::Probe),
            KeyCode::Char('P') => self.open_input(Field::Proc),
            KeyCode::Char('M') => self.open_input(Field::Model),
            KeyCode::Char('x') => self.toggle_proxy(),
            KeyCode::Char('X') => self.open_input(Field::ProxyListen),
            KeyCode::Char('c') => self.open_config_file(),
            KeyCode::Enter => {
                if self.tab == Tab::Settings {
                    self.config.active = self.selected.min(self.config.backends.len() - 1);
                    self.config.save();
                    self.reset_view();
                    self.status = Some(("backend switched".into(), Instant::now()));
                }
            }
            _ => {}
        }
        false
    }

    fn selected_index(&self) -> usize {
        self.selected.min(self.config.backends.len().saturating_sub(1))
    }

    /// Drop every derived value so a new backend or mode starts from scratch.
    fn reset_view(&mut self) {
        self.tracker.reset();
        self.snapshot = None;
        self.samples.clear();
        self.activity.clear();
        self.models.clear();
        self.in_tps = 0.0;
        self.out_tps = 0.0;
        self.engine_in_tps = None;
        self.engine_out_tps = None;
        self.cached_tps = None;
        self.req_per_sec = None;
        self.rate_window = 0.0;
        self.source_note = String::new();
        self.error = None;
        self.proxy_estimated = false;
        self.proxy_last_event = 0;
        if let Some(proxy) = self.proxy.as_ref() {
            proxy.reset_counters();
        }
        self.update_target();
    }

    fn open_input(&mut self, field: Field) {
        if field == Field::Filter {
            self.input = Some(InputState {
                field,
                buffer: self.filter.clone(),
            });
            return;
        }
        let index = self.selected_index();
        let buffer = match field {
            Field::Url => self.config.backends[index].url.clone(),
            Field::Key => self.config.backends[index].api_key.clone(),
            Field::Name => self.config.backends[index].name.clone(),
            Field::Model => self.config.backends[index].model.clone(),
            Field::Poll => self.config.poll_ms.to_string(),
            Field::Proc => self.config.proc_ms.to_string(),
            Field::Probe => self.config.probe_ms.to_string(),
            Field::ProxyListen => self.config.proxy.listen.clone(),
            Field::Filter => self.filter.clone(),
        };
        self.input = Some(InputState { field, buffer });
    }

    /// Open the config file in the user's editor and re-read it afterwards.
    ///
    /// Tries `$VISUAL`, then `$EDITOR`, then `xdg-open`. When the editor exits
    /// successfully the config is loaded again from disk, so external edits
    /// (backends, dashboard modules, the embedded usage text) are picked up
    /// without restarting ct2mon.
    fn open_config_file(&mut self) {
        let path = config_path();
        // Make sure the file exists so the editor has something to open.
        if !path.exists() {
            self.config.save();
        }
        let editor = std::env::var("VISUAL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| std::env::var("EDITOR").ok().filter(|value| !value.trim().is_empty()));
        let result = match editor {
            Some(editor) => {
                let args: Vec<&str> = editor.split_whitespace().collect();
                let mut cmd = Command::new(args[0]);
                for arg in &args[1..] {
                    cmd.arg(*arg);
                }
                cmd.arg(&path).status()
            }
            None => Command::new("xdg-open").arg(&path).status(),
        };
        match result {
            Ok(status) if status.success() => {
                let reloaded = Config::load();
                self.config = reloaded;
                self.selected = self
                    .selected
                    .min(self.config.backends.len().saturating_sub(1));
                self.reset_view();
                self.status =
                    Some((format!("config reloaded: {}", path.display()), Instant::now()));
            }
            _ => {
                self.status = Some((
                    format!("cannot open editor; config at {}", path.display()),
                    Instant::now(),
                ));
            }
        }
    }

    fn handle_input(&mut self, key: KeyEvent) {
        let Some(input) = &mut self.input else { return };
        match key.code {
            KeyCode::Esc => self.input = None,
            KeyCode::Enter => {
                let field = input.field;
                let value = input.buffer.trim().to_string();
                self.input = None;
                self.commit_input(field, value);
            }
            KeyCode::Backspace => {
                input.buffer.pop();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                input.buffer.clear();
            }
            KeyCode::Char(c) => input.buffer.push(c),
            _ => {}
        }
    }

    fn commit_input(&mut self, field: Field, value: String) {
        if field == Field::Filter {
            self.filter = value;
            self.proc_selected = 0;
            self.proc_order_dirty = true;
            return;
        }
        if field == Field::Poll {
            if let Ok(ms) = value.parse::<u64>() {
                self.config.poll_ms = ms.clamp(200, 10_000);
                self.config.save();
                self.update_target();
            }
            return;
        }
        if field == Field::Proc {
            if let Ok(ms) = value.parse::<u64>() {
                self.config.proc_ms = ms.clamp(1_000, 15_000);
                self.proc_cadence.store(self.config.proc_ms, AtomicOrdering::Relaxed);
                self.config.save();
                self.status = Some((
                    format!("process page every {} ms", self.config.proc_ms),
                    Instant::now(),
                ));
            }
            return;
        }
        if field == Field::Probe {
            if let Ok(ms) = value.parse::<u64>() {
                self.config.probe_ms = ms.clamp(2_000, 120_000);
                self.config.save();
                self.update_target();
                self.status = Some((
                    format!("probe every {} ms", self.config.probe_ms),
                    Instant::now(),
                ));
            }
            return;
        }
        if field == Field::ProxyListen {
            if !value.is_empty() && value != self.config.proxy.listen {
                self.config.proxy.listen = value;
                self.config.save();
                if self.proxy.is_some() {
                    self.restart_proxy();
                }
            }
            return;
        }
        let index = self.selected_index();
        match field {
            Field::Url => self.config.backends[index].url = value,
            Field::Key => self.config.backends[index].api_key = value,
            Field::Name => self.config.backends[index].name = value,
            Field::Model => self.config.backends[index].model = value,
            Field::Poll | Field::Proc | Field::Probe | Field::ProxyListen | Field::Filter => {}
        }
        self.config.save();
        self.reset_view();
    }

    fn update_target(&mut self) {
        if let Some(backend) = self.config.backends.get(self.config.active) {
            let mut target = self.target.lock().unwrap();
            target.backend = backend.clone();
            target.poll_ms = self.config.poll_ms;
            target.probe_ms = self.config.probe_ms;
            target.probe_tokens = self.config.probe_tokens;
            target.enabled = self.monitoring && self.proxy.is_none();
            drop(target);
            if let Some(proxy) = self.proxy.as_mut() {
                proxy.set_target(&backend.url, &backend.api_key);
            }
        }
        let port = self
            .config
            .backends
            .get(self.config.active)
            .and_then(|backend| backend.port());
        self.sampler.set_backend_port(port);
    }

    fn toggle_proxy(&mut self) {
        if let Some(mut proxy) = self.proxy.take() {
            proxy.stop();
            self.config.proxy.enabled = false;
            self.config.save();
            self.tracker.reset();
            self.proxy_estimated = false;
            self.proxy_last_event = 0;
            self.source = SourceKind::Stats;
            self.source_note = String::new();
            self.status = Some(("proxy stopped".into(), Instant::now()));
            self.update_target();
            return;
        }
        match self.start_proxy() {
            Ok(()) => {
                let base = self
                    .proxy
                    .as_ref()
                    .map(|proxy| proxy.base_url())
                    .unwrap_or_default();
                self.status = Some((format!("proxy listening · base_url {base}"), Instant::now()));
            }
            Err(err) => {
                self.config.proxy.enabled = false;
                self.error = Some(err);
            }
        }
    }

    fn restart_proxy(&mut self) {
        if let Some(mut old) = self.proxy.take() {
            old.stop();
        }
        match self.start_proxy() {
            Ok(()) => {
                let base = self
                    .proxy
                    .as_ref()
                    .map(|proxy| proxy.base_url())
                    .unwrap_or_default();
                self.status = Some((format!("proxy restarted · base_url {base}"), Instant::now()));
            }
            Err(err) => {
                self.proxy = None;
                self.config.proxy.enabled = false;
                self.config.save();
                self.error = Some(err);
                self.update_target();
            }
        }
    }

    fn start_proxy(&mut self) -> Result<(), String> {
        let backend = self
            .config
            .backends
            .get(self.config.active)
            .cloned()
            .ok_or_else(|| "no backend configured".to_string())?;
        let mut handle = ProxyHandle::spawn(
            &self.config.proxy.listen,
            &backend.url,
            &backend.api_key,
        )?;
        handle.set_include_usage(self.config.proxy.include_usage);
        let note = format!(
            "proxy {} -> {} (client base_url {})",
            handle.listen,
            backend.url,
            handle.base_url()
        );
        self.proxy = Some(handle);
        self.proxy_last_event = 0;
        self.proxy_estimated = false;
        self.tracker.reset();
        self.source = SourceKind::Proxy;
        self.source_note = note;
        self.config.proxy.enabled = true;
        self.config.save();
        self.update_target();
        Ok(())
    }

    fn export_csv(&mut self) {
        let stamp = unix_now();
        let name = format!("ct2mon-{stamp}.csv");
        let path = std::env::var("HOME")
            .map(|home| format!("{home}/{name}"))
            .unwrap_or(name);
        let mut out = String::from("ts,input_tps,output_tps,in_flight,p50_ms,p95_ms,errors\n");
        for sample in &self.samples {
            let _ = writeln!(
                out,
                "{},{:.2},{:.2},{},{:.2},{:.2},{}",
                sample.ts,
                sample.in_tps,
                sample.out_tps,
                sample.in_flight,
                sample.p50,
                sample.p95,
                sample.errors
            );
        }
        match fs::write(&path, out) {
            Ok(_) => self.status = Some((format!("exported {path}"), Instant::now())),
            Err(err) => self.status = Some((format!("export failed: {err}"), Instant::now())),
        }
    }
}

/// Background poller. It only performs HTTP calls and reports payloads; it also
/// decides which endpoint family a backend supports and re-detects when that
/// changes, so llama.cpp/vLLM work without the ct2 `/stats` endpoint.
fn spawn_worker(target: Arc<Mutex<Target>>) -> mpsc::Receiver<Update> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut connection: Option<api::Connection> = None;
        let mut identity = String::new();
        let mut source: Option<Source> = None;
        let mut service = api::ServiceKind::Unknown;
        let mut model = String::new();
        let mut last_probe = Instant::now() - Duration::from_secs(3600);
        let mut probe_failures = 0u32;
        let mut announce_model_hint = true;

        loop {
            let (backend, poll_ms, probe_ms, probe_tokens, enabled) = {
                let guard = target.lock().unwrap();
                (
                    guard.backend.clone(),
                    guard.poll_ms,
                    guard.probe_ms,
                    guard.probe_tokens,
                    guard.enabled,
                )
            };
            if !enabled {
                thread::sleep(Duration::from_millis(poll_ms.max(200)));
                continue;
            }

            let current = format!(
                "{}|{}|{}|{}",
                backend.url,
                backend.mode.label(),
                backend.api_key,
                backend.model
            );
            if current != identity {
                identity = current;
                connection = None;
                source = None;
                model = backend.model.clone();
                probe_failures = 0;
                announce_model_hint = true;
                last_probe = Instant::now() - Duration::from_secs(3600);
            }

            if connection.is_none() {
                match api::Connection::new(&backend.url) {
                    Ok(handle) => connection = Some(handle),
                    Err(err) => {
                        let _ = tx.send(Update::Error(err));
                        thread::sleep(Duration::from_millis(poll_ms.max(200)));
                        continue;
                    }
                }
                let handle = connection.as_mut().unwrap();
                let caps = api::detect_capabilities(handle, &backend, POLL_TIMEOUT_MS);
                service = caps.service;
                let capture_allowed = crate::capture::capture_available();
                let models = api::list_models(handle, &backend, POLL_TIMEOUT_MS);
                if model.is_empty() {
                    model = pick_model(&models).unwrap_or_default();
                }
                if !models.is_empty() {
                    let _ = tx.send(Update::Models(models));
                }
                let (chosen, note) = choose_source(backend.mode, caps, &model, capture_allowed);
                source = Some(chosen);
                let _ = tx.send(Update::Source {
                    source: chosen.kind(),
                    service: caps.service,
                    note,
                });
            }

            let handle = match connection.as_mut() {
                Some(handle) => handle,
                None => {
                    thread::sleep(Duration::from_millis(poll_ms.max(200)));
                    continue;
                }
            };

            match source.unwrap_or(Source::Probe) {
                Source::Stats => match api::fetch_stats(handle, &backend, POLL_TIMEOUT_MS) {
                    Ok(snapshot) => {
                        if tx.send(Update::Snapshot(snapshot)).is_err() {
                            return;
                        }
                    }
                    Err(err) => {
                        // The endpoint disappeared: re-detect next round.
                        connection = None;
                        source = None;
                        if tx.send(Update::Error(err)).is_err() {
                            return;
                        }
                        continue;
                    }
                },
                Source::Metrics => match api::fetch_metrics(handle, &backend, POLL_TIMEOUT_MS) {
                    Ok(Some(body)) => {
                        if tx.send(Update::Metrics(body)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        connection = None;
                        source = None;
                        if tx
                            .send(Update::Error("backend has no Prometheus metrics".to_string()))
                            .is_err()
                        {
                            return;
                        }
                        continue;
                    }
                    Err(err) => {
                        if tx.send(Update::Error(err)).is_err() {
                            return;
                        }
                    }
                },
                Source::Slots => match api::fetch_slots(handle, &backend, POLL_TIMEOUT_MS) {
                    Ok(body) => {
                        if tx.send(Update::Slots(body)).is_err() {
                            return;
                        }
                    }
                    Err(err) => {
                        connection = None;
                        source = None;
                        if tx.send(Update::Error(err)).is_err() {
                            return;
                        }
                        continue;
                    }
                },
                Source::Capture => {
                    // Packet capture runs in its own thread; the HTTP poller
                    // stays out of the way so tokens are not counted twice.
                    thread::sleep(Duration::from_millis(500));
                }
                Source::Unavailable => {
                    // Nothing to read: keep the UI informed and re-detect slowly,
                    // so a server that gains metrics is picked up automatically.
                    if last_probe.elapsed() >= Duration::from_secs(10) {
                        last_probe = Instant::now();
                        connection = None;
                        source = None;
                    }
                }
                Source::Probe => {
                    if model.is_empty() {
                        if announce_model_hint {
                            announce_model_hint = false;
                            let _ = tx.send(Update::Source {
                                source: SourceKind::ModelsOnly,
                                service,
                                note: metrics::missing_source_hint(),
                            });
                        }
                    } else if last_probe.elapsed() >= Duration::from_millis(probe_ms) {
                        last_probe = Instant::now();
                        let timeout = (probe_ms * 3).clamp(15_000, 120_000);
                        match api::probe_request(handle, &backend, &model, probe_tokens, timeout) {
                            Ok(outcome) => {
                                probe_failures = 0;
                                if tx
                                    .send(Update::Probe {
                                        seconds: outcome.seconds,
                                        prompt_tokens: outcome.prompt_tokens,
                                        completion_tokens: outcome.completion_tokens,
                                        route: outcome.route,
                                        measured: outcome.usage_reported,
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Err(err) => {
                                probe_failures += 1;
                                if probe_failures >= 2 {
                                    // The server may have gained a usage export.
                                    connection = None;
                                    source = None;
                                    probe_failures = 0;
                                }
                                if tx.send(Update::Error(err)).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
            }

            // /slots is polled faster than the other sources so the live
            // counter moves between token cards.
            let sleep = if source == Some(Source::Slots) {
                SLOTS_POLL_MS
            } else {
                poll_ms.max(200)
            };
            thread::sleep(Duration::from_millis(sleep));
        }
    });
    rx
}

/// Decide which endpoint family to read, honouring the configured mode.
///
/// Only `probe` ever issues generation requests: `auto` never spends money on a
/// paid API without the user asking for it.
fn choose_source(
    mode: Mode,
    caps: api::Capabilities,
    model: &str,
    capture_allowed: bool,
) -> (Source, String) {
    let auto = if caps.has_slots {
        Source::Slots
    } else if caps.has_metrics {
        Source::Metrics
    } else if caps.has_stats {
        Source::Stats
    } else if capture_allowed {
        Source::Capture
    } else {
        Source::Unavailable
    };

    let (preferred, fallback) = match mode {
        Mode::Auto => (auto, None),
        Mode::Proxy => (
            auto,
            Some("proxy is not running: using auto detection instead"),
        ),
        Mode::Slots => {
            if caps.has_slots {
                (Source::Slots, None)
            } else {
                (auto, Some("backend has no GET /slots: using auto detection instead"))
            }
        }
        Mode::Metrics => {
            if caps.has_metrics {
                (Source::Metrics, None)
            } else {
                (auto, Some("GET /metrics missing: using auto detection instead"))
            }
        }
        Mode::Capture => {
            if capture_allowed {
                (Source::Capture, None)
            } else {
                (
                    auto,
                    Some("packet capture unavailable (needs root or CAP_NET_RAW): using auto detection"),
                )
            }
        }
        Mode::Stats => {
            if caps.has_stats {
                (Source::Stats, None)
            } else {
                (auto, Some("GET /stats missing: using auto detection instead"))
            }
        }
        Mode::Probe => (Source::Probe, None),
    };
    let note = describe_source(preferred, fallback, caps, model);
    (preferred, note)
}

fn describe_source(
    source: Source,
    fallback: Option<&str>,
    caps: api::Capabilities,
    model: &str,
) -> String {
    let base = match source {
        Source::Slots => "live token counts from llama.cpp GET /slots".to_string(),
        Source::Stats => "token rates from GET /stats buckets".to_string(),
        Source::Metrics => "token rates from GET /metrics counters (credited after a request)".to_string(),
        Source::Capture => "token counts reconstructed from captured HTTP SSE traffic".to_string(),
        Source::Probe => {
            if model.is_empty() {
                "probe needs a model name (Settings: M)".to_string()
            } else if caps.has_stats || caps.has_metrics {
                format!("measuring speed with probe requests, model \"{model}\"")
            } else {
                format!("no usage export: probing \"{model}\"")
            }
        }
        Source::Unavailable => metrics::missing_source_hint(),
    };
    match fallback {
        Some(note) => format!("{base} ({note})"),
        None => base,
    }
}

fn precision_for(source: SourceKind, _service: api::ServiceKind) -> metrics::Precision {
    match source {
        SourceKind::Proxy | SourceKind::Slots | SourceKind::Capture => metrics::Precision::Live,
        SourceKind::Stats | SourceKind::StatsDelta => metrics::Precision::OneSecond,
        SourceKind::Prometheus | SourceKind::Probe => metrics::Precision::AfterRequest,
        SourceKind::ModelsOnly => metrics::Precision::None,
    }
}

/// Prefer a generative model over embedding models reported by `/v1/models`.
fn pick_model(models: &[String]) -> Option<String> {
    models
        .iter()
        .find(|name| !name.to_ascii_lowercase().contains("embed"))
        .cloned()
        .or_else(|| models.first().cloned())
}

fn percentile(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let index = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

fn trim<T>(queue: &mut VecDeque<T>, limit: usize) {
    while queue.len() > limit {
        queue.pop_back();
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn compare_proc(a: &ProcInfo, b: &ProcInfo, key: SortKey) -> Ordering {
    match key {
        SortKey::Cpu => a.cpu_pct.partial_cmp(&b.cpu_pct).unwrap_or(Ordering::Equal),
        SortKey::Mem => a.mem_pct.partial_cmp(&b.mem_pct).unwrap_or(Ordering::Equal),
        SortKey::Rss => a.rss_mb.cmp(&b.rss_mb),
        SortKey::Gpu0 => cmp_opt(a.gpu_pct[0], b.gpu_pct[0]),
        SortKey::Gpu1 => cmp_opt(a.gpu_pct[1], b.gpu_pct[1]),
        SortKey::Gpu2 => cmp_opt(a.gpu_pct[2], b.gpu_pct[2]),
        SortKey::Net => a.net_bps.partial_cmp(&b.net_bps).unwrap_or(Ordering::Equal),
        SortKey::Read => a.read_bps.partial_cmp(&b.read_bps).unwrap_or(Ordering::Equal),
        SortKey::Write => a.write_bps.partial_cmp(&b.write_bps).unwrap_or(Ordering::Equal),
        SortKey::Pid => a.pid.cmp(&b.pid),
        SortKey::User => a.user.cmp(&b.user),
        SortKey::Name => a.cmd.cmp(&b.cmd),
    }
}

fn cmp_opt(a: Option<f64>, b: Option<f64>) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    }
}
