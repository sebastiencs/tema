use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub const DDC_I2C_ADDR: u16 = 0x37;
pub const DDC_HOST_ADDR: u8 = 0x51;
pub const DDC_VCP_LUMINANCE: u8 = 0x10;
pub const DDC_PACING_MS: u64 = 40;
pub const DDC_MAX_RETRIES: usize = 2;
pub const DDC_PERMISSION_HINT: &str = "DDC unavailable (add user to `i2c` group)";

const EDID_I2C_ADDR: u16 = 0x50;
const EDID_BLOCK_LEN: usize = 128;
const I2C_RDWR: libc::Ioctl = 0x0707 as libc::Ioctl;
const I2C_M_RD: u16 = 0x0001;

#[repr(C)]
struct I2cMsg {
    addr: u16,
    flags: u16,
    len: u16,
    buf: *mut u8,
}

#[repr(C)]
struct I2cRdwrIoctlData {
    msgs: *mut I2cMsg,
    nmsgs: u32,
}

/// Returns `true` when the DRM/Wayland connector name identifies a built-in laptop/tablet panel.
pub fn is_internal_connector(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("edp-") || lower.starts_with("lvds-") || lower.starts_with("dsi-")
}

/// Returns `true` when `o` is a non-virtual, non-internal physical output.
pub fn is_external_physical_output(o: &tema_ipc::Output) -> bool {
    !(o.make == "tema" && o.model == "virtual") && !is_internal_connector(&o.name)
}

/// Human-readable display label for an external output (`o.model` when non-empty, else `o.name`).
pub fn external_output_label(o: &tema_ipc::Output) -> String {
    let model = o.model.trim();
    if model.is_empty() {
        o.name.clone()
    } else {
        model.to_string()
    }
}

/// Discovered external DDC/CI-capable monitor and its latest brightness state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DdcDisplay {
    pub connector: String,
    pub label: String,
    pub i2c_bus: u32,
    pub current: u16,
    pub max_value: u16,
    pub percent: u8,
}

/// Thread-safe snapshot of discovered external DDC displays and `/dev/i2c-*` permission status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DdcSnapshot {
    pub displays: Vec<DdcDisplay>,
    pub permission_denied: bool,
    pub permission_hint: Option<String>,
}

/// External physical output descriptor passed into [`DdcRuntime::rediscover`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalOutputHint {
    pub connector: String,
    pub label: String,
}

/// Commands processed by the background [`DdcRuntime`] worker thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DdcCommand {
    Rediscover(Vec<ExternalOutputHint>),
    SetBrightnessPct { connector: String, percent: u8 },
    Shutdown,
}

/// Normalizes a raw DDC/CI VCP value `[0..=max_value]` into `[0..=100]` percent.
pub fn normalize_to_percent(current: u16, max_value: u16) -> u8 {
    if max_value == 0 {
        return 0;
    }
    ((current.min(max_value) as f32 / max_value as f32) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u8
}

/// Converts a percentage `[0..=100]` into a raw DDC/CI value `[0..=max_value]`.
pub fn denormalize_from_percent(percent: u8, max_value: u16) -> u16 {
    ((percent.min(100) as f32 / 100.0) * max_value as f32)
        .round()
        .clamp(0.0, max_value as f32) as u16
}

/// Computes the DDC/CI XOR checksum over `bytes` starting from `seed`.
pub fn ddc_xor_checksum(seed: u8, bytes: &[u8]) -> u8 {
    bytes.iter().fold(seed, |acc, &b| acc ^ b)
}

/// Encodes a DDC/CI Get VCP Feature command packet for `vcp` (with `0x6E` write-address seed).
pub fn encode_vcp_get(vcp: u8) -> [u8; 5] {
    let payload = [DDC_HOST_ADDR, 0x82, 0x01, vcp];
    let chk = ddc_xor_checksum(0x6E, &payload);
    [payload[0], payload[1], payload[2], payload[3], chk]
}

/// Encodes a DDC/CI Set VCP Feature command packet for `(vcp, value)` (with `0x6E` seed).
pub fn encode_vcp_set(vcp: u8, value: u16) -> [u8; 7] {
    let payload = [DDC_HOST_ADDR, 0x84, 0x03, vcp, (value >> 8) as u8, value as u8];
    let chk = ddc_xor_checksum(0x6E, &payload);
    [payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], chk]
}

/// Validates and decodes a DDC/CI VCP Feature Reply buffer into `(current, max_value)`.
pub fn decode_vcp_reply(buf: &[u8], expected_vcp: u8) -> Result<(u16, u16), &'static str> {
    if buf.len() < 11 {
        return Err("ddc reply too short");
    }
    if buf[0] != 0x6E {
        return Err("unexpected ddc source address");
    }
    let payload_len = (buf[1] & 0x7F) as usize;
    if payload_len < 8 {
        return Err("ddc vcp reply payload too short");
    }
    let chk_idx = 2 + payload_len;
    if chk_idx >= buf.len() {
        return Err("ddc vcp reply truncated");
    }
    if buf[2] != 0x02 {
        return Err("unexpected ddc reply opcode");
    }
    if buf[3] != 0x00 {
        return Err("ddc vcp reply returned error code");
    }
    if buf[4] != expected_vcp {
        return Err("ddc vcp reply code mismatch");
    }
    let expected_chk = ddc_xor_checksum(0x50, &buf[..chk_idx]);
    if buf[chk_idx] != expected_chk {
        return Err("ddc checksum mismatch");
    }
    let max_value = u16::from_be_bytes([buf[6], buf[7]]);
    let current = u16::from_be_bytes([buf[8], buf[9]]);
    Ok((current, max_value))
}

/// Returns `true` when a sysfs PCI `class` string represents a display controller (`0x03xxxx`).
pub fn is_gpu_i2c_adapter_class(pci_class_str: &str) -> bool {
    let trimmed = pci_class_str.trim();
    trimmed.starts_with("0x03") || trimmed.starts_with("0X03")
}

fn parse_i2c_bus_name(name: &str) -> Option<u32> {
    name.strip_prefix("i2c-")?.parse::<u32>().ok()
}

fn read_pci_class_for_i2c_device(entry_path: &Path) -> Option<String> {
    fs::read_to_string(entry_path.join("device/class"))
        .or_else(|_| fs::read_to_string(entry_path.join("device/../class")))
        .ok()
}

/// Lists Linux `/dev/i2c-<N>` bus numbers whose parent PCI device is a GPU/display controller (`0x03`).
pub fn list_gpu_i2c_buses_in(sysfs_root: &Path) -> Vec<u32> {
    let devices_dir = sysfs_root.join("bus/i2c/devices");
    let Ok(entries) = fs::read_dir(&devices_dir) else {
        return Vec::new();
    };
    let mut buses = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(bus) = parse_i2c_bus_name(name) else {
            continue;
        };
        let Some(class_str) = read_pci_class_for_i2c_device(&entry.path()) else {
            continue;
        };
        if is_gpu_i2c_adapter_class(&class_str) {
            buses.push(bus);
        }
    }
    buses.sort_unstable();
    buses.dedup();
    buses
}

fn drm_connector_dirs(sysfs_root: &Path, connector: &str) -> Vec<PathBuf> {
    let drm_dir = sysfs_root.join("class/drm");
    let Ok(entries) = fs::read_dir(&drm_dir) else {
        return Vec::new();
    };
    let mut matched = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some((card_part, rest)) = name.split_once('-') else {
            continue;
        };
        let Some(card_digits) = card_part.strip_prefix("card") else {
            continue;
        };
        if card_digits.is_empty() || !card_digits.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if rest == connector {
            matched.push((name.to_string(), entry.path()));
        }
    }
    matched.sort_by(|a, b| a.0.cmp(&b.0));
    matched.into_iter().map(|(_, p)| p).collect()
}

fn sorted_dir_entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            out.push((name.to_string(), entry.path()));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Discovers all candidate `/dev/i2c-<N>` bus numbers for a DRM `connector` under `sysfs_root`
/// in priority order (deduplicated):
/// 1. Direct `{sysfs_root}/class/drm/card*-{connector}/i2c-*` (e.g. AMDGPU DisplayPort AUX bus)
///    and `{sysfs_root}/class/drm/card*-{connector}/drm_dp_aux*/i2c-*` entries.
/// 2. `{sysfs_root}/class/drm/card*-{connector}/ddc` symlink target (`i2c-<N>`).
/// 3. EDID match against `{sysfs_root}/class/drm/card*-{connector}/edid` across GPU-filtered
///    buses from [`list_gpu_i2c_buses_in`].
pub fn discover_i2c_buses_in<F>(
    sysfs_root: &Path,
    connector: &str,
    mut read_bus_edid: F,
) -> Vec<u32>
where
    F: FnMut(u32) -> Option<Vec<u8>>,
{
    let conn_dirs = drm_connector_dirs(sysfs_root, connector);
    if conn_dirs.is_empty() {
        return Vec::new();
    }

    let mut candidates = Vec::new();
    fn push_unique(candidates: &mut Vec<u32>, bus: u32) {
        if !candidates.contains(&bus) {
            candidates.push(bus);
        }
    }

    // Stage 1: direct `ddc` symlink under card*-{connector}/ddc (HDMI/DVI hw bus).
    for conn_dir in &conn_dirs {
        let ddc_path = conn_dir.join("ddc");
        if let Ok(target) = fs::read_link(&ddc_path) {
            if let Some(bus) = target
                .file_name()
                .and_then(|f| f.to_str())
                .and_then(parse_i2c_bus_name)
            {
                push_unique(&mut candidates, bus);
            }
        }
    }

    // Stage 2: DisplayPort / MST / USB-C direct `i2c-*` child (e.g. AMDGPU DM aux hw bus)
    // and `drm_dp_aux*/i2c-*`.
    for conn_dir in &conn_dirs {
        for (name, child_path) in sorted_dir_entries(conn_dir) {
            if let Some(bus) = parse_i2c_bus_name(&name) {
                push_unique(&mut candidates, bus);
            } else if name.starts_with("drm_dp_aux") {
                for (sub_name, _) in sorted_dir_entries(&child_path) {
                    if let Some(bus) = parse_i2c_bus_name(&sub_name) {
                        push_unique(&mut candidates, bus);
                    }
                }
            }
        }
    }

    if !candidates.is_empty() {
        return candidates;
    }

    // Stage 3: EDID comparison across PCI display-class (0x03) I2C buses only.
    let Some(connector_edid) = conn_dirs.iter().find_map(|conn_dir| {
        let bytes = fs::read(conn_dir.join("edid")).ok()?;
        (bytes.len() >= EDID_BLOCK_LEN).then_some(bytes)
    }) else {
        return candidates;
    };
    let expected_edid = &connector_edid[..EDID_BLOCK_LEN];

    for bus in list_gpu_i2c_buses_in(sysfs_root) {
        if let Some(bus_edid) = read_bus_edid(bus) {
            if bus_edid.len() >= EDID_BLOCK_LEN && &bus_edid[..EDID_BLOCK_LEN] == expected_edid {
                push_unique(&mut candidates, bus);
            }
        }
    }

    candidates
}

/// Discovers the primary `/dev/i2c-<N>` bus number for a DRM `connector` under `sysfs_root`.
pub fn discover_i2c_bus_in<F>(sysfs_root: &Path, connector: &str, read_bus_edid: F) -> Option<u32>
where
    F: FnMut(u32) -> Option<Vec<u8>>,
{
    discover_i2c_buses_in(sysfs_root, connector, read_bus_edid)
        .into_iter()
        .next()
}

/// Discovers the `/dev/i2c-<N>` bus number for a DRM `connector` under `/sys`.
pub fn discover_i2c_bus(connector: &str) -> Option<u32> {
    discover_i2c_bus_in(Path::new("/sys"), connector, read_i2c_edid)
}

fn open_i2c_dev(bus: u32) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!("/dev/i2c-{bus}"))
}

fn i2c_rdwr(fd: RawFd, msgs: &mut [I2cMsg]) -> io::Result<()> {
    let mut data = I2cRdwrIoctlData { msgs: msgs.as_mut_ptr(), nmsgs: msgs.len() as u32 };
    // SAFETY: `fd` is an open `/dev/i2c-*` descriptor and `data` points to `msgs` for the ioctl call.
    let rc = unsafe { libc::ioctl(fd, I2C_RDWR, &mut data) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn read_i2c_edid_result(bus: u32) -> io::Result<Vec<u8>> {
    let file = open_i2c_dev(bus)?;
    let mut offset = [0u8; 1];
    let mut edid = vec![0u8; EDID_BLOCK_LEN];
    let mut msgs = [
        I2cMsg {
            addr: EDID_I2C_ADDR,
            flags: 0,
            len: 1,
            buf: offset.as_mut_ptr(),
        },
        I2cMsg {
            addr: EDID_I2C_ADDR,
            flags: I2C_M_RD,
            len: edid.len() as u16,
            buf: edid.as_mut_ptr(),
        },
    ];
    i2c_rdwr(file.as_raw_fd(), &mut msgs)?;
    Ok(edid)
}

/// Reads the 128-byte base EDID block from 7-bit address `0x50` on `/dev/i2c-{bus}`.
pub fn read_i2c_edid(bus: u32) -> Option<Vec<u8>> {
    read_i2c_edid_result(bus).ok()
}

fn ddc_get_vcp(fd: RawFd, vcp: u8) -> Result<(u16, u16), String> {
    let pacing = Duration::from_millis(DDC_PACING_MS);
    let mut last_err = String::new();

    for attempt in 0..=DDC_MAX_RETRIES {
        if attempt > 0 {
            thread::sleep(pacing);
        }
        let mut cmd = encode_vcp_get(vcp);
        let mut write_msg = [I2cMsg {
            addr: DDC_I2C_ADDR,
            flags: 0,
            len: cmd.len() as u16,
            buf: cmd.as_mut_ptr(),
        }];
        if let Err(err) = i2c_rdwr(fd, &mut write_msg) {
            last_err = format!("i2c write failed: {err}");
            continue;
        }

        thread::sleep(pacing);

        let mut reply = [0u8; 12];
        let mut read_msg = [I2cMsg {
            addr: DDC_I2C_ADDR,
            flags: I2C_M_RD,
            len: reply.len() as u16,
            buf: reply.as_mut_ptr(),
        }];
        if let Err(err) = i2c_rdwr(fd, &mut read_msg) {
            last_err = format!("i2c read failed: {err}");
            continue;
        }

        match decode_vcp_reply(&reply, vcp) {
            Ok(vals) => return Ok(vals),
            Err(err) => last_err = err.to_string(),
        }
    }

    Err(last_err)
}

fn ddc_set_vcp(fd: RawFd, vcp: u8, value: u16) -> Result<(), String> {
    let pacing = Duration::from_millis(DDC_PACING_MS);
    let mut last_err = String::new();

    for attempt in 0..=DDC_MAX_RETRIES {
        if attempt > 0 {
            thread::sleep(pacing);
        }
        let mut cmd = encode_vcp_set(vcp, value);
        let mut write_msg = [I2cMsg {
            addr: DDC_I2C_ADDR,
            flags: 0,
            len: cmd.len() as u16,
            buf: cmd.as_mut_ptr(),
        }];
        match i2c_rdwr(fd, &mut write_msg) {
            Ok(()) => {
                thread::sleep(pacing);
                return Ok(());
            }
            Err(err) => {
                last_err = format!("i2c write failed: {err}");
            }
        }
    }

    Err(last_err)
}

fn create_wakeup_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element output buffer for `pipe2`.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe2` succeeded and returned two valid, distinct open file descriptors.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn notify_wakeup(write_fd: Option<&OwnedFd>) {
    let Some(fd) = write_fd else {
        return;
    };
    let byte = [1u8; 1];
    loop {
        // SAFETY: `fd` is an open write pipe end and `byte` is a 1-byte buffer.
        let rc = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if rc >= 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break;
    }
}

struct DdcWorker {
    cmd_tx: mpsc::Sender<DdcCommand>,
    thread: Option<JoinHandle<()>>,
}

/// Non-blocking background DDC/CI worker with coalesced per-display brightness writes
/// and a `poll()`-compatible wakeup pipe.
pub struct DdcRuntime {
    snapshot: Arc<Mutex<DdcSnapshot>>,
    worker: Mutex<Option<DdcWorker>>,
    wakeup_read_fd: OnceLock<OwnedFd>,
    wakeup_closed: AtomicBool,
}

impl DdcRuntime {
    /// Creates an idle [`DdcRuntime`] without spawning any pipes or worker threads until needed.
    pub fn start() -> Self {
        Self {
            snapshot: Arc::new(Mutex::new(DdcSnapshot::default())),
            worker: Mutex::new(None),
            wakeup_read_fd: OnceLock::new(),
            wakeup_closed: AtomicBool::new(false),
        }
    }

    fn ensure_worker_locked<'a>(&self, guard: &'a mut Option<DdcWorker>) -> Option<&'a DdcWorker> {
        if guard.is_none() {
            let (wakeup_read_fd, wakeup_write_fd) = match create_wakeup_pipe() {
                Ok((r, w)) => (Some(r), Some(w)),
                Err(err) => {
                    log::warn!("failed to create ddc wakeup pipe2: {err}");
                    (None, None)
                }
            };
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let snap_bg = Arc::clone(&self.snapshot);
            let handle = match thread::Builder::new()
                .name("tema-ddc".into())
                .spawn(move || run_ddc_worker(snap_bg, wakeup_write_fd, cmd_rx))
            {
                Ok(handle) => handle,
                Err(err) => {
                    log::warn!("failed to spawn tema-ddc thread: {err}");
                    return None;
                }
            };
            if let Some(read_fd) = wakeup_read_fd {
                let _ = self.wakeup_read_fd.set(read_fd);
            }
            *guard = Some(DdcWorker { cmd_tx, thread: Some(handle) });
        }
        guard.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn is_started(&self) -> bool {
        self.worker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    /// Returns a cloned snapshot of discovered external DDC displays and permission state.
    pub fn snapshot(&self) -> DdcSnapshot {
        self.snapshot
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    /// Returns the read end of the wakeup pipe for `poll()` registration, or `None` if closed or unstarted.
    pub fn wakeup_fd(&self) -> Option<RawFd> {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return None;
        }
        self.wakeup_read_fd.get().map(AsRawFd::as_raw_fd)
    }

    /// Drains any pending bytes from the wakeup pipe, returning `true` if data was read.
    pub fn drain_wakeup(&self) -> bool {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return false;
        }
        let Some(fd) = self.wakeup_read_fd.get() else {
            return false;
        };
        let mut buf = [0u8; 64];
        let mut drained = false;
        loop {
            // SAFETY: `fd` is open and `buf` is valid for `buf.len()` bytes.
            let rc = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if rc > 0 {
                drained = true;
                continue;
            }
            if rc == 0 {
                self.wakeup_closed.store(true, Ordering::Release);
                break;
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => break,
                _ => break,
            }
        }
        drained
    }

    /// Triggers asynchronous sysfs discovery and VCP `0x10` probing for `outputs`.
    pub fn rediscover(&self, outputs: Vec<ExternalOutputHint>) {
        let mut guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        if outputs.is_empty() && guard.is_none() {
            return;
        }
        if let Some(worker) = self.ensure_worker_locked(&mut guard) {
            let _ = worker.cmd_tx.send(DdcCommand::Rediscover(outputs));
        }
    }

    /// Queues a coalesced brightness update (`0..=100`) for `connector`.
    pub fn set_brightness_pct(&self, connector: String, percent: u8) {
        let mut guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(worker) = self.ensure_worker_locked(&mut guard) {
            let _ = worker
                .cmd_tx
                .send(DdcCommand::SetBrightnessPct { connector, percent: percent.min(100) });
        }
    }
}

impl Drop for DdcRuntime {
    fn drop(&mut self) {
        let mut guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(mut worker) = guard.take() {
            let _ = worker.cmd_tx.send(DdcCommand::Shutdown);
            if let Some(handle) = worker.thread.take() {
                let _ = handle.join();
            }
        }
    }
}

fn run_ddc_worker(
    snapshot: Arc<Mutex<DdcSnapshot>>,
    wakeup_write: Option<OwnedFd>,
    cmd_rx: mpsc::Receiver<DdcCommand>,
) {
    let mut logged_eacces = false;
    let mut bus_map: HashMap<String, (u32, u16)> = HashMap::new();

    while let Ok(first_cmd) = cmd_rx.recv() {
        let mut pending_sets: HashMap<String, u8> = HashMap::new();
        let mut latest_rediscover: Option<Vec<ExternalOutputHint>> = None;

        let mut ingest = |cmd: DdcCommand| -> bool {
            match cmd {
                DdcCommand::Shutdown => return true,
                DdcCommand::Rediscover(outputs) => {
                    latest_rediscover = Some(outputs);
                }
                DdcCommand::SetBrightnessPct { connector, percent } => {
                    pending_sets.insert(connector, percent.min(100));
                }
            }
            false
        };

        if ingest(first_cmd) {
            break;
        }
        while let Ok(cmd) = cmd_rx.try_recv() {
            if ingest(cmd) {
                return;
            }
        }

        if let Some(outputs) = latest_rediscover {
            let mut displays = Vec::new();
            let mut saw_eacces = false;
            let mut new_bus_map = HashMap::new();

            for hint in outputs {
                let candidate_buses =
                    discover_i2c_buses_in(Path::new("/sys"), &hint.connector, |b| {
                        match read_i2c_edid_result(b) {
                            Ok(edid) => Some(edid),
                            Err(err) => {
                                if err.kind() == io::ErrorKind::PermissionDenied {
                                    saw_eacces = true;
                                }
                                None
                            }
                        }
                    });
                for i2c_bus in candidate_buses {
                    match open_i2c_dev(i2c_bus) {
                        Ok(file) => match ddc_get_vcp(file.as_raw_fd(), DDC_VCP_LUMINANCE) {
                            Ok((current, max_value)) if max_value > 0 => {
                                let percent = normalize_to_percent(current, max_value);
                                new_bus_map.insert(hint.connector.clone(), (i2c_bus, max_value));
                                displays.push(DdcDisplay {
                                    connector: hint.connector.clone(),
                                    label: hint.label.clone(),
                                    i2c_bus,
                                    current,
                                    max_value,
                                    percent,
                                });
                                break;
                            }
                            Ok(_) => {
                                log::debug!(
                                    "DDC/CI on {} (/dev/i2c-{}) reported max_value=0; skipping",
                                    hint.connector,
                                    i2c_bus
                                );
                            }
                            Err(err) => {
                                log::debug!(
                                    "DDC/CI probe failed on {} (/dev/i2c-{}): {err}",
                                    hint.connector,
                                    i2c_bus
                                );
                            }
                        },
                        Err(err) => {
                            if err.kind() == io::ErrorKind::PermissionDenied {
                                saw_eacces = true;
                            } else {
                                log::debug!(
                                    "failed to open /dev/i2c-{} for {}: {err}",
                                    i2c_bus,
                                    hint.connector
                                );
                            }
                        }
                    }
                }
            }

            bus_map = new_bus_map;
            if saw_eacces && !logged_eacces {
                log::warn!("{DDC_PERMISSION_HINT}");
                logged_eacces = true;
            }
            let new_snap = DdcSnapshot {
                displays,
                permission_denied: saw_eacces,
                permission_hint: if saw_eacces {
                    Some(DDC_PERMISSION_HINT.to_string())
                } else {
                    None
                },
            };
            let changed = {
                let mut guard = snapshot.lock().unwrap_or_else(|p| p.into_inner());
                if *guard != new_snap {
                    *guard = new_snap;
                    true
                } else {
                    false
                }
            };
            if changed {
                notify_wakeup(wakeup_write.as_ref());
            }
        }

        if !pending_sets.is_empty() {
            let changed = {
                let mut guard = snapshot.lock().unwrap_or_else(|p| p.into_inner());
                let mut updated = false;
                for display in &mut guard.displays {
                    if let Some(&target_pct) = pending_sets.get(&display.connector) {
                        let raw = denormalize_from_percent(target_pct, display.max_value);
                        if display.percent != target_pct || display.current != raw {
                            display.percent = target_pct;
                            display.current = raw;
                            updated = true;
                        }
                    }
                }
                updated
            };
            if changed {
                notify_wakeup(wakeup_write.as_ref());
            }

            let mut connectors: Vec<String> = pending_sets.keys().cloned().collect();
            connectors.sort();
            for connector in connectors {
                let target_pct = pending_sets[&connector];
                let Some(&(i2c_bus, max_value)) = bus_map.get(&connector) else {
                    continue;
                };
                let raw = denormalize_from_percent(target_pct, max_value);
                match open_i2c_dev(i2c_bus) {
                    Ok(file) => {
                        if let Err(err) = ddc_set_vcp(file.as_raw_fd(), DDC_VCP_LUMINANCE, raw) {
                            log::debug!(
                                "DDC/CI set brightness failed on {} (/dev/i2c-{}): {err}",
                                connector,
                                i2c_bus
                            );
                        }
                    }
                    Err(err) => {
                        if err.kind() == io::ErrorKind::PermissionDenied {
                            if !logged_eacces {
                                log::warn!("{DDC_PERMISSION_HINT}");
                                logged_eacces = true;
                            }
                            let changed = {
                                let mut guard = snapshot.lock().unwrap_or_else(|p| p.into_inner());
                                if !guard.permission_denied || guard.permission_hint.is_none() {
                                    guard.permission_denied = true;
                                    guard.permission_hint = Some(DDC_PERMISSION_HINT.to_string());
                                    true
                                } else {
                                    false
                                }
                            };
                            if changed {
                                notify_wakeup(wakeup_write.as_ref());
                            }
                        } else {
                            log::debug!(
                                "failed to open /dev/i2c-{} for {}: {err}",
                                i2c_bus,
                                connector
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        std::{os::unix::fs::symlink, sync::atomic::AtomicU64},
    };

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("tema-ddc-{label}-{}-{seq}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn build_vcp_reply(
        src: u8,
        len_byte: u8,
        opcode: u8,
        result_code: u8,
        vcp: u8,
        vcp_type: u8,
        max_value: u16,
        current: u16,
        trailing: Option<u8>,
    ) -> Vec<u8> {
        let mut buf = vec![
            src,
            len_byte,
            opcode,
            result_code,
            vcp,
            vcp_type,
            (max_value >> 8) as u8,
            max_value as u8,
            (current >> 8) as u8,
            current as u8,
        ];
        let chk = ddc_xor_checksum(0x50, &buf);
        buf.push(chk);
        if let Some(extra) = trailing {
            buf.push(extra);
        }
        buf
    }

    #[test]
    fn vcp_get_set_encoding_and_reply_decoding_verify_checksums() {
        let get_pkt = encode_vcp_get(DDC_VCP_LUMINANCE);
        assert_eq!(get_pkt[..4], [0x51, 0x82, 0x01, 0x10]);
        assert_eq!(get_pkt[4], 0x6E ^ 0x51 ^ 0x82 ^ 0x01 ^ 0x10);

        let set_pkt = encode_vcp_set(DDC_VCP_LUMINANCE, 0x012C);
        assert_eq!(set_pkt[..6], [0x51, 0x84, 0x03, 0x10, 0x01, 0x2C]);
        assert_eq!(set_pkt[6], 0x6E ^ 0x51 ^ 0x84 ^ 0x03 ^ 0x10 ^ 0x01 ^ 0x2C);

        // Exact 11-byte reply (payload_len = 8, checksum at index 10).
        let exact = build_vcp_reply(0x6E, 0x88, 0x02, 0x00, 0x10, 0x00, 255, 128, None);
        assert_eq!(exact.len(), 11);
        assert_eq!(decode_vcp_reply(&exact, 0x10), Ok((128, 255)));

        // 12-byte I2C read with trailing garbage byte: must verify checksum at buf[2 + payload_len] = buf[10].
        let padded = build_vcp_reply(0x6E, 0x88, 0x02, 0x00, 0x10, 0x00, 100, 75, Some(0xFF));
        assert_eq!(padded.len(), 12);
        assert_eq!(decode_vcp_reply(&padded, 0x10), Ok((75, 100)));

        // Corrupted checksum fails.
        let mut bad_chk = padded.clone();
        bad_chk[10] ^= 0x01;
        assert!(decode_vcp_reply(&bad_chk, 0x10).is_err());

        // Wrong VCP fails.
        assert!(decode_vcp_reply(&exact, 0x12).is_err());

        // Non-zero error code fails.
        let err_reply = build_vcp_reply(0x6E, 0x88, 0x02, 0x01, 0x10, 0x00, 100, 50, None);
        assert!(decode_vcp_reply(&err_reply, 0x10).is_err());

        // Wrong opcode fails.
        let bad_op = build_vcp_reply(0x6E, 0x88, 0x04, 0x00, 0x10, 0x00, 100, 50, None);
        assert!(decode_vcp_reply(&bad_op, 0x10).is_err());

        // Wrong source address fails.
        let bad_src = build_vcp_reply(0x51, 0x88, 0x02, 0x00, 0x10, 0x00, 100, 50, None);
        assert!(decode_vcp_reply(&bad_src, 0x10).is_err());

        // Short / truncated payload fails.
        assert!(decode_vcp_reply(&exact[..10], 0x10).is_err());
        let short_len = build_vcp_reply(0x6E, 0x87, 0x02, 0x00, 0x10, 0x00, 100, 50, None);
        assert!(decode_vcp_reply(&short_len, 0x10).is_err());
    }

    #[test]
    fn normalize_and_denormalize_handle_100_255_and_zero_max() {
        assert_eq!(normalize_to_percent(0, 0), 0);
        assert_eq!(normalize_to_percent(50, 0), 0);
        assert_eq!(denormalize_from_percent(50, 0), 0);

        assert_eq!(normalize_to_percent(0, 100), 0);
        assert_eq!(normalize_to_percent(42, 100), 42);
        assert_eq!(normalize_to_percent(100, 100), 100);
        assert_eq!(normalize_to_percent(150, 100), 100);
        assert_eq!(denormalize_from_percent(42, 100), 42);
        assert_eq!(denormalize_from_percent(120, 100), 100);

        assert_eq!(normalize_to_percent(0, 255), 0);
        assert_eq!(normalize_to_percent(128, 255), 50);
        assert_eq!(normalize_to_percent(255, 255), 100);
        assert_eq!(denormalize_from_percent(0, 255), 0);
        assert_eq!(denormalize_from_percent(50, 255), 128);
        assert_eq!(denormalize_from_percent(100, 255), 255);
        assert_eq!(denormalize_from_percent(150, 255), 255);
    }

    #[test]
    fn sysfs_discovery_prefers_ddc_then_dp_aux_and_filters_pci_class() {
        let tmp = TempDir::new("sysfs");
        let sysfs = tmp.path();

        // Connector 1: card0-DP-1 has both `ddc` symlink (i2c-7) and `drm_dp_aux0/i2c-8`.
        // Stage 1 (`ddc`) must win over Stage 2 (`drm_dp_aux*`).
        let dp1 = sysfs.join("class/drm/card0-DP-1");
        fs::create_dir_all(dp1.join("drm_dp_aux0/i2c-8")).unwrap();
        symlink("../../i2c-7", dp1.join("ddc")).unwrap();
        assert_eq!(
            discover_i2c_bus_in(sysfs, "DP-1", |_| unreachable!("must not probe EDID")),
            Some(7)
        );

        // Connector 2: card0-DP-2 has no `ddc`, only `drm_dp_aux0/i2c-9`.
        let dp2 = sysfs.join("class/drm/card0-DP-2");
        fs::create_dir_all(dp2.join("drm_dp_aux0/i2c-9")).unwrap();
        assert_eq!(
            discover_i2c_bus_in(sysfs, "DP-2", |_| unreachable!("must not probe EDID")),
            Some(9)
        );

        // Connector 3: card1-HDMI-A-1 has only EDID (no ddc / drm_dp_aux).
        let hdmi1 = sysfs.join("class/drm/card1-HDMI-A-1");
        fs::create_dir_all(&hdmi1).unwrap();
        let mut target_edid = vec![0xAAu8; 128];
        target_edid[0..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
        fs::write(hdmi1.join("edid"), &target_edid).unwrap();

        // i2c-1: SMBus controller (PCI class 0x0c0500) -> MUST be filtered out.
        let i2c1_dev = sysfs.join("bus/i2c/devices/i2c-1/device");
        fs::create_dir_all(&i2c1_dev).unwrap();
        fs::write(i2c1_dev.join("class"), "0x0c0500\n").unwrap();

        // i2c-2: GPU VGA controller (0x030000 via device/class) -> probed, different EDID.
        let i2c2_dev = sysfs.join("bus/i2c/devices/i2c-2/device");
        fs::create_dir_all(&i2c2_dev).unwrap();
        fs::write(i2c2_dev.join("class"), "0x030000\n").unwrap();

        // i2c-3: GPU 3D controller (0x030200 via device/../class) -> probed, matching EDID.
        let i2c3_dir = sysfs.join("bus/i2c/devices/i2c-3");
        fs::create_dir_all(i2c3_dir.join("device")).unwrap();
        fs::write(i2c3_dir.join("class"), "0x030200\n").unwrap();

        // Non-bus client entry (e.g. `1-0050`) must be ignored.
        fs::create_dir_all(sysfs.join("bus/i2c/devices/1-0050/device")).unwrap();
        fs::write(sysfs.join("bus/i2c/devices/1-0050/device/class"), "0x030000\n").unwrap();

        assert!(is_gpu_i2c_adapter_class("0x030000\n"));
        assert!(is_gpu_i2c_adapter_class("0x030200"));
        assert!(!is_gpu_i2c_adapter_class("0x0c0500\n"));
        assert_eq!(list_gpu_i2c_buses_in(sysfs), vec![2, 3]);

        let mut probed = Vec::new();
        let found = discover_i2c_bus_in(sysfs, "HDMI-A-1", |bus| {
            probed.push(bus);
            if bus == 3 {
                Some(target_edid.clone())
            } else {
                Some(vec![0x11u8; 128])
            }
        });
        assert_eq!(found, Some(3));
        assert_eq!(probed, vec![2, 3]);
        assert!(!probed.contains(&1));

        // Connector helper checks.
        assert!(is_internal_connector("eDP-1"));
        assert!(is_internal_connector("LVDS-1"));
        assert!(is_internal_connector("DSI-1"));
        assert!(!is_internal_connector("HDMI-A-1"));
        assert!(!is_internal_connector("DP-1"));

        let mk_output = |name: &str, make: &str, model: &str| tema_ipc::Output {
            name: name.into(),
            make: make.into(),
            model: model.into(),
            description: String::new(),
            enabled: true,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_mhz: 60000,
            scale: 1.0,
            active_workspace: None,
            powered: true,
            modes: Vec::new(),
            mirror_of: None,
            supersample: None,
        };
        assert!(!is_external_physical_output(&mk_output("eDP-1", "BOE", "Panel")));
        assert!(!is_external_physical_output(&mk_output("HEADLESS-1", "tema", "virtual")));
        let ext = mk_output("DP-1", "Dell", "U2723QE");
        assert!(is_external_physical_output(&ext));
        assert_eq!(external_output_label(&ext), "U2723QE");
        assert_eq!(external_output_label(&mk_output("DP-2", "Dell", "")), "DP-2");
    }

    #[test]
    fn ddc_runtime_stays_unstarted_until_external_outputs_discovered() {
        let rt = DdcRuntime::start();
        assert!(!rt.is_started());
        assert!(rt.wakeup_fd().is_none());
        assert!(!rt.drain_wakeup());

        rt.rediscover(Vec::new());
        assert!(!rt.is_started());
        assert!(rt.wakeup_fd().is_none());

        rt.rediscover(vec![ExternalOutputHint {
            connector: "NONEXISTENT-TEST-1".to_string(),
            label: "Synthetic".to_string(),
        }]);
        assert!(rt.is_started());
        assert!(rt.wakeup_fd().is_some());

        // Sending an empty list once started still forwards to the worker cleanly.
        rt.rediscover(Vec::new());
        assert!(rt.is_started());

        drop(rt);
    }
}
