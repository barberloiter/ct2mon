use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub struct GpuInfo {
    pub index: usize,
    pub busy_pct: Option<f64>,
    pub vram_used_mb: Option<u64>,
    pub vram_total_mb: Option<u64>,
    pub temp_c: Option<f64>,
    /// Memory/junction temperature (`temp3_input` or the sensor labelled mem).
    pub mem_temp_c: Option<f64>,
    /// Current core clock in MHz.
    pub freq_mhz: Option<f64>,
    /// Current memory clock in MHz.
    pub mem_freq_mhz: Option<f64>,
    /// Fan speed in RPM (`fan1_input`).
    pub fan_rpm: Option<f64>,
    pub power_w: Option<f64>,
    /// True when `power_w` came from `power1_average` (a smoothed value)
    /// instead of the instantaneous `power1_input`.
    pub power_is_average: bool,
}

#[derive(Clone, Debug, Default)]
pub struct SystemStats {
    pub cpu_pct: f64,
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
    pub swap_used_mb: u64,
    pub swap_free_mb: u64,
    pub swap_total_mb: u64,
    pub proc_cpu_pct: f64,
    pub proc_rss_mb: u64,
    pub proc_pid: Option<u32>,
    pub gpus: Vec<GpuInfo>,
    pub net_rx_bps: f64,
    pub net_tx_bps: f64,
    pub net_rx_total: u64,
    pub net_tx_total: u64,
    pub net_addrs: Vec<(String, String)>,
    pub disk_read_bps: f64,
    pub disk_write_bps: f64,
    pub sys_total_mb: u64,
    pub sys_used_mb: u64,
    pub sys_free_mb: u64,
    pub home_total_mb: u64,
    pub home_used_mb: u64,
    pub home_free_mb: u64,
    pub cpu_freq_avg_ghz: f64,
    pub cpu_freq_max_current_ghz: f64,
    pub cpu_temp_c: Option<f64>,
    pub load1: f64,
    pub load5: f64,
}

pub struct SystemSampler {
    prev_cpu: Option<(u64, u64)>,
    prev_proc_ticks: Option<u64>,
    prev_net: Option<(u64, u64)>,
    prev_disk: Option<(u64, u64)>,
    prev_at: Option<Instant>,
    pid: Option<u32>,
    port: Option<u16>,
    addrs: Vec<(String, String)>,
    addrs_at: Option<Instant>,
    /// When the last "no server process found" search happened. Re-probing
    /// costs a full /proc fd scan, so failures back off for a few seconds.
    scan_failed_at: Option<Instant>,
}

impl SystemSampler {
    pub fn new() -> Self {
        Self {
            prev_cpu: None,
            prev_proc_ticks: None,
            prev_net: None,
            prev_disk: None,
            prev_at: None,
            pid: None,
            port: None,
            addrs: Vec::new(),
            addrs_at: None,
            scan_failed_at: None,
        }
    }

    /// Port of the active backend, used to attribute the serving process.
    pub fn set_backend_port(&mut self, port: Option<u16>) {
        if port != self.port {
            self.port = port;
            self.pid = None;
            self.prev_proc_ticks = None;
            // A new backend deserves an immediate search, not the failure
            // back-off of the previous one.
            self.scan_failed_at = None;
        }
    }

    pub fn sample(&mut self) -> SystemStats {
        let now = Instant::now();
        let elapsed = self
            .prev_at
            .map(|t| now.duration_since(t).as_secs_f64())
            .unwrap_or(0.0);

        let (total, idle) = read_cpu_ticks();
        let cpu_pct = if let Some((pt, pi)) = self.prev_cpu {
            let dt = total.saturating_sub(pt) as f64;
            let di = idle.saturating_sub(pi) as f64;
            if dt > 0.0 {
                (dt - di) / dt * 100.0
            } else {
                0.0
            }
        } else {
            0.0
        };
        self.prev_cpu = Some((total, idle));

        let pid = self.find_service_pid(self.port);
        if pid != self.pid {
            self.pid = pid;
            self.prev_proc_ticks = None;
        }
        let (proc_cpu_pct, proc_rss_mb) = match pid {
            Some(pid) => {
                let ticks = read_proc_ticks(pid).unwrap_or(0);
                let cpu = match (self.prev_proc_ticks, elapsed > 0.0) {
                    (Some(prev), true) if ticks >= prev => {
                        (ticks - prev) as f64 / 100.0 / elapsed * 100.0
                    }
                    _ => 0.0,
                };
                self.prev_proc_ticks = Some(ticks);
                (cpu, read_proc_rss_mb(pid).unwrap_or(0))
            }
            None => (0.0, 0),
        };

        let (mem_total_mb, mem_avail_mb, swap_total_mb, swap_free_mb) = read_meminfo();

        let (net_rx, net_tx) = read_net_bytes();
        let (net_rx_bps, net_tx_bps) = match (self.prev_net, elapsed > 0.0) {
            (Some((prx, ptx)), true) if net_rx >= prx && net_tx >= ptx => (
                (net_rx - prx) as f64 / elapsed,
                (net_tx - ptx) as f64 / elapsed,
            ),
            _ => (0.0, 0.0),
        };
        self.prev_net = Some((net_rx, net_tx));

        let (disk_read, disk_write) = read_disk_bytes();
        let (disk_read_bps, disk_write_bps) = match (self.prev_disk, elapsed > 0.0) {
            (Some((pr, pw)), true) if disk_read >= pr && disk_write >= pw => (
                (disk_read - pr) as f64 / elapsed,
                (disk_write - pw) as f64 / elapsed,
            ),
            _ => (0.0, 0.0),
        };
        self.prev_disk = Some((disk_read, disk_write));

        if self.addrs_at.map(|t| t.elapsed().as_secs() > 30).unwrap_or(true) {
            self.addrs = read_ipv4_addrs();
            self.addrs_at = Some(now);
        }

        let (sys_total_mb, sys_used_mb, sys_free_mb) = fs_usage_mb("/").unwrap_or((0, 0, 0));
        let home = home_dir();
        let (home_total_mb, home_used_mb, home_free_mb) =
            fs_usage_mb(&home).unwrap_or((0, 0, 0));

        let (freq_avg, freq_max_current) = read_cpu_freq();
        let cpu_temp = read_cpu_sensor("temp1_input").map(|v| v as f64 / 1000.0);
        let (load1, load5) = read_loadavg();

        self.prev_at = Some(now);

        SystemStats {
            cpu_pct,
            mem_used_mb: mem_total_mb.saturating_sub(mem_avail_mb),
            mem_total_mb,
            swap_used_mb: swap_total_mb.saturating_sub(swap_free_mb),
            swap_free_mb,
            swap_total_mb,
            proc_cpu_pct,
            proc_rss_mb,
            proc_pid: pid,
            gpus: read_gpus(),
            net_rx_bps,
            net_tx_bps,
            net_rx_total: net_rx,
            net_tx_total: net_tx,
            net_addrs: self.addrs.clone(),
            disk_read_bps,
            disk_write_bps,
            sys_total_mb,
            sys_used_mb,
            sys_free_mb,
            home_total_mb,
            home_used_mb,
            home_free_mb,
            cpu_freq_avg_ghz: freq_avg,
            cpu_freq_max_current_ghz: freq_max_current,
            cpu_temp_c: cpu_temp,
            load1,
            load5,
        }
    }

    fn find_service_pid(&mut self, port: Option<u16>) -> Option<u32> {
        if let Some(pid) = self.pid {
            if Path::new(&format!("/proc/{pid}")).exists() {
                return Some(pid);
            }
        }
        // Finding the server costs a full /proc fd scan, so a backend that
        // is down is only re-searched every few seconds instead of every
        // sample.
        if let Some(at) = self.scan_failed_at {
            if at.elapsed() < Duration::from_secs(3) {
                return None;
            }
        }
        // A process listening on the backend port is the server to attribute.
        if let Some(port) = port {
            if let Some(pid) = find_listening_pid(port) {
                self.scan_failed_at = None;
                return Some(pid);
            }
        }
        let entries = fs::read_dir("/proc").ok()?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let cmdline = fs::read_to_string(entry.path().join("cmdline")).unwrap_or_default();
            if SERVICE_MARKERS.iter().any(|marker| cmdline.contains(marker)) {
                if let Ok(pid) = name.parse::<u32>() {
                    self.scan_failed_at = None;
                    return Some(pid);
                }
            }
        }
        self.scan_failed_at = Some(Instant::now());
        None
    }
}

/// Command-line fragments that identify an inference or translation server.
const SERVICE_MARKERS: &[&str] = &[
    "app.server",
    "ct2-opusmt",
    "llama-server",
    "llama-server.wasm",
    "vllm",
    "sglang",
    "trtllm-serve",
    "text-generation-server",
    "ollama",
    "tgi",
];

/// Find the process holding a listening TCP socket, reading `/proc/net/tcp*`.
fn find_listening_pid(port: u16) -> Option<u32> {
    let mut socket_inodes: Vec<u64> = Vec::new();
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 10 {
                continue;
            }
            // Field 3 is the state; LISTEN is 0A. Field 2 is local_addr:port.
            if fields[3] != "0A" {
                continue;
            }
            let Some(port_hex) = fields[2].rsplit(':').next() else {
                continue;
            };
            let Ok(local_port) = u32::from_str_radix(port_hex, 16) else {
                continue;
            };
            if local_port != port as u32 {
                continue;
            }
            if let Ok(inode) = fields[9].parse::<u64>() {
                if inode != 0 {
                    socket_inodes.push(inode);
                }
            }
        }
    }
    if socket_inodes.is_empty() {
        return None;
    }
    let entries = fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(fd_dir) = fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        for fd in fd_dir.flatten() {
            let Ok(link) = fs::read_link(fd.path()) else {
                continue;
            };
            let link = link.to_string_lossy();
            let Some(rest) = link.strip_prefix("socket:[") else {
                continue;
            };
            let inode: u64 = match rest.trim_end_matches(']').parse() {
                Ok(value) => value,
                Err(_) => continue,
            };
            if socket_inodes.contains(&inode) {
                return name.parse::<u32>().ok();
            }
        }
    }
    None
}

fn read_cpu_ticks() -> (u64, u64) {
    let text = fs::read_to_string("/proc/stat").unwrap_or_default();
    let line = text.lines().next().unwrap_or_default();
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse().ok())
        .collect();
    if values.len() < 4 {
        return (0, 0);
    }
    let total: u64 = values.iter().sum();
    let idle = values[3] + values.get(4).copied().unwrap_or(0);
    (total, idle)
}

fn read_proc_ticks(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = text.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}

fn read_proc_rss_mb(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let pages: u64 = text.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096 / 1024 / 1024)
}

fn read_meminfo() -> (u64, u64, u64, u64) {
    let text = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let mut total = 0;
    let mut avail = 0;
    let mut swap_total = 0;
    let mut swap_free = 0;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("MemTotal:") {
            total = v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("MemAvailable:") {
            avail = v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("SwapTotal:") {
            swap_total = v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("SwapFree:") {
            swap_free = v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
        }
    }
    (total / 1024, avail / 1024, swap_total / 1024, swap_free / 1024)
}

fn read_net_bytes() -> (u64, u64) {
    let text = fs::read_to_string("/proc/net/dev").unwrap_or_default();
    let mut rx = 0;
    let mut tx = 0;
    for line in text.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        if iface.trim() == "lo" {
            continue;
        }
        let values: Vec<u64> = rest
            .split_whitespace()
            .filter_map(|v| v.parse().ok())
            .collect();
        if values.len() >= 9 {
            rx += values[0];
            tx += values[8];
        }
    }
    (rx, tx)
}

fn read_ipv4_addrs() -> Vec<(String, String)> {
    let output = Command::new("ip").args(["-o", "-4", "addr", "show"]).output();
    let Ok(output) = output else { return Vec::new() };
    let text = String::from_utf8_lossy(&output.stdout);
    let names = read_connection_names();
    let mut result = Vec::new();
    for line in text.lines() {
        let Some((_, rest)) = line.split_once(": ") else {
            continue;
        };
        let iface = rest.split_whitespace().next().unwrap_or("").to_string();
        if iface == "lo" {
            continue;
        }
        if let Some(pos) = line.find("inet ") {
            let addr = line[pos + 5..].split_whitespace().next().unwrap_or("");
            let ip = addr.split('/').next().unwrap_or("");
            if !ip.is_empty() {
                let label = match names.get(&iface) {
                    Some(name) if name != &iface => format!("{name} ({iface})"),
                    _ => iface.clone(),
                };
                result.push((label, ip.to_string()));
            }
        }
    }
    result
}

fn read_connection_names() -> HashMap<String, String> {
    let Ok(output) = Command::new("nmcli")
        .args(["-t", "-f", "NAME,DEVICE", "connection", "show", "--active"])
        .output()
    else {
        return HashMap::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut names = HashMap::new();
    for line in text.lines() {
        if let Some((name, device)) = line.split_once(':') {
            if !name.is_empty() && !device.is_empty() {
                names.insert(device.to_string(), name.to_string());
            }
        }
    }
    names
}

fn read_disk_bytes() -> (u64, u64) {
    let text = fs::read_to_string("/proc/diskstats").unwrap_or_default();
    let mut read = 0;
    let mut write = 0;
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 14 {
            continue;
        }
        if !is_whole_disk(fields[2]) {
            continue;
        }
        read += fields[5].parse::<u64>().unwrap_or(0) * 512;
        write += fields[9].parse::<u64>().unwrap_or(0) * 512;
    }
    (read, write)
}

fn is_whole_disk(name: &str) -> bool {
    if name.starts_with("loop")
        || name.starts_with("ram")
        || name.starts_with("zram")
        || name.starts_with("dm-")
        || name.starts_with("sr")
    {
        return false;
    }
    if name.starts_with("nvme") || name.starts_with("mmcblk") {
        return !name.contains('p');
    }
    if name.starts_with("sd") || name.starts_with("vd") || name.starts_with("hd") {
        return !name
            .chars()
            .last()
            .map(|c| c.is_ascii_digit())
            .unwrap_or(false);
    }
    false
}

fn fs_usage_mb(path: &str) -> Option<(u64, u64, u64)> {
    let c_path = CString::new(path).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    let frsize = stat.f_frsize as u64;
    let total = stat.f_blocks as u64 * frsize / 1024 / 1024;
    let free = stat.f_bavail as u64 * frsize / 1024 / 1024;
    Some((total, total.saturating_sub(free), free))
}

fn read_cpu_freq() -> (f64, f64) {
    let text = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let mut sum = 0.0;
    let mut count = 0;
    let mut max: f64 = 0.0;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("cpu MHz") {
            if let Some(mhz) = value
                .split(':')
                .nth(1)
                .and_then(|v| v.trim().parse::<f64>().ok())
            {
                sum += mhz;
                count += 1;
                if mhz > max {
                    max = mhz;
                }
            }
        }
    }
    if count > 0 {
        (sum / count as f64 / 1000.0, max / 1000.0)
    } else {
        (0.0, 0.0)
    }
}

fn read_cpu_sensor(file: &str) -> Option<u64> {
    const CPU_SENSORS: [&str; 5] = [
        "k10temp",
        "coretemp",
        "zenpower",
        "cpu_thermal",
        "soc_thermal",
    ];
    for entry in fs::read_dir("/sys/class/hwmon").ok()?.flatten() {
        let name = fs::read_to_string(entry.path().join("name")).unwrap_or_default();
        if CPU_SENSORS.contains(&name.trim()) {
            if let Ok(text) = fs::read_to_string(entry.path().join(file)) {
                return text.trim().parse().ok();
            }
        }
    }
    None
}

fn home_dir() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "/home".into())
}

fn read_loadavg() -> (f64, f64) {
    let text = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let values: Vec<f64> = text
        .split_whitespace()
        .take(2)
        .filter_map(|v| v.parse().ok())
        .collect();
    (
        values.first().copied().unwrap_or(0.0),
        values.get(1).copied().unwrap_or(0.0),
    )
}

fn read_gpus() -> Vec<GpuInfo> {
    // Enumerate every DRM card instead of assuming card0..card2, so machines
    // with more than three GPUs (or cards not starting at 0) still work.
    let mut devices: Vec<(usize, std::path::PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(number) = name
                .strip_prefix("card")
                .and_then(|rest| rest.parse::<usize>().ok())
            else {
                continue;
            };
            // Connector entries (card0-DP-1) do not parse; `device` exists only
            // for real cards, not for the legacy framebuffer placeholder.
            let device = entry.path().join("device");
            if device.exists() {
                devices.push((number, device));
            }
        }
    }
    devices.sort_by_key(|(index, _)| *index);

    devices
        .into_iter()
        .map(|(index, device)| {
            let hwmon = find_gpu_hwmon(&device);
            let (power_w, power_is_average) = hwmon
                .as_ref()
                .map(|path| read_gpu_power(path))
                .unwrap_or((None, false));
            let temp_c = hwmon
                .as_ref()
                .and_then(|hwmon| read_u64(hwmon.join("temp1_input")))
                .map(|v| v as f64 / 1000.0);
            let mem_temp_c = hwmon.as_ref().and_then(|hwmon| read_gpu_mem_temp(hwmon));
            let freq_mhz = hwmon
                .as_ref()
                .and_then(|hwmon| read_gpu_freq(&device, hwmon, 1));
            let mem_freq_mhz = hwmon
                .as_ref()
                .and_then(|hwmon| read_gpu_freq(&device, hwmon, 2));
            let fan_rpm = hwmon
                .as_ref()
                .and_then(|hwmon| read_u64(hwmon.join("fan1_input")))
                .map(|v| v as f64);
            GpuInfo {
                index,
                busy_pct: read_u64(device.join("gpu_busy_percent")).map(|v| v as f64),
                vram_used_mb: read_u64(device.join("mem_info_vram_used"))
                    .map(|v| v / 1024 / 1024),
                vram_total_mb: read_u64(device.join("mem_info_vram_total"))
                    .map(|v| v / 1024 / 1024),
                temp_c,
                mem_temp_c,
                freq_mhz,
                mem_freq_mhz,
                fan_rpm,
                power_w,
                power_is_average,
            }
        })
        .collect()
}

fn read_u64(path: std::path::PathBuf) -> Option<u64> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Locate the `hwmon` directory belonging to this card. Prefer the `amdgpu`
/// entry so a card with several hwmon children cannot mix up its sensors.
fn find_gpu_hwmon(device: &Path) -> Option<std::path::PathBuf> {
    let mut fallback = None;
    for entry in fs::read_dir(device.join("hwmon")).ok()?.flatten() {
        let name = fs::read_to_string(entry.path().join("name")).unwrap_or_default();
        if name.trim() == "amdgpu" {
            return Some(entry.path());
        }
        if fallback.is_none() {
            fallback = Some(entry.path());
        }
    }
    fallback
}

/// Read GPU package power. `power1_average` is the driver's smoothed value and
/// is preferred when available; many cards (e.g. two RDNA2 dGPUs here) only
/// expose `power1_input`. Both are in microwatts per the hwmon spec.
fn read_gpu_power(hwmon: &Path) -> (Option<f64>, bool) {
    if let Some(value) = read_u64(hwmon.join("power1_average")) {
        return (Some(microwatts_to_watts(value)), true);
    }
    if let Some(value) = read_u64(hwmon.join("power1_input")) {
        return (Some(microwatts_to_watts(value)), false);
    }
    (None, false)
}

fn microwatts_to_watts(value: u64) -> f64 {
    value as f64 / 1_000_000.0
}

/// Memory temperature. Prefer the sensor whose label mentions "mem"; AMD
/// exposes edge (`temp1`), junction (`temp2`) and memory (`temp3`) sensors, so
/// fall back to `temp3_input` when the labels are absent.
fn read_gpu_mem_temp(hwmon: &Path) -> Option<f64> {
    if let Ok(entries) = fs::read_dir(hwmon) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(stem) = name.strip_suffix("_label") else {
                continue;
            };
            let label = fs::read_to_string(entry.path()).unwrap_or_default();
            if label.to_ascii_lowercase().contains("mem") {
                if let Some(value) = read_u64(hwmon.join(format!("{stem}_input"))) {
                    return Some(value as f64 / 1000.0);
                }
            }
        }
    }
    read_u64(hwmon.join("temp3_input")).map(|value| value as f64 / 1000.0)
}

/// Current GPU core (1) or memory (2) clock in MHz. `freq*_input` from hwmon
/// is in Hz; `pp_dpm_*` lists all states and marks the active one with `*`.
fn read_gpu_freq(device: &Path, hwmon: &Path, which: u8) -> Option<f64> {
    let input = if which == 1 {
        "freq1_input"
    } else {
        "freq2_input"
    };
    if let Some(hz) = read_u64(hwmon.join(input)) {
        if hz > 0 {
            return Some(hz as f64 / 1_000_000.0);
        }
    }
    let dpm = if which == 1 {
        "pp_dpm_sclk"
    } else {
        "pp_dpm_mclk"
    };
    read_active_dpm_mhz(&device.join(dpm))
}

fn read_active_dpm_mhz(path: &Path) -> Option<f64> {
    let text = fs::read_to_string(path).ok()?;
    text.lines()
        .find(|line| line.trim_end().ends_with('*'))
        .and_then(parse_mhz)
}

/// Parse `860Mhz` (case-insensitive) from a `pp_dpm_*` line such as
/// `1: 860Mhz *`.
fn parse_mhz(line: &str) -> Option<f64> {
    for token in line.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if let Some(number) = lower.strip_suffix("mhz") {
            if let Ok(value) = number.trim_end_matches(':').trim().parse::<f64>() {
                return Some(value);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hwmon_microwatts_become_watts() {
        assert!((microwatts_to_watts(15_000_000) - 15.0).abs() < 1e-9);
        assert!((microwatts_to_watts(36_002_000) - 36.002).abs() < 1e-9);
    }

    #[test]
    fn dpm_active_line_yields_mhz() {
        assert_eq!(parse_mhz("1: 860Mhz *"), Some(860.0));
        assert_eq!(parse_mhz("0: 500MHz"), Some(500.0));
        assert_eq!(parse_mhz("1: 350mhz *"), Some(350.0));
        assert_eq!(parse_mhz("not a clock"), None);
    }

    /// Run with:
    ///   cargo test live_gpu_power -- --ignored --nocapture
    /// Compare the printed watts with `rocm-smi --showpower` (AMD) or
    /// `nvidia-smi --query-gpu=power.draw`.
    #[test]
    #[ignore]
    fn live_gpu_power_readings() {
        let gpus = read_gpus();
        assert!(!gpus.is_empty(), "no DRM cards found");
        for gpu in &gpus {
            println!(
                "GPU{} busy={:?}% vram={:?}/{:?} MB temp={:?}C mem={:?}C \
                 freq={:?}MHz memfreq={:?}MHz fan={:?}RPM power={:?}W avg={}",
                gpu.index,
                gpu.busy_pct.map(|v| v.round()),
                gpu.vram_used_mb,
                gpu.vram_total_mb,
                gpu.temp_c.map(|v| v.round()),
                gpu.mem_temp_c.map(|v| v.round()),
                gpu.freq_mhz.map(|v| v.round()),
                gpu.mem_freq_mhz.map(|v| v.round()),
                gpu.fan_rpm.map(|v| v.round()),
                gpu.power_w.map(|v| (v * 10.0).round() / 10.0),
                gpu.power_is_average
            );
        }
        assert!(
            gpus.iter().any(|gpu| gpu.power_w.is_some()),
            "no GPU exposed power1_average or power1_input"
        );
    }
}
