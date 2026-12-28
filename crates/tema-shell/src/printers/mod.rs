pub mod helper;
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

/// Returns `true` when CUPS's driverless `everywhere` model is expected to work for `uri`.
pub fn uri_supports_everywhere(uri: &str) -> bool {
    uri.starts_with("ipp://")
        || uri.starts_with("ipps://")
        || uri.starts_with("dnssd://")
        || uri.starts_with("ippusb://")
}

impl DiscoveredDevice {
    /// Returns `true` when CUPS's driverless `everywhere` model is expected to work.
    pub fn supports_everywhere(&self) -> bool {
        uri_supports_everywhere(&self.uri)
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
    LoadPrinterOptions {
        name: String,
    },
    AddPrinter {
        name: String,
        uri: String,
        ppd: String,
        info: String,
        location: String,
    },
    DeletePrinter {
        name: String,
    },
    SetDefault {
        name: String,
    },
    SetEnabled {
        name: String,
        enabled: bool,
    },
    SetAcceptJobs {
        name: String,
        accepting: bool,
    },
    ResumePrinter {
        name: String,
    },
    SetShared {
        name: String,
        shared: bool,
    },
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
    PrintTestPage {
        name: String,
    },
    CancelJob {
        job_id: i32,
    },
    HoldJob {
        job_id: i32,
    },
    ResumeJob {
        job_id: i32,
    },
    RestartJob {
        job_id: i32,
    },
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ppd_catalog_equality_uses_generation_and_arc_ptr() {
        assert_eq!(PpdCatalog::default(), PpdCatalog::default());

        let entries = Arc::new(vec![PpdEntry {
            name: "everywhere".into(),
            make_and_model: "IPP Everywhere".into(),
            device_id: String::new(),
            natural_language: "en".into(),
        }]);
        let a = PpdCatalog { generation: 1, entries: Arc::clone(&entries) };
        let b = a.clone();
        assert_eq!(a, b);

        let diff_gen = PpdCatalog { generation: 2, entries: Arc::clone(&entries) };
        assert_ne!(a, diff_gen);

        let diff_arc = PpdCatalog { generation: 1, entries: Arc::new(entries.as_ref().clone()) };
        assert_ne!(a, diff_arc);

        let empty_a = PpdCatalog { generation: 3, entries: Arc::new(Vec::new()) };
        let empty_b = PpdCatalog { generation: 3, entries: Arc::new(Vec::new()) };
        assert_eq!(empty_a, empty_b);
    }
}
