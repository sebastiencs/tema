use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use {
    tema_dbus::{
        bus::{self, NameOwnerChanged},
        connection::{CallResult, DbusAction, DbusConnectionId},
        server::{
            CallContext, CallOutcome, InterfaceHandler, ObjectServer, PropertyError, SignalEmitter,
            ERR_INVALID_ARGS,
        },
        wire::{Message, Value},
    },
    tema_runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
};

use {
    super::{
        session_worker::{log_request_name_reply, SessionState, DBUS_CALL_TIMEOUT},
        update_snapshot,
    },
    crate::{
        icons,
        tray::{
            parse_dbusmenu_node, parse_sni_service, MenuItem, OpenTrayMenu, TrayCommand, TrayItem,
        },
    },
};

pub(super) const SNW_BUS_NAME: &str = "org.kde.StatusNotifierWatcher";
const SNW_PATH: &str = "/StatusNotifierWatcher";
pub(super) const SNI_IFACE: &str = "org.kde.StatusNotifierItem";
pub(super) const DBUSMENU_IFACE: &str = "com.canonical.dbusmenu";
const PROPERTIES_IFACE: &str = "org.freedesktop.DBus.Properties";

const SNW_INTROSPECTION_XML: &str = "\
    <method name=\"RegisterStatusNotifierItem\">\n\
      <arg type=\"s\" name=\"service\" direction=\"in\"/>\n\
    </method>\n\
    <method name=\"RegisterStatusNotifierHost\">\n\
      <arg type=\"s\" name=\"service\" direction=\"in\"/>\n\
    </method>\n\
    <property name=\"RegisteredStatusNotifierItems\" type=\"as\" access=\"read\"/>\n\
    <property name=\"IsStatusNotifierHostRegistered\" type=\"b\" access=\"read\"/>\n\
    <property name=\"ProtocolVersion\" type=\"i\" access=\"read\"/>\n\
    <signal name=\"StatusNotifierItemRegistered\">\n\
      <arg type=\"s\" name=\"service\"/>\n\
    </signal>\n\
    <signal name=\"StatusNotifierItemUnregistered\">\n\
      <arg type=\"s\" name=\"service\"/>\n\
    </signal>\n\
    <signal name=\"StatusNotifierHostRegistered\"/>";

#[derive(Debug)]
pub(super) enum TrayAction {
    Start,
    Command(TrayCommand),
    NameOwnerChanged(NameOwnerChanged),
    SniSignal(Arc<Message>),
    DbusMenuSignal(Arc<Message>),
    RequestNameReply(CallResult),
    RegisterItem {
        sender: String,
        service: String,
    },
    SniPropsReply {
        bus_name: String,
        object_path: String,
        owner_sender: Option<String>,
        emit_registered: bool,
        result: CallResult,
    },
    OpenMenuAboutToShowReply {
        gen: u64,
        bus_name: String,
        menu_path: String,
        result: CallResult,
    },
    OpenMenuLayoutReply {
        gen: u64,
        bus_name: String,
        menu_path: String,
        require_existing: bool,
        result: CallResult,
    },
    PrepareSubmenuAboutToShowReply {
        gen: u64,
        bus_name: String,
        menu_path: String,
        submenu_id: i32,
        result: CallResult,
    },
    ControlReply {
        op: &'static str,
        result: CallResult,
    },
    OwnerAddMatchReply {
        name: String,
        result: CallResult,
    },
    OwnerRemoveMatchReply {
        name: String,
        result: CallResult,
    },
    OwnerLivenessReply {
        name: String,
        result: CallResult,
    },
    Stop,
}

impl ModelAction for TrayAction {}

struct StatusNotifierWatcherHandler;

impl InterfaceHandler<SessionState> for StatusNotifierWatcherHandler {
    fn introspection_xml(&self) -> Option<&str> {
        Some(SNW_INTROSPECTION_XML)
    }

    fn call(
        &mut self,
        _state: &mut SessionState,
        ctx: &mut CallContext<'_, SessionState>,
        member: &str,
        args: Vec<Value>,
        _fds: Vec<std::os::fd::OwnedFd>,
    ) -> CallOutcome {
        match member {
            "RegisterStatusNotifierItem" => {
                let Ok([Value::String(service)]) = <[Value; 1]>::try_from(args) else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.to_owned(),
                        message: "RegisterStatusNotifierItem expects (string service)".to_owned(),
                    };
                };
                let sender = ctx.sender().unwrap_or_default().to_string();
                ctx.dispatcher()
                    .dispatch(TrayAction::RegisterItem { sender, service });
                CallOutcome::Reply(Vec::new())
            }
            "RegisterStatusNotifierHost" => {
                let Ok([Value::String(_)]) = <[Value; 1]>::try_from(args) else {
                    return CallOutcome::Error {
                        name: ERR_INVALID_ARGS.to_owned(),
                        message: "RegisterStatusNotifierHost expects (string service)".to_owned(),
                    };
                };
                ctx.signal_emitter().emit(
                    ctx.dispatcher(),
                    SNW_PATH,
                    SNW_BUS_NAME,
                    "StatusNotifierHostRegistered",
                    Vec::new(),
                );
                CallOutcome::Reply(Vec::new())
            }
            _ => CallOutcome::UnknownMethod,
        }
    }

    fn get_property(&self, state: &SessionState, name: &str) -> Result<Value, PropertyError> {
        match name {
            "RegisteredStatusNotifierItems" => {
                let items = state
                    .snapshot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .tray
                    .items
                    .iter()
                    .map(|i| i.service.clone())
                    .collect();
                Ok(Value::string_array(items))
            }
            "IsStatusNotifierHostRegistered" => Ok(Value::Boolean(true)),
            "ProtocolVersion" => Ok(Value::Int32(0)),
            _ => Err(PropertyError::UnknownProperty),
        }
    }

    fn get_all_properties(&self, state: &SessionState) -> BTreeMap<String, Value> {
        let items = state
            .snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .tray
            .items
            .iter()
            .map(|i| i.service.clone())
            .collect();
        BTreeMap::from([
            ("RegisteredStatusNotifierItems".to_owned(), Value::string_array(items)),
            ("IsStatusNotifierHostRegistered".to_owned(), Value::Boolean(true)),
            ("ProtocolVersion".to_owned(), Value::Int32(0)),
        ])
    }
}

#[derive(Default)]
pub(super) struct TrayModel {
    owner_senders: HashMap<(String, String), String>,
    watched_owner_refs: HashMap<String, usize>,
    item_watched_owners: HashMap<(String, String), Vec<String>>,
    in_flight_sni_refresh: HashSet<(String, String)>,
    dirty_sni_refresh: HashSet<(String, String)>,
    menu_gen: u64,
}

impl Model for TrayModel {
    type State = SessionState;
    type Action = TrayAction;
    const START: Option<Self::Action> = Some(TrayAction::Start);
    const STOP: Option<Self::Action> = Some(TrayAction::Stop);

    fn process(
        &mut self,
        state: &mut SessionState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Result<(), ModelFailure> {
        match action {
            TrayAction::Start => {
                if let Some(conn_id) = state.session_conn_id() {
                    state.with_session_server(|srv| {
                        self.setup(srv, conn_id, dispatcher);
                    });
                }
            }
            TrayAction::Command(cmd) => {
                self.handle_command(state, state.session_conn_id(), dispatcher, cmd);
            }
            TrayAction::NameOwnerChanged(noc) => {
                if let (Some(conn_id), Some(emitter)) =
                    (state.session_conn_id(), state.session_signal_emitter())
                {
                    self.handle_name_owner_changed(state, conn_id, emitter, dispatcher, &noc);
                }
            }
            TrayAction::SniSignal(msg) => {
                if let Some(conn_id) = state.session_conn_id() {
                    self.handle_sni_signal(state, conn_id, dispatcher, &msg);
                }
            }
            TrayAction::DbusMenuSignal(msg) => {
                if let Some(conn_id) = state.session_conn_id() {
                    self.handle_dbusmenu_signal(state, conn_id, dispatcher, &msg);
                }
            }
            TrayAction::RequestNameReply(result) => {
                log_request_name_reply(SNW_BUS_NAME, result);
            }
            TrayAction::Stop => {}
            other => {
                if let (Some(conn_id), Some(emitter)) =
                    (state.session_conn_id(), state.session_signal_emitter())
                {
                    self.handle_action(state, conn_id, emitter, dispatcher, other);
                }
            }
        }
        Ok(())
    }
}

impl TrayModel {
    pub(super) fn setup(
        &mut self,
        server: &mut ObjectServer<SessionState>,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        server.at(SNW_PATH, SNW_BUS_NAME, StatusNotifierWatcherHandler);
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg: bus::request_name(
                    SNW_BUS_NAME,
                    bus::NAME_FLAG_ALLOW_REPLACEMENT | bus::NAME_FLAG_DO_NOT_QUEUE,
                ),
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<TrayModel>(TrayAction::RequestNameReply),
            },
        );
        for rule in [
            format!("type='signal',interface='{SNI_IFACE}'"),
            format!("type='signal',interface='{DBUSMENU_IFACE}'"),
        ] {
            dispatcher.dispatch_to(
                conn_id,
                DbusAction::Call {
                    msg: bus::add_match(&rule),
                    fds: Vec::new(),
                    timeout: DBUS_CALL_TIMEOUT,
                    dispatch_to: Redispatcher::to::<TrayModel>(|result| TrayAction::ControlReply {
                        op: "AddMatch",
                        result,
                    }),
                },
            );
        }
    }

    pub(super) fn handle_command(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        cmd: TrayCommand,
    ) {
        match cmd {
            TrayCommand::CloseMenu => {
                self.menu_gen = self.menu_gen.wrapping_add(1);
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if snap.tray.open_menu.is_none() {
                        return false;
                    }
                    snap.tray_mut().open_menu = None;
                    true
                });
            }
            TrayCommand::ClickMenuItem { bus_name, menu_path, id } => {
                if let Some(cid) = conn_id {
                    let msg = Message::method_call(bus_name, menu_path, DBUSMENU_IFACE, "Event")
                        .arg(Value::Int32(id))
                        .arg(Value::String("clicked".to_string()))
                        .arg(Value::Variant(Box::new(Value::String(String::new()))))
                        .arg(Value::Uint32(0));
                    dispatcher.dispatch_to(
                        cid,
                        DbusAction::Call {
                            msg,
                            fds: Vec::new(),
                            timeout: DBUS_CALL_TIMEOUT,
                            dispatch_to: Redispatcher::to::<TrayModel>(|result| {
                                TrayAction::ControlReply { op: "Event", result }
                            }),
                        },
                    );
                }
                self.menu_gen = self.menu_gen.wrapping_add(1);
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if snap.tray.open_menu.is_none() {
                        return false;
                    }
                    snap.tray_mut().open_menu = None;
                    true
                });
            }
            TrayCommand::Activate { bus_name, object_path, x, y } => {
                let Some(cid) = conn_id else {
                    return;
                };
                let msg = Message::method_call(bus_name, object_path, SNI_IFACE, "Activate")
                    .arg(Value::Int32(x))
                    .arg(Value::Int32(y));
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<TrayModel>(|result| {
                            TrayAction::ControlReply { op: "Activate", result }
                        }),
                    },
                );
            }
            TrayCommand::OpenMenu { bus_name, menu_path } => {
                let Some(cid) = conn_id else {
                    return;
                };
                self.menu_gen = self.menu_gen.wrapping_add(1);
                let gen = self.menu_gen;
                let msg = Message::method_call(
                    bus_name.clone(),
                    menu_path.clone(),
                    DBUSMENU_IFACE,
                    "AboutToShow",
                )
                .arg(Value::Int32(0));
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<TrayModel>(move |result| {
                            TrayAction::OpenMenuAboutToShowReply {
                                gen,
                                bus_name: bus_name.clone(),
                                menu_path: menu_path.clone(),
                                result,
                            }
                        }),
                    },
                );
            }
            TrayCommand::PrepareSubmenu { bus_name, menu_path, id } => {
                let Some(cid) = conn_id else {
                    return;
                };
                let gen = self.menu_gen;
                let msg = Message::method_call(
                    bus_name.clone(),
                    menu_path.clone(),
                    DBUSMENU_IFACE,
                    "AboutToShow",
                )
                .arg(Value::Int32(id));
                dispatcher.dispatch_to(
                    cid,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<TrayModel>(move |result| {
                            TrayAction::PrepareSubmenuAboutToShowReply {
                                gen,
                                bus_name: bus_name.clone(),
                                menu_path: menu_path.clone(),
                                submenu_id: id,
                                result,
                            }
                        }),
                    },
                );
            }
        }
    }

    pub(super) fn handle_action(
        &mut self,
        state: &SessionState,
        conn_id: DbusConnectionId<SessionState>,
        emitter: SignalEmitter<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        action: TrayAction,
    ) {
        match action {
            TrayAction::RegisterItem { sender, service } => {
                let (bus_name, object_path) = parse_sni_service(&service, &sender);
                if bus_name.is_empty() {
                    return;
                }
                let owner_sender = (!sender.is_empty()).then_some(sender);
                self.in_flight_sni_refresh
                    .insert((bus_name.clone(), object_path.clone()));
                dispatch_get_sni_props(
                    conn_id,
                    dispatcher,
                    bus_name,
                    object_path,
                    owner_sender,
                    true,
                );
            }
            TrayAction::SniPropsReply {
                bus_name,
                object_path,
                owner_sender,
                emit_registered,
                result,
            } => {
                let key = (bus_name.clone(), object_path.clone());
                self.in_flight_sni_refresh.remove(&key);

                let reply = match result {
                    Ok(r) => r,
                    Err(err) => {
                        log::debug!("sni GetAll failed for {bus_name}{object_path}: {err}");
                        self.dirty_sni_refresh.remove(&key);
                        return;
                    }
                };
                let Some(props) = (match reply.msg.body.as_slice() {
                    [val] => decode_props_map(val),
                    _ => None,
                }) else {
                    log::debug!("sni GetAll decode failed for {bus_name}{object_path}");
                    self.dirty_sni_refresh.remove(&key);
                    return;
                };

                let item = parse_sni_item_from_props(&bus_name, &object_path, &props);
                let service_id = item.service.clone();
                let mut still_registered = false;

                if emit_registered {
                    let normalized_sender = owner_sender.filter(|s| !s.is_empty());
                    if let Some(sender) = normalized_sender.as_ref() {
                        self.owner_senders.insert(key.clone(), sender.clone());
                    } else {
                        self.owner_senders.remove(&key);
                    }
                    self.sync_item_owner_watches(
                        conn_id,
                        &key,
                        &bus_name,
                        normalized_sender.as_deref(),
                        dispatcher,
                    );
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let existing_idx =
                            snap.tray.items.iter().position(|i| {
                                i.bus_name == bus_name && i.object_path == object_path
                            });
                        match existing_idx {
                            Some(idx) => {
                                if snap.tray.items[idx] != item {
                                    snap.tray_mut().items[idx] = item;
                                    true
                                } else {
                                    false
                                }
                            }
                            None => {
                                snap.tray_mut().items.push(item);
                                true
                            }
                        }
                    });
                    still_registered = true;
                    emitter.emit(
                        dispatcher,
                        SNW_PATH,
                        SNW_BUS_NAME,
                        "StatusNotifierItemRegistered",
                        vec![Value::String(service_id)],
                    );
                } else {
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let Some(idx) =
                            snap.tray.items.iter().position(|i| {
                                i.bus_name == bus_name && i.object_path == object_path
                            })
                        else {
                            return false;
                        };
                        still_registered = true;
                        if snap.tray.items[idx] != item {
                            snap.tray_mut().items[idx] = item;
                            true
                        } else {
                            false
                        }
                    });
                }

                if self.dirty_sni_refresh.remove(&key) && still_registered {
                    self.in_flight_sni_refresh.insert(key);
                    dispatch_get_sni_props(conn_id, dispatcher, bus_name, object_path, None, false);
                }
            }
            TrayAction::OpenMenuAboutToShowReply { gen, bus_name, menu_path, result } => {
                if let Err(err) = result {
                    log::debug!("dbusmenu AboutToShow on {bus_name}{menu_path} failed: {err}");
                }
                if gen != self.menu_gen {
                    return;
                }
                dispatch_get_layout(conn_id, dispatcher, gen, bus_name, menu_path, false);
            }
            TrayAction::OpenMenuLayoutReply {
                gen,
                bus_name,
                menu_path,
                require_existing,
                result,
            } => {
                if gen != self.menu_gen {
                    return;
                }
                let reply = match result {
                    Ok(r) => r,
                    Err(err) => {
                        log::debug!("dbusmenu GetLayout on {bus_name}{menu_path} failed: {err}");
                        return;
                    }
                };
                let Some((revision, root_id, root_props, root_children)) =
                    decode_dbusmenu_layout(&reply.msg.body)
                else {
                    log::debug!("dbusmenu GetLayout deserialize failed for {bus_name}{menu_path}");
                    return;
                };
                let root = parse_dbusmenu_node(root_id, &root_props, &root_children);
                let menu = OpenTrayMenu {
                    bus_name: bus_name.clone(),
                    menu_path: menu_path.clone(),
                    revision,
                    items: root.children,
                };
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    if require_existing {
                        if let Some(current) = snap.tray.open_menu.as_ref() {
                            if current.bus_name == bus_name
                                && current.menu_path == menu_path
                                && *current != menu
                            {
                                snap.tray_mut().open_menu = Some(menu);
                                return true;
                            }
                        }
                        false
                    } else if snap.tray.open_menu.as_ref() != Some(&menu) {
                        snap.tray_mut().open_menu = Some(menu);
                        true
                    } else {
                        false
                    }
                });
            }
            TrayAction::PrepareSubmenuAboutToShowReply {
                gen,
                bus_name,
                menu_path,
                submenu_id,
                result,
            } => {
                if gen != self.menu_gen {
                    return;
                }
                let need_update = match result {
                    Ok(reply) => match reply.msg.body.as_slice() {
                        [Value::Boolean(b)] => *b,
                        _ => true,
                    },
                    Err(err) => {
                        log::debug!(
                            "dbusmenu AboutToShow on {bus_name}{menu_path} id={submenu_id} failed: {err}"
                        );
                        false
                    }
                };
                let needs_children =
                    {
                        let guard = state
                            .snapshot
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let Some(open) = guard.tray.open_menu.as_ref().filter(|open| {
                            open.bus_name == bus_name && open.menu_path == menu_path
                        }) else {
                            return;
                        };
                        menu_item_needs_children(&open.items, submenu_id)
                    };
                if !need_update && !needs_children {
                    return;
                }
                dispatch_get_layout(conn_id, dispatcher, gen, bus_name, menu_path, true);
            }
            TrayAction::ControlReply { op, result } => {
                if let Err(err) = result {
                    log::debug!("tray {op} failed: {err}");
                }
            }
            TrayAction::OwnerAddMatchReply { name, result } => match result {
                Ok(_) => {
                    if self.watched_owner_refs.get(&name).copied().unwrap_or(0) > 0 {
                        let name_owned = name.clone();
                        dispatcher.dispatch_to(
                            conn_id,
                            DbusAction::Call {
                                msg: bus::name_has_owner(&name),
                                fds: Vec::new(),
                                timeout: DBUS_CALL_TIMEOUT,
                                dispatch_to: Redispatcher::to::<TrayModel>(move |result| {
                                    TrayAction::OwnerLivenessReply {
                                        name: name_owned.clone(),
                                        result,
                                    }
                                }),
                            },
                        );
                    }
                }
                Err(err) => {
                    log::debug!("tray AddMatch({name}) failed: {err}");
                }
            },
            TrayAction::OwnerRemoveMatchReply { name, result } => {
                if let Err(err) = result {
                    log::debug!("tray RemoveMatch({name}) failed: {err}");
                }
            }
            TrayAction::OwnerLivenessReply { name, result } => match result {
                Ok(reply) => {
                    if self.watched_owner_refs.get(&name).copied().unwrap_or(0) > 0
                        && bus::decode_bool_reply(&reply.msg) == Ok(false)
                    {
                        self.handle_owner_vanished(state, conn_id, emitter, dispatcher, &name);
                    }
                }
                Err(err) => {
                    log::debug!("tray NameHasOwner({name}) failed: {err}");
                }
            },
            TrayAction::Start
            | TrayAction::Command(_)
            | TrayAction::NameOwnerChanged(_)
            | TrayAction::SniSignal(_)
            | TrayAction::DbusMenuSignal(_)
            | TrayAction::RequestNameReply(_)
            | TrayAction::Stop => {}
        }
    }

    fn decrement_owner_watch(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        name: &str,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let Some(count) = self.watched_owner_refs.get_mut(name) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            self.watched_owner_refs.remove(name);
            if let Some(rule) = owner_name_changed_match_rule(name) {
                let name_owned = name.to_string();
                dispatcher.dispatch_to(
                    conn_id,
                    DbusAction::Call {
                        msg: bus::remove_match(&rule),
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<TrayModel>(move |result| {
                            TrayAction::OwnerRemoveMatchReply { name: name_owned.clone(), result }
                        }),
                    },
                );
            }
        }
    }

    fn sync_item_owner_watches(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        key: &(String, String),
        bus_name: &str,
        owner_sender: Option<&str>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let mut new_names: Vec<String> = Vec::new();
        for candidate in std::iter::once(bus_name).chain(owner_sender) {
            if owner_name_changed_match_rule(candidate).is_some()
                && !new_names.iter().any(|existing| existing == candidate)
            {
                new_names.push(candidate.to_string());
            }
        }

        let prev_names = if new_names.is_empty() {
            self.item_watched_owners.remove(key)
        } else {
            self.item_watched_owners
                .insert(key.clone(), new_names.clone())
        }
        .unwrap_or_default();

        for name in prev_names.iter().filter(|n| !new_names.contains(*n)) {
            self.decrement_owner_watch(conn_id, name, dispatcher);
        }

        for name in new_names.iter().filter(|n| !prev_names.contains(*n)) {
            let count = self.watched_owner_refs.entry(name.clone()).or_insert(0);
            *count += 1;
            if *count == 1 {
                if let Some(rule) = owner_name_changed_match_rule(name) {
                    let name_owned = name.clone();
                    dispatcher.dispatch_to(
                        conn_id,
                        DbusAction::Call {
                            msg: bus::add_match(&rule),
                            fds: Vec::new(),
                            timeout: DBUS_CALL_TIMEOUT,
                            dispatch_to: Redispatcher::to::<TrayModel>(move |result| {
                                TrayAction::OwnerAddMatchReply { name: name_owned.clone(), result }
                            }),
                        },
                    );
                }
            }
        }
    }

    fn release_item_owner_watches(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        key: &(String, String),
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        let Some(names) = self.item_watched_owners.remove(key) else {
            return;
        };
        for name in names {
            self.decrement_owner_watch(conn_id, &name, dispatcher);
        }
    }

    pub(super) fn handle_name_owner_changed(
        &mut self,
        state: &SessionState,
        conn_id: DbusConnectionId<SessionState>,
        emitter: SignalEmitter<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        noc: &NameOwnerChanged,
    ) {
        if !noc.new_owner.is_empty() {
            return;
        }
        self.handle_owner_vanished(state, conn_id, emitter, dispatcher, &noc.name);
    }

    fn handle_owner_vanished(
        &mut self,
        state: &SessionState,
        conn_id: DbusConnectionId<SessionState>,
        emitter: SignalEmitter<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        vanished_name: &str,
    ) {
        let mut removed: Vec<((String, String), String)> = Vec::new();
        let mut menu_closed = false;

        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            let has_matching_item = snap.tray.items.iter().any(|item| {
                item.bus_name == vanished_name
                    || self
                        .owner_senders
                        .get(&(item.bus_name.clone(), item.object_path.clone()))
                        .is_some_and(|s| s == vanished_name)
            });
            let has_matching_menu = snap
                .tray
                .open_menu
                .as_ref()
                .is_some_and(|m| m.bus_name == vanished_name);
            if !has_matching_item && !has_matching_menu {
                return false;
            }
            let tray = snap.tray_mut();
            let mut changed = false;
            if has_matching_item {
                tray.items.retain(|item| {
                    let matches_bus = item.bus_name == vanished_name;
                    let matches_sender = self
                        .owner_senders
                        .get(&(item.bus_name.clone(), item.object_path.clone()))
                        .is_some_and(|s| s == vanished_name);
                    if matches_bus || matches_sender {
                        removed.push((
                            (item.bus_name.clone(), item.object_path.clone()),
                            item.service.clone(),
                        ));
                        changed = true;
                        false
                    } else {
                        true
                    }
                });
            }
            if tray.open_menu.as_ref().is_some_and(|m| {
                m.bus_name == vanished_name
                    || removed.iter().any(|((bus, _), _)| bus == &m.bus_name)
            }) {
                tray.open_menu = None;
                menu_closed = true;
                changed = true;
            }
            changed
        });

        if menu_closed {
            self.menu_gen = self.menu_gen.wrapping_add(1);
        }

        self.dirty_sni_refresh.retain(|(bus, path)| {
            bus != vanished_name
                && !self
                    .owner_senders
                    .get(&(bus.clone(), path.clone()))
                    .is_some_and(|s| s == vanished_name)
        });
        self.owner_senders
            .retain(|(bus, _), sender| bus != vanished_name && sender != vanished_name);

        for (removed_key, service_id) in removed {
            self.owner_senders.remove(&removed_key);
            self.dirty_sni_refresh.remove(&removed_key);
            self.in_flight_sni_refresh.remove(&removed_key);
            self.release_item_owner_watches(conn_id, &removed_key, dispatcher);
            emitter.emit(
                dispatcher,
                SNW_PATH,
                SNW_BUS_NAME,
                "StatusNotifierItemUnregistered",
                vec![Value::String(service_id)],
            );
        }
    }

    pub(super) fn handle_sni_signal(
        &mut self,
        state: &SessionState,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        msg: &Message,
    ) {
        if msg.interface.as_deref() != Some(SNI_IFACE) {
            return;
        }
        let (Some(member), Some(sender), Some(object_path)) =
            (msg.member.as_deref(), msg.sender.as_deref(), msg.path.as_deref())
        else {
            return;
        };
        if !is_relevant_sni_signal(member) {
            return;
        }
        let target = {
            let guard = state
                .snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            resolve_registered_sni_target(
                &guard.tray.items,
                &self.owner_senders,
                sender,
                object_path,
            )
        };
        let Some((bus_name, obj_path)) = target else {
            return;
        };
        let key = (bus_name.clone(), obj_path.clone());
        if self.in_flight_sni_refresh.contains(&key) {
            self.dirty_sni_refresh.insert(key);
            return;
        }
        self.in_flight_sni_refresh.insert(key);
        dispatch_get_sni_props(conn_id, dispatcher, bus_name, obj_path, None, false);
    }

    pub(super) fn handle_dbusmenu_signal(
        &mut self,
        state: &SessionState,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        msg: &Message,
    ) {
        if msg.interface.as_deref() != Some(DBUSMENU_IFACE) {
            return;
        }
        let (Some(member), Some(sender), Some(object_path)) =
            (msg.member.as_deref(), msg.sender.as_deref(), msg.path.as_deref())
        else {
            return;
        };
        if !is_relevant_dbusmenu_signal(member) {
            return;
        }
        let target = {
            let guard = state
                .snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.tray.open_menu.as_ref().and_then(|menu| {
                let matches_path = menu.menu_path == object_path;
                let matches_sender = menu.bus_name == sender
                    || guard.tray.items.iter().any(|item| {
                        item.bus_name == menu.bus_name
                            && self
                                .owner_senders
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
        dispatch_get_layout(conn_id, dispatcher, self.menu_gen, menu_bus_name, menu_path, true);
    }
}

fn owner_name_changed_match_rule(name: &str) -> Option<String> {
    if name.is_empty() || name.contains('\'') {
        return None;
    }
    Some(format!(
        "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{name}'"
    ))
}

fn dispatch_get_sni_props(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    bus_name: String,
    object_path: String,
    owner_sender: Option<String>,
    emit_registered: bool,
) {
    let msg =
        Message::method_call(bus_name.clone(), object_path.clone(), PROPERTIES_IFACE, "GetAll")
            .arg(SNI_IFACE);
    dispatcher.dispatch_to(
        conn_id,
        DbusAction::Call {
            msg,
            fds: Vec::new(),
            timeout: DBUS_CALL_TIMEOUT,
            dispatch_to: Redispatcher::to::<TrayModel>(move |result| TrayAction::SniPropsReply {
                bus_name: bus_name.clone(),
                object_path: object_path.clone(),
                owner_sender: owner_sender.clone(),
                emit_registered,
                result,
            }),
        },
    );
}

fn dispatch_get_layout(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    gen: u64,
    bus_name: String,
    menu_path: String,
    require_existing: bool,
) {
    let msg =
        Message::method_call(bus_name.clone(), menu_path.clone(), DBUSMENU_IFACE, "GetLayout")
            .arg(Value::Int32(0))
            .arg(Value::Int32(-1))
            .arg(Value::string_array(Vec::new()));
    dispatcher.dispatch_to(
        conn_id,
        DbusAction::Call {
            msg,
            fds: Vec::new(),
            timeout: DBUS_CALL_TIMEOUT,
            dispatch_to: Redispatcher::to::<TrayModel>(move |result| {
                TrayAction::OpenMenuLayoutReply {
                    gen,
                    bus_name: bus_name.clone(),
                    menu_path: menu_path.clone(),
                    require_existing,
                    result,
                }
            }),
        },
    );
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

fn unwrap_value(mut v: &Value) -> &Value {
    while let Value::Variant(inner) = v {
        v = inner.as_ref();
    }
    v
}

fn extract_str(v: &Value) -> Option<String> {
    match unwrap_value(v) {
        Value::String(s) => Some(s.clone()),
        Value::ObjectPath(p) => Some(p.clone()),
        _ => None,
    }
}

fn decode_props_map(val: &Value) -> Option<HashMap<String, Value>> {
    let Value::Array { elem_sig, items } = unwrap_value(val) else {
        return None;
    };
    if elem_sig != "{sv}" {
        return None;
    }
    let mut out = HashMap::with_capacity(items.len());
    for item in items {
        let Value::DictEntry(key, val) = item else {
            return None;
        };
        let Value::String(k) = unwrap_value(key) else {
            return None;
        };
        out.insert(k.clone(), unwrap_value(val).clone());
    }
    Some(out)
}

fn decode_dbusmenu_layout(
    body: &[Value],
) -> Option<(u32, i32, HashMap<String, Value>, Vec<Value>)> {
    let [rev_val, layout_val] = body else {
        return None;
    };
    let Value::Uint32(revision) = *unwrap_value(rev_val) else {
        return None;
    };
    let Value::Struct(fields) = unwrap_value(layout_val) else {
        return None;
    };
    let [id_val, props_val, children_val] = fields.as_slice() else {
        return None;
    };
    let Value::Int32(root_id) = *unwrap_value(id_val) else {
        return None;
    };
    let root_props = decode_props_map(props_val)?;
    let Value::Array { items: root_children, .. } = unwrap_value(children_val) else {
        return None;
    };
    Some((revision, root_id, root_props, root_children.clone()))
}

fn extract_tooltip_title(props: &HashMap<String, Value>) -> Option<String> {
    let Value::Struct(fields) = unwrap_value(props.get("ToolTip")?) else {
        return None;
    };
    fields
        .get(2)
        .and_then(extract_str)
        .filter(|s| !s.is_empty())
}

fn extract_icon_pixmap_entries(
    props: &HashMap<String, Value>,
    key: &str,
) -> Vec<(i32, i32, Vec<u8>)> {
    let Some(val) = props.get(key) else {
        return Vec::new();
    };
    let Value::Array { items, .. } = unwrap_value(val) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|entry| {
            let Value::Struct(fields) = unwrap_value(entry) else {
                return None;
            };
            let [w_val, h_val, bytes_val] = fields.as_slice() else {
                return None;
            };
            let (Value::Int32(w), Value::Int32(h), Value::Bytes(bytes)) =
                (unwrap_value(w_val), unwrap_value(h_val), unwrap_value(bytes_val))
            else {
                return None;
            };
            Some((*w, *h, bytes.clone()))
        })
        .collect()
}

fn parse_sni_item_from_props(
    bus_name: &str,
    object_path: &str,
    props: &HashMap<String, Value>,
) -> TrayItem {
    let id = props.get("Id").and_then(extract_str).unwrap_or_default();
    let title_prop = props.get("Title").and_then(extract_str).unwrap_or_default();
    let title = extract_tooltip_title(props).unwrap_or(title_prop);
    let icon_name = props
        .get("IconName")
        .and_then(extract_str)
        .unwrap_or_default();
    let icon_theme_path = props
        .get("IconThemePath")
        .and_then(extract_str)
        .filter(|s| !s.is_empty());
    let menu_path = props
        .get("Menu")
        .and_then(extract_str)
        .filter(|s| !s.is_empty());
    let status = props.get("Status").and_then(extract_str);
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
                .and_then(extract_str)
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

#[cfg(test)]
mod tests {
    use tema_dbus::{
        wire::{Message, MessageType},
        ReceivedMessage,
    };

    use {
        super::*,
        crate::dbus::{new_shared_snapshot, DbusSnapshot},
    };

    fn pixmap_value(entries: Vec<(i32, i32, Vec<u8>)>) -> Value {
        Value::Array {
            elem_sig: "(iiay)".to_string(),
            items: entries
                .into_iter()
                .map(|(w, h, bytes)| {
                    Value::Struct(vec![Value::Int32(w), Value::Int32(h), Value::Bytes(bytes)])
                })
                .collect(),
        }
    }

    fn tooltip_value(title: &str) -> Value {
        Value::Struct(vec![
            Value::from(""),
            pixmap_value(Vec::new()),
            Value::from(title),
            Value::from("desc"),
        ])
    }

    fn ok_reply(body: Vec<Value>) -> CallResult {
        let mut msg = Message::method_return(1, Some(":1.50".to_string()));
        msg.body = body;
        Ok(ReceivedMessage { msg, fds: Vec::new() })
    }

    struct DispatchedCall {
        msg: Message,
        dispatch_to: Redispatcher<CallResult>,
    }

    fn take_dbus_actions(
        dispatcher: &mut Dispatcher<SessionState>,
        conn_id: DbusConnectionId<SessionState>,
    ) -> (Vec<DispatchedCall>, Vec<Message>) {
        let mut calls = Vec::new();
        let mut sent = Vec::new();
        for action in dispatcher.test_take_actions_for::<DbusAction, _>(conn_id) {
            match action {
                DbusAction::Call { msg, dispatch_to, .. } => {
                    calls.push(DispatchedCall { msg, dispatch_to });
                }
                DbusAction::Send { msg, .. } => sent.push(msg),
                _ => {}
            }
        }
        (calls, sent)
    }

    fn take_calls(
        dispatcher: &mut Dispatcher<SessionState>,
        conn_id: DbusConnectionId<SessionState>,
    ) -> Vec<DispatchedCall> {
        take_dbus_actions(dispatcher, conn_id).0
    }

    fn take_sent_messages(
        dispatcher: &mut Dispatcher<SessionState>,
        conn_id: DbusConnectionId<SessionState>,
    ) -> Vec<Message> {
        take_dbus_actions(dispatcher, conn_id).1
    }

    #[test]
    fn parse_sni_item_prefers_attention_icon_when_needs_attention() {
        let normal_argb = vec![255, 0, 128, 0]; // ARGB green -> RGBA (0, 128, 0, 255)
        let attn_argb = vec![255, 200, 10, 20]; // ARGB red -> RGBA (200, 10, 20, 255)

        let mut props = HashMap::new();
        props.insert("Id".to_string(), Value::from("app"));
        props.insert("Status".to_string(), Value::from("NeedsAttention"));
        props.insert("Menu".to_string(), Value::ObjectPath("/MenuBar".to_string()));
        props.insert("IconPixmap".to_string(), pixmap_value(vec![(1, 1, normal_argb)]));
        props.insert("AttentionIconPixmap".to_string(), pixmap_value(vec![(1, 1, attn_argb)]));

        let item = parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props);
        assert_eq!(item.icon_pixmap, Some((1, 1, vec![200, 10, 20, 255])));
        assert_eq!(item.menu_path.as_deref(), Some("/MenuBar"));

        // When AttentionIconPixmap is absent, falls back to IconPixmap.
        props.remove("AttentionIconPixmap");
        let item_fallback = parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props);
        assert_eq!(item_fallback.icon_pixmap, Some((1, 1, vec![0, 128, 0, 255])));

        // When Status is Active, uses IconPixmap even if AttentionIconPixmap is present.
        props.insert("Status".to_string(), Value::from("Active"));
        props.insert(
            "AttentionIconPixmap".to_string(),
            pixmap_value(vec![(1, 1, vec![255, 200, 10, 20])]),
        );
        let item_active = parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props);
        assert_eq!(item_active.icon_pixmap, Some((1, 1, vec![0, 128, 0, 255])));
    }

    #[test]
    fn parse_sni_item_uses_tooltip_title_and_falls_back_to_title() {
        let mut props = HashMap::new();
        props.insert("Title".to_string(), Value::from("Base Title"));
        props.insert("ToolTip".to_string(), tooltip_value("Tooltip Title"));

        let item = parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props);
        assert_eq!(item.title, "Tooltip Title");

        // Empty ToolTip title falls back to Title.
        props.insert("ToolTip".to_string(), tooltip_value(""));
        let item_empty_tt = parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props);
        assert_eq!(item_empty_tt.title, "Base Title");

        // Malformed/short ToolTip structure (< 3 fields) does not panic and falls back to Title.
        props.insert(
            "ToolTip".to_string(),
            Value::Struct(vec![Value::from("only-one"), Value::from("two")]),
        );
        let item_short_tt = parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props);
        assert_eq!(item_short_tt.title, "Base Title");
    }

    #[test]
    fn parse_sni_item_sets_passive_flag_case_insensitively() {
        let mut props = HashMap::new();
        props.insert("Status".to_string(), Value::from("Passive"));
        assert!(parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props).passive);

        props.insert("Status".to_string(), Value::from("passive"));
        assert!(parse_sni_item_from_props(":1.10", "/StatusNotifierItem", &props).passive);

        props.insert("Status".to_string(), Value::from("Active"));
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

    #[test]
    fn status_notifier_watcher_registers_reads_props_and_guards_stale_menu_gen() {
        let conn_id = DbusConnectionId::<SessionState>::new(1);
        let mut server = ObjectServer::new(conn_id);
        let mut state =
            SessionState::new_for_test(new_shared_snapshot(DbusSnapshot::default()), None);
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let mut mgr = TrayModel::default();
        mgr.setup(&mut server, conn_id, &mut dispatcher);

        // Setup dispatches RequestName + 2 AddMatch calls.
        let setup_calls = take_calls(&mut dispatcher, conn_id);
        assert_eq!(setup_calls.len(), 3);
        assert_eq!(setup_calls[0].msg.member(), Some("RequestName"));
        assert_eq!(setup_calls[1].msg.member(), Some("AddMatch"));
        assert_eq!(setup_calls[2].msg.member(), Some("AddMatch"));

        // RegisterStatusNotifierItem dispatches TrayAction::RegisterItem.
        let mut reg_msg = Message::method_call(
            SNW_BUS_NAME,
            SNW_PATH,
            SNW_BUS_NAME,
            "RegisterStatusNotifierItem",
        )
        .arg("/org/ayatana/NotificationItem/vlc");
        reg_msg.serial = 1;
        reg_msg.sender = Some(":1.42".to_string());
        server.dispatch_method_call(
            &mut state,
            ReceivedMessage { msg: reg_msg, fds: Vec::new() },
            &mut dispatcher,
        );
        let replies = take_sent_messages(&mut dispatcher, conn_id);
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].kind, MessageType::MethodReturn);

        let emitter = server.signal_emitter();
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(&state, conn_id, emitter, &mut dispatcher, tray_action);
        }

        // Manager dispatches GetAll for the registering SNI item.
        let mut props_calls = take_calls(&mut dispatcher, conn_id);
        assert_eq!(props_calls.len(), 1);
        let get_all = props_calls.pop().unwrap();
        assert_eq!(get_all.msg.destination.as_deref(), Some(":1.42"));
        assert_eq!(get_all.msg.path(), Some("/org/ayatana/NotificationItem/vlc"));
        assert_eq!(get_all.msg.member(), Some("GetAll"));

        dispatcher.redispatch_to(
            get_all.dispatch_to,
            ok_reply(vec![Value::dict_sv(vec![
                ("Id".to_string(), Value::from("vlc")),
                ("Title".to_string(), Value::from("VLC media player")),
                ("Menu".to_string(), Value::ObjectPath("/MenuBar".to_string())),
            ])]),
        );
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(&state, conn_id, emitter, &mut dispatcher, tray_action);
        }

        let (add_match_calls, signals) = take_dbus_actions(&mut dispatcher, conn_id);
        assert_eq!(add_match_calls.len(), 1);
        assert_eq!(add_match_calls[0].msg.member(), Some("AddMatch"));
        assert_eq!(
            add_match_calls[0].msg.body,
            vec![Value::String(owner_name_changed_match_rule(":1.42").unwrap())]
        );
        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0].kind, MessageType::Signal);
        assert_eq!(signals[0].member(), Some("StatusNotifierItemRegistered"));
        assert_eq!(
            signals[0].body,
            vec![Value::String(":1.42/org/ayatana/NotificationItem/vlc".to_string())]
        );

        // Properties.GetAll on StatusNotifierWatcher reflects the registered item.
        let mut get_all_snw =
            Message::method_call(SNW_BUS_NAME, SNW_PATH, PROPERTIES_IFACE, "GetAll")
                .arg(SNW_BUS_NAME);
        get_all_snw.serial = 2;
        get_all_snw.sender = Some(":1.88".to_string());
        server.dispatch_method_call(
            &mut state,
            ReceivedMessage { msg: get_all_snw, fds: Vec::new() },
            &mut dispatcher,
        );
        let prop_replies = take_sent_messages(&mut dispatcher, conn_id);
        assert_eq!(prop_replies.len(), 1);
        let props_map = decode_props_map(&prop_replies[0].body[0]).unwrap();
        assert_eq!(
            props_map.get("RegisteredStatusNotifierItems"),
            Some(&Value::string_array(vec![":1.42/org/ayatana/NotificationItem/vlc".to_string()]))
        );
        assert_eq!(props_map.get("IsStatusNotifierHostRegistered"), Some(&Value::Boolean(true)));
        assert_eq!(props_map.get("ProtocolVersion"), Some(&Value::Int32(0)));

        // OpenMenu + CloseMenu before GetLayout arrives ignores the stale GetLayout reply.
        mgr.handle_command(
            &state,
            Some(conn_id),
            &mut dispatcher,
            TrayCommand::OpenMenu {
                bus_name: ":1.42".to_string(),
                menu_path: "/MenuBar".to_string(),
            },
        );
        let about_call = take_calls(&mut dispatcher, conn_id).pop().unwrap();
        assert_eq!(about_call.msg.member(), Some("AboutToShow"));
        dispatcher.redispatch_to(about_call.dispatch_to, ok_reply(vec![Value::Boolean(false)]));
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(&state, conn_id, emitter, &mut dispatcher, tray_action);
        }

        let layout_call = take_calls(&mut dispatcher, conn_id).pop().unwrap();
        assert_eq!(layout_call.msg.member(), Some("GetLayout"));

        // User closes menu while GetLayout is in flight.
        mgr.handle_command(&state, Some(conn_id), &mut dispatcher, TrayCommand::CloseMenu);

        let quit_node = Value::Struct(vec![
            Value::Int32(1),
            Value::dict_sv(vec![("label".to_string(), Value::from("_Quit"))]),
            Value::Array { elem_sig: "v".to_string(), items: Vec::new() },
        ]);
        let root_node = Value::Struct(vec![
            Value::Int32(0),
            Value::dict_sv(Vec::new()),
            Value::Array {
                elem_sig: "v".to_string(),
                items: vec![Value::Variant(Box::new(quit_node))],
            },
        ]);
        dispatcher
            .redispatch_to(layout_call.dispatch_to, ok_reply(vec![Value::Uint32(1), root_node]));
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(&state, conn_id, emitter, &mut dispatcher, tray_action);
        }
        assert_eq!(state.snapshot.lock().unwrap().tray.open_menu, None);
    }

    #[test]
    fn sni_signal_coalescing_retracks_in_flight_clears_dirty_on_err_and_cleans_up_on_vanish() {
        let conn_id = DbusConnectionId::<SessionState>::new(1);
        let server = ObjectServer::new(conn_id);
        let emitter = server.signal_emitter();
        let state = SessionState::new_for_test(new_shared_snapshot(DbusSnapshot::default()), None);
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let mut mgr = TrayModel::default();

        // Register an item with a well-known name from unique sender :1.42.
        mgr.handle_action(
            &state,
            conn_id,
            emitter,
            &mut dispatcher,
            TrayAction::RegisterItem {
                sender: ":1.42".to_string(),
                service: "org.example.App".to_string(),
            },
        );
        let reg_call = take_calls(&mut dispatcher, conn_id).pop().unwrap();
        dispatcher.redispatch_to(
            reg_call.dispatch_to,
            ok_reply(vec![Value::dict_sv(vec![
                ("Id".to_string(), Value::from("example")),
                ("Title".to_string(), Value::from("Initial")),
            ])]),
        );
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(&state, conn_id, emitter, &mut dispatcher, tray_action);
        }
        let (add_match_calls, signals) = take_dbus_actions(&mut dispatcher, conn_id);
        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0].member(), Some("StatusNotifierItemRegistered"));
        assert_eq!(add_match_calls.len(), 2);
        assert!(add_match_calls
            .iter()
            .all(|c| c.msg.member() == Some("AddMatch")));
        let add_rules: Vec<&str> = add_match_calls
            .iter()
            .filter_map(|c| match c.msg.body.first() {
                Some(Value::String(rule)) => Some(rule.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            add_rules,
            vec![
                owner_name_changed_match_rule("org.example.App").unwrap(),
                owner_name_changed_match_rule(":1.42").unwrap(),
            ]
        );
        assert_eq!(state.snapshot.lock().unwrap().tray.items.len(), 1);

        // Two NewTitle signals arrive while GetAll is in flight -> only 1 GetAll, second sets dirty.
        let mut sig = Message::signal("/StatusNotifierItem", SNI_IFACE, "NewTitle");
        sig.sender = Some(":1.42".to_string());
        mgr.handle_sni_signal(&state, conn_id, &mut dispatcher, &sig);
        mgr.handle_sni_signal(&state, conn_id, &mut dispatcher, &sig);

        let mut calls = take_calls(&mut dispatcher, conn_id);
        assert_eq!(calls.len(), 1);
        let first_refresh = calls.pop().unwrap();
        let key = ("org.example.App".to_string(), "/StatusNotifierItem".to_string());
        assert!(mgr.in_flight_sni_refresh.contains(&key));
        assert!(mgr.dirty_sni_refresh.contains(&key));

        // First GetAll succeeds -> consumes dirty and dispatches follow-up GetAll, re-inserting key into in_flight.
        dispatcher.redispatch_to(
            first_refresh.dispatch_to,
            ok_reply(vec![Value::dict_sv(vec![
                ("Id".to_string(), Value::from("example")),
                ("Title".to_string(), Value::from("Updated")),
            ])]),
        );
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(&state, conn_id, emitter, &mut dispatcher, tray_action);
        }
        assert!(!mgr.dirty_sni_refresh.contains(&key));
        assert!(mgr.in_flight_sni_refresh.contains(&key));
        let mut followup_calls = take_calls(&mut dispatcher, conn_id);
        assert_eq!(followup_calls.len(), 1);
        let second_refresh = followup_calls.pop().unwrap();

        // Another signal arrives while follow-up is in flight -> sets dirty again.
        mgr.handle_sni_signal(&state, conn_id, &mut dispatcher, &sig);
        assert!(mgr.dirty_sni_refresh.contains(&key));

        // Follow-up GetAll fails -> clears both in_flight and dirty so no stale dirty flag remains.
        dispatcher.redispatch_to(second_refresh.dispatch_to, Err(tema_dbus::DbusError::TimedOut));
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(&state, conn_id, emitter, &mut dispatcher, tray_action);
        }
        assert!(!mgr.in_flight_sni_refresh.contains(&key));
        assert!(!mgr.dirty_sni_refresh.contains(&key));
        assert!(take_calls(&mut dispatcher, conn_id).is_empty());

        // Vanish via unique sender removes item, clears dirty, emits RemoveMatch + StatusNotifierItemUnregistered.
        mgr.dirty_sni_refresh.insert(key.clone());
        mgr.handle_name_owner_changed(
            &state,
            conn_id,
            emitter,
            &mut dispatcher,
            &NameOwnerChanged {
                name: ":1.42".to_string(),
                old_owner: ":1.42".to_string(),
                new_owner: String::new(),
            },
        );
        assert!(state.snapshot.lock().unwrap().tray.items.is_empty());
        assert!(!mgr.dirty_sni_refresh.contains(&key));
        let (remove_match_calls, unreg_signals) = take_dbus_actions(&mut dispatcher, conn_id);
        assert_eq!(remove_match_calls.len(), 2);
        assert!(remove_match_calls
            .iter()
            .all(|c| c.msg.member() == Some("RemoveMatch")));
        let remove_rules: Vec<&str> = remove_match_calls
            .iter()
            .filter_map(|c| match c.msg.body.first() {
                Some(Value::String(rule)) => Some(rule.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            remove_rules,
            vec![
                owner_name_changed_match_rule("org.example.App").unwrap(),
                owner_name_changed_match_rule(":1.42").unwrap(),
            ]
        );
        assert_eq!(unreg_signals.len(), 1);
        assert_eq!(unreg_signals[0].member(), Some("StatusNotifierItemUnregistered"));
        assert_eq!(
            unreg_signals[0].body,
            vec![Value::String("org.example.App/StatusNotifierItem".to_string())]
        );
    }

    fn register_test_item(
        mgr: &mut TrayModel,
        state: &SessionState,
        conn_id: DbusConnectionId<SessionState>,
        emitter: SignalEmitter<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        sender: &str,
        service: &str,
        id: &str,
    ) -> (Vec<DispatchedCall>, Vec<Message>) {
        mgr.handle_action(
            state,
            conn_id,
            emitter,
            dispatcher,
            TrayAction::RegisterItem { sender: sender.to_string(), service: service.to_string() },
        );
        let reg_call = take_calls(dispatcher, conn_id).pop().unwrap();
        dispatcher.redispatch_to(
            reg_call.dispatch_to,
            ok_reply(vec![Value::dict_sv(vec![
                ("Id".to_string(), Value::from(id)),
                ("Title".to_string(), Value::from(id)),
                ("Menu".to_string(), Value::ObjectPath("/MenuBar".to_string())),
            ])]),
        );
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(state, conn_id, emitter, dispatcher, tray_action);
        }
        take_dbus_actions(dispatcher, conn_id)
    }

    fn match_rules_for(calls: &[DispatchedCall], member: &str) -> Vec<String> {
        calls
            .iter()
            .filter(|c| c.msg.member() == Some(member))
            .filter_map(|c| match c.msg.body.first() {
                Some(Value::String(rule)) => Some(rule.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn dynamic_owner_watches_refcount_shared_senders_and_remove_matches_on_vanish() {
        let conn_id = DbusConnectionId::<SessionState>::new(1);
        let server = ObjectServer::new(conn_id);
        let emitter = server.signal_emitter();
        let state = SessionState::new_for_test(new_shared_snapshot(DbusSnapshot::default()), None);
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let mut mgr = TrayModel::default();

        // Register first well-known item from :1.42 -> AddMatch for org.example.App1 and :1.42.
        let (calls1, sigs1) = register_test_item(
            &mut mgr,
            &state,
            conn_id,
            emitter,
            &mut dispatcher,
            ":1.42",
            "org.example.App1",
            "app1",
        );
        assert_eq!(sigs1.len(), 1);
        assert_eq!(
            match_rules_for(&calls1, "AddMatch"),
            vec![
                owner_name_changed_match_rule("org.example.App1").unwrap(),
                owner_name_changed_match_rule(":1.42").unwrap(),
            ]
        );

        // Register second well-known item sharing sender :1.42 -> only AddMatch for org.example.App2.
        let (calls2, sigs2) = register_test_item(
            &mut mgr,
            &state,
            conn_id,
            emitter,
            &mut dispatcher,
            ":1.42",
            "org.example.App2",
            "app2",
        );
        assert_eq!(sigs2.len(), 1);
        assert_eq!(
            match_rules_for(&calls2, "AddMatch"),
            vec![owner_name_changed_match_rule("org.example.App2").unwrap()]
        );
        assert_eq!(mgr.watched_owner_refs.get(":1.42"), Some(&2));

        // Unique-name item where bus_name == sender deduplicates to a single ref.
        let (calls_unique, _) = register_test_item(
            &mut mgr,
            &state,
            conn_id,
            emitter,
            &mut dispatcher,
            ":1.90",
            "/StatusNotifierItem",
            "unique",
        );
        assert_eq!(
            match_rules_for(&calls_unique, "AddMatch"),
            vec![owner_name_changed_match_rule(":1.90").unwrap()]
        );
        assert_eq!(mgr.watched_owner_refs.get(":1.90"), Some(&1));

        // Re-register org.example.App1 from a new sender :1.43:
        // :1.42 stays watched (refcount 2 -> 1), :1.43 gets AddMatch.
        let (calls_re1, _) = register_test_item(
            &mut mgr,
            &state,
            conn_id,
            emitter,
            &mut dispatcher,
            ":1.43",
            "org.example.App1",
            "app1",
        );
        assert!(match_rules_for(&calls_re1, "RemoveMatch").is_empty());
        assert_eq!(
            match_rules_for(&calls_re1, "AddMatch"),
            vec![owner_name_changed_match_rule(":1.43").unwrap()]
        );
        assert_eq!(mgr.watched_owner_refs.get(":1.42"), Some(&1));
        assert_eq!(mgr.watched_owner_refs.get(":1.43"), Some(&1));

        // Re-register org.example.App1 from :1.44:
        // :1.43 drops 1 -> 0 (RemoveMatch for :1.43) and :1.44 gets AddMatch.
        let (calls_re2, _) = register_test_item(
            &mut mgr,
            &state,
            conn_id,
            emitter,
            &mut dispatcher,
            ":1.44",
            "org.example.App1",
            "app1",
        );
        assert_eq!(
            match_rules_for(&calls_re2, "RemoveMatch"),
            vec![owner_name_changed_match_rule(":1.43").unwrap()]
        );
        assert_eq!(
            match_rules_for(&calls_re2, "AddMatch"),
            vec![owner_name_changed_match_rule(":1.44").unwrap()]
        );

        // Open menu for well-known item org.example.App2.
        mgr.handle_command(
            &state,
            Some(conn_id),
            &mut dispatcher,
            TrayCommand::OpenMenu {
                bus_name: "org.example.App2".to_string(),
                menu_path: "/MenuBar".to_string(),
            },
        );
        let gen_before = mgr.menu_gen;
        let about_call = take_calls(&mut dispatcher, conn_id).pop().unwrap();
        dispatcher.redispatch_to(about_call.dispatch_to, ok_reply(vec![Value::Boolean(false)]));
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(&state, conn_id, emitter, &mut dispatcher, tray_action);
        }
        let layout_call = take_calls(&mut dispatcher, conn_id).pop().unwrap();
        let root_node = Value::Struct(vec![
            Value::Int32(0),
            Value::dict_sv(Vec::new()),
            Value::Array { elem_sig: "v".to_string(), items: Vec::new() },
        ]);
        dispatcher
            .redispatch_to(layout_call.dispatch_to, ok_reply(vec![Value::Uint32(1), root_node]));
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(&state, conn_id, emitter, &mut dispatcher, tray_action);
        }
        assert!(state.snapshot.lock().unwrap().tray.open_menu.is_some());

        // Vanish unique sender :1.42 -> evicts org.example.App2, closes open_menu, bumps menu_gen,
        // and emits RemoveMatch for both org.example.App2 and :1.42.
        mgr.handle_name_owner_changed(
            &state,
            conn_id,
            emitter,
            &mut dispatcher,
            &NameOwnerChanged {
                name: ":1.42".to_string(),
                old_owner: ":1.42".to_string(),
                new_owner: String::new(),
            },
        );
        assert_eq!(state.snapshot.lock().unwrap().tray.open_menu, None);
        assert_eq!(mgr.menu_gen, gen_before.wrapping_add(1));
        let (vanish_calls, vanish_sigs) = take_dbus_actions(&mut dispatcher, conn_id);
        assert_eq!(
            match_rules_for(&vanish_calls, "RemoveMatch"),
            vec![
                owner_name_changed_match_rule("org.example.App2").unwrap(),
                owner_name_changed_match_rule(":1.42").unwrap(),
            ]
        );
        assert_eq!(vanish_sigs.len(), 1);
        assert_eq!(
            vanish_sigs[0].body,
            vec![Value::String("org.example.App2/StatusNotifierItem".to_string())]
        );
        assert!(!mgr.watched_owner_refs.contains_key(":1.42"));
        assert!(!mgr.watched_owner_refs.contains_key("org.example.App2"));
        assert_eq!(state.snapshot.lock().unwrap().tray.items.len(), 2);

        // Unrelated owner vanish preserves the Arc<TrayState> pointer without CoW cloning.
        let tray_ptr_before = Arc::clone(&state.snapshot.lock().unwrap().tray);
        mgr.handle_name_owner_changed(
            &state,
            conn_id,
            emitter,
            &mut dispatcher,
            &NameOwnerChanged {
                name: ":1.999".to_string(),
                old_owner: ":1.999".to_string(),
                new_owner: String::new(),
            },
        );
        assert!(Arc::ptr_eq(&tray_ptr_before, &state.snapshot.lock().unwrap().tray));
    }

    #[test]
    fn post_add_match_liveness_check_removes_already_vanished_tray_item() {
        let conn_id = DbusConnectionId::<SessionState>::new(1);
        let server = ObjectServer::new(conn_id);
        let emitter = server.signal_emitter();
        let state = SessionState::new_for_test(new_shared_snapshot(DbusSnapshot::default()), None);
        let mut dispatcher = Dispatcher::<SessionState>::default();
        let mut mgr = TrayModel::default();

        let (add_calls, _) = register_test_item(
            &mut mgr,
            &state,
            conn_id,
            emitter,
            &mut dispatcher,
            ":1.77",
            "org.example.Race",
            "race",
        );
        assert_eq!(add_calls.len(), 2);

        // Open menu for org.example.Race so we verify eviction closes it.
        update_snapshot(&state.snapshot, None, |snap| {
            snap.tray_mut().open_menu = Some(OpenTrayMenu {
                bus_name: "org.example.Race".to_string(),
                menu_path: "/MenuBar".to_string(),
                revision: 1,
                items: Vec::new(),
            });
            true
        });
        let gen_before = mgr.menu_gen;

        // First AddMatch (org.example.Race) succeeds -> dispatches NameHasOwner("org.example.Race").
        let mut add_iter = add_calls.into_iter();
        let add_well_known = add_iter.next().unwrap();
        let add_unique = add_iter.next().unwrap();

        dispatcher.redispatch_to(add_well_known.dispatch_to, ok_reply(Vec::new()));
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(&state, conn_id, emitter, &mut dispatcher, tray_action);
        }
        let liveness_well_known = take_calls(&mut dispatcher, conn_id).pop().unwrap();
        assert_eq!(liveness_well_known.msg.member(), Some("NameHasOwner"));
        assert_eq!(
            liveness_well_known.msg.body,
            vec![Value::String("org.example.Race".to_string())]
        );

        // Ok(true) keeps item registered and open_menu open.
        dispatcher
            .redispatch_to(liveness_well_known.dispatch_to, ok_reply(vec![Value::Boolean(true)]));
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(&state, conn_id, emitter, &mut dispatcher, tray_action);
        }
        assert_eq!(state.snapshot.lock().unwrap().tray.items.len(), 1);
        assert!(state.snapshot.lock().unwrap().tray.open_menu.is_some());

        // Transient NameHasOwner error does NOT evict the item.
        mgr.handle_action(
            &state,
            conn_id,
            emitter,
            &mut dispatcher,
            TrayAction::OwnerLivenessReply {
                name: "org.example.Race".to_string(),
                result: Err(tema_dbus::DbusError::TimedOut),
            },
        );
        assert_eq!(state.snapshot.lock().unwrap().tray.items.len(), 1);
        assert!(state.snapshot.lock().unwrap().tray.open_menu.is_some());

        // Second AddMatch (:1.77) succeeds -> dispatches NameHasOwner(":1.77") -> Ok(false)
        // evicts the item, closes open_menu, emits StatusNotifierItemUnregistered, and removes matches.
        dispatcher.redispatch_to(add_unique.dispatch_to, ok_reply(Vec::new()));
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(&state, conn_id, emitter, &mut dispatcher, tray_action);
        }
        let liveness_unique = take_calls(&mut dispatcher, conn_id).pop().unwrap();
        assert_eq!(liveness_unique.msg.member(), Some("NameHasOwner"));
        assert_eq!(liveness_unique.msg.body, vec![Value::String(":1.77".to_string())]);

        dispatcher
            .redispatch_to(liveness_unique.dispatch_to, ok_reply(vec![Value::Boolean(false)]));
        for tray_action in dispatcher.test_take_queued_actions::<TrayAction>() {
            mgr.handle_action(&state, conn_id, emitter, &mut dispatcher, tray_action);
        }

        assert!(state.snapshot.lock().unwrap().tray.items.is_empty());
        assert_eq!(state.snapshot.lock().unwrap().tray.open_menu, None);
        assert_eq!(mgr.menu_gen, gen_before.wrapping_add(1));
        assert!(mgr.watched_owner_refs.is_empty());
        let (remove_calls, unreg_sigs) = take_dbus_actions(&mut dispatcher, conn_id);
        assert_eq!(
            match_rules_for(&remove_calls, "RemoveMatch"),
            vec![
                owner_name_changed_match_rule("org.example.Race").unwrap(),
                owner_name_changed_match_rule(":1.77").unwrap(),
            ]
        );
        assert_eq!(unreg_sigs.len(), 1);
        assert_eq!(unreg_sigs[0].member(), Some("StatusNotifierItemUnregistered"));
        assert_eq!(
            unreg_sigs[0].body,
            vec![Value::String("org.example.Race/StatusNotifierItem".to_string())]
        );
    }
}
