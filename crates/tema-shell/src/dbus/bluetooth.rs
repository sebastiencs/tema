use std::{
    cmp::Reverse,
    collections::HashMap,
    os::fd::OwnedFd,
    sync::{
        atomic::{AtomicU64, Ordering},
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
        let trimmed = pin.as_deref().map(str::trim).unwrap_or("");
        if trimmed.is_empty() {
            return Err(BluezAgentError::Rejected("PIN cannot be empty".to_string()));
        }
        Ok(trimmed.to_string())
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

    fn display_passkey(&self, device: ObjectPath<'_>, passkey: u32, _entered: u16) {
        self.replies
            .cancel_all(&self.snapshot, self.wakeup_write_fd.as_deref());
        let request_id = self.replies.next_id();
        let device_path = device.as_str().to_string();
        let device_name = resolve_device_name(&self.snapshot, &device_path);
        let prompt = BluetoothPairingPrompt {
            request_id,
            device_path,
            device_name,
            kind: BluetoothPairingKind::DisplayPasskey(passkey),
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
        _uuid: &str,
    ) -> Result<(), BluezAgentError> {
        self.prompt_user(device, BluetoothPairingKind::Authorize)
            .await
            .map(|_| ())
    }
}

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

pub(super) fn should_refresh_bluetooth_for_props_msg(msg: &zbus::Message) -> bool {
    let Ok((iface, changed, invalidated)) =
        msg.body()
            .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
    else {
        return false;
    };
    let has_any = |keys: &[&str]| {
        keys.iter()
            .any(|key| changed.contains_key(*key) || invalidated.iter().any(|k| k == *key))
    };
    if iface == BLUEZ_DEVICE_IFACE {
        return has_any(&[
            "Connected",
            "Paired",
            "Bonded",
            "Trusted",
            "Blocked",
            "ServicesResolved",
            "Alias",
            "Name",
            "Icon",
        ]);
    }
    if iface == BLUEZ_BATTERY_IFACE {
        return has_any(&["Percentage"]);
    }
    if iface == BLUEZ_ADAPTER_IFACE {
        return has_any(&["Powered", "PowerState", "Discovering", "Discoverable", "Pairable"]);
    }
    false
}

pub(super) async fn refresh_bluetooth(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    let mut next = match system_conn {
        Some(conn) => fetch_bluetooth_state(conn).await,
        None => BluetoothState::default(),
    };
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        next.power_busy = snap.bluetooth.power_busy;
        next.discovery_owned =
            snap.bluetooth.discovery_owned && next.available && next.powered && next.discovering;
        next.last_error = if !next.powered { None } else { snap.bluetooth.last_error.clone() };
        next.pending_pairing = if !next.available || !next.powered {
            None
        } else {
            match &snap.bluetooth.pending_pairing {
                Some(p)
                    if matches!(p.kind, BluetoothPairingKind::DisplayPasskey(_))
                        && next
                            .devices
                            .iter()
                            .any(|d| d.object_path == p.device_path && d.paired) =>
                {
                    None
                }
                other => other.clone(),
            }
        };
        next.busy_device = if next.available && next.powered {
            snap.bluetooth.busy_device.as_ref().and_then(|(path, op)| {
                let dev = next.devices.iter().find(|d| &d.object_path == path)?;
                let done = match op {
                    BluetoothBusyOp::Connecting => dev.connected,
                    BluetoothBusyOp::Pairing => dev.paired,
                    BluetoothBusyOp::Disconnecting => !dev.connected,
                    BluetoothBusyOp::Removing => false,
                };
                (!done).then(|| (path.clone(), *op))
            })
        } else {
            None
        };
        if snap.bluetooth != next {
            snap.bluetooth = next;
            true
        } else {
            false
        }
    });
}

pub(super) async fn handle_bluetooth_command(
    system_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    replies: &PendingPairingReplies,
    cmd: BluetoothCommand,
) {
    let mut cmd_error: Option<String> = None;

    match cmd {
        BluetoothCommand::RespondPairing { request_id, accepted, pin } => {
            replies.respond(request_id, accepted, pin, snapshot, wakeup_write_fd);
            return;
        }
        BluetoothCommand::ClearError => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.bluetooth.last_error.is_some() {
                    snap.bluetooth.last_error = None;
                    true
                } else {
                    false
                }
            });
            return;
        }
        BluetoothCommand::StopDiscovery
        | BluetoothCommand::SetDiscoverable(_)
        | BluetoothCommand::CancelOp(_)
        | BluetoothCommand::SetBlocked { .. } => {
            return;
        }
        BluetoothCommand::Refresh => {}
        BluetoothCommand::SetPowered(powered) => {
            let adapter_path = snapshot
                .lock()
                .map(|s| s.bluetooth.adapter_path.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().bluetooth.adapter_path.clone());
            if let (Some(conn), Some(path)) = (system_conn, adapter_path.as_deref()) {
                match PropertiesProxy::builder(conn)
                    .destination(BLUEZ_DEST)
                    .path(path)
                    .build()
                    .await
                {
                    Ok(proxy) => {
                        if let Err(err) = proxy
                            .set(BLUEZ_ADAPTER_IFACE_NAME, "Powered", &Variant::from(powered))
                            .await
                        {
                            log::warn!("bluez set Powered={powered} on {path} failed: {err}");
                            cmd_error = Some(format!("Failed to set Bluetooth power: {err}"));
                        }
                    }
                    Err(err) => {
                        log::warn!("bluez properties proxy failed for {path}: {err}");
                        cmd_error = Some(format!("Failed to set Bluetooth power: {err}"));
                    }
                }
            } else {
                cmd_error = Some("Bluetooth adapter unavailable".to_string());
            }
        }
        BluetoothCommand::ToggleDiscovery => {
            let (adapter_path, discovering) = snapshot
                .lock()
                .map(|s| (s.bluetooth.adapter_path.clone(), s.bluetooth.discovering))
                .unwrap_or_else(|poisoned| {
                    let guard = poisoned.into_inner();
                    (guard.bluetooth.adapter_path.clone(), guard.bluetooth.discovering)
                });
            if let (Some(conn), Some(path)) = (system_conn, adapter_path.as_deref()) {
                let method = if discovering { "StopDiscovery" } else { "StartDiscovery" };
                if let Err(err) = conn
                    .call_method(Some(BLUEZ_DEST), path, Some(BLUEZ_ADAPTER_IFACE), method, &())
                    .await
                {
                    log::warn!("bluez Adapter1.{method} on {path} failed: {err}");
                    cmd_error = Some(format!("{method} failed: {err}"));
                }
            } else {
                cmd_error = Some("Bluetooth adapter unavailable".to_string());
            }
        }
        BluetoothCommand::Connect(path) => {
            set_bt_busy(snapshot, wakeup_write_fd, &path, BluetoothBusyOp::Connecting);
            cmd_error = call_bt_device_method(system_conn, &path, "Connect").await;
        }
        BluetoothCommand::Disconnect(path) => {
            set_bt_busy(snapshot, wakeup_write_fd, &path, BluetoothBusyOp::Disconnecting);
            cmd_error = call_bt_device_method(system_conn, &path, "Disconnect").await;
        }
        BluetoothCommand::Pair(path) => {
            set_bt_busy(snapshot, wakeup_write_fd, &path, BluetoothBusyOp::Pairing);
            cmd_error = call_bt_device_method(system_conn, &path, "Pair").await;
        }
        BluetoothCommand::SetTrusted { path, trusted } => {
            if let Some(conn) = system_conn {
                match ObjectPath::try_from(path.as_str()) {
                    Ok(dev_path) => {
                        match PropertiesProxy::builder(conn)
                            .destination(BLUEZ_DEST)
                            .path(dev_path)
                            .build()
                            .await
                        {
                            Ok(proxy) => {
                                if let Err(err) = proxy
                                    .set(
                                        BLUEZ_DEVICE_IFACE_NAME,
                                        "Trusted",
                                        &Variant::from(trusted),
                                    )
                                    .await
                                {
                                    log::warn!(
                                        "bluez set Trusted={trusted} on {path} failed: {err}"
                                    );
                                    cmd_error =
                                        Some(format!("Failed to update trusted state: {err}"));
                                }
                            }
                            Err(err) => {
                                log::warn!("bluez properties proxy failed for {path}: {err}");
                                cmd_error = Some(format!("Failed to update trusted state: {err}"));
                            }
                        }
                    }
                    Err(err) => {
                        log::warn!("invalid BlueZ device object path {path:?}: {err}");
                        cmd_error = Some(format!("Invalid device path: {err}"));
                    }
                }
            } else {
                cmd_error = Some("System D-Bus unavailable".to_string());
            }
        }
        BluetoothCommand::Remove(path) => {
            let adapter_path = snapshot
                .lock()
                .map(|s| s.bluetooth.adapter_path.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().bluetooth.adapter_path.clone());
            if let (Some(conn), Some(adapter)) = (system_conn, adapter_path.as_deref()) {
                match ObjectPath::try_from(path.as_str()) {
                    Ok(dev_path) => {
                        if let Err(err) = conn
                            .call_method(
                                Some(BLUEZ_DEST),
                                adapter,
                                Some(BLUEZ_ADAPTER_IFACE),
                                "RemoveDevice",
                                &(&dev_path,),
                            )
                            .await
                        {
                            log::warn!(
                                "bluez Adapter1.RemoveDevice for {path} on {adapter} failed: {err}"
                            );
                            cmd_error = Some(format!("Failed to remove device: {err}"));
                        }
                    }
                    Err(err) => {
                        log::warn!("invalid BlueZ device object path {path:?}: {err}");
                        cmd_error = Some(format!("Invalid device path: {err}"));
                    }
                }
            } else {
                cmd_error = Some("Bluetooth adapter unavailable".to_string());
            }
        }
    }

    let mut next = match system_conn {
        Some(conn) => fetch_bluetooth_state(conn).await,
        None => BluetoothState::default(),
    };
    next.last_error = cmd_error;
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        next.pending_pairing = snap.bluetooth.pending_pairing.clone();
        if snap.bluetooth != next {
            snap.bluetooth = next;
            true
        } else {
            false
        }
    });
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
    system_conn: Option<&Connection>,
    path: &str,
    method: &str,
) -> Option<String> {
    let Some(conn) = system_conn else {
        return Some("System D-Bus unavailable".to_string());
    };
    match ObjectPath::try_from(path) {
        Ok(dev_path) => {
            if let Err(err) = conn
                .call_method(Some(BLUEZ_DEST), dev_path, Some(BLUEZ_DEVICE_IFACE), method, &())
                .await
            {
                log::warn!("bluez Device1.{method} on {path} failed: {err}");
                Some(format!("{method} failed: {err}"))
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
}
