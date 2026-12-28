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
    Connection, MatchRule, OwnedVariant, Variant,
};

use {
    super::{extract_str, unwrap_variant, update_snapshot, DbusSnapshot},
    crate::{
        icons,
        tray::{
            parse_dbusmenu_node, parse_sni_service, MenuItem, OpenTrayMenu, TrayCommand, TrayItem,
        },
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

fn extract_tooltip_title(props: &HashMap<String, OwnedVariant>) -> Option<String> {
    let Variant::Structure(structure) = unwrap_variant(props.get("ToolTip")?) else {
        return None;
    };
    structure
        .fields()
        .get(2)
        .and_then(|f| extract_str(f))
        .filter(|s| !s.is_empty())
}

fn extract_icon_pixmap_entries(
    props: &HashMap<String, OwnedVariant>,
    key: &str,
) -> Vec<(i32, i32, Vec<u8>)> {
    props
        .get(key)
        .and_then(|v| unwrap_variant(v).try_to_owned().ok())
        .and_then(|ov| Vec::<(i32, i32, Vec<u8>)>::try_from(ov).ok())
        .unwrap_or_default()
}

fn parse_sni_item_from_props(
    bus_name: &str,
    object_path: &str,
    props: &HashMap<String, OwnedVariant>,
) -> TrayItem {
    let id = props
        .get("Id")
        .and_then(|v| extract_str(v))
        .unwrap_or_default();
    let title_prop = props
        .get("Title")
        .and_then(|v| extract_str(v))
        .unwrap_or_default();
    let title = extract_tooltip_title(props).unwrap_or(title_prop);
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
    let status = props.get("Status").and_then(|v| extract_str(v));
    let passive = status
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("passive"));
    let needs_attention = status
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("needsattention"));

    let resolve_icon = |pixmap_key: &str, name_key: &str| {
        pick_best_icon_pixmap(&extract_icon_pixmap_entries(props, pixmap_key)).or_else(|| {
            let name = props
                .get(name_key)
                .and_then(|v| extract_str(v))
                .unwrap_or_default();
            if name.is_empty() {
                None
            } else {
                icons::load_icon(&name, 24, icon_theme_path.as_deref().map(Path::new))
                    .map(|d| (d.width, d.height, d.rgba))
            }
        })
    };

    let icon_pixmap = if needs_attention {
        resolve_icon("AttentionIconPixmap", "AttentionIconName")
            .or_else(|| resolve_icon("IconPixmap", "IconName"))
    } else {
        resolve_icon("IconPixmap", "IconName")
    };

    TrayItem {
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
    }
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

    Some(parse_sni_item_from_props(bus_name, object_path, &props))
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

pub(super) async fn setup_sni_signal_stream(conn: &Connection) -> Option<zbus::MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(SNI_IFACE)
        .build()
        .ok()?;
    zbus::MessageStream::for_match_rule(rule, conn, None)
        .await
        .ok()
}

pub(super) async fn setup_dbusmenu_signal_stream(conn: &Connection) -> Option<zbus::MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(DBUSMENU_IFACE)
        .build()
        .ok()?;
    zbus::MessageStream::for_match_rule(rule, conn, None)
        .await
        .ok()
}

pub(super) fn is_relevant_sni_signal(member: &str) -> bool {
    matches!(
        member,
        "NewIcon"
            | "NewAttentionIcon"
            | "NewOverlayIcon"
            | "NewStatus"
            | "NewTitle"
            | "NewToolTip"
            | "NewMenu"
    )
}

pub(super) fn is_relevant_dbusmenu_signal(member: &str) -> bool {
    matches!(member, "LayoutUpdated" | "ItemsPropertiesUpdated")
}

fn resolve_registered_sni_target(
    items: &[TrayItem],
    owner_senders: &HashMap<(String, String), String>,
    sender: &str,
    object_path: &str,
) -> Option<(String, String)> {
    items
        .iter()
        .find(|item| {
            item.object_path == object_path
                && (item.bus_name == sender
                    || owner_senders
                        .get(&(item.bus_name.clone(), item.object_path.clone()))
                        .is_some_and(|s| s == sender))
        })
        .map(|item| (item.bus_name.clone(), item.object_path.clone()))
}

pub(super) async fn refresh_sni_item_from_signal(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    owner_senders: &HashMap<(String, String), String>,
    sender: &str,
    object_path: &str,
) {
    let target = {
        let guard = snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        resolve_registered_sni_target(&guard.tray.items, owner_senders, sender, object_path)
    };
    let Some((bus_name, obj_path)) = target else {
        return;
    };

    let Some(item) = fetch_sni_item(conn, &bus_name, &obj_path).await else {
        return;
    };

    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if let Some(existing) = snap
            .tray
            .items
            .iter_mut()
            .find(|i| i.bus_name == bus_name && i.object_path == obj_path)
        {
            if *existing != item {
                *existing = item;
                true
            } else {
                false
            }
        } else {
            false
        }
    });
}

pub(super) async fn handle_dbusmenu_signal(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    owner_senders: &HashMap<(String, String), String>,
    sender: &str,
    object_path: &str,
) {
    let target = {
        let guard = snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.tray.open_menu.as_ref().and_then(|menu| {
            let matches_path = menu.menu_path == object_path;
            let matches_sender = menu.bus_name == sender
                || guard.tray.items.iter().any(|item| {
                    item.bus_name == menu.bus_name
                        && owner_senders
                            .get(&(item.bus_name.clone(), item.object_path.clone()))
                            .is_some_and(|s| s == sender)
                });
            if matches_path && matches_sender {
                Some((menu.bus_name.clone(), menu.menu_path.clone()))
            } else {
                None
            }
        })
    };
    let Some((menu_bus_name, menu_path)) = target else {
        return;
    };

    let Some(menu) = fetch_open_tray_menu(conn, &menu_bus_name, &menu_path, false).await else {
        return;
    };

    update_snapshot(snapshot, wakeup_write_fd, |snap| {
        if let Some(current) = snap.tray.open_menu.as_ref() {
            if current.bus_name == menu_bus_name
                && current.menu_path == menu_path
                && *current != menu
            {
                snap.tray.open_menu = Some(menu);
                return true;
            }
        }
        false
    });
}

async fn fetch_open_tray_menu(
    conn: &Connection,
    bus_name: &str,
    menu_path: &str,
    send_about_to_show: bool,
) -> Option<OpenTrayMenu> {
    if send_about_to_show {
        if let Err(err) = conn
            .call_method(Some(bus_name), menu_path, Some(DBUSMENU_IFACE), "AboutToShow", &(0i32,))
            .await
        {
            log::debug!("dbusmenu AboutToShow on {bus_name}{menu_path} failed: {err}");
        }
    }

    let reply = match conn
        .call_method(
            Some(bus_name),
            menu_path,
            Some(DBUSMENU_IFACE),
            "GetLayout",
            &(0i32, -1i32, Vec::<&str>::new()),
        )
        .await
    {
        Ok(r) => r,
        Err(err) => {
            log::debug!("dbusmenu GetLayout on {bus_name}{menu_path} failed: {err}");
            return None;
        }
    };

    type DbusMenuLayout = (u32, (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>));
    let (revision, (root_id, root_props, root_children)): DbusMenuLayout =
        match reply.body().deserialize() {
            Ok(parsed) => parsed,
            Err(err) => {
                log::debug!("dbusmenu GetLayout deserialize failed: {err}");
                return None;
            }
        };

    let root = parse_dbusmenu_node(root_id, &root_props, &root_children);
    Some(OpenTrayMenu {
        bus_name: bus_name.to_string(),
        menu_path: menu_path.to_string(),
        revision,
        items: root.children,
    })
}

fn menu_item_needs_children(items: &[MenuItem], target_id: i32) -> bool {
    fn search(items: &[MenuItem], target_id: i32) -> Option<bool> {
        for item in items {
            if item.id == target_id {
                return Some(item.children.is_empty());
            }
            if let Some(needs) = search(&item.children, target_id) {
                return Some(needs);
            }
        }
        None
    }
    search(items, target_id).unwrap_or(false)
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
            let Some(menu) = fetch_open_tray_menu(conn, &bus_name, &menu_path, true).await else {
                return;
            };
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.tray.open_menu.as_ref() != Some(&menu) {
                    snap.tray.open_menu = Some(menu);
                    true
                } else {
                    false
                }
            });
        }
        TrayCommand::PrepareSubmenu { bus_name, menu_path, id } => {
            let Some(conn) = session_conn else {
                return;
            };
            let need_update = match conn
                .call_method(
                    Some(bus_name.as_str()),
                    menu_path.as_str(),
                    Some(DBUSMENU_IFACE),
                    "AboutToShow",
                    &(id,),
                )
                .await
            {
                Ok(reply) => reply.body().deserialize::<bool>().unwrap_or(true),
                Err(err) => {
                    log::debug!(
                        "dbusmenu AboutToShow on {bus_name}{menu_path} id={id} failed: {err}"
                    );
                    false
                }
            };
            let needs_children = {
                let guard = snapshot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(open) = guard
                    .tray
                    .open_menu
                    .as_ref()
                    .filter(|open| open.bus_name == bus_name && open.menu_path == menu_path)
                else {
                    return;
                };
                menu_item_needs_children(&open.items, id)
            };
            if !need_update && !needs_children {
                return;
            }
            let Some(menu) = fetch_open_tray_menu(conn, &bus_name, &menu_path, false).await else {
                return;
            };
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if let Some(cur) = snap.tray.open_menu.as_ref() {
                    if cur.bus_name == bus_name && cur.menu_path == menu_path && *cur != menu {
                        snap.tray.open_menu = Some(menu);
                        return true;
                    }
                }
                false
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

#[cfg(test)]
mod tests {
    use zbus::wire::{Array, Signature, Str, Structure};

    use super::*;

    fn pixmap_variant(entries: Vec<(i32, i32, Vec<u8>)>) -> OwnedVariant {
        let sig = <(i32, i32, Vec<u8>) as zbus::zvariant::Type>::SIGNATURE;
        let mut arr = Array::new(sig);
        for (w, h, bytes) in entries {
            let mut byte_arr = Array::new(&Signature::U8);
            for b in bytes {
                byte_arr.append(Variant::U8(b)).unwrap();
            }
            let st = Structure::builder()
                .add_field(w)
                .add_field(h)
                .append_field(Variant::Array(byte_arr))
                .build()
                .unwrap();
            arr.append(Variant::Structure(st)).unwrap();
        }
        OwnedVariant::try_from(Variant::Array(arr)).unwrap()
    }

    fn tooltip_variant(title: &str) -> OwnedVariant {
        let sig = <(i32, i32, Vec<u8>) as zbus::zvariant::Type>::SIGNATURE;
        let empty_pixmaps = Array::new(sig);
        let st = Structure::builder()
            .add_field("")
            .append_field(Variant::Array(empty_pixmaps))
            .add_field(title)
            .add_field("desc")
            .build()
            .unwrap();
        OwnedVariant::try_from(Variant::Structure(st)).unwrap()
    }

    #[test]
    fn parse_sni_item_prefers_attention_icon_when_needs_attention() {
        let normal_argb = vec![255, 0, 128, 0]; // ARGB green -> RGBA (0, 128, 0, 255)
        let attn_argb = vec![255, 200, 10, 20]; // ARGB red -> RGBA (200, 10, 20, 255)

        let mut props = HashMap::new();
        props.insert("Id".to_string(), OwnedVariant::from(Str::from("app")));
        props.insert("Status".to_string(), OwnedVariant::from(Str::from("NeedsAttention")));
        props.insert("IconPixmap".to_string(), pixmap_variant(vec![(1, 1, normal_argb.clone())]));
        props.insert("AttentionIconPixmap".to_string(), pixmap_variant(vec![(1, 1, attn_argb)]));

        let item = parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props);
        assert_eq!(item.icon_pixmap, Some((1, 1, vec![200, 10, 20, 255])));

        // When AttentionIconPixmap is absent, falls back to IconPixmap.
        props.remove("AttentionIconPixmap");
        let item_fallback = parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props);
        assert_eq!(item_fallback.icon_pixmap, Some((1, 1, vec![0, 128, 0, 255])));

        // When Status is Active, uses IconPixmap even if AttentionIconPixmap is present.
        props.insert("Status".to_string(), OwnedVariant::from(Str::from("Active")));
        props.insert(
            "AttentionIconPixmap".to_string(),
            pixmap_variant(vec![(1, 1, vec![255, 200, 10, 20])]),
        );
        let item_active = parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props);
        assert_eq!(item_active.icon_pixmap, Some((1, 1, vec![0, 128, 0, 255])));
    }

    #[test]
    fn parse_sni_item_uses_tooltip_title_and_falls_back_to_title() {
        let mut props = HashMap::new();
        props.insert("Title".to_string(), OwnedVariant::from(Str::from("Base Title")));
        props.insert("ToolTip".to_string(), tooltip_variant("Tooltip Title"));

        let item = parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props);
        assert_eq!(item.title, "Tooltip Title");

        // Empty ToolTip title falls back to Title.
        props.insert("ToolTip".to_string(), tooltip_variant(""));
        let item_empty_tt = parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props);
        assert_eq!(item_empty_tt.title, "Base Title");

        // Malformed/short ToolTip structure (< 3 fields) does not panic and falls back to Title.
        let short_st = Structure::builder()
            .add_field("only-one")
            .add_field("two")
            .build()
            .unwrap();
        props.insert(
            "ToolTip".to_string(),
            OwnedVariant::try_from(Variant::Structure(short_st)).unwrap(),
        );
        let item_short_tt = parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props);
        assert_eq!(item_short_tt.title, "Base Title");
    }

    #[test]
    fn parse_sni_item_sets_passive_flag_case_insensitively() {
        let mut props = HashMap::new();
        props.insert("Status".to_string(), OwnedVariant::from(Str::from("Passive")));
        assert!(parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props).passive);

        props.insert("Status".to_string(), OwnedVariant::from(Str::from("passive")));
        assert!(parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props).passive);

        props.insert("Status".to_string(), OwnedVariant::from(Str::from("Active")));
        assert!(!parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props).passive);
    }

    #[test]
    fn sni_and_dbusmenu_signal_member_filters() {
        for member in [
            "NewIcon",
            "NewAttentionIcon",
            "NewOverlayIcon",
            "NewStatus",
            "NewTitle",
            "NewToolTip",
            "NewMenu",
        ] {
            assert!(is_relevant_sni_signal(member), "expected {member} to match");
        }
        assert!(!is_relevant_sni_signal("XAyatanaNewLabel"));
        assert!(!is_relevant_sni_signal("UnknownSignal"));

        assert!(is_relevant_dbusmenu_signal("LayoutUpdated"));
        assert!(is_relevant_dbusmenu_signal("ItemsPropertiesUpdated"));
        assert!(!is_relevant_dbusmenu_signal("ItemActivationRequested"));
    }

    #[test]
    fn resolve_registered_sni_target_matches_unique_and_well_known_senders() {
        let make_item = |bus_name: &str, object_path: &str| TrayItem {
            service: format!("{bus_name}{object_path}"),
            bus_name: bus_name.to_string(),
            object_path: object_path.to_string(),
            id: String::new(),
            title: String::new(),
            icon_name: String::new(),
            icon_theme_path: None,
            icon_pixmap: None,
            menu_path: None,
            passive: false,
        };

        let items = vec![
            make_item(":1.42", "/StatusNotifierItem"),
            make_item("org.example.Tray", "/org/example/Item"),
        ];
        let mut owner_senders = HashMap::new();
        owner_senders.insert(
            ("org.example.Tray".to_string(), "/org/example/Item".to_string()),
            ":1.99".to_string(),
        );

        // Matches when bus_name == sender directly.
        assert_eq!(
            resolve_registered_sni_target(&items, &owner_senders, ":1.42", "/StatusNotifierItem"),
            Some((":1.42".to_string(), "/StatusNotifierItem".to_string()))
        );

        // Matches well-known bus_name via owner_senders unique sender.
        assert_eq!(
            resolve_registered_sni_target(&items, &owner_senders, ":1.99", "/org/example/Item"),
            Some(("org.example.Tray".to_string(), "/org/example/Item".to_string()))
        );

        // Rejects mismatched object path or unregistered sender.
        assert_eq!(
            resolve_registered_sni_target(&items, &owner_senders, ":1.42", "/OtherPath"),
            None
        );
        assert_eq!(
            resolve_registered_sni_target(&items, &owner_senders, ":1.77", "/org/example/Item"),
            None
        );
    }

    #[test]
    fn menu_item_needs_children_detects_empty_and_populated_submenus() {
        let make_item = |id: i32, children: Vec<MenuItem>| MenuItem {
            id,
            label: format!("item-{id}"),
            enabled: true,
            visible: true,
            is_separator: false,
            toggle_type: None,
            toggle_state: -1,
            icon_name: None,
            icon_data: None,
            shortcut: None,
            children_display: Some("submenu".to_string()),
            children,
        };

        let items = vec![
            make_item(1, vec![]),
            make_item(2, vec![make_item(21, vec![]), make_item(22, vec![make_item(221, vec![])])]),
        ];

        assert!(menu_item_needs_children(&items, 1));
        assert!(!menu_item_needs_children(&items, 2));
        assert!(menu_item_needs_children(&items, 21));
        assert!(!menu_item_needs_children(&items, 22));
        assert!(menu_item_needs_children(&items, 221));
        assert!(!menu_item_needs_children(&items, 999));
    }
}
