use std::{
    collections::{HashMap, HashSet},
    ffi::CString,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Instant,
};

pub const HISTORY_LEN: usize = 60;

const GIB_KIB: f64 = 1024.0 * 1024.0;
const GIB_BYTES: f64 = 1024.0 * 1024.0 * 1024.0;
const MIB_BYTES: u64 = 1024 * 1024;
const PREFERRED_HWMON_NAMES: &[&str] = &["k10temp", "coretemp", "zenpower", "apple_smc"];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CpuTicks {
    pub total: u64,
    pub idle: u64,
}

impl CpuTicks {
    /// Percentage CPU utilization (0.0..=100.0) between `prev` and `self`.
    pub fn usage_pct_since(self, prev: CpuTicks) -> f32 {
        let d_total = self.total.saturating_sub(prev.total);
        if d_total == 0 {
            return 0.0;
        }
        let d_idle = self.idle.saturating_sub(prev.idle);
        let busy = d_total.saturating_sub(d_idle) as f32;
        ((busy / d_total as f32) * 100.0).clamp(0.0, 100.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
pub enum ProcessSort {
    #[default]
    Cpu,
    Memory,
}

#[derive(Clone, Debug, Default)]
pub struct ProcessEntry {
    pub pid: u32,
    pub name: String,
    pub cpu_pct: f32,
    pub mem_pct: f32,
    pub rss_bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub struct GpuMetrics {
    pub name: String,
    pub busy_pct: Option<f32>,
    pub temp_c: Option<f32>,
    pub vram_used_mb: Option<u64>,
    pub vram_total_mb: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct MountMetrics {
    pub mount_point: String,
    pub used_gb: f32,
    pub total_gb: f32,
}

#[derive(Clone, Debug, Default)]
pub struct TelemetrySnapshot {
    pub cpu_model: String,
    pub cpu_pct: f32,
    pub ram_pct: f32,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub swap_pct: f32,
    pub temp_c: Option<f32>,
    pub net_rx_bps: u64,
    pub net_tx_bps: u64,
    pub cpu_history: Vec<f32>,
    pub ram_history: Vec<f32>,
    // Full-tier fields (populated only when full_mode = true):
    pub per_core_pct: Vec<f32>,
    pub load_avg: [f32; 3],
    pub uptime_secs: u64,
    pub gpu: Option<GpuMetrics>,
    pub mounts: Vec<MountMetrics>,
    pub top_processes: Vec<ProcessEntry>,
}

/// Parse `/proc/stat` into aggregate CPU ticks and per-logical-core ticks.
pub fn parse_proc_stat_totals(content: &str) -> Option<(CpuTicks, Vec<CpuTicks>)> {
    let mut agg = None;
    let mut per_core = Vec::new();

    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(label) = parts.next() else {
            continue;
        };
        if label == "cpu" {
            if let Some(ticks) = parse_cpu_tick_cols(parts) {
                agg = Some(ticks);
            }
        } else if let Some(rest) = label.strip_prefix("cpu") {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                if let Some(ticks) = parse_cpu_tick_cols(parts) {
                    per_core.push(ticks);
                }
            }
        }
    }

    agg.map(|total| (total, per_core))
}

fn parse_cpu_tick_cols<'a>(parts: impl Iterator<Item = &'a str>) -> Option<CpuTicks> {
    let mut cols = [0u64; 8];
    let mut count = 0usize;
    for (idx, tok) in parts.take(8).enumerate() {
        cols[idx] = tok.parse::<u64>().ok()?;
        count += 1;
    }
    if count < 4 {
        return None;
    }
    let idle = cols[3].saturating_add(cols[4]);
    let total = cols.iter().fold(0u64, |acc, &v| acc.saturating_add(v));
    Some(CpuTicks { total, idle })
}

/// Parse `/proc/meminfo` returning `(used_gib, total_gib, ram_pct, swap_pct)`.
pub fn parse_proc_meminfo(content: &str) -> (f32, f32, f32, f32) {
    let (used_gib, total_gib, ram_pct, swap_pct, _) = parse_proc_meminfo_raw(content);
    (used_gib, total_gib, ram_pct, swap_pct)
}

fn parse_proc_meminfo_raw(content: &str) -> (f32, f32, f32, f32, u64) {
    let mut mem_total = 0u64;
    let mut mem_free = 0u64;
    let mut mem_available: Option<u64> = None;
    let mut buffers = 0u64;
    let mut cached = 0u64;
    let mut swap_total = 0u64;
    let mut swap_free = 0u64;

    for line in content.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(val) = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        match key.trim() {
            "MemTotal" => mem_total = val,
            "MemFree" => mem_free = val,
            "MemAvailable" => mem_available = Some(val),
            "Buffers" => buffers = val,
            "Cached" => cached = val,
            "SwapTotal" => swap_total = val,
            "SwapFree" => swap_free = val,
            _ => {}
        }
    }

    let avail = mem_available
        .unwrap_or_else(|| mem_free.saturating_add(buffers).saturating_add(cached))
        .min(mem_total);
    let used_kib = mem_total.saturating_sub(avail);
    let used_gib = (used_kib as f64 / GIB_KIB) as f32;
    let total_gib = (mem_total as f64 / GIB_KIB) as f32;
    let ram_pct = if mem_total == 0 {
        0.0
    } else {
        ((used_kib as f64 / mem_total as f64) * 100.0).clamp(0.0, 100.0) as f32
    };

    let swap_used_kib = swap_total.saturating_sub(swap_free.min(swap_total));
    let swap_pct = if swap_total == 0 {
        0.0
    } else {
        ((swap_used_kib as f64 / swap_total as f64) * 100.0).clamp(0.0, 100.0) as f32
    };

    (used_gib, total_gib, ram_pct, swap_pct, mem_total)
}

/// Parse `/proc/net/dev` summing RX and TX byte counters across all non-loopback interfaces.
pub fn parse_proc_net_dev(content: &str) -> (u64, u64) {
    let mut rx_total = 0u64;
    let mut tx_total = 0u64;

    for line in content.lines() {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface.trim();
        if iface.is_empty() || iface == "lo" {
            continue;
        }
        let mut cols = rest.split_whitespace();
        let Some(rx) = cols.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let Some(tx) = cols.nth(7).and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        rx_total = rx_total.saturating_add(rx);
        tx_total = tx_total.saturating_add(tx);
    }

    (rx_total, tx_total)
}

/// Parse `/proc/<pid>/stat` returning `(comm, utime + stime, rss_pages)`.
pub fn parse_proc_pid_stat(content: &str) -> Option<(String, u64, u64)> {
    let open = content.find('(')?;
    let close = content.rfind(')')?;
    if open >= close {
        return None;
    }
    let comm = content[open + 1..close].to_string();
    let after = content.get(close + 1..)?;
    let fields: Vec<&str> = after.split_whitespace().collect();
    if fields.len() <= 21 {
        return None;
    }
    let utime = fields[11].parse::<u64>().ok()?;
    let stime = fields[12].parse::<u64>().ok()?;
    let rss_pages = fields[21].parse::<u64>().ok()?;
    Some((comm, utime.saturating_add(stime), rss_pages))
}

/// Parse `/proc/loadavg` returning `[1m, 5m, 15m]` load averages.
pub fn parse_proc_loadavg(content: &str) -> [f32; 3] {
    let mut parts = content.split_whitespace();
    let l1 = parts
        .next()
        .and_then(|s| s.parse::<f32>().ok())
        .unwrap_or(0.0);
    let l5 = parts
        .next()
        .and_then(|s| s.parse::<f32>().ok())
        .unwrap_or(0.0);
    let l15 = parts
        .next()
        .and_then(|s| s.parse::<f32>().ok())
        .unwrap_or(0.0);
    [l1, l5, l15]
}

/// Parse `/proc/uptime` returning whole uptime seconds.
pub fn parse_proc_uptime(content: &str) -> u64 {
    content
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v as u64)
        .unwrap_or(0)
}

/// Format a byte/s rate using `B/s`, `KB/s`, or `MB/s`.
pub fn format_rate_bps(bps: u64) -> String {
    if bps < 1024 {
        format!("{bps} B/s")
    } else if bps < 1024 * 1024 {
        format!("{:.1} KB/s", bps as f64 / 1024.0)
    } else {
        format!("{:.1} MB/s", bps as f64 / (1024.0 * 1024.0))
    }
}

/// Format byte counts concisely as `"0 MB"`, `"{mb} MB"` (`< 1024 MiB`), or `"{gb:.1} GB"`.
pub fn format_bytes_mb_gb(bytes: u64) -> String {
    if bytes == 0 {
        return "0 MB".to_string();
    }
    if bytes < 1024 * MIB_BYTES {
        let mb = ((bytes as f64 / MIB_BYTES as f64).round() as u64).max(1);
        format!("{mb} MB")
    } else {
        format!("{:.1} GB", bytes as f64 / GIB_BYTES)
    }
}

/// Format uptime seconds concisely (e.g. `"6h 14m"`).
pub fn format_uptime(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

/// Two-tier native `/proc` & `/sys` telemetry collector.
pub struct TelemetryCollector {
    full_mode: bool,
    process_sort: ProcessSort,
    page_size_bytes: u64,
    prev_cpu_agg: Option<CpuTicks>,
    prev_per_core: Vec<CpuTicks>,
    prev_net: Option<(Instant, u64, u64)>,
    prev_proc_ticks: HashMap<u32, u64>,
    snapshot: TelemetrySnapshot,
}

impl Default for TelemetryCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryCollector {
    pub fn new() -> Self {
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
        let snapshot = TelemetrySnapshot { cpu_model: detect_cpu_model(), ..Default::default() };
        Self {
            full_mode: false,
            process_sort: ProcessSort::default(),
            page_size_bytes: page_size,
            prev_cpu_agg: None,
            prev_per_core: Vec::new(),
            prev_net: None,
            prev_proc_ticks: HashMap::new(),
            snapshot,
        }
    }

    pub fn set_full_mode(&mut self, full: bool) {
        self.full_mode = full;
        if !full {
            self.prev_per_core.clear();
            self.prev_proc_ticks.clear();
            self.snapshot.per_core_pct.clear();
            self.snapshot.load_avg = [0.0; 3];
            self.snapshot.uptime_secs = 0;
            self.snapshot.gpu = None;
            self.snapshot.mounts.clear();
            self.snapshot.top_processes.clear();
        }
    }

    pub fn set_process_sort(&mut self, sort: ProcessSort) {
        self.process_sort = sort;
    }

    pub fn process_sort(&self) -> ProcessSort {
        self.process_sort
    }

    pub fn snapshot(&self) -> &TelemetrySnapshot {
        &self.snapshot
    }

    pub fn sample(&mut self, now: Instant) {
        let mut delta_total_cpu = 0u64;
        if let Ok(stat) = fs::read_to_string("/proc/stat") {
            if let Some((agg, per_core)) = parse_proc_stat_totals(&stat) {
                self.snapshot.cpu_pct = self
                    .prev_cpu_agg
                    .map(|prev| agg.usage_pct_since(prev))
                    .unwrap_or(0.0);
                delta_total_cpu = self
                    .prev_cpu_agg
                    .map(|prev| agg.total.saturating_sub(prev.total))
                    .unwrap_or(0);
                self.prev_cpu_agg = Some(agg);

                if self.full_mode {
                    self.snapshot.per_core_pct = per_core
                        .iter()
                        .enumerate()
                        .map(|(idx, ticks)| {
                            self.prev_per_core
                                .get(idx)
                                .map(|&prev| ticks.usage_pct_since(prev))
                                .unwrap_or(0.0)
                        })
                        .collect();
                    self.prev_per_core = per_core;
                }
            }
        }

        let mut mem_total_kib = 0u64;
        if let Ok(meminfo) = fs::read_to_string("/proc/meminfo") {
            let (used_gib, total_gib, ram_pct, swap_pct, total_kib) =
                parse_proc_meminfo_raw(&meminfo);
            self.snapshot.ram_used_gb = used_gib;
            self.snapshot.ram_total_gb = total_gib;
            self.snapshot.ram_pct = ram_pct;
            self.snapshot.swap_pct = swap_pct;
            mem_total_kib = total_kib;
        }

        self.snapshot.temp_c = read_cpu_temp();

        if let Ok(net_dev) = fs::read_to_string("/proc/net/dev") {
            let (rx, tx) = parse_proc_net_dev(&net_dev);
            if let Some((prev_time, prev_rx, prev_tx)) = self.prev_net {
                let dt = now.saturating_duration_since(prev_time).as_secs_f64();
                if dt > 0.0 {
                    self.snapshot.net_rx_bps =
                        ((rx.saturating_sub(prev_rx) as f64) / dt).round() as u64;
                    self.snapshot.net_tx_bps =
                        ((tx.saturating_sub(prev_tx) as f64) / dt).round() as u64;
                } else {
                    self.snapshot.net_rx_bps = 0;
                    self.snapshot.net_tx_bps = 0;
                }
            }
            self.prev_net = Some((now, rx, tx));
        }

        push_history(&mut self.snapshot.cpu_history, self.snapshot.cpu_pct);
        push_history(&mut self.snapshot.ram_history, self.snapshot.ram_pct);

        if self.full_mode {
            if let Ok(loadavg) = fs::read_to_string("/proc/loadavg") {
                self.snapshot.load_avg = parse_proc_loadavg(&loadavg);
            }
            if let Ok(uptime) = fs::read_to_string("/proc/uptime") {
                self.snapshot.uptime_secs = parse_proc_uptime(&uptime);
            }
            self.snapshot.gpu = read_gpu_metrics();
            self.snapshot.mounts = read_mounts();
            self.snapshot.top_processes = self.sample_top_processes(delta_total_cpu, mem_total_kib);
        }
    }

    fn sample_top_processes(
        &mut self,
        delta_total_cpu: u64,
        mem_total_kib: u64,
    ) -> Vec<ProcessEntry> {
        let mut next_ticks = HashMap::new();
        let mut entries = Vec::new();
        let ram_total_bytes = mem_total_kib.saturating_mul(1024);

        let Ok(proc_dir) = fs::read_dir("/proc") else {
            self.prev_proc_ticks.clear();
            return entries;
        };

        for entry in proc_dir.flatten() {
            let file_name = entry.file_name();
            let Some(pid_str) = file_name.to_str() else {
                continue;
            };
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };
            let stat_path = entry.path().join("stat");
            let Ok(stat) = fs::read_to_string(stat_path) else {
                continue;
            };
            let Some((name, ticks, rss_pages)) = parse_proc_pid_stat(&stat) else {
                continue;
            };

            next_ticks.insert(pid, ticks);
            let cpu_pct = if delta_total_cpu > 0 {
                self.prev_proc_ticks
                    .get(&pid)
                    .map(|&prev| {
                        let d_proc = ticks.saturating_sub(prev);
                        ((d_proc as f64 / delta_total_cpu as f64) * 100.0).clamp(0.0, 100.0) as f32
                    })
                    .unwrap_or(0.0)
            } else {
                0.0
            };

            let rss_bytes = rss_pages.saturating_mul(self.page_size_bytes);
            let mem_pct = if ram_total_bytes > 0 {
                ((rss_bytes as f64 / ram_total_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32
            } else {
                0.0
            };

            entries.push(ProcessEntry { pid, name, cpu_pct, mem_pct, rss_bytes });
        }

        self.prev_proc_ticks = next_ticks;

        match self.process_sort {
            ProcessSort::Cpu => entries.sort_by(|a, b| {
                b.cpu_pct
                    .total_cmp(&a.cpu_pct)
                    .then_with(|| b.mem_pct.total_cmp(&a.mem_pct))
                    .then_with(|| a.pid.cmp(&b.pid))
            }),
            ProcessSort::Memory => entries.sort_by(|a, b| {
                b.mem_pct
                    .total_cmp(&a.mem_pct)
                    .then_with(|| b.cpu_pct.total_cmp(&a.cpu_pct))
                    .then_with(|| a.pid.cmp(&b.pid))
            }),
        }

        entries.truncate(6);
        entries
    }
}

fn push_history(history: &mut Vec<f32>, value: f32) {
    history.push(value);
    if history.len() > HISTORY_LEN {
        let excess = history.len() - HISTORY_LEN;
        history.drain(0..excess);
    }
}

fn sorted_dir_entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    paths.sort();
    paths
}

fn read_millideg_c(path: &Path) -> Option<f32> {
    let raw = fs::read_to_string(path).ok()?;
    let milli = raw.trim().parse::<f32>().ok()?;
    if milli.is_finite() {
        Some(milli / 1000.0)
    } else {
        None
    }
}

fn read_cpu_temp() -> Option<f32> {
    let hwmon_dirs = sorted_dir_entries(Path::new("/sys/class/hwmon"));
    for preferred in PREFERRED_HWMON_NAMES {
        for dir in &hwmon_dirs {
            let Ok(name) = fs::read_to_string(dir.join("name")) else {
                continue;
            };
            if name.trim() == *preferred {
                if let Some(temp) = read_millideg_c(&dir.join("temp1_input")) {
                    return Some(temp);
                }
            }
        }
    }

    for dir in sorted_dir_entries(Path::new("/sys/class/thermal")) {
        let Some(fname) = dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.starts_with("thermal_zone") {
            continue;
        }
        if let Some(temp) = read_millideg_c(&dir.join("temp")) {
            return Some(temp);
        }
    }

    None
}

fn read_device_tree_model() -> Option<String> {
    let raw = fs::read_to_string("/proc/device-tree/model").ok()?;
    let trimmed = raw.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn clean_cpu_model(raw: &str) -> String {
    let without_marks = raw
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace())
        .replace("(R)", "")
        .replace("(r)", "")
        .replace("(TM)", "")
        .replace("(tm)", "");
    let cleaned: Vec<&str> = without_marks
        .split_whitespace()
        .filter(|&tok| tok != "CPU")
        .collect();
    if cleaned.is_empty() {
        "CPU".to_string()
    } else {
        cleaned.join(" ")
    }
}

fn detect_cpu_model() -> String {
    if let Some(model) = read_device_tree_model() {
        return clean_cpu_model(&model);
    }
    if let Ok(cpuinfo) = fs::read_to_string("/proc/cpuinfo") {
        for line in cpuinfo.lines() {
            let Some((key, val)) = line.split_once(':') else {
                continue;
            };
            if key.trim() == "model name" {
                let cleaned = clean_cpu_model(val);
                if cleaned != "CPU" {
                    return cleaned;
                }
            }
        }
    }
    "CPU".to_string()
}

fn detect_apple_gpu_name_from_model(model: &str) -> Option<String> {
    let trimmed = model.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if trimmed.is_empty() || !trimmed.to_ascii_lowercase().contains("apple") {
        return None;
    }
    if trimmed.ends_with("GPU") {
        Some(trimmed.to_string())
    } else {
        Some(format!("{trimmed} GPU"))
    }
}

fn read_gpu_metrics() -> Option<GpuMetrics> {
    let apple_name = read_device_tree_model().and_then(|m| detect_apple_gpu_name_from_model(&m));
    let mut fallback_driver: Option<String> = None;

    for card_dir in sorted_dir_entries(Path::new("/sys/class/drm")) {
        let Some(card_name) = card_dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !card_name.starts_with("card") || card_name.contains('-') {
            continue;
        }
        let dev_dir = card_dir.join("device");
        if !dev_dir.exists() {
            continue;
        }

        let busy_pct = fs::read_to_string(dev_dir.join("gpu_busy_percent"))
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .map(|v| v.clamp(0.0, 100.0));
        let vram_used_mb = fs::read_to_string(dev_dir.join("mem_info_vram_used"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|b| b / MIB_BYTES);
        let vram_total_mb = fs::read_to_string(dev_dir.join("mem_info_vram_total"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|b| b / MIB_BYTES);

        let mut temp_c = None;
        let mut hwmon_name = None;
        for hwmon in sorted_dir_entries(&dev_dir.join("hwmon")) {
            if hwmon_name.is_none() {
                hwmon_name = fs::read_to_string(hwmon.join("name"))
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
            }
            if temp_c.is_none() {
                temp_c = read_millideg_c(&hwmon.join("temp1_input"));
            }
        }

        let driver = read_uevent_driver(&dev_dir.join("uevent"));

        if busy_pct.is_none()
            && vram_used_mb.is_none()
            && vram_total_mb.is_none()
            && temp_c.is_none()
        {
            if fallback_driver.is_none() {
                fallback_driver = hwmon_name.or(driver);
            }
            continue;
        }

        let name = hwmon_name
            .or(driver)
            .unwrap_or_else(|| card_name.to_string());

        return Some(GpuMetrics { name, busy_pct, temp_c, vram_used_mb, vram_total_mb });
    }

    let fallback_name = match (fallback_driver.as_deref(), apple_name) {
        (Some(drv), Some(apple))
            if drv.eq_ignore_ascii_case("asahi") || drv.eq_ignore_ascii_case("apple") =>
        {
            Some(apple)
        }
        (Some(_), _) => fallback_driver,
        (None, Some(apple)) => Some(apple),
        (None, None) => None,
    };

    fallback_name.map(|name| GpuMetrics {
        name,
        busy_pct: None,
        temp_c: None,
        vram_used_mb: None,
        vram_total_mb: None,
    })
}

fn read_uevent_driver(path: &Path) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    for line in content.lines() {
        if let Some(driver) = line.strip_prefix("DRIVER=") {
            let trimmed = driver.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Deduplicate mount entries sharing the same `(fs_id, total_blocks)` key, preserving first occurrence.
pub fn dedup_mounts(raw: Vec<(u64, u64, MountMetrics)>) -> Vec<MountMetrics> {
    let mut seen = HashSet::new();
    let mut mounts = Vec::with_capacity(raw.len());
    for (fs_id, total_blocks, mount) in raw {
        if seen.insert((fs_id, total_blocks)) {
            mounts.push(mount);
        }
    }
    mounts
}

fn read_mounts() -> Vec<MountMetrics> {
    let mut raw = Vec::new();

    for path in ["/", "/home"] {
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        let Ok(c_path) = CString::new(path) else {
            continue;
        };
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
        if rc != 0 {
            continue;
        }
        let fs_id = if st.f_fsid != 0 { st.f_fsid as u64 } else { meta.dev() };
        let bsize = if st.f_frsize > 0 { st.f_frsize } else { st.f_bsize } as u64;
        let total_blocks = st.f_blocks as u64;
        let total_bytes = total_blocks.saturating_mul(bsize);
        let used_bytes = total_blocks
            .saturating_sub(st.f_bfree as u64)
            .saturating_mul(bsize);
        raw.push((
            fs_id,
            total_blocks,
            MountMetrics {
                mount_point: path.to_string(),
                used_gb: (used_bytes as f64 / GIB_BYTES) as f32,
                total_gb: (total_bytes as f64 / GIB_BYTES) as f32,
            },
        ));
    }

    dedup_mounts(raw)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn telemetry_parses_proc_stat_meminfo_net_dev_and_pid_stat_with_parens() {
        let stat_sample_1 = "\
cpu  100 0 50 800 50 0 0 0 0 0
cpu0 50 0 25 400 25 0 0 0 0 0
cpu1 50 0 25 400 25 0 0 0 0 0
intr 12345
";
        let stat_sample_2 = "\
cpu  200 0 100 950 50 0 0 0 0 0
cpu0 110 0 40 450 25 0 0 0 0 0
cpu1 90 0 60 500 25 0 0 0 0 0
";
        let (agg1, cores1) = parse_proc_stat_totals(stat_sample_1).expect("stat1");
        let (agg2, cores2) = parse_proc_stat_totals(stat_sample_2).expect("stat2");
        assert_eq!(agg1, CpuTicks { total: 1000, idle: 850 });
        assert_eq!(cores1.len(), 2);
        // Delta total = 300, delta idle = 150 -> 50% busy
        assert!((agg2.usage_pct_since(agg1) - 50.0).abs() < 0.01);
        // cpu0: total 500 -> 625 (+125), idle 425 -> 475 (+50) -> 75/125 = 60%
        assert!((cores2[0].usage_pct_since(cores1[0]) - 60.0).abs() < 0.01);
        assert_eq!(agg1.usage_pct_since(agg1), 0.0);

        let meminfo = "\
MemTotal:       16777216 kB
MemFree:         2097152 kB
MemAvailable:    8388608 kB
Buffers:          524288 kB
Cached:          1048576 kB
SwapTotal:       4194304 kB
SwapFree:        3145728 kB
";
        let (used_gb, total_gb, ram_pct, swap_pct) = parse_proc_meminfo(meminfo);
        assert!((total_gb - 16.0).abs() < 0.01);
        assert!((used_gb - 8.0).abs() < 0.01);
        assert!((ram_pct - 50.0).abs() < 0.01);
        assert!((swap_pct - 25.0).abs() < 0.01);

        // Fallback without MemAvailable and zero SwapTotal
        let meminfo_fallback = "\
MemTotal:       10485760 kB
MemFree:         1048576 kB
Buffers:         1048576 kB
Cached:          3145728 kB
SwapTotal:             0 kB
SwapFree:              0 kB
";
        let (used_fb, total_fb, ram_fb, swap_fb) = parse_proc_meminfo(meminfo_fallback);
        assert!((total_fb - 10.0).abs() < 0.01);
        assert!((used_fb - 5.0).abs() < 0.01);
        assert!((ram_fb - 50.0).abs() < 0.01);
        assert_eq!(swap_fb, 0.0);

        let net_dev = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 9999999     100    0    0    0     0          0         0  9999999     100    0    0    0     0       0          0
  eth0: 1000         10    0    0    0     0          0         0     2000        20    0    0    0     0       0          0
 wlan0: 3000         30    0    0    0     0          0         0     4000        40    0    0    0     0       0          0
";
        assert_eq!(parse_proc_net_dev(net_dev), (4000, 6000));

        // comm with spaces and nested parentheses
        let pid_stat = "4210 (Web Content (foo)) S 100 4210 4210 0 -1 4194304 10 0 0 0 120 80 0 0 20 0 4 0 1000 500000 256 18446744073709551615";
        let (comm, ticks, rss) = parse_proc_pid_stat(pid_stat).expect("pid stat");
        assert_eq!(comm, "Web Content (foo)");
        assert_eq!(ticks, 200);
        assert_eq!(rss, 256);

        assert_eq!(parse_proc_loadavg("0.42 0.38 0.31 1/1234 56789\n"), [0.42, 0.38, 0.31]);
        assert_eq!(parse_proc_uptime("22445.67 178900.12\n"), 22445);
    }

    #[test]
    fn telemetry_formats_rates_and_uptime() {
        assert_eq!(format_rate_bps(0), "0 B/s");
        assert_eq!(format_rate_bps(512), "512 B/s");
        assert_eq!(format_rate_bps(1024), "1.0 KB/s");
        assert_eq!(format_rate_bps(1536), "1.5 KB/s");
        assert_eq!(format_rate_bps(2 * 1024 * 1024), "2.0 MB/s");

        assert_eq!(format_uptime(0), "0m");
        assert_eq!(format_uptime(350), "5m");
        assert_eq!(format_uptime(6 * 3600 + 14 * 60), "6h 14m");
        assert_eq!(format_uptime(86_400 + 2 * 3600 + 3 * 60), "1d 2h 3m");
    }

    #[test]
    fn telemetry_history_caps_at_60_samples_and_respects_full_mode() {
        let mut collector = TelemetryCollector::new();
        assert_eq!(collector.process_sort(), ProcessSort::Cpu);
        collector.set_process_sort(ProcessSort::Memory);
        assert_eq!(collector.process_sort(), ProcessSort::Memory);

        let base = Instant::now();
        for i in 0..75u64 {
            collector.sample(base + Duration::from_secs(i));
        }

        let snap = collector.snapshot();
        assert_eq!(snap.cpu_history.len(), HISTORY_LEN);
        assert_eq!(snap.ram_history.len(), HISTORY_LEN);
        assert!(snap.per_core_pct.is_empty());
        assert!(snap.top_processes.is_empty());
        assert!(snap.mounts.is_empty());
        assert!(snap.gpu.is_none());
        assert_eq!(snap.load_avg, [0.0; 3]);
        assert_eq!(snap.uptime_secs, 0);

        collector.set_full_mode(true);
        collector.sample(base + Duration::from_secs(76));
        let full_snap = collector.snapshot();
        assert!(!full_snap.per_core_pct.is_empty());
        assert!(!full_snap.mounts.is_empty());

        collector.set_full_mode(false);
        let cleared = collector.snapshot();
        assert!(cleared.per_core_pct.is_empty());
        assert!(cleared.top_processes.is_empty());
        assert!(cleared.mounts.is_empty());
        assert!(cleared.gpu.is_none());
        assert_eq!(cleared.uptime_secs, 0);
    }

    #[test]
    fn telemetry_formats_mb_gb_and_dedups_identical_mounts() {
        assert_eq!(format_bytes_mb_gb(0), "0 MB");
        assert_eq!(format_bytes_mb_gb(1024), "1 MB");
        assert_eq!(format_bytes_mb_gb(512 * 1024), "1 MB");
        assert_eq!(format_bytes_mb_gb(256 * MIB_BYTES), "256 MB");
        assert_eq!(format_bytes_mb_gb(1023 * MIB_BYTES), "1023 MB");
        assert_eq!(format_bytes_mb_gb(1024 * MIB_BYTES), "1.0 GB");
        assert_eq!(format_bytes_mb_gb(2560 * MIB_BYTES), "2.5 GB");

        let root = MountMetrics { mount_point: "/".to_string(), used_gb: 42.0, total_gb: 256.0 };
        let home_btrfs = MountMetrics {
            mount_point: "/home".to_string(),
            used_gb: 42.0,
            total_gb: 256.0,
        };
        let deduped =
            dedup_mounts(vec![(0xABCD, 1_000_000, root.clone()), (0xABCD, 1_000_000, home_btrfs)]);
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].mount_point, "/");

        let home_separate = MountMetrics {
            mount_point: "/home".to_string(),
            used_gb: 100.0,
            total_gb: 512.0,
        };
        let kept = dedup_mounts(vec![(11, 1_000_000, root), (22, 1_000_000, home_separate)]);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].mount_point, "/");
        assert_eq!(kept[1].mount_point, "/home");

        assert_eq!(
            clean_cpu_model("Intel(R) Core(TM) i7-12700K CPU @ 3.60GHz"),
            "Intel Core i7-12700K @ 3.60GHz"
        );
        assert_eq!(clean_cpu_model("Apple M4\0"), "Apple M4");
        assert_eq!(
            detect_apple_gpu_name_from_model("Apple M4\0"),
            Some("Apple M4 GPU".to_string())
        );
        assert_eq!(detect_apple_gpu_name_from_model("AMD Ryzen 9"), None);
    }
}
