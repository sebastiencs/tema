use std::{
    ffi::OsStr,
    os::{fd::OwnedFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
};

use zbus::{fdo::PropertiesProxy, names::InterfaceName};

use super::{unwrap_variant, update_snapshot, DbusSnapshot};

pub const LOCALE1_DEST: &str = "org.freedesktop.locale1";
pub const LOCALE1_PATH: &str = "/org/freedesktop/locale1";
pub const LOCALE1_IFACE: &str = "org.freedesktop.locale1";

const LOCALE1_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(LOCALE1_IFACE);
const FCITX5_DEST: &str = "org.fcitx.Fcitx5";
const IBUS_DEST: &str = "org.freedesktop.IBus";

static LOCALE_OP_LOCK: Mutex<()> = Mutex::new(());
static LOCALE_GEN: AtomicU64 = AtomicU64::new(0);

/// Detected desktop input method framework.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ImeFramework {
    #[default]
    None,
    Fcitx5,
    IBus,
}

/// Active input method status and optional configurator binary in `PATH`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImeStatus {
    pub active: ImeFramework,
    pub config_tool: Option<String>,
}

/// Snapshot of system locale settings, installed UTF-8 locales, and IME status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocaleState {
    pub initialized: bool,
    pub available: bool,
    pub lang: String,
    pub lc_time: Option<String>,
    pub lc_numeric: Option<String>,
    pub lc_monetary: Option<String>,
    pub lc_measurement: Option<String>,
    pub available_locales: Vec<String>,
    pub ime: ImeStatus,
    pub pending_relogin: bool,
    pub last_error: Option<String>,
}

/// Commands handled by the lazy locale & IME worker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LocaleCommand {
    Refresh,
    SetLocale {
        lang: String,
        lc_time: Option<String>,
        lc_numeric: Option<String>,
        lc_monetary: Option<String>,
        lc_measurement: Option<String>,
    },
}

/// Parses `org.freedesktop.locale1` `Locale` property entries (`"KEY=VALUE"`) into
/// `(LANG, LC_TIME, LC_NUMERIC, LC_MONETARY, LC_MEASUREMENT)`.
pub fn parse_locale_entries(
    entries: &[String],
) -> (String, Option<String>, Option<String>, Option<String>, Option<String>) {
    let mut lang = String::new();
    let mut lc_time = None;
    let mut lc_numeric = None;
    let mut lc_monetary = None;
    let mut lc_measurement = None;

    for entry in entries {
        let Some((key, val)) = entry.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        let non_empty = (!val.is_empty()).then(|| val.to_string());
        match key {
            "LANG" => {
                lang = non_empty.unwrap_or_default();
            }
            "LC_TIME" => lc_time = non_empty,
            "LC_NUMERIC" => lc_numeric = non_empty,
            "LC_MONETARY" => lc_monetary = non_empty,
            "LC_MEASUREMENT" => lc_measurement = non_empty,
            _ => {}
        }
    }

    (lang, lc_time, lc_numeric, lc_monetary, lc_measurement)
}

/// Formats `LANG` and optional `LC_*` overrides into `org.freedesktop.locale1` `"KEY=VALUE"` entries.
pub fn format_locale_entries(
    lang: &str,
    lc_time: Option<&str>,
    lc_numeric: Option<&str>,
    lc_monetary: Option<&str>,
    lc_measurement: Option<&str>,
) -> Vec<String> {
    let mut entries = Vec::new();
    let lang = lang.trim();
    if !lang.is_empty() {
        entries.push(format!("LANG={lang}"));
    }
    for (key, value) in [
        ("LC_TIME", lc_time),
        ("LC_NUMERIC", lc_numeric),
        ("LC_MONETARY", lc_monetary),
        ("LC_MEASUREMENT", lc_measurement),
    ] {
        if let Some(val) = value.map(str::trim).filter(|v| !v.is_empty()) {
            entries.push(format!("{key}={val}"));
        }
    }
    entries
}

/// Merge newly formatted tracked locale entries (`LANG`, `LC_TIME`, `LC_NUMERIC`,
/// `LC_MONETARY`, `LC_MEASUREMENT`) with any untracked `LC_*` entries from `existing`.
fn merge_locale_entries(existing: &[String], tracked: Vec<String>) -> Vec<String> {
    let mut merged = tracked;
    for entry in existing {
        let key = entry.split_once('=').map(|(k, _)| k.trim());
        if !matches!(
            key,
            Some("LANG" | "LC_TIME" | "LC_NUMERIC" | "LC_MONETARY" | "LC_MEASUREMENT")
        ) {
            merged.push(entry.clone());
        }
    }
    merged
}

fn normalize_utf8_locale(token: &str) -> Option<String> {
    if matches!(token, "C" | "POSIX") {
        return None;
    }
    let (base, rest) = token.split_once('.')?;
    if matches!(base, "C" | "POSIX") {
        return None;
    }
    let (codeset, modifier) = match rest.split_once('@') {
        Some((c, m)) => (c, Some(m)),
        None => (rest, None),
    };
    if !(codeset.eq_ignore_ascii_case("utf8") || codeset.eq_ignore_ascii_case("utf-8")) {
        return None;
    }
    let normalized = match modifier {
        Some(m) if !m.is_empty() => format!("{base}.UTF-8@{m}"),
        _ => format!("{base}.UTF-8"),
    };
    if normalized == "C.UTF-8" {
        return None;
    }
    Some(normalized)
}

/// Parses `locale -a` or `/etc/locale.gen` output into sorted, deduplicated UTF-8 locale names.
pub fn parse_installed_locales(output: &str) -> Vec<String> {
    let mut locales = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(token) = trimmed.split_whitespace().next() else {
            continue;
        };
        if let Some(normalized) = normalize_utf8_locale(token) {
            locales.push(normalized);
        }
    }
    locales.sort();
    locales.dedup();
    locales
}

/// Discovers installed UTF-8 locales via `locale -a`, falling back to `/etc/locale.gen`.
pub fn discover_installed_locales() -> Vec<String> {
    if let Ok(output) = std::process::Command::new("locale").arg("-a").output() {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let locales = parse_installed_locales(&stdout);
            if !locales.is_empty() {
                return locales;
            }
        }
    }
    match std::fs::read_to_string("/etc/locale.gen") {
        Ok(content) => parse_installed_locales(&content),
        Err(_) => Vec::new(),
    }
}

fn is_executable_file(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

fn find_in_path(bin: &str, path_env: Option<&OsStr>) -> bool {
    let Some(path_env) = path_env.filter(|v| !v.is_empty()) else {
        return false;
    };
    std::env::split_paths(path_env)
        .any(|dir| !dir.as_os_str().is_empty() && is_executable_file(&dir.join(bin)))
}

fn ibus_bus_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("ibus/bus"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".config/ibus/bus"))
}

fn is_ibus_bus_file_live(content: &str) -> bool {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(pid_str) = trimmed.strip_prefix("IBUS_DAEMON_PID=") {
            if let Ok(pid) = pid_str.trim().parse::<u32>() {
                if pid > 0 {
                    let comm_path = format!("/proc/{pid}/comm");
                    if let Ok(comm) = std::fs::read_to_string(&comm_path) {
                        if comm.trim().starts_with("ibus") {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

fn has_live_ibus_bus_socket() -> bool {
    let Some(dir) = ibus_bus_dir() else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(content) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        if is_ibus_bus_file_live(&content) {
            return true;
        }
    }
    false
}

async fn bus_name_has_owner(dbus: &zbus::fdo::DBusProxy<'_>, name: &str) -> bool {
    let Ok(bus_name) = zbus::names::BusName::try_from(name) else {
        return false;
    };
    matches!(dbus.name_has_owner(bus_name).await, Ok(true))
}

/// Detects active Fcitx5 or IBus input method frameworks and their configurator tools in `PATH`.
pub async fn detect_ime(session_conn: Option<&zbus::Connection>) -> ImeStatus {
    let dbus = match session_conn {
        Some(conn) => zbus::fdo::DBusProxy::new(conn).await.ok(),
        None => None,
    };

    let fcitx5_owned = match dbus.as_ref() {
        Some(proxy) => bus_name_has_owner(proxy, FCITX5_DEST).await,
        None => false,
    };
    if fcitx5_owned {
        let path_env = std::env::var_os("PATH");
        let config_tool = find_in_path("fcitx5-configtool", path_env.as_deref())
            .then(|| "fcitx5-configtool".to_string());
        return ImeStatus { active: ImeFramework::Fcitx5, config_tool };
    }

    let ibus_owned = match dbus.as_ref() {
        Some(proxy) => bus_name_has_owner(proxy, IBUS_DEST).await,
        None => false,
    };
    if ibus_owned || has_live_ibus_bus_socket() {
        let path_env = std::env::var_os("PATH");
        let config_tool =
            find_in_path("ibus-setup", path_env.as_deref()).then(|| "ibus-setup".to_string());
        return ImeStatus { active: ImeFramework::IBus, config_tool };
    }

    ImeStatus { active: ImeFramework::None, config_tool: None }
}

async fn fetch_locale_entries(conn: &zbus::Connection) -> Result<Vec<String>, String> {
    let proxy = PropertiesProxy::builder(conn)
        .destination(LOCALE1_DEST)
        .path(LOCALE1_PATH)
        .build()
        .await
        .map_err(|err| err.to_string())?;
    let val = proxy
        .get(LOCALE1_IFACE_NAME, "Locale")
        .await
        .map_err(|err| err.to_string())?;
    unwrap_variant(&val)
        .try_to_owned()
        .ok()
        .and_then(|ov| Vec::<String>::try_from(ov).ok())
        .ok_or_else(|| "invalid Locale property type".to_string())
}

fn apply_locale_refresh(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    available_locales: Vec<String>,
    ime: ImeStatus,
    fetched_entries: Option<Vec<String>>,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        let prev = snap.locale.clone();
        snap.locale.initialized = true;
        snap.locale.available_locales = available_locales;
        snap.locale.ime = ime;
        snap.locale.last_error = None;
        if let Some(entries) = fetched_entries {
            let (lang, lc_time, lc_numeric, lc_monetary, lc_measurement) =
                parse_locale_entries(&entries);
            snap.locale.available = true;
            snap.locale.lang = lang;
            snap.locale.lc_time = lc_time;
            snap.locale.lc_numeric = lc_numeric;
            snap.locale.lc_monetary = lc_monetary;
            snap.locale.lc_measurement = lc_measurement;
        } else {
            snap.locale.available = false;
        }
        snap.locale != prev
    });
}

#[allow(clippy::too_many_arguments)]
fn apply_set_locale_success(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    requested_lang: String,
    requested_lc_time: Option<String>,
    requested_lc_numeric: Option<String>,
    requested_lc_monetary: Option<String>,
    requested_lc_measurement: Option<String>,
    refetched_entries: Option<Vec<String>>,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        match refetched_entries {
            Some(entries) => {
                let (lang, lc_time, lc_numeric, lc_monetary, lc_measurement) =
                    parse_locale_entries(&entries);
                snap.locale.lang = lang;
                snap.locale.lc_time = lc_time;
                snap.locale.lc_numeric = lc_numeric;
                snap.locale.lc_monetary = lc_monetary;
                snap.locale.lc_measurement = lc_measurement;
            }
            None => {
                snap.locale.lang = requested_lang;
                snap.locale.lc_time = requested_lc_time;
                snap.locale.lc_numeric = requested_lc_numeric;
                snap.locale.lc_monetary = requested_lc_monetary;
                snap.locale.lc_measurement = requested_lc_measurement;
            }
        }
        snap.locale.pending_relogin = true;
        snap.locale.last_error = None;
        true
    });
}

fn apply_set_locale_error(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    err_msg: String,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        snap.locale.last_error = Some(err_msg);
        true
    });
}

/// Spawns a detached worker thread (`"tema-locale-op"`) to execute a locale/IME command
/// without blocking the D-Bus runtime loop or `DbusRuntime::drop()`.
pub(super) fn spawn_locale_command(
    system_conn: Option<zbus::Connection>,
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    cmd: LocaleCommand,
) {
    let expected_gen = match &cmd {
        LocaleCommand::SetLocale { .. } => LOCALE_GEN.fetch_add(1, Ordering::AcqRel) + 1,
        LocaleCommand::Refresh => LOCALE_GEN.load(Ordering::Acquire),
    };
    let snapshot_err = Arc::clone(&snapshot);
    let wakeup_err = wakeup_write_fd.clone();
    if let Err(err) = thread::Builder::new()
        .name("tema-locale-op".to_string())
        .spawn(move || {
            let _guard = LOCALE_OP_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            if LOCALE_GEN.load(Ordering::Acquire) != expected_gen {
                return;
            }
            zbus::block_on(execute_locale_command(
                system_conn,
                &snapshot,
                wakeup_write_fd.as_deref(),
                cmd,
            ));
        })
    {
        log::warn!("failed to spawn tema-locale-op thread: {err}");
        update_snapshot(&snapshot_err, wakeup_err.as_deref(), |snap| {
            snap.locale.initialized = true;
            snap.locale.last_error = Some(format!("Failed to start locale worker: {err}"));
            true
        });
    }
}

pub(super) async fn execute_locale_command(
    system_conn: Option<zbus::Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: LocaleCommand,
) {
    match cmd {
        LocaleCommand::Refresh => {
            let available_locales = discover_installed_locales();
            let session_conn = zbus::Connection::session().await.ok();
            let ime = detect_ime(session_conn.as_ref()).await;
            let fetched_entries = match system_conn.as_ref() {
                Some(conn) => fetch_locale_entries(conn).await.ok(),
                None => None,
            };
            apply_locale_refresh(
                snapshot,
                wakeup_write_fd,
                available_locales,
                ime,
                fetched_entries,
            );
        }
        LocaleCommand::SetLocale { lang, lc_time, lc_numeric, lc_monetary, lc_measurement } => {
            let Some(conn) = system_conn.as_ref() else {
                apply_set_locale_error(
                    snapshot,
                    wakeup_write_fd,
                    "System D-Bus unavailable".to_string(),
                );
                return;
            };
            let entries = format_locale_entries(
                &lang,
                lc_time.as_deref(),
                lc_numeric.as_deref(),
                lc_monetary.as_deref(),
                lc_measurement.as_deref(),
            );
            let existing = fetch_locale_entries(conn).await.unwrap_or_default();
            let entries = merge_locale_entries(&existing, entries);
            match conn
                .call_method(
                    Some(LOCALE1_DEST),
                    LOCALE1_PATH,
                    Some(LOCALE1_IFACE),
                    "SetLocale",
                    &(entries, true),
                )
                .await
            {
                Ok(_) => {
                    let refetched = fetch_locale_entries(conn).await.ok();
                    apply_set_locale_success(
                        snapshot,
                        wakeup_write_fd,
                        lang,
                        lc_time,
                        lc_numeric,
                        lc_monetary,
                        lc_measurement,
                        refetched,
                    );
                }
                Err(err) => {
                    log::warn!("locale1 SetLocale failed: {err}");
                    apply_set_locale_error(
                        snapshot,
                        wakeup_write_fd,
                        format!("Failed to update locale: {err}"),
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::dbus::create_wakeup_pipe, std::os::fd::AsRawFd};

    fn drain_fd(read_fd: &OwnedFd) -> usize {
        let mut buf = [0u8; 64];
        let mut total = 0;
        loop {
            let rc = unsafe { libc::read(read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if rc > 0 {
                total += rc as usize;
            } else {
                break;
            }
        }
        total
    }

    #[test]
    fn parse_and_format_locale_entries_roundtrip() {
        let formatted = format_locale_entries(
            "en_US.UTF-8",
            Some("de_DE.UTF-8"),
            None,
            Some("fr_FR.UTF-8"),
            Some("en_GB.UTF-8"),
        );
        assert_eq!(
            formatted,
            vec![
                "LANG=en_US.UTF-8",
                "LC_TIME=de_DE.UTF-8",
                "LC_MONETARY=fr_FR.UTF-8",
                "LC_MEASUREMENT=en_GB.UTF-8",
            ]
        );

        let parsed = parse_locale_entries(&formatted);
        assert_eq!(
            parsed,
            (
                "en_US.UTF-8".to_string(),
                Some("de_DE.UTF-8".to_string()),
                None,
                Some("fr_FR.UTF-8".to_string()),
                Some("en_GB.UTF-8".to_string()),
            )
        );

        // Ignores unknown keys and treats empty values as unset.
        let with_noise = vec![
            "LC_PAPER=en_US.UTF-8".to_string(),
            "LANG=ja_JP.UTF-8".to_string(),
            "LC_NUMERIC=".to_string(),
            "invalid-entry".to_string(),
        ];
        assert_eq!(
            parse_locale_entries(&with_noise),
            ("ja_JP.UTF-8".to_string(), None, None, None, None)
        );
    }

    #[test]
    fn parse_installed_locales_normalizes_utf8_and_dedups() {
        let sample = "\
# /etc/locale.gen or locale -a sample
   
C
C.utf8
C.UTF-8
POSIX
en_US.utf8
en_US.UTF-8 UTF-8
fr_FR.utf8
de_DE.UTF-8 UTF-8
en_GB.iso88591
# ja_JP.UTF-8 UTF-8
sr_RS.utf8@latin
fr_FR@euro ISO-8859-15
";
        assert_eq!(
            parse_installed_locales(sample),
            vec!["de_DE.UTF-8", "en_US.UTF-8", "fr_FR.UTF-8", "sr_RS.UTF-8@latin",]
        );
    }

    #[test]
    fn refresh_without_system_conn_marks_unavailable_and_preserves_pending_relogin() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.locale.pending_relogin = true;
            snap.locale.last_error = Some("stale error".to_string());
        }
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        apply_locale_refresh(
            &snapshot,
            Some(&write_fd),
            vec!["en_US.UTF-8".to_string()],
            ImeStatus { active: ImeFramework::Fcitx5, config_tool: None },
            None,
        );

        let snap = snapshot.lock().unwrap();
        assert!(snap.locale.initialized);
        assert!(!snap.locale.available);
        assert!(snap.locale.pending_relogin);
        assert_eq!(snap.locale.last_error, None);
        assert_eq!(snap.locale.available_locales, vec!["en_US.UTF-8".to_string()]);
        assert_eq!(snap.locale.ime.active, ImeFramework::Fcitx5);
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn set_locale_without_system_conn_sets_error_and_wakes_ui() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        zbus::block_on(execute_locale_command(
            None,
            &snapshot,
            Some(&write_fd),
            LocaleCommand::SetLocale {
                lang: "en_US.UTF-8".to_string(),
                lc_time: None,
                lc_numeric: None,
                lc_monetary: None,
                lc_measurement: None,
            },
        ));

        let snap = snapshot.lock().unwrap();
        assert_eq!(snap.locale.last_error.as_deref(), Some("System D-Bus unavailable"));
        assert!(!snap.locale.pending_relogin);
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn set_locale_success_keeps_requested_values_when_refetch_fails() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.locale.initialized = true;
            snap.locale.available = true;
            snap.locale.lang = "en_US.UTF-8".to_string();
            snap.locale.available_locales =
                vec!["de_DE.UTF-8".to_string(), "en_US.UTF-8".to_string()];
            snap.locale.ime = ImeStatus { active: ImeFramework::IBus, config_tool: None };
            snap.locale.last_error = Some("previous error".to_string());
        }
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        apply_set_locale_success(
            &snapshot,
            Some(&write_fd),
            "de_DE.UTF-8".to_string(),
            Some("en_GB.UTF-8".to_string()),
            None,
            Some("de_DE.UTF-8".to_string()),
            None,
            None,
        );

        let snap = snapshot.lock().unwrap();
        assert!(snap.locale.initialized);
        assert!(snap.locale.available);
        assert!(snap.locale.pending_relogin);
        assert_eq!(snap.locale.last_error, None);
        assert_eq!(snap.locale.lang, "de_DE.UTF-8");
        assert_eq!(snap.locale.lc_time.as_deref(), Some("en_GB.UTF-8"));
        assert_eq!(snap.locale.lc_numeric, None);
        assert_eq!(snap.locale.lc_monetary.as_deref(), Some("de_DE.UTF-8"));
        assert_eq!(snap.locale.lc_measurement, None);
        assert_eq!(
            snap.locale.available_locales,
            vec!["de_DE.UTF-8".to_string(), "en_US.UTF-8".to_string()]
        );
        assert_eq!(snap.locale.ime.active, ImeFramework::IBus);
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn set_locale_success_uses_refetched_values_when_refetch_succeeds() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        {
            let mut snap = snapshot.lock().unwrap();
            snap.locale.initialized = true;
            snap.locale.available = true;
        }
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();

        apply_set_locale_success(
            &snapshot,
            Some(&write_fd),
            "fr_FR.UTF-8".to_string(),
            None,
            None,
            None,
            None,
            Some(vec!["LANG=fr_FR.UTF-8".to_string(), "LC_TIME=de_DE.UTF-8".to_string()]),
        );

        let snap = snapshot.lock().unwrap();
        assert!(snap.locale.pending_relogin);
        assert_eq!(snap.locale.last_error, None);
        assert_eq!(snap.locale.lang, "fr_FR.UTF-8");
        assert_eq!(snap.locale.lc_time.as_deref(), Some("de_DE.UTF-8"));
        assert!(drain_fd(&read_fd) > 0);
    }

    #[test]
    fn merge_locale_entries_preserves_untracked_lc_categories() {
        let existing = vec![
            "LANG=en_US.UTF-8".to_string(),
            "LC_TIME=en_GB.UTF-8".to_string(),
            "LC_NUMERIC=en_US.UTF-8".to_string(),
            "LC_MONETARY=en_US.UTF-8".to_string(),
            "LC_MEASUREMENT=en_US.UTF-8".to_string(),
            "LC_PAPER=de_DE.UTF-8".to_string(),
            "LC_COLLATE=C".to_string(),
            "LC_ADDRESS=fr_FR.UTF-8".to_string(),
            "LC_TELEPHONE=fr_FR.UTF-8".to_string(),
            "LC_NAME=fr_FR.UTF-8".to_string(),
            "LC_IDENTIFICATION=fr_FR.UTF-8".to_string(),
        ];
        let tracked = format_locale_entries(
            "de_DE.UTF-8",
            Some("de_DE.UTF-8"),
            None,
            Some("fr_FR.UTF-8"),
            None,
        );

        let merged = merge_locale_entries(&existing, tracked);
        assert_eq!(
            merged,
            vec![
                "LANG=de_DE.UTF-8",
                "LC_TIME=de_DE.UTF-8",
                "LC_MONETARY=fr_FR.UTF-8",
                "LC_PAPER=de_DE.UTF-8",
                "LC_COLLATE=C",
                "LC_ADDRESS=fr_FR.UTF-8",
                "LC_TELEPHONE=fr_FR.UTF-8",
                "LC_NAME=fr_FR.UTF-8",
                "LC_IDENTIFICATION=fr_FR.UTF-8",
            ]
        );
    }
}
