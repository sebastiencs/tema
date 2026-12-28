use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
};

use zbus::{Connection, MatchRule, OwnedVariant};

use super::{update_snapshot, DbusSnapshot};

pub const PERMISSION_STORE_DEST: &str = "org.freedesktop.impl.portal.PermissionStore";
pub const PERMISSION_STORE_PATH: &str = "/org/freedesktop/impl/portal/PermissionStore";
pub const PERMISSION_STORE_IFACE: &str = "org.freedesktop.impl.portal.PermissionStore";

const PORTAL_NOT_FOUND_ERROR: &str = "org.freedesktop.portal.Error.NotFound";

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

fn is_portal_not_found(err: &zbus::Error) -> bool {
    matches!(
        err,
        zbus::Error::MethodError(name, _, _) if name.as_str() == PORTAL_NOT_FOUND_ERROR
    )
}

fn is_service_unavailable(err: &zbus::Error) -> bool {
    matches!(
        err,
        zbus::Error::MethodError(name, _, _)
            if matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.ServiceUnknown"
                    | "org.freedesktop.DBus.Error.NameHasNoOwner"
            )
    )
}

/// Subscribes to `org.freedesktop.impl.portal.PermissionStore.Changed` signals on `conn`.
pub(super) async fn setup_changed_stream(conn: &Connection) -> Option<zbus::MessageStream> {
    let rule = match MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(PERMISSION_STORE_DEST)
        .path(PERMISSION_STORE_PATH)
        .interface(PERMISSION_STORE_IFACE)
        .member("Changed")
        .build()
    {
        Ok(rule) => rule,
        Err(err) => {
            log::debug!("permission store Changed match rule failed: {err}");
            return None;
        }
    };
    match zbus::MessageStream::for_match_rule(rule, conn, None).await {
        Ok(stream) => Some(stream),
        Err(err) => {
            log::debug!("permission store Changed stream failed: {err}");
            None
        }
    }
}

async fn lookup_table(
    conn: &Connection,
    table: &str,
    id: &str,
) -> Result<HashMap<String, Vec<String>>, zbus::Error> {
    match conn
        .call_method(
            Some(PERMISSION_STORE_DEST),
            PERMISSION_STORE_PATH,
            Some(PERMISSION_STORE_IFACE),
            "Lookup",
            &(table, id),
        )
        .await
    {
        Ok(reply) => {
            let (apps, _data): (HashMap<String, Vec<String>>, OwnedVariant) =
                reply.body().deserialize()?;
            Ok(apps)
        }
        Err(err) if is_portal_not_found(&err) => Ok(HashMap::new()),
        Err(err) => Err(err),
    }
}

async fn list_table(conn: &Connection, table: &str) -> Result<Vec<String>, zbus::Error> {
    match conn
        .call_method(
            Some(PERMISSION_STORE_DEST),
            PERMISSION_STORE_PATH,
            Some(PERMISSION_STORE_IFACE),
            "List",
            &(table,),
        )
        .await
    {
        Ok(reply) => {
            let mut ids: Vec<String> = reply.body().deserialize()?;
            ids.sort();
            ids.dedup();
            Ok(ids)
        }
        Err(err) if is_portal_not_found(&err) => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

fn mark_unavailable(snapshot: &Arc<Mutex<DbusSnapshot>>, wakeup_fd: Option<&OwnedFd>) {
    update_snapshot(snapshot, wakeup_fd, |snap| {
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

fn set_busy(snapshot: &Arc<Mutex<DbusSnapshot>>, wakeup_fd: Option<&OwnedFd>, busy: bool) {
    update_snapshot(snapshot, wakeup_fd, |snap| {
        if snap.permissions.busy != busy {
            snap.permissions.busy = busy;
            true
        } else {
            false
        }
    });
}

fn record_op_error(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_fd: Option<&OwnedFd>,
    err: &zbus::Error,
    context: &str,
) {
    if is_service_unavailable(err) {
        mark_unavailable(snapshot, wakeup_fd);
        return;
    }
    let msg = format!("{context}: {err}");
    update_snapshot(snapshot, wakeup_fd, |snap| {
        snap.permissions.busy = false;
        snap.permissions.last_error = Some(msg);
        true
    });
}

/// Refreshes all tracked permission categories and saved screencast token IDs.
pub(super) async fn refresh_all(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_fd: Option<&OwnedFd>,
) {
    let mut next_state = PermissionsState {
        initialized: true,
        available: true,
        busy: false,
        ..PermissionsState::default()
    };

    for &category in PermissionCategory::ALL {
        let (table, id) = category.table_and_id();
        match lookup_table(conn, table, id).await {
            Ok(apps) => apply_table_lookup(&mut next_state, category, &apps),
            Err(err) => {
                if is_service_unavailable(&err) {
                    mark_unavailable(snapshot, wakeup_fd);
                    return;
                }
                log::debug!("permission store lookup {table}/{id} failed: {err}");
                next_state.last_error =
                    Some(format!("Failed to read {table}/{id} permissions: {err}"));
            }
        }
    }

    match list_table(conn, "screencast").await {
        Ok(ids) => {
            next_state.screencast_token_ids = ids;
        }
        Err(err) => {
            if is_service_unavailable(&err) {
                mark_unavailable(snapshot, wakeup_fd);
                return;
            }
            log::debug!("permission store list screencast failed: {err}");
            next_state.last_error =
                Some(format!("Failed to list saved screen-share sessions: {err}"));
        }
    }

    update_snapshot(snapshot, wakeup_fd, |snap| {
        let changed = snap.permissions != next_state;
        snap.permissions = next_state;
        changed
    });
}

async fn set_app_permission(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_fd: Option<&OwnedFd>,
    app_id: String,
    category: PermissionCategory,
    decision: PermissionDecision,
) {
    set_busy(snapshot, wakeup_fd, true);
    let (table, id) = category.table_and_id();
    let is_location_ask =
        category == PermissionCategory::Location && decision == PermissionDecision::Ask;

    if is_location_ask {
        match conn
            .call_method(
                Some(PERMISSION_STORE_DEST),
                PERMISSION_STORE_PATH,
                Some(PERMISSION_STORE_IFACE),
                "DeletePermission",
                &(table, id, app_id.as_str()),
            )
            .await
        {
            Ok(_) => {}
            Err(err) if is_portal_not_found(&err) => {}
            Err(err) => {
                log::debug!("DeletePermission({table}, {id}, {app_id}) failed: {err}");
                record_op_error(snapshot, wakeup_fd, &err, "Failed to update app permission");
                return;
            }
        }
    } else {
        let encoded = encode_decision(category, decision);
        if let Err(err) = conn
            .call_method(
                Some(PERMISSION_STORE_DEST),
                PERMISSION_STORE_PATH,
                Some(PERMISSION_STORE_IFACE),
                "SetPermission",
                &(table, true, id, app_id.as_str(), encoded),
            )
            .await
        {
            log::debug!("SetPermission({table}, {id}, {app_id}) failed: {err}");
            record_op_error(snapshot, wakeup_fd, &err, "Failed to update app permission");
            return;
        }
    }

    let lookup_res = lookup_table(conn, table, id).await;
    update_snapshot(snapshot, wakeup_fd, |snap| {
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
                        a.app_id
                            .cmp(&b.app_id)
                            .then_with(|| a.category.sort_rank().cmp(&b.category.sort_rank()))
                    });
                }
            }
        }
        snap.permissions != prev
    });
}

async fn set_portal_camera_denied(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_fd: Option<&OwnedFd>,
    denied: bool,
) {
    set_busy(snapshot, wakeup_fd, true);
    let perms = if denied { vec!["no".to_string()] } else { vec!["yes".to_string()] };

    if let Err(err) = conn
        .call_method(
            Some(PERMISSION_STORE_DEST),
            PERMISSION_STORE_PATH,
            Some(PERMISSION_STORE_IFACE),
            "SetPermission",
            &("devices", true, "camera", "", perms),
        )
        .await
    {
        log::debug!("SetPermission(devices, camera, \"\") failed: {err}");
        record_op_error(snapshot, wakeup_fd, &err, "Failed to update portal camera permission");
        return;
    }

    update_snapshot(snapshot, wakeup_fd, |snap| {
        let prev = snap.permissions.clone();
        snap.permissions.initialized = true;
        snap.permissions.available = true;
        snap.permissions.busy = false;
        snap.permissions.last_error = None;
        snap.permissions.portal_camera_denied = denied;
        snap.permissions != prev
    });
}

async fn revoke_screencast_tokens(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_fd: Option<&OwnedFd>,
) {
    set_busy(snapshot, wakeup_fd, true);
    let ids = match list_table(conn, "screencast").await {
        Ok(ids) => ids,
        Err(err) => {
            log::debug!("List(screencast) failed: {err}");
            record_op_error(
                snapshot,
                wakeup_fd,
                &err,
                "Failed to list saved screen-share sessions",
            );
            return;
        }
    };

    for id in &ids {
        match conn
            .call_method(
                Some(PERMISSION_STORE_DEST),
                PERMISSION_STORE_PATH,
                Some(PERMISSION_STORE_IFACE),
                "Delete",
                &("screencast", id.as_str()),
            )
            .await
        {
            Ok(_) => {}
            Err(err) if is_portal_not_found(&err) => {}
            Err(err) => {
                log::debug!("Delete(screencast, {id}) failed: {err}");
                if is_service_unavailable(&err) {
                    mark_unavailable(snapshot, wakeup_fd);
                    return;
                }
                let remaining = list_table(conn, "screencast").await.ok();
                let msg = format!("Failed to revoke screen-share sessions: {err}");
                update_snapshot(snapshot, wakeup_fd, |snap| {
                    snap.permissions.busy = false;
                    snap.permissions.last_error = Some(msg);
                    if let Some(tokens) = remaining {
                        snap.permissions.screencast_token_ids = tokens;
                    }
                    true
                });
                return;
            }
        }
    }

    update_snapshot(snapshot, wakeup_fd, |snap| {
        let prev = snap.permissions.clone();
        snap.permissions.initialized = true;
        snap.permissions.available = true;
        snap.permissions.busy = false;
        snap.permissions.last_error = None;
        snap.permissions.screencast_token_ids.clear();
        snap.permissions != prev
    });
}

/// Executes a [`PermissionCommand`] against the session-bus PermissionStore.
pub(super) async fn handle_command(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_fd: Option<&OwnedFd>,
    cmd: PermissionCommand,
) {
    match cmd {
        PermissionCommand::Refresh => refresh_all(conn, snapshot, wakeup_fd).await,
        PermissionCommand::SetAppPermission { app_id, category, decision } => {
            set_app_permission(conn, snapshot, wakeup_fd, app_id, category, decision).await;
        }
        PermissionCommand::SetPortalCameraDenied(denied) => {
            set_portal_camera_denied(conn, snapshot, wakeup_fd, denied).await;
        }
        PermissionCommand::RevokeScreencastTokens => {
            revoke_screencast_tokens(conn, snapshot, wakeup_fd).await;
        }
    }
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

/// Applies a `PermissionStore.Changed` signal message to `snapshot.permissions` and wakes the UI.
pub(super) fn apply_changed_signal(
    msg: zbus::Message,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_fd: Option<&OwnedFd>,
) {
    let Ok((table, id, deleted, _data, permissions)) =
        msg.body()
            .deserialize::<(String, String, bool, OwnedVariant, HashMap<String, Vec<String>>)>()
    else {
        return;
    };
    update_snapshot(snapshot, wakeup_fd, |snap| {
        apply_changed_entry(&mut snap.permissions, &table, &id, deleted, &permissions)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let dummy_msg = zbus::Message::method_call("/test", "Ping")
            .build(&())
            .expect("valid dummy message");
        let not_found_name =
            zbus::names::OwnedErrorName::try_from("org.freedesktop.portal.Error.NotFound").unwrap();
        let not_found_err = zbus::Error::MethodError(not_found_name, None, dummy_msg.clone());
        assert!(is_portal_not_found(&not_found_err));
        assert!(!is_service_unavailable(&not_found_err));

        let missing_svc_name =
            zbus::names::OwnedErrorName::try_from("org.freedesktop.DBus.Error.ServiceUnknown")
                .unwrap();
        let missing_svc_err = zbus::Error::MethodError(missing_svc_name, None, dummy_msg);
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
}
