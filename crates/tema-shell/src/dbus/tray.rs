use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    path::Path,
    sync::{Arc, Mutex},
};

use zbus::{
    fdo::{PropertiesProxy, RequestNameFlags},
    names::InterfaceName,
    object_server::SignalEmitter,
    Connection, OwnedVariant, Variant,
};

use {
    super::{extract_str, unwrap_variant, update_snapshot, DbusSnapshot},
    crate::{
        icons,
        tray::{parse_dbusmenu_node, parse_sni_service, OpenTrayMenu, TrayCommand, TrayItem},
    },
};

const SNW_BUS_NAME: &str = "org.kde.StatusNotifierWatcher";
const SNW_PATH: &str = "/StatusNotifierWatcher";
const SNI_IFACE: &str = "org.kde.StatusNotifierItem";
const SNI_IFACE_NAME: InterfaceName<'static> = InterfaceName::from_static_str_unchecked(SNI_IFACE);
const DBUSMENU_IFACE: &str = "com.canonical.dbusmenu";

struct StatusNotifierWatcher {
    snapshot: Arc<Mutex<DbusSnapshot>>,
    reg_tx: async_channel::Sender<(String, String)>,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl StatusNotifierWatcher {
    async fn register_status_notifier_item(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        service: String,
    ) {
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        let _ = self.reg_tx.try_send((sender, service));
    }

    async fn register_status_notifier_host(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        _service: String,
    ) {
        let _ = Self::status_notifier_host_registered(&emitter).await;
    }

    #[zbus(property)]
    async fn registered_status_notifier_items(&self) -> Vec<String> {
        self.snapshot
            .lock()
            .map(|s| s.tray.items.iter().map(|i| i.service.clone()).collect())
            .unwrap_or_default()
    }

    #[zbus(property)]
    async fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    async fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

pub(super) async fn setup_status_notifier_watcher(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
) -> async_channel::Receiver<(String, String)> {
    let (reg_tx, reg_rx) = async_channel::unbounded();
    let watcher = StatusNotifierWatcher { snapshot: Arc::clone(snapshot), reg_tx };

    match conn.object_server().at(SNW_PATH, watcher).await {
        Ok(None) => {}
        Ok(Some(_)) => {
            log::warn!("object already exported at {SNW_PATH}");
        }
        Err(err) => {
            log::warn!("failed to export {SNW_PATH}: {err}");
            return reg_rx;
        }
    }

    if let Err(err) = conn
        .request_name_with_flags(
            SNW_BUS_NAME,
            RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::DO_NOT_QUEUE,
        )
        .await
    {
        log::warn!("failed to acquire {SNW_BUS_NAME}: {err}");
    }

    reg_rx
}

pub(super) fn pick_best_icon_pixmap(
    entries: &[(i32, i32, Vec<u8>)],
) -> Option<(u32, u32, Vec<u8>)> {
    let mut candidates: Vec<&(i32, i32, Vec<u8>)> = entries
        .iter()
        .filter(|(w, h, _)| *w > 0 && *h > 0)
        .collect();
    candidates.sort_by_key(|(w, h, _)| {
        let size = (*w).max(*h) as u32;
        (size.abs_diff(24), std::cmp::Reverse(size))
    });
    for (w, h, bytes) in candidates {
        if let Some(decoded) = icons::decode_argb32_pixmap(*w, *h, bytes) {
            return Some((decoded.width, decoded.height, decoded.rgba));
        }
    }
    None
}

async fn fetch_sni_item(conn: &Connection, bus_name: &str, object_path: &str) -> Option<TrayItem> {
    let proxy = match PropertiesProxy::builder(conn)
        .destination(bus_name)
        .path(object_path)
        .build()
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::debug!("sni properties proxy failed for {bus_name}{object_path}: {err}");
            return None;
        }
    };

    let props = match proxy.get_all(SNI_IFACE_NAME).await {
        Ok(p) => p,
        Err(err) => {
            log::debug!("sni get_all failed for {bus_name}{object_path}: {err}");
            return None;
        }
    };

    let id = props
        .get("Id")
        .and_then(|v| extract_str(v))
        .unwrap_or_default();
    let title = props
        .get("Title")
        .and_then(|v| extract_str(v))
        .unwrap_or_default();
    let icon_name = props
        .get("IconName")
        .and_then(|v| extract_str(v))
        .unwrap_or_default();
    let icon_theme_path = props
        .get("IconThemePath")
        .and_then(|v| extract_str(v))
        .filter(|s| !s.is_empty());
    let menu_path = props
        .get("Menu")
        .and_then(|v| extract_str(v))
        .filter(|s| !s.is_empty());
    let passive = props
        .get("Status")
        .and_then(|v| extract_str(v))
        .is_some_and(|s| s.eq_ignore_ascii_case("passive"));

    let pixmap_entries: Vec<(i32, i32, Vec<u8>)> = props
        .get("IconPixmap")
        .and_then(|v| unwrap_variant(v).try_to_owned().ok())
        .and_then(|ov| Vec::<(i32, i32, Vec<u8>)>::try_from(ov).ok())
        .unwrap_or_default();

    let icon_pixmap = pick_best_icon_pixmap(&pixmap_entries).or_else(|| {
        if icon_name.is_empty() {
            None
        } else {
            icons::load_icon(&icon_name, 24, icon_theme_path.as_deref().map(Path::new))
                .map(|d| (d.width, d.height, d.rgba))
        }
    });

    Some(TrayItem {
        service: format!("{bus_name}{object_path}"),
        bus_name: bus_name.to_string(),
        object_path: object_path.to_string(),
        id,
        title,
        icon_name,
        icon_theme_path,
        icon_pixmap,
        menu_path,
        passive,
    })
}

pub(super) async fn handle_sni_registration(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    owner_senders: &mut HashMap<(String, String), String>,
    sender: String,
    service: String,
) {
    let (bus_name, object_path) = parse_sni_service(&service, &sender);
    if bus_name.is_empty() {
        return;
    }

    let Some(item) = fetch_sni_item(conn, &bus_name, &object_path).await else {
        return;
    };

    if !sender.is_empty() {
        owner_senders.insert((bus_name.clone(), object_path.clone()), sender);
    }

    let service_id = item.service.clone();
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if let Some(existing) = snap
            .tray
            .items
            .iter_mut()
            .find(|i| i.bus_name == bus_name && i.object_path == object_path)
        {
            if *existing != item {
                *existing = item;
                true
            } else {
                false
            }
        } else {
            snap.tray.items.push(item);
            true
        }
    });

    if let Ok(iface) = conn
        .object_server()
        .interface::<_, StatusNotifierWatcher>(SNW_PATH)
        .await
    {
        let _ = StatusNotifierWatcher::status_notifier_item_registered(
            iface.signal_emitter(),
            &service_id,
        )
        .await;
    }
}

pub(super) async fn remove_vanished_tray_items(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    owner_senders: &mut HashMap<(String, String), String>,
    vanished_name: &str,
) {
    let mut removed_services = Vec::new();
    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        let mut changed = false;
        snap.tray.items.retain(|item| {
            let matches_bus = item.bus_name == vanished_name;
            let matches_sender = owner_senders
                .get(&(item.bus_name.clone(), item.object_path.clone()))
                .is_some_and(|s| s == vanished_name);
            if matches_bus || matches_sender {
                removed_services.push(item.service.clone());
                changed = true;
                false
            } else {
                true
            }
        });
        if snap
            .tray
            .open_menu
            .as_ref()
            .is_some_and(|m| m.bus_name == vanished_name)
        {
            snap.tray.open_menu = None;
            changed = true;
        }
        changed
    });

    owner_senders.retain(|(bus, _), sender| bus != vanished_name && sender != vanished_name);

    if !removed_services.is_empty() {
        if let Ok(iface) = conn
            .object_server()
            .interface::<_, StatusNotifierWatcher>(SNW_PATH)
            .await
        {
            for service_id in &removed_services {
                let _ = StatusNotifierWatcher::status_notifier_item_unregistered(
                    iface.signal_emitter(),
                    service_id,
                )
                .await;
            }
        }
    }
}

pub(super) async fn handle_tray_command(
    session_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: TrayCommand,
) {
    match cmd {
        TrayCommand::CloseMenu => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| snap.tray.open_menu.take().is_some());
        }
        TrayCommand::Activate { bus_name, object_path, x, y } => {
            let Some(conn) = session_conn else {
                return;
            };
            if let Err(err) = conn
                .call_method(
                    Some(bus_name.as_str()),
                    object_path.as_str(),
                    Some(SNI_IFACE),
                    "Activate",
                    &(x, y),
                )
                .await
            {
                log::debug!("sni Activate on {bus_name}{object_path} failed: {err}");
            }
        }
        TrayCommand::OpenMenu { bus_name, menu_path } => {
            let Some(conn) = session_conn else {
                return;
            };
            if let Err(err) = conn
                .call_method(
                    Some(bus_name.as_str()),
                    menu_path.as_str(),
                    Some(DBUSMENU_IFACE),
                    "AboutToShow",
                    &(0i32,),
                )
                .await
            {
                log::debug!("dbusmenu AboutToShow on {bus_name}{menu_path} failed: {err}");
            }

            let reply = match conn
                .call_method(
                    Some(bus_name.as_str()),
                    menu_path.as_str(),
                    Some(DBUSMENU_IFACE),
                    "GetLayout",
                    &(0i32, -1i32, Vec::<&str>::new()),
                )
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    log::debug!("dbusmenu GetLayout on {bus_name}{menu_path} failed: {err}");
                    return;
                }
            };

            let (revision, (root_id, root_props, root_children)): (
                u32,
                (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>),
            ) = match reply.body().deserialize() {
                Ok(parsed) => parsed,
                Err(err) => {
                    log::debug!("dbusmenu GetLayout deserialize failed: {err}");
                    return;
                }
            };

            let root = parse_dbusmenu_node(root_id, &root_props, &root_children);
            let menu = OpenTrayMenu { bus_name, menu_path, revision, items: root.children };
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.tray.open_menu.as_ref() != Some(&menu) {
                    snap.tray.open_menu = Some(menu);
                    true
                } else {
                    false
                }
            });
        }
        TrayCommand::ClickMenuItem { bus_name, menu_path, id } => {
            if let Some(conn) = session_conn {
                if let Err(err) = conn
                    .call_method(
                        Some(bus_name.as_str()),
                        menu_path.as_str(),
                        Some(DBUSMENU_IFACE),
                        "Event",
                        &(id, "clicked", Variant::from(""), 0u32),
                    )
                    .await
                {
                    log::debug!("dbusmenu Event on {bus_name}{menu_path} id={id} failed: {err}");
                }
            }
            update_snapshot(snapshot, wakeup_write_fd, |snap| snap.tray.open_menu.take().is_some());
        }
    }
}
