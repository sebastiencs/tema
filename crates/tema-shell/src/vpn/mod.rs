pub mod mullvad;
pub mod tailscale;
pub mod warp;

pub const TAILSCALE_SOCKET_PATH: &str = "/run/tailscale/tailscaled.sock";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TailscaleBackendState {
    #[default]
    Unknown,
    NoState,
    NeedsLogin,
    NeedsMachineAuth,
    Stopped,
    Starting,
    Running,
}

impl TailscaleBackendState {
    pub fn from_api(raw: &str) -> Self {
        match raw {
            "NoState" => Self::NoState,
            "NeedsLogin" => Self::NeedsLogin,
            "NeedsMachineAuth" => Self::NeedsMachineAuth,
            "Stopped" => Self::Stopped,
            "Starting" => Self::Starting,
            "Running" => Self::Running,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::NoState => "No State",
            Self::NeedsLogin => "Needs Login",
            Self::NeedsMachineAuth => "Needs Approval",
            Self::Stopped => "Stopped",
            Self::Starting => "Starting",
            Self::Running => "Connected",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TailscaleExitNode {
    pub id: String,
    pub host_name: String,
    pub location: Option<String>,
    pub online: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TailscalePeer {
    pub id: String,
    pub host_name: String,
    pub dns_name: String,
    pub ipv4: Option<String>,
    pub online: bool,
    pub is_exit_node_option: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TailscaleProfile {
    pub id: String,
    pub name: String,
    pub login_name: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TailscaleState {
    pub available: bool,
    pub backend_state: TailscaleBackendState,
    pub want_running: bool,
    pub self_ipv4: Option<String>,
    pub self_ipv6: Option<String>,
    pub dns_name: Option<String>,
    pub tailnet_name: Option<String>,
    pub account_name: Option<String>,
    pub auth_url: Option<String>,
    pub operator_required: bool,
    pub exit_node_id: Option<String>,
    pub exit_node_allow_lan: bool,
    pub corp_dns: bool,
    pub route_all: bool,
    pub shields_up: bool,
    pub exit_nodes: Vec<TailscaleExitNode>,
    pub peers: Vec<TailscalePeer>,
    pub profiles: Vec<TailscaleProfile>,
    pub current_profile_id: Option<String>,
    pub busy_op: Option<crate::network::VpnBusyOp>,
    pub last_error: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MullvadConnectionState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Disconnecting,
    Blocked,
}

impl MullvadConnectionState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Disconnected => "Disconnected",
            Self::Connecting => "Connecting",
            Self::Connected => "Connected",
            Self::Disconnecting => "Disconnecting",
            Self::Blocked => "Blocked",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MullvadQuantumMode {
    #[default]
    Auto,
    On,
    Off,
}

impl MullvadQuantumMode {
    pub fn cli_arg(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MullvadCountry {
    pub code: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MullvadState {
    pub installed: bool,
    pub state: MullvadConnectionState,
    pub relay_location: Option<String>,
    pub blocked_reason: Option<String>,
    pub selected_country: Option<String>,
    pub countries: Vec<MullvadCountry>,
    pub lockdown_mode: bool,
    pub quantum_resistant: MullvadQuantumMode,
    pub busy_op: Option<crate::network::VpnBusyOp>,
    pub last_error: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WarpConnectionState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Disconnecting,
    Error,
}

impl WarpConnectionState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Disconnected => "Disconnected",
            Self::Connecting => "Connecting",
            Self::Connected => "Connected",
            Self::Disconnecting => "Disconnecting",
            Self::Error => "Error",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WarpMode {
    #[default]
    Warp,
    Doh,
    WarpWithDoh,
}

impl WarpMode {
    pub fn cli_arg(self) -> &'static str {
        match self {
            Self::Warp => "warp",
            Self::Doh => "doh",
            Self::WarpWithDoh => "warp+doh",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WarpState {
    pub installed: bool,
    pub state: WarpConnectionState,
    pub mode: WarpMode,
    pub status_detail: Option<String>,
    pub busy_op: Option<crate::network::VpnBusyOp>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VpnServicesState {
    pub tailscale: TailscaleState,
    pub mullvad: MullvadState,
    pub warp: WarpState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VpnCommand {
    RefreshAll,
    RefreshTailscale,
    RefreshMullvad,
    RefreshWarp,
    ClearTailscaleError,
    ClearMullvadError,
    ClearWarpError,
    TailscaleSetRunning(bool),
    TailscaleLoginInteractive,
    TailscaleSetExitNode(Option<String>),
    TailscaleSetExitNodeAllowLan(bool),
    TailscaleSetCorpDns(bool),
    TailscaleSetRouteAll(bool),
    TailscaleSetShieldsUp(bool),
    TailscaleSwitchProfile(String),
    MullvadConnect,
    MullvadDisconnect,
    MullvadSetCountry(String),
    MullvadSetLockdown(bool),
    MullvadSetQuantum(MullvadQuantumMode),
    WarpConnect,
    WarpDisconnect,
    WarpSetMode(WarpMode),
}
