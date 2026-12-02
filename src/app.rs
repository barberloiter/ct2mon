use std::cmp::Ordering;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::backend::Backend as RatatuiBackend;
use ratatui::Terminal;

use crate::api::{self, Snapshot};
use crate::config::{Backend, Config};
use crate::proc::{ProcInfo, ProcSampler};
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
    Poll,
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

pub struct Sample {
    pub ts: u64,
    pub in_tps: f64,
    pub out_tps: f64,
    pub in_flight: u64,
    pub p50: f64,
    pub p95: f64,
    pub errors: u64,
}

pub struct Target {
    pub backend: Backend,
    pub poll_ms: u64,
    pub enabled: bool,
}

pub struct App {
    pub config: Config,
    pub snapshot: Option<Snapshot>,
    pub error: Option<String>,
    pub samples: VecDeque<Sample>,
    pub system: SystemStats,
    pub monitoring: bool,
    pub tab: Tab,
    pub selected: usize,
    pub input: Option<InputState>,
    pub status: Option<(String, Instant)>,
    pub in_tps: f64,
    pub out_tps: f64,
    pub procs: Vec<ProcInfo>,
    pub proc_selected: usize,
    pub sort_key: SortKey,
    pub sort_desc: bool,
    pub filter: String,
    sampler: SystemSampler,
    target: Arc<Mutex<Target>>,
    rx: mpsc::Receiver<Result<Snapshot, String>>,
    proc_rx: mpsc::Receiver<Vec<ProcInfo>>,
    last_sys: Instant,
}

impl App {
    pub fn new() -> Self {
        let mut config = Config::load();
        if config.backends.is_empty() {
            config.backends = Config::default().backends;
        }
        config.active = config.active.min(config.backends.len() - 1);
        let backend = config.backends[config.active].clone();

        let target = Arc::new(Mutex::new(Target {
            backend,
            poll_ms: config.poll_ms.max(200),
            enabled: true,
        }));

        let (tx, rx) = mpsc::channel();
        let worker = target.clone();
        thread::spawn(move || loop {
            let (backend, poll_ms, enabled) = {
                let guard = worker.lock().unwrap();
                (guard.backend.clone(), guard.poll_ms, guard.enabled)
            };
            if enabled {
                let result = api::fetch(&backend, 1200);
                if tx.send(result).is_err() {
                    return;
                }
            }
            thread::sleep(Duration::from_millis(poll_ms.max(200)));
        });

        let (proc_tx, proc_rx) = mpsc::channel();
        thread::spawn(move || {
            let mut sampler = ProcSampler::new();
            loop {
                thread::sleep(Duration::from_secs(1));
                let list = sampler.sample();
                if proc_tx.send(list).is_err() {
                    return;
                }
            }
        });

        Self {
            config,
            snapshot: None,
            error: None,
            samples: VecDeque::new(),
            system: SystemStats::default(),
            monitoring: true,
            tab: Tab::Dashboard,
            selected: 0,
            input: None,
            status: None,
            in_tps: 0.0,
            out_tps: 0.0,
            procs: Vec::new(),
            proc_selected: 0,
            sort_key: SortKey::Cpu,
            sort_desc: true,
            filter: String::new(),
            sampler: SystemSampler::new(),
            target,
            rx,
            proc_rx,
            last_sys: Instant::now() - Duration::from_secs(2),
        }
    }

    pub fn run<B: RatatuiBackend>(&mut self, terminal: &mut Terminal<B>) -> io::Result<()> {
        loop {
            terminal.draw(|frame| ui::draw(frame, self))?;
            if event::poll(Duration::from_millis(80))? {
                if let Event::Key(key) = event::read()? {
                    if key.kind == KeyEventKind::Press && self.handle_key(key) {
                        return Ok(());
                    }
                }
            }
            self.drain();
            self.sample_system();
        }
    }

    fn drain(&mut self) {
        while let Ok(result) = self.rx.try_recv() {
            match result {
                Ok(snapshot) => {
                    self.error = None;
                    self.apply_snapshot(snapshot);
                }
                Err(err) => self.error = Some(err),
            }
        }
        while let Ok(list) = self.proc_rx.try_recv() {
            self.procs = list;
            if self.proc_selected >= self.procs.len() {
                self.proc_selected = self.procs.len().saturating_sub(1);
            }
        }
    }

    pub fn filtered_sorted(&self) -> Vec<&ProcInfo> {
        let needle = self.filter.trim().to_lowercase();
        let mut items: Vec<&ProcInfo> = self
            .procs
            .iter()
            .filter(|proc_info| {
                needle.is_empty()
                    || proc_info.cmd.to_lowercase().contains(&needle)
                    || proc_info.user.to_lowercase().contains(&needle)
            })
            .collect();
        items.sort_by(|a, b| {
            let order = compare_proc(a, b, self.sort_key);
            if self.sort_desc {
                order.reverse()
            } else {
                order
            }
        });
        items
    }

    fn apply_snapshot(&mut self, snapshot: Snapshot) {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let window = 5i64;
        let mut input_sum = 0i64;
        let mut output_sum = 0i64;
        for bucket in &snapshot.buckets {
            if bucket.len() >= 5 && bucket[0] > now_secs - window {
                input_sum += bucket[1];
                output_sum += bucket[2];
            }
        }
        self.in_tps = input_sum.max(0) as f64 / window as f64;
        self.out_tps = output_sum.max(0) as f64 / window as f64;

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.samples.push_back(Sample {
            ts,
            in_tps: self.in_tps,
            out_tps: self.out_tps,
            in_flight: snapshot.in_flight,
            p50: snapshot.latency_p50_ms,
            p95: snapshot.latency_p95_ms,
            errors: snapshot.errors,
        });
        while self.samples.len() > 3600 {
            self.samples.pop_front();
        }
        self.snapshot = Some(snapshot);
    }

    fn sample_system(&mut self) {
        if self.last_sys.elapsed() >= Duration::from_millis(1000) {
            self.system = self.sampler.sample();
            self.last_sys = Instant::now();
        }
        if let Some((_, at)) = &self.status {
            if at.elapsed() > Duration::from_secs(4) {
                self.status = None;
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if self.input.is_some() {
            self.handle_input(key);
            return false;
        }
        if self.tab == Tab::System {
            match key.code {
                KeyCode::Char('s') => {
                    self.sort_key = self.sort_key.next();
                    self.sort_desc = self.sort_key.default_desc();
                    self.proc_selected = 0;
                    return false;
                }
                KeyCode::Char('r') => {
                    self.sort_desc = !self.sort_desc;
                    return false;
                }
                KeyCode::Char('/') => {
                    self.open_input(Field::Filter);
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
            KeyCode::Char('q') => return true,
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
                self.target.lock().unwrap().enabled = self.monitoring;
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
                    self.update_target();
                }
            }
            KeyCode::Char('u') => self.open_input(Field::Url),
            KeyCode::Char('k') => self.open_input(Field::Key),
            KeyCode::Char('n') => self.open_input(Field::Name),
            KeyCode::Char('p') => self.open_input(Field::Poll),
            KeyCode::Enter => {
                if self.tab == Tab::Settings {
                    self.config.active = self.selected.min(self.config.backends.len() - 1);
                    self.config.save();
                    self.update_target();
                    self.status = Some(("backend switched".into(), Instant::now()));
                }
            }
            _ => {}
        }
        false
    }

    fn open_input(&mut self, field: Field) {
        if field == Field::Filter {
            self.input = Some(InputState {
                field,
                buffer: self.filter.clone(),
            });
            return;
        }
        let index = self.selected.min(self.config.backends.len().saturating_sub(1));
        let buffer = match field {
            Field::Url => self.config.backends[index].url.clone(),
            Field::Key => self.config.backends[index].api_key.clone(),
            Field::Name => self.config.backends[index].name.clone(),
            Field::Poll => self.config.poll_ms.to_string(),
            Field::Filter => self.filter.clone(),
        };
        self.input = Some(InputState { field, buffer });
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
            return;
        }
        if field == Field::Poll {
            if let Ok(ms) = value.parse::<u64>() {
                self.config.poll_ms = ms.clamp(200, 10_000);
                self.update_target();
                self.config.save();
            }
            return;
        }
        let index = self.selected.min(self.config.backends.len().saturating_sub(1));
        match field {
            Field::Url => self.config.backends[index].url = value,
            Field::Key => self.config.backends[index].api_key = value,
            Field::Name => self.config.backends[index].name = value,
            Field::Poll | Field::Filter => {}
        }
        self.config.save();
        self.update_target();
    }

    fn update_target(&self) {
        if let Some(backend) = self.config.backends.get(self.config.active) {
            let mut target = self.target.lock().unwrap();
            target.backend = backend.clone();
            target.poll_ms = self.config.poll_ms.max(200);
            target.enabled = self.monitoring;
        }
    }

    fn export_csv(&mut self) {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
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
