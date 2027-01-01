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
        mpsc, Arc, Condvar, Mutex, OnceLock,
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use {
    inotify::{Inotify, WatchDescriptor, WatchMask},
    nix::poll::{poll, PollFd, PollFlags, PollTimeout},
};

use crate::{
    calendar::{self, CalendarDate},
    config::{CalDavAccountConfig, CalendarConfig},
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
    RefreshRemote,
    RemoteUpdate { generation: u64, entries: Vec<(String, String)>, error: Option<String> },
    Shutdown,
}

struct AgendaRunningWorker {
    cmd_tx: mpsc::Sender<AgendaCmd>,
    ctrl_write: Option<Arc<OwnedFd>>,
    thread: Option<JoinHandle<()>>,
}

enum AgendaRuntimeState {
    Unstarted { year: i32, month: u8 },
    Running(AgendaRunningWorker),
}

pub struct AgendaRuntime {
    state: Mutex<AgendaRuntimeState>,
    snapshot: Arc<Mutex<Arc<AgendaSnapshot>>>,
    wakeup_read: OnceLock<OwnedFd>,
    wakeup_closed: AtomicBool,
}

impl AgendaRuntime {
    pub fn start(config: CalendarConfig, initial_year: i32, initial_month: u8) -> Self {
        let initial_month = initial_month.clamp(1, 12);
        let enabled = config.has_agenda_sources();
        let initial_snapshot = AgendaSnapshot {
            enabled,
            window_year: initial_year,
            window_month: initial_month,
            events_by_date: BTreeMap::new(),
            last_error: None,
        };
        let rt = Self {
            state: Mutex::new(AgendaRuntimeState::Unstarted {
                year: initial_year,
                month: initial_month,
            }),
            snapshot: Arc::new(Mutex::new(Arc::new(initial_snapshot))),
            wakeup_read: OnceLock::new(),
            wakeup_closed: AtomicBool::new(false),
        };
        if enabled {
            let mut guard = rt.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(worker) = rt.spawn_agenda_worker(config, initial_year, initial_month) {
                *guard = AgendaRuntimeState::Running(worker);
            }
        }
        rt
    }

    fn spawn_agenda_worker(
        &self,
        config: CalendarConfig,
        year: i32,
        month: u8,
    ) -> Option<AgendaRunningWorker> {
        let (wakeup_read, wakeup_write) = match create_nonblocking_pipe() {
            Some((r, w)) => (Some(r), Some(w)),
            None => (None, None),
        };
        let (ctrl_read, ctrl_write) = match create_nonblocking_pipe() {
            Some((r, w)) => (Some(r), Some(Arc::new(w))),
            None => (None, None),
        };

        let snap_bg = Arc::clone(&self.snapshot);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let worker_cmd_tx = cmd_tx.clone();
        let worker_ctrl_write = ctrl_write.clone();
        let handle = match thread::Builder::new()
            .name("tema-agenda".into())
            .spawn(move || {
                run_agenda_worker(
                    config,
                    year,
                    month,
                    snap_bg,
                    wakeup_write,
                    ctrl_read,
                    worker_cmd_tx,
                    worker_ctrl_write,
                    cmd_rx,
                )
            }) {
            Ok(handle) => handle,
            Err(_) => {
                log::warn!("failed to spawn tema-agenda worker thread");
                return None;
            }
        };

        if let Some(read_fd) = wakeup_read {
            let _ = self.wakeup_read.set(read_fd);
        }

        Some(AgendaRunningWorker { cmd_tx, ctrl_write, thread: Some(handle) })
    }

    #[cfg(test)]
    pub(crate) fn is_started(&self) -> bool {
        matches!(
            *self.state.lock().unwrap_or_else(|p| p.into_inner()),
            AgendaRuntimeState::Running(_)
        )
    }

    pub fn wakeup_fd(&self) -> Option<BorrowedFd<'_>> {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return None;
        }
        self.wakeup_read.get().map(AsFd::as_fd)
    }

    pub fn drain_wakeup(&self) -> bool {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return false;
        }
        let Some(fd) = self.wakeup_read.get() else {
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
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match &*guard {
            AgendaRuntimeState::Running(worker) => {
                let _ = worker.cmd_tx.send(AgendaCmd::SetConfig(config));
                notify_pipe(worker.ctrl_write.as_deref());
            }
            AgendaRuntimeState::Unstarted { year, month } => {
                if config.has_agenda_sources() {
                    let (year, month) = (*year, *month);
                    if let Some(worker) = self.spawn_agenda_worker(config, year, month) {
                        *guard = AgendaRuntimeState::Running(worker);
                    }
                }
            }
        }
    }

    pub fn set_window(&self, year: i32, month: u8) {
        let month = month.clamp(1, 12);
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match &mut *guard {
            AgendaRuntimeState::Running(worker) => {
                let _ = worker.cmd_tx.send(AgendaCmd::SetWindow(year, month));
                notify_pipe(worker.ctrl_write.as_deref());
            }
            AgendaRuntimeState::Unstarted { year: stored_year, month: stored_month } => {
                *stored_year = year;
                *stored_month = month;
                if let Ok(mut snap_guard) = self.snapshot.lock() {
                    let mut next = (**snap_guard).clone();
                    next.window_year = year;
                    next.window_month = month;
                    *snap_guard = Arc::new(next);
                }
            }
        }
    }

    pub fn refresh_now(&self) {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let AgendaRuntimeState::Running(ref worker) = *guard {
            let _ = worker.cmd_tx.send(AgendaCmd::RefreshRemote);
            notify_pipe(worker.ctrl_write.as_deref());
        }
    }
}

impl Drop for AgendaRuntime {
    fn drop(&mut self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let AgendaRuntimeState::Running(ref mut worker) = *guard {
            let _ = worker.cmd_tx.send(AgendaCmd::Shutdown);
            notify_pipe(worker.ctrl_write.as_deref());
            if let Some(handle) = worker.thread.take() {
                let _ = handle.join();
            }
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
    remote_ics: &[(String, String)],
    remote_error: Option<&str>,
    has_any_source: bool,
    window_year: i32,
    window_month: u8,
) -> AgendaSnapshot {
    let window_month = window_month.clamp(1, 12);
    if !has_any_source {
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
    let mut local_err = None;

    for raw in ics_paths {
        let path = expand_home_path(raw);
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                local_err = Some(format!("failed to access {}: {err}", path.display()));
                continue;
            }
        };

        if meta.is_dir() {
            let entries = match fs::read_dir(&path) {
                Ok(e) => e,
                Err(err) => {
                    local_err = Some(format!("failed to read dir {}: {err}", path.display()));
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
                    &mut local_err,
                );
            }
        } else {
            read_and_parse_ics_file(
                &path,
                window_start,
                window_end,
                local_offset,
                &mut events_by_date,
                &mut local_err,
            );
        }
    }

    for (source_label, raw_ics) in remote_ics {
        let label = if source_label.trim().is_empty() { "Calendar" } else { source_label.as_str() };
        for ev in ics::parse_ics_window(raw_ics, label, window_start, window_end, local_offset) {
            events_by_date.entry(ev.date).or_default().push(ev);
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

    let last_error = local_err.or_else(|| remote_error.map(str::to_string));

    AgendaSnapshot {
        enabled: true,
        window_year,
        window_month,
        events_by_date,
        last_error,
    }
}

fn caldav_account_label(account: &CalDavAccountConfig) -> String {
    account
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("CalDAV")
        .to_string()
}

fn collect_cache_ics(
    cache: &caldav::CalDavCacheFile,
    label: &str,
    out: &mut Vec<(String, String)>,
) {
    for (_etag, raw_ics) in cache.resources.values() {
        out.push((label.to_string(), raw_ics.clone()));
    }
}

fn preload_caldav_cache(accounts: &[CalDavAccountConfig]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for acct in accounts {
        if let Some(cache) = caldav::load_caldav_cache(&acct.url) {
            let label = caldav_account_label(acct);
            collect_cache_ics(&cache, &label, &mut out);
        }
    }
    out
}

fn sync_remote_sources(
    caldav_accounts: &[CalDavAccountConfig],
    eds_enabled: bool,
    cache_by_url: &mut HashMap<String, caldav::CalDavCacheFile>,
) -> (Vec<(String, String)>, Option<String>) {
    cache_by_url.retain(|url, _| caldav_accounts.iter().any(|a| &a.url == url));

    let mut entries = Vec::new();
    let mut error = None;

    for acct in caldav_accounts {
        let label = caldav_account_label(acct);
        let existing = cache_by_url
            .get(&acct.url)
            .cloned()
            .or_else(|| caldav::load_caldav_cache(&acct.url));

        match caldav::sync_caldav_account(acct, existing.clone()) {
            Ok((updated, _did_net)) => {
                collect_cache_ics(&updated, &label, &mut entries);
                cache_by_url.insert(acct.url.clone(), updated);
            }
            Err(err) => {
                if let Some(cached) = existing {
                    collect_cache_ics(&cached, &label, &mut entries);
                    cache_by_url.entry(acct.url.clone()).or_insert(cached);
                }
                if error.is_none() {
                    error = Some(err);
                }
            }
        }
    }

    if eds_enabled {
        match eds::fetch_eds_calendars_blocking() {
            Ok(calendars) => {
                for (display_name, ics_blobs) in calendars {
                    for raw_ics in ics_blobs {
                        entries.push((display_name.clone(), raw_ics));
                    }
                }
            }
            Err(err) => {
                if error.is_none() {
                    error = Some(err);
                }
            }
        }
    }

    (entries, error)
}

struct SyncSignal {
    generation: u64,
    caldav: Vec<CalDavAccountConfig>,
    eds_enabled: bool,
    pending_sync: bool,
    shutdown: bool,
}

struct RemoteSyncWorker {
    shared: Arc<(Mutex<SyncSignal>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl RemoteSyncWorker {
    fn spawn(
        generation: u64,
        caldav: Vec<CalDavAccountConfig>,
        eds_enabled: bool,
        cmd_tx: mpsc::Sender<AgendaCmd>,
        ctrl_write: Option<Arc<OwnedFd>>,
    ) -> Option<Self> {
        let shared = Arc::new((
            Mutex::new(SyncSignal {
                generation,
                caldav,
                eds_enabled,
                pending_sync: true,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let bg = Arc::clone(&shared);
        match thread::Builder::new()
            .name("tema-agenda-sync".into())
            .spawn(move || run_remote_sync_worker(bg, cmd_tx, ctrl_write))
        {
            Ok(handle) => Some(Self { shared, handle: Some(handle) }),
            Err(err) => {
                log::warn!("failed to spawn tema-agenda-sync worker thread: {err}");
                None
            }
        }
    }

    fn reconfigure(&self, generation: u64, caldav: Vec<CalDavAccountConfig>, eds_enabled: bool) {
        let mut guard = self.shared.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.generation = generation;
        guard.caldav = caldav;
        guard.eds_enabled = eds_enabled;
        guard.pending_sync = true;
        self.shared.1.notify_one();
    }

    fn trigger_refresh(&self) {
        let mut guard = self.shared.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending_sync = true;
        self.shared.1.notify_one();
    }

    fn stop_inner(&mut self) {
        {
            let mut guard = self.shared.0.lock().unwrap_or_else(|p| p.into_inner());
            guard.shutdown = true;
        }
        self.shared.1.notify_one();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    fn shutdown_and_join(mut self) {
        self.stop_inner();
    }
}

impl Drop for RemoteSyncWorker {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn run_remote_sync_worker(
    shared: Arc<(Mutex<SyncSignal>, Condvar)>,
    cmd_tx: mpsc::Sender<AgendaCmd>,
    ctrl_write: Option<Arc<OwnedFd>>,
) {
    let (lock, cv) = &*shared;
    let interval = Duration::from_secs(caldav::CALDAV_REFRESH_INTERVAL_SECS);
    let mut cache_by_url: HashMap<String, caldav::CalDavCacheFile> = HashMap::new();

    loop {
        let (generation, caldav_accounts, eds_enabled) = {
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            if guard.shutdown {
                break;
            }
            if !guard.pending_sync {
                let (next_guard, wait_res) = cv
                    .wait_timeout(guard, interval)
                    .unwrap_or_else(|p| p.into_inner());
                guard = next_guard;
                if guard.shutdown {
                    break;
                }
                if !guard.pending_sync && !wait_res.timed_out() {
                    continue;
                }
            }
            guard.pending_sync = false;
            (guard.generation, guard.caldav.clone(), guard.eds_enabled)
        };

        let (entries, error) =
            sync_remote_sources(&caldav_accounts, eds_enabled, &mut cache_by_url);

        if lock.lock().unwrap_or_else(|p| p.into_inner()).shutdown {
            break;
        }

        if cmd_tx
            .send(AgendaCmd::RemoteUpdate { generation, entries, error })
            .is_err()
        {
            break;
        }
        notify_pipe(ctrl_write.as_deref());
    }
}

struct AgendaWorkerState {
    cfg: CalendarConfig,
    window_year: i32,
    window_month: u8,
    watcher: Option<AgendaWatcher>,
    remote_generation: u64,
    remote_ics: Vec<(String, String)>,
    remote_error: Option<String>,
    remote_sync: Option<RemoteSyncWorker>,
    cmd_tx: mpsc::Sender<AgendaCmd>,
    ctrl_write: Option<Arc<OwnedFd>>,
}

impl AgendaWorkerState {
    fn handle_cmd(&mut self, cmd: AgendaCmd) -> (bool, bool, bool) {
        match cmd {
            AgendaCmd::Shutdown => (false, false, true),
            AgendaCmd::SetConfig(new_cfg) => {
                let ics_changed = new_cfg.ics_paths != self.cfg.ics_paths;
                let caldav_changed = new_cfg.caldav != self.cfg.caldav;
                let eds_changed = new_cfg.eds_enabled != self.cfg.eds_enabled;
                let remote_changed = caldav_changed || eds_changed;
                let enabled_changed = new_cfg.has_agenda_sources() != self.cfg.has_agenda_sources();

                self.cfg = new_cfg;

                if remote_changed {
                    self.remote_generation = self.remote_generation.wrapping_add(1);
                    self.remote_error = None;

                    if !self.cfg.caldav.is_empty() || self.cfg.eds_enabled {
                        if caldav_changed || !self.cfg.eds_enabled {
                            self.remote_ics = preload_caldav_cache(&self.cfg.caldav);
                        }
                        if let Some(ref sync) = self.remote_sync {
                            sync.reconfigure(
                                self.remote_generation,
                                self.cfg.caldav.clone(),
                                self.cfg.eds_enabled,
                            );
                        } else {
                            self.remote_sync = RemoteSyncWorker::spawn(
                                self.remote_generation,
                                self.cfg.caldav.clone(),
                                self.cfg.eds_enabled,
                                self.cmd_tx.clone(),
                                self.ctrl_write.clone(),
                            );
                        }
                    } else {
                        self.remote_ics.clear();
                        if let Some(sync) = self.remote_sync.take() {
                            sync.shutdown_and_join();
                        }
                    }
                }

                (ics_changed || remote_changed || enabled_changed, ics_changed, false)
            }
            AgendaCmd::SetWindow(y, m) => {
                let m = m.clamp(1, 12);
                if y != self.window_year || m != self.window_month {
                    self.window_year = y;
                    self.window_month = m;
                    (true, false, false)
                } else {
                    (false, false, false)
                }
            }
            AgendaCmd::RefreshRemote => {
                if let Some(ref sync) = self.remote_sync {
                    sync.trigger_refresh();
                }
                (false, false, false)
            }
            AgendaCmd::RemoteUpdate { generation, entries, error } => {
                if generation == self.remote_generation {
                    self.remote_ics = entries;
                    self.remote_error = error;
                    (true, false, false)
                } else {
                    (false, false, false)
                }
            }
        }
    }

    fn publish_current(
        &self,
        snapshot: &Arc<Mutex<Arc<AgendaSnapshot>>>,
        wakeup_write: Option<&OwnedFd>,
    ) {
        let snap = scan_agenda_snapshot(
            &self.cfg.ics_paths,
            &self.remote_ics,
            self.remote_error.as_deref(),
            self.cfg.has_agenda_sources(),
            self.window_year,
            self.window_month,
        );
        publish_snapshot(snapshot, wakeup_write, snap);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_agenda_worker(
    cfg: CalendarConfig,
    window_year: i32,
    window_month: u8,
    snapshot: Arc<Mutex<Arc<AgendaSnapshot>>>,
    wakeup_write: Option<OwnedFd>,
    ctrl_read: Option<OwnedFd>,
    cmd_tx: mpsc::Sender<AgendaCmd>,
    ctrl_write: Option<Arc<OwnedFd>>,
    cmd_rx: mpsc::Receiver<AgendaCmd>,
) {
    let mut state = AgendaWorkerState {
        cfg,
        window_year,
        window_month: window_month.clamp(1, 12),
        watcher: None,
        remote_generation: 0,
        remote_ics: Vec::new(),
        remote_error: None,
        remote_sync: None,
        cmd_tx,
        ctrl_write,
    };

    if state.cfg.has_agenda_sources() {
        if !state.cfg.ics_paths.is_empty() {
            AgendaWatcher::sync(&mut state.watcher, &state.cfg.ics_paths);
        }
        if !state.cfg.caldav.is_empty() {
            state.remote_ics = preload_caldav_cache(&state.cfg.caldav);
        }
        state.publish_current(&snapshot, wakeup_write.as_ref());
        if !state.cfg.caldav.is_empty() || state.cfg.eds_enabled {
            state.remote_sync = RemoteSyncWorker::spawn(
                state.remote_generation,
                state.cfg.caldav.clone(),
                state.cfg.eds_enabled,
                state.cmd_tx.clone(),
                state.ctrl_write.clone(),
            );
        }
    }

    loop {
        if let Some(ref ctrl_fd) = ctrl_read {
            let mut pollfds = Vec::with_capacity(2);
            pollfds.push(PollFd::new(ctrl_fd.as_fd(), PollFlags::POLLIN));
            // SAFETY: `state.watcher.inotify` remains alive for the duration of `poll()`.
            let inotify_borrowed = state
                .watcher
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
            let (need_rescan, need_watch_sync, shutdown) = state.handle_cmd(cmd);
            if shutdown {
                break;
            }
            if need_watch_sync {
                AgendaWatcher::sync(&mut state.watcher, &state.cfg.ics_paths);
            }
            if need_rescan {
                state.publish_current(&snapshot, wakeup_write.as_ref());
            }
            continue;
        }

        let mut need_rescan = false;
        let mut need_watch_sync = false;
        let mut shutdown = false;

        while let Ok(cmd) = cmd_rx.try_recv() {
            let (rescan, watch_sync, is_shutdown) = state.handle_cmd(cmd);
            need_rescan |= rescan;
            need_watch_sync |= watch_sync;
            if is_shutdown {
                shutdown = true;
                break;
            }
        }

        if shutdown {
            break;
        }

        if let Some(ref mut w) = state.watcher {
            if w.drain_relevant_change() {
                need_rescan = true;
            }
        }

        if need_watch_sync {
            AgendaWatcher::sync(&mut state.watcher, &state.cfg.ics_paths);
        }

        if need_rescan {
            state.publish_current(&snapshot, wakeup_write.as_ref());
        }
    }

    if let Some(sync) = state.remote_sync.take() {
        sync.shutdown_and_join();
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

    #[test]
    fn remote_ics_entries_merge_and_reexpand_across_windows() {
        let dir = unique_temp_dir("remote-merge");
        let local_ics = dir.join("personal.ics");
        fs::write(
            &local_ics,
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:local-1\r\nDTSTART;VALUE=DATE:20260410\r\nSUMMARY:Local Holiday\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        )
        .expect("write local ics");

        let remote_ics = vec![(
            "Work".to_string(),
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:remote-rec\r\nDTSTART;VALUE=DATE:20260415\r\nRRULE:FREQ=MONTHLY;COUNT=3\r\nSUMMARY:Monthly Review\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:remote-timed\r\nDTSTART:20260410T093000\r\nDTEND:20260410T100000\r\nSUMMARY:Morning Standup\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
                .to_string(),
        )];

        let local_paths = vec![local_ics.to_string_lossy().into_owned()];

        let disabled = scan_agenda_snapshot(&[], &[], None, false, 2026, 4);
        assert!(!disabled.enabled);

        let empty_enabled = scan_agenda_snapshot(&[], &[], Some("sync error"), true, 2026, 4);
        assert!(empty_enabled.enabled);
        assert_eq!(empty_enabled.last_error.as_deref(), Some("sync error"));

        let apr_snap = scan_agenda_snapshot(&local_paths, &remote_ics, None, true, 2026, 4);
        assert!(apr_snap.enabled);
        assert!(apr_snap.last_error.is_none());

        let apr10 = apr_snap.events_on(CalendarDate { year: 2026, month: 4, day: 10 });
        assert_eq!(apr10.len(), 2);
        assert_eq!(apr10[0].summary, "Local Holiday");
        assert_eq!(apr10[0].source_label, "personal");
        assert_eq!(apr10[1].summary, "Morning Standup");
        assert_eq!(apr10[1].source_label, "Work");

        // April window [Mar 1, May 31] covers Apr 15 and May 15 occurrences, not Jun 15.
        assert_eq!(apr_snap.event_count_on(CalendarDate { year: 2026, month: 4, day: 15 }), 1);
        assert_eq!(apr_snap.event_count_on(CalendarDate { year: 2026, month: 5, day: 15 }), 1);
        assert_eq!(apr_snap.event_count_on(CalendarDate { year: 2026, month: 6, day: 15 }), 0);

        // Moving to June window [May 1, Jul 31] re-expands remote RRULE without network I/O.
        let jun_snap = scan_agenda_snapshot(&local_paths, &remote_ics, None, true, 2026, 6);
        assert_eq!(jun_snap.event_count_on(CalendarDate { year: 2026, month: 4, day: 15 }), 0);
        assert_eq!(jun_snap.event_count_on(CalendarDate { year: 2026, month: 5, day: 15 }), 1);
        assert_eq!(jun_snap.event_count_on(CalendarDate { year: 2026, month: 6, day: 15 }), 1);

        // Test generation filtering and window re-expansion via AgendaWorkerState.
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let mut worker_state = AgendaWorkerState {
            cfg: CalendarConfig {
                ics_paths: local_paths.clone(),
                caldav: vec![CalDavAccountConfig {
                    url: "https://cal.example.com/work/".to_string(),
                    username: None,
                    password_cmd: Vec::new(),
                    label: Some("Work".to_string()),
                }],
                eds_enabled: false,
                ..CalendarConfig::default()
            },
            window_year: 2026,
            window_month: 4,
            watcher: None,
            remote_generation: 2,
            remote_ics: Vec::new(),
            remote_error: None,
            remote_sync: None,
            cmd_tx,
            ctrl_write: None,
        };

        // Stale generation update is ignored.
        let (rescan_stale, _, _) = worker_state.handle_cmd(AgendaCmd::RemoteUpdate {
            generation: 1,
            entries: remote_ics.clone(),
            error: Some("stale".to_string()),
        });
        assert!(!rescan_stale);
        assert!(worker_state.remote_ics.is_empty());

        // Matching generation updates remote_ics and triggers rescan.
        let (rescan_ok, _, _) = worker_state.handle_cmd(AgendaCmd::RemoteUpdate {
            generation: 2,
            entries: remote_ics,
            error: None,
        });
        assert!(rescan_ok);

        let snap_store = Arc::new(Mutex::new(Arc::new(AgendaSnapshot::default())));
        worker_state.publish_current(&snap_store, None);
        assert_eq!(
            snap_store
                .lock()
                .expect("snap lock")
                .event_count_on(CalendarDate { year: 2026, month: 6, day: 15 }),
            0
        );

        let (rescan_win, _, _) = worker_state.handle_cmd(AgendaCmd::SetWindow(2026, 6));
        assert!(rescan_win);
        worker_state.publish_current(&snap_store, None);
        assert_eq!(
            snap_store
                .lock()
                .expect("snap lock")
                .event_count_on(CalendarDate { year: 2026, month: 6, day: 15 }),
            1
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn agenda_runtime_stays_unstarted_without_sources_and_tracks_window_until_enabled() {
        let rt = AgendaRuntime::start(CalendarConfig::default(), 2026, 4);
        assert!(!rt.is_started());
        assert!(rt.wakeup_fd().is_none());
        assert!(!rt.drain_wakeup());
        rt.refresh_now();
        assert!(!rt.is_started());

        rt.set_window(2027, 15);
        assert!(!rt.is_started());
        let clamped_hi = rt.snapshot();
        assert!(!clamped_hi.enabled);
        assert_eq!(clamped_hi.window_year, 2027);
        assert_eq!(clamped_hi.window_month, 12);

        rt.set_window(2026, 0);
        let clamped_lo = rt.snapshot();
        assert_eq!(clamped_lo.window_year, 2026);
        assert_eq!(clamped_lo.window_month, 1);

        rt.set_window(2026, 4);
        rt.set_config(CalendarConfig::default());
        assert!(!rt.is_started());

        let dir = unique_temp_dir("lazy-enable");
        let ics_path = dir.join("work.ics");
        fs::write(
            &ics_path,
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:lazy-1\r\nDTSTART;VALUE=DATE:20260410\r\nSUMMARY:Lazy Agenda Event\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        )
        .expect("write lazy test ics");

        rt.set_config(CalendarConfig {
            ics_paths: vec![ics_path.to_string_lossy().into_owned()],
            ..CalendarConfig::default()
        });
        assert!(rt.is_started());
        assert!(wait_for_wakeup(&rt, 2000));
        assert!(rt.drain_wakeup());

        let snap = rt.snapshot();
        assert!(snap.enabled);
        assert_eq!(snap.window_year, 2026);
        assert_eq!(snap.window_month, 4);
        assert_eq!(
            snap.events_on(CalendarDate { year: 2026, month: 4, day: 10 })[0].summary,
            "Lazy Agenda Event"
        );

        drop(rt);
        let _ = fs::remove_dir_all(&dir);
    }
}
