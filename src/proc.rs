use std::collections::{HashMap, HashSet};
use std::fs;
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub struct ProcInfo {
    pub pid: u32,
    pub user: String,
    pub cpu_pct: f64,
    pub mem_pct: f64,
    pub rss_mb: u64,
    pub state: char,
    pub etime_sec: u64,
    pub cmd: String,
    pub net_bps: f64,
    pub read_bps: f64,
    pub write_bps: f64,
    pub gpu_pct: [Option<f64>; 3],
}

#[derive(Clone, Copy, Default)]
struct Prev {
    ticks: u64,
    read_bytes: u64,
    write_bytes: u64,
    gpu_ns: [u64; 3],
}

/// Cached uid of one pid, with the process start time that proves the pid
/// was not reused. `/proc/<pid>/status` is re-read only when the entry is
/// new or older than `UID_TTL`, which keeps the per-sample scan cheap.
#[derive(Clone, Copy)]
struct UidCache {
    start_ticks: u64,
    uid: u32,
    checked_at: Instant,
}

/// Cached answer to "which fds of this pid point at a GPU device", with the
/// start time that proves the pid was not reused. The fd scan is the most
/// expensive part of a sample, so the verdict is reused until it ages out
/// (`GPU_SCAN_TTL`) and only the listed fds are read for engine counters.
#[derive(Clone)]
struct GpuCache {
    start_ticks: u64,
    /// This pid's `/dev/dri` and `/dev/kfd` descriptor numbers; empty when
    /// the pid holds none. `None` means the verdict itself is unknown.
    fds: Option<Vec<u32>>,
    checked_at: Instant,
}

/// How long a cached uid stays trusted (a process may change uid via setuid).
const UID_TTL: Duration = Duration::from_secs(30);
/// How long a cached GPU fd verdict stays trusted. A process that starts
/// using the GPU is picked up on the next re-scan, at most this late.
const GPU_SCAN_TTL: Duration = Duration::from_secs(5);

pub struct ProcSampler {
    prev: HashMap<u32, Prev>,
    prev_at: Instant,
    net_totals: HashMap<u32, u64>,
    prev_net_totals: HashMap<u32, u64>,
    prev_net_at: Instant,
    net_rates: HashMap<u32, f64>,
    pci_cards: Vec<(usize, String)>,
    pci_at: Option<Instant>,
    uid_names: HashMap<u32, String>,
    uids: HashMap<u32, UidCache>,
    gpu: HashMap<u32, GpuCache>,
    mem_total_mb: u64,
    mem_total_at: Option<Instant>,
}

impl ProcSampler {
    pub fn new() -> Self {
        Self {
            prev: HashMap::new(),
            prev_at: Instant::now(),
            net_totals: HashMap::new(),
            prev_net_totals: HashMap::new(),
            prev_net_at: Instant::now(),
            net_rates: HashMap::new(),
            pci_cards: Vec::new(),
            pci_at: None,
            uid_names: load_uid_names(),
            uids: HashMap::new(),
            gpu: HashMap::new(),
            mem_total_mb: read_mem_total_mb(),
            mem_total_at: Some(Instant::now()),
        }
    }

    pub fn sample(&mut self) -> Vec<ProcInfo> {
        let now = Instant::now();
        let elapsed = now.duration_since(self.prev_at).as_secs_f64().max(0.2);
        self.prev_at = now;
        // MemTotal does not change in practice; re-read it at most once a
        // minute instead of on every sample.
        if self
            .mem_total_at
            .map(|t| t.elapsed() >= Duration::from_secs(60))
            .unwrap_or(true)
        {
            self.mem_total_mb = read_mem_total_mb();
            self.mem_total_at = Some(now);
        }
        self.refresh_pci_cards();

        // `ss -tinp` is the most expensive part of a sample, so it never runs more
        // often than this regardless of how short `proc_ms` is set.
        let net_elapsed = now.duration_since(self.prev_net_at).as_secs_f64();
        if net_elapsed >= 1.8 {
            self.net_totals = sample_net_totals();
            let mut rates = HashMap::new();
            for (pid, total) in &self.net_totals {
                if let Some(prev) = self.prev_net_totals.get(pid) {
                    if total >= prev {
                        rates.insert(*pid, (total - prev) as f64 / net_elapsed);
                    }
                }
            }
            self.net_rates = rates;
            self.prev_net_totals = self.net_totals.clone();
            self.prev_net_at = now;
        }

        let uptime = read_uptime();
        let mut list = Vec::new();
        let mut seen = HashSet::with_capacity(512);

        if let Ok(entries) = fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !name.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                let Ok(pid) = name.parse::<u32>() else { continue };
                let Some((state, ticks, starttime, rss_kb)) = read_stat(pid) else {
                    continue;
                };
                let uid = self.uid_of(pid, starttime);
                let user = self
                    .uid_names
                    .get(&uid)
                    .cloned()
                    .unwrap_or_else(|| uid.to_string());
                let cmd = read_cmd(pid);
                let (read_bytes, write_bytes) = read_io(pid).unwrap_or((0, 0));

                let previous = self.prev.get(&pid).copied();
                let has_prev = previous.is_some();
                let prev = previous.unwrap_or_default();
                let cpu_pct = if has_prev && ticks >= prev.ticks {
                    (ticks - prev.ticks) as f64 / 100.0 / elapsed * 100.0
                } else {
                    0.0
                };
                let read_bps = if has_prev && read_bytes >= prev.read_bytes {
                    (read_bytes - prev.read_bytes) as f64 / elapsed
                } else {
                    0.0
                };
                let write_bps = if has_prev && write_bytes >= prev.write_bytes {
                    (write_bytes - prev.write_bytes) as f64 / elapsed
                } else {
                    0.0
                };

                // Disjoint field borrows: the GPU cache is mutable state,
                // the PCI card list is read-only here.
                let (gpu_ns, gpu_seen) = {
                    let gpu = &mut self.gpu;
                    let cards = &self.pci_cards;
                    read_gpu_usage(gpu, pid, starttime, cards)
                };
                let mut gpu_pct = [None; 3];
                for index in 0..3 {
                    if gpu_seen[index] {
                        if prev.gpu_ns[index] > 0 && gpu_ns[index] >= prev.gpu_ns[index] {
                            let usage =
                                (gpu_ns[index] - prev.gpu_ns[index]) as f64 / (elapsed * 1e9)
                                    * 100.0;
                            gpu_pct[index] = Some(usage.clamp(0.0, 100.0));
                        } else {
                            gpu_pct[index] = Some(0.0);
                        }
                    }
                }

                self.prev.insert(
                    pid,
                    Prev {
                        ticks,
                        read_bytes,
                        write_bytes,
                        gpu_ns,
                    },
                );
                seen.insert(pid);

                let mem_pct = if self.mem_total_mb > 0 {
                    rss_kb as f64 / 1024.0 / self.mem_total_mb as f64 * 100.0
                } else {
                    0.0
                };
                let etime_sec = uptime
                    .map(|up| {
                        let secs = up - starttime as f64 / 100.0;
                        if secs > 0.0 {
                            secs as u64
                        } else {
                            0
                        }
                    })
                    .unwrap_or(0);

                list.push(ProcInfo {
                    pid,
                    user,
                    cpu_pct,
                    mem_pct,
                    rss_mb: rss_kb / 1024,
                    state,
                    etime_sec,
                    cmd,
                    net_bps: self.net_rates.get(&pid).copied().unwrap_or(0.0),
                    read_bps,
                    write_bps,
                    gpu_pct,
                });
            }
        }

        self.prev.retain(|pid, _| seen.contains(pid));
        self.uids.retain(|pid, _| seen.contains(pid));
        self.gpu.retain(|pid, _| seen.contains(pid));
        list
    }

    /// Cached uid lookup: `/proc/<pid>/status` is re-read only when the pid
    /// is new (its start time changed) or the cached entry aged out.
    fn uid_of(&mut self, pid: u32, starttime: u64) -> u32 {
        if let Some(entry) = self.uids.get(&pid) {
            if entry.start_ticks == starttime && entry.checked_at.elapsed() < UID_TTL {
                return entry.uid;
            }
        }
        let uid = read_uid(pid).unwrap_or(0);
        self.uids.insert(
            pid,
            UidCache {
                start_ticks: starttime,
                uid,
                checked_at: Instant::now(),
            },
        );
        uid
    }

    fn refresh_pci_cards(&mut self) {
        if self.pci_at.map(|t| t.elapsed().as_secs() < 30).unwrap_or(false) {
            return;
        }
        self.pci_cards.clear();
        for index in 0..3 {
            let uevent = format!("/sys/class/drm/card{index}/device/uevent");
            if let Ok(text) = fs::read_to_string(uevent) {
                for line in text.lines() {
                    if let Some(pci) = line.strip_prefix("PCI_SLOT_NAME=") {
                        self.pci_cards.push((index, pci.trim().to_string()));
                        break;
                    }
                }
            }
        }
        self.pci_at = Some(Instant::now());
    }
}

fn read_stat(pid: u32) -> Option<(char, u64, u64, u64)> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = text.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let state = fields.first()?.chars().next()?;
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    let starttime: u64 = fields.get(19)?.parse().ok()?;
    let rss_pages: u64 = fields.get(21)?.parse().ok()?;
    Some((state, utime + stime, starttime, rss_pages * 4))
}

fn read_uid(pid: u32) -> Option<u32> {
    let text = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

fn read_cmd(pid: u32) -> String {
    let text = fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let joined = text
        .split('\0')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if joined.trim().is_empty() {
        fs::read_to_string(format!("/proc/{pid}/comm"))
            .unwrap_or_default()
            .trim()
            .to_string()
    } else {
        joined
    }
}

fn read_io(pid: u32) -> Option<(u64, u64)> {
    let text = fs::read_to_string(format!("/proc/{pid}/io")).ok()?;
    let mut read_bytes = 0;
    let mut write_bytes = 0;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("read_bytes:") {
            read_bytes = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("write_bytes:") {
            write_bytes = v.trim().parse().unwrap_or(0);
        }
    }
    Some((read_bytes, write_bytes))
}

fn read_uptime() -> Option<f64> {
    fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn read_mem_total_mb() -> u64 {
    let text = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("MemTotal:") {
            return v
                .split_whitespace()
                .next()
                .and_then(|x| x.parse::<u64>().ok())
                .unwrap_or(0)
                / 1024;
        }
    }
    0
}

fn load_uid_names() -> HashMap<u32, String> {
    let mut names = HashMap::new();
    if let Ok(text) = fs::read_to_string("/etc/passwd") {
        for line in text.lines() {
            let fields: Vec<&str> = line.split(':').collect();
            if fields.len() > 2 {
                if let Ok(uid) = fields[2].parse::<u32>() {
                    names.insert(uid, fields[0].to_string());
                }
            }
        }
    }
    names
}

/// GPU engine time of one pid, in nanoseconds per card. The fd scan that
/// finds `/dev/dri` and `/dev/kfd` descriptors is cached per pid
/// (`GPU_SCAN_TTL`), and only those descriptors are read for engine counters
/// instead of every fdinfo file of the process.
fn read_gpu_usage(
    cache: &mut HashMap<u32, GpuCache>,
    pid: u32,
    starttime: u64,
    cards: &[(usize, String)],
) -> ([u64; 3], [bool; 3]) {
    let mut sums = [0u64; 3];
    let mut seen = [false; 3];

    let cached = cache
        .get(&pid)
        .filter(|entry| {
            entry.start_ticks == starttime && entry.checked_at.elapsed() < GPU_SCAN_TTL
        })
        .map(|entry| entry.fds.clone());
    let drm_fds: Vec<u32> = match cached {
        // Fresh verdict: use it. An empty list means no GPU descriptors.
        Some(fds) => fds.unwrap_or_default(),
        None => match scan_drm_fds(pid) {
            Some(fds) => {
                cache.insert(
                    pid,
                    GpuCache {
                        start_ticks: starttime,
                        fds: Some(fds.clone()),
                        checked_at: Instant::now(),
                    },
                );
                fds
            }
            // The fd directory could not be read (the pid is gone): no verdict.
            None => return (sums, seen),
        },
    };

    for fd in drm_fds {
        let Ok(text) = fs::read_to_string(format!("/proc/{pid}/fdinfo/{fd}")) else {
            continue;
        };
        let pdev = text
            .lines()
            .find_map(|line| line.strip_prefix("drm-pdev:"))
            .map(|value| value.trim().to_string());
        let Some(pdev) = pdev else { continue };
        let Some(index) = cards
            .iter()
            .find(|(_, pci)| pci == &pdev)
            .map(|(index, _)| *index)
        else {
            continue;
        };
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("drm-engine-") {
                if let Some(value) = rest.split(':').nth(1) {
                    if let Ok(ns) = value.trim().trim_end_matches(" ns").parse::<u64>() {
                        sums[index] += ns;
                        seen[index] = true;
                    }
                }
            }
        }
    }
    (sums, seen)
}

/// fd numbers of this pid's `/dev/dri` and `/dev/kfd` descriptors, or `None`
/// when the fd directory could not be read.
fn scan_drm_fds(pid: u32) -> Option<Vec<u32>> {
    let fds = fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    let mut drm = Vec::new();
    for entry in fds.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        let target = target.to_string_lossy();
        if target.contains("/dev/dri/") || target.contains("/dev/kfd") {
            if let Ok(fd) = entry.file_name().to_string_lossy().parse::<u32>() {
                drm.push(fd);
            }
        }
    }
    Some(drm)
}

fn sample_net_totals() -> HashMap<u32, u64> {
    let Ok(output) = Command::new("ss").args(["-tinp"]).output() else {
        return HashMap::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut totals: HashMap<u32, u64> = HashMap::new();
    let mut current: Option<u32> = None;
    for line in text.lines() {
        if let Some(pos) = line.find("pid=") {
            let rest = &line[pos + 4..];
            let pid = rest
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);
            if pid > 0 {
                current = Some(pid);
            }
        }
        let indented = line
            .chars()
            .next()
            .map(|c| c.is_whitespace())
            .unwrap_or(false);
        if indented && line.contains("bytes_acked:") {
            if let Some(pid) = current {
                let acked = value_after(line, "bytes_acked:");
                let received = value_after(line, "bytes_received:");
                if acked + received > 0 {
                    *totals.entry(pid).or_insert(0) += acked + received;
                }
            }
        }
    }
    totals
}

fn value_after(line: &str, key: &str) -> u64 {
    line.find(key)
        .map(|pos| &line[pos + key.len()..])
        .and_then(|rest| {
            rest.split_whitespace()
                .next()
                .and_then(|v| v.trim_matches(|c: char| !c.is_ascii_digit()).parse().ok())
        })
        .unwrap_or(0)
}
