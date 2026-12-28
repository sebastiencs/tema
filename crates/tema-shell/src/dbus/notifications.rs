use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
    time::Instant,
};

use zbus::{
    fdo::{RequestNameFlags, RequestNameReply},
    object_server::{InterfaceRef, SignalEmitter},
    Connection, OwnedVariant,
};

use {
    super::{update_snapshot, DbusSnapshot},
    crate::notifications::{
        extract_hints, parse_action_pairs, NotificationCommand, CLOSE_REASON_CLOSED,
        CLOSE_REASON_DISMISSED,
    },
};

const NOTIFICATIONS_IFACE: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";

struct NotificationsServer {
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl NotificationsServer {
    fn get_capabilities(&self) -> Vec<String> {
        vec![
            "body".to_string(),
            "actions".to_string(),
            "icon-static".to_string(),
            "persistence".to_string(),
        ]
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        ("tema-shell".to_string(), "tema".to_string(), "0.1.0".to_string(), "1.2".to_string())
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        expire_timeout: i32,
    ) -> u32 {
        let (urgency, resident, suppress_sound, icon_rgba) = extract_hints(&hints, &app_icon);
        let parsed_actions = parse_action_pairs(&actions);
        let now = Instant::now();
        let mut assigned_id = 0;
        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            assigned_id = snap.notifications.push_or_replace_with_sound(
                replaces_id,
                app_name,
                summary,
                body,
                urgency,
                resident,
                parsed_actions,
                icon_rgba,
                expire_timeout,
                suppress_sound,
                now,
            );
            true
        });
        assigned_id
    }

    async fn close_notification(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        id: u32,
    ) {
        let mut removed = false;
        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            removed = snap.notifications.dismiss_external(id);
            removed
        });
        if removed {
            if let Err(err) = Self::notification_closed(&emitter, id, CLOSE_REASON_CLOSED).await {
                log::debug!("failed to emit NotificationClosed({id}): {err}");
            }
        }
    }

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn action_invoked(
        emitter: &SignalEmitter<'_>,
        id: u32,
        action_key: &str,
    ) -> zbus::Result<()>;
}

pub(super) async fn setup_notifications(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
) {
    let server = NotificationsServer { snapshot: Arc::clone(snapshot), wakeup_write_fd };
    if let Err(err) = conn.object_server().at(NOTIFICATIONS_PATH, server).await {
        log::warn!("failed to export {NOTIFICATIONS_PATH}: {err}");
        return;
    }
    match conn
        .request_name_with_flags(
            NOTIFICATIONS_IFACE,
            RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::DO_NOT_QUEUE,
        )
        .await
    {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {}
        Ok(reply) => {
            log::warn!("did not acquire {NOTIFICATIONS_IFACE}: {reply:?}");
        }
        Err(err) => {
            log::warn!("failed to acquire {NOTIFICATIONS_IFACE}: {err}");
        }
    }
}

async fn notifications_iface_ref(
    session_conn: Option<&Connection>,
) -> Option<InterfaceRef<NotificationsServer>> {
    let conn = session_conn?;
    match conn
        .object_server()
        .interface::<_, NotificationsServer>(NOTIFICATIONS_PATH)
        .await
    {
        Ok(iface_ref) => Some(iface_ref),
        Err(err) => {
            log::debug!("notifications interface lookup failed: {err}");
            None
        }
    }
}

async fn emit_notification_closed(session_conn: Option<&Connection>, id: u32, reason: u32) {
    let Some(iface_ref) = notifications_iface_ref(session_conn).await else {
        return;
    };
    if let Err(err) =
        NotificationsServer::notification_closed(iface_ref.signal_emitter(), id, reason).await
    {
        log::debug!("failed to emit NotificationClosed({id}, {reason}): {err}");
    }
}

async fn emit_action_invoked(session_conn: Option<&Connection>, id: u32, action_key: &str) {
    let Some(iface_ref) = notifications_iface_ref(session_conn).await else {
        return;
    };
    if let Err(err) =
        NotificationsServer::action_invoked(iface_ref.signal_emitter(), id, action_key).await
    {
        log::debug!("failed to emit ActionInvoked({id}, {action_key}): {err}");
    }
}

pub(super) async fn handle_notification_command(
    session_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    cmd: NotificationCommand,
) {
    match cmd {
        NotificationCommand::Dismiss { id, reason } => {
            let mut removed = false;
            let mut was_internal = false;
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                was_internal = snap.notifications.is_internal(id);
                removed = snap.notifications.dismiss(id);
                removed
            });
            if removed && !was_internal {
                emit_notification_closed(session_conn, id, reason).await;
            }
        }
        NotificationCommand::EmitClosed { id, reason } => {
            emit_notification_closed(session_conn, id, reason).await;
        }
        NotificationCommand::InvokeAction { id, action_key } => {
            let mut matched = false;
            let mut should_dismiss = false;
            let mut was_internal = false;
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                was_internal = snap.notifications.is_internal(id);
                if let Some(notif) = snap.notifications.active.iter().find(|n| n.id == id) {
                    matched = true;
                    should_dismiss = !notif.resident;
                }
                if should_dismiss {
                    snap.notifications.dismiss(id)
                } else {
                    false
                }
            });
            if matched && !was_internal {
                emit_action_invoked(session_conn, id, &action_key).await;
            }
            if should_dismiss && !was_internal {
                emit_notification_closed(session_conn, id, CLOSE_REASON_DISMISSED).await;
            }
        }
        NotificationCommand::SetDnd(dnd) => {
            let mut pruned_ids = Vec::new();
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let (changed, pruned) = snap.notifications.set_dnd(dnd);
                pruned_ids = pruned;
                changed
            });
            for id in pruned_ids {
                emit_notification_closed(session_conn, id, CLOSE_REASON_CLOSED).await;
            }
        }
        NotificationCommand::ToggleDnd => {
            let mut pruned_ids = Vec::new();
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let next_dnd = !snap.notifications.dnd;
                let (changed, pruned) = snap.notifications.set_dnd(next_dnd);
                pruned_ids = pruned;
                changed
            });
            for id in pruned_ids {
                emit_notification_closed(session_conn, id, CLOSE_REASON_CLOSED).await;
            }
        }
        NotificationCommand::ClearHistory => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.notifications.history.is_empty() {
                    false
                } else {
                    snap.notifications.history.clear();
                    true
                }
            });
        }
        NotificationCommand::SetPolicy(policy) => {
            let mut pruned_ids = Vec::new();
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let (changed, pruned) = snap.notifications.set_policy(policy);
                pruned_ids = pruned;
                changed
            });
            for id in pruned_ids {
                emit_notification_closed(session_conn, id, CLOSE_REASON_CLOSED).await;
            }
        }
        NotificationCommand::SetFullscreen(fullscreen) => {
            let mut pruned_ids = Vec::new();
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                let (changed, pruned) = snap.notifications.set_fullscreen(fullscreen);
                pruned_ids = pruned;
                changed
            });
            for id in pruned_ids {
                emit_notification_closed(session_conn, id, CLOSE_REASON_CLOSED).await;
            }
        }
        NotificationCommand::SendTest => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                snap.notifications.push_test(Instant::now());
                true
            });
        }
    }
}
