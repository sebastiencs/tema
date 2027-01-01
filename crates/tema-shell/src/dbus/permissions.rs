use std::{collections::HashMap, sync::Arc};

use {
    tema_dbus::{
        bus,
        connection::{CallResult, DbusAction, DbusConnectionId},
        wire::{Message, MessageType, Value, WireError},
        DbusError,
    },
    tema_runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
};

use super::{
    session_worker::{SessionState, DBUS_CALL_TIMEOUT},
    update_snapshot,
};

pub const PERMISSION_STORE_DEST: &str = "org.freedesktop.impl.portal.PermissionStore";
pub const PERMISSION_STORE_PATH: &str = "/org/freedesktop/impl/portal/PermissionStore";
pub const PERMISSION_STORE_IFACE: &str = "org.freedesktop.impl.portal.PermissionStore";

const PORTAL_NOT_FOUND_ERROR: &str = "org.freedesktop.portal.Error.NotFound";
const MATCH_PERMISSION_CHANGED: &str = "type='signal',sender='org.freedesktop.impl.portal.PermissionStore',path='/org/freedesktop/impl/portal/PermissionStore',interface='org.freedesktop.impl.portal.PermissionStore',member='Changed'";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PermissionDecision {
    Allow,
    Ask,
    Deny,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PermissionCategory {
    Camera,
    Microphone,
    Speakers,
    Location,
    Notifications,
    Background,
    Screenshot,
}

impl PermissionCategory {
    pub const ALL: &'static [PermissionCategory] = &[
        Self::Camera,
        Self::Microphone,
        Self::Speakers,
        Self::Location,
        Self::Notifications,
        Self::Background,
        Self::Screenshot,
    ];

    pub fn table_and_id(self) -> (&'static str, &'static str) {
        match self {
            Self::Camera => ("devices", "camera"),
            Self::Microphone => ("devices", "microphone"),
            Self::Speakers => ("devices", "speakers"),
            Self::Location => ("location", "location"),
            Self::Notifications => ("notifications", "notification"),
            Self::Background => ("background", "background"),
            Self::Screenshot => ("screenshot", "screenshot"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Camera => "Camera",
            Self::Microphone => "Microphone",
            Self::Speakers => "Speakers",
            Self::Location => "Location",
            Self::Notifications => "Notifications",
            Self::Background => "Background",
            Self::Screenshot => "Screenshot",
        }
    }

    fn from_table_and_id(table: &str, id: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|category| category.table_and_id() == (table, id))
    }

    fn sort_rank(self) -> usize {
        Self::ALL
            .iter()
            .position(|&category| category == self)
            .unwrap_or(usize::MAX)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPermissionEntry {
    pub app_id: String,
    pub category: PermissionCategory,
    pub decision: PermissionDecision,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PermissionsState {
    pub initialized: bool,
    pub available: bool,
    pub busy: bool,
    pub portal_camera_denied: bool,
    pub entries: Vec<AppPermissionEntry>,
    pub screencast_token_ids: Vec<String>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionCommand {
    Refresh,
    SetAppPermission { app_id: String, category: PermissionCategory, decision: PermissionDecision },
    SetPortalCameraDenied(bool),
    RevokeScreencastTokens,
}

#[derive(Debug)]
pub(super) enum PermissionsAction {
    Command(PermissionCommand),
    Signal(Arc<Message>),
    Disconnected,
    Stop,
    MatchRuleReply(CallResult),
    RefreshLookupReply {
        gen: u64,
        category: PermissionCategory,
        result: CallResult,
    },
    RefreshListReply {
        gen: u64,
        result: CallResult,
    },
    SetAppPermissionWriteReply {
        gen: u64,
        app_id: String,
        category: PermissionCategory,
        decision: PermissionDecision,
        is_location_ask: bool,
        result: CallResult,
    },
    SetAppPermissionLookupReply {
        gen: u64,
        app_id: String,
        category: PermissionCategory,
        decision: PermissionDecision,
        is_location_ask: bool,
        result: CallResult,
    },
    SetPortalCameraDeniedReply {
        gen: u64,
        denied: bool,
        result: CallResult,
    },
    RevokeListReply {
        gen: u64,
        result: CallResult,
    },
    RevokeDeleteReply {
        gen: u64,
        id: String,
        result: CallResult,
    },
    RevokeFallbackListReply {
        gen: u64,
        err_msg: String,
        result: CallResult,
    },
}

impl ModelAction for PermissionsAction {}

struct RefreshInFlight {
    gen: u64,
    pending_calls: usize,
    next_state: PermissionsState,
}

struct RevokeInFlight {
    gen: u64,
    pending_deletes: usize,
    first_error: Option<String>,
}

#[derive(Default)]
pub(super) struct PermissionsModel {
    subscribed: bool,
    refresh_gen: u64,
    refresh: Option<RefreshInFlight>,
    op_gen: u64,
    mutation_active: bool,
    revoke: Option<RevokeInFlight>,
}

impl Model for PermissionsModel {
    type State = SessionState;
    type Action = PermissionsAction;
    const START: Option<Self::Action> = None;
    const STOP: Option<Self::Action> = Some(PermissionsAction::Stop);

    fn process(
        &mut self,
        state: &mut SessionState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Result<(), ModelFailure> {
        match action {
            PermissionsAction::Command(cmd) => {
                self.handle_command(state, state.session_conn_id(), dispatcher, cmd);
            }
            PermissionsAction::Signal(msg) => {
                self.handle_signal(state, &msg);
            }
            PermissionsAction::Disconnected => {
                self.handle_disconnect(state);
            }
            PermissionsAction::Stop => {}
            other => {
                self.handle_action(state, state.session_conn_id(), dispatcher, other);
            }
        }
        Ok(())
    }
}

/// Decodes a PermissionStore `as` permission array into a [`PermissionDecision`].
pub fn decode_decision(category: PermissionCategory, perms: &[String]) -> PermissionDecision {
    let first = perms.first().map(String::as_str);
    match category {
        PermissionCategory::Location => match first {
            Some("EXACT" | "CITY" | "STREET" | "COUNTRY" | "NEIGHBORHOOD") => {
                PermissionDecision::Allow
            }
            None | Some("") | Some("NONE") | Some(_) => PermissionDecision::Deny,
        },
        PermissionCategory::Notifications => match first {
            Some("no") => PermissionDecision::Deny,
            _ => PermissionDecision::Allow,
        },
        _ => match first {
            Some("yes") => PermissionDecision::Allow,
            Some("no") => PermissionDecision::Deny,
            _ => PermissionDecision::Ask,
        },
    }
}

/// Encodes a [`PermissionDecision`] into the PermissionStore `as` permission array for `category`.
///
/// Note: `PermissionCategory::Location` + `PermissionDecision::Ask` is applied via
/// `DeletePermission` in `set_app_permission` rather than `SetPermission`.
pub fn encode_decision(category: PermissionCategory, decision: PermissionDecision) -> Vec<String> {
    match category {
        PermissionCategory::Location => match decision {
            PermissionDecision::Allow => vec!["EXACT".to_string(), "0".to_string()],
            PermissionDecision::Ask => vec!["ASK".to_string(), "0".to_string()],
            PermissionDecision::Deny => vec!["NONE".to_string(), "0".to_string()],
        },
        _ => match decision {
            PermissionDecision::Allow => vec!["yes".to_string()],
            PermissionDecision::Ask => vec!["ask".to_string()],
            PermissionDecision::Deny => vec!["no".to_string()],
        },
    }
}

/// Replaces all entries for `category` from a `Lookup` map and updates `portal_camera_denied`.
pub fn apply_table_lookup(
    state: &mut PermissionsState,
    category: PermissionCategory,
    apps: &HashMap<String, Vec<String>>,
) {
    state.entries.retain(|entry| entry.category != category);

    let mut new_entries: Vec<AppPermissionEntry> = apps
        .iter()
        .filter(|(app_id, _)| !app_id.is_empty())
        .map(|(app_id, perms)| AppPermissionEntry {
            app_id: app_id.clone(),
            category,
            decision: decode_decision(category, perms),
        })
        .collect();
    new_entries.sort_by(|a, b| a.app_id.cmp(&b.app_id));
    state.entries.extend(new_entries);
    state.entries.sort_by(|a, b| {
        a.app_id
            .cmp(&b.app_id)
            .then_with(|| a.category.sort_rank().cmp(&b.category.sort_rank()))
    });

    if category == PermissionCategory::Camera {
        state.portal_camera_denied = apps.get("").is_some_and(|perms| {
            decode_decision(PermissionCategory::Camera, perms) == PermissionDecision::Deny
        });
    }
}

fn is_portal_not_found(err: &DbusError) -> bool {
    matches!(
        err,
        DbusError::RemoteError { name, .. } if name == PORTAL_NOT_FOUND_ERROR
    )
}

fn is_service_unavailable(err: &DbusError) -> bool {
    matches!(
        err,
        DbusError::RemoteError { name, .. }
            if matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.ServiceUnknown"
                    | "org.freedesktop.DBus.Error.NameHasNoOwner"
            )
    )
}

fn decode_permissions_map(val: &Value) -> Result<HashMap<String, Vec<String>>, WireError> {
    let Value::Array { elem_sig, items } = val else {
        return Err(WireError::InvalidSignature("expected a{sas} array".to_string()));
    };
    if elem_sig != "{sas}" {
        return Err(WireError::InvalidSignature(format!(
            "expected {{sas}} element signature, got {elem_sig}"
        )));
    }
    let mut map = HashMap::with_capacity(items.len());
    for item in items {
        let Value::DictEntry(key, val) = item else {
            return Err(WireError::InvalidSignature("expected DictEntry in a{sas}".to_string()));
        };
        let Value::String(app_id) = key.as_ref() else {
            return Err(WireError::InvalidSignature("expected String key in a{sas}".to_string()));
        };
        let Value::Array { elem_sig: perms_sig, items: perm_items } = val.as_ref() else {
            return Err(WireError::InvalidSignature(
                "expected string array value in a{sas}".to_string(),
            ));
        };
        if perms_sig != "s" {
            return Err(WireError::InvalidSignature(format!(
                "expected s array signature in a{{sas}}, got {perms_sig}"
            )));
        }
        let mut perms = Vec::with_capacity(perm_items.len());
        for p in perm_items {
            let Value::String(s) = p else {
                return Err(WireError::InvalidSignature(
                    "expected String element in permission array".to_string(),
                ));
            };
            perms.push(s.clone());
        }
        map.insert(app_id.clone(), perms);
    }
    Ok(map)
}

fn decode_lookup_result(result: CallResult) -> Result<HashMap<String, Vec<String>>, DbusError> {
    match result {
        Ok(reply) => match reply.msg.body() {
            [apps_val, _data] => decode_permissions_map(apps_val).map_err(DbusError::Wire),
            _ => Err(DbusError::Wire(WireError::InvalidSignature(
                "expected Lookup reply body (a{sas}, v)".to_string(),
            ))),
        },
        Err(err) if is_portal_not_found(&err) => Ok(HashMap::new()),
        Err(err) => Err(err),
    }
}

fn decode_list_result(result: CallResult) -> Result<Vec<String>, DbusError> {
    match result {
        Ok(reply) => {
            let mut ids = bus::decode_string_array_reply(&reply.msg)?;
            ids.sort();
            ids.dedup();
            Ok(ids)
        }
        Err(err) if is_portal_not_found(&err) => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

fn msg_lookup(table: &str, id: &str) -> Message {
    Message::method_call(
        PERMISSION_STORE_DEST,
        PERMISSION_STORE_PATH,
        PERMISSION_STORE_IFACE,
        "Lookup",
    )
    .arg(table)
    .arg(id)
}

fn msg_list(table: &str) -> Message {
    Message::method_call(
        PERMISSION_STORE_DEST,
        PERMISSION_STORE_PATH,
        PERMISSION_STORE_IFACE,
        "List",
    )
    .arg(table)
}

fn msg_set_permission(table: &str, id: &str, app_id: &str, permissions: Vec<String>) -> Message {
    Message::method_call(
        PERMISSION_STORE_DEST,
        PERMISSION_STORE_PATH,
        PERMISSION_STORE_IFACE,
        "SetPermission",
    )
    .arg(table)
    .arg(true)
    .arg(id)
    .arg(app_id)
    .arg(Value::string_array(permissions))
}

fn msg_delete_permission(table: &str, id: &str, app_id: &str) -> Message {
    Message::method_call(
        PERMISSION_STORE_DEST,
        PERMISSION_STORE_PATH,
        PERMISSION_STORE_IFACE,
        "DeletePermission",
    )
    .arg(table)
    .arg(id)
    .arg(app_id)
}

fn msg_delete(table: &str, id: &str) -> Message {
    Message::method_call(
        PERMISSION_STORE_DEST,
        PERMISSION_STORE_PATH,
        PERMISSION_STORE_IFACE,
        "Delete",
    )
    .arg(table)
    .arg(id)
}

fn dispatch_call(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    msg: Message,
    map_fn: impl Fn(CallResult) -> PermissionsAction + 'static,
) {
    dispatcher.dispatch_to(
        conn_id,
        DbusAction::Call {
            msg,
            fds: Vec::new(),
            timeout: DBUS_CALL_TIMEOUT,
            dispatch_to: Redispatcher::to::<PermissionsModel>(map_fn),
        },
    );
}

fn mark_unavailable(state: &SessionState) {
    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
        let prev = snap.permissions.clone();
        snap.permissions = PermissionsState {
            initialized: true,
            available: false,
            busy: false,
            portal_camera_denied: false,
            entries: Vec::new(),
            screencast_token_ids: Vec::new(),
            last_error: None,
        };
        snap.permissions != prev
    });
}

fn set_busy(state: &SessionState, busy: bool) {
    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
        if snap.permissions.busy != busy {
            snap.permissions.busy = busy;
            true
        } else {
            false
        }
    });
}

fn apply_changed_entry(
    state: &mut PermissionsState,
    table: &str,
    id: &str,
    deleted: bool,
    permissions: &HashMap<String, Vec<String>>,
) -> bool {
    let prev = state.clone();
    state.initialized = true;
    state.available = true;
    if table == "screencast" {
        if deleted {
            state.screencast_token_ids.retain(|token| token != id);
        } else if !state.screencast_token_ids.iter().any(|token| token == id) {
            state.screencast_token_ids.push(id.to_string());
            state.screencast_token_ids.sort();
        }
    } else if let Some(category) = PermissionCategory::from_table_and_id(table, id) {
        if deleted {
            let empty = HashMap::new();
            apply_table_lookup(state, category, &empty);
        } else {
            apply_table_lookup(state, category, permissions);
        }
    }
    *state != prev
}

impl PermissionsModel {
    fn reset_pending(&mut self) {
        self.refresh = None;
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
        self.revoke = None;
        self.mutation_active = false;
        self.op_gen = self.op_gen.wrapping_add(1);
    }

    fn invalidate_refresh(&mut self) {
        self.refresh = None;
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
    }

    fn abort_unavailable(&mut self, state: &SessionState) {
        self.reset_pending();
        mark_unavailable(state);
    }

    fn record_op_error(&mut self, state: &SessionState, err: &DbusError, context: &str) {
        if is_service_unavailable(err) {
            self.abort_unavailable(state);
            return;
        }
        self.mutation_active = false;
        self.revoke = None;
        let msg = format!("{context}: {err}");
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            snap.permissions.busy = false;
            snap.permissions.last_error = Some(msg);
            true
        });
    }

    fn maybe_commit_refresh(&mut self, state: &SessionState) {
        if self
            .refresh
            .as_ref()
            .is_none_or(|in_flight| in_flight.pending_calls > 0)
        {
            return;
        }
        let mut next_state = self.refresh.take().unwrap().next_state;
        next_state.busy = self.mutation_active;
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            let changed = snap.permissions != next_state;
            snap.permissions = next_state;
            changed
        });
    }

    fn start_refresh(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
        let gen = self.refresh_gen;
        self.refresh = Some(RefreshInFlight {
            gen,
            pending_calls: PermissionCategory::ALL.len() + 1,
            next_state: PermissionsState {
                initialized: true,
                available: true,
                busy: self.mutation_active,
                ..PermissionsState::default()
            },
        });

        for &category in PermissionCategory::ALL {
            let (table, id) = category.table_and_id();
            dispatch_call(conn_id, dispatcher, msg_lookup(table, id), move |result| {
                PermissionsAction::RefreshLookupReply { gen, category, result }
            });
        }

        dispatch_call(conn_id, dispatcher, msg_list("screencast"), move |result| {
            PermissionsAction::RefreshListReply { gen, result }
        });
    }

    pub(super) fn handle_command(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        cmd: PermissionCommand,
    ) {
        let Some(conn_id) = conn_id else {
            self.subscribed = false;
            self.abort_unavailable(state);
            return;
        };

        if !self.subscribed {
            self.subscribed = true;
            dispatch_call(
                conn_id,
                dispatcher,
                bus::add_match(MATCH_PERMISSION_CHANGED),
                PermissionsAction::MatchRuleReply,
            );
        }

        match cmd {
            PermissionCommand::Refresh => {
                self.start_refresh(conn_id, dispatcher);
            }
            PermissionCommand::SetAppPermission { app_id, category, decision } => {
                self.invalidate_refresh();
                self.revoke = None;
                self.op_gen = self.op_gen.wrapping_add(1);
                let gen = self.op_gen;
                self.mutation_active = true;
                set_busy(state, true);

                let (table, id) = category.table_and_id();
                let is_location_ask =
                    category == PermissionCategory::Location && decision == PermissionDecision::Ask;
                let msg = if is_location_ask {
                    msg_delete_permission(table, id, &app_id)
                } else {
                    let encoded = encode_decision(category, decision);
                    msg_set_permission(table, id, &app_id, encoded)
                };

                dispatch_call(conn_id, dispatcher, msg, move |result| {
                    PermissionsAction::SetAppPermissionWriteReply {
                        gen,
                        app_id: app_id.clone(),
                        category,
                        decision,
                        is_location_ask,
                        result,
                    }
                });
            }
            PermissionCommand::SetPortalCameraDenied(denied) => {
                self.invalidate_refresh();
                self.revoke = None;
                self.op_gen = self.op_gen.wrapping_add(1);
                let gen = self.op_gen;
                self.mutation_active = true;
                set_busy(state, true);

                let perms = if denied { vec!["no".to_string()] } else { vec!["yes".to_string()] };
                dispatch_call(
                    conn_id,
                    dispatcher,
                    msg_set_permission("devices", "camera", "", perms),
                    move |result| PermissionsAction::SetPortalCameraDeniedReply {
                        gen,
                        denied,
                        result,
                    },
                );
            }
            PermissionCommand::RevokeScreencastTokens => {
                self.invalidate_refresh();
                self.revoke = None;
                self.op_gen = self.op_gen.wrapping_add(1);
                let gen = self.op_gen;
                self.mutation_active = true;
                set_busy(state, true);

                dispatch_call(conn_id, dispatcher, msg_list("screencast"), move |result| {
                    PermissionsAction::RevokeListReply { gen, result }
                });
            }
        }
    }

    pub(super) fn handle_action(
        &mut self,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
        action: PermissionsAction,
    ) {
        match action {
            PermissionsAction::MatchRuleReply(result) => {
                if let Err(err) = result {
                    log::debug!("permission store Changed match rule failed: {err}");
                }
            }
            PermissionsAction::RefreshLookupReply { gen, category, result } => {
                let Some(in_flight) = self.refresh.as_mut() else {
                    return;
                };
                if in_flight.gen != gen {
                    return;
                }
                let (table, id) = category.table_and_id();
                match decode_lookup_result(result) {
                    Ok(apps) => apply_table_lookup(&mut in_flight.next_state, category, &apps),
                    Err(err) => {
                        if is_service_unavailable(&err) {
                            self.abort_unavailable(state);
                            return;
                        }
                        log::debug!("permission store lookup {table}/{id} failed: {err}");
                        in_flight.next_state.last_error =
                            Some(format!("Failed to read {table}/{id} permissions: {err}"));
                    }
                }
                in_flight.pending_calls = in_flight.pending_calls.saturating_sub(1);
                self.maybe_commit_refresh(state);
            }
            PermissionsAction::RefreshListReply { gen, result } => {
                let Some(in_flight) = self.refresh.as_mut() else {
                    return;
                };
                if in_flight.gen != gen {
                    return;
                }
                match decode_list_result(result) {
                    Ok(ids) => in_flight.next_state.screencast_token_ids = ids,
                    Err(err) => {
                        if is_service_unavailable(&err) {
                            self.abort_unavailable(state);
                            return;
                        }
                        log::debug!("permission store list screencast failed: {err}");
                        in_flight.next_state.last_error =
                            Some(format!("Failed to list saved screen-share sessions: {err}"));
                    }
                }
                in_flight.pending_calls = in_flight.pending_calls.saturating_sub(1);
                self.maybe_commit_refresh(state);
            }
            PermissionsAction::SetAppPermissionWriteReply {
                gen,
                app_id,
                category,
                decision,
                is_location_ask,
                result,
            } => {
                if gen != self.op_gen {
                    return;
                }
                let (table, id) = category.table_and_id();
                let write_res = match result {
                    Ok(_) => Ok(()),
                    Err(err) if is_location_ask && is_portal_not_found(&err) => Ok(()),
                    Err(err) => Err(err),
                };
                if let Err(err) = write_res {
                    let method = if is_location_ask { "DeletePermission" } else { "SetPermission" };
                    log::debug!("{method}({table}, {id}, {app_id}) failed: {err}");
                    self.record_op_error(state, &err, "Failed to update app permission");
                    return;
                }

                let Some(conn_id) = conn_id else {
                    self.abort_unavailable(state);
                    return;
                };
                dispatch_call(conn_id, dispatcher, msg_lookup(table, id), move |result| {
                    PermissionsAction::SetAppPermissionLookupReply {
                        gen,
                        app_id: app_id.clone(),
                        category,
                        decision,
                        is_location_ask,
                        result,
                    }
                });
            }
            PermissionsAction::SetAppPermissionLookupReply {
                gen,
                app_id,
                category,
                decision,
                is_location_ask,
                result,
            } => {
                if gen != self.op_gen {
                    return;
                }
                self.mutation_active = false;
                let (table, id) = category.table_and_id();
                let lookup_res = decode_lookup_result(result);
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    let prev = snap.permissions.clone();
                    snap.permissions.initialized = true;
                    snap.permissions.available = true;
                    snap.permissions.busy = false;
                    snap.permissions.last_error = None;
                    match lookup_res {
                        Ok(apps) => apply_table_lookup(&mut snap.permissions, category, &apps),
                        Err(err) => {
                            log::debug!("post-SetPermission lookup {table}/{id} failed: {err}");
                            if is_location_ask {
                                snap.permissions
                                    .entries
                                    .retain(|e| !(e.app_id == app_id && e.category == category));
                            } else if let Some(entry) = snap
                                .permissions
                                .entries
                                .iter_mut()
                                .find(|e| e.app_id == app_id && e.category == category)
                            {
                                entry.decision = decision;
                            } else if !app_id.is_empty() {
                                snap.permissions.entries.push(AppPermissionEntry {
                                    app_id,
                                    category,
                                    decision,
                                });
                                snap.permissions.entries.sort_by(|a, b| {
                                    a.app_id.cmp(&b.app_id).then_with(|| {
                                        a.category.sort_rank().cmp(&b.category.sort_rank())
                                    })
                                });
                            }
                        }
                    }
                    snap.permissions != prev
                });
            }
            PermissionsAction::SetPortalCameraDeniedReply { gen, denied, result } => {
                if gen != self.op_gen {
                    return;
                }
                if let Err(err) = result {
                    log::debug!("SetPermission(devices, camera, \"\") failed: {err}");
                    self.record_op_error(state, &err, "Failed to update portal camera permission");
                    return;
                }
                self.mutation_active = false;
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    let prev = snap.permissions.clone();
                    snap.permissions.initialized = true;
                    snap.permissions.available = true;
                    snap.permissions.busy = false;
                    snap.permissions.last_error = None;
                    snap.permissions.portal_camera_denied = denied;
                    snap.permissions != prev
                });
            }
            PermissionsAction::RevokeListReply { gen, result } => {
                if gen != self.op_gen {
                    return;
                }
                let ids = match decode_list_result(result) {
                    Ok(ids) => ids,
                    Err(err) => {
                        log::debug!("List(screencast) failed: {err}");
                        self.record_op_error(
                            state,
                            &err,
                            "Failed to list saved screen-share sessions",
                        );
                        return;
                    }
                };
                if ids.is_empty() {
                    self.mutation_active = false;
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let prev = snap.permissions.clone();
                        snap.permissions.initialized = true;
                        snap.permissions.available = true;
                        snap.permissions.busy = false;
                        snap.permissions.last_error = None;
                        snap.permissions.screencast_token_ids.clear();
                        snap.permissions != prev
                    });
                    return;
                }
                let Some(conn_id) = conn_id else {
                    self.abort_unavailable(state);
                    return;
                };
                self.revoke =
                    Some(RevokeInFlight { gen, pending_deletes: ids.len(), first_error: None });
                for id in ids {
                    dispatch_call(
                        conn_id,
                        dispatcher,
                        msg_delete("screencast", &id),
                        move |result| PermissionsAction::RevokeDeleteReply {
                            gen,
                            id: id.clone(),
                            result,
                        },
                    );
                }
            }
            PermissionsAction::RevokeDeleteReply { gen, id, result } => {
                let Some(revoke) = self.revoke.as_mut() else {
                    return;
                };
                if gen != self.op_gen || revoke.gen != gen {
                    return;
                }
                match result {
                    Ok(_) => {}
                    Err(err) if is_portal_not_found(&err) => {}
                    Err(err) => {
                        log::debug!("Delete(screencast, {id}) failed: {err}");
                        if is_service_unavailable(&err) {
                            self.abort_unavailable(state);
                            return;
                        }
                        if revoke.first_error.is_none() {
                            revoke.first_error =
                                Some(format!("Failed to revoke screen-share sessions: {err}"));
                        }
                    }
                }
                revoke.pending_deletes = revoke.pending_deletes.saturating_sub(1);
                if revoke.pending_deletes > 0 {
                    return;
                }
                let revoke = self.revoke.take().unwrap();
                if let Some(err_msg) = revoke.first_error {
                    if let Some(conn_id) = conn_id {
                        dispatch_call(conn_id, dispatcher, msg_list("screencast"), move |result| {
                            PermissionsAction::RevokeFallbackListReply {
                                gen,
                                err_msg: err_msg.clone(),
                                result,
                            }
                        });
                    } else {
                        self.mutation_active = false;
                        update_snapshot(
                            &state.snapshot,
                            state.wakeup_write_fd.as_deref(),
                            |snap| {
                                snap.permissions.busy = false;
                                snap.permissions.last_error = Some(err_msg);
                                true
                            },
                        );
                    }
                } else {
                    self.mutation_active = false;
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        let prev = snap.permissions.clone();
                        snap.permissions.initialized = true;
                        snap.permissions.available = true;
                        snap.permissions.busy = false;
                        snap.permissions.last_error = None;
                        snap.permissions.screencast_token_ids.clear();
                        snap.permissions != prev
                    });
                }
            }
            PermissionsAction::RevokeFallbackListReply { gen, err_msg, result } => {
                if gen != self.op_gen {
                    return;
                }
                self.mutation_active = false;
                let remaining = decode_list_result(result).ok();
                update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                    snap.permissions.busy = false;
                    snap.permissions.last_error = Some(err_msg);
                    if let Some(tokens) = remaining {
                        snap.permissions.screencast_token_ids = tokens;
                    }
                    true
                });
            }
            PermissionsAction::Command(_)
            | PermissionsAction::Signal(_)
            | PermissionsAction::Disconnected
            | PermissionsAction::Stop => {}
        }
    }

    pub(super) fn handle_signal(&self, state: &SessionState, msg: &Message) {
        if msg.kind != MessageType::Signal
            || msg.path() != Some(PERMISSION_STORE_PATH)
            || msg.interface() != Some(PERMISSION_STORE_IFACE)
            || msg.member() != Some("Changed")
        {
            return;
        }
        let [Value::String(table), Value::String(id), Value::Boolean(deleted), _data, perms_val] =
            msg.body()
        else {
            return;
        };
        let Ok(permissions) = decode_permissions_map(perms_val) else {
            return;
        };
        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            apply_changed_entry(&mut snap.permissions, table, id, *deleted, &permissions)
        });
    }

    pub(super) fn handle_disconnect(&mut self, state: &SessionState) {
        self.subscribed = false;
        self.reset_pending();
        set_busy(state, false);
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::dbus::{
            create_wakeup_pipe, new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot,
        },
        std::sync::Arc,
        tema_dbus::ReceivedMessage,
    };

    const TEST_CONN_ID: DbusConnectionId<SessionState> = DbusConnectionId::new(1);

    fn encode_permissions_map(entries: Vec<(&str, Vec<&str>)>) -> Value {
        Value::Array {
            elem_sig: "{sas}".to_string(),
            items: entries
                .into_iter()
                .map(|(app_id, perms)| {
                    Value::DictEntry(
                        Box::new(Value::String(app_id.to_string())),
                        Box::new(Value::string_array(
                            perms.into_iter().map(str::to_string).collect(),
                        )),
                    )
                })
                .collect(),
        }
    }

    fn make_state() -> SessionState {
        let (_read_fd, write_fd) = create_wakeup_pipe().unwrap();
        SessionState::new_for_test(
            new_shared_snapshot(DbusSnapshot::default()),
            Some(Arc::new(write_fd)),
        )
    }

    fn take_calls(
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Vec<(Message, tema_runner::Redispatcher<CallResult>)> {
        dispatcher
            .test_take_actions_for::<DbusAction, _>(TEST_CONN_ID)
            .into_iter()
            .filter_map(|action| match action {
                DbusAction::Call { msg, dispatch_to, .. } => Some((msg, dispatch_to)),
                _ => None,
            })
            .collect()
    }

    fn drain_actions(
        mgr: &mut PermissionsModel,
        state: &SessionState,
        conn_id: Option<DbusConnectionId<SessionState>>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        for perm_action in dispatcher.test_take_queued_actions::<PermissionsAction>() {
            mgr.handle_action(state, conn_id, dispatcher, perm_action);
        }
    }

    fn ok_msg(body: Vec<Value>) -> CallResult {
        let mut msg = Message::method_return(1, None);
        for v in body {
            msg.add_value(v);
        }
        Ok(ReceivedMessage { msg, fds: Vec::new() })
    }

    fn err_msg(name: &str, message: &str) -> CallResult {
        Err(DbusError::RemoteError { name: name.to_string(), message: message.to_string() })
    }

    #[test]
    fn encode_decode_standard_and_location_decisions() {
        for (category, decision, expected_encoded) in [
            (PermissionCategory::Camera, PermissionDecision::Allow, vec!["yes"]),
            (PermissionCategory::Camera, PermissionDecision::Ask, vec!["ask"]),
            (PermissionCategory::Camera, PermissionDecision::Deny, vec!["no"]),
            (PermissionCategory::Microphone, PermissionDecision::Allow, vec!["yes"]),
            (PermissionCategory::Notifications, PermissionDecision::Deny, vec!["no"]),
            (PermissionCategory::Background, PermissionDecision::Ask, vec!["ask"]),
            (PermissionCategory::Screenshot, PermissionDecision::Allow, vec!["yes"]),
            (PermissionCategory::Location, PermissionDecision::Allow, vec!["EXACT", "0"]),
            (PermissionCategory::Location, PermissionDecision::Deny, vec!["NONE", "0"]),
        ] {
            let encoded = encode_decision(category, decision);
            assert_eq!(encoded, expected_encoded);
            assert_eq!(decode_decision(category, &encoded), decision);
        }

        assert_eq!(
            decode_decision(PermissionCategory::Location, &["ASK".to_string(), "0".to_string()]),
            PermissionDecision::Deny
        );
        assert_eq!(
            decode_decision(PermissionCategory::Notifications, &["ask".to_string()]),
            PermissionDecision::Allow
        );

        // Additional Location accuracy levels decode as Allow; empty/unknown defaults.
        for accuracy in ["CITY", "STREET", "COUNTRY", "NEIGHBORHOOD"] {
            assert_eq!(
                decode_decision(
                    PermissionCategory::Location,
                    &[accuracy.to_string(), "123".to_string()],
                ),
                PermissionDecision::Allow
            );
        }
        assert_eq!(decode_decision(PermissionCategory::Location, &[]), PermissionDecision::Deny);
        assert_eq!(
            decode_decision(PermissionCategory::Location, &["".to_string()]),
            PermissionDecision::Deny
        );
        assert_eq!(decode_decision(PermissionCategory::Camera, &[]), PermissionDecision::Ask);
        assert_eq!(
            decode_decision(PermissionCategory::Camera, &["unknown".to_string()]),
            PermissionDecision::Ask
        );
    }

    #[test]
    fn apply_table_lookup_updates_category_and_camera_default() {
        let mut state = PermissionsState {
            entries: vec![
                AppPermissionEntry {
                    app_id: "org.example.Old".to_string(),
                    category: PermissionCategory::Camera,
                    decision: PermissionDecision::Allow,
                },
                AppPermissionEntry {
                    app_id: "org.example.MicApp".to_string(),
                    category: PermissionCategory::Microphone,
                    decision: PermissionDecision::Deny,
                },
            ],
            ..PermissionsState::default()
        };

        let camera_apps = HashMap::from([
            ("".to_string(), vec!["no".to_string()]),
            ("org.mozilla.firefox".to_string(), vec!["yes".to_string()]),
            ("com.obsproject.Studio".to_string(), vec!["ask".to_string()]),
        ]);
        apply_table_lookup(&mut state, PermissionCategory::Camera, &camera_apps);

        assert!(state.portal_camera_denied);
        assert_eq!(
            state.entries,
            vec![
                AppPermissionEntry {
                    app_id: "com.obsproject.Studio".to_string(),
                    category: PermissionCategory::Camera,
                    decision: PermissionDecision::Ask,
                },
                AppPermissionEntry {
                    app_id: "org.example.MicApp".to_string(),
                    category: PermissionCategory::Microphone,
                    decision: PermissionDecision::Deny,
                },
                AppPermissionEntry {
                    app_id: "org.mozilla.firefox".to_string(),
                    category: PermissionCategory::Camera,
                    decision: PermissionDecision::Allow,
                },
            ]
        );

        // Removing "" resets portal_camera_denied to false.
        let camera_apps_without_default =
            HashMap::from([("org.mozilla.firefox".to_string(), vec!["no".to_string()])]);
        apply_table_lookup(&mut state, PermissionCategory::Camera, &camera_apps_without_default);
        assert!(!state.portal_camera_denied);
        assert_eq!(
            state
                .entries
                .iter()
                .filter(|e| e.category == PermissionCategory::Camera)
                .collect::<Vec<_>>(),
            vec![&AppPermissionEntry {
                app_id: "org.mozilla.firefox".to_string(),
                category: PermissionCategory::Camera,
                decision: PermissionDecision::Deny,
            }]
        );
    }

    #[test]
    fn portal_not_found_detection_and_changed_entry_updates() {
        let not_found_err =
            DbusError::RemoteError { name: PORTAL_NOT_FOUND_ERROR.to_string(), message: "".into() };
        assert!(is_portal_not_found(&not_found_err));
        assert!(!is_service_unavailable(&not_found_err));

        let missing_svc_err = DbusError::RemoteError {
            name: "org.freedesktop.DBus.Error.ServiceUnknown".to_string(),
            message: "not provided".into(),
        };
        assert!(!is_portal_not_found(&missing_svc_err));
        assert!(is_service_unavailable(&missing_svc_err));

        let mut state = PermissionsState::default();
        assert!(apply_changed_entry(&mut state, "screencast", "tok-b", false, &HashMap::new()));
        assert!(apply_changed_entry(&mut state, "screencast", "tok-a", false, &HashMap::new()));
        assert!(!apply_changed_entry(&mut state, "screencast", "tok-a", false, &HashMap::new()));
        assert_eq!(state.screencast_token_ids, vec!["tok-a", "tok-b"]);

        assert!(apply_changed_entry(&mut state, "screencast", "tok-a", true, &HashMap::new()));
        assert_eq!(state.screencast_token_ids, vec!["tok-b"]);

        let loc_perms =
            HashMap::from([("org.gnome.Maps".to_string(), vec!["EXACT".into(), "0".into()])]);
        assert!(apply_changed_entry(&mut state, "location", "location", false, &loc_perms));
        assert_eq!(
            state.entries,
            vec![AppPermissionEntry {
                app_id: "org.gnome.Maps".to_string(),
                category: PermissionCategory::Location,
                decision: PermissionDecision::Allow,
            }]
        );
        assert!(apply_changed_entry(&mut state, "location", "location", true, &HashMap::new()));
        assert!(state.entries.is_empty());
    }

    #[test]
    fn refresh_fans_out_8_calls_installs_match_and_updates_snapshot() {
        let state = make_state();
        let mut dispatcher = Dispatcher::default();
        let mut mgr = PermissionsModel::default();

        mgr.handle_command(&state, Some(TEST_CONN_ID), &mut dispatcher, PermissionCommand::Refresh);
        let calls = take_calls(&mut dispatcher);
        // 1 AddMatch + 7 Lookup + 1 List
        assert_eq!(calls.len(), 9);
        assert_eq!(calls[0].0.member(), Some("AddMatch"));
        assert_eq!(calls[0].0.body(), &[Value::String(MATCH_PERMISSION_CHANGED.to_string())]);

        let lookup_count = calls
            .iter()
            .filter(|(m, _)| m.member() == Some("Lookup"))
            .count();
        let list_count = calls
            .iter()
            .filter(|(m, _)| m.member() == Some("List"))
            .count();
        assert_eq!(lookup_count, 7);
        assert_eq!(list_count, 1);

        // Snapshot is not initialized until all 8 calls complete.
        for (idx, (msg, dispatch_to)) in calls.into_iter().enumerate() {
            let reply = match msg.member() {
                Some("AddMatch") => ok_msg(vec![]),
                Some("Lookup") => {
                    let [Value::String(table), Value::String(id)] = msg.body() else {
                        panic!("unexpected Lookup body");
                    };
                    if table == "devices" && id == "camera" {
                        ok_msg(vec![
                            encode_permissions_map(vec![
                                ("", vec!["no"]),
                                ("org.mozilla.firefox", vec!["yes"]),
                            ]),
                            Value::Variant(Box::new(Value::Boolean(false))),
                        ])
                    } else {
                        err_msg(PORTAL_NOT_FOUND_ERROR, "missing")
                    }
                }
                Some("List") => ok_msg(vec![Value::string_array(vec![
                    "tok-b".to_string(),
                    "tok-a".to_string(),
                    "tok-b".to_string(),
                ])]),
                other => panic!("unexpected method {other:?}"),
            };
            dispatcher.redispatch_to(dispatch_to, reply);
            drain_actions(&mut mgr, &state, Some(TEST_CONN_ID), &mut dispatcher);
            if idx < 8 {
                assert!(!state.snapshot.lock().unwrap().permissions.initialized);
            }
        }

        let snap = state.snapshot.lock().unwrap();
        assert!(snap.permissions.initialized);
        assert!(snap.permissions.available);
        assert!(!snap.permissions.busy);
        assert!(snap.permissions.portal_camera_denied);
        assert_eq!(snap.permissions.screencast_token_ids, vec!["tok-a", "tok-b"]);
        assert_eq!(
            snap.permissions.entries,
            vec![AppPermissionEntry {
                app_id: "org.mozilla.firefox".to_string(),
                category: PermissionCategory::Camera,
                decision: PermissionDecision::Allow,
            }]
        );
        assert_eq!(snap.permissions.last_error, None);
    }

    #[test]
    fn refresh_service_unavailable_clears_state_and_ignores_remaining_replies() {
        let state = make_state();
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.permissions.available = true;
            snap.permissions.portal_camera_denied = true;
            snap.permissions.screencast_token_ids = vec!["tok".to_string()];
        });
        let mut dispatcher = Dispatcher::default();
        let mut mgr = PermissionsModel::default();

        mgr.handle_command(&state, Some(TEST_CONN_ID), &mut dispatcher, PermissionCommand::Refresh);
        let calls = take_calls(&mut dispatcher);
        let mut iter = calls.into_iter();
        let (_add_match, add_match_disp) = iter.next().unwrap();
        dispatcher.redispatch_to(add_match_disp, ok_msg(vec![]));
        drain_actions(&mut mgr, &state, Some(TEST_CONN_ID), &mut dispatcher);

        // First lookup fails with ServiceUnknown -> immediately unavailable.
        let (_first_lookup, first_disp) = iter.next().unwrap();
        dispatcher.redispatch_to(
            first_disp,
            err_msg("org.freedesktop.DBus.Error.ServiceUnknown", "no service"),
        );
        drain_actions(&mut mgr, &state, Some(TEST_CONN_ID), &mut dispatcher);
        {
            let snap = state.snapshot.lock().unwrap();
            assert!(snap.permissions.initialized);
            assert!(!snap.permissions.available);
            assert!(!snap.permissions.portal_camera_denied);
            assert!(snap.permissions.screencast_token_ids.is_empty());
        }

        // Remaining replies from the aborted refresh are ignored.
        for (msg, disp) in iter {
            let reply = if msg.member() == Some("List") {
                ok_msg(vec![Value::string_array(vec!["late".to_string()])])
            } else {
                ok_msg(vec![
                    encode_permissions_map(vec![("org.example.App", vec!["yes"])]),
                    Value::Variant(Box::new(Value::Boolean(false))),
                ])
            };
            dispatcher.redispatch_to(disp, reply);
            drain_actions(&mut mgr, &state, Some(TEST_CONN_ID), &mut dispatcher);
        }
        let snap = state.snapshot.lock().unwrap();
        assert!(!snap.permissions.available);
        assert!(snap.permissions.entries.is_empty());
        assert!(snap.permissions.screencast_token_ids.is_empty());
    }

    #[test]
    fn set_app_permission_location_ask_uses_delete_permission_and_others_use_set_permission() {
        let state = make_state();
        let mut dispatcher = Dispatcher::default();
        let mut mgr = PermissionsModel::default();
        mgr.subscribed = true;

        // (Location, Ask) -> DeletePermission(sss)
        mgr.handle_command(
            &state,
            Some(TEST_CONN_ID),
            &mut dispatcher,
            PermissionCommand::SetAppPermission {
                app_id: "org.gnome.Maps".to_string(),
                category: PermissionCategory::Location,
                decision: PermissionDecision::Ask,
            },
        );
        assert!(state.snapshot.lock().unwrap().permissions.busy);
        let mut calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        let (msg, disp) = calls.pop().unwrap();
        assert_eq!(msg.member(), Some("DeletePermission"));
        assert_eq!(
            msg.body(),
            &[
                Value::String("location".to_string()),
                Value::String("location".to_string()),
                Value::String("org.gnome.Maps".to_string()),
            ]
        );
        dispatcher.redispatch_to(disp, err_msg(PORTAL_NOT_FOUND_ERROR, "not found"));
        drain_actions(&mut mgr, &state, Some(TEST_CONN_ID), &mut dispatcher);

        // Triggers post-write Lookup(location, location); simulate Lookup failure -> optimistic removal.
        let mut calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        let (lookup_msg, lookup_disp) = calls.pop().unwrap();
        assert_eq!(lookup_msg.member(), Some("Lookup"));
        dispatcher.redispatch_to(lookup_disp, err_msg("org.freedesktop.DBus.Error.Failed", "oops"));
        drain_actions(&mut mgr, &state, Some(TEST_CONN_ID), &mut dispatcher);
        assert!(!state.snapshot.lock().unwrap().permissions.busy);
        assert!(state
            .snapshot
            .lock()
            .unwrap()
            .permissions
            .entries
            .is_empty());

        // (Location, Allow) -> SetPermission(sbssas)
        mgr.handle_command(
            &state,
            Some(TEST_CONN_ID),
            &mut dispatcher,
            PermissionCommand::SetAppPermission {
                app_id: "org.gnome.Maps".to_string(),
                category: PermissionCategory::Location,
                decision: PermissionDecision::Allow,
            },
        );
        let mut calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        let (msg, disp) = calls.pop().unwrap();
        assert_eq!(msg.member(), Some("SetPermission"));
        assert_eq!(
            msg.body(),
            &[
                Value::String("location".to_string()),
                Value::Boolean(true),
                Value::String("location".to_string()),
                Value::String("org.gnome.Maps".to_string()),
                Value::string_array(vec!["EXACT".to_string(), "0".to_string()]),
            ]
        );
        dispatcher.redispatch_to(disp, ok_msg(vec![]));
        drain_actions(&mut mgr, &state, Some(TEST_CONN_ID), &mut dispatcher);

        let mut calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        let (_lookup_msg, lookup_disp) = calls.pop().unwrap();
        dispatcher.redispatch_to(
            lookup_disp,
            ok_msg(vec![
                encode_permissions_map(vec![("org.gnome.Maps", vec!["EXACT", "0"])]),
                Value::Variant(Box::new(Value::Boolean(false))),
            ]),
        );
        drain_actions(&mut mgr, &state, Some(TEST_CONN_ID), &mut dispatcher);
        assert_eq!(
            state.snapshot.lock().unwrap().permissions.entries,
            vec![AppPermissionEntry {
                app_id: "org.gnome.Maps".to_string(),
                category: PermissionCategory::Location,
                decision: PermissionDecision::Allow,
            }]
        );

        // (Camera, Ask) -> SetPermission(sbssas), NOT DeletePermission
        mgr.handle_command(
            &state,
            Some(TEST_CONN_ID),
            &mut dispatcher,
            PermissionCommand::SetAppPermission {
                app_id: "com.obsproject.Studio".to_string(),
                category: PermissionCategory::Camera,
                decision: PermissionDecision::Ask,
            },
        );
        let mut calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        let (msg, _disp) = calls.pop().unwrap();
        assert_eq!(msg.member(), Some("SetPermission"));
        assert_eq!(
            msg.body(),
            &[
                Value::String("devices".to_string()),
                Value::Boolean(true),
                Value::String("camera".to_string()),
                Value::String("com.obsproject.Studio".to_string()),
                Value::string_array(vec!["ask".to_string()]),
            ]
        );
    }

    #[test]
    fn set_portal_camera_denied_and_revoke_screencast_tokens_behaviors() {
        let state = make_state();
        let mut dispatcher = Dispatcher::default();
        let mut mgr = PermissionsModel::default();
        mgr.subscribed = true;

        mgr.handle_command(
            &state,
            Some(TEST_CONN_ID),
            &mut dispatcher,
            PermissionCommand::SetPortalCameraDenied(true),
        );
        let mut calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        let (msg, disp) = calls.pop().unwrap();
        assert_eq!(msg.member(), Some("SetPermission"));
        assert_eq!(
            msg.body(),
            &[
                Value::String("devices".to_string()),
                Value::Boolean(true),
                Value::String("camera".to_string()),
                Value::String("".to_string()),
                Value::string_array(vec!["no".to_string()]),
            ]
        );
        dispatcher.redispatch_to(disp, ok_msg(vec![]));
        drain_actions(&mut mgr, &state, Some(TEST_CONN_ID), &mut dispatcher);
        assert!(
            state
                .snapshot
                .lock()
                .unwrap()
                .permissions
                .portal_camera_denied
        );
        assert!(!state.snapshot.lock().unwrap().permissions.busy);

        // RevokeScreencastTokens: 2 tokens, one Delete fails -> re-lists remaining tokens.
        mgr.handle_command(
            &state,
            Some(TEST_CONN_ID),
            &mut dispatcher,
            PermissionCommand::RevokeScreencastTokens,
        );
        let mut calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        let (list_msg, list_disp) = calls.pop().unwrap();
        assert_eq!(list_msg.member(), Some("List"));
        dispatcher.redispatch_to(
            list_disp,
            ok_msg(vec![Value::string_array(vec!["tok-1".to_string(), "tok-2".to_string()])]),
        );
        drain_actions(&mut mgr, &state, Some(TEST_CONN_ID), &mut dispatcher);

        let del_calls = take_calls(&mut dispatcher);
        assert_eq!(del_calls.len(), 2);
        for (idx, (msg, disp)) in del_calls.into_iter().enumerate() {
            assert_eq!(msg.member(), Some("Delete"));
            if idx == 0 {
                dispatcher.redispatch_to(disp, ok_msg(vec![]));
            } else {
                dispatcher
                    .redispatch_to(disp, err_msg("org.freedesktop.DBus.Error.Failed", "busy"));
            }
            drain_actions(&mut mgr, &state, Some(TEST_CONN_ID), &mut dispatcher);
        }

        // Fallback List("screencast") runs to reflect remaining tokens.
        let mut calls = take_calls(&mut dispatcher);
        assert_eq!(calls.len(), 1);
        let (relist_msg, relist_disp) = calls.pop().unwrap();
        assert_eq!(relist_msg.member(), Some("List"));
        dispatcher.redispatch_to(
            relist_disp,
            ok_msg(vec![Value::string_array(vec!["tok-2".to_string()])]),
        );
        drain_actions(&mut mgr, &state, Some(TEST_CONN_ID), &mut dispatcher);

        let snap = state.snapshot.lock().unwrap();
        assert!(!snap.permissions.busy);
        assert_eq!(snap.permissions.screencast_token_ids, vec!["tok-2"]);
        assert!(snap
            .permissions
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("Failed to revoke screen-share sessions")));
    }

    #[test]
    fn handle_signal_decodes_changed_and_disconnect_clears_busy() {
        let state = make_state();
        let mut dispatcher = Dispatcher::default();
        let mut mgr = PermissionsModel::default();

        // Wrong path/interface ignored.
        let wrong = Message::signal("/wrong", PERMISSION_STORE_IFACE, "Changed")
            .with_sender(":1.99")
            .arg("screencast")
            .arg("tok-x")
            .arg(false)
            .arg(Value::Variant(Box::new(Value::Boolean(false))))
            .arg(encode_permissions_map(vec![]));
        mgr.handle_signal(&state, &wrong);
        assert!(state
            .snapshot
            .lock()
            .unwrap()
            .permissions
            .screencast_token_ids
            .is_empty());

        // Valid Changed signal with unique sender name applies update.
        let sig = Message::signal(PERMISSION_STORE_PATH, PERMISSION_STORE_IFACE, "Changed")
            .with_sender(":1.42")
            .arg("devices")
            .arg("camera")
            .arg(false)
            .arg(Value::Variant(Box::new(Value::Boolean(false))))
            .arg(encode_permissions_map(vec![
                ("", vec!["no"]),
                ("org.mozilla.firefox", vec!["yes"]),
            ]));
        mgr.handle_signal(&state, &sig);
        {
            let snap = state.snapshot.lock().unwrap();
            assert!(snap.permissions.initialized);
            assert!(snap.permissions.available);
            assert!(snap.permissions.portal_camera_denied);
            assert_eq!(
                snap.permissions.entries,
                vec![AppPermissionEntry {
                    app_id: "org.mozilla.firefox".to_string(),
                    category: PermissionCategory::Camera,
                    decision: PermissionDecision::Allow,
                }]
            );
        }

        // Handle command without conn_id marks unavailable.
        mgr.subscribed = true;
        mgr.handle_command(&state, None, &mut dispatcher, PermissionCommand::Refresh);
        assert!(!mgr.subscribed);
        assert!(!state.snapshot.lock().unwrap().permissions.available);
        assert!(state
            .snapshot
            .lock()
            .unwrap()
            .permissions
            .entries
            .is_empty());

        // Disconnect clears busy and resets subscribed.
        mgr.subscribed = true;
        with_snapshot_mut_for_test(&state.snapshot, |snap| {
            snap.permissions.busy = true;
        });
        mgr.handle_disconnect(&state);
        assert!(!mgr.subscribed);
        assert!(!state.snapshot.lock().unwrap().permissions.busy);
    }
}
