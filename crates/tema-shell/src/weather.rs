use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{ErrorKind, Write},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use {
    serde::Deserialize,
    tema_dbus::{
        blocking::BlockingClient,
        wire::{Message, Value},
    },
};

use crate::config::{GeoCoord, TemperatureUnit, WeatherConfig, WindSpeedUnit};

pub const WEATHER_REFRESH_INTERVAL_SECS: u64 = 1800; // 30 minutes
pub const WEATHER_HTTP_TIMEOUT_SECS: u64 = 10;
pub const WEATHER_MAX_BODY_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB

const FORECAST_BASE_URL: &str = "https://api.open-meteo.com/v1/forecast";
const GEOCODING_BASE_URL: &str = "https://geocoding-api.open-meteo.com/v1/search";
const GEOCLUE_DEST: &str = "org.freedesktop.GeoClue2";
const GEOCLUE_MANAGER_PATH: &str = "/org/freedesktop/GeoClue2/Manager";
const GEOCLUE_MANAGER_IFACE: &str = "org.freedesktop.GeoClue2.Manager";
const GEOCLUE_CLIENT_IFACE: &str = "org.freedesktop.GeoClue2.Client";
const GEOCLUE_LOCATION_IFACE: &str = "org.freedesktop.GeoClue2.Location";
const GEOCLUE_TIMEOUT_SECS: u64 = 5;

static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GeoSearchResult {
    pub name: String,
    pub admin1: Option<String>,
    pub country: Option<String>,
    pub latitude: f64,
    pub longitude: f64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DailyForecast {
    pub date: String, // "YYYY-MM-DD"
    pub weather_code: u16,
    pub temp_max_c: f32,
    pub temp_min_c: f32,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WeatherData {
    pub location_name: String,
    pub latitude: f64,
    pub longitude: f64,
    pub temp_c: f32,
    pub feels_like_c: f32,
    pub temp_max_c: f32,
    pub temp_min_c: f32,
    pub wind_kmh: f32,
    pub humidity_pct: u8,
    pub weather_code: u16,
    pub is_day: bool,
    pub daily: Vec<DailyForecast>, // up to 4 days
    pub fetched_at_unix: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WeatherSnapshot {
    pub data: Option<WeatherData>,
    pub loading: bool,
    pub last_error: Option<String>,
}

/// Maps WMO weather interpretation code (0..=99) to `(nerd_font_glyph, short_label)`.
pub fn wmo_icon_and_label(code: u16, is_day: bool) -> (&'static str, &'static str) {
    match code {
        0 => {
            if is_day {
                ("\u{f0599}", "Clear")
            } else {
                ("\u{f0594}", "Clear")
            }
        }
        1 => {
            if is_day {
                ("\u{f0599}", "Mostly Clear")
            } else {
                ("\u{f0594}", "Mostly Clear")
            }
        }
        2 => {
            if is_day {
                ("\u{f0595}", "Partly Cloudy")
            } else {
                ("\u{f0f31}", "Partly Cloudy")
            }
        }
        3 => ("\u{f0590}", "Overcast"),
        45 | 48 => ("\u{f0591}", "Fog"),
        51 | 53 | 55 => ("\u{f0597}", "Drizzle"),
        56 | 57 => ("\u{f067f}", "Freezing Drizzle"),
        61 | 63 => ("\u{f0597}", "Rain"),
        65 => ("\u{f0596}", "Heavy Rain"),
        66 | 67 => ("\u{f067f}", "Freezing Rain"),
        71 | 73 | 75 | 77 => ("\u{f0598}", "Snow"),
        80 | 81 => ("\u{f0597}", "Showers"),
        82 => ("\u{f0596}", "Heavy Showers"),
        85 | 86 => ("\u{f0598}", "Snow Showers"),
        95 => ("\u{f0593}", "Thunderstorm"),
        96 | 99 => ("\u{f067e}", "Thunderstorm"),
        _ => {
            if is_day {
                ("\u{f0595}", "Unknown")
            } else {
                ("\u{f0590}", "Unknown")
            }
        }
    }
}

/// Formats temperature according to `TemperatureUnit` (e.g. `"21°C"` / `"70°F"`).
pub fn format_temp(temp_c: f32, unit: TemperatureUnit) -> String {
    let val = match unit {
        TemperatureUnit::Celsius => temp_c,
        TemperatureUnit::Fahrenheit => temp_c * 9.0 / 5.0 + 32.0,
    };
    let rounded = val.round() as i32;
    match unit {
        TemperatureUnit::Celsius => format!("{rounded}°C"),
        TemperatureUnit::Fahrenheit => format!("{rounded}°F"),
    }
}

/// Formats wind speed according to `WindSpeedUnit` (e.g. `"14 km/h"` / `"9 mph"`).
pub fn format_wind(wind_kmh: f32, unit: WindSpeedUnit) -> String {
    let val = match unit {
        WindSpeedUnit::Kmh => wind_kmh,
        WindSpeedUnit::Mph => wind_kmh * 0.621_371,
    };
    let rounded = val.round() as i32;
    match unit {
        WindSpeedUnit::Kmh => format!("{rounded} km/h"),
        WindSpeedUnit::Mph => format!("{rounded} mph"),
    }
}

fn deserialize_is_day<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum DayFlag {
        Bool(bool),
        Int(i64),
    }

    match DayFlag::deserialize(deserializer)? {
        DayFlag::Bool(b) => Ok(b),
        DayFlag::Int(i) => Ok(i != 0),
    }
}

#[derive(Deserialize)]
struct OpenMeteoCurrent {
    temperature_2m: f32,
    relative_humidity_2m: f32,
    apparent_temperature: f32,
    #[serde(deserialize_with = "deserialize_is_day")]
    is_day: bool,
    weather_code: u16,
    wind_speed_10m: f32,
}

#[derive(Deserialize)]
struct OpenMeteoDaily {
    #[serde(default)]
    time: Vec<String>,
    #[serde(default)]
    weather_code: Vec<u16>,
    #[serde(default)]
    temperature_2m_max: Vec<f32>,
    #[serde(default)]
    temperature_2m_min: Vec<f32>,
}

#[derive(Deserialize)]
struct OpenMeteoForecastResponse {
    #[serde(default)]
    error: Option<bool>,
    #[serde(default)]
    reason: Option<String>,
    current: Option<OpenMeteoCurrent>,
    daily: Option<OpenMeteoDaily>,
}

/// Parses an Open-Meteo `/v1/forecast` JSON response into `WeatherData`.
pub fn parse_open_meteo_forecast(
    json: &str,
    location_name: String,
    lat: f64,
    lon: f64,
    now_unix: u64,
) -> Result<WeatherData, String> {
    let resp: OpenMeteoForecastResponse = serde_json::from_str(json)
        .map_err(|err| format!("invalid Open-Meteo forecast JSON: {err}"))?;

    if resp.error.unwrap_or(false) {
        return Err(resp
            .reason
            .unwrap_or_else(|| "Open-Meteo forecast API returned an error".to_string()));
    }

    let current = resp
        .current
        .ok_or_else(|| "Open-Meteo forecast JSON missing `current` object".to_string())?;

    let mut daily = Vec::new();
    if let Some(d) = resp.daily {
        let count = d
            .time
            .len()
            .min(d.weather_code.len())
            .min(d.temperature_2m_max.len())
            .min(d.temperature_2m_min.len())
            .min(4);
        for i in 0..count {
            daily.push(DailyForecast {
                date: d.time[i].clone(),
                weather_code: d.weather_code[i],
                temp_max_c: d.temperature_2m_max[i],
                temp_min_c: d.temperature_2m_min[i],
            });
        }
    }

    let (temp_max_c, temp_min_c) = daily
        .first()
        .map(|d| (d.temp_max_c, d.temp_min_c))
        .unwrap_or((current.temperature_2m, current.temperature_2m));

    Ok(WeatherData {
        location_name,
        latitude: lat,
        longitude: lon,
        temp_c: current.temperature_2m,
        feels_like_c: current.apparent_temperature,
        temp_max_c,
        temp_min_c,
        wind_kmh: current.wind_speed_10m,
        humidity_pct: current.relative_humidity_2m.round().clamp(0.0, 100.0) as u8,
        weather_code: current.weather_code,
        is_day: current.is_day,
        daily,
        fetched_at_unix: now_unix,
    })
}

#[derive(Deserialize)]
struct OpenMeteoGeocodingItem {
    name: String,
    #[serde(default)]
    admin1: Option<String>,
    #[serde(default)]
    country: Option<String>,
    latitude: f64,
    longitude: f64,
}

#[derive(Deserialize)]
struct OpenMeteoGeocodingResponse {
    #[serde(default)]
    error: Option<bool>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    results: Option<Vec<OpenMeteoGeocodingItem>>,
}

/// Parses an Open-Meteo `/v1/search` geocoding JSON response into up to 6 `GeoSearchResult`s.
pub fn parse_open_meteo_geocoding(json: &str) -> Result<Vec<GeoSearchResult>, String> {
    let resp: OpenMeteoGeocodingResponse = serde_json::from_str(json)
        .map_err(|err| format!("invalid Open-Meteo geocoding JSON: {err}"))?;

    if resp.error.unwrap_or(false) {
        return Err(resp
            .reason
            .unwrap_or_else(|| "Open-Meteo geocoding API returned an error".to_string()));
    }

    let items = resp.results.unwrap_or_default();
    Ok(items
        .into_iter()
        .take(6)
        .map(|item| GeoSearchResult {
            name: item.name,
            admin1: item.admin1.filter(|s| !s.trim().is_empty()),
            country: item.country.filter(|s| !s.trim().is_empty()),
            latitude: item.latitude,
            longitude: item.longitude,
        })
        .collect())
}

fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else if byte == b' ' {
            out.push_str("%20");
        } else {
            out.push('%');
            let hi = (byte >> 4) & 0xf;
            let lo = byte & 0xf;
            out.push(
                char::from_digit(u32::from(hi), 16)
                    .unwrap_or('0')
                    .to_ascii_uppercase(),
            );
            out.push(
                char::from_digit(u32::from(lo), 16)
                    .unwrap_or('0')
                    .to_ascii_uppercase(),
            );
        }
    }
    out
}

fn build_http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(WEATHER_HTTP_TIMEOUT_SECS)))
        .build()
        .into()
}

fn http_get_string(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    let mut resp = agent
        .get(url)
        .call()
        .map_err(|err| format!("HTTP request failed: {err}"))?;
    resp.body_mut()
        .with_config()
        .limit(WEATHER_MAX_BODY_BYTES)
        .read_to_string()
        .map_err(|err| format!("failed to read HTTP body: {err}"))
}

/// Queries Open-Meteo geocoding HTTPS endpoint synchronously (called on background thread in `tema-settings`).
pub fn search_locations_blocking(query: &str) -> Result<Vec<GeoSearchResult>, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let encoded = percent_encode_query(trimmed);
    let url = format!("{GEOCODING_BASE_URL}?name={encoded}&count=6&language=en&format=json");
    let agent = build_http_agent();
    let body = http_get_string(&agent, &url)?;
    parse_open_meteo_geocoding(&body)
}

fn fetch_open_meteo_forecast_blocking(
    agent: &ureq::Agent,
    lat: f64,
    lon: f64,
    location_name: String,
    now_unix: u64,
) -> Result<WeatherData, String> {
    let url = format!(
        "{FORECAST_BASE_URL}?latitude={lat:.4}&longitude={lon:.4}&current=temperature_2m,relative_humidity_2m,apparent_temperature,is_day,weather_code,wind_speed_10m&daily=weather_code,temperature_2m_max,temperature_2m_min&timezone=auto&forecast_days=4"
    );
    let body = http_get_string(agent, &url)?;
    parse_open_meteo_forecast(&body, location_name, lat, lon, now_unix)
}

fn weather_cache_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("tema-shell/weather.json"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".cache/tema-shell/weather.json"))
}

fn read_weather_cache_from(path: &Path) -> Option<WeatherData> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > WEATHER_MAX_BODY_BYTES {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str::<WeatherData>(&text).ok()
}

fn write_weather_cache_to(path: &Path, data: &WeatherData) -> Result<(), String> {
    let json = serde_json::to_string(data)
        .map_err(|err| format!("failed to serialize weather cache: {err}"))?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("weather cache path has no parent: {}", path.display()))?;
    if !parent.as_os_str().is_empty() {
        match DirBuilder::new().recursive(true).mode(0o700).create(parent) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(format!(
                    "failed to create weather cache dir {}: {err}",
                    parent.display()
                ));
            }
        }
    }

    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".weather.{}.{seq}.tmp", std::process::id());
    let tmp_path = parent.join(tmp_name);

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp_path)
        .map_err(|err| format!("failed to create temp cache file {}: {err}", tmp_path.display()))?;

    if let Err(err) = file.write_all(json.as_bytes()).and_then(|()| file.flush()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to write temp cache file {}: {err}", tmp_path.display()));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to rename weather cache {}: {err}", path.display()));
    }

    Ok(())
}

fn get_location_path(
    client: &mut BlockingClient,
    client_path: &str,
    timeout: Duration,
) -> Option<String> {
    let reply = client
        .call(
            Message::property_get(GEOCLUE_DEST, client_path, GEOCLUE_CLIENT_IFACE, "Location"),
            &[],
            timeout,
        )
        .ok()?;
    match reply.msg.body() {
        [Value::Variant(inner)] => match inner.as_ref() {
            Value::ObjectPath(path) if path != "/" => Some(path.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn get_location_double(
    client: &mut BlockingClient,
    loc_path: &str,
    property: &str,
    timeout: Duration,
) -> Option<f64> {
    let reply = client
        .call(
            Message::property_get(GEOCLUE_DEST, loc_path, GEOCLUE_LOCATION_IFACE, property),
            &[],
            timeout,
        )
        .ok()?;
    match reply.msg.body() {
        [Value::Variant(inner)] => match inner.as_ref() {
            Value::Double(val) => Some(*val),
            _ => None,
        },
        _ => None,
    }
}

/// Queries `org.freedesktop.GeoClue2` on the system D-Bus for coarse city-level coordinates.
/// Returns `None` cleanly if GeoClue2 is absent, denies access, or times out after 5 seconds.
pub fn query_geoclue2_location() -> Option<GeoCoord> {
    let timeout = Duration::from_secs(GEOCLUE_TIMEOUT_SECS);
    let mut client = BlockingClient::connect_system(timeout).ok()?;

    let manager_reply = client
        .call(
            Message::method_call(
                GEOCLUE_DEST,
                GEOCLUE_MANAGER_PATH,
                GEOCLUE_MANAGER_IFACE,
                "GetClient",
            ),
            &[],
            timeout,
        )
        .ok()?;
    let client_path = match manager_reply.msg.body() {
        [Value::ObjectPath(path)] => path.clone(),
        _ => return None,
    };

    client
        .call(
            Message::method_call(
                GEOCLUE_DEST,
                client_path.as_str(),
                "org.freedesktop.DBus.Properties",
                "Set",
            )
            .arg(GEOCLUE_CLIENT_IFACE)
            .arg("DesktopId")
            .arg(Value::Variant(Box::new(Value::String("tema-shell".into())))),
            &[],
            timeout,
        )
        .ok()?;

    let _ = client.call(
        Message::method_call(
            GEOCLUE_DEST,
            client_path.as_str(),
            "org.freedesktop.DBus.Properties",
            "Set",
        )
        .arg(GEOCLUE_CLIENT_IFACE)
        .arg("DistanceThreshold")
        .arg(Value::Variant(Box::new(Value::Uint32(5000)))),
        &[],
        timeout,
    );

    let match_rule = format!(
        "type='signal',interface='{GEOCLUE_CLIENT_IFACE}',member='LocationUpdated',path='{client_path}'"
    );
    client.add_match(&match_rule, timeout).ok()?;

    client
        .call(
            Message::method_call(GEOCLUE_DEST, client_path.as_str(), GEOCLUE_CLIENT_IFACE, "Start"),
            &[],
            timeout,
        )
        .ok()?;

    let loc_path = match get_location_path(&mut client, &client_path, timeout) {
        Some(path) => Some(path),
        None => {
            let signal = client
                .wait_for_signal(
                    |rm| {
                        rm.msg.interface() == Some(GEOCLUE_CLIENT_IFACE)
                            && rm.msg.member() == Some("LocationUpdated")
                            && rm.msg.path() == Some(client_path.as_str())
                            && matches!(
                                rm.msg.body(),
                                [Value::ObjectPath(_), Value::ObjectPath(new_path)]
                                    if new_path != "/"
                            )
                    },
                    Some(timeout),
                )
                .ok()
                .flatten();

            match signal.as_ref().map(|rm| rm.msg.body()) {
                Some([Value::ObjectPath(_), Value::ObjectPath(new_path)]) => Some(new_path.clone()),
                _ => get_location_path(&mut client, &client_path, timeout),
            }
        }
    };

    let coord = if let Some(path) = loc_path {
        let lat = get_location_double(&mut client, &path, "Latitude", timeout);
        let lon = get_location_double(&mut client, &path, "Longitude", timeout);
        match (lat, lon) {
            (Some(la), Some(lo)) => GeoCoord::from_degrees(la, lo),
            _ => None,
        }
    } else {
        None
    };

    let _ = client.call(
        Message::method_call(GEOCLUE_DEST, client_path.as_str(), GEOCLUE_CLIENT_IFACE, "Stop"),
        &[],
        Duration::from_millis(500),
    );
    coord
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn create_nonblocking_pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as libc::c_int; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if rc != 0 {
        log::warn!("failed to create weather wakeup pipe2: {}", std::io::Error::last_os_error());
        return None;
    }
    // SAFETY: `pipe2` succeeded and returned two valid, distinct open file descriptors.
    Some(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn notify_wakeup(fd: Option<&OwnedFd>) {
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

enum WeatherCmd {
    SetConfig(WeatherConfig),
    RefreshNow,
    Shutdown,
}

struct WeatherWorker {
    cmd_tx: mpsc::Sender<WeatherCmd>,
    thread: Option<JoinHandle<()>>,
}

pub struct WeatherRuntime {
    worker: Mutex<Option<WeatherWorker>>,
    snapshot: Arc<Mutex<Arc<WeatherSnapshot>>>,
    wakeup_read: OnceLock<OwnedFd>,
    wakeup_closed: AtomicBool,
    #[cfg(test)]
    skip_network_fetch: bool,
}

impl WeatherRuntime {
    pub fn start(config: WeatherConfig) -> Self {
        Self::start_inner(config, false)
    }

    #[cfg(test)]
    fn start_for_test(config: WeatherConfig) -> Self {
        Self::start_inner(config, true)
    }

    fn start_inner(
        config: WeatherConfig,
        #[cfg_attr(not(test), allow(unused_variables))] skip_network_fetch: bool,
    ) -> Self {
        let rt = Self {
            worker: Mutex::new(None),
            snapshot: Arc::new(Mutex::new(Arc::new(WeatherSnapshot::default()))),
            wakeup_read: OnceLock::new(),
            wakeup_closed: AtomicBool::new(false),
            #[cfg(test)]
            skip_network_fetch,
        };
        if can_fetch(&config) {
            let mut guard = rt.worker.lock().unwrap_or_else(|p| p.into_inner());
            rt.spawn_worker_locked(&mut guard, config);
        }
        rt
    }

    fn spawn_worker_locked(&self, guard: &mut Option<WeatherWorker>, config: WeatherConfig) {
        let (wakeup_read, wakeup_write) = match create_nonblocking_pipe() {
            Some((r, w)) => (Some(r), Some(w)),
            None => (None, None),
        };
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let snap_bg = Arc::clone(&self.snapshot);
        #[cfg(test)]
        let skip_network_fetch = self.skip_network_fetch;
        #[cfg(not(test))]
        let skip_network_fetch = false;

        let handle = match thread::Builder::new()
            .name("tema-weather".into())
            .spawn(move || {
                run_weather_worker(config, snap_bg, wakeup_write, cmd_rx, skip_network_fetch)
            }) {
            Ok(handle) => handle,
            Err(_) => {
                log::warn!("failed to spawn tema-weather worker thread");
                return;
            }
        };

        if let Some(read_fd) = wakeup_read {
            let _ = self.wakeup_read.set(read_fd);
        }
        *guard = Some(WeatherWorker { cmd_tx, thread: Some(handle) });
    }

    #[cfg(test)]
    pub(crate) fn is_started(&self) -> bool {
        self.worker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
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
        let mut drained = false;
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                drained = true;
            } else if n == 0 {
                self.wakeup_closed.store(true, Ordering::Release);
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

    pub fn snapshot(&self) -> Arc<WeatherSnapshot> {
        self.snapshot
            .lock()
            .map(|g| Arc::clone(&*g))
            .unwrap_or_default()
    }

    pub fn set_config(&self, config: WeatherConfig) {
        let mut guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ref worker) = *guard {
            let _ = worker.cmd_tx.send(WeatherCmd::SetConfig(config));
        } else if can_fetch(&config) {
            self.spawn_worker_locked(&mut guard, config);
        }
    }

    pub fn refresh_now(&self) {
        let guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ref worker) = *guard {
            let _ = worker.cmd_tx.send(WeatherCmd::RefreshNow);
        }
    }
}

impl Drop for WeatherRuntime {
    fn drop(&mut self) {
        let mut guard = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(mut worker) = guard.take() {
            let _ = worker.cmd_tx.send(WeatherCmd::Shutdown);
            if let Some(handle) = worker.thread.take() {
                let _ = handle.join();
            }
        }
    }
}

fn publish_snapshot(
    snapshot: &Arc<Mutex<Arc<WeatherSnapshot>>>,
    wakeup_write: Option<&OwnedFd>,
    next: WeatherSnapshot,
) {
    if let Ok(mut guard) = snapshot.lock() {
        *guard = Arc::new(next);
    }
    notify_wakeup(wakeup_write);
}

fn can_fetch(cfg: &WeatherConfig) -> bool {
    cfg.enabled && (cfg.location.is_some() || cfg.auto_location)
}

fn cache_matches_config(cached: &WeatherData, cfg: &WeatherConfig) -> bool {
    match cfg.location {
        Some(coord) => {
            (cached.latitude - coord.lat_deg()).abs() < 0.05
                && (cached.longitude - coord.lon_deg()).abs() < 0.05
        }
        None => cfg.auto_location,
    }
}

fn perform_fetch(
    agent: &ureq::Agent,
    cfg: &WeatherConfig,
    cache_path: Option<&Path>,
    snapshot: &Arc<Mutex<Arc<WeatherSnapshot>>>,
    wakeup_write: Option<&OwnedFd>,
) -> Option<WeatherData> {
    let prev = snapshot.lock().ok().and_then(|g| g.data.clone());

    publish_snapshot(
        snapshot,
        wakeup_write,
        WeatherSnapshot { data: prev.clone(), loading: true, last_error: None },
    );

    let (coord, location_name) = if let Some(c) = cfg.location {
        let name = cfg
            .location_name
            .clone()
            .unwrap_or_else(|| format!("{:.2}, {:.2}", c.lat_deg(), c.lon_deg()));
        (c, name)
    } else if cfg.auto_location {
        match query_geoclue2_location() {
            Some(c) => {
                let name = cfg
                    .location_name
                    .clone()
                    .unwrap_or_else(|| "Current Location".to_string());
                (c, name)
            }
            None => {
                publish_snapshot(
                    snapshot,
                    wakeup_write,
                    WeatherSnapshot {
                        data: prev.clone(),
                        loading: false,
                        last_error: Some("Automatic location unavailable".to_string()),
                    },
                );
                return prev;
            }
        }
    } else {
        publish_snapshot(
            snapshot,
            wakeup_write,
            WeatherSnapshot { data: prev.clone(), loading: false, last_error: None },
        );
        return prev;
    };

    let now = unix_now_secs();
    match fetch_open_meteo_forecast_blocking(
        agent,
        coord.lat_deg(),
        coord.lon_deg(),
        location_name,
        now,
    ) {
        Ok(data) => {
            if let Some(path) = cache_path {
                if let Err(err) = write_weather_cache_to(path, &data) {
                    log::warn!("failed to write weather cache: {err}");
                }
            }
            publish_snapshot(
                snapshot,
                wakeup_write,
                WeatherSnapshot { data: Some(data.clone()), loading: false, last_error: None },
            );
            Some(data)
        }
        Err(err) => {
            log::warn!("weather fetch failed: {err}");
            publish_snapshot(
                snapshot,
                wakeup_write,
                WeatherSnapshot { data: prev.clone(), loading: false, last_error: Some(err) },
            );
            prev
        }
    }
}

fn run_weather_worker(
    mut cfg: WeatherConfig,
    snapshot: Arc<Mutex<Arc<WeatherSnapshot>>>,
    wakeup_write: Option<OwnedFd>,
    cmd_rx: mpsc::Receiver<WeatherCmd>,
    skip_network_fetch: bool,
) {
    let agent = build_http_agent();
    let cache_path = if skip_network_fetch { None } else { weather_cache_path() };

    let mut need_fetch = false;
    let mut next_wait = None::<Duration>;

    if let Some(mut cached) = cache_path.as_deref().and_then(read_weather_cache_from) {
        if can_fetch(&cfg) && cache_matches_config(&cached, &cfg) {
            if let Some(ref name) = cfg.location_name {
                cached.location_name = name.clone();
            }
            let age = unix_now_secs().saturating_sub(cached.fetched_at_unix);
            publish_snapshot(
                &snapshot,
                wakeup_write.as_ref(),
                WeatherSnapshot { data: Some(cached), loading: false, last_error: None },
            );
            if age >= WEATHER_REFRESH_INTERVAL_SECS {
                need_fetch = true;
            } else {
                next_wait = Some(Duration::from_secs(WEATHER_REFRESH_INTERVAL_SECS - age));
            }
        } else if can_fetch(&cfg) {
            need_fetch = true;
        }
    } else if can_fetch(&cfg) {
        need_fetch = true;
    }

    loop {
        if need_fetch && can_fetch(&cfg) {
            if !skip_network_fetch {
                let _ = perform_fetch(
                    &agent,
                    &cfg,
                    cache_path.as_deref(),
                    &snapshot,
                    wakeup_write.as_ref(),
                );
            }
            need_fetch = false;
            next_wait = Some(Duration::from_secs(WEATHER_REFRESH_INTERVAL_SECS));
        }

        let cmd = if can_fetch(&cfg) {
            let wait =
                next_wait.unwrap_or_else(|| Duration::from_secs(WEATHER_REFRESH_INTERVAL_SECS));
            match cmd_rx.recv_timeout(wait) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    need_fetch = true;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match cmd_rx.recv() {
                Ok(cmd) => cmd,
                Err(_) => break,
            }
        };

        match cmd {
            WeatherCmd::Shutdown => break,
            WeatherCmd::RefreshNow => {
                if can_fetch(&cfg) {
                    need_fetch = true;
                }
            }
            WeatherCmd::SetConfig(new_cfg) => {
                let source_changed = new_cfg.enabled != cfg.enabled
                    || new_cfg.location != cfg.location
                    || new_cfg.auto_location != cfg.auto_location;
                let name_changed = new_cfg.location_name != cfg.location_name;
                cfg = new_cfg;
                if !can_fetch(&cfg) {
                    next_wait = None;
                    let prev = snapshot.lock().ok().and_then(|g| g.data.clone());
                    publish_snapshot(
                        &snapshot,
                        wakeup_write.as_ref(),
                        WeatherSnapshot { data: prev, loading: false, last_error: None },
                    );
                } else if source_changed {
                    need_fetch = true;
                } else if name_changed {
                    if let Some(ref name) = cfg.location_name {
                        let prev = snapshot.lock().ok().and_then(|g| g.data.clone());
                        if let Some(mut data) = prev {
                            data.location_name = name.clone();
                            publish_snapshot(
                                &snapshot,
                                wakeup_write.as_ref(),
                                WeatherSnapshot {
                                    data: Some(data),
                                    loading: false,
                                    last_error: None,
                                },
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
    use {super::*, std::os::unix::fs::PermissionsExt};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("tema-weather-{label}-{}-{nanos}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parse_open_meteo_forecast_and_geocoding_responses() {
        let forecast_json = r#"{
            "latitude": 48.86,
            "longitude": 2.34,
            "current": {
                "temperature_2m": 21.4,
                "relative_humidity_2m": 58,
                "apparent_temperature": 20.6,
                "is_day": 1,
                "weather_code": 2,
                "wind_speed_10m": 14.2
            },
            "daily": {
                "time": ["2026-04-01", "2026-04-02", "2026-04-03", "2026-04-04", "2026-04-05"],
                "weather_code": [2, 61, 0, 3, 95],
                "temperature_2m_max": [22.1, 18.4, 20.0, 17.5, 16.0],
                "temperature_2m_min": [11.2, 9.8, 10.1, 8.9, 8.0]
            }
        }"#;

        let parsed = parse_open_meteo_forecast(
            forecast_json,
            "Paris".to_string(),
            48.8566,
            2.3522,
            1_700_000_000,
        )
        .expect("valid forecast JSON");
        assert_eq!(parsed.location_name, "Paris");
        assert!((parsed.temp_c - 21.4).abs() < 1e-4);
        assert!((parsed.feels_like_c - 20.6).abs() < 1e-4);
        assert!((parsed.temp_max_c - 22.1).abs() < 1e-4);
        assert!((parsed.temp_min_c - 11.2).abs() < 1e-4);
        assert!((parsed.wind_kmh - 14.2).abs() < 1e-4);
        assert_eq!(parsed.humidity_pct, 58);
        assert_eq!(parsed.weather_code, 2);
        assert!(parsed.is_day);
        assert_eq!(parsed.fetched_at_unix, 1_700_000_000);
        assert_eq!(parsed.daily.len(), 4);
        assert_eq!(parsed.daily[1].date, "2026-04-02");
        assert_eq!(parsed.daily[1].weather_code, 61);

        let api_err = r#"{"error": true, "reason": "Invalid coordinate"}"#;
        assert!(parse_open_meteo_forecast(api_err, "X".into(), 0.0, 0.0, 0).is_err());

        let geocoding_json = r#"{
            "results": [
                {"name": "Paris", "admin1": "Île-de-France", "country": "France", "latitude": 48.85341, "longitude": 2.3488},
                {"name": "Paris", "admin1": "Texas", "country": "United States", "latitude": 33.66094, "longitude": -95.55551},
                {"name": "Paris", "admin1": "", "country": "Canada", "latitude": 43.2, "longitude": -80.38},
                {"name": "P4", "latitude": 1.0, "longitude": 2.0},
                {"name": "P5", "latitude": 1.0, "longitude": 2.0},
                {"name": "P6", "latitude": 1.0, "longitude": 2.0},
                {"name": "P7", "latitude": 1.0, "longitude": 2.0}
            ]
        }"#;
        let places = parse_open_meteo_geocoding(geocoding_json).expect("valid geocoding");
        assert_eq!(places.len(), 6);
        assert_eq!(places[0].name, "Paris");
        assert_eq!(places[0].admin1.as_deref(), Some("Île-de-France"));
        assert_eq!(places[0].country.as_deref(), Some("France"));
        assert_eq!(places[2].admin1, None);

        let empty_geo =
            parse_open_meteo_geocoding(r#"{"generationtime_ms": 0.4}"#).expect("empty geocoding");
        assert!(empty_geo.is_empty());
    }

    #[test]
    fn wmo_codes_and_unit_formatters() {
        assert_eq!(wmo_icon_and_label(0, true), ("\u{f0599}", "Clear"));
        assert_eq!(wmo_icon_and_label(0, false), ("\u{f0594}", "Clear"));
        assert_eq!(wmo_icon_and_label(2, true), ("\u{f0595}", "Partly Cloudy"));
        assert_eq!(wmo_icon_and_label(2, false), ("\u{f0f31}", "Partly Cloudy"));
        assert_eq!(wmo_icon_and_label(65, true), ("\u{f0596}", "Heavy Rain"));
        assert_eq!(wmo_icon_and_label(95, true), ("\u{f0593}", "Thunderstorm"));
        assert_eq!(wmo_icon_and_label(255, false), ("\u{f0590}", "Unknown"));

        assert_eq!(format_temp(21.1, TemperatureUnit::Celsius), "21°C");
        assert_eq!(format_temp(21.1, TemperatureUnit::Fahrenheit), "70°F");
        assert_eq!(format_temp(-0.1, TemperatureUnit::Celsius), "0°C");

        assert_eq!(format_wind(14.0, WindSpeedUnit::Kmh), "14 km/h");
        assert_eq!(format_wind(14.0, WindSpeedUnit::Mph), "9 mph");
    }

    #[test]
    fn weather_cache_atomic_roundtrip_sets_0600_mode() {
        let dir = unique_temp_dir("cache");
        let cache_path = dir.join("tema-shell/weather.json");

        let data = WeatherData {
            location_name: "Tokyo".to_string(),
            latitude: 35.6762,
            longitude: 139.6503,
            temp_c: 18.5,
            feels_like_c: 17.8,
            temp_max_c: 20.0,
            temp_min_c: 12.0,
            wind_kmh: 10.0,
            humidity_pct: 60,
            weather_code: 1,
            is_day: true,
            daily: vec![DailyForecast {
                date: "2026-04-01".to_string(),
                weather_code: 1,
                temp_max_c: 20.0,
                temp_min_c: 12.0,
            }],
            fetched_at_unix: 1_700_000_123,
        };

        write_weather_cache_to(&cache_path, &data).expect("write cache");
        let mode = fs::symlink_metadata(&cache_path)
            .expect("stat cache")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let loaded = read_weather_cache_from(&cache_path).expect("read cache");
        assert_eq!(loaded, data);

        // Disabled WeatherRuntime performs zero network I/O and shuts down cleanly.
        let rt = WeatherRuntime::start(WeatherConfig::default());
        assert_eq!(rt.snapshot().data, None);
        assert!(!rt.snapshot().loading);
        drop(rt);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn weather_runtime_stays_unstarted_when_disabled_and_starts_on_enable() {
        let rt = WeatherRuntime::start_for_test(WeatherConfig::default());
        assert!(!rt.is_started());
        assert!(rt.wakeup_fd().is_none());
        assert!(!rt.drain_wakeup());

        rt.refresh_now();
        assert!(!rt.is_started());

        // Enabled without location or auto_location still cannot fetch, so stays unstarted.
        rt.set_config(WeatherConfig { enabled: true, ..WeatherConfig::default() });
        assert!(!rt.is_started());
        assert!(rt.wakeup_fd().is_none());

        // Enabling with a coordinate lazily spawns the worker (with network/cache skipped in test).
        rt.set_config(WeatherConfig {
            enabled: true,
            location: GeoCoord::from_degrees(48.8566, 2.3522),
            ..WeatherConfig::default()
        });
        assert!(rt.is_started());
        assert!(rt.wakeup_fd().is_some());
        assert_eq!(rt.snapshot().data, None);

        drop(rt);
    }
}
