pub mod tailscale;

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
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VpnServicesState {
    pub tailscale: TailscaleState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VpnCommand {
    RefreshAll,
    TailscaleSetRunning(bool),
    TailscaleLoginInteractive,
    TailscaleSetExitNode(Option<String>),
    TailscaleSetExitNodeAllowLan(bool),
    TailscaleSetCorpDns(bool),
    TailscaleSetRouteAll(bool),
    TailscaleSetShieldsUp(bool),
    TailscaleSwitchProfile(String),
}
