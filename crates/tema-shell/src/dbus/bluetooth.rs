use std::{
    cmp::Reverse,
    collections::HashMap,
    os::fd::OwnedFd,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use zbus::{
    fdo::{InterfacesAddedStream, InterfacesRemovedStream, ObjectManagerProxy, PropertiesProxy},
    names::InterfaceName,
    Connection, MatchRule, ObjectPath, OwnedVariant, Variant,
};

use {
    super::{extract_str, update_snapshot, DbusSnapshot},
    crate::bluetooth::{
        sort_bt_devices, BluetoothBusyOp, BluetoothCommand, BluetoothDevice, BluetoothPairingKind,
        BluetoothPairingPrompt, BluetoothPowerState, BluetoothState, BLUEZ_ADAPTER_IFACE,
        BLUEZ_AGENT_MANAGER_IFACE, BLUEZ_AGENT_MANAGER_PATH, BLUEZ_AGENT_PATH, BLUEZ_BATTERY_IFACE,
        BLUEZ_DEST, BLUEZ_DEVICE_IFACE, BLUEZ_ROOT_PATH,
    },
};

/// D-Bus error returned by `org.bluez.Agent1` callbacks.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error", impl_display = true)]
pub enum BluezAgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Rejected(String),
    Canceled(String),
}

pub(super) enum PairingReply {
    Accepted(Option<String>),
    Rejected,
    Canceled,
}

#[derive(Clone)]
pub(super) struct PendingPairingReplies {
    pending: Arc<Mutex<HashMap<u64, async_channel::Sender<PairingReply>>>>,
    next_id: Arc<AtomicU64>,
}

impl PendingPairingReplies {
    pub(super) fn new() -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub(super) fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn insert(
        &self,
    ) -> (u64, async_channel::Sender<PairingReply>, async_channel::Receiver<PairingReply>) {
        let request_id = self.next_id();
        let (tx, rx) = async_channel::bounded(1);
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(request_id, tx.clone());
        (request_id, tx, rx)
    }

    pub(super) fn remove_if_same(&self, request_id: u64, tx: &async_channel::Sender<PairingReply>) {
        let mut guard = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .get(&request_id)
            .is_some_and(|existing| existing.same_channel(tx))
        {
            guard.remove(&request_id);
        }
    }

    pub(super) fn respond(
        &self,
        request_id: u64,
        accepted: bool,
        pin: Option<String>,
        snapshot: &Arc<Mutex<DbusSnapshot>>,
        wakeup_write_fd: Option<&OwnedFd>,
    ) {
        let tx = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&request_id);
        if let Some(tx) = tx {
            let reply = if accepted { PairingReply::Accepted(pin) } else { PairingReply::Rejected };
            let _ = tx.try_send(reply);
        }
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            if snap
                .bluetooth
                .pending_pairing
                .as_ref()
                .is_some_and(|p| p.request_id == request_id)
            {
                snap.bluetooth.pending_pairing = None;
                true
            } else {
                false
            }
        });
    }

    pub(super) fn cancel_all(
        &self,
        snapshot: &Arc<Mutex<DbusSnapshot>>,
        wakeup_write_fd: Option<&OwnedFd>,
    ) {
        let txs: Vec<_> = {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.drain().map(|(_, tx)| tx).collect()
        };
        for tx in txs {
            let _ = tx.try_send(PairingReply::Canceled);
        }
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            if snap.bluetooth.pending_pairing.is_some() {
                snap.bluetooth.pending_pairing = None;
                true
            } else {
                false
            }
        });
    }
}

fn resolve_device_name(snapshot: &Arc<Mutex<DbusSnapshot>>, device_path: &str) -> String {
    let from_snapshot = snapshot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .bluetooth
        .devices
        .iter()
        .find(|d| d.object_path == device_path && !d.name.is_empty())
        .map(|d| d.name.clone());
    from_snapshot.unwrap_or_else(|| {
        device_path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(device_path)
            .to_string()
    })
}

struct BluezAgent {
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    replies: PendingPairingReplies,
}

impl BluezAgent {
    async fn prompt_user(
        &self,
        device: ObjectPath<'_>,
        kind: BluetoothPairingKind,
    ) -> Result<Option<String>, BluezAgentError> {
        self.replies
            .cancel_all(&self.snapshot, self.wakeup_write_fd.as_deref());

        let device_path = device.as_str().to_string();
        let device_name = resolve_device_name(&self.snapshot, &device_path);
        let (request_id, tx, rx) = self.replies.insert();
        let prompt = BluetoothPairingPrompt { request_id, device_path, device_name, kind };

        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            snap.bluetooth.pending_pairing = Some(prompt);
            true
        });

        let reply = rx.recv().await;
        self.replies.remove_if_same(request_id, &tx);

        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            if snap
                .bluetooth
                .pending_pairing
                .as_ref()
                .is_some_and(|p| p.request_id == request_id)
            {
                snap.bluetooth.pending_pairing = None;
                true
            } else {
                false
            }
        });

        match reply {
            Ok(PairingReply::Accepted(pin)) => Ok(pin),
            Ok(PairingReply::Rejected) => {
                Err(BluezAgentError::Rejected("Pairing rejected".to_string()))
            }
            Ok(PairingReply::Canceled) | Err(_) => {
                Err(BluezAgentError::Canceled("Pairing canceled".to_string()))
            }
        }
    }
}

#[zbus::interface(name = "org.bluez.Agent1")]
impl BluezAgent {
    fn release(&self) {
        self.replies
            .cancel_all(&self.snapshot, self.wakeup_write_fd.as_deref());
    }

    fn cancel(&self) {
        self.replies
            .cancel_all(&self.snapshot, self.wakeup_write_fd.as_deref());
    }

    async fn request_confirmation(
        &self,
        device: ObjectPath<'_>,
        passkey: u32,
    ) -> Result<(), BluezAgentError> {
        self.prompt_user(device, BluetoothPairingKind::ConfirmPasskey(passkey))
            .await
            .map(|_| ())
    }

    async fn request_pin_code(&self, device: ObjectPath<'_>) -> Result<String, BluezAgentError> {
        let pin = self
            .prompt_user(device, BluetoothPairingKind::RequestPinCode)
            .await?;
        validate_bluez_pin_code(pin.as_deref())
    }

    async fn request_passkey(&self, device: ObjectPath<'_>) -> Result<u32, BluezAgentError> {
        let pin = self
            .prompt_user(device, BluetoothPairingKind::RequestPasskey)
            .await?;
        let trimmed = pin.as_deref().map(str::trim).unwrap_or("");
        match trimmed.parse::<u32>() {
            Ok(passkey) if passkey <= 999_999 => Ok(passkey),
            _ => Err(BluezAgentError::Rejected("Passkey must be a 6-digit number".to_string())),
        }
    }

    fn display_passkey(&self, device: ObjectPath<'_>, passkey: u32, entered: u16) {
        let device_path = device.as_str().to_string();
        let mut updated_in_place = false;
        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            if let Some(existing) = snap.bluetooth.pending_pairing.as_mut() {
                if existing.device_path == device_path
                    && matches!(
                        existing.kind,
                        BluetoothPairingKind::DisplayPasskey { passkey: p, .. } if p == passkey
                    )
                {
                    updated_in_place = true;
                    let next_kind = BluetoothPairingKind::DisplayPasskey { passkey, entered };
                    let changed = existing.kind != next_kind;
                    existing.kind = next_kind;
                    return changed;
                }
            }
            false
        });
        if !updated_in_place {
            self.replies
                .cancel_all(&self.snapshot, self.wakeup_write_fd.as_deref());
            let request_id = self.replies.next_id();
            let device_name = resolve_device_name(&self.snapshot, &device_path);
            let prompt = BluetoothPairingPrompt {
                request_id,
                device_path,
                device_name,
                kind: BluetoothPairingKind::DisplayPasskey { passkey, entered },
            };
            update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
                snap.bluetooth.pending_pairing = Some(prompt);
                true
            });
        }
    }

    fn display_pin_code(&self, device: ObjectPath<'_>, pincode: &str) {
        self.replies
            .cancel_all(&self.snapshot, self.wakeup_write_fd.as_deref());
        let request_id = self.replies.next_id();
        let device_path = device.as_str().to_string();
        let device_name = resolve_device_name(&self.snapshot, &device_path);
        let prompt = BluetoothPairingPrompt {
            request_id,
            device_path,
            device_name,
            kind: BluetoothPairingKind::DisplayPinCode(pincode.to_string()),
        };
        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            snap.bluetooth.pending_pairing = Some(prompt);
            true
        });
    }

    async fn request_authorization(&self, device: ObjectPath<'_>) -> Result<(), BluezAgentError> {
        self.prompt_user(device, BluetoothPairingKind::Authorize)
            .await
            .map(|_| ())
    }

    async fn authorize_service(
        &self,
        device: ObjectPath<'_>,
        uuid: &str,
    ) -> Result<(), BluezAgentError> {
        self.prompt_user(device, BluetoothPairingKind::AuthorizeService { uuid: uuid.to_string() })
            .await
            .map(|_| ())
    }
}

fn validate_bluez_pin_code(pin: Option<&str>) -> Result<String, BluezAgentError> {
    let trimmed = pin.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return Err(BluezAgentError::Rejected("PIN cannot be empty".to_string()));
    }
    if trimmed.len() > 16 {
        return Err(BluezAgentError::Rejected("PIN must be at most 16 characters".to_string()));
    }
    Ok(trimmed.to_string())
}

/// Re-export / re-register `org.bluez.Agent1` safely (idempotent if the object
/// is already exported on `conn.object_server()`).
pub(super) async fn register_bluez_agent(
    conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    replies: PendingPairingReplies,
) -> bool {
    let Some(conn) = conn else {
        return false;
    };

    let agent = BluezAgent { snapshot: Arc::clone(snapshot), wakeup_write_fd, replies };

    let _ = conn
        .object_server()
        .remove::<BluezAgent, _>(BLUEZ_AGENT_PATH)
        .await;
    if let Err(err) = conn.object_server().at(BLUEZ_AGENT_PATH, agent).await {
        log::warn!("failed to export BlueZ Agent1 at {BLUEZ_AGENT_PATH}: {err}");
        return false;
    }

    let agent_path = ObjectPath::from_static_str_unchecked(BLUEZ_AGENT_PATH);
    if let Err(err) = conn
        .call_method(
            Some(BLUEZ_DEST),
            BLUEZ_AGENT_MANAGER_PATH,
            Some(BLUEZ_AGENT_MANAGER_IFACE),
            "RegisterAgent",
            &(&agent_path, "KeyboardDisplay"),
        )
        .await
    {
        log::warn!("bluez AgentManager1.RegisterAgent failed: {err}");
        let _ = conn
            .object_server()
            .remove::<BluezAgent, _>(BLUEZ_AGENT_PATH)
            .await;
        return false;
    }

    if let Err(err) = conn
        .call_method(
            Some(BLUEZ_DEST),
            BLUEZ_AGENT_MANAGER_PATH,
            Some(BLUEZ_AGENT_MANAGER_IFACE),
            "RequestDefaultAgent",
            &(&agent_path,),
        )
        .await
    {
        log::warn!("bluez AgentManager1.RequestDefaultAgent failed: {err}");
    }

    true
}

pub(super) async fn unregister_bluez_agent(
    conn: Option<&Connection>,
    replies: &PendingPairingReplies,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    replies.cancel_all(snapshot, wakeup_write_fd);
    let Some(conn) = conn else {
        return;
    };

    let agent_path = ObjectPath::from_static_str_unchecked(BLUEZ_AGENT_PATH);
    if let Err(err) = conn
        .call_method(
            Some(BLUEZ_DEST),
            BLUEZ_AGENT_MANAGER_PATH,
            Some(BLUEZ_AGENT_MANAGER_IFACE),
            "UnregisterAgent",
            &(&agent_path,),
        )
        .await
    {
        log::debug!("bluez AgentManager1.UnregisterAgent failed: {err}");
    }
    let _ = conn
        .object_server()
        .remove::<BluezAgent, _>(BLUEZ_AGENT_PATH)
        .await;
}

const BLUEZ_ADAPTER_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(BLUEZ_ADAPTER_IFACE);
const BLUEZ_DEVICE_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(BLUEZ_DEVICE_IFACE);

#[derive(Clone, Debug, Eq, PartialEq)]
struct ParsedAdapter {
    path: String,
    powered: bool,
    power_state: BluetoothPowerState,
    discovering: bool,
    discoverable: bool,
    pairable: bool,
}

fn select_best_adapter(adapters: &[ParsedAdapter]) -> Option<&ParsedAdapter> {
    adapters
        .iter()
        .max_by_key(|a| (a.powered, !a.power_state.is_blocked(), Reverse(a.path.as_str())))
}

fn device_belongs_to_adapter(
    device_path: &str,
    device_adapter_prop: Option<&str>,
    adapter_path: &str,
) -> bool {
    if let Some(prop) = device_adapter_prop {
        return prop == adapter_path;
    }
    device_path.starts_with(adapter_path)
        && device_path.as_bytes().get(adapter_path.len()) == Some(&b'/')
}

async fn fetch_bluetooth_state(conn: &Connection) -> BluetoothState {
    let obj_mgr = match ObjectManagerProxy::builder(conn)
        .destination(BLUEZ_DEST)
        .path(BLUEZ_ROOT_PATH)
        .build()
        .await
    {
        Ok(proxy) => proxy,
        Err(err) => {
            log::debug!("bluez ObjectManagerProxy unavailable: {err}");
            return BluetoothState::default();
        }
    };

    let objects = match obj_mgr.get_managed_objects().await {
        Ok(objs) => objs,
        Err(err) => {
            log::debug!("bluez GetManagedObjects failed: {err}");
            return BluetoothState::default();
        }
    };

    let mut adapters = Vec::new();
    let mut all_devices = Vec::new();

    for (obj_path, ifaces) in &objects {
        let path_str = obj_path.as_str();
        if let Some((_, props)) = ifaces
            .iter()
            .find(|(iface, _)| iface.as_str() == BLUEZ_ADAPTER_IFACE)
        {
            let powered = props
                .get("Powered")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let power_state_raw = props.get("PowerState").and_then(|v| extract_str(v));
            let power_state = BluetoothPowerState::from_bluez(power_state_raw.as_deref(), powered);
            let discovering = props
                .get("Discovering")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let discoverable = props
                .get("Discoverable")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let pairable = props
                .get("Pairable")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            adapters.push(ParsedAdapter {
                path: path_str.to_string(),
                powered,
                power_state,
                discovering,
                discoverable,
                pairable,
            });
        }

        if let Some((_, props)) = ifaces
            .iter()
            .find(|(iface, _)| iface.as_str() == BLUEZ_DEVICE_IFACE)
        {
            let adapter_prop = props
                .get("Adapter")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let address = props
                .get("Address")
                .and_then(|v| extract_str(v))
                .unwrap_or_default();
            let alias = props
                .get("Alias")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let dev_name = props
                .get("Name")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let has_name = dev_name.is_some()
                || alias.as_deref().is_some_and(|a| {
                    !a.eq_ignore_ascii_case(&address)
                        && !a.replace('-', ":").eq_ignore_ascii_case(&address)
                });
            let name = alias.or(dev_name).unwrap_or_else(|| address.clone());
            let icon = props
                .get("Icon")
                .and_then(|v| extract_str(v))
                .filter(|s| !s.is_empty());
            let paired = props
                .get("Paired")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let bonded = props
                .get("Bonded")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let trusted = props
                .get("Trusted")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let blocked = props
                .get("Blocked")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let connected = props
                .get("Connected")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let services_resolved = props
                .get("ServicesResolved")
                .and_then(|v| bool::try_from(&**v).ok())
                .unwrap_or(false);
            let battery_pct = ifaces
                .iter()
                .find(|(iface, _)| iface.as_str() == BLUEZ_BATTERY_IFACE)
                .and_then(|(_, bat_props)| bat_props.get("Percentage"))
                .and_then(|v| u8::try_from(&**v).ok())
                .map(|pct| pct.min(100));
            all_devices.push((
                adapter_prop,
                BluetoothDevice {
                    object_path: path_str.to_string(),
                    address,
                    name,
                    icon,
                    paired,
                    bonded,
                    trusted,
                    blocked,
                    connected,
                    services_resolved,
                    has_name,
                    battery_pct,
                },
            ));
        }
    }

    let Some(adapter) = select_best_adapter(&adapters) else {
        return BluetoothState::default();
    };

    let mut devices: Vec<BluetoothDevice> = all_devices
        .into_iter()
        .filter(|(adapter_prop, dev)| {
            device_belongs_to_adapter(&dev.object_path, adapter_prop.as_deref(), &adapter.path)
        })
        .map(|(_, dev)| dev)
        .collect();

    sort_bt_devices(&mut devices);

    BluetoothState {
        available: true,
        powered: adapter.powered,
        power_state: adapter.power_state,
        power_busy: false,
        discovering: adapter.discovering,
        discovery_owned: false,
        discoverable: adapter.discoverable,
        pairable: adapter.pairable,
        adapter_path: Some(adapter.path.clone()),
        devices,
        last_error: None,
        pending_pairing: None,
        busy_device: None,
    }
}

pub(super) async fn setup_bluetooth_streams(
    conn: &Connection,
) -> (Option<InterfacesAddedStream>, Option<InterfacesRemovedStream>) {
    let Ok(proxy) = ObjectManagerProxy::builder(conn)
        .destination(BLUEZ_DEST)
        .path(BLUEZ_ROOT_PATH)
        .build()
        .await
    else {
        return (None, None);
    };
    let added = proxy.receive_interfaces_added().await.ok();
    let removed = proxy.receive_interfaces_removed().await.ok();
    (added, removed)
}

pub(super) async fn setup_bluetooth_props_stream(conn: &Connection) -> Option<zbus::MessageStream> {
    let rule = match MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(BLUEZ_DEST)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            log::debug!("bluez PropertiesChanged match rule failed: {err}");
            return None;
        }
    };
    zbus::MessageStream::for_match_rule(rule, conn, None)
        .await
        .ok()
}

fn props_msg_matches(msg: &zbus::Message, rules: &[(&str, &[&str])]) -> bool {
    let Ok((iface, changed, invalidated)) =
        msg.body()
            .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
    else {
        return false;
    };
    rules.iter().any(|(target_iface, keys)| {
        iface == *target_iface
            && keys
                .iter()
                .any(|key| changed.contains_key(*key) || invalidated.iter().any(|k| k == *key))
    })
}

pub(super) fn should_refresh_bluetooth_for_props_msg(msg: &zbus::Message) -> bool {
    props_msg_matches(
        msg,
        &[
            (
                BLUEZ_DEVICE_IFACE,
                &[
                    "Connected",
                    "Paired",
                    "Bonded",
                    "Trusted",
                    "Blocked",
                    "ServicesResolved",
                    "Alias",
                    "Name",
                    "Icon",
                ],
            ),
            (BLUEZ_BATTERY_IFACE, &["Percentage"]),
            (
                BLUEZ_ADAPTER_IFACE,
                &["Powered", "PowerState", "Discovering", "Discoverable", "Pairable"],
            ),
        ],
    )
}

/// Returns `true` for high-priority BlueZ `PropertiesChanged` signals that
/// should refresh immediately without coalescing:
/// - `Device1`: `Connected`, `Paired`
/// - `Adapter1`: `Powered`, `PowerState`, `Discovering`
/// (checked in both `changed` and `invalidated`).
pub(super) fn is_critical_bt_props_msg(msg: &zbus::Message) -> bool {
    props_msg_matches(
        msg,
        &[
            (BLUEZ_DEVICE_IFACE, &["Connected", "Paired"]),
            (BLUEZ_ADAPTER_IFACE, &["Powered", "PowerState", "Discovering"]),
        ],
    )
}

/// Returns `true` for BlueZ `PropertiesChanged` signals that can affect
/// peripheral/gaming battery state (`Battery1.Percentage` or `Device1.Connected`
/// in `changed` or `invalidated`).
pub(super) fn is_gaming_battery_bt_props_msg(msg: &zbus::Message) -> bool {
    props_msg_matches(
        msg,
        &[(BLUEZ_BATTERY_IFACE, &["Percentage"]), (BLUEZ_DEVICE_IFACE, &["Connected"])],
    )
}

/// Tracks per-runtime Bluetooth worker coordination shared between `run_dbus_loop`
/// and off-loop `tema-bt-op` worker threads.
#[derive(Clone, Default)]
pub(super) struct BluetoothOpState {
    /// Monotonic sequence number of the latest device-level busy operation
    /// (`Connect`, `Disconnect`, `Pair`, `Remove`). Only the worker holding the
    /// current sequence clears `busy_device` on completion.
    op_seq: Arc<AtomicU64>,
    /// Whether this D-Bus client currently owns an active `Adapter1.StartDiscovery`
    /// reference count in BlueZ.
    discovery_owned: Arc<AtomicBool>,
    /// Whether a `StartDiscovery` D-Bus call is currently in flight.
    discovery_starting: Arc<AtomicBool>,
}

impl BluetoothOpState {
    pub(super) fn take_discovery_owned(&self) -> bool {
        self.discovery_owned.swap(false, Ordering::AcqRel)
    }

    pub(super) fn clear_discovery_owned(&self) {
        self.discovery_owned.store(false, Ordering::Relaxed);
        self.discovery_starting.store(false, Ordering::Release);
    }
}

/// Format a BlueZ D-Bus error into a concise user-facing message.
pub(super) fn format_bluez_error(action: &str, err: &zbus::Error) -> String {
    format_bluez_error_msg(action, &err.to_string())
}

fn format_bluez_error_msg(action: &str, msg: &str) -> String {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("rfkill")
        || lower.contains("rf-kill")
        || lower.contains("blocked through rfkill")
    {
        return "Bluetooth is blocked by hardware switch (rfkill)".to_string();
    }
    if lower.contains("authenticationcanceled") || lower.contains("canceled") {
        return format!("{action} canceled");
    }
    if lower.contains("authenticationrejected") || lower.contains("rejected") {
        return format!("{action} rejected by device");
    }
    if lower.contains("authenticationfailed") {
        return "Authentication failed".to_string();
    }
    if lower.contains("pagetimeout")
        || lower.contains("page timeout")
        || lower.contains("br-connection-page-timeout")
    {
        return "Device did not respond (out of range or powered off)".to_string();
    }
    if lower.contains("key-missing") {
        return "Pairing key missing — remove and re-pair the device".to_string();
    }
    if lower.contains("profileunavailable")
        || lower.contains("profile-unavailable")
        || lower.contains("no more profiles")
    {
        return "No compatible Bluetooth audio/profile service available".to_string();
    }
    if lower.contains("alreadyconnected") || lower.contains("already-connected") {
        return "Device is already connected".to_string();
    }
    if lower.contains("alreadyexists") || lower.contains("already paired") {
        return "Device is already paired".to_string();
    }
    if lower.contains("connection-refused") {
        return "Connection refused by device".to_string();
    }
    if lower.contains("inprogress") {
        return "Another Bluetooth operation is already in progress".to_string();
    }
    if lower.contains("error.busy") || lower.contains("connection-busy") {
        return "Bluetooth adapter or device is busy".to_string();
    }
    if lower.contains("notready") || lower.contains("adapter-not-powered") {
        return "Bluetooth adapter is not ready".to_string();
    }
    if lower.contains("doesnotexist") {
        return "Bluetooth device no longer available".to_string();
    }
    if lower.contains("noreply") || lower.contains("timed out") || lower.contains("timeout") {
        return format!("{action} timed out");
    }
    format!("{action} failed: {msg}")
}

/// Derive the BlueZ adapter object path from a device object path
/// (e.g. `"/org/bluez/hci1/dev_AA_BB"` -> `Some("/org/bluez/hci1")`),
/// falling back to `fallback_adapter`.
fn resolve_device_adapter_path<'a>(
    device_path: &'a str,
    fallback_adapter: Option<&'a str>,
) -> Option<&'a str> {
    if let Some((parent, leaf)) = device_path.rsplit_once('/') {
        if leaf.starts_with("dev_")
            && parent
                .strip_prefix("/org/bluez/")
                .is_some_and(|adapter| !adapter.is_empty() && !adapter.contains('/'))
        {
            return Some(parent);
        }
    }
    fallback_adapter
}

pub(super) async fn refresh_bluetooth(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    op_state: &BluetoothOpState,
) {
    let mut next = match system_conn {
        Some(conn) => fetch_bluetooth_state(conn).await,
        None => BluetoothState::default(),
    };
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if !next.available || !next.powered || (snap.bluetooth.discovering && !next.discovering) {
            op_state.discovery_owned.store(false, Ordering::Relaxed);
        }
        next.power_busy = snap.bluetooth.power_busy;
        next.discovery_owned = op_state.discovery_owned.load(Ordering::Relaxed)
            && next.available
            && next.powered
            && next.discovering;
        let any_newly_connected = next.devices.iter().any(|d| {
            d.connected
                && !snap
                    .bluetooth
                    .devices
                    .iter()
                    .any(|prev| prev.object_path == d.object_path && prev.connected)
        });
        next.last_error = if !next.available
            || (snap.bluetooth.powered && !next.powered)
            || any_newly_connected
        {
            None
        } else {
            snap.bluetooth.last_error.clone()
        };
        next.pending_pairing = if !next.available || !next.powered {
            None
        } else {
            match &snap.bluetooth.pending_pairing {
                Some(p)
                    if matches!(
                        p.kind,
                        BluetoothPairingKind::DisplayPasskey { .. }
                            | BluetoothPairingKind::DisplayPinCode(_)
                    ) && (next
                        .devices
                        .iter()
                        .any(|d| d.object_path == p.device_path && d.paired)
                        || (snap
                            .bluetooth
                            .devices
                            .iter()
                            .any(|prev| prev.object_path == p.device_path)
                            && !next.devices.iter().any(|d| d.object_path == p.device_path))
                        || (snap
                            .bluetooth
                            .devices
                            .iter()
                            .any(|prev| prev.object_path == p.device_path && prev.connected)
                            && next.devices.iter().any(|d| {
                                d.object_path == p.device_path && !d.connected && !d.paired
                            }))) =>
                {
                    None
                }
                other => other.clone(),
            }
        };
        next.busy_device =
            if next.available && next.powered { snap.bluetooth.busy_device.clone() } else { None };
        if snap.bluetooth != next {
            snap.bluetooth = next;
            true
        } else {
            false
        }
    });
}

fn snapshot_adapter_path(snapshot: &Arc<Mutex<DbusSnapshot>>) -> Option<String> {
    snapshot
        .lock()
        .map(|s| s.bluetooth.adapter_path.clone())
        .unwrap_or_else(|poisoned| poisoned.into_inner().bluetooth.adapter_path.clone())
}

fn spawn_bt_worker(
    name: &str,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup: Option<&Arc<OwnedFd>>,
    clear_busy: bool,
    clear_power_busy: bool,
    f: impl FnOnce() + Send + 'static,
) -> bool {
    match std::thread::Builder::new().name(name.to_string()).spawn(f) {
        Ok(_) => true,
        Err(err) => {
            log::warn!("failed to spawn {name} thread: {err}");
            update_snapshot(snapshot, wakeup.map(Arc::as_ref), |snap| {
                if clear_busy {
                    snap.bluetooth.busy_device = None;
                }
                if clear_power_busy {
                    snap.bluetooth.power_busy = false;
                }
                snap.bluetooth.last_error = Some("Failed to start Bluetooth worker".to_string());
                true
            });
            false
        }
    }
}

pub(super) fn dispatch_bluetooth_command(
    system_conn: Option<&Connection>,
    system_interactive_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&Arc<OwnedFd>>,
    replies: &PendingPairingReplies,
    op_state: &BluetoothOpState,
    cmd: BluetoothCommand,
) {
    match cmd {
        BluetoothCommand::RespondPairing { request_id, accepted, pin } => {
            replies.respond(request_id, accepted, pin, snapshot, wakeup_write_fd.map(Arc::as_ref));
        }
        BluetoothCommand::ClearError => {
            update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                if snap.bluetooth.last_error.is_some() {
                    snap.bluetooth.last_error = None;
                    true
                } else {
                    false
                }
            });
        }
        BluetoothCommand::Refresh => {
            let conn = system_conn.cloned();
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker(
                "tema-bt-refresh",
                snapshot,
                wakeup_write_fd,
                false,
                false,
                move || {
                    zbus::block_on(refresh_bluetooth(
                        conn.as_ref(),
                        &snap_bg,
                        wakeup_bg.as_deref(),
                        &op_state_bg,
                    ));
                },
            );
        }
        BluetoothCommand::SetPowered(powered) => {
            if !powered {
                replies.cancel_all(snapshot, wakeup_write_fd.map(Arc::as_ref));
                op_state.op_seq.fetch_add(1, Ordering::AcqRel);
            }
            let adapter_path = snapshot_adapter_path(snapshot);
            let op_conn = system_interactive_conn.or(system_conn).cloned();
            let (Some(op_conn), Some(path)) = (op_conn, adapter_path) else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    if !powered {
                        snap.bluetooth.busy_device = None;
                        snap.bluetooth.discovery_owned = false;
                    }
                    snap.bluetooth.power_busy = false;
                    snap.bluetooth.last_error = Some("Bluetooth adapter unavailable".to_string());
                    true
                });
                return;
            };
            update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                if !powered {
                    snap.bluetooth.busy_device = None;
                }
                snap.bluetooth.power_busy = true;
                snap.bluetooth.last_error = None;
                true
            });
            let fast_conn = system_conn.cloned();
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, false, true, move || {
                zbus::block_on(async move {
                    let cmd_error = set_dbus_property(
                        &op_conn,
                        &path,
                        BLUEZ_ADAPTER_IFACE_NAME,
                        "Powered",
                        &Variant::from(powered),
                        "Bluetooth power",
                    )
                    .await;
                    if !powered && cmd_error.is_none() {
                        op_state_bg.clear_discovery_owned();
                    }
                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                        snap.bluetooth.power_busy = false;
                        if !powered && cmd_error.is_none() {
                            snap.bluetooth.discovery_owned = false;
                        }
                        if let Some(err) = cmd_error {
                            snap.bluetooth.last_error = Some(err);
                        }
                        true
                    });
                    refresh_bluetooth(
                        fast_conn.as_ref(),
                        &snap_bg,
                        wakeup_bg.as_deref(),
                        &op_state_bg,
                    )
                    .await;
                });
            });
        }
        BluetoothCommand::ToggleDiscovery => {
            let (adapter_path, discovering, powered) = snapshot
                .lock()
                .map(|s| {
                    (s.bluetooth.adapter_path.clone(), s.bluetooth.discovering, s.bluetooth.powered)
                })
                .unwrap_or_else(|poisoned| {
                    let guard = poisoned.into_inner();
                    (
                        guard.bluetooth.adapter_path.clone(),
                        guard.bluetooth.discovering,
                        guard.bluetooth.powered,
                    )
                });
            if !powered {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    let err = Some("Turn on Bluetooth before scanning".to_string());
                    if snap.bluetooth.last_error != err {
                        snap.bluetooth.last_error = err;
                        true
                    } else {
                        false
                    }
                });
                return;
            }
            if op_state.discovery_owned.load(Ordering::Acquire) {
                dispatch_bluetooth_command(
                    system_conn,
                    system_interactive_conn,
                    snapshot,
                    wakeup_write_fd,
                    replies,
                    op_state,
                    BluetoothCommand::StopDiscovery,
                );
                return;
            }
            if discovering {
                return;
            }
            let (Some(conn), Some(path)) = (system_conn.cloned(), adapter_path) else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    snap.bluetooth.last_error = Some("Bluetooth adapter unavailable".to_string());
                    true
                });
                return;
            };
            if op_state.discovery_starting.swap(true, Ordering::AcqRel) {
                return;
            }
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            if !spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, false, false, move || {
                zbus::block_on(async move {
                    let cmd_error = match conn
                        .call_method(
                            Some(BLUEZ_DEST),
                            path.as_str(),
                            Some(BLUEZ_ADAPTER_IFACE),
                            "StartDiscovery",
                            &(),
                        )
                        .await
                    {
                        Ok(_) => {
                            op_state_bg.discovery_owned.store(true, Ordering::Release);
                            op_state_bg
                                .discovery_starting
                                .store(false, Ordering::Release);
                            None
                        }
                        Err(err) => {
                            op_state_bg
                                .discovery_starting
                                .store(false, Ordering::Release);
                            log::warn!("bluez Adapter1.StartDiscovery on {path} failed: {err}");
                            Some(format_bluez_error("Start scan", &err))
                        }
                    };
                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                        if snap.bluetooth.last_error != cmd_error {
                            snap.bluetooth.last_error = cmd_error;
                            true
                        } else {
                            false
                        }
                    });
                    refresh_bluetooth(Some(&conn), &snap_bg, wakeup_bg.as_deref(), &op_state_bg)
                        .await;
                });
            }) {
                op_state.discovery_starting.store(false, Ordering::Release);
            }
        }
        BluetoothCommand::StopDiscovery => {
            if !op_state.discovery_owned.swap(false, Ordering::AcqRel) {
                return;
            }
            let adapter_path = snapshot_adapter_path(snapshot);
            let (Some(conn), Some(path)) = (system_conn.cloned(), adapter_path) else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    if snap.bluetooth.discovery_owned {
                        snap.bluetooth.discovery_owned = false;
                        true
                    } else {
                        false
                    }
                });
                return;
            };
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, false, false, move || {
                zbus::block_on(async move {
                    let cmd_error = match conn
                        .call_method(
                            Some(BLUEZ_DEST),
                            path.as_str(),
                            Some(BLUEZ_ADAPTER_IFACE),
                            "StopDiscovery",
                            &(),
                        )
                        .await
                    {
                        Ok(_) => None,
                        Err(err) => {
                            let lower = err.to_string().to_ascii_lowercase();
                            if lower.contains("no discovery started") {
                                None
                            } else {
                                log::warn!("bluez Adapter1.StopDiscovery on {path} failed: {err}");
                                Some(format_bluez_error("Stop scan", &err))
                            }
                        }
                    };
                    if let Some(err) = cmd_error {
                        update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                            snap.bluetooth.last_error = Some(err);
                            true
                        });
                    }
                    refresh_bluetooth(Some(&conn), &snap_bg, wakeup_bg.as_deref(), &op_state_bg)
                        .await;
                });
            });
        }
        BluetoothCommand::SetDiscoverable(discoverable) => {
            let adapter_path = snapshot_adapter_path(snapshot);
            let (Some(conn), Some(path)) = (system_conn.cloned(), adapter_path) else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    snap.bluetooth.last_error = Some("Bluetooth adapter unavailable".to_string());
                    true
                });
                return;
            };
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, false, false, move || {
                zbus::block_on(async move {
                    let cmd_error = set_dbus_property(
                        &conn,
                        &path,
                        BLUEZ_ADAPTER_IFACE_NAME,
                        "Discoverable",
                        &Variant::from(discoverable),
                        "Discoverable",
                    )
                    .await;
                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                        if snap.bluetooth.last_error != cmd_error {
                            snap.bluetooth.last_error = cmd_error;
                            true
                        } else {
                            false
                        }
                    });
                    refresh_bluetooth(Some(&conn), &snap_bg, wakeup_bg.as_deref(), &op_state_bg)
                        .await;
                });
            });
        }
        BluetoothCommand::Connect(ref path)
        | BluetoothCommand::Disconnect(ref path)
        | BluetoothCommand::Pair(ref path)
        | BluetoothCommand::Remove(ref path) => {
            let op = match &cmd {
                BluetoothCommand::Connect(_) => BluetoothBusyOp::Connecting,
                BluetoothCommand::Disconnect(_) => BluetoothBusyOp::Disconnecting,
                BluetoothCommand::Pair(_) => BluetoothBusyOp::Pairing,
                BluetoothCommand::Remove(_) => BluetoothBusyOp::Removing,
                _ => unreachable!(),
            };
            let seq = op_state.op_seq.fetch_add(1, Ordering::AcqRel) + 1;
            let Some(op_conn) = system_interactive_conn.or(system_conn).cloned() else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    snap.bluetooth.busy_device = None;
                    snap.bluetooth.last_error = Some("System D-Bus unavailable".to_string());
                    true
                });
                return;
            };
            let fallback_adapter = snapshot_adapter_path(snapshot);
            set_bt_busy(snapshot, wakeup_write_fd.map(Arc::as_ref), path, op);
            let fast_conn = system_conn.cloned();
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let replies_bg = replies.clone();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, true, false, move || {
                zbus::block_on(async move {
                    let cmd_error = match cmd {
                        BluetoothCommand::Connect(dev_path) => {
                            call_bt_device_method(&op_conn, &dev_path, "Connect", "Connect").await
                        }
                        BluetoothCommand::Disconnect(dev_path) => {
                            call_bt_device_method(&op_conn, &dev_path, "Disconnect", "Disconnect")
                                .await
                        }
                        BluetoothCommand::Pair(dev_path) => {
                            let pair_err =
                                call_bt_device_method(&op_conn, &dev_path, "Pair", "Pair").await;
                            if pair_err.is_none() {
                                if op_state_bg.op_seq.load(Ordering::Acquire) == seq {
                                    let _ = set_dbus_property(
                                        &op_conn,
                                        &dev_path,
                                        BLUEZ_DEVICE_IFACE_NAME,
                                        "Trusted",
                                        &Variant::from(true),
                                        "Trust device",
                                    )
                                    .await;
                                    let mut still_current = false;
                                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                                        if op_state_bg.op_seq.load(Ordering::Acquire) == seq {
                                            still_current = true;
                                            snap.bluetooth.busy_device = Some((
                                                dev_path.clone(),
                                                BluetoothBusyOp::Connecting,
                                            ));
                                            true
                                        } else {
                                            false
                                        }
                                    });
                                    if still_current {
                                        let _ = call_bt_device_method(
                                            &op_conn, &dev_path, "Connect", "Connect",
                                        )
                                        .await;
                                    }
                                }
                            } else if op_state_bg.op_seq.load(Ordering::Acquire) == seq {
                                replies_bg.cancel_all(&snap_bg, wakeup_bg.as_deref());
                            }
                            pair_err
                        }
                        BluetoothCommand::Remove(dev_path) => {
                            match resolve_device_adapter_path(
                                &dev_path,
                                fallback_adapter.as_deref(),
                            ) {
                                None => Some("Bluetooth adapter unavailable".to_string()),
                                Some(adapter) => match ObjectPath::try_from(dev_path.as_str()) {
                                    Ok(obj_path) => {
                                        if let Err(err) = op_conn
                                            .call_method(
                                                Some(BLUEZ_DEST),
                                                adapter,
                                                Some(BLUEZ_ADAPTER_IFACE),
                                                "RemoveDevice",
                                                &(&obj_path,),
                                            )
                                            .await
                                        {
                                            log::warn!(
                                                "bluez Adapter1.RemoveDevice for {dev_path} on {adapter} failed: {err}"
                                            );
                                            Some(format_bluez_error("Remove device", &err))
                                        } else {
                                            None
                                        }
                                    }
                                    Err(err) => {
                                        log::warn!(
                                            "invalid BlueZ device object path {dev_path:?}: {err}"
                                        );
                                        Some(format!("Invalid device path: {err}"))
                                    }
                                },
                            }
                        }
                        _ => unreachable!(),
                    };

                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                        if op_state_bg.op_seq.load(Ordering::Acquire) != seq {
                            return false;
                        }
                        let mut changed = false;
                        if snap.bluetooth.busy_device.is_some() {
                            snap.bluetooth.busy_device = None;
                            changed = true;
                        }
                        if snap.bluetooth.last_error != cmd_error {
                            snap.bluetooth.last_error = cmd_error;
                            changed = true;
                        }
                        changed
                    });
                    refresh_bluetooth(
                        fast_conn.as_ref(),
                        &snap_bg,
                        wakeup_bg.as_deref(),
                        &op_state_bg,
                    )
                    .await;
                });
            });
        }
        BluetoothCommand::CancelOp(path) => {
            let prev_op = snapshot
                .lock()
                .map(|s| s.bluetooth.busy_device.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().bluetooth.busy_device.clone());
            if matches!(prev_op, Some((ref p, _)) if p != &path) {
                return;
            }
            op_state.op_seq.fetch_add(1, Ordering::AcqRel);
            update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                if snap.bluetooth.busy_device.is_some() {
                    snap.bluetooth.busy_device = None;
                    true
                } else {
                    false
                }
            });
            replies.cancel_all(snapshot, wakeup_write_fd.map(Arc::as_ref));

            if matches!(
                prev_op,
                Some((_, BluetoothBusyOp::Disconnecting | BluetoothBusyOp::Removing))
            ) {
                return;
            }
            let Some(conn) = system_conn.cloned() else {
                return;
            };
            let is_connecting = matches!(prev_op, Some((_, BluetoothBusyOp::Connecting)));
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-cancel", snapshot, wakeup_write_fd, false, false, move || {
                zbus::block_on(async move {
                    if let Ok(dev_path) = ObjectPath::try_from(path.as_str()) {
                        let method = if is_connecting { "Disconnect" } else { "CancelPairing" };
                        if let Err(err) = conn
                            .call_method(
                                Some(BLUEZ_DEST),
                                dev_path,
                                Some(BLUEZ_DEVICE_IFACE),
                                method,
                                &(),
                            )
                            .await
                        {
                            let lower = err.to_string().to_ascii_lowercase();
                            let ignorable = if is_connecting {
                                lower.contains("notconnected")
                            } else {
                                lower.contains("doesnotexist") || lower.contains("notinprogress")
                            };
                            if ignorable {
                                log::debug!("bluez Device1.{method} on {path} ignored: {err}");
                            } else {
                                log::warn!("bluez Device1.{method} on {path} failed: {err}");
                            }
                        }
                    }
                    refresh_bluetooth(Some(&conn), &snap_bg, wakeup_bg.as_deref(), &op_state_bg)
                        .await;
                });
            });
        }
        BluetoothCommand::SetTrusted { path, trusted } => {
            let Some(conn) = system_conn.cloned() else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    snap.bluetooth.last_error = Some("System D-Bus unavailable".to_string());
                    true
                });
                return;
            };
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, false, false, move || {
                zbus::block_on(async move {
                    let cmd_error = set_dbus_property(
                        &conn,
                        &path,
                        BLUEZ_DEVICE_IFACE_NAME,
                        "Trusted",
                        &Variant::from(trusted),
                        "Trust device",
                    )
                    .await;
                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                        if snap.bluetooth.last_error != cmd_error {
                            snap.bluetooth.last_error = cmd_error;
                            true
                        } else {
                            false
                        }
                    });
                    refresh_bluetooth(Some(&conn), &snap_bg, wakeup_bg.as_deref(), &op_state_bg)
                        .await;
                });
            });
        }
        BluetoothCommand::SetBlocked { path, blocked } => {
            let Some(conn) = system_conn.cloned() else {
                update_snapshot(snapshot, wakeup_write_fd.map(Arc::as_ref), |snap| {
                    snap.bluetooth.last_error = Some("System D-Bus unavailable".to_string());
                    true
                });
                return;
            };
            let snap_bg = Arc::clone(snapshot);
            let wakeup_bg = wakeup_write_fd.cloned();
            let op_state_bg = op_state.clone();
            spawn_bt_worker("tema-bt-op", snapshot, wakeup_write_fd, false, false, move || {
                zbus::block_on(async move {
                    let cmd_error = set_dbus_property(
                        &conn,
                        &path,
                        BLUEZ_DEVICE_IFACE_NAME,
                        "Blocked",
                        &Variant::from(blocked),
                        "Block device",
                    )
                    .await;
                    update_snapshot(&snap_bg, wakeup_bg.as_deref(), |snap| {
                        if snap.bluetooth.last_error != cmd_error {
                            snap.bluetooth.last_error = cmd_error;
                            true
                        } else {
                            false
                        }
                    });
                    refresh_bluetooth(Some(&conn), &snap_bg, wakeup_bg.as_deref(), &op_state_bg)
                        .await;
                });
            });
        }
    }
}

async fn set_dbus_property(
    conn: &Connection,
    path: &str,
    iface: InterfaceName<'static>,
    prop: &str,
    value: &Variant<'_>,
    action: &str,
) -> Option<String> {
    let obj_path = match ObjectPath::try_from(path) {
        Ok(obj_path) => obj_path,
        Err(err) => {
            log::warn!("invalid BlueZ object path {path:?}: {err}");
            return Some(format!("Invalid device path: {err}"));
        }
    };
    match PropertiesProxy::builder(conn)
        .destination(BLUEZ_DEST)
        .path(obj_path)
        .build()
        .await
    {
        Ok(proxy) => {
            if let Err(err) = proxy.set(iface, prop, value).await {
                log::warn!("bluez set {prop} on {path} failed: {err}");
                Some(format_bluez_error_msg(action, &err.to_string()))
            } else {
                None
            }
        }
        Err(err) => {
            log::warn!("bluez properties proxy failed for {path}: {err}");
            Some(format_bluez_error(action, &err))
        }
    }
}

fn set_bt_busy(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    path: &str,
    op: BluetoothBusyOp,
) {
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        let next_busy = Some((path.to_string(), op));
        if snap.bluetooth.busy_device != next_busy || snap.bluetooth.last_error.is_some() {
            snap.bluetooth.busy_device = next_busy;
            snap.bluetooth.last_error = None;
            true
        } else {
            false
        }
    });
}

async fn call_bt_device_method(
    conn: &Connection,
    path: &str,
    method: &str,
    action: &str,
) -> Option<String> {
    match ObjectPath::try_from(path) {
        Ok(dev_path) => {
            if let Err(err) = conn
                .call_method(Some(BLUEZ_DEST), dev_path, Some(BLUEZ_DEVICE_IFACE), method, &())
                .await
            {
                log::warn!("bluez Device1.{method} on {path} failed: {err}");
                Some(format_bluez_error(action, &err))
            } else {
                None
            }
        }
        Err(err) => {
            log::warn!("invalid BlueZ device object path {path:?}: {err}");
            Some(format!("Invalid device path: {err}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props_changed_msg(iface: &str, changed: HashMap<&str, Variant<'_>>) -> zbus::Message {
        zbus::Message::signal(
            "/org/bluez/hci0/dev_11_22_33_44_55_66",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        )
        .build(&(iface, changed, Vec::<&str>::new()))
        .expect("build signal")
    }

    #[test]
    fn should_refresh_bluetooth_filters_rssi_and_accepts_relevant_props() {
        let rssi_only = props_changed_msg(
            BLUEZ_DEVICE_IFACE,
            HashMap::from([("RSSI", Variant::from(-52_i16))]),
        );
        assert!(!should_refresh_bluetooth_for_props_msg(&rssi_only));

        for key in ["Connected", "Paired", "Trusted", "Alias", "Name", "Icon"] {
            let msg =
                props_changed_msg(BLUEZ_DEVICE_IFACE, HashMap::from([(key, Variant::from(true))]));
            assert!(
                should_refresh_bluetooth_for_props_msg(&msg),
                "expected Device1.{key} to trigger refresh"
            );
        }

        let bat_pct = props_changed_msg(
            BLUEZ_BATTERY_IFACE,
            HashMap::from([("Percentage", Variant::from(85_u8))]),
        );
        assert!(should_refresh_bluetooth_for_props_msg(&bat_pct));

        let bat_other =
            props_changed_msg(BLUEZ_BATTERY_IFACE, HashMap::from([("Other", Variant::from(1_u8))]));
        assert!(!should_refresh_bluetooth_for_props_msg(&bat_other));

        let adapter_powered = props_changed_msg(
            BLUEZ_ADAPTER_IFACE,
            HashMap::from([("Powered", Variant::from(true))]),
        );
        assert!(should_refresh_bluetooth_for_props_msg(&adapter_powered));

        let adapter_disc = props_changed_msg(
            BLUEZ_ADAPTER_IFACE,
            HashMap::from([("Discovering", Variant::from(false))]),
        );
        assert!(should_refresh_bluetooth_for_props_msg(&adapter_disc));

        let adapter_other = props_changed_msg(
            BLUEZ_ADAPTER_IFACE,
            HashMap::from([("Alias", Variant::from("hci0"))]),
        );
        assert!(!should_refresh_bluetooth_for_props_msg(&adapter_other));

        let unrelated = props_changed_msg(
            "org.example.Other",
            HashMap::from([("Connected", Variant::from(true))]),
        );
        assert!(!should_refresh_bluetooth_for_props_msg(&unrelated));
    }

    fn props_changed_msg_with_invalidated(
        iface: &str,
        changed: HashMap<&str, Variant<'_>>,
        invalidated: Vec<&str>,
    ) -> zbus::Message {
        zbus::Message::signal(
            "/org/bluez/hci0/dev_11_22_33_44_55_66",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        )
        .build(&(iface, changed, invalidated))
        .expect("build signal")
    }

    #[test]
    fn select_best_adapter_prefers_powered_then_unblocked_then_path() {
        let mk = |path: &str, powered: bool, power_state: BluetoothPowerState| ParsedAdapter {
            path: path.to_string(),
            powered,
            power_state,
            discovering: false,
            discoverable: false,
            pairable: false,
        };

        assert_eq!(select_best_adapter(&[]), None);

        // Unpowered hci0 vs powered hci1 -> hci1 wins.
        let adapters = [
            mk("/org/bluez/hci0", false, BluetoothPowerState::Off),
            mk("/org/bluez/hci1", true, BluetoothPowerState::On),
        ];
        assert_eq!(
            select_best_adapter(&adapters).map(|a| a.path.as_str()),
            Some("/org/bluez/hci1")
        );

        // Blocked hci0 vs unpowered (non-blocked) hci1 -> hci1 wins.
        let adapters = [
            mk("/org/bluez/hci0", false, BluetoothPowerState::Blocked),
            mk("/org/bluez/hci1", false, BluetoothPowerState::Off),
        ];
        assert_eq!(
            select_best_adapter(&adapters).map(|a| a.path.as_str()),
            Some("/org/bluez/hci1")
        );

        // Tie-break on same power & unblocked status -> smaller path wins.
        let adapters = [
            mk("/org/bluez/hci1", true, BluetoothPowerState::On),
            mk("/org/bluez/hci0", true, BluetoothPowerState::On),
        ];
        assert_eq!(
            select_best_adapter(&adapters).map(|a| a.path.as_str()),
            Some("/org/bluez/hci0")
        );
    }

    #[test]
    fn device_belongs_to_adapter_filters_by_prop_or_prefix() {
        assert!(device_belongs_to_adapter(
            "/org/bluez/hci0/dev_11_22",
            Some("/org/bluez/hci0"),
            "/org/bluez/hci0"
        ));
        assert!(!device_belongs_to_adapter(
            "/org/bluez/hci0/dev_11_22",
            Some("/org/bluez/hci1"),
            "/org/bluez/hci0"
        ));
        assert!(device_belongs_to_adapter("/org/bluez/hci1/dev_11_22", None, "/org/bluez/hci1"));
        assert!(!device_belongs_to_adapter("/org/bluez/hci10/dev_11_22", None, "/org/bluez/hci1"));
    }

    #[test]
    fn should_refresh_bluetooth_accepts_new_props_and_invalidated() {
        for key in ["Blocked", "Bonded", "ServicesResolved"] {
            let changed_msg =
                props_changed_msg(BLUEZ_DEVICE_IFACE, HashMap::from([(key, Variant::from(true))]));
            assert!(
                should_refresh_bluetooth_for_props_msg(&changed_msg),
                "expected Device1.{key} changed to trigger refresh"
            );

            let invalidated_msg =
                props_changed_msg_with_invalidated(BLUEZ_DEVICE_IFACE, HashMap::new(), vec![key]);
            assert!(
                should_refresh_bluetooth_for_props_msg(&invalidated_msg),
                "expected Device1.{key} invalidated to trigger refresh"
            );
        }

        for (key, val) in [
            ("PowerState", Variant::from("off-blocked")),
            ("Discoverable", Variant::from(true)),
            ("Pairable", Variant::from(true)),
        ] {
            let changed_msg = props_changed_msg(BLUEZ_ADAPTER_IFACE, HashMap::from([(key, val)]));
            assert!(
                should_refresh_bluetooth_for_props_msg(&changed_msg),
                "expected Adapter1.{key} changed to trigger refresh"
            );

            let invalidated_msg =
                props_changed_msg_with_invalidated(BLUEZ_ADAPTER_IFACE, HashMap::new(), vec![key]);
            assert!(
                should_refresh_bluetooth_for_props_msg(&invalidated_msg),
                "expected Adapter1.{key} invalidated to trigger refresh"
            );
        }

        let bat_invalidated = props_changed_msg_with_invalidated(
            BLUEZ_BATTERY_IFACE,
            HashMap::new(),
            vec!["Percentage"],
        );
        assert!(should_refresh_bluetooth_for_props_msg(&bat_invalidated));
    }

    #[test]
    fn format_bluez_error_maps_known_bluez_errors() {
        use zbus::names::OwnedErrorName;

        let dummy_msg = zbus::Message::method_call("/org/bluez/hci0", "StartDiscovery")
            .build(&())
            .expect("valid dummy message");
        let mk_err = |name: &str, detail: Option<&str>| {
            zbus::Error::MethodError(
                OwnedErrorName::try_from(name).expect("valid error name"),
                detail.map(str::to_string),
                dummy_msg.clone(),
            )
        };

        assert_eq!(
            format_bluez_error(
                "Bluetooth power",
                &mk_err("org.bluez.Error.Failed", Some("Blocked through rfkill"))
            ),
            "Bluetooth is blocked by hardware switch (rfkill)"
        );
        assert_eq!(
            format_bluez_error("Pair", &mk_err("org.bluez.Error.AuthenticationFailed", None)),
            "Authentication failed"
        );
        assert_eq!(
            format_bluez_error("Pair", &mk_err("org.bluez.Error.AuthenticationCanceled", None)),
            "Pair canceled"
        );
        assert_eq!(
            format_bluez_error(
                "Connect",
                &mk_err("org.bluez.Error.Failed", Some("br-connection-page-timeout"))
            ),
            "Device did not respond (out of range or powered off)"
        );
        assert_eq!(
            format_bluez_error("Connect", &mk_err("org.bluez.Error.AlreadyConnected", None)),
            "Device is already connected"
        );
        assert_eq!(
            format_bluez_error("Connect", &mk_err("org.bluez.Error.NotReady", None)),
            "Bluetooth adapter is not ready"
        );
        assert_eq!(
            format_bluez_error("Connect", &mk_err("org.freedesktop.DBus.Error.NoReply", None)),
            "Connect timed out"
        );
        let generic = format_bluez_error(
            "Connect",
            &mk_err("org.bluez.Error.Failed", Some("Input/output error")),
        );
        assert!(generic.starts_with("Connect failed: "), "unexpected generic message: {generic}");
    }

    #[test]
    fn resolve_device_adapter_path_extracts_parent_adapter() {
        assert_eq!(
            resolve_device_adapter_path("/org/bluez/hci1/dev_AA_BB", Some("/org/bluez/hci0")),
            Some("/org/bluez/hci1")
        );
        assert_eq!(
            resolve_device_adapter_path("/org/bluez/hci0", Some("/org/bluez/hci0")),
            Some("/org/bluez/hci0")
        );
        assert_eq!(
            resolve_device_adapter_path("not/a/bluez/path", Some("/org/bluez/hci0")),
            Some("/org/bluez/hci0")
        );
        assert_eq!(resolve_device_adapter_path("not/a/bluez/path", None), None);
    }

    #[test]
    fn dispatch_clear_error_and_stop_discovery_without_ownership_are_sync_noops() {
        use super::super::create_wakeup_pipe;

        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let write_arc = Arc::new(write_fd);
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        snapshot.lock().unwrap().bluetooth.last_error = Some("Old error".to_string());
        snapshot.lock().unwrap().bluetooth.discovering = true;
        let replies = PendingPairingReplies::new();
        let op_state = BluetoothOpState::default();

        // ClearError clears last_error and wakes UI pipe.
        dispatch_bluetooth_command(
            None,
            None,
            &snapshot,
            Some(&write_arc),
            &replies,
            &op_state,
            BluetoothCommand::ClearError,
        );
        assert_eq!(snapshot.lock().unwrap().bluetooth.last_error, None);
        let mut buf = [0u8; 8];
        let rc = unsafe {
            libc::read(
                std::os::fd::AsRawFd::as_raw_fd(&read_fd),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        assert!(rc > 0, "expected ClearError to wake UI pipe");

        // StopDiscovery without ownership is a sync no-op (no error, no wakeup).
        dispatch_bluetooth_command(
            None,
            None,
            &snapshot,
            Some(&write_arc),
            &replies,
            &op_state,
            BluetoothCommand::StopDiscovery,
        );
        assert_eq!(snapshot.lock().unwrap().bluetooth.last_error, None);
        assert!(!op_state.discovery_owned.load(Ordering::Relaxed));
        let rc2 = unsafe {
            libc::read(
                std::os::fd::AsRawFd::as_raw_fd(&read_fd),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        assert_eq!(rc2, -1);
    }

    #[test]
    fn cancel_op_clears_busy_and_invalidates_op_seq() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let replies = PendingPairingReplies::new();
        let op_state = BluetoothOpState::default();
        let dev_path = "/org/bluez/hci0/dev_11_22".to_string();

        op_state.op_seq.store(5, Ordering::Release);
        snapshot.lock().unwrap().bluetooth.busy_device =
            Some((dev_path.clone(), BluetoothBusyOp::Pairing));
        let (req_id, _tx, rx) = replies.insert();
        snapshot.lock().unwrap().bluetooth.pending_pairing = Some(BluetoothPairingPrompt {
            request_id: req_id,
            device_path: dev_path.clone(),
            device_name: "Keyboard".to_string(),
            kind: BluetoothPairingKind::ConfirmPasskey(123456),
        });

        // Canceling a different device does nothing.
        dispatch_bluetooth_command(
            None,
            None,
            &snapshot,
            None,
            &replies,
            &op_state,
            BluetoothCommand::CancelOp("/org/bluez/hci0/dev_99_88".to_string()),
        );
        assert_eq!(op_state.op_seq.load(Ordering::Acquire), 5);
        assert!(snapshot.lock().unwrap().bluetooth.busy_device.is_some());
        assert!(rx.try_recv().is_err());

        // Canceling the matching device invalidates op_seq, clears busy_device, and cancels pairing.
        dispatch_bluetooth_command(
            None,
            None,
            &snapshot,
            None,
            &replies,
            &op_state,
            BluetoothCommand::CancelOp(dev_path),
        );
        assert_eq!(op_state.op_seq.load(Ordering::Acquire), 6);
        assert_eq!(snapshot.lock().unwrap().bluetooth.busy_device, None);
        assert_eq!(snapshot.lock().unwrap().bluetooth.pending_pairing, None);
        assert!(matches!(rx.try_recv(), Ok(PairingReply::Canceled)));
    }

    #[test]
    fn is_critical_bt_props_msg_identifies_power_and_connection_changes() {
        for (iface, key, val) in [
            (BLUEZ_DEVICE_IFACE, "Connected", Variant::from(true)),
            (BLUEZ_DEVICE_IFACE, "Paired", Variant::from(true)),
            (BLUEZ_ADAPTER_IFACE, "Powered", Variant::from(true)),
            (BLUEZ_ADAPTER_IFACE, "PowerState", Variant::from("on")),
            (BLUEZ_ADAPTER_IFACE, "Discovering", Variant::from(true)),
        ] {
            let changed_msg = props_changed_msg(iface, HashMap::from([(key, val)]));
            assert!(
                is_critical_bt_props_msg(&changed_msg),
                "expected {iface}.{key} changed to be critical"
            );

            let invalidated_msg =
                props_changed_msg_with_invalidated(iface, HashMap::new(), vec![key]);
            assert!(
                is_critical_bt_props_msg(&invalidated_msg),
                "expected {iface}.{key} invalidated to be critical"
            );
        }

        for (iface, key, val) in [
            (BLUEZ_DEVICE_IFACE, "Alias", Variant::from("Headphones")),
            (BLUEZ_DEVICE_IFACE, "Name", Variant::from("Headphones")),
            (BLUEZ_DEVICE_IFACE, "Icon", Variant::from("audio-headphones")),
            (BLUEZ_BATTERY_IFACE, "Percentage", Variant::from(80_u8)),
        ] {
            let msg = props_changed_msg(iface, HashMap::from([(key, val)]));
            assert!(!is_critical_bt_props_msg(&msg), "expected {iface}.{key} not to be critical");
        }
    }

    #[test]
    fn is_gaming_battery_bt_props_msg_matches_battery_and_connected() {
        let bat_msg = props_changed_msg(
            BLUEZ_BATTERY_IFACE,
            HashMap::from([("Percentage", Variant::from(75_u8))]),
        );
        assert!(is_gaming_battery_bt_props_msg(&bat_msg));

        let bat_inv = props_changed_msg_with_invalidated(
            BLUEZ_BATTERY_IFACE,
            HashMap::new(),
            vec!["Percentage"],
        );
        assert!(is_gaming_battery_bt_props_msg(&bat_inv));

        let conn_msg = props_changed_msg(
            BLUEZ_DEVICE_IFACE,
            HashMap::from([("Connected", Variant::from(true))]),
        );
        assert!(is_gaming_battery_bt_props_msg(&conn_msg));

        let conn_inv = props_changed_msg_with_invalidated(
            BLUEZ_DEVICE_IFACE,
            HashMap::new(),
            vec!["Connected"],
        );
        assert!(is_gaming_battery_bt_props_msg(&conn_inv));

        let alias_msg = props_changed_msg(
            BLUEZ_DEVICE_IFACE,
            HashMap::from([("Alias", Variant::from("Mouse"))]),
        );
        assert!(!is_gaming_battery_bt_props_msg(&alias_msg));

        let disc_msg = props_changed_msg(
            BLUEZ_ADAPTER_IFACE,
            HashMap::from([("Discovering", Variant::from(true))]),
        );
        assert!(!is_gaming_battery_bt_props_msg(&disc_msg));
    }

    #[test]
    fn bluez_agent_display_passkey_updates_in_place_and_display_pin_code_sets_prompt() {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let replies = PendingPairingReplies::new();
        let agent = BluezAgent {
            snapshot: Arc::clone(&snapshot),
            wakeup_write_fd: None,
            replies,
        };
        let dev = ObjectPath::try_from("/org/bluez/hci0/dev_AA_BB").unwrap();

        agent.display_passkey(dev.as_ref(), 42, 0);
        let first = snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .clone()
            .expect("first display_passkey should set pending_pairing");
        assert_eq!(first.kind, BluetoothPairingKind::DisplayPasskey { passkey: 42, entered: 0 });

        // Keystroke update for same (device, passkey) preserves request_id.
        agent.display_passkey(dev.as_ref(), 42, 3);
        let updated = snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .clone()
            .expect("updated display_passkey should keep pending_pairing");
        assert_eq!(updated.request_id, first.request_id);
        assert_eq!(updated.kind, BluetoothPairingKind::DisplayPasskey { passkey: 42, entered: 3 });

        // Different passkey allocates a new request_id.
        agent.display_passkey(dev.as_ref(), 99, 0);
        let replaced = snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .clone()
            .expect("different passkey should replace pending_pairing");
        assert_ne!(replaced.request_id, first.request_id);
        assert_eq!(replaced.kind, BluetoothPairingKind::DisplayPasskey { passkey: 99, entered: 0 });

        // DisplayPinCode replaces pending_pairing with a new request_id.
        agent.display_pin_code(dev.as_ref(), "1234");
        let pin_prompt = snapshot
            .lock()
            .unwrap()
            .bluetooth
            .pending_pairing
            .clone()
            .expect("display_pin_code should set pending_pairing");
        assert_ne!(pin_prompt.request_id, replaced.request_id);
        assert_eq!(pin_prompt.kind, BluetoothPairingKind::DisplayPinCode("1234".to_string()));
    }

    #[test]
    fn format_bluez_error_covers_upstream_bluez_errors() {
        assert_eq!(
            format_bluez_error_msg("Connect", "org.bluez.Error.Failed: Page Timeout"),
            "Device did not respond (out of range or powered off)"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "br-connection-key-missing"),
            "Pairing key missing — remove and re-pair the device"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "org.bluez.Error.BREDR.ProfileUnavailable"),
            "No compatible Bluetooth audio/profile service available"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "br-connection-profile-unavailable"),
            "No compatible Bluetooth audio/profile service available"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "No more profiles available"),
            "No compatible Bluetooth audio/profile service available"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "br-connection-already-connected"),
            "Device is already connected"
        );
        assert_eq!(
            format_bluez_error_msg("Pair", "org.bluez.Error.AlreadyExists"),
            "Device is already paired"
        );
        assert_eq!(format_bluez_error_msg("Pair", "Already Paired"), "Device is already paired");
        assert_eq!(
            format_bluez_error_msg("Connect", "le-connection-refused"),
            "Connection refused by device"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "org.bluez.Error.Busy"),
            "Bluetooth adapter or device is busy"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "br-connection-busy"),
            "Bluetooth adapter or device is busy"
        );
        assert_eq!(
            format_bluez_error_msg("Connect", "br-connection-adapter-not-powered"),
            "Bluetooth adapter is not ready"
        );
        assert_eq!(
            format_bluez_error_msg("Pair", "org.bluez.Error.AuthenticationTimeout"),
            "Pair timed out"
        );
    }

    #[test]
    fn validate_bluez_pin_code_enforces_1_to_16_bytes() {
        assert!(matches!(
            validate_bluez_pin_code(None),
            Err(BluezAgentError::Rejected(msg)) if msg == "PIN cannot be empty"
        ));
        assert!(matches!(
            validate_bluez_pin_code(Some("   \t\n ")),
            Err(BluezAgentError::Rejected(msg)) if msg == "PIN cannot be empty"
        ));
        assert_eq!(validate_bluez_pin_code(Some("  1234  ")).unwrap(), "1234");
        assert_eq!(validate_bluez_pin_code(Some("1234567890123456")).unwrap(), "1234567890123456");
        assert!(matches!(
            validate_bluez_pin_code(Some("12345678901234567")),
            Err(BluezAgentError::Rejected(msg)) if msg == "PIN must be at most 16 characters"
        ));
        // 17 bytes via multi-byte UTF-8 even though char count is < 16.
        assert!(matches!(
            validate_bluez_pin_code(Some("ééééééééa")),
            Err(BluezAgentError::Rejected(msg)) if msg == "PIN must be at most 16 characters"
        ));
    }
}
