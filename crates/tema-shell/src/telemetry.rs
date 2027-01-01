use std::{
    collections::{hash_map::Entry, HashMap, HashSet},
    ffi::{CStr, CString},
    fmt::Write as _,
    fs,
    io::Read as _,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Default)]
pub enum ProcessSort {
    #[default]
    Cpu,
    Memory,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PsiMetrics {
    pub cpu_some_avg10: Option<f32>,
    pub mem_some_avg10: Option<f32>,
    pub mem_full_avg10: Option<f32>,
    pub io_some_avg10: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BasicSampleMask {
    pub cpu: bool,
    pub memory: bool,
    pub temp: bool,
    pub net: bool,
    pub psi: bool,
    pub hw_throttle: bool,
}

impl BasicSampleMask {
    pub const ALL: Self = Self {
        cpu: true,
        memory: true,
        temp: true,
        net: true,
        psi: true,
        hw_throttle: true,
    };
}

impl Default for BasicSampleMask {
    fn default() -> Self {
        Self::ALL
    }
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

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiskDeviceMetrics {
    pub name: String,
    pub read_bps: u64,
    pub write_bps: u64,
    pub read_history: Vec<f32>,  // MiB/s, capped at HISTORY_LEN
    pub write_history: Vec<f32>, // MiB/s, capped at HISTORY_LEN
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NetIfaceMetrics {
    pub name: String,
    pub is_loopback: bool,
    pub rx_bps: u64,
    pub tx_bps: u64,
    pub rx_history: Vec<f32>, // bytes/s, capped at HISTORY_LEN
    pub tx_history: Vec<f32>, // bytes/s, capped at HISTORY_LEN
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CpuPctMode {
    #[default]
    Solaris, // 0..=100% of total machine CPU
    Irix, // 0..=(100% * num_cores)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MonitorProcessEntry {
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    pub user: String,
    pub state: char,
    pub starttime: u64,
    pub name: String,
    pub cpu_pct: f32,
    pub mem_pct: f32,
    pub rss_bytes: u64,
    pub disk_read_bps: Option<u64>,
    pub disk_write_bps: Option<u64>,
    pub depth: u16, // 0 for flat view or tree roots
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MonitorMountMetrics {
    pub device: String,
    pub mount_point: String,
    pub fs_type: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub avail_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedPidStat {
    pub comm: String,
    pub state: char,
    pub ppid: u32,
    pub ticks: u64,
    pub starttime: u64,
    pub rss_pages: u64,
}

#[derive(Clone, Debug, Default)]
pub struct TelemetrySnapshot {
    pub cpu_model: String,
    pub cpu_pct: f32,
    pub ram_pct: f32,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub ram_cache_gb: f32,
    pub swap_pct: f32,
    pub temp_c: Option<f32>,
    pub psi: PsiMetrics,
    pub temp_crit_c: Option<f32>,
    pub hw_thermal_throttling: bool,
    pub net_rx_bps: u64,
    pub net_tx_bps: u64,
    pub net_iface: String,
    pub cpu_history: Vec<f32>,
    pub ram_history: Vec<f32>,
    pub net_history: Vec<f32>,
    // Full-tier fields (populated only when full_mode = true):
    pub cpu_freq_ghz: Option<f32>,
    pub zram_used_gb: f32,
    pub zram_total_gb: f32,
    pub disk_read_mb_s: f32,
    pub disk_write_mb_s: f32,
    pub per_core_pct: Vec<f32>,
    pub load_avg: [f32; 3],
    pub uptime_secs: u64,
    pub gpu: Option<GpuMetrics>,
    pub gpu_history: Vec<f32>,
    pub mounts: Vec<MountMetrics>,
    pub top_processes: Vec<ProcessEntry>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessDetails {
    pub pid: u32,
    pub cmdline: String,
    pub cgroup: String,
    pub open_fds: Option<u32>,
    pub rss_bytes: u64,
    pub pss_bytes: Option<u64>,
    pub shared_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct MonitorSnapshot {
    pub base: TelemetrySnapshot,
    pub per_core_history: Vec<Vec<f32>>,
    pub ram_cache_history: Vec<f32>,
    pub swap_history: Vec<f32>,
    pub disk_devices: Vec<DiskDeviceMetrics>,
    pub net_ifaces: Vec<NetIfaceMetrics>,
    pub processes: Vec<MonitorProcessEntry>,
    pub mounts: Vec<MonitorMountMetrics>,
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
    let (used_gib, total_gib, _cache_gib, ram_pct, swap_pct, _) = parse_proc_meminfo_raw(content);
    (used_gib, total_gib, ram_pct, swap_pct)
}

fn parse_proc_meminfo_raw(content: &str) -> (f32, f32, f32, f32, f32, u64) {
    let mut mem_total = 0u64;
    let mut mem_free = 0u64;
    let mut mem_available: Option<u64> = None;
    let mut buffers = 0u64;
    let mut cached = 0u64;
    let mut sreclaimable = 0u64;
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
            "SReclaimable" => sreclaimable = val,
            "SwapTotal" => swap_total = val,
            "SwapFree" => swap_free = val,
            _ => {}
        }
    }

    let avail = mem_available
        .unwrap_or_else(|| mem_free.saturating_add(buffers).saturating_add(cached))
        .min(mem_total);
    let used_kib = mem_total.saturating_sub(avail);
    let cache_kib = cached.saturating_add(buffers).saturating_add(sreclaimable);
    let used_gib = (used_kib as f64 / GIB_KIB) as f32;
    let total_gib = (mem_total as f64 / GIB_KIB) as f32;
    let cache_gib = (cache_kib as f64 / GIB_KIB) as f32;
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

    (used_gib, total_gib, cache_gib, ram_pct, swap_pct, mem_total)
}

/// Parse `/proc/net/dev` returning `(iface, rx_bytes, tx_bytes)` for every interface including `"lo"`.
pub fn parse_proc_net_dev_all(content: &str) -> Vec<(String, u64, u64)> {
    let mut ifaces = Vec::new();
    for line in content.lines() {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface.trim();
        if iface.is_empty() {
            continue;
        }
        let mut cols = rest.split_whitespace();
        let Some(rx) = cols.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let Some(tx) = cols.nth(7).and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        ifaces.push((iface.to_string(), rx, tx));
    }
    ifaces
}

fn summarize_net_dev_ifaces(ifaces: &[(String, u64, u64)]) -> (u64, u64, String) {
    let mut rx_total = 0u64;
    let mut tx_total = 0u64;
    let mut first_iface: Option<String> = None;
    let mut best_iface: Option<(u64, String)> = None;

    for (iface, rx, tx) in ifaces {
        if iface == "lo" {
            continue;
        }
        if first_iface.is_none() {
            first_iface = Some(iface.clone());
        }
        let total = rx.saturating_add(*tx);
        if total > 0 && best_iface.as_ref().is_none_or(|(best, _)| total > *best) {
            best_iface = Some((total, iface.clone()));
        }
        rx_total = rx_total.saturating_add(*rx);
        tx_total = tx_total.saturating_add(*tx);
    }

    let primary = best_iface
        .map(|(_, name)| name)
        .or(first_iface)
        .unwrap_or_default();
    (rx_total, tx_total, primary)
}

/// Parse `/proc/net/dev` summing RX and TX byte counters across all non-loopback interfaces.
pub fn parse_proc_net_dev(content: &str) -> (u64, u64) {
    let (rx_total, tx_total, _) = parse_proc_net_dev_with_iface(content);
    (rx_total, tx_total)
}

/// Parse `/proc/net/dev` returning `(rx_total, tx_total, primary_iface)`.
pub fn parse_proc_net_dev_with_iface(content: &str) -> (u64, u64, String) {
    let ifaces = parse_proc_net_dev_all(content);
    summarize_net_dev_ifaces(&ifaces)
}

/// Parse `/proc/<pid>/stat` into full process stat fields.
pub fn parse_proc_pid_stat_full(content: &str) -> Option<ParsedPidStat> {
    let open = content.find('(')?;
    let close = content.rfind(')')?;
    if open >= close {
        return None;
    }
    let comm = content[open + 1..close].to_string();
    let after = content.get(close + 1..)?;
    let mut iter = after.split_whitespace();
    let state = iter.next()?.chars().next()?;
    let ppid = iter.next()?.parse::<u32>().ok()?;
    let utime = iter.nth(9)?.parse::<u64>().ok()?;
    let stime = iter.next()?.parse::<u64>().ok()?;
    let starttime = iter.nth(6)?.parse::<u64>().ok()?;
    let rss_pages = iter.nth(1)?.parse::<u64>().ok()?;
    Some(ParsedPidStat {
        comm,
        state,
        ppid,
        ticks: utime.saturating_add(stime),
        starttime,
        rss_pages,
    })
}

/// Parse `/proc/<pid>/stat` returning `(comm, utime + stime, rss_pages)`.
pub fn parse_proc_pid_stat(content: &str) -> Option<(String, u64, u64)> {
    let parsed = parse_proc_pid_stat_full(content)?;
    Some((parsed.comm, parsed.ticks, parsed.rss_pages))
}

/// Parse `/proc/<pid>/io` returning `(read_bytes, write_bytes)`.
pub fn parse_proc_pid_io(content: &str) -> Option<(u64, u64)> {
    let mut read_bytes: Option<u64> = None;
    let mut write_bytes: Option<u64> = None;
    for line in content.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "read_bytes" => read_bytes = val.trim().parse::<u64>().ok(),
            "write_bytes" => write_bytes = val.trim().parse::<u64>().ok(),
            _ => {}
        }
    }
    Some((read_bytes?, write_bytes?))
}

/// Parse NUL-separated `/proc/<pid>/cmdline` bytes into a trimmed space-joined string.
pub fn parse_proc_cmdline(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_end_matches(['\0', ' '])
        .replace('\0', " ")
}

/// Parse `/proc/<pid>/smaps_rollup` returning `(rss_bytes, pss_bytes, shared_bytes)`.
pub fn parse_proc_smaps_rollup(content: &str) -> (u64, Option<u64>, Option<u64>) {
    let mut rss_kib: Option<u64> = None;
    let mut pss_kib: Option<u64> = None;
    let mut shared_clean_kib: Option<u64> = None;
    let mut shared_dirty_kib: Option<u64> = None;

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
            "Rss" => rss_kib = Some(val),
            "Pss" => pss_kib = Some(val),
            "Shared_Clean" => shared_clean_kib = Some(val),
            "Shared_Dirty" => shared_dirty_kib = Some(val),
            _ => {}
        }
    }

    let rss_bytes = rss_kib.unwrap_or(0).saturating_mul(1024);
    let pss_bytes = pss_kib.map(|v| v.saturating_mul(1024));
    let shared_bytes = if shared_clean_kib.is_some() || shared_dirty_kib.is_some() {
        Some(
            shared_clean_kib
                .unwrap_or(0)
                .saturating_add(shared_dirty_kib.unwrap_or(0))
                .saturating_mul(1024),
        )
    } else {
        None
    };

    (rss_bytes, pss_bytes, shared_bytes)
}

/// Order process entries into a DFS-flattened parent->children hierarchy.
pub fn build_process_tree(entries: &[MonitorProcessEntry]) -> Vec<MonitorProcessEntry> {
    if entries.is_empty() {
        return Vec::new();
    }

    let present_pids: HashSet<u32> = entries.iter().map(|e| e.pid).collect();
    let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        children.entry(entry.ppid).or_default().push(idx);
    }

    let mut out = Vec::with_capacity(entries.len());
    let mut visited = HashSet::with_capacity(entries.len());
    let mut stack: Vec<(usize, u16)> = Vec::new();

    let push_dfs = |start_idx: usize,
                    visited: &mut HashSet<u32>,
                    stack: &mut Vec<(usize, u16)>,
                    out: &mut Vec<MonitorProcessEntry>| {
        stack.push((start_idx, 0));
        while let Some((idx, depth)) = stack.pop() {
            let entry = &entries[idx];
            if !visited.insert(entry.pid) {
                continue;
            }
            let mut node = entry.clone();
            node.depth = depth;
            out.push(node);

            if let Some(kids) = children.get(&entry.pid) {
                let next_depth = depth.saturating_add(1);
                for &kid_idx in kids.iter().rev() {
                    if !visited.contains(&entries[kid_idx].pid) {
                        stack.push((kid_idx, next_depth));
                    }
                }
            }
        }
    };

    for (idx, entry) in entries.iter().enumerate() {
        if entry.ppid == 0 || !present_pids.contains(&entry.ppid) {
            push_dfs(idx, &mut visited, &mut stack, &mut out);
        }
    }

    for (idx, entry) in entries.iter().enumerate() {
        if !visited.contains(&entry.pid) {
            push_dfs(idx, &mut visited, &mut stack, &mut out);
        }
    }

    out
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

/// Format a byte/s rate as a fixed 6-character ASCII string (`B/s`, `K/s`, `M/s`, or `G/s`).
pub fn format_rate_bps_fixed(bps: u64) -> String {
    if bps < 1000 {
        format!("{bps:>3}B/s")
    } else if bps < 9_950 {
        format!("{:.1}K/s", (bps as f64 / 1000.0).min(9.9))
    } else if bps < 999_500 {
        format!("{:>3}K/s", ((bps + 500) / 1000).min(999))
    } else if bps < 9_950_000 {
        format!("{:.1}M/s", (bps as f64 / 1_000_000.0).min(9.9))
    } else if bps < 999_500_000 {
        format!("{:>3}M/s", ((bps + 500_000) / 1_000_000).min(999))
    } else {
        format!("{:.1}G/s", (bps as f64 / 1_000_000_000.0).min(9.9))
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

#[derive(Clone, Debug, Default)]
struct ProcessSlot {
    generation: u64,
    ticks: u64,
    starttime: u64,
    disk_read_bytes: Option<u64>,
    disk_write_bytes: Option<u64>,
}

fn read_file_into(path: impl AsRef<Path>, buf: &mut String) -> bool {
    buf.clear();
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    file.read_to_string(buf).is_ok()
}

fn read_file_into_with_uid(path: &str, buf: &mut String) -> Option<u32> {
    buf.clear();
    let mut file = fs::File::open(path).ok()?;
    let uid = file.metadata().ok()?.uid();
    file.read_to_string(buf).ok()?;
    Some(uid)
}

fn lookup_username(uid: u32) -> String {
    let init_len = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut buf_len = if init_len > 0 { init_len as usize } else { 1024 };
    let mut buf = vec![0u8; buf_len];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();

    loop {
        let rc = unsafe {
            libc::getpwuid_r(
                uid as libc::uid_t,
                &mut pwd,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf_len < 65_536 {
            buf_len *= 2;
            buf.resize(buf_len, 0);
            continue;
        }
        if rc == 0 && !result.is_null() && !pwd.pw_name.is_null() {
            let name = unsafe { CStr::from_ptr(pwd.pw_name) }
                .to_string_lossy()
                .into_owned();
            if !name.is_empty() {
                return name;
            }
        }
        return uid.to_string();
    }
}

fn sample_process_io_rates(
    slot: &mut ProcessSlot,
    pid: u32,
    prev_io: Option<(u64, u64)>,
    proc_dt: f64,
    path_buf: &mut String,
    read_buf: &mut String,
) -> (Option<u64>, Option<u64>) {
    path_buf.clear();
    let _ = write!(path_buf, "/proc/{pid}/io");
    if read_file_into(path_buf, read_buf) {
        if let Some((r_bytes, w_bytes)) = parse_proc_pid_io(read_buf) {
            slot.disk_read_bytes = Some(r_bytes);
            slot.disk_write_bytes = Some(w_bytes);
            if let (Some((prev_r, prev_w)), true) = (prev_io, proc_dt > 0.0) {
                return (
                    Some(((r_bytes.saturating_sub(prev_r) as f64) / proc_dt).round() as u64),
                    Some(((w_bytes.saturating_sub(prev_w) as f64) / proc_dt).round() as u64),
                );
            }
            return (None, None);
        }
    }
    slot.disk_read_bytes = None;
    slot.disk_write_bytes = None;
    (None, None)
}

fn compute_process_cpu_pct(
    d_proc: u64,
    delta_total_cpu: u64,
    mode: CpuPctMode,
    num_cores: usize,
) -> f32 {
    if delta_total_cpu == 0 {
        return 0.0;
    }
    let ratio = d_proc as f64 / delta_total_cpu as f64;
    match mode {
        CpuPctMode::Solaris => (ratio * 100.0).clamp(0.0, 100.0) as f32,
        CpuPctMode::Irix => {
            let cores = num_cores.max(1) as f64;
            (ratio * 100.0 * cores).clamp(0.0, 100.0 * cores) as f32
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedThermalPaths {
    temp_path: PathBuf,
    crit_path: Option<PathBuf>,
    crit_fallback_path: Option<PathBuf>,
}

/// Two-tier native `/proc` & `/sys` telemetry collector.
pub struct TelemetryCollector {
    full_mode: bool,
    monitor_mode: bool,
    process_sort: ProcessSort,
    cpu_pct_mode: CpuPctMode,
    sample_process_io: bool,
    page_size_bytes: u64,
    prev_cpu_agg: Option<CpuTicks>,
    prev_per_core: Vec<CpuTicks>,
    prev_net: Option<(Instant, u64, u64)>,
    prev_disk: Option<(Instant, u64, u64)>,
    prev_proc_time: Option<Instant>,
    prev_hw_throttle_count: Option<u64>,
    prev_proc_cpu_total: Option<u64>,
    last_mem_total_kib: u64,
    last_top_cpu: Option<ProcessEntry>,
    last_top_mem: Option<ProcessEntry>,
    last_top_proc_time: Option<Instant>,
    per_core_history: Vec<Vec<f32>>,
    ram_cache_history: Vec<f32>,
    swap_history: Vec<f32>,
    prev_disk_devs: HashMap<String, (u64, u64)>,
    disk_devices: Vec<DiskDeviceMetrics>,
    prev_net_ifaces: HashMap<String, (u64, u64)>,
    net_ifaces: Vec<NetIfaceMetrics>,
    uid_cache: HashMap<u32, String>,
    monitor_processes: Vec<MonitorProcessEntry>,
    monitor_mounts: Vec<MonitorMountMetrics>,
    proc_buf: String,
    proc_path_buf: String,
    proc_slots: HashMap<u32, ProcessSlot>,
    proc_generation: u64,
    thermal_cache: Option<Option<CachedThermalPaths>>,
    throttle_cache: Option<Vec<PathBuf>>,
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
            monitor_mode: false,
            process_sort: ProcessSort::default(),
            cpu_pct_mode: CpuPctMode::default(),
            sample_process_io: false,
            page_size_bytes: page_size,
            prev_cpu_agg: None,
            prev_per_core: Vec::new(),
            prev_net: None,
            prev_disk: None,
            prev_proc_time: None,
            prev_hw_throttle_count: None,
            prev_proc_cpu_total: None,
            last_mem_total_kib: 0,
            last_top_cpu: None,
            last_top_mem: None,
            last_top_proc_time: None,
            per_core_history: Vec::new(),
            ram_cache_history: Vec::with_capacity(HISTORY_LEN),
            swap_history: Vec::with_capacity(HISTORY_LEN),
            prev_disk_devs: HashMap::new(),
            disk_devices: Vec::new(),
            prev_net_ifaces: HashMap::new(),
            net_ifaces: Vec::new(),
            uid_cache: HashMap::new(),
            monitor_processes: Vec::new(),
            monitor_mounts: Vec::new(),
            proc_buf: String::new(),
            proc_path_buf: String::new(),
            proc_slots: HashMap::new(),
            proc_generation: 0,
            thermal_cache: None,
            throttle_cache: None,
            snapshot,
        }
    }

    fn clear_full_tier(&mut self) {
        self.prev_per_core.clear();
        self.prev_disk = None;
        self.prev_proc_time = None;
        self.prev_proc_cpu_total = None;
        self.last_top_cpu = None;
        self.last_top_mem = None;
        self.last_top_proc_time = None;
        self.proc_slots.clear();
        self.snapshot.cpu_freq_ghz = None;
        self.snapshot.zram_used_gb = 0.0;
        self.snapshot.zram_total_gb = 0.0;
        self.snapshot.disk_read_mb_s = 0.0;
        self.snapshot.disk_write_mb_s = 0.0;
        self.snapshot.per_core_pct.clear();
        self.snapshot.load_avg = [0.0; 3];
        self.snapshot.uptime_secs = 0;
        self.snapshot.gpu = None;
        self.snapshot.gpu_history.clear();
        self.snapshot.mounts.clear();
        self.snapshot.top_processes.clear();
    }

    pub fn set_full_mode(&mut self, full: bool) {
        self.full_mode = full;
        if !full && !self.monitor_mode {
            self.clear_full_tier();
        }
    }

    pub fn set_monitor_mode(&mut self, enabled: bool) {
        self.monitor_mode = enabled;
        if !enabled {
            self.per_core_history.clear();
            self.ram_cache_history.clear();
            self.swap_history.clear();
            self.prev_disk_devs.clear();
            self.disk_devices.clear();
            self.prev_net_ifaces.clear();
            self.net_ifaces.clear();
            self.monitor_processes.clear();
            self.monitor_mounts.clear();
            if !self.full_mode {
                self.clear_full_tier();
            }
        }
    }

    pub fn set_process_sort(&mut self, sort: ProcessSort) {
        self.process_sort = sort;
    }

    pub fn process_sort(&self) -> ProcessSort {
        self.process_sort
    }

    pub fn set_cpu_pct_mode(&mut self, mode: CpuPctMode) {
        self.cpu_pct_mode = mode;
    }

    pub fn set_sample_process_io(&mut self, enabled: bool) {
        self.sample_process_io = enabled;
    }

    pub fn snapshot(&self) -> &TelemetrySnapshot {
        &self.snapshot
    }

    pub fn monitor_snapshot(&self) -> MonitorSnapshot {
        MonitorSnapshot {
            base: self.snapshot.clone(),
            per_core_history: self.per_core_history.clone(),
            ram_cache_history: self.ram_cache_history.clone(),
            swap_history: self.swap_history.clone(),
            disk_devices: self.disk_devices.clone(),
            net_ifaces: self.net_ifaces.clone(),
            processes: self.monitor_processes.clone(),
            mounts: self.monitor_mounts.clone(),
        }
    }

    pub fn per_core_history(&self) -> &[Vec<f32>] {
        &self.per_core_history
    }

    pub fn disk_devices(&self) -> &[DiskDeviceMetrics] {
        &self.disk_devices
    }

    pub fn net_ifaces(&self) -> &[NetIfaceMetrics] {
        &self.net_ifaces
    }

    pub fn monitor_processes(&self) -> &[MonitorProcessEntry] {
        &self.monitor_processes
    }

    pub fn monitor_mounts(&self) -> &[MonitorMountMetrics] {
        &self.monitor_mounts
    }

    pub fn sample(&mut self, now: Instant) {
        self.sample_with_mask(now, BasicSampleMask::ALL);
    }

    pub fn sample_with_mask(&mut self, now: Instant, mask: BasicSampleMask) {
        let collect_full = self.full_mode || self.monitor_mode;
        let effective = if collect_full { BasicSampleMask::ALL } else { mask };
        let mut delta_total_cpu = 0u64;
        if effective.cpu && read_file_into("/proc/stat", &mut self.proc_buf) {
            if let Some((agg, per_core)) = parse_proc_stat_totals(&self.proc_buf) {
                self.snapshot.cpu_pct = self
                    .prev_cpu_agg
                    .map(|prev| agg.usage_pct_since(prev))
                    .unwrap_or(0.0);
                delta_total_cpu = self
                    .prev_cpu_agg
                    .map(|prev| agg.total.saturating_sub(prev.total))
                    .unwrap_or(0);
                self.prev_cpu_agg = Some(agg);

                if collect_full {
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
                    if self.monitor_mode {
                        self.per_core_history
                            .resize_with(self.snapshot.per_core_pct.len(), Vec::new);
                        for (hist, &pct) in self
                            .per_core_history
                            .iter_mut()
                            .zip(self.snapshot.per_core_pct.iter())
                        {
                            push_history(hist, pct);
                        }
                    }
                }
            }
        }

        let mut mem_total_kib = self.last_mem_total_kib;
        if effective.memory {
            mem_total_kib = 0;
            if read_file_into("/proc/meminfo", &mut self.proc_buf) {
                let (used_gib, total_gib, cache_gib, ram_pct, swap_pct, total_kib) =
                    parse_proc_meminfo_raw(&self.proc_buf);
                self.snapshot.ram_used_gb = used_gib;
                self.snapshot.ram_total_gb = total_gib;
                self.snapshot.ram_cache_gb = cache_gib;
                self.snapshot.ram_pct = ram_pct;
                self.snapshot.swap_pct = swap_pct;
                mem_total_kib = total_kib;
            }

            self.last_mem_total_kib = mem_total_kib;
        }

        if effective.temp {
            let (temp_c, temp_crit_c) = self.read_cpu_temp_and_crit_cached(
                Path::new("/sys/class/hwmon"),
                Path::new("/sys/class/thermal"),
            );
            self.snapshot.temp_c = temp_c;
            self.snapshot.temp_crit_c = temp_crit_c;
        }
        if effective.psi {
            self.snapshot.psi = read_psi_metrics_into(&mut self.proc_buf);
        } else {
            self.snapshot.psi = PsiMetrics::default();
        }
        if effective.hw_throttle {
            let hw_throttle_count =
                self.read_hw_throttle_count_cached(Path::new("/sys/devices/system/cpu"));
            self.snapshot.hw_thermal_throttling =
                hw_throttle_increased(self.prev_hw_throttle_count, hw_throttle_count);
            self.prev_hw_throttle_count = hw_throttle_count;
        } else {
            self.snapshot.hw_thermal_throttling = false;
        }

        if effective.net && read_file_into("/proc/net/dev", &mut self.proc_buf) {
            let net_dt = self
                .prev_net
                .map(|(prev_time, _, _)| now.saturating_duration_since(prev_time).as_secs_f64())
                .unwrap_or(0.0);
            let (rx, tx, iface, all_ifaces) = if self.monitor_mode {
                let ifaces = parse_proc_net_dev_all(&self.proc_buf);
                let (rx, tx, iface) = summarize_net_dev_ifaces(&ifaces);
                (rx, tx, iface, Some(ifaces))
            } else {
                let (rx, tx, iface) = parse_proc_net_dev_with_iface(&self.proc_buf);
                (rx, tx, iface, None)
            };
            self.snapshot.net_iface = iface;
            if let Some((_, prev_rx, prev_tx)) = self.prev_net {
                if net_dt > 0.0 {
                    self.snapshot.net_rx_bps =
                        ((rx.saturating_sub(prev_rx) as f64) / net_dt).round() as u64;
                    self.snapshot.net_tx_bps =
                        ((tx.saturating_sub(prev_tx) as f64) / net_dt).round() as u64;
                } else {
                    self.snapshot.net_rx_bps = 0;
                    self.snapshot.net_tx_bps = 0;
                }
            }
            self.prev_net = Some((now, rx, tx));
            if let Some(ifaces) = all_ifaces {
                self.update_net_ifaces(ifaces, net_dt);
            }
        }

        push_history(&mut self.snapshot.cpu_history, self.snapshot.cpu_pct);
        push_history(&mut self.snapshot.ram_history, self.snapshot.ram_pct);
        if self.monitor_mode {
            let cache_pct = if self.snapshot.ram_total_gb > 0.0 {
                (self.snapshot.ram_cache_gb / self.snapshot.ram_total_gb * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            push_history(&mut self.ram_cache_history, cache_pct);
            push_history(&mut self.swap_history, self.snapshot.swap_pct.clamp(0.0, 100.0));
        }
        let net_kbps = self
            .snapshot
            .net_rx_bps
            .saturating_add(self.snapshot.net_tx_bps) as f32
            / 1024.0;
        push_history(&mut self.snapshot.net_history, net_kbps);

        if collect_full {
            self.snapshot.cpu_freq_ghz = read_cpu_freq_ghz();
            let (zram_used_gb, zram_total_gb) = read_zram_stats();
            self.snapshot.zram_used_gb = zram_used_gb;
            self.snapshot.zram_total_gb = zram_total_gb;

            if read_file_into("/proc/diskstats", &mut self.proc_buf) {
                let disk_dt = self
                    .prev_disk
                    .map(|(prev_time, _, _)| now.saturating_duration_since(prev_time).as_secs_f64())
                    .unwrap_or(0.0);
                let (read_sectors, write_sectors, all_devices) = if self.monitor_mode {
                    let devices = parse_proc_diskstats_devices(&self.proc_buf);
                    let (r, w) = summarize_diskstats_devices(&devices);
                    (r, w, Some(devices))
                } else {
                    let (r, w) = parse_proc_diskstats(&self.proc_buf);
                    (r, w, None)
                };
                if let Some((_, prev_read, prev_write)) = self.prev_disk {
                    if disk_dt > 0.0 {
                        let read_bytes = read_sectors.saturating_sub(prev_read) as f64 * 512.0;
                        let write_bytes = write_sectors.saturating_sub(prev_write) as f64 * 512.0;
                        self.snapshot.disk_read_mb_s =
                            (read_bytes / disk_dt / MIB_BYTES as f64) as f32;
                        self.snapshot.disk_write_mb_s =
                            (write_bytes / disk_dt / MIB_BYTES as f64) as f32;
                    } else {
                        self.snapshot.disk_read_mb_s = 0.0;
                        self.snapshot.disk_write_mb_s = 0.0;
                    }
                }
                self.prev_disk = Some((now, read_sectors, write_sectors));
                if let Some(devices) = all_devices {
                    self.update_disk_devices(devices, disk_dt);
                }
            }

            if read_file_into("/proc/loadavg", &mut self.proc_buf) {
                self.snapshot.load_avg = parse_proc_loadavg(&self.proc_buf);
            }
            if read_file_into("/proc/uptime", &mut self.proc_buf) {
                self.snapshot.uptime_secs = parse_proc_uptime(&self.proc_buf);
            }
            self.snapshot.gpu = read_gpu_metrics();
            let gpu_busy = self
                .snapshot
                .gpu
                .as_ref()
                .and_then(|g| g.busy_pct)
                .unwrap_or(0.0);
            push_history(&mut self.snapshot.gpu_history, gpu_busy);
            self.snapshot.mounts = read_mounts();
            if self.monitor_mode {
                self.monitor_mounts = if read_file_into("/proc/self/mountinfo", &mut self.proc_buf)
                {
                    collect_monitor_mounts(&self.proc_buf)
                } else {
                    Vec::new()
                };
            }
            self.snapshot.top_processes =
                self.sample_top_processes(now, delta_total_cpu, mem_total_kib);
        }
    }

    fn update_disk_devices(&mut self, devices: Vec<(String, u64, u64)>, dt: f64) {
        self.disk_devices
            .retain(|m| devices.iter().any(|(name, _, _)| name == &m.name));
        self.prev_disk_devs
            .retain(|name, _| devices.iter().any(|(d, _, _)| d == name));

        for (name, r_sec, w_sec) in devices {
            let (read_bps, write_bps, read_mib_s, write_mib_s) = if dt > 0.0 {
                if let Some(&(prev_r, prev_w)) = self.prev_disk_devs.get(&name) {
                    let read_bytes = r_sec.saturating_sub(prev_r) as f64 * 512.0;
                    let write_bytes = w_sec.saturating_sub(prev_w) as f64 * 512.0;
                    (
                        (read_bytes / dt).round() as u64,
                        (write_bytes / dt).round() as u64,
                        (read_bytes / dt / MIB_BYTES as f64) as f32,
                        (write_bytes / dt / MIB_BYTES as f64) as f32,
                    )
                } else {
                    (0, 0, 0.0, 0.0)
                }
            } else {
                (0, 0, 0.0, 0.0)
            };
            self.prev_disk_devs.insert(name.clone(), (r_sec, w_sec));

            if let Some(existing) = self.disk_devices.iter_mut().find(|m| m.name == name) {
                existing.read_bps = read_bps;
                existing.write_bps = write_bps;
                push_history(&mut existing.read_history, read_mib_s);
                push_history(&mut existing.write_history, write_mib_s);
            } else {
                let mut entry = DiskDeviceMetrics {
                    name,
                    read_bps,
                    write_bps,
                    read_history: Vec::with_capacity(HISTORY_LEN),
                    write_history: Vec::with_capacity(HISTORY_LEN),
                };
                push_history(&mut entry.read_history, read_mib_s);
                push_history(&mut entry.write_history, write_mib_s);
                self.disk_devices.push(entry);
            }
        }

        self.disk_devices.sort_by(|a, b| a.name.cmp(&b.name));
    }

    fn update_net_ifaces(&mut self, ifaces: Vec<(String, u64, u64)>, dt: f64) {
        self.net_ifaces
            .retain(|m| ifaces.iter().any(|(name, _, _)| name == &m.name));
        self.prev_net_ifaces
            .retain(|name, _| ifaces.iter().any(|(n, _, _)| n == name));

        for (name, rx, tx) in ifaces {
            let (rx_bps, tx_bps) = if dt > 0.0 {
                if let Some(&(prev_rx, prev_tx)) = self.prev_net_ifaces.get(&name) {
                    (
                        ((rx.saturating_sub(prev_rx) as f64) / dt).round() as u64,
                        ((tx.saturating_sub(prev_tx) as f64) / dt).round() as u64,
                    )
                } else {
                    (0, 0)
                }
            } else {
                (0, 0)
            };
            self.prev_net_ifaces.insert(name.clone(), (rx, tx));
            let is_loopback = name == "lo";

            if let Some(existing) = self.net_ifaces.iter_mut().find(|m| m.name == name) {
                existing.is_loopback = is_loopback;
                existing.rx_bps = rx_bps;
                existing.tx_bps = tx_bps;
                push_history(&mut existing.rx_history, rx_bps as f32);
                push_history(&mut existing.tx_history, tx_bps as f32);
            } else {
                let mut entry = NetIfaceMetrics {
                    name,
                    is_loopback,
                    rx_bps,
                    tx_bps,
                    rx_history: Vec::with_capacity(HISTORY_LEN),
                    tx_history: Vec::with_capacity(HISTORY_LEN),
                };
                push_history(&mut entry.rx_history, rx_bps as f32);
                push_history(&mut entry.tx_history, tx_bps as f32);
                self.net_ifaces.push(entry);
            }
        }

        self.net_ifaces.sort_by(|a, b| a.name.cmp(&b.name));
    }

    fn resolve_user(&mut self, uid: u32) -> String {
        match self.uid_cache.entry(uid) {
            Entry::Occupied(e) => e.get().clone(),
            Entry::Vacant(e) => {
                let name = lookup_username(uid);
                e.insert(name).clone()
            }
        }
    }

    pub fn prime_process_baseline(&mut self, now: Instant) {
        if self
            .prev_proc_time
            .is_none_or(|t| now.saturating_duration_since(t) > Duration::from_secs(60))
        {
            let mem_total_kib = self.last_mem_total_kib;
            let _ = self.scan_proc_entries(now, 0, mem_total_kib, false);
        }
    }

    pub fn sample_top_process_for(
        &mut self,
        sort: ProcessSort,
        now: Instant,
    ) -> Option<ProcessEntry> {
        if self.full_mode || self.monitor_mode || self.last_top_proc_time == Some(now) {
            return match sort {
                ProcessSort::Cpu => self.last_top_cpu.clone(),
                ProcessSort::Memory => self.last_top_mem.clone(),
            };
        }
        let delta_total_cpu = self
            .prev_cpu_agg
            .map(|a| a.total)
            .unwrap_or(0)
            .saturating_sub(self.prev_proc_cpu_total.unwrap_or(0));
        let mem_total_kib = self.last_mem_total_kib;
        let entries = self.scan_proc_entries(now, delta_total_cpu, mem_total_kib, false);
        self.cache_top_processes(&entries, now);
        match sort {
            ProcessSort::Cpu => self.last_top_cpu.clone(),
            ProcessSort::Memory => self.last_top_mem.clone(),
        }
    }

    fn scan_proc_entries(
        &mut self,
        now: Instant,
        delta_total_cpu: u64,
        mem_total_kib: u64,
        update_monitor_processes: bool,
    ) -> Vec<ProcessEntry> {
        let proc_dt = self
            .prev_proc_time
            .map(|prev| now.saturating_duration_since(prev).as_secs_f64())
            .unwrap_or(0.0);
        self.prev_proc_time = Some(now);
        self.prev_proc_cpu_total = self.prev_cpu_agg.map(|a| a.total);

        self.proc_generation = self.proc_generation.wrapping_add(1);
        let generation = self.proc_generation;
        let mut entries = Vec::new();
        if update_monitor_processes {
            self.monitor_processes.clear();
        }
        let ram_total_bytes = mem_total_kib.saturating_mul(1024);
        let num_cores = if !self.prev_per_core.is_empty() {
            self.prev_per_core.len()
        } else {
            unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }.max(1) as usize
        };

        let Ok(proc_dir) = fs::read_dir("/proc") else {
            self.proc_slots.clear();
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
            self.proc_path_buf.clear();
            let _ = write!(&mut self.proc_path_buf, "/proc/{pid}/stat");
            let uid = if update_monitor_processes {
                let Some(uid) = read_file_into_with_uid(&self.proc_path_buf, &mut self.proc_buf)
                else {
                    continue;
                };
                uid
            } else {
                if !read_file_into(&self.proc_path_buf, &mut self.proc_buf) {
                    continue;
                }
                0
            };
            let Some(parsed) = parse_proc_pid_stat_full(&self.proc_buf) else {
                continue;
            };

            let (prev_ticks, prev_io) = match self.proc_slots.entry(pid) {
                Entry::Occupied(mut occupied) => {
                    let slot = occupied.get_mut();
                    slot.generation = generation;
                    if slot.starttime != parsed.starttime {
                        slot.starttime = parsed.starttime;
                        slot.ticks = parsed.ticks;
                        slot.disk_read_bytes = None;
                        slot.disk_write_bytes = None;
                        (None, None)
                    } else {
                        let prev = slot.ticks;
                        let prev_io = slot.disk_read_bytes.zip(slot.disk_write_bytes);
                        slot.ticks = parsed.ticks;
                        (Some(prev), prev_io)
                    }
                }
                Entry::Vacant(vacant) => {
                    vacant.insert(ProcessSlot {
                        generation,
                        ticks: parsed.ticks,
                        starttime: parsed.starttime,
                        disk_read_bytes: None,
                        disk_write_bytes: None,
                    });
                    (None, None)
                }
            };

            let solaris_cpu_pct = prev_ticks
                .map(|prev| {
                    let d_proc = parsed.ticks.saturating_sub(prev);
                    compute_process_cpu_pct(d_proc, delta_total_cpu, CpuPctMode::Solaris, num_cores)
                })
                .unwrap_or(0.0);

            let rss_bytes = parsed.rss_pages.saturating_mul(self.page_size_bytes);
            let mem_pct = if ram_total_bytes > 0 {
                ((rss_bytes as f64 / ram_total_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32
            } else {
                0.0
            };

            if update_monitor_processes {
                let (disk_read_bps, disk_write_bps) =
                    if let Some(slot) = self.proc_slots.get_mut(&pid) {
                        if self.sample_process_io {
                            sample_process_io_rates(
                                slot,
                                pid,
                                prev_io,
                                proc_dt,
                                &mut self.proc_path_buf,
                                &mut self.proc_buf,
                            )
                        } else {
                            slot.disk_read_bytes = None;
                            slot.disk_write_bytes = None;
                            (None, None)
                        }
                    } else {
                        (None, None)
                    };

                let monitor_cpu_pct = match self.cpu_pct_mode {
                    CpuPctMode::Solaris => solaris_cpu_pct,
                    CpuPctMode::Irix => prev_ticks
                        .map(|prev| {
                            let d_proc = parsed.ticks.saturating_sub(prev);
                            compute_process_cpu_pct(
                                d_proc,
                                delta_total_cpu,
                                CpuPctMode::Irix,
                                num_cores,
                            )
                        })
                        .unwrap_or(0.0),
                };
                let user = self.resolve_user(uid);
                self.monitor_processes.push(MonitorProcessEntry {
                    pid,
                    ppid: parsed.ppid,
                    uid,
                    user,
                    state: parsed.state,
                    starttime: parsed.starttime,
                    name: parsed.comm.clone(),
                    cpu_pct: monitor_cpu_pct,
                    mem_pct,
                    rss_bytes,
                    disk_read_bps,
                    disk_write_bps,
                    depth: 0,
                });
            } else if let Some(slot) = self.proc_slots.get_mut(&pid) {
                slot.disk_read_bytes = None;
                slot.disk_write_bytes = None;
            }

            entries.push(ProcessEntry {
                pid,
                name: parsed.comm,
                cpu_pct: solaris_cpu_pct,
                mem_pct,
                rss_bytes,
            });
        }

        self.proc_slots
            .retain(|_, slot| slot.generation == generation);

        if update_monitor_processes {
            self.monitor_processes.sort_by_key(|p| p.pid);
        }

        entries
    }

    fn cache_top_processes(&mut self, entries: &[ProcessEntry], now: Instant) {
        self.last_top_cpu = entries
            .iter()
            .min_by(|a, b| cmp_proc_cpu_desc(a, b))
            .cloned();
        self.last_top_mem = entries
            .iter()
            .min_by(|a, b| cmp_proc_mem_desc(a, b))
            .cloned();
        self.last_top_proc_time = Some(now);
    }

    fn sample_top_processes(
        &mut self,
        now: Instant,
        delta_total_cpu: u64,
        mem_total_kib: u64,
    ) -> Vec<ProcessEntry> {
        let mut entries =
            self.scan_proc_entries(now, delta_total_cpu, mem_total_kib, self.monitor_mode);

        self.cache_top_processes(&entries, now);

        match self.process_sort {
            ProcessSort::Cpu => entries.sort_by(cmp_proc_cpu_desc),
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

    fn read_cpu_temp_and_crit_cached(
        &mut self,
        hwmon_root: &Path,
        thermal_root: &Path,
    ) -> (Option<f32>, Option<f32>) {
        if let Some(cached) = &self.thermal_cache {
            match cached {
                Some(paths) => {
                    if let Some((temp, crit)) = read_cached_thermal(paths) {
                        return (Some(temp), crit);
                    }
                }
                None => return (None, None),
            }
        }

        let discovered = discover_thermal_paths(hwmon_root, thermal_root);
        let reading = discovered.as_ref().and_then(read_cached_thermal);
        self.thermal_cache = Some(discovered);
        match reading {
            Some((temp, crit)) => (Some(temp), crit),
            None => (None, None),
        }
    }

    fn read_hw_throttle_count_cached(&mut self, cpu_root: &Path) -> Option<u64> {
        let paths = self
            .throttle_cache
            .get_or_insert_with(|| discover_hw_throttle_paths(cpu_root));
        let mut total = 0u64;
        let mut found = false;
        for path in paths.iter() {
            if read_file_into(path, &mut self.proc_buf) {
                if let Ok(count) = self.proc_buf.trim().parse::<u64>() {
                    total = total.saturating_add(count);
                    found = true;
                }
            }
        }
        found.then_some(total)
    }
}

fn cmp_proc_cpu_desc(a: &ProcessEntry, b: &ProcessEntry) -> std::cmp::Ordering {
    b.cpu_pct
        .total_cmp(&a.cpu_pct)
        .then_with(|| b.mem_pct.total_cmp(&a.mem_pct))
        .then_with(|| a.pid.cmp(&b.pid))
}

fn cmp_proc_mem_desc(a: &ProcessEntry, b: &ProcessEntry) -> std::cmp::Ordering {
    b.rss_bytes
        .cmp(&a.rss_bytes)
        .then_with(|| b.cpu_pct.total_cmp(&a.cpu_pct))
        .then_with(|| a.pid.cmp(&b.pid))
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

pub fn parse_psi_file(content: &str) -> (Option<f32>, Option<f32>) {
    let mut some = None;
    let mut full = None;
    for line in content.lines() {
        let mut tokens = line.split_whitespace();
        let Some(kind) = tokens.next() else {
            continue;
        };
        let target = match kind {
            "some" => &mut some,
            "full" => &mut full,
            _ => continue,
        };
        for tok in tokens {
            if let Some(raw) = tok.strip_prefix("avg10=") {
                if let Ok(val) = raw.parse::<f32>() {
                    if val.is_finite() && val >= 0.0 {
                        *target = Some(val);
                    }
                }
                break;
            }
        }
    }
    (some, full)
}

fn read_psi_metrics_into(buf: &mut String) -> PsiMetrics {
    let (cpu_some_avg10, _) =
        if read_file_into("/proc/pressure/cpu", buf) { parse_psi_file(buf) } else { (None, None) };
    let (mem_some_avg10, mem_full_avg10) = if read_file_into("/proc/pressure/memory", buf) {
        parse_psi_file(buf)
    } else {
        (None, None)
    };
    let (io_some_avg10, _) =
        if read_file_into("/proc/pressure/io", buf) { parse_psi_file(buf) } else { (None, None) };
    PsiMetrics {
        cpu_some_avg10,
        mem_some_avg10,
        mem_full_avg10,
        io_some_avg10,
    }
}

fn hw_throttle_increased(prev: Option<u64>, cur: Option<u64>) -> bool {
    matches!((prev, cur), (Some(p), Some(c)) if c > p)
}

fn discover_hw_throttle_paths(cpu_root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for dir in sorted_dir_entries(cpu_root) {
        let Some(fname) = dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(suffix) = fname.strip_prefix("cpu") else {
            continue;
        };
        if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let throttle_dir = dir.join("thermal_throttle");
        for file in ["package_throttle_count", "core_throttle_count"] {
            let path = throttle_dir.join(file);
            if path.is_file() {
                paths.push(path);
            }
        }
    }
    paths
}

fn discover_thermal_zone_crit_path(dir: &Path) -> Option<PathBuf> {
    for entry in sorted_dir_entries(dir) {
        let Some(fname) = entry.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(prefix) = fname
            .strip_prefix("trip_point_")
            .and_then(|s| s.strip_suffix("_type"))
        else {
            continue;
        };
        let Ok(trip_type) = fs::read_to_string(&entry) else {
            continue;
        };
        if trip_type.trim() == "critical" {
            let temp_path = dir.join(format!("trip_point_{prefix}_temp"));
            if read_millideg_c(&temp_path).is_some() {
                return Some(temp_path);
            }
        }
    }
    None
}

fn discover_thermal_paths(hwmon_root: &Path, thermal_root: &Path) -> Option<CachedThermalPaths> {
    let hwmon_dirs = sorted_dir_entries(hwmon_root);
    for preferred in PREFERRED_HWMON_NAMES {
        for dir in &hwmon_dirs {
            let Ok(name) = fs::read_to_string(dir.join("name")) else {
                continue;
            };
            if name.trim() == *preferred {
                let temp_path = dir.join("temp1_input");
                if read_millideg_c(&temp_path).is_some() {
                    let crit_path = dir.join("temp1_crit");
                    let crit_fallback_path = dir.join("temp1_max");
                    return Some(CachedThermalPaths {
                        temp_path,
                        crit_path: crit_path.exists().then_some(crit_path),
                        crit_fallback_path: crit_fallback_path
                            .exists()
                            .then_some(crit_fallback_path),
                    });
                }
            }
        }
    }

    for dir in sorted_dir_entries(thermal_root) {
        let Some(fname) = dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.starts_with("thermal_zone") {
            continue;
        }
        let temp_path = dir.join("temp");
        if read_millideg_c(&temp_path).is_some() {
            return Some(CachedThermalPaths {
                temp_path,
                crit_path: discover_thermal_zone_crit_path(&dir),
                crit_fallback_path: None,
            });
        }
    }

    None
}

fn read_cached_thermal(paths: &CachedThermalPaths) -> Option<(f32, Option<f32>)> {
    let temp = read_millideg_c(&paths.temp_path)?;
    let crit = paths
        .crit_path
        .as_deref()
        .and_then(read_millideg_c)
        .or_else(|| {
            paths
                .crit_fallback_path
                .as_deref()
                .and_then(read_millideg_c)
        });
    Some((temp, crit))
}

fn parse_cpu_freq_khz(content: &str) -> Option<f32> {
    let khz = content.trim().parse::<f32>().ok()?;
    if khz.is_finite() && khz > 0.0 {
        Some(khz / 1_000_000.0)
    } else {
        None
    }
}

fn parse_cpuinfo_freq_ghz(content: &str) -> Option<f32> {
    for line in content.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        if key.trim() == "cpu MHz" {
            if let Ok(mhz) = val.trim().parse::<f32>() {
                if mhz.is_finite() && mhz > 0.0 {
                    return Some(mhz / 1000.0);
                }
            }
        }
    }
    None
}

fn read_cpu_freq_ghz() -> Option<f32> {
    if let Ok(khz) = fs::read_to_string("/sys/devices/system/cpu/cpufreq/policy0/scaling_cur_freq")
    {
        if let Some(ghz) = parse_cpu_freq_khz(&khz) {
            return Some(ghz);
        }
    }
    if let Ok(cpuinfo) = fs::read_to_string("/proc/cpuinfo") {
        if let Some(ghz) = parse_cpuinfo_freq_ghz(&cpuinfo) {
            return Some(ghz);
        }
    }
    None
}

fn parse_zram_mm_stat_and_disksize(mm_stat: &str, disksize: &str) -> (f32, f32) {
    let used_bytes = mm_stat
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let total_bytes = disksize.trim().parse::<u64>().unwrap_or(0);
    ((used_bytes as f64 / GIB_BYTES) as f32, (total_bytes as f64 / GIB_BYTES) as f32)
}

fn read_zram_stats() -> (f32, f32) {
    let Ok(disksize) = fs::read_to_string("/sys/block/zram0/disksize") else {
        return (0.0, 0.0);
    };
    let mm_stat = fs::read_to_string("/sys/block/zram0/mm_stat").unwrap_or_default();
    parse_zram_mm_stat_and_disksize(&mm_stat, &disksize)
}

fn is_whole_disk_name(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix("nvme") {
        if let Some((ctrl, ns)) = rest.split_once('n') {
            return !ctrl.is_empty()
                && ctrl.bytes().all(|b| b.is_ascii_digit())
                && !ns.is_empty()
                && ns.bytes().all(|b| b.is_ascii_digit());
        }
        return false;
    }
    if let Some(rest) = name.strip_prefix("sd").or_else(|| name.strip_prefix("vd")) {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_lowercase());
    }
    if let Some(rest) = name.strip_prefix("mmcblk") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

/// Parse `/proc/diskstats` returning `(dev_name, sectors_read, sectors_written)` for whole-disk block devices.
pub fn parse_proc_diskstats_devices(content: &str) -> Vec<(String, u64, u64)> {
    let mut devices = Vec::new();
    for line in content.lines() {
        let mut cols = line.split_whitespace();
        let Some(_major) = cols.next() else {
            continue;
        };
        let Some(_minor) = cols.next() else {
            continue;
        };
        let Some(dev) = cols.next() else {
            continue;
        };
        if !is_whole_disk_name(dev) {
            continue;
        }
        let Some(r_sec) = cols.nth(2).and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let Some(w_sec) = cols.nth(3).and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        devices.push((dev.to_string(), r_sec, w_sec));
    }
    devices
}

fn summarize_diskstats_devices(devices: &[(String, u64, u64)]) -> (u64, u64) {
    let mut read_sectors = 0u64;
    let mut write_sectors = 0u64;
    for &(_, r_sec, w_sec) in devices {
        read_sectors = read_sectors.saturating_add(r_sec);
        write_sectors = write_sectors.saturating_add(w_sec);
    }
    (read_sectors, write_sectors)
}

/// Parse `/proc/diskstats` summing `(read_sectors, write_sectors)` across whole-disk block devices.
pub fn parse_proc_diskstats(content: &str) -> (u64, u64) {
    let devices = parse_proc_diskstats_devices(content);
    summarize_diskstats_devices(&devices)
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

fn is_apple_chip_token(token: &str) -> bool {
    matches!(token.to_ascii_uppercase().as_str(), "M1" | "M2" | "M3" | "M4")
}

fn clean_cpu_model(raw: &str) -> String {
    let trimmed = raw.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if trimmed.to_ascii_lowercase().contains("apple") {
        let tokens: Vec<&str> = trimmed
            .split(|c: char| c.is_ascii_whitespace() || matches!(c, '(' | ')' | ',' | '\0'))
            .filter(|t| !t.is_empty())
            .collect();
        if let Some(idx) = tokens.iter().position(|t| is_apple_chip_token(t)) {
            let chip = tokens[idx].to_ascii_uppercase();
            if let Some(tier) =
                tokens
                    .get(idx + 1)
                    .and_then(|t| match t.to_ascii_uppercase().as_str() {
                        "PRO" => Some("PRO"),
                        "MAX" => Some("MAX"),
                        "ULTRA" => Some("ULTRA"),
                        _ => None,
                    })
            {
                return format!("APPLE {chip} {tier}");
            }
            return format!("APPLE {chip}");
        }
    }

    let without_marks = trimmed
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
    let cleaned = clean_cpu_model(trimmed);
    if cleaned.ends_with("GPU") {
        Some(cleaned)
    } else {
        Some(format!("{cleaned} GPU"))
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
            if drv.eq_ignore_ascii_case("asahi")
                || drv.eq_ignore_ascii_case("apple")
                || drv.eq_ignore_ascii_case("drm_aurora") =>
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

const PSEUDO_FS_TYPES: &[&str] = &[
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "tmpfs",
    "cgroup",
    "cgroup2",
    "pstore",
    "bpf",
    "tracefs",
    "debugfs",
    "securityfs",
    "configfs",
    "fusectl",
    "mqueue",
    "hugetlbfs",
    "autofs",
    "overlay",
    "nsfs",
    "ramfs",
    "efivarfs",
    "rpc_pipefs",
];

fn unescape_mountinfo_field(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            match &bytes[i + 1..i + 4] {
                b"040" => {
                    out.push(' ');
                    i += 4;
                    continue;
                }
                b"011" => {
                    out.push('\t');
                    i += 4;
                    continue;
                }
                b"012" => {
                    out.push('\n');
                    i += 4;
                    continue;
                }
                b"134" => {
                    out.push('\\');
                    i += 4;
                    continue;
                }
                _ => {}
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Parse `/proc/self/mountinfo` returning `(device, mount_point, fs_type)`,
/// filtering pseudo-filesystems and unescaping `\040` spaces.
pub fn parse_mountinfo_full(content: &str) -> Vec<(String, String, String)> {
    let mut mounts = Vec::new();
    for line in content.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let Some(mount_point_raw) = left.split_whitespace().nth(4) else {
            continue;
        };
        let mut right_parts = right.split_whitespace();
        let Some(fs_type) = right_parts.next() else {
            continue;
        };
        let Some(device_raw) = right_parts.next() else {
            continue;
        };
        if mount_point_raw.is_empty() || device_raw.is_empty() || PSEUDO_FS_TYPES.contains(&fs_type)
        {
            continue;
        }
        mounts.push((
            unescape_mountinfo_field(device_raw),
            unescape_mountinfo_field(mount_point_raw),
            fs_type.to_string(),
        ));
    }
    mounts
}

fn collect_monitor_mounts(mountinfo_content: &str) -> Vec<MonitorMountMetrics> {
    let parsed = parse_mountinfo_full(mountinfo_content);
    let mut seen_mount_points = HashSet::new();
    let mut mounts = Vec::new();

    for (device, mount_point, fs_type) in parsed {
        if seen_mount_points.contains(&mount_point) {
            continue;
        }
        let Ok(c_path) = CString::new(mount_point.as_str()) else {
            continue;
        };
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
        if rc != 0 {
            continue;
        }
        let bsize = if st.f_frsize > 0 { st.f_frsize } else { st.f_bsize } as u64;
        let total_blocks = st.f_blocks as u64;
        let total_bytes = total_blocks.saturating_mul(bsize);
        if total_bytes == 0 {
            continue;
        }
        let avail_bytes = (st.f_bavail as u64).saturating_mul(bsize);
        let used_bytes = total_blocks
            .saturating_sub(st.f_bfree as u64)
            .saturating_mul(bsize);

        seen_mount_points.insert(mount_point.clone());
        mounts.push(MonitorMountMetrics {
            device,
            mount_point,
            fs_type,
            total_bytes,
            used_bytes,
            avail_bytes,
        });
    }

    mounts
}

/// Parse `/proc/self/mountinfo` mapping mount points to their mount source device.
pub fn parse_mountinfo_sources(content: &str) -> HashMap<String, String> {
    let mut sources = HashMap::new();
    for line in content.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let Some(mount_point) = left.split_whitespace().nth(4) else {
            continue;
        };
        let Some(source) = right.split_whitespace().nth(1) else {
            continue;
        };
        if !mount_point.is_empty() && !source.is_empty() {
            sources.insert(mount_point.to_string(), source.to_string());
        }
    }
    sources
}

/// Deduplicate mount entries sharing the same `(fs_id, total_blocks)` key, preserving first occurrence.
pub fn dedup_mounts(raw: Vec<(u64, u64, MountMetrics)>) -> Vec<MountMetrics> {
    dedup_mounts_with_sources(
        raw.into_iter()
            .map(|(fs_id, total_blocks, mount)| (None, fs_id, total_blocks, mount))
            .collect(),
    )
}

fn dedup_mounts_with_sources(
    raw: Vec<(Option<String>, u64, u64, MountMetrics)>,
) -> Vec<MountMetrics> {
    let mut seen_sources = HashSet::new();
    let mut seen_fs = HashSet::new();
    let mut mounts = Vec::with_capacity(raw.len());
    for (source, fs_id, total_blocks, mount) in raw {
        let src = source.filter(|s| !s.is_empty());
        if let Some(ref s) = src {
            if seen_sources.contains(s) {
                continue;
            }
        }
        if !seen_fs.insert((fs_id, total_blocks)) {
            continue;
        }
        if let Some(s) = src {
            seen_sources.insert(s);
        }
        mounts.push(mount);
    }
    mounts
}

fn read_mounts() -> Vec<MountMetrics> {
    let sources = fs::read_to_string("/proc/self/mountinfo")
        .map(|s| parse_mountinfo_sources(&s))
        .unwrap_or_default();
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
            sources.get(path).cloned(),
            fs_id,
            total_blocks,
            MountMetrics {
                mount_point: path.to_string(),
                used_gb: (used_bytes as f64 / GIB_BYTES) as f32,
                total_gb: (total_bytes as f64 / GIB_BYTES) as f32,
            },
        ));
    }

    dedup_mounts_with_sources(raw)
}

fn read_proc_bytes_capped(path: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// On-demand single-PID detail reader for the process inspector drawer.
pub fn read_process_details(pid: u32) -> Option<ProcessDetails> {
    let proc_dir = format!("/proc/{pid}");
    if !Path::new(&proc_dir).is_dir() {
        return None;
    }

    let cmdline = read_proc_bytes_capped(&format!("{proc_dir}/cmdline"), 16 * 1024)
        .map(|bytes| parse_proc_cmdline(&bytes))
        .unwrap_or_default();

    let cgroup = read_proc_bytes_capped(&format!("{proc_dir}/cgroup"), 4 * 1024)
        .map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("")
                .to_string()
        })
        .unwrap_or_default();

    let open_fds = fs::read_dir(format!("{proc_dir}/fd")).ok().map(|rd| {
        let mut count = 0u32;
        for entry in rd {
            if entry.is_ok() {
                count = count.saturating_add(1);
            }
        }
        count
    });

    let (rss_bytes, pss_bytes, shared_bytes) =
        match fs::read_to_string(format!("{proc_dir}/smaps_rollup")) {
            Ok(content) => parse_proc_smaps_rollup(&content),
            Err(_) => (0, None, None),
        };

    Some(ProcessDetails {
        pid,
        cmdline,
        cgroup,
        open_fds,
        rss_bytes,
        pss_bytes,
        shared_bytes,
    })
}

#[cfg(test)]
mod tests {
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
    fn telemetry_format_rate_bps_fixed_has_constant_width() {
        let cases = [
            (0, "  0B/s"),
            (512, "512B/s"),
            (999, "999B/s"),
            (1_000, "1.0K/s"),
            (1_536, "1.5K/s"),
            (9_949, "9.9K/s"),
            (9_950, " 10K/s"),
            (9_999, " 10K/s"),
            (999_499, "999K/s"),
            (999_500, "1.0M/s"),
            (9_949_999, "9.9M/s"),
            (9_950_000, " 10M/s"),
            (9_999_999, " 10M/s"),
            (999_499_999, "999M/s"),
            (999_500_000, "1.0G/s"),
            (10_000_000_000, "9.9G/s"),
        ];
        for (bps, expected) in cases {
            let formatted = format_rate_bps_fixed(bps);
            assert_eq!(formatted, expected, "bps={bps}");
            assert_eq!(formatted.len(), 6, "bps={bps} formatted={formatted:?}");
            assert!(formatted.is_ascii(), "bps={bps} formatted={formatted:?}");
        }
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
        assert_eq!(snap.net_history.len(), HISTORY_LEN);
        assert!(snap.per_core_pct.is_empty());
        assert!(snap.top_processes.is_empty());
        assert!(snap.mounts.is_empty());
        assert!(snap.gpu.is_none());
        assert!(snap.gpu_history.is_empty());
        assert!(snap.cpu_freq_ghz.is_none());
        assert_eq!(snap.zram_used_gb, 0.0);
        assert_eq!(snap.zram_total_gb, 0.0);
        assert_eq!(snap.disk_read_mb_s, 0.0);
        assert_eq!(snap.disk_write_mb_s, 0.0);
        assert_eq!(snap.load_avg, [0.0; 3]);
        assert_eq!(snap.uptime_secs, 0);

        collector.set_full_mode(true);
        collector.sample(base + Duration::from_secs(76));
        let full_snap = collector.snapshot();
        assert!(!full_snap.per_core_pct.is_empty());
        assert!(!full_snap.mounts.is_empty());
        assert_eq!(full_snap.gpu_history.len(), 1);

        collector.set_full_mode(false);
        let cleared = collector.snapshot();
        assert!(cleared.per_core_pct.is_empty());
        assert!(cleared.top_processes.is_empty());
        assert!(cleared.mounts.is_empty());
        assert!(cleared.gpu.is_none());
        assert!(cleared.gpu_history.is_empty());
        assert!(cleared.cpu_freq_ghz.is_none());
        assert_eq!(cleared.zram_used_gb, 0.0);
        assert_eq!(cleared.zram_total_gb, 0.0);
        assert_eq!(cleared.disk_read_mb_s, 0.0);
        assert_eq!(cleared.disk_write_mb_s, 0.0);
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
        assert_eq!(clean_cpu_model("Apple M4\0"), "APPLE M4");
        assert_eq!(
            detect_apple_gpu_name_from_model("Apple M4\0"),
            Some("APPLE M4 GPU".to_string())
        );
        assert_eq!(detect_apple_gpu_name_from_model("AMD Ryzen 9"), None);
    }

    #[test]
    fn telemetry_parses_mountinfo_diskstats_and_apple_m4_model() {
        let mountinfo = "\
48 1 0:39 /root / rw,relatime shared:1 - btrfs /dev/nvme0n1p2 rw,compress=zstd:1
49 48 0:40 /home /home rw,relatime shared:2 - btrfs /dev/nvme0n1p2 rw,compress=zstd:1
50 48 259:4 / /boot rw,relatime shared:3 - ext4 /dev/nvme0n1p1 rw
";
        let sources = parse_mountinfo_sources(mountinfo);
        assert_eq!(sources.get("/").map(String::as_str), Some("/dev/nvme0n1p2"));
        assert_eq!(sources.get("/home").map(String::as_str), Some("/dev/nvme0n1p2"));
        assert_eq!(sources.get("/boot").map(String::as_str), Some("/dev/nvme0n1p1"));

        // Btrfs `/` and `/home` with different fs_id but identical mount source deduplicate to `/`
        let root = MountMetrics { mount_point: "/".to_string(), used_gb: 42.0, total_gb: 256.0 };
        let home_btrfs = MountMetrics {
            mount_point: "/home".to_string(),
            used_gb: 42.0,
            total_gb: 256.0,
        };
        let deduped = dedup_mounts_with_sources(vec![
            (sources.get("/").cloned(), 39, 1_000_000, root),
            (sources.get("/home").cloned(), 40, 1_000_000, home_btrfs),
        ]);
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].mount_point, "/");

        let diskstats = "\
 259       0 nvme0n1 100 0 2048 10 50 0 4096 20 0 30 30 0 0 0 0 0 0
 259       1 nvme0n1p1 60 0 1024 5 25 0 2048 10 0 15 15 0 0 0 0 0 0
   8       0 sda 10 0 100 1 5 0 200 2 0 3 3 0 0 0 0 0 0
   8       1 sda1 10 0 100 1 5 0 200 2 0 3 3 0 0 0 0 0 0
 253       0 vda 2 0 50 1 1 0 100 1 0 2 2 0 0 0 0 0 0
 253       1 vda1 2 0 50 1 1 0 100 1 0 2 2 0 0 0 0 0 0
 251       0 zram0 500 0 8000 10 500 0 8000 10 0 20 20 0 0 0 0 0 0
";
        assert_eq!(parse_proc_diskstats(diskstats), (2048 + 100 + 50, 4096 + 200 + 100));

        assert_eq!(clean_cpu_model("Apple MacBook Pro (14-inch, M4, Nov 2024)\0"), "APPLE M4");
        assert_eq!(
            clean_cpu_model("Apple MacBook Pro (14-inch, M4 Pro, Nov 2024)\0"),
            "APPLE M4 PRO"
        );
        assert_eq!(clean_cpu_model("Apple Mac Studio (M2 Ultra, 2023)\0"), "APPLE M2 ULTRA");
        assert_eq!(
            detect_apple_gpu_name_from_model("Apple MacBook Pro (14-inch, M4, Nov 2024)\0"),
            Some("APPLE M4 GPU".to_string())
        );

        let meminfo = "\
MemTotal:       16777216 kB
MemFree:         2097152 kB
MemAvailable:    8388608 kB
Buffers:          524288 kB
Cached:          1048576 kB
SReclaimable:     524288 kB
";
        let (_, _, cache_gb, _, _, _) = parse_proc_meminfo_raw(meminfo);
        assert!((cache_gb - 2.0).abs() < 0.01);

        let net_dev = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 9999999     100    0    0    0     0          0         0  9999999     100    0    0    0     0       0          0
  eth0:       0       0    0    0    0     0          0         0        0       0    0    0    0     0       0          0
  wlo0:    3000      30    0    0    0     0          0         0     4000      40    0    0    0     0       0          0
";
        assert_eq!(parse_proc_net_dev_with_iface(net_dev), (3000, 4000, "wlo0".to_string()));

        assert_eq!(
            parse_cpu_freq_khz("4141719\n").map(|v| (v * 100.0).round() / 100.0),
            Some(4.14)
        );
        assert_eq!(parse_cpuinfo_freq_ghz("cpu MHz\t\t: 3600.0\n"), Some(3.6));
        let (zu, zt) =
            parse_zram_mm_stat_and_disksize("1073741824 0 0 0 0 0 0 0 0\n", "8589934592\n");
        assert!((zu - 1.0).abs() < 0.01);
        assert!((zt - 8.0).abs() < 0.01);
    }

    #[test]
    fn read_file_into_reuses_buffer_capacity_and_returns_false_on_missing() {
        let mut buf = String::with_capacity(16 * 1024);
        let initial_cap = buf.capacity();

        assert!(read_file_into("/proc/stat", &mut buf));
        assert!(!buf.is_empty());
        let cap_after_stat = buf.capacity();
        assert!(cap_after_stat >= initial_cap);

        assert!(read_file_into("/proc/uptime", &mut buf));
        assert!(!buf.is_empty());
        assert_eq!(buf.lines().count(), 1);
        assert_eq!(buf.capacity(), cap_after_stat);

        assert!(!read_file_into("/proc/nonexistent_tema_telemetry_test", &mut buf));
        assert!(buf.is_empty());
        assert_eq!(buf.capacity(), cap_after_stat);
    }

    #[test]
    fn process_slot_generation_sweeps_exited_pids() {
        let mut collector = TelemetryCollector::new();
        let self_pid = std::process::id();

        collector.sample_top_processes(Instant::now(), 100, 16 * 1024 * 1024);
        let gen1 = collector.proc_generation;
        assert_eq!(gen1, 1);
        let self_ticks_1 = collector
            .proc_slots
            .get(&self_pid)
            .expect("self pid tracked")
            .ticks;

        // Inject a stale/dead PID slot from the prior generation and verify it is swept.
        let dead_pid = u32::MAX;
        collector
            .proc_slots
            .insert(dead_pid, ProcessSlot { generation: gen1, ticks: 1234, ..Default::default() });

        collector.sample_top_processes(Instant::now(), 100, 16 * 1024 * 1024);
        let gen2 = collector.proc_generation;
        assert_eq!(gen2, 2);
        assert!(!collector.proc_slots.contains_key(&dead_pid));

        let self_slot = collector
            .proc_slots
            .get(&self_pid)
            .expect("surviving self pid kept");
        assert_eq!(self_slot.generation, gen2);
        assert!(self_slot.ticks >= self_ticks_1);

        // Verify surviving slots preserve prior tick counts for CPU delta computation.
        if let Some((target_pid, prev_ticks)) = collector
            .proc_slots
            .iter()
            .filter(|(_, slot)| slot.ticks >= 1_000)
            .max_by_key(|(_, slot)| slot.ticks)
            .map(|(&pid, slot)| (pid, slot.ticks))
        {
            collector.proc_slots.get_mut(&target_pid).unwrap().ticks = 0;
            let entries =
                collector.sample_top_processes(Instant::now(), prev_ticks, 16 * 1024 * 1024);
            if collector.proc_slots.contains_key(&target_pid) {
                assert!(entries
                    .iter()
                    .any(|e| e.pid == target_pid && e.cpu_pct >= 99.0));
            }
        }
    }

    #[test]
    fn parse_proc_diskstats_devices_filters_partitions_and_keeps_whole_disks() {
        let diskstats = "\
 259       0 nvme0n1 100 0 2048 10 50 0 4096 20 0 30 30 0 0 0 0 0 0
 259       1 nvme0n1p1 60 0 1024 5 25 0 2048 10 0 15 15 0 0 0 0 0 0
   8       0 sda 10 0 100 1 5 0 200 2 0 3 3 0 0 0 0 0 0
   8       1 sda1 10 0 100 1 5 0 200 2 0 3 3 0 0 0 0 0 0
 253       0 vda 2 0 50 1 1 0 100 1 0 2 2 0 0 0 0 0 0
 179       0 mmcblk0 3 0 300 1 2 0 600 1 0 2 2 0 0 0 0 0 0
 179       1 mmcblk0p1 3 0 300 1 2 0 600 1 0 2 2 0 0 0 0 0 0
 179       8 mmcblk0boot0 1 0 10 1 0 0 0 0 0 1 1 0 0 0 0 0 0
 251       0 zram0 500 0 8000 10 500 0 8000 10 0 20 20 0 0 0 0 0 0
   7       0 loop0 50 0 400 1 0 0 0 0 0 1 1 0 0 0 0 0 0
";
        let devices = parse_proc_diskstats_devices(diskstats);
        assert_eq!(
            devices,
            vec![
                ("nvme0n1".to_string(), 2048, 4096),
                ("sda".to_string(), 100, 200),
                ("vda".to_string(), 50, 100),
                ("mmcblk0".to_string(), 300, 600),
            ]
        );
        assert_eq!(
            parse_proc_diskstats(diskstats),
            (2048 + 100 + 50 + 300, 4096 + 200 + 100 + 600)
        );
    }

    #[test]
    fn parse_proc_net_dev_all_includes_loopback_and_preserves_non_lo_totals() {
        let net_dev = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 9999999     100    0    0    0     0          0         0  8888888     100    0    0    0     0       0          0
  eth0: 1000         10    0    0    0     0          0         0     2000        20    0    0    0     0       0          0
  wlan0: 3000        30    0    0    0     0          0         0     4000        40    0    0    0     0       0          0
";
        assert_eq!(
            parse_proc_net_dev_all(net_dev),
            vec![
                ("lo".to_string(), 9_999_999, 8_888_888),
                ("eth0".to_string(), 1000, 2000),
                ("wlan0".to_string(), 3000, 4000),
            ]
        );
        assert_eq!(parse_proc_net_dev_with_iface(net_dev), (4000, 6000, "wlan0".to_string()));
    }

    #[test]
    fn monitor_mode_tracks_per_core_disk_and_net_histories_capped_at_history_len() {
        let mut collector = TelemetryCollector::new();
        assert!(!collector.full_mode);
        assert!(!collector.monitor_mode);

        collector.set_monitor_mode(true);
        let base = Instant::now();
        for i in 0..(HISTORY_LEN as u64 + 15) {
            collector.sample(base + Duration::from_secs(i));
        }

        // Shared full-tier fields are populated in monitor mode even when full_mode == false.
        let snap = collector.snapshot();
        assert!(!snap.per_core_pct.is_empty());
        assert!(!snap.mounts.is_empty());
        assert_eq!(snap.gpu_history.len(), HISTORY_LEN);

        // Per-core history is populated and capped at HISTORY_LEN.
        let per_core_hist = collector.per_core_history();
        assert_eq!(per_core_hist.len(), snap.per_core_pct.len());
        for hist in per_core_hist {
            assert_eq!(hist.len(), HISTORY_LEN);
        }

        // Network interfaces (at least loopback "lo") are populated and capped at HISTORY_LEN.
        let net_ifaces = collector.net_ifaces();
        assert!(!net_ifaces.is_empty());
        let lo = net_ifaces.iter().find(|n| n.name == "lo");
        if let Some(lo) = lo {
            assert!(lo.is_loopback);
        }
        for iface in net_ifaces {
            assert_eq!(iface.is_loopback, iface.name == "lo");
            assert_eq!(iface.rx_history.len(), HISTORY_LEN);
            assert_eq!(iface.tx_history.len(), HISTORY_LEN);
        }

        // Any present block devices have histories capped at HISTORY_LEN.
        for dev in collector.disk_devices() {
            assert_eq!(dev.read_history.len(), HISTORY_LEN);
            assert_eq!(dev.write_history.len(), HISTORY_LEN);
        }

        // Synthetic disk and net update check: rates, sorting, pruning, and HISTORY_LEN cap.
        collector.disk_devices.clear();
        collector.prev_disk_devs.clear();
        collector.net_ifaces.clear();
        collector.prev_net_ifaces.clear();
        for step in 0..(HISTORY_LEN + 5) {
            let r_sec = (step as u64) * 2048; // +1 MiB/s
            let w_sec = (step as u64) * 4096; // +2 MiB/s
            let devs = if step == 0 {
                vec![("sda".to_string(), r_sec, w_sec), ("vda".to_string(), 0, 0)]
            } else {
                vec![("sda".to_string(), r_sec, w_sec)]
            };
            collector.update_disk_devices(devs, 1.0);

            let ifaces = if step == 0 {
                vec![
                    ("eth0".to_string(), (step as u64) * 1000, (step as u64) * 2000),
                    ("lo".to_string(), (step as u64) * 500, (step as u64) * 500),
                    ("wlan0".to_string(), 0, 0),
                ]
            } else {
                vec![
                    ("lo".to_string(), (step as u64) * 500, (step as u64) * 500),
                    ("eth0".to_string(), (step as u64) * 1000, (step as u64) * 2000),
                ]
            };
            collector.update_net_ifaces(ifaces, 1.0);
        }
        assert_eq!(collector.disk_devices().len(), 1);
        let sda = &collector.disk_devices()[0];
        assert_eq!(sda.name, "sda");
        assert_eq!(sda.read_bps, MIB_BYTES);
        assert_eq!(sda.write_bps, 2 * MIB_BYTES);
        assert_eq!(sda.read_history.len(), HISTORY_LEN);
        assert_eq!(sda.write_history.len(), HISTORY_LEN);
        assert!((sda.read_history.last().copied().unwrap_or(0.0) - 1.0).abs() < 0.01);
        assert!((sda.write_history.last().copied().unwrap_or(0.0) - 2.0).abs() < 0.01);

        assert_eq!(collector.net_ifaces().len(), 2);
        assert_eq!(collector.net_ifaces()[0].name, "eth0");
        assert!(!collector.net_ifaces()[0].is_loopback);
        assert_eq!(collector.net_ifaces()[0].rx_bps, 1000);
        assert_eq!(collector.net_ifaces()[0].tx_bps, 2000);
        assert_eq!(collector.net_ifaces()[0].rx_history.len(), HISTORY_LEN);
        assert_eq!(collector.net_ifaces()[1].name, "lo");
        assert!(collector.net_ifaces()[1].is_loopback);
        assert_eq!(collector.net_ifaces()[1].rx_bps, 500);
        assert_eq!(collector.net_ifaces()[1].tx_history.len(), HISTORY_LEN);

        // Verify interaction between full_mode and monitor_mode on disable.
        collector.set_full_mode(true);
        collector.set_monitor_mode(false);
        assert!(collector.per_core_history().is_empty());
        assert!(collector.disk_devices().is_empty());
        assert!(collector.net_ifaces().is_empty());
        assert!(collector.prev_disk_devs.is_empty());
        assert!(collector.prev_net_ifaces.is_empty());
        assert!(!collector.snapshot().per_core_pct.is_empty());

        collector.set_monitor_mode(true);
        collector.sample(base + Duration::from_secs(HISTORY_LEN as u64 + 16));
        collector.set_full_mode(false);
        assert!(!collector.snapshot().per_core_pct.is_empty());
        assert!(!collector.per_core_history().is_empty());

        collector.set_monitor_mode(false);
        assert!(collector.per_core_history().is_empty());
        assert!(collector.disk_devices().is_empty());
        assert!(collector.net_ifaces().is_empty());
        assert!(collector.prev_disk_devs.is_empty());
        assert!(collector.prev_net_ifaces.is_empty());
        let cleared = collector.snapshot();
        assert!(cleared.per_core_pct.is_empty());
        assert!(cleared.top_processes.is_empty());
        assert!(cleared.mounts.is_empty());
        assert!(cleared.gpu.is_none());
        assert!(cleared.gpu_history.is_empty());
        assert!(cleared.cpu_freq_ghz.is_none());
        assert_eq!(cleared.zram_used_gb, 0.0);
        assert_eq!(cleared.zram_total_gb, 0.0);
        assert_eq!(cleared.disk_read_mb_s, 0.0);
        assert_eq!(cleared.disk_write_mb_s, 0.0);
        assert_eq!(cleared.uptime_secs, 0);
    }

    #[test]
    fn parse_proc_pid_stat_full_handles_spaces_parens_ppid_state_and_starttime() {
        let pid_stat = "4210 (Web Content (foo)) Z 100 4210 4210 0 -1 4194304 10 0 0 0 120 80 0 0 20 0 4 0 987654 500000 256 18446744073709551615";
        let parsed = parse_proc_pid_stat_full(pid_stat).expect("full stat");
        assert_eq!(
            parsed,
            ParsedPidStat {
                comm: "Web Content (foo)".to_string(),
                state: 'Z',
                ppid: 100,
                ticks: 200,
                starttime: 987654,
                rss_pages: 256,
            }
        );
        assert_eq!(
            parse_proc_pid_stat(pid_stat),
            Some(("Web Content (foo)".to_string(), 200, 256))
        );
        assert!(parse_proc_pid_stat_full("4210 (broken").is_none());
        assert!(parse_proc_pid_stat_full("4210 (short) S 1 2 3").is_none());
    }

    #[test]
    fn parse_proc_pid_io_extracts_read_and_write_bytes() {
        let io_content = "\
rchar: 999999
wchar: 888888
syscr: 42
syscw: 17
read_bytes: 1048576
write_bytes: 2097152
cancelled_write_bytes: 4096
";
        assert_eq!(parse_proc_pid_io(io_content), Some((1_048_576, 2_097_152)));
        assert_eq!(parse_proc_pid_io("read_bytes: 123\n"), None);
        assert_eq!(parse_proc_pid_io(""), None);
    }

    #[test]
    fn build_process_tree_orders_hierarchy_and_handles_orphans_and_cycles() {
        let mk = |pid: u32, ppid: u32, name: &str| MonitorProcessEntry {
            pid,
            ppid,
            name: name.to_string(),
            ..Default::default()
        };

        let entries = vec![
            mk(1, 0, "systemd"),
            mk(10, 1, "bash"),
            mk(20, 10, "cargo"),
            mk(30, 1, "tmux"),
            // Orphan whose ppid 999 is not in entries
            mk(40, 999, "orphan"),
            mk(41, 40, "orphan-child"),
            // Pure cycle 50 <-> 51
            mk(50, 51, "cycle-a"),
            mk(51, 50, "cycle-b"),
        ];

        let tree = build_process_tree(&entries);
        let summary: Vec<(u32, u16)> = tree.iter().map(|e| (e.pid, e.depth)).collect();
        assert_eq!(
            summary,
            vec![(1, 0), (10, 1), (20, 2), (30, 1), (40, 0), (41, 1), (50, 0), (51, 1),]
        );
    }

    #[test]
    fn parse_mountinfo_full_filters_pseudo_fs_and_unescapes_spaces() {
        let mountinfo = "\
22 1 0:21 / /proc rw,nosuid,nodev,noexec,relatime - proc proc rw
23 1 0:22 / /sys rw,nosuid,nodev,noexec,relatime - sysfs sysfs rw
24 1 0:5 / /dev rw,nosuid - devtmpfs devtmpfs rw
25 1 0:24 / /run rw,nosuid,nodev - tmpfs tmpfs rw
26 1 0:25 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw
48 1 259:2 / / rw,relatime shared:1 - btrfs /dev/nvme0n1p2 rw
49 48 259:1 / /boot\\040efi rw,relatime - vfat /dev/nvme0n1p1 rw
50 48 8:16 / /mnt/My\\040Drive rw,relatime - ext4 /dev/sdb1 rw
51 48 0:45 / /var/lib/docker/overlay2/abc/merged rw - overlay overlay rw
52 48 0:46 / /run/user/1000/gvfs rw - fuse.gvfsd-fuse gvfsd-fuse rw
";
        let parsed = parse_mountinfo_full(mountinfo);
        assert_eq!(
            parsed,
            vec![
                ("/dev/nvme0n1p2".to_string(), "/".to_string(), "btrfs".to_string()),
                ("/dev/nvme0n1p1".to_string(), "/boot efi".to_string(), "vfat".to_string()),
                ("/dev/sdb1".to_string(), "/mnt/My Drive".to_string(), "ext4".to_string()),
                (
                    "gvfsd-fuse".to_string(),
                    "/run/user/1000/gvfs".to_string(),
                    "fuse.gvfsd-fuse".to_string(),
                ),
            ]
        );
    }

    #[test]
    fn cpu_pct_irix_scales_by_core_count_vs_solaris() {
        // 125 process ticks out of 1000 total ticks across 8 cores = 12.5% Solaris, 100.0% Irix.
        let solaris = compute_process_cpu_pct(125, 1000, CpuPctMode::Solaris, 8);
        let irix = compute_process_cpu_pct(125, 1000, CpuPctMode::Irix, 8);
        assert!((solaris - 12.5).abs() < 0.01);
        assert!((irix - 100.0).abs() < 0.01);

        // 500 process ticks out of 1000 total ticks across 4 cores = 50.0% Solaris, 200.0% Irix.
        let solaris_multi = compute_process_cpu_pct(500, 1000, CpuPctMode::Solaris, 4);
        let irix_multi = compute_process_cpu_pct(500, 1000, CpuPctMode::Irix, 4);
        assert!((solaris_multi - 50.0).abs() < 0.01);
        assert!((irix_multi - 200.0).abs() < 0.01);

        // Collector integration check: monitor_mode populates monitor_processes & monitor_mounts,
        // and clears prev_proc_time on both set_monitor_mode(false) and set_full_mode(false).
        let mut collector = TelemetryCollector::new();
        collector.set_monitor_mode(true);
        let t0 = Instant::now();
        collector.sample(t0);
        collector.sample(t0 + Duration::from_secs(1));
        let self_pid = std::process::id();
        let self_proc = collector
            .monitor_processes()
            .iter()
            .find(|p| p.pid == self_pid)
            .expect("self pid in monitor_processes");
        assert!(!self_proc.user.is_empty());
        assert!(self_proc.starttime > 0);
        assert!(collector.prev_proc_time.is_some());
        assert!(!collector.monitor_mounts().is_empty());

        collector.set_monitor_mode(false);
        assert!(collector.monitor_processes().is_empty());
        assert!(collector.monitor_mounts().is_empty());
        assert!(collector.prev_proc_time.is_none());

        collector.set_full_mode(true);
        collector.sample(t0 + Duration::from_secs(2));
        assert!(collector.prev_proc_time.is_some());
        collector.set_full_mode(false);
        assert!(collector.prev_proc_time.is_none());
    }

    #[test]
    fn parse_proc_cmdline_joins_nul_separated_args() {
        assert_eq!(
            parse_proc_cmdline(b"/usr/bin/rustc\0--edition\02021\0"),
            "/usr/bin/rustc --edition 2021"
        );
        assert_eq!(parse_proc_cmdline(b""), "");
        assert_eq!(parse_proc_cmdline(b"\0\0"), "");
        assert_eq!(parse_proc_cmdline(b"foo\0bar \0 "), "foo bar");
        assert_eq!(parse_proc_cmdline(b"cmd\0\xff\0"), "cmd \u{FFFD}");
    }

    #[test]
    fn parse_proc_smaps_rollup_extracts_rss_pss_and_shared_bytes() {
        let smaps = "\
55930bcc4000-7ffea6706000 ---p 00000000 00:00 0                          [rollup]
Rss:                2224 kB
Pss:                 176 kB
Pss_Dirty:           120 kB
Shared_Clean:       2064 kB
Shared_Dirty:         16 kB
Private_Clean:        40 kB
Private_Dirty:       120 kB
";
        assert_eq!(
            parse_proc_smaps_rollup(smaps),
            (2224 * 1024, Some(176 * 1024), Some((2064 + 16) * 1024))
        );
        assert_eq!(parse_proc_smaps_rollup(""), (0, None, None));
        assert_eq!(parse_proc_smaps_rollup("Rss: 100 kB\n"), (100 * 1024, None, None));
    }

    #[test]
    fn read_process_details_reads_current_process_and_returns_none_for_invalid_pid() {
        assert_eq!(read_process_details(0), None);
        assert_eq!(read_process_details(u32::MAX), None);

        let self_pid = std::process::id();
        let details = read_process_details(self_pid).expect("current process details");
        assert_eq!(details.pid, self_pid);
        assert!(!details.cmdline.is_empty());
        assert!(details.open_fds.is_some_and(|n| n >= 3));
        assert!(details.rss_bytes > 0);
        assert!(details.pss_bytes.is_some());
        assert!(details.shared_bytes.is_some());
    }

    #[test]
    fn monitor_snapshot_populates_processes_and_mounts_in_monitor_mode() {
        let mut collector = TelemetryCollector::new();
        collector.set_monitor_mode(true);
        let t0 = Instant::now();
        collector.sample(t0);
        collector.sample(t0 + Duration::from_secs(1));

        let snap = collector.monitor_snapshot();
        assert_eq!(snap.base.cpu_history.len(), 2);
        assert!(!snap.per_core_history.is_empty());
        assert!(!snap.net_ifaces.is_empty());
        assert!(!snap.processes.is_empty());
        assert!(snap.processes.iter().any(|p| p.pid == std::process::id()));
        assert!(!snap.mounts.is_empty());

        collector.set_monitor_mode(false);
        let cleared = collector.monitor_snapshot();
        assert!(cleared.per_core_history.is_empty());
        assert!(cleared.ram_cache_history.is_empty());
        assert!(cleared.swap_history.is_empty());
        assert!(cleared.disk_devices.is_empty());
        assert!(cleared.net_ifaces.is_empty());
        assert!(cleared.processes.is_empty());
        assert!(cleared.mounts.is_empty());
    }

    #[test]
    fn monitor_mode_populates_ram_cache_and_swap_histories_and_clears_on_disable() {
        let mut collector = TelemetryCollector::new();
        collector.set_full_mode(true);
        let t0 = Instant::now();
        collector.sample(t0);
        let base_only = collector.monitor_snapshot();
        assert!(base_only.ram_cache_history.is_empty());
        assert!(base_only.swap_history.is_empty());

        collector.set_monitor_mode(true);
        for i in 1..=(HISTORY_LEN as u64 + 5) {
            collector.sample(t0 + Duration::from_secs(i));
        }

        let snap = collector.monitor_snapshot();
        assert_eq!(snap.ram_cache_history.len(), HISTORY_LEN);
        assert_eq!(snap.swap_history.len(), HISTORY_LEN);
        assert!(snap
            .ram_cache_history
            .iter()
            .all(|v| v.is_finite() && (0.0..=100.0).contains(v)));
        assert!(snap
            .swap_history
            .iter()
            .all(|v| v.is_finite() && (0.0..=100.0).contains(v)));

        if snap.base.ram_total_gb > 0.0 {
            let expected_cache =
                (snap.base.ram_cache_gb / snap.base.ram_total_gb * 100.0).clamp(0.0, 100.0);
            let actual_cache = snap.ram_cache_history.last().copied().unwrap_or(-1.0);
            assert!((actual_cache - expected_cache).abs() < 0.01);
        }
        let expected_swap = snap.base.swap_pct.clamp(0.0, 100.0);
        let actual_swap = snap.swap_history.last().copied().unwrap_or(-1.0);
        assert!((actual_swap - expected_swap).abs() < 0.01);

        collector.set_monitor_mode(false);
        let cleared = collector.monitor_snapshot();
        assert!(cleared.ram_cache_history.is_empty());
        assert!(cleared.swap_history.is_empty());
    }

    #[test]
    fn parse_psi_file_extracts_some_and_full_avg10() {
        let content = "\
some avg10=12.34 avg60=5.67 avg300=1.23 total=987654
full avg10=4.56 avg60=2.34 avg300=0.50 total=123456
";
        assert_eq!(parse_psi_file(content), (Some(12.34), Some(4.56)));
    }

    #[test]
    fn parse_psi_file_handles_cpu_without_full_and_malformed_lines() {
        let cpu_content = "some avg10=33.25 avg60=10.00 avg300=3.10 total=42000\n";
        assert_eq!(parse_psi_file(cpu_content), (Some(33.25), None));

        let malformed = "\
garbage line without key
other avg10=99.0
some avg10=not_a_float avg60=1.0
full avg10=-5.0
";
        assert_eq!(parse_psi_file(malformed), (None, None));
        assert_eq!(parse_psi_file(""), (None, None));
    }

    #[test]
    fn hw_throttle_delta_sets_flag_only_on_increase() {
        assert!(!hw_throttle_increased(None, None));
        assert!(!hw_throttle_increased(None, Some(10)));
        assert!(!hw_throttle_increased(Some(10), Some(10)));
        assert!(!hw_throttle_increased(Some(10), Some(9)));
        assert!(!hw_throttle_increased(Some(10), None));
        assert!(hw_throttle_increased(Some(10), Some(11)));
    }

    #[test]
    fn sample_top_process_for_caches_same_instant_in_light_mode() {
        let mut collector = TelemetryCollector::new();
        let t0 = Instant::now();
        collector.prime_process_baseline(t0);
        assert!(collector.last_top_proc_time.is_none());

        if let Some((&target_pid, slot)) = collector
            .proc_slots
            .iter_mut()
            .filter(|(_, s)| s.ticks > 0)
            .max_by_key(|(_, s)| s.ticks)
        {
            let target_ticks = slot.ticks;
            slot.ticks = 0;
            collector.prev_proc_cpu_total = Some(0);
            collector.prev_cpu_agg = Some(CpuTicks { total: target_ticks.max(1), idle: 0 });

            let t1 = t0 + Duration::from_secs(1);
            let first_entry = collector
                .sample_top_process_for(ProcessSort::Cpu, t1)
                .expect("top cpu process expected");
            let gen_after_first = collector.proc_generation;
            assert_eq!(collector.last_top_proc_time, Some(t1));
            if collector.proc_slots.contains_key(&target_pid) {
                assert!(first_entry.cpu_pct > 0.0);
            }

            let second_entry = collector
                .sample_top_process_for(ProcessSort::Cpu, t1)
                .expect("cached top cpu process expected");
            assert_eq!(collector.proc_generation, gen_after_first);
            assert_eq!(second_entry.pid, first_entry.pid);
            assert_eq!(second_entry.name, first_entry.name);
            assert_eq!(second_entry.cpu_pct, first_entry.cpu_pct);
            assert_eq!(second_entry.mem_pct, first_entry.mem_pct);
            assert_eq!(second_entry.rss_bytes, first_entry.rss_bytes);

            let mem_entry = collector.sample_top_process_for(ProcessSort::Memory, t1);
            assert_eq!(collector.proc_generation, gen_after_first);
            assert_eq!(
                mem_entry.as_ref().map(|e| e.pid),
                collector.last_top_mem.as_ref().map(|e| e.pid)
            );
        }
    }

    struct ThermalTempDir(PathBuf);

    impl ThermalTempDir {
        fn new(label: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("tema-telemetry-{label}-{}-{seq}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for ThermalTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn thermal_cache_discovers_hwmon_and_avoids_rescan() {
        let root = ThermalTempDir::new("hwmon-cache");
        let hwmon_root = root.0.join("hwmon");
        let thermal_root = root.0.join("thermal");
        let hwmon0 = hwmon_root.join("hwmon0");
        fs::create_dir_all(&hwmon0).unwrap();
        fs::create_dir_all(&thermal_root).unwrap();

        fs::write(hwmon0.join("name"), "k10temp\n").unwrap();
        fs::write(hwmon0.join("temp1_input"), "55000\n").unwrap();
        fs::write(hwmon0.join("temp1_crit"), "95000\n").unwrap();

        let mut collector = TelemetryCollector::new();
        assert!(collector.thermal_cache.is_none());

        let (temp1, crit1) = collector.read_cpu_temp_and_crit_cached(&hwmon_root, &thermal_root);
        assert_eq!(temp1, Some(55.0));
        assert_eq!(crit1, Some(95.0));
        assert_eq!(
            collector.thermal_cache,
            Some(Some(CachedThermalPaths {
                temp_path: hwmon0.join("temp1_input"),
                crit_path: Some(hwmon0.join("temp1_crit")),
                crit_fallback_path: None,
            }))
        );

        // Update temp1_input and remove `name` so a rescan would fail to match `k10temp`.
        fs::write(hwmon0.join("temp1_input"), "60000\n").unwrap();
        fs::remove_file(hwmon0.join("name")).unwrap();

        let (temp2, crit2) = collector.read_cpu_temp_and_crit_cached(&hwmon_root, &thermal_root);
        assert_eq!(temp2, Some(60.0));
        assert_eq!(crit2, Some(95.0));
    }

    #[test]
    fn thermal_cache_reprobes_on_sensor_removal_and_falls_back_to_thermal_zone() {
        let root = ThermalTempDir::new("thermal-fallback");
        let hwmon_root = root.0.join("hwmon");
        let thermal_root = root.0.join("thermal");
        let hwmon0 = hwmon_root.join("hwmon0");
        let tz0 = thermal_root.join("thermal_zone0");
        fs::create_dir_all(&hwmon0).unwrap();
        fs::create_dir_all(&tz0).unwrap();

        fs::write(hwmon0.join("name"), "coretemp\n").unwrap();
        fs::write(hwmon0.join("temp1_input"), "52000\n").unwrap();
        fs::write(hwmon0.join("temp1_max"), "100000\n").unwrap();

        let mut collector = TelemetryCollector::new();
        let (temp1, crit1) = collector.read_cpu_temp_and_crit_cached(&hwmon_root, &thermal_root);
        assert_eq!(temp1, Some(52.0));
        assert_eq!(crit1, Some(100.0));

        // Remove hwmon0/temp1_input and add thermal_zone0/temp (+ critical trip point).
        fs::remove_file(hwmon0.join("temp1_input")).unwrap();
        fs::write(tz0.join("temp"), "48000\n").unwrap();

        let (temp2, crit2) = collector.read_cpu_temp_and_crit_cached(&hwmon_root, &thermal_root);
        assert_eq!(temp2, Some(48.0));
        assert_eq!(crit2, None);
        assert_eq!(
            collector.thermal_cache,
            Some(Some(CachedThermalPaths {
                temp_path: tz0.join("temp"),
                crit_path: None,
                crit_fallback_path: None,
            }))
        );

        // Verify thermal_zone removal caches `Some(None)` and stops probing on subsequent reads.
        fs::remove_file(tz0.join("temp")).unwrap();
        let (temp3, crit3) = collector.read_cpu_temp_and_crit_cached(&hwmon_root, &thermal_root);
        assert_eq!(temp3, None);
        assert_eq!(crit3, None);
        assert_eq!(collector.thermal_cache, Some(None));

        // Even if a sensor later appears, `Some(None)` skips scanning `/sys`.
        fs::write(tz0.join("temp"), "49000\n").unwrap();
        let (temp4, crit4) = collector.read_cpu_temp_and_crit_cached(&hwmon_root, &thermal_root);
        assert_eq!(temp4, None);
        assert_eq!(crit4, None);
    }

    #[test]
    fn hw_throttle_paths_are_discovered_once_and_summed_from_cache() {
        let root = ThermalTempDir::new("hw-throttle-cache");
        let cpu0_tt = root.0.join("cpu0/thermal_throttle");
        let cpu1_tt = root.0.join("cpu1/thermal_throttle");
        let cpufreq_tt = root.0.join("cpufreq/thermal_throttle");
        fs::create_dir_all(&cpu0_tt).unwrap();
        fs::create_dir_all(&cpu1_tt).unwrap();
        fs::create_dir_all(&cpufreq_tt).unwrap();

        fs::write(cpu0_tt.join("package_throttle_count"), "10\n").unwrap();
        fs::write(cpu0_tt.join("core_throttle_count"), "5\n").unwrap();
        fs::write(cpu1_tt.join("core_throttle_count"), "3\n").unwrap();
        fs::write(cpufreq_tt.join("package_throttle_count"), "999\n").unwrap();

        let mut collector = TelemetryCollector::new();
        assert!(collector.throttle_cache.is_none());

        assert_eq!(collector.read_hw_throttle_count_cached(&root.0), Some(18));
        assert_eq!(collector.throttle_cache.as_ref().map(Vec::len), Some(3));

        // Add cpu2 (should not be discovered because cache is populated) and update cpu0.
        let cpu2_tt = root.0.join("cpu2/thermal_throttle");
        fs::create_dir_all(&cpu2_tt).unwrap();
        fs::write(cpu2_tt.join("core_throttle_count"), "100\n").unwrap();
        fs::write(cpu0_tt.join("core_throttle_count"), "7\n").unwrap();

        assert_eq!(collector.read_hw_throttle_count_cached(&root.0), Some(20));

        // Empty cpu root caches empty vec and returns None without rescanning.
        let empty_root = ThermalTempDir::new("hw-throttle-empty");
        let mut empty_collector = TelemetryCollector::new();
        assert_eq!(empty_collector.read_hw_throttle_count_cached(&empty_root.0), None);
        assert_eq!(empty_collector.throttle_cache, Some(Vec::new()));
        let new_cpu0_tt = empty_root.0.join("cpu0/thermal_throttle");
        fs::create_dir_all(&new_cpu0_tt).unwrap();
        fs::write(new_cpu0_tt.join("core_throttle_count"), "42\n").unwrap();
        assert_eq!(empty_collector.read_hw_throttle_count_cached(&empty_root.0), None);
    }

    #[test]
    fn sample_with_mask_skips_disabled_psi_and_throttle_while_full_mode_reads_all() {
        let mut collector = TelemetryCollector::new();
        collector.snapshot.psi = PsiMetrics {
            cpu_some_avg10: Some(12.3),
            mem_some_avg10: Some(4.5),
            mem_full_avg10: Some(1.2),
            io_some_avg10: Some(0.8),
        };
        collector.snapshot.hw_thermal_throttling = true;
        collector.prev_hw_throttle_count = Some(42);
        collector.last_mem_total_kib = 123_456;
        collector.snapshot.ram_pct = 37.5;
        collector.snapshot.temp_c = Some(55.0);

        let t0 = Instant::now();
        let all_off = BasicSampleMask {
            cpu: false,
            memory: false,
            temp: false,
            net: false,
            psi: false,
            hw_throttle: false,
        };
        collector.sample_with_mask(t0, all_off);

        assert_eq!(collector.snapshot.psi, PsiMetrics::default());
        assert!(!collector.snapshot.hw_thermal_throttling);
        assert_eq!(collector.prev_hw_throttle_count, Some(42));
        assert!(collector.throttle_cache.is_none());
        assert!(collector.thermal_cache.is_none());
        assert_eq!(collector.last_mem_total_kib, 123_456);
        assert_eq!(collector.snapshot.ram_pct, 37.5);
        assert_eq!(collector.snapshot.temp_c, Some(55.0));
        assert!(collector.prev_cpu_agg.is_none());
        assert!(collector.prev_net.is_none());

        // Full mode overrides the mask to BasicSampleMask::ALL.
        collector.set_full_mode(true);
        collector.sample_with_mask(t0 + Duration::from_secs(1), all_off);
        assert!(collector.prev_cpu_agg.is_some());
        assert!(collector.last_mem_total_kib > 0 && collector.last_mem_total_kib != 123_456);
        assert!(collector.prev_net.is_some());
        assert!(collector.throttle_cache.is_some());
        assert!(collector.thermal_cache.is_some());
        assert!(!collector.snapshot().per_core_pct.is_empty());
    }
}
