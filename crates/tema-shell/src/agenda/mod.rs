pub mod caldav;
pub mod eds;
pub mod ics;

use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    fs,
    io::ErrorKind,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{SystemTime, UNIX_EPOCH},
};

use {
    inotify::{Inotify, WatchDescriptor, WatchMask},
    nix::poll::{poll, PollFd, PollFlags, PollTimeout},
};

use crate::{
    calendar::{self, CalendarDate},
    config::CalendarConfig,
};

const MAX_ICS_FILE_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgendaEvent {
    pub uid: String,
    pub summary: String,
    pub location: Option<String>,
    pub date: CalendarDate,        // local date of this occurrence
    pub start_minute: Option<u16>, // None = all-day; Some(0..1440) = local HH:MM
    pub end_minute: Option<u16>,
    pub source_label: String, // filename stem or calendar X-WR-CALNAME
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgendaSnapshot {
    pub enabled: bool, // true when >= 1 source configured
    pub window_year: i32,
    pub window_month: u8,
    pub events_by_date: BTreeMap<CalendarDate, Vec<AgendaEvent>>,
    pub last_error: Option<String>,
}

impl AgendaSnapshot {
    pub fn event_count_on(&self, date: CalendarDate) -> usize {
        self.events_by_date.get(&date).map_or(0, Vec::len)
    }

    pub fn events_on(&self, date: CalendarDate) -> &[AgendaEvent] {
        self.events_by_date.get(&date).map_or(&[], Vec::as_slice)
    }
}

pub fn local_utc_offset_secs() -> i32 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let time_t = secs as libc::time_t;

    // SAFETY: `tm` is a C POD struct zero-initialized before `localtime_r` fills it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `time_t` and `tm` are valid pointers for the duration of the call.
    let tm_ptr = unsafe { libc::localtime_r(&time_t, &mut tm) };
    if tm_ptr.is_null() {
        0
    } else {
        tm.tm_gmtoff as i32
    }
}

fn create_nonblocking_pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as libc::c_int; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if rc != 0 {
        log::warn!("failed to create agenda pipe2: {}", std::io::Error::last_os_error());
        return None;
    }
    // SAFETY: `pipe2` succeeded and returned two valid, distinct open file descriptors.
    Some(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn notify_pipe(fd: Option<&OwnedFd>) {
    let Some(fd) = fd else {
        return;
    };
    let byte = [1u8];
    loop {
        let n = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if n >= 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        break;
    }
}

fn drain_pipe(fd: &OwnedFd, closed_flag: Option<&AtomicBool>) -> bool {
    let mut drained = false;
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            drained = true;
        } else if n == 0 {
            if let Some(flag) = closed_flag {
                flag.store(true, Ordering::Release);
            }
            break;
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }
    drained
}

enum AgendaCmd {
    SetConfig(CalendarConfig),
    SetWindow(i32, u8),
    Shutdown,
}

pub struct AgendaRuntime {
    cmd_tx: mpsc::Sender<AgendaCmd>,
    ctrl_write: Option<OwnedFd>,
    snapshot: Arc<Mutex<Arc<AgendaSnapshot>>>,
    wakeup_read: Option<OwnedFd>,
    wakeup_closed: AtomicBool,
    thread: Option<JoinHandle<()>>,
}

impl AgendaRuntime {
    pub fn start(config: CalendarConfig, initial_year: i32, initial_month: u8) -> Self {
        let (wakeup_read, wakeup_write) = match create_nonblocking_pipe() {
            Some((r, w)) => (Some(r), Some(w)),
            None => (None, None),
        };
        let (ctrl_read, ctrl_write) = match create_nonblocking_pipe() {
            Some((r, w)) => (Some(r), Some(w)),
            None => (None, None),
        };

        let initial_month = initial_month.clamp(1, 12);
        let initial_snapshot = AgendaSnapshot {
            enabled: !config.ics_paths.is_empty(),
            window_year: initial_year,
            window_month: initial_month,
            events_by_date: BTreeMap::new(),
            last_error: None,
        };
        let snapshot = Arc::new(Mutex::new(Arc::new(initial_snapshot)));
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let snap_bg = Arc::clone(&snapshot);
        let thread = thread::Builder::new()
            .name("tema-agenda".into())
            .spawn(move || {
                run_agenda_worker(
                    config,
                    initial_year,
                    initial_month,
                    snap_bg,
                    wakeup_write,
                    ctrl_read,
                    cmd_rx,
                )
            })
            .ok();

        if thread.is_none() {
            log::warn!("failed to spawn tema-agenda worker thread");
        }

        Self {
            cmd_tx,
            ctrl_write,
            snapshot,
            wakeup_read,
            wakeup_closed: AtomicBool::new(false),
            thread,
        }
    }

    pub fn wakeup_fd(&self) -> Option<BorrowedFd<'_>> {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return None;
        }
        self.wakeup_read.as_ref().map(AsFd::as_fd)
    }

    pub fn drain_wakeup(&self) -> bool {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return false;
        }
        let Some(ref fd) = self.wakeup_read else {
            return false;
        };
        drain_pipe(fd, Some(&self.wakeup_closed))
    }

    pub fn snapshot(&self) -> Arc<AgendaSnapshot> {
        self.snapshot
            .lock()
            .map(|g| Arc::clone(&*g))
            .unwrap_or_default()
    }

    pub fn set_config(&self, config: CalendarConfig) {
        let _ = self.cmd_tx.send(AgendaCmd::SetConfig(config));
        notify_pipe(self.ctrl_write.as_ref());
    }

    pub fn set_window(&self, year: i32, month: u8) {
        let _ = self
            .cmd_tx
            .send(AgendaCmd::SetWindow(year, month.clamp(1, 12)));
        notify_pipe(self.ctrl_write.as_ref());
    }
}

impl Drop for AgendaRuntime {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(AgendaCmd::Shutdown);
        notify_pipe(self.ctrl_write.as_ref());
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn expand_home_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(trimmed)
}

fn is_ics_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ics"))
}

fn publish_snapshot(
    snapshot: &Arc<Mutex<Arc<AgendaSnapshot>>>,
    wakeup_write: Option<&OwnedFd>,
    next: AgendaSnapshot,
) {
    if let Ok(mut guard) = snapshot.lock() {
        *guard = Arc::new(next);
    }
    notify_pipe(wakeup_write);
}

#[derive(Clone)]
enum WatchTarget {
    Directory,
    Files(Vec<OsString>),
}

struct AgendaWatcher {
    inotify: Inotify,
    watches: HashMap<WatchDescriptor, WatchTarget>,
}

impl AgendaWatcher {
    const WATCH_MASK: WatchMask = WatchMask::CLOSE_WRITE
        .union(WatchMask::MOVED_TO)
        .union(WatchMask::MOVED_FROM)
        .union(WatchMask::CREATE)
        .union(WatchMask::DELETE);

    fn sync(existing: &mut Option<Self>, ics_paths: &[String]) {
        if ics_paths.is_empty() {
            *existing = None;
            return;
        }

        let inotify = match Inotify::init() {
            Ok(i) => i,
            Err(err) => {
                log::warn!("failed to initialize agenda inotify: {err}");
                *existing = None;
                return;
            }
        };

        let mut dir_targets: HashMap<PathBuf, WatchTarget> = HashMap::new();
        for raw in ics_paths {
            let path = expand_home_path(raw);
            if path.is_dir() {
                dir_targets.insert(path, WatchTarget::Directory);
            } else {
                let parent = match path.parent() {
                    Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
                    _ => PathBuf::from("."),
                };
                if let Some(name) = path.file_name().map(|n| n.to_os_string()) {
                    match dir_targets.get_mut(&parent) {
                        Some(WatchTarget::Directory) => {}
                        Some(WatchTarget::Files(files)) => {
                            if !files.contains(&name) {
                                files.push(name);
                            }
                        }
                        None => {
                            dir_targets.insert(parent, WatchTarget::Files(vec![name]));
                        }
                    }
                }
            }
        }

        let mut watches = HashMap::new();
        for (dir, target) in dir_targets {
            match inotify.watches().add(&dir, Self::WATCH_MASK) {
                Ok(wd) => {
                    watches.insert(wd, target);
                }
                Err(err)
                    if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => {}
                Err(err) => {
                    log::debug!("failed to watch agenda path {}: {err}", dir.display());
                }
            }
        }

        *existing = Some(Self { inotify, watches });
    }

    fn drain_relevant_change(&mut self) -> bool {
        let mut buf = [0u8; 4096];
        let mut changed = false;

        loop {
            match self.inotify.read_events(&mut buf) {
                Ok(events) => {
                    for ev in events {
                        let Some(target) = self.watches.get(&ev.wd) else {
                            continue;
                        };
                        match target {
                            WatchTarget::Directory => {
                                let matches_ics =
                                    ev.name.is_none_or(|n| is_ics_extension(Path::new(n)));
                                if matches_ics {
                                    changed = true;
                                }
                            }
                            WatchTarget::Files(files) => {
                                if let Some(name) = ev.name {
                                    if files.iter().any(|f| f.as_os_str() == name) {
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        changed
    }
}

fn read_and_parse_ics_file(
    path: &Path,
    window_start: CalendarDate,
    window_end: CalendarDate,
    local_offset: i32,
    events_by_date: &mut BTreeMap<CalendarDate, Vec<AgendaEvent>>,
    last_error: &mut Option<String>,
) {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return,
        Err(err) => {
            *last_error = Some(format!("failed to stat {}: {err}", path.display()));
            return;
        }
    };
    if !meta.is_file() {
        return;
    }
    if meta.len() > MAX_ICS_FILE_BYTES {
        *last_error = Some(format!("ICS file exceeds 2 MiB limit: {}", path.display()));
        return;
    }

    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(err) if err.kind() == ErrorKind::NotFound => return,
        Err(err) => {
            *last_error = Some(format!("failed to read {}: {err}", path.display()));
            return;
        }
    };

    let source_label = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Calendar");
    for ev in ics::parse_ics_window(&text, source_label, window_start, window_end, local_offset) {
        events_by_date.entry(ev.date).or_default().push(ev);
    }
}

fn scan_agenda_snapshot(
    ics_paths: &[String],
    window_year: i32,
    window_month: u8,
) -> AgendaSnapshot {
    let window_month = window_month.clamp(1, 12);
    if ics_paths.is_empty() {
        return AgendaSnapshot {
            enabled: false,
            window_year,
            window_month,
            events_by_date: BTreeMap::new(),
            last_error: None,
        };
    }

    let (py, pm) = calendar::prev_month(window_year, window_month);
    let window_start = CalendarDate { year: py, month: pm, day: 1 };
    let (ny, nm) = calendar::next_month(window_year, window_month);
    let window_end = CalendarDate { year: ny, month: nm, day: calendar::days_in_month(ny, nm) };
    let local_offset = local_utc_offset_secs();

    let mut events_by_date: BTreeMap<CalendarDate, Vec<AgendaEvent>> = BTreeMap::new();
    let mut last_error = None;

    for raw in ics_paths {
        let path = expand_home_path(raw);
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                last_error = Some(format!("failed to access {}: {err}", path.display()));
                continue;
            }
        };

        if meta.is_dir() {
            let entries = match fs::read_dir(&path) {
                Ok(e) => e,
                Err(err) => {
                    last_error = Some(format!("failed to read dir {}: {err}", path.display()));
                    continue;
                }
            };
            let mut files: Vec<PathBuf> = Vec::new();
            for entry in entries.flatten() {
                let entry_path = entry.path();
                if is_ics_extension(&entry_path) {
                    files.push(entry_path);
                }
            }
            files.sort();
            for file_path in files {
                read_and_parse_ics_file(
                    &file_path,
                    window_start,
                    window_end,
                    local_offset,
                    &mut events_by_date,
                    &mut last_error,
                );
            }
        } else {
            read_and_parse_ics_file(
                &path,
                window_start,
                window_end,
                local_offset,
                &mut events_by_date,
                &mut last_error,
            );
        }
    }

    for day_events in events_by_date.values_mut() {
        day_events.sort_by(|a, b| {
            (a.start_minute.is_some(), a.start_minute, &a.summary).cmp(&(
                b.start_minute.is_some(),
                b.start_minute,
                &b.summary,
            ))
        });
    }

    AgendaSnapshot {
        enabled: true,
        window_year,
        window_month,
        events_by_date,
        last_error,
    }
}

fn run_agenda_worker(
    mut cfg: CalendarConfig,
    mut window_year: i32,
    mut window_month: u8,
    snapshot: Arc<Mutex<Arc<AgendaSnapshot>>>,
    wakeup_write: Option<OwnedFd>,
    ctrl_read: Option<OwnedFd>,
    cmd_rx: mpsc::Receiver<AgendaCmd>,
) {
    let mut watcher: Option<AgendaWatcher> = None;

    if !cfg.ics_paths.is_empty() {
        AgendaWatcher::sync(&mut watcher, &cfg.ics_paths);
        let snap = scan_agenda_snapshot(&cfg.ics_paths, window_year, window_month);
        publish_snapshot(&snapshot, wakeup_write.as_ref(), snap);
    }

    loop {
        if let Some(ref ctrl_fd) = ctrl_read {
            let mut pollfds = Vec::with_capacity(2);
            pollfds.push(PollFd::new(ctrl_fd.as_fd(), PollFlags::POLLIN));
            // SAFETY: `watcher.inotify` remains alive for the duration of `poll()`.
            let inotify_borrowed = watcher
                .as_ref()
                .map(|w| unsafe { BorrowedFd::borrow_raw(w.inotify.as_raw_fd()) });
            if let Some(fd) = inotify_borrowed {
                pollfds.push(PollFd::new(fd, PollFlags::POLLIN));
            }

            if let Err(err) = poll(&mut pollfds, PollTimeout::NONE) {
                if err == nix::errno::Errno::EINTR {
                    continue;
                }
                log::warn!("agenda worker poll error: {err}");
                break;
            }
            drain_pipe(ctrl_fd, None);
        } else {
            // Fallback if pipe2 failed: block on cmd_rx.
            let Ok(cmd) = cmd_rx.recv() else {
                break;
            };
            match cmd {
                AgendaCmd::Shutdown => break,
                AgendaCmd::SetConfig(new_cfg) => {
                    cfg = new_cfg;
                    let snap = scan_agenda_snapshot(&cfg.ics_paths, window_year, window_month);
                    publish_snapshot(&snapshot, wakeup_write.as_ref(), snap);
                }
                AgendaCmd::SetWindow(y, m) => {
                    window_year = y;
                    window_month = m.clamp(1, 12);
                    let snap = scan_agenda_snapshot(&cfg.ics_paths, window_year, window_month);
                    publish_snapshot(&snapshot, wakeup_write.as_ref(), snap);
                }
            }
            continue;
        }

        let mut need_rescan = false;
        let mut need_watch_sync = false;
        let mut shutdown = false;

        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                AgendaCmd::Shutdown => {
                    shutdown = true;
                    break;
                }
                AgendaCmd::SetConfig(new_cfg) => {
                    if new_cfg.ics_paths != cfg.ics_paths {
                        cfg = new_cfg;
                        need_watch_sync = true;
                        need_rescan = true;
                    } else {
                        cfg = new_cfg;
                    }
                }
                AgendaCmd::SetWindow(y, m) => {
                    let m = m.clamp(1, 12);
                    if y != window_year || m != window_month {
                        window_year = y;
                        window_month = m;
                        need_rescan = true;
                    }
                }
            }
        }

        if shutdown {
            break;
        }

        if let Some(ref mut w) = watcher {
            if w.drain_relevant_change() {
                need_rescan = true;
            }
        }

        if need_watch_sync {
            AgendaWatcher::sync(&mut watcher, &cfg.ics_paths);
        }

        if need_rescan {
            let snap = scan_agenda_snapshot(&cfg.ics_paths, window_year, window_month);
            publish_snapshot(&snapshot, wakeup_write.as_ref(), snap);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use super::*;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("tema-agenda-{label}-{}-{nanos}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn wait_for_wakeup(rt: &AgendaRuntime, timeout_ms: u16) -> bool {
        let Some(fd) = rt.wakeup_fd() else {
            return false;
        };
        let mut fds = [PollFd::new(fd, PollFlags::POLLIN)];
        matches!(poll(&mut fds, PollTimeout::from(timeout_ms)), Ok(n) if n > 0)
    }

    #[test]
    fn empty_ics_paths_disables_agenda_and_shuts_down_cleanly() {
        let rt = AgendaRuntime::start(CalendarConfig::default(), 2026, 4);
        let snap = rt.snapshot();
        assert!(!snap.enabled);
        assert_eq!(snap.window_year, 2026);
        assert_eq!(snap.window_month, 4);
        assert_eq!(snap.event_count_on(CalendarDate { year: 2026, month: 4, day: 1 }), 0);
        drop(rt);
    }

    #[test]
    fn runtime_scans_file_and_reacts_to_inotify_updates() {
        let dir = unique_temp_dir("inotify");
        let ics_path = dir.join("personal.ics");
        fs::write(
            &ics_path,
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:e1\r\nDTSTART;VALUE=DATE:20260410\r\nSUMMARY:Initial Event\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        )
        .expect("write initial ics");

        let cfg = CalendarConfig {
            ics_paths: vec![ics_path.to_string_lossy().into_owned()],
            ..CalendarConfig::default()
        };
        let rt = AgendaRuntime::start(cfg, 2026, 4);

        assert!(wait_for_wakeup(&rt, 2000));
        assert!(rt.drain_wakeup());
        let snap1 = rt.snapshot();
        assert!(snap1.enabled);
        assert_eq!(
            snap1.events_on(CalendarDate { year: 2026, month: 4, day: 10 })[0].summary,
            "Initial Event"
        );

        // Modify the file and verify inotify triggers a refresh.
        fs::write(
            &ics_path,
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:e2\r\nDTSTART;VALUE=DATE:20260412\r\nSUMMARY:Updated Event\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        )
        .expect("write updated ics");

        assert!(wait_for_wakeup(&rt, 2000));
        assert!(rt.drain_wakeup());
        let snap2 = rt.snapshot();
        assert_eq!(snap2.event_count_on(CalendarDate { year: 2026, month: 4, day: 10 }), 0);
        assert_eq!(
            snap2.events_on(CalendarDate { year: 2026, month: 4, day: 12 })[0].summary,
            "Updated Event"
        );

        drop(rt);
        let _ = fs::remove_dir_all(&dir);
    }
}
