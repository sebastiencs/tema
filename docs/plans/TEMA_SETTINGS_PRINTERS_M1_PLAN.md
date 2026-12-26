# Tema Settings — Printers M1 Plan (CUPS IPP Client & `cups-pk-helper` Backend)

Implement the complete backend for printer management in `crates/tema-shell`: a zero-dependency pure-Rust IPP/1.1–2.0 over HTTP/1.1 Unix-socket client against `/run/cups/cups.sock`, a `zbus` adapter for `org.opensuse.CupsPkHelper.Mechanism` with Polkit-friendly error classification, and non-blocking `DbusRuntime` (`SettingsClient` mode only) integration publishing `PrintersState` into `DbusSnapshot`.

## Prerequisites

- Design doc reviewed (0 Blockers, 0 Majors): `docs/designs/TEMA_SETTINGS_PRINTERS_DESIGN.md`
- Branch/worktree cut from `wip` (`ebe04a0` or later).

## Read first

- `docs/designs/TEMA_SETTINGS_PRINTERS_DESIGN.md` — full design, contracts 1–3, decisions D1–D8.
- `crates/tema-shell/src/lib.rs` — module exports.
- `crates/tema-shell/src/dbus/mod.rs` — `DbusSnapshot` (lines 43–68), `DbusMode` (lines 84–100), `DbusRuntime` (lines 103–262), `update_snapshot` (lines 293–305), `run_dbus_loop` (lines 324–565).
- `crates/tema-shell/src/dbus/system.rs` — reference pattern for `zbus` system-bus calls and `update_snapshot`.

## What it is, and what it is not

- **What works when M1 is done:**
  - `tema_shell::printers` exposes domain types (`PrintersState`, `PrinterInfo`, `MarkerSupply`, `PrintJob`, `DiscoveredDevice`, `PpdEntry`, `PpdCatalog`, `PrinterOptions`, `PrinterCommand`, `PrintersError`) and pure-Rust IPP client functions over `/run/cups/cups.sock` (`CUPS-Get-Printers`, `CUPS-Get-Default`, `Get-Printer-Attributes`, `Get-Jobs`, `CUPS-Get-PPDs`, `Print-Job`).
  - `tema_shell::dbus::printers` wraps `org.opensuse.CupsPkHelper.Mechanism` over `zbus` and executes all IPP + D-Bus printer commands on detached background worker threads without blocking the main D-Bus select loop or `DbusRuntime::drop()`.
  - `DbusSnapshot` includes `pub printers: PrintersState` and `DbusRuntime` exposes `send_printer(&self, cmd: PrinterCommand)`, active only in `DbusMode::SettingsClient` (ignored in `DbusMode::Daemon`).
- **What is out of scope (deferred to M2 & M3):**
  - All `tema-settings` UI pages, sidebar scroll, and modals (M2, M3).
  - Printer classes, queue renaming (`PrinterRename`), per-user ACLs, remote CUPS admin (Non-Goals).

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D1 | Pure-Rust minimal IPP/HTTP client over `/run/cups/cups.sock` (zero new dependencies, zero C FFI). |
| D2 | `org.opensuse.CupsPkHelper.Mechanism` over `zbus` system `Connection` (default `method_timeout: None` so Polkit prompts never hit a 25s timeout). |
| D3 | Printers backend runs only in `DbusMode::SettingsClient`, executing blocking/Polkit work on detached worker threads so neither the D-Bus loop nor `DbusRuntime::drop()` stalls. |
| D5 | Test page sends `/usr/share/cups/data/testprint` as `application/vnd.cups-pdf-banner` when readable, else a tiny embedded valid PDF as `application/pdf`, with `requesting-user-name` set to the current OS user. |
| D8 | Lazily fetched PPD list stored behind `PpdCatalog` (`Arc<Vec<PpdEntry>>` + `generation: u64` with generation/ptr `PartialEq`) so unrelated `DbusSnapshot` updates never deep-clone/compare thousands of PPD strings. |

## Versions

No new dependencies are added (`zbus = "6.8.0"`, `thiserror = "1.0"`, `libc = "0.2"`, `log = "0.4"`, `async-channel = "2.5.0"` are already in `crates/tema-shell/Cargo.toml`).

## Phase Dependency Graph

```
Phase 1 (Domain types + Pure-Rust IPP/HTTP client)
   │
   ▼
Phase 2 (cups-pk-helper D-Bus adapter + detached background worker)
   │
   ▼
Phase 3 (DbusRuntime & DbusSnapshot SettingsClient integration)
```

| Phase | Files created / edited |
|---|---|
| Phase 1 | `crates/tema-shell/src/printers/mod.rs` (new), `crates/tema-shell/src/printers/ipp.rs` (new), `crates/tema-shell/src/lib.rs` (edit) |
| Phase 2 | `crates/tema-shell/src/printers/helper.rs` (new), `crates/tema-shell/src/printers/mod.rs` (edit) |
| Phase 3 | `crates/tema-shell/src/dbus/printers.rs` (new), `crates/tema-shell/src/dbus/mod.rs` (edit) |

---

## Phase 1 — Domain Types & Pure-Rust IPP/HTTP Client

**Goal:** Add the `printers` domain model and a zero-dependency RFC 8010 IPP/HTTP-over-Unix-socket client covering all 6 CUPS IPP requests with full binary fixture and mock-socket tests.

**Edit:**
- `crates/tema-shell/src/printers/mod.rs` (create)
- `crates/tema-shell/src/printers/ipp.rs` (create)
- `crates/tema-shell/src/lib.rs` (edit: add `pub mod printers;`)

### Contracts (`crates/tema-shell/src/printers/mod.rs`)

```rust
pub mod ipp;

use std::{collections::BTreeMap, sync::Arc};

pub const CUPS_SOCKET_PATH: &str = "/run/cups/cups.sock";
pub const CUPS_TESTPRINT_PATH: &str = "/usr/share/cups/data/testprint";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrintersServiceStatus {
    #[default]
    Uninitialized,
    Available,
    CupsUnavailable,
    Error,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrinterState {
    #[default]
    Idle,
    Processing,
    Stopped,
    Unknown(i32),
}

impl PrinterState {
    pub fn from_ipp_enum(v: i32) -> Self {
        match v {
            3 => Self::Idle,
            4 => Self::Processing,
            5 => Self::Stopped,
            other => Self::Unknown(other),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MarkerSupply {
    pub name: String,
    /// Hex color string from CUPS (e.g. "#000000", "#00FFFF") or empty if unspecified.
    pub color: String,
    /// Percentage 0..=100, or negative when unknown (-1 = unavailable, -2 = unknown, -3 = ok/non-empty).
    pub level: i32,
    pub marker_type: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrinterInfo {
    pub name: String,
    pub info: String,
    pub location: String,
    pub make_and_model: String,
    pub device_uri: String,
    pub state: PrinterState,
    pub state_reasons: Vec<String>,
    pub state_message: String,
    pub is_default: bool,
    pub is_accepting_jobs: bool,
    pub is_shared: bool,
    pub markers: Vec<MarkerSupply>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum JobState {
    #[default]
    Pending,
    PendingHeld,
    Processing,
    ProcessingStopped,
    Canceled,
    Aborted,
    Completed,
    Unknown(i32),
}

impl JobState {
    pub fn from_ipp_enum(v: i32) -> Self {
        match v {
            3 => Self::Pending,
            4 => Self::PendingHeld,
            5 => Self::Processing,
            6 => Self::ProcessingStopped,
            7 => Self::Canceled,
            8 => Self::Aborted,
            9 => Self::Completed,
            other => Self::Unknown(other),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrintJob {
    pub id: i32,
    pub printer_name: String,
    pub title: String,
    pub user: String,
    pub state: JobState,
    pub size_kbytes: i32,
    pub created_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub uri: String,
    pub class: String,
    pub info: String,
    pub make_and_model: String,
    pub device_id: String,
    pub location: String,
}

impl DiscoveredDevice {
    /// Returns `true` when CUPS's driverless `everywhere` model is expected to work.
    pub fn supports_everywhere(&self) -> bool {
        let u = self.uri.as_str();
        u.starts_with("ipp://")
            || u.starts_with("ipps://")
            || u.starts_with("dnssd://")
            || u.starts_with("ippusb://")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PpdEntry {
    pub name: String,
    pub make_and_model: String,
    pub device_id: String,
    pub natural_language: String,
}

/// Lazily fetched PPD catalog stored behind `Arc` with generation-based `PartialEq`
/// so unrelated `DbusSnapshot` clones/comparisons never traverse thousands of entries.
#[derive(Clone, Debug, Default)]
pub struct PpdCatalog {
    pub generation: u64,
    pub entries: Arc<Vec<PpdEntry>>,
}

impl PartialEq for PpdCatalog {
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation
            && ((self.entries.is_empty() && other.entries.is_empty())
                || Arc::ptr_eq(&self.entries, &other.entries))
    }
}

impl Eq for PpdCatalog {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrinterOptions {
    pub printer_name: String,
    pub media_supported: Vec<String>,
    pub media_default: Option<String>,
    pub sides_supported: Vec<String>,
    pub sides_default: Option<String>,
    pub color_mode_supported: Vec<String>,
    pub color_mode_default: Option<String>,
    pub orientation_supported: Vec<String>,
    pub orientation_default: Option<String>,
    pub quality_supported: Vec<String>,
    pub quality_default: Option<String>,
    pub resolution_supported: Vec<String>,
    pub resolution_default: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrintersState {
    pub service_status: PrintersServiceStatus,
    pub cups_pk_helper_available: Option<bool>,
    pub printers: Vec<PrinterInfo>,
    pub jobs: Vec<PrintJob>,
    pub discovering: bool,
    pub discovered: Vec<DiscoveredDevice>,
    pub discovery_error: Option<String>,
    pub ppds_loading: bool,
    pub ppds: PpdCatalog,
    pub ppds_error: Option<String>,
    pub loaded_options: BTreeMap<String, PrinterOptions>,
    pub options_loading_for: Option<String>,
    pub busy: bool,
    pub last_error: Option<String>,
    pub last_notice: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrinterCommand {
    Refresh,
    RefreshJobs,
    DiscoverDevices,
    LoadPpds,
    LoadPrinterOptions { name: String },
    AddPrinter {
        name: String,
        uri: String,
        ppd: String,
        info: String,
        location: String,
    },
    DeletePrinter { name: String },
    SetDefault { name: String },
    SetEnabled { name: String, enabled: bool },
    SetAcceptJobs { name: String, accepting: bool },
    SetShared { name: String, shared: bool },
    UpdateDetails {
        name: String,
        info: String,
        location: String,
        device_uri: String,
        shared: bool,
        new_ppd: Option<String>,
    },
    SaveOptions {
        name: String,
        /// Map of base CUPS option name (e.g. `"media"`, `"sides"`, `"print-color-mode"`,
        /// `"orientation-requested"`, `"print-quality"`, `"printer-resolution"`) to value (`None` deletes default).
        changes: BTreeMap<String, Option<String>>,
    },
    PrintTestPage { name: String },
    CancelJob { job_id: i32 },
    HoldJob { job_id: i32 },
    ResumeJob { job_id: i32 },
    RestartJob { job_id: i32 },
    ClearFeedback,
}

#[derive(Debug, thiserror::Error)]
pub enum PrintersError {
    #[error("CUPS service unavailable: {0}")]
    CupsUnavailable(String),
    #[error("IPP protocol error: {0}")]
    Protocol(String),
    #[error("IPP status error 0x{code:04x}: {message}")]
    IppStatus { code: u16, message: String },
    #[error("cups-pk-helper unavailable: {0}")]
    HelperUnavailable(String),
    #[error("authentication cancelled")]
    AuthCancelled,
    #[error("authentication denied: {0}")]
    AuthDenied(String),
    #[error("{0}")]
    OperationFailed(String),
}
```

### Contracts (`crates/tema-shell/src/printers/ipp.rs`)

Public constants & functions:
```rust
pub const OP_PRINT_JOB: u16 = 0x0002;
pub const OP_GET_JOBS: u16 = 0x000A;
pub const OP_GET_PRINTER_ATTRIBUTES: u16 = 0x000B;
pub const OP_CUPS_GET_DEFAULT: u16 = 0x4001;
pub const OP_CUPS_GET_PRINTERS: u16 = 0x4002;
pub const OP_CUPS_GET_PPDS: u16 = 0x400C;

pub const STATUS_OK: u16 = 0x0000;
pub const STATUS_OK_IGNORED_OR_SUBSTITUTED: u16 = 0x0001;
pub const STATUS_CLIENT_NOT_FOUND: u16 = 0x0406;

pub const TAG_OPERATION_ATTRIBUTES: u8 = 0x01;
pub const TAG_JOB_ATTRIBUTES: u8 = 0x02;
pub const TAG_END_OF_ATTRIBUTES: u8 = 0x03;
pub const TAG_PRINTER_ATTRIBUTES: u8 = 0x04;
pub const TAG_UNSUPPORTED_ATTRIBUTES: u8 = 0x05;

pub const VAL_UNSUPPORTED: u8 = 0x10;
pub const VAL_UNKNOWN: u8 = 0x12;
pub const VAL_NO_VALUE: u8 = 0x13;
pub const VAL_INTEGER: u8 = 0x21;
pub const VAL_BOOLEAN: u8 = 0x22;
pub const VAL_ENUM: u8 = 0x23;
pub const VAL_OCTET_STRING: u8 = 0x30;
pub const VAL_DATETIME: u8 = 0x31;
pub const VAL_RESOLUTION: u8 = 0x32;
pub const VAL_RANGE_OF_INTEGER: u8 = 0x33;
pub const VAL_TEXT_WITH_LANG: u8 = 0x35;
pub const VAL_NAME_WITH_LANG: u8 = 0x36;
pub const VAL_TEXT_WITHOUT_LANG: u8 = 0x41;
pub const VAL_NAME_WITHOUT_LANG: u8 = 0x42;
pub const VAL_KEYWORD: u8 = 0x44;
pub const VAL_URI: u8 = 0x45;
pub const VAL_URI_SCHEME: u8 = 0x46;
pub const VAL_CHARSET: u8 = 0x47;
pub const VAL_NATURAL_LANGUAGE: u8 = 0x48;
pub const VAL_MIME_MEDIA_TYPE: u8 = 0x49;

pub fn get_printers(socket_path: &Path) -> Result<Vec<PrinterInfo>, PrintersError>;
pub fn get_default_printer(socket_path: &Path) -> Result<Option<String>, PrintersError>;
pub fn get_printer_options(socket_path: &Path, printer_name: &str) -> Result<PrinterOptions, PrintersError>;
pub fn get_jobs(socket_path: &Path) -> Result<Vec<PrintJob>, PrintersError>;
pub fn get_ppds(socket_path: &Path) -> Result<Vec<PpdEntry>, PrintersError>;
pub fn print_test_page(socket_path: &Path, printer_name: &str) -> Result<i32, PrintersError>;
pub fn test_page_payload(testprint_path: &Path) -> (&'static str, Vec<u8>);
pub fn parse_printer_name_from_uri(uri: &str) -> Option<String>;
pub fn format_ipp_resolution(x: i32, y: i32, units: u8) -> String;
```

### Steps

1. Create `crates/tema-shell/src/printers/mod.rs` with the exact contracts above.
2. Create `crates/tema-shell/src/printers/ipp.rs` implementing:
   - **IPP binary encoder (`IppRequestBuilder`):** writes version `(2, 0)`, operation ID (big-endian `u16`), request ID (`i32`), `TAG_OPERATION_ATTRIBUTES`, mandatory `attributes-charset = "utf-8"` and `attributes-natural-language = "en"`, typed attribute writers (`write_attr(tag, name, raw_bytes)`, `write_str(tag, name, s)`, `write_strs(tag, name, &[&str])` using empty name for multi-valued continuations, `write_bool`, `write_i32`), `TAG_END_OF_ATTRIBUTES`, and optional trailing document bytes.
   - **IPP binary decoder (`IppResponse`):** parses version, `status_code: u16`, `request_id: i32`, and attribute groups (`Vec<IppGroup>` where each group has `tag: u8` and `attrs: BTreeMap<String, Vec<IppValue>>`).
     - Any tag `<= 0x0F` is a delimiter tag: stop parsing at `TAG_END_OF_ATTRIBUTES` (`0x03`), and start a new `IppGroup` for all other delimiter tags (including `TAG_UNSUPPORTED_ATTRIBUTES = 0x05`).
     - Handle all known value tags (`VAL_RESOLUTION` 9 bytes `[x: i32 BE, y: i32 BE, units: u8]`, `VAL_RANGE_OF_INTEGER` 8 bytes, `VAL_BOOLEAN` 1 byte, `VAL_INTEGER`/`VAL_ENUM` 4 bytes, `VAL_NO_VALUE`/`VAL_UNKNOWN`/`VAL_UNSUPPORTED` 0 bytes, plain string tags `0x41..=0x49`, and RFC 8010 §3.9 compound `VAL_TEXT_WITH_LANG = 0x35` / `VAL_NAME_WITH_LANG = 0x36` encoded as `[lang_len: u16 BE][lang UTF-8][text_len: u16 BE][text UTF-8]` — skip language bytes and extract text UTF-8 with bounds checks returning `PrintersError::Protocol`).
     - For any unrecognized value tag `>= 0x10` (e.g. collection tags `0x34`/`0x37`/`0x4A`), consume its `[name_len: u16][name][value_len: u16][value]` framing into `IppValue::Other(u8, Vec<u8>)` rather than failing the response.
     - Handle RFC 8010 multi-value continuations: when `name_len == 0`, append value to the previous attribute name in the same group; return `PrintersError::Protocol` on truncated buffers or `name_len == 0` with no prior attribute.
     - Status check helper: treat `status_code <= 0x00FF` as success; otherwise return `PrintersError::IppStatus { code: status_code, message }` extracting `status-message` from `TAG_OPERATION_ATTRIBUTES` (`0x01`) if present.
     - Always ignore `VAL_NO_VALUE`, `VAL_UNKNOWN`, and `VAL_UNSUPPORTED` when extracting `Option<String>` defaults and `marker-*` arrays (so `[NoValue]` yields `None` / empty rather than `Some("")` or a phantom `MarkerSupply`).
   - **HTTP/1.1-over-Unix-socket transport (`send_ipp`):** connects `UnixStream::connect(socket_path)` (mapping `NotFound`/`ConnectionRefused`/`PermissionDenied` to `PrintersError::CupsUnavailable`), sets read/write timeouts (10s default, 30s for `CUPS-Get-PPDs`), writes `POST {resource} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/ipp\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n` + body (never `Expect: 100-continue`), parses HTTP status line + headers (case-insensitive `Content-Length` and `Transfer-Encoding: chunked`), decodes chunked body if chunked, falls back to reading until EOF when neither `Content-Length` nor `Transfer-Encoding: chunked` is present, enforces a 32 MiB response cap against malformed `Content-Length`, and decodes IPP response. Rejects non-2xx HTTP status as `PrintersError::Protocol`.
   - **6 CUPS IPP requests (all group readers filter strictly by `TAG_PRINTER_ATTRIBUTES` (`0x04`) for printer/PPD ops and `TAG_JOB_ATTRIBUTES` (`0x02`) for job/print ops):**
     - `get_default_printer`: `OP_CUPS_GET_DEFAULT` on `/`, `requested-attributes = ["printer-name"]`. Returns `Ok(None)` when `status_code == STATUS_CLIENT_NOT_FOUND` (`0x0406`), else `Ok(Some(name))` from `TAG_PRINTER_ATTRIBUTES`.
     - `get_printers`: calls `get_default_printer` (non-fatal if `None`), then `OP_CUPS_GET_PRINTERS` on `/` requesting `printer-name`, `printer-info`, `printer-location`, `printer-make-and-model`, `device-uri`, `printer-state`, `printer-state-reasons`, `printer-state-message`, `printer-is-accepting-jobs`, `printer-is-shared`, `marker-names`, `marker-colors`, `marker-levels`, `marker-types`. Filters to `TAG_PRINTER_ATTRIBUTES` groups. Zips the `marker-*` arrays by index (ignoring `NoValue`/`Unknown`/`Unsupported`; length = `marker-names.len().max(marker-levels.len())`, defaulting missing colors/types to `""` and missing levels to `-2`). Marks `is_default` by matching `default_name`. Sorts printers with default first, then alphabetically by `name`. Returns `Ok(Vec::new())` on `STATUS_CLIENT_NOT_FOUND`.
     - `get_printer_options`: `OP_GET_PRINTER_ATTRIBUTES` on `/printers/{name}` with `printer-uri = "ipp://localhost/printers/{name}"`, requesting `media-supported`, `media-default`, `sides-supported`, `sides-default`, `print-color-mode-supported`, `print-color-mode-default`, `orientation-requested-supported`, `orientation-requested-default`, `print-quality-supported`, `print-quality-default`, `printer-resolution-supported`, `printer-resolution-default`. Reads from `TAG_PRINTER_ATTRIBUTES`, skipping `NoValue`/`Unknown`/`Unsupported`. Formats `VAL_ENUM` values as decimal strings (`"3"`, `"4"`, ...) and `VAL_RESOLUTION` via `format_ipp_resolution` (`units == 3` → `dpi`, `units == 4` → `dpcm`; if `x == y` → `"{x}dpi"`, else `"{x}x{y}dpi"`).
     - `get_jobs`: `OP_GET_JOBS` on `/` with `printer-uri = "ipp://localhost/"`, `which-jobs = "not-completed"`, `my-jobs = false`, requesting `job-id`, `job-printer-uri`, `job-name`, `job-originating-user-name`, `job-state`, `job-k-octets`, `time-at-creation`. Reads from `TAG_JOB_ATTRIBUTES` and parses `printer_name` from `job-printer-uri` via `parse_printer_name_from_uri`. Returns `Ok(Vec::new())` on `STATUS_CLIENT_NOT_FOUND`.
     - `get_ppds`: `OP_CUPS_GET_PPDS` on `/` with `requested-attributes = ["ppd-name", "ppd-make-and-model", "ppd-device-id", "ppd-natural-language"]`. Reads from `TAG_PRINTER_ATTRIBUTES`. Returns `Ok(Vec::new())` on `STATUS_CLIENT_NOT_FOUND`.
     - `print_test_page`: `OP_PRINT_JOB` on `/printers/{name}` with `printer-uri = "ipp://localhost/printers/{name}"`, `requesting-user-name = crate::pam::current_username()` (reusing existing thread-safe `getpwuid_r` helper in `crates/tema-shell/src/pam.rs`), `job-name = "Test Page"`. Calls `test_page_payload(Path::new(CUPS_TESTPRINT_PATH))`: if `testprint_path` is readable, returns `("application/vnd.cups-pdf-banner", bytes)`; otherwise returns `("application/pdf", minimal embedded valid 1-page %PDF-1.4 ... %%EOF)`. Writes `document-format` using `VAL_MIME_MEDIA_TYPE` (`0x49`) with the returned MIME string in the operation attributes group before `TAG_END_OF_ATTRIBUTES`, followed by the document bytes. Extracts `job-id` from `TAG_JOB_ATTRIBUTES` (returning `Err(PrintersError::Protocol(...))` if missing).
   - `parse_printer_name_from_uri(uri)`: extracts the segment after `/printers/` (stripping any trailing `/` or query/fragment) and percent-decodes `%XX` sequences.
3. Add `pub mod printers;` to `crates/tema-shell/src/lib.rs`.

### Tests (`crates/tema-shell/src/printers/ipp.rs` & `mod.rs`)

- `ipp_request_encode_and_response_decode_round_trip`: multi-valued attributes, integer/enum/boolean/resolution/string/with-language (`0x35`/`0x36`)/no-value/unknown-tag (`0x34`) handling, `TAG_UNSUPPORTED_ATTRIBUTES` (`0x05`) + `STATUS_OK_IGNORED_OR_SUBSTITUTED` (`0x0001`), and multiple printer groups.
- `ipp_decoder_rejects_truncated_and_orphan_continuation`: malformed/truncated payloads return `PrintersError::Protocol` without panicking.
- `http_unix_socket_content_length_and_chunked_decoding`: spins up a local `UnixListener` in a temp dir, serves both `Content-Length` and `Transfer-Encoding: chunked` IPP responses, verifies `Host: localhost` + `Connection: close` + `Content-Type: application/ipp` headers on the wire, and parses `PrinterInfo` (including markers and `CUPS-Get-Default` `is_default`).
- `get_printers_and_jobs_handle_not_found_as_empty`: `STATUS_CLIENT_NOT_FOUND` returns `Ok(vec![])` / `Ok(None)`.
- `get_printer_options_formats_enums_and_resolutions`: verifies `orientation-requested`, `print-quality`, and `printer-resolution` (`600dpi`, `600x300dpi`, `236dpcm`).
- `parse_printer_name_from_uri_extracts_and_decodes_name`: handles `ipp://localhost:631/printers/HP_LaserJet`, percent-encoded names, and invalid URIs.
- `test_page_payload_selects_banner_or_pdf_fallback`: verifies `application/vnd.cups-pdf-banner` when banner file exists and valid `%PDF-1.4` + `application/pdf` when missing.
- `ppd_catalog_equality_uses_generation_and_arc_ptr`: verifies `PpdCatalog::default() == PpdCatalog::default()`, generation inequality, and `Arc::ptr_eq` behavior.

### Done when

```bash
cargo test -p tema-shell -- printers
cargo clippy -p tema-shell --all-targets -- -D warnings
```

**Commit:** `tema-shell: add printers domain types and pure-Rust IPP client`

---

## Phase 2 — `cups-pk-helper` D-Bus Adapter

**Goal:** Implement the `org.opensuse.CupsPkHelper.Mechanism` D-Bus adapter (`DevicesGet`, printer lifecycle/config/options, and job control) with Polkit-friendly error classification.

**Edit:**
- `crates/tema-shell/src/printers/helper.rs` (create)
- `crates/tema-shell/src/printers/mod.rs` (edit: add `pub mod helper;`)

### Contracts (`crates/tema-shell/src/printers/helper.rs`)

```rust
pub const CUPS_PK_HELPER_DEST: &str = "org.opensuse.CupsPkHelper.Mechanism";
pub const CUPS_PK_HELPER_PATH: &str = "/";
pub const CUPS_PK_HELPER_IFACE: &str = "org.opensuse.CupsPkHelper.Mechanism";

pub fn parse_devices_map(raw: &HashMap<String, String>) -> Vec<DiscoveredDevice>;
pub fn classify_helper_error(err: &str) -> PrintersError;
pub async fn check_helper_available(conn: &zbus::Connection) -> bool;
pub async fn devices_get(conn: &zbus::Connection, timeout_secs: i32) -> Result<Vec<DiscoveredDevice>, PrintersError>;
pub async fn printer_add_and_enable(conn: &zbus::Connection, name: &str, uri: &str, ppd: &str, info: &str, location: &str) -> Result<(), PrintersError>;
pub async fn printer_delete(conn: &zbus::Connection, name: &str) -> Result<(), PrintersError>;
pub async fn printer_set_default(conn: &zbus::Connection, name: &str) -> Result<(), PrintersError>;
pub async fn printer_set_enabled(conn: &zbus::Connection, name: &str, enabled: bool) -> Result<(), PrintersError>;
pub async fn printer_set_accept_jobs(conn: &zbus::Connection, name: &str, accepting: bool) -> Result<(), PrintersError>;
pub async fn printer_set_shared(conn: &zbus::Connection, name: &str, shared: bool) -> Result<(), PrintersError>;
pub async fn printer_update_details(conn: &zbus::Connection, name: &str, info: &str, location: &str, device_uri: &str, shared: bool, new_ppd: Option<&str>) -> Result<(), PrintersError>;
pub async fn printer_save_options(conn: &zbus::Connection, name: &str, changes: &BTreeMap<String, Option<String>>) -> Result<(), PrintersError>;
pub async fn job_cancel(conn: &zbus::Connection, job_id: i32) -> Result<(), PrintersError>;
pub async fn job_hold(conn: &zbus::Connection, job_id: i32) -> Result<(), PrintersError>;
pub async fn job_resume(conn: &zbus::Connection, job_id: i32) -> Result<(), PrintersError>;
pub async fn job_restart(conn: &zbus::Connection, job_id: i32) -> Result<(), PrintersError>;
```

### Steps

1. Create `crates/tema-shell/src/printers/helper.rs`:
   - Implement `parse_devices_map(raw: &HashMap<String, String>) -> Vec<DiscoveredDevice>`: groups entries by numeric suffix after the last `:` (`"device-uri:0"`, `"device-class:0"`, `"device-info:0"`, `"device-make-and-model:0"`, `"device-id:0"`, `"device-location:0"`), skips entries with empty `uri` or `uri == "file"` / `class == "file"`, and sorts by `(!supports_everywhere(), info.to_lowercase(), uri)`.
   - Implement `classify_helper_error(err: &str) -> PrintersError`:
     - Contains `"ServiceUnknown"`, `"NameHasNoOwner"`, or `"org.freedesktop.DBus.Error.Spawn."` (D-Bus service activation failure — do NOT match generic `"NotFound"`, which collides with CUPS `"client-error-not-found"`) → `PrintersError::HelperUnavailable(...)`
     - Contains `"dismissed"` / `"cancelled"` / `"canceled"` (case-insensitive) → `PrintersError::AuthCancelled`
     - Contains `"NotAuthorized"` / `"not authorized"` / `"NotPrivileged"` (case-insensitive) → `PrintersError::AuthDenied(...)`
     - Otherwise → `PrintersError::OperationFailed(...)`.
   - Implement async helpers using `conn.call_method(Some(CUPS_PK_HELPER_DEST), CUPS_PK_HELPER_PATH, Some(CUPS_PK_HELPER_IFACE), method, body)` directly (matching `bluetooth.rs`/`network.rs`/`system.rs`, avoiding `zbus::Proxy`'s automatic `Properties.GetAll` + `AddMatch`, and inheriting `Connection::system()`'s `method_timeout: None`):
     - `check_helper_available(conn) -> bool` via `zbus::fdo::DBusProxy::new(conn)`: construct `let Ok(bus_name) = zbus::names::BusName::try_from(CUPS_PK_HELPER_DEST) else { return false; }` (or `BusName::from_static_str(CUPS_PK_HELPER_DEST).ok()`), check `name_has_owner(bus_name)` or `list_activatable_names` containing `CUPS_PK_HELPER_DEST`, so checking availability NEVER triggers a Polkit prompt.
     - Helper `check_reply_error(err_str: String) -> Result<(), PrintersError>`: returns `Ok(())` if `err_str.is_empty()`, else `Err(classify_helper_error(&err_str))`.
     - `devices_get(conn, timeout_secs: i32)`: calls `DevicesGet(timeout_secs, 0i32, Vec::<String>::new(), Vec::<String>::new()) -> (String, HashMap<String, String>)`, checks error string, returns `Ok(parse_devices_map(&map))`.
     - `printer_add_and_enable`: calls `PrinterAdd(name, uri, ppd, info, location)`, then `PrinterSetEnabled(name, true)` and `PrinterSetAcceptJobs(name, true, "")`.
     - `printer_delete`, `printer_set_default`, `printer_set_enabled`, `printer_set_accept_jobs`, `printer_set_shared`.
     - `printer_update_details`: if `new_ppd` is `Some(ppd)`, calls `PrinterAdd(name, device_uri, ppd, info, location)` then `PrinterSetShared(name, shared)`; else calls `PrinterSetInfo`, `PrinterSetLocation`, `PrinterSetDevice`, `PrinterSetShared`.
     - `printer_save_options`: for each `(option, value)` in `changes`, calls `PrinterAddOptionDefault(name, option, vec![val])` when `Some(val)` or `PrinterDeleteOptionDefault(name, option)` when `None`.
     - `job_cancel` (`JobCancelPurge(job_id, false)`), `job_hold` (`JobSetHoldUntil(job_id, "indefinite")`), `job_resume` (`JobSetHoldUntil(job_id, "no-hold")`), `job_restart` (`JobRestart(job_id)`).
2. Add `pub mod helper;` to `crates/tema-shell/src/printers/mod.rs`.

### Tests (`crates/tema-shell/src/printers/helper.rs`)

- `parse_devices_map_groups_by_index_filters_file_and_sorts_ipp_first`: verifies multi-device `a{ss}` parsing, `supports_everywhere()` ordering, and filtering out `file` / empty URIs.
- `classify_helper_error_distinguishes_auth_missing_and_cups_errors`: verifies `HelperUnavailable`, `AuthCancelled`, `AuthDenied`, and `OperationFailed` mapping.

### Done when

```bash
cargo test -p tema-shell -- printers
cargo clippy -p tema-shell --all-targets -- -D warnings
```

**Commit:** `tema-shell: add cups-pk-helper D-Bus adapter for printers`

---

## Phase 3 — `DbusRuntime` & `DbusSnapshot` Integration (`SettingsClient` Only)

**Goal:** Wire `PrintersState` into `DbusSnapshot`, add `DbusRuntime::send_printer`, and execute printer commands on detached background worker threads only in `DbusMode::SettingsClient`.

**Edit:**
- `crates/tema-shell/src/dbus/printers.rs` (create)
- `crates/tema-shell/src/dbus/mod.rs` (edit)

### Contracts

In `crates/tema-shell/src/dbus/mod.rs`:
- Add `mod printers;`
- Add `pub printers: crate::printers::PrintersState,` to `DbusSnapshot`
- Add `Printers(crate::printers::PrinterCommand),` to `RuntimeCommand`
- Add `pub fn send_printer(&self, cmd: crate::printers::PrinterCommand)` to `DbusRuntime`
- In `DbusMode`: add `pub fn supports_printers(self) -> bool { matches!(self, Self::SettingsClient) }`.
- In `run_dbus_loop` at **both** `RuntimeCommand` match sites (`cmd_rx.try_recv()` drain loop AND `LoopEvent::Cmd(Ok(...))`):
  - `RuntimeCommand::Printers(printer_cmd)`:
    - If `!mode.supports_printers()`: `log::debug!("ignoring printer command in daemon mode");`
    - Else: `printers::spawn_printer_command(system_conn.clone(), Arc::clone(&snapshot), wakeup_write_fd.clone(), printer_cmd);`

In `crates/tema-shell/src/dbus/printers.rs`:
```rust
pub(super) fn spawn_printer_command(
    system_conn: Option<zbus::Connection>,
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    cmd: PrinterCommand,
);

pub(super) async fn execute_printer_command(
    system_conn: Option<zbus::Connection>,
    socket_path: &Path,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: PrinterCommand,
);
```

### Steps

1. Create `crates/tema-shell/src/dbus/printers.rs` implementing `spawn_printer_command` on a detached `std::thread::Builder` thread (`"tema-printers-op"`), calling `zbus::block_on(execute_printer_command(system_conn, Path::new(CUPS_SOCKET_PATH), &snapshot, wakeup_write_fd.as_deref(), cmd))` for all `PrinterCommand` variants:
   - `Refresh`: reads `ipp::get_printers(socket_path)` and `ipp::get_jobs(socket_path)` (even when `system_conn` is `None`, setting `cups_pk_helper_available = Some(false)` when `system_conn` is `None`, else `helper::check_helper_available(conn)`). If `get_printers` succeeds, set `service_status = Available` and retain printers even if `get_jobs` fails (log jobs error only); if `get_printers` fails, set `CupsUnavailable` on `PrintersError::CupsUnavailable` or `Error` otherwise.
   - `RefreshJobs`: reads `ipp::get_jobs(socket_path)` and updates `snap.printers.jobs`.
   - `DiscoverDevices`: if `system_conn` is `None`, sets `discovery_error = Some("System D-Bus unavailable".into())` and `discovering = false`; else sets `discovering = true`, `discovery_error = None`, calls `helper::devices_get(conn, 10)`, updates `discovered`, `discovery_error`, `discovering = false`.
   - `LoadPpds`: if `!snap.printers.ppds.entries.is_empty() || snap.printers.ppds_loading`, returns early; else sets `ppds_loading = true`, `ppds_error = None`, calls `ipp::get_ppds(socket_path)`, bumps `ppds.generation = ppds.generation.wrapping_add(1)` with `Arc::new(entries)`, clears `ppds_loading`.
   - `LoadPrinterOptions { name }`: sets `options_loading_for = Some(name.clone())`, calls `ipp::get_printer_options(socket_path, &name)`, inserts into `loaded_options`, clears `options_loading_for`.
   - `PrintTestPage { name }`: runs via IPP (`ipp::print_test_page(socket_path, &name)`) even if `system_conn` is `None`; sets `busy = true`, clears `busy = false`, records `last_notice` / `last_error`, and refreshes printers + jobs on success.
   - `cups-pk-helper` mutations (`AddPrinter`, `DeletePrinter`, `SetDefault`, `SetEnabled`, `SetAcceptJobs`, `SetShared`, `UpdateDetails`, `SaveOptions`, `CancelJob`, `HoldJob`, `ResumeJob`, `RestartJob`): if `system_conn` is `None`, sets `last_error = Some("System D-Bus unavailable".into())` and `busy = false`; else sets `busy = true`, `last_error = None`, `last_notice = None`, executes via `helper::*`; on `Ok`, sets `last_notice` where helpful (e.g. `"Added printer {name}"`, `"Removed printer {name}"`), removes `name` from `loaded_options` on `DeletePrinter`, clears `busy = false`, and runs an immediate refresh of printers + jobs (and reloads `loaded_options` for `SaveOptions` / `UpdateDetails`); on `Err`, sets `last_error = Some(err.to_string())` and `busy = false` (and updates `cups_pk_helper_available = Some(false)` on `PrintersError::HelperUnavailable`).
   - `ClearFeedback`: clears `last_error` and `last_notice`.
   - Note: `DbusRuntime::drop()` joins only the main D-Bus thread, never the detached `"tema-printers-op"` worker threads, so closing `tema-settings` while a Polkit prompt or `DevicesGet` is in flight exits immediately.
2. Edit `crates/tema-shell/src/dbus/mod.rs` to wire `mod printers;`, `DbusSnapshot.printers`, `DbusMode::supports_printers`, `RuntimeCommand::Printers`, `DbusRuntime::send_printer`, and `SettingsClient`-only dispatch at both `RuntimeCommand` match sites.

### Tests (`crates/tema-shell/src/dbus/printers.rs` & `crates/tema-shell/src/dbus/mod.rs`)

- `dbus_snapshot_default_printers_is_uninitialized`: verifies default `DbusSnapshot.printers` state.
- `clear_feedback_clears_error_and_notice`: verifies `execute_printer_command` on `PrinterCommand::ClearFeedback` updates snapshot and fires wakeup pipe.
- `refresh_against_missing_socket_marks_cups_unavailable`: verifies `execute_printer_command` with `Refresh` against a nonexistent socket path sets `PrintersServiceStatus::CupsUnavailable` cleanly without panicking.
- `dbus_mode_supports_printers_only_in_settings_client`: verifies `DbusMode::SettingsClient.supports_printers() == true` and `DbusMode::Daemon.supports_printers() == false`.

### Done when

```bash
cargo test -p tema-shell
cargo clippy -p tema-shell --all-targets -- -D warnings
```

**Commit:** `tema-shell: integrate printers backend into DbusRuntime settings-client mode`
