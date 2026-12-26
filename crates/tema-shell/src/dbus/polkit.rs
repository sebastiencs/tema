use std::{
    collections::HashMap,
    ffi::CStr,
    os::{fd::OwnedFd, raw::c_char},
    ptr,
    sync::{Arc, Mutex},
};

use zbus::Connection;

use {
    super::{update_snapshot, DbusSnapshot},
    crate::{
        pam::current_username,
        polkit::{
            find_helper_binary, resolve_session_id, PolkitCommand, PolkitHelperEvent,
            PolkitHelperSession, PolkitPrompt, PolkitRequest,
        },
    },
};

/// PolicyKit D-Bus destination service name.
pub const POLKIT_DEST: &str = "org.freedesktop.PolicyKit1";

/// PolicyKit Authority D-Bus object path.
pub const POLKIT_AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";

/// PolicyKit Authority D-Bus interface name.
pub const POLKIT_AUTHORITY_IFACE: &str = "org.freedesktop.PolicyKit1.Authority";

/// Object path where `tema-shell` exports `org.freedesktop.PolicyKit1.AuthenticationAgent`.
pub const POLKIT_AGENT_PATH: &str = "/org/tema/PolkitAgent";

/// D-Bus error returned by the Polkit AuthenticationAgent interface.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error", impl_display = true)]
pub enum PolkitError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Cancelled(String),
    Failed(String),
}

pub(super) type PendingPolkitMap =
    Arc<Mutex<HashMap<String, async_channel::Sender<Result<(), PolkitError>>>>>;

pub(super) type ActivePolkitHelpers = Arc<Mutex<HashMap<String, PolkitHelperSession>>>;

struct PolkitAgent {
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    pending: PendingPolkitMap,
    helpers: ActivePolkitHelpers,
    helper_tx: async_channel::Sender<(String, u64, PolkitHelperEvent)>,
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl PolkitAgent {
    async fn begin_authentication(
        &self,
        action_id: String,
        message: String,
        icon_name: String,
        details: HashMap<String, String>,
        cookie: String,
        identities: Vec<(String, HashMap<String, zbus::OwnedVariant>)>,
    ) -> Result<(), PolkitError> {
        let _ = (icon_name, details);
        let username = resolve_identity_username(&identities);
        let request = PolkitRequest {
            cookie: cookie.clone(),
            action_id,
            message,
            username: username.clone(),
        };

        let (tx, rx) = async_channel::bounded(1);
        let prev_tx = {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(cookie.clone(), tx.clone())
        };
        if let Some(old_tx) = prev_tx {
            let _ = old_tx.try_send(Err(PolkitError::Cancelled(
                "Replaced by new authentication request".to_string(),
            )));
        }

        if let Some(old) = self
            .helpers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&cookie)
        {
            old.cancel();
        }

        update_snapshot(&self.snapshot, self.wakeup_write_fd.as_deref(), |snap| {
            snap.polkit.active = Some(request);
            snap.polkit.prompt = None;
            snap.polkit.info_message = None;
            snap.polkit.last_error = None;
            true
        });

        spawn_and_insert_polkit_session(
            &self.helpers,
            &self.snapshot,
            self.wakeup_write_fd.as_deref(),
            &self.helper_tx,
            &username,
            &cookie,
            None,
        );

        let result = rx.recv().await.unwrap_or_else(|_| {
            Err(PolkitError::Cancelled("Authentication agent shutting down".to_string()))
        });

        {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = guard.get(&cookie) {
                if existing.same_channel(&tx) {
                    guard.remove(&cookie);
                }
            }
        }

        result
    }

    async fn cancel_authentication(&self, cookie: String) -> Result<(), PolkitError> {
        resolve_pending_polkit(
            &self.pending,
            &self.helpers,
            &self.snapshot,
            self.wakeup_write_fd.as_deref(),
            &cookie,
            Err(PolkitError::Cancelled("Cancelled by polkitd".to_string())),
        );
        Ok(())
    }
}

pub(super) fn extract_unix_user_uid(
    identities: &[(String, HashMap<String, zbus::OwnedVariant>)],
) -> Option<u32> {
    identities.iter().find_map(|(kind, props)| {
        if kind == "unix-user" {
            props.get("uid").and_then(|v| u32::try_from(v).ok())
        } else {
            None
        }
    })
}

fn username_for_uid(uid: u32) -> Option<String> {
    let initial = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut buf_len = if initial > 0 { (initial as usize).clamp(1024, 16384) } else { 4096 };

    loop {
        let mut buf = vec![0u8; buf_len];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result: *mut libc::passwd = ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid as libc::uid_t,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if !result.is_null() {
                let pwd = unsafe { pwd.assume_init() };
                if !pwd.pw_name.is_null() {
                    let name = unsafe { CStr::from_ptr(pwd.pw_name) }
                        .to_string_lossy()
                        .into_owned();
                    if !name.is_empty() {
                        return Some(name);
                    }
                }
            }
            return None;
        }
        if rc == libc::ERANGE && buf_len < 65536 {
            buf_len *= 2;
            continue;
        }
        return None;
    }
}

pub(super) fn resolve_identity_username(
    identities: &[(String, HashMap<String, zbus::OwnedVariant>)],
) -> String {
    extract_unix_user_uid(identities)
        .and_then(username_for_uid)
        .unwrap_or_else(current_username)
}

fn set_polkit_error(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    write_fd: Option<&OwnedFd>,
    cookie: &str,
    msg: String,
) {
    update_snapshot(snapshot, write_fd, |snap| {
        if snap
            .polkit
            .active
            .as_ref()
            .is_some_and(|req| req.cookie == cookie)
        {
            snap.polkit.last_error = Some(msg);
            snap.polkit.error_seq = snap.polkit.error_seq.wrapping_add(1);
            true
        } else {
            false
        }
    });
}

fn spawn_and_insert_polkit_session(
    helpers: &ActivePolkitHelpers,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    write_fd: Option<&OwnedFd>,
    helper_tx: &async_channel::Sender<(String, u64, PolkitHelperEvent)>,
    username: &str,
    cookie: &str,
    initial_password: Option<&mut String>,
) {
    let Some(helper) = find_helper_binary() else {
        let old = helpers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(cookie);
        if let Some(old) = old {
            old.cancel();
        }
        set_polkit_error(snapshot, write_fd, cookie, "polkit-agent-helper-1 not found".to_string());
        return;
    };

    let (spawn_res, old) = {
        let mut guard = helpers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match PolkitHelperSession::spawn(&helper, username, cookie, helper_tx.clone()) {
            Ok(session) => {
                if let Some(password) = initial_password {
                    let _ = session.respond(std::mem::take(password));
                }
                let old = guard.insert(cookie.to_string(), session);
                (Ok(()), old)
            }
            Err(err) => {
                let old = guard.remove(cookie);
                (Err(err), old)
            }
        }
    };

    if let Some(old) = old {
        old.cancel();
    }

    if let Err(err) = spawn_res {
        log::warn!("failed to start polkit helper: {err}");
        set_polkit_error(snapshot, write_fd, cookie, err);
    }
}

fn resolve_pending_polkit(
    pending: &PendingPolkitMap,
    helpers: &ActivePolkitHelpers,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    write_fd: Option<&OwnedFd>,
    cookie: &str,
    result: Result<(), PolkitError>,
) {
    let helper = {
        let mut guard = helpers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(cookie)
    };
    if let Some(helper) = helper {
        helper.cancel();
    }
    let tx = {
        let mut guard = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(cookie)
    };
    if let Some(tx) = tx {
        let _ = tx.try_send(result);
    }
    update_snapshot(snapshot, write_fd, |snap| {
        if snap
            .polkit
            .active
            .as_ref()
            .is_some_and(|req| req.cookie == cookie)
        {
            snap.polkit.active = None;
            snap.polkit.prompt = None;
            snap.polkit.info_message = None;
            snap.polkit.last_error = None;
            true
        } else {
            false
        }
    });
}

pub(super) fn cancel_all_pending_polkit(
    pending: &PendingPolkitMap,
    helpers: &ActivePolkitHelpers,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    write_fd: Option<&OwnedFd>,
) {
    let active_helpers: Vec<_> = {
        let mut guard = helpers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.drain().map(|(_, helper)| helper).collect()
    };
    for helper in active_helpers {
        helper.cancel();
    }
    let txs: Vec<_> = {
        let mut guard = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.drain().map(|(_, tx)| tx).collect()
    };
    for tx in txs {
        let _ = tx.try_send(Err(PolkitError::Cancelled(
            "Authentication agent shutting down".to_string(),
        )));
    }
    update_snapshot(snapshot, write_fd, |snap| {
        if snap.polkit.active.is_some()
            || snap.polkit.prompt.is_some()
            || snap.polkit.info_message.is_some()
            || snap.polkit.last_error.is_some()
        {
            snap.polkit.active = None;
            snap.polkit.prompt = None;
            snap.polkit.info_message = None;
            snap.polkit.last_error = None;
            true
        } else {
            false
        }
    });
}

pub(super) async fn setup_polkit_agent(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<Arc<OwnedFd>>,
    pending: &PendingPolkitMap,
    helpers: &ActivePolkitHelpers,
    helper_tx: &async_channel::Sender<(String, u64, PolkitHelperEvent)>,
) -> Option<String> {
    let Some(session_id) = resolve_session_id() else {
        log::debug!("polkit agent skipped: no session ID available");
        return None;
    };

    let agent = PolkitAgent {
        snapshot: Arc::clone(snapshot),
        wakeup_write_fd,
        pending: Arc::clone(pending),
        helpers: Arc::clone(helpers),
        helper_tx: helper_tx.clone(),
    };

    if let Err(err) = conn.object_server().at(POLKIT_AGENT_PATH, agent).await {
        log::warn!("failed to export polkit agent at {POLKIT_AGENT_PATH}: {err}");
        return None;
    }

    let subject =
        ("unix-session", HashMap::from([("session-id", zbus::Variant::from(session_id.as_str()))]));
    match conn
        .call_method(
            Some(POLKIT_DEST),
            POLKIT_AUTHORITY_PATH,
            Some(POLKIT_AUTHORITY_IFACE),
            "RegisterAuthenticationAgent",
            &(subject, "", POLKIT_AGENT_PATH),
        )
        .await
    {
        Ok(_) => {
            log::info!("registered polkit authentication agent for session {session_id}");
            Some(session_id)
        }
        Err(err) => {
            log::warn!("RegisterAuthenticationAgent failed for session {session_id}: {err}");
            let _ = conn
                .object_server()
                .remove::<PolkitAgent, _>(POLKIT_AGENT_PATH)
                .await;
            None
        }
    }
}

pub(super) async fn unregister_polkit_agent(conn: &Connection, session_id: &str) {
    let subject =
        ("unix-session", HashMap::from([("session-id", zbus::Variant::from(session_id))]));
    if let Err(err) = conn
        .call_method(
            Some(POLKIT_DEST),
            POLKIT_AUTHORITY_PATH,
            Some(POLKIT_AUTHORITY_IFACE),
            "UnregisterAuthenticationAgent",
            &(subject, POLKIT_AGENT_PATH),
        )
        .await
    {
        log::debug!("UnregisterAuthenticationAgent failed for session {session_id}: {err}");
    }
    let _ = conn
        .object_server()
        .remove::<PolkitAgent, _>(POLKIT_AGENT_PATH)
        .await;
}

pub(super) fn handle_polkit_command(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    pending: &PendingPolkitMap,
    helpers: &ActivePolkitHelpers,
    helper_tx: &async_channel::Sender<(String, u64, PolkitHelperEvent)>,
    cmd: &mut PolkitCommand,
) {
    match cmd {
        PolkitCommand::Cancel { cookie } => {
            resolve_pending_polkit(
                pending,
                helpers,
                snapshot,
                wakeup_write_fd,
                cookie,
                Err(PolkitError::Cancelled("Authentication cancelled".to_string())),
            );
        }
        PolkitCommand::Submit { cookie, password } => {
            let active_username = snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .polkit
                .active
                .as_ref()
                .filter(|req| req.cookie == *cookie)
                .map(|req| req.username.clone());
            let Some(username) = active_username else {
                return;
            };

            if let Some(session) = helpers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(cookie)
            {
                let _ = session.respond(std::mem::take(password));
                return;
            }

            spawn_and_insert_polkit_session(
                helpers,
                snapshot,
                wakeup_write_fd,
                helper_tx,
                &username,
                cookie,
                Some(password),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_polkit_helper_event(
    pending: &PendingPolkitMap,
    helpers: &ActivePolkitHelpers,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    helper_tx: &async_channel::Sender<(String, u64, PolkitHelperEvent)>,
    cookie: String,
    session_id: Option<u64>,
    event: PolkitHelperEvent,
) {
    if let Some(sid) = session_id {
        let current_sid = helpers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&cookie)
            .map(PolkitHelperSession::session_id);
        if current_sid != Some(sid) {
            return;
        }
    }

    match event {
        PolkitHelperEvent::Prompt { message, echo_visible } => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap
                    .polkit
                    .active
                    .as_ref()
                    .is_some_and(|req| req.cookie == cookie)
                {
                    snap.polkit.prompt =
                        Some(PolkitPrompt { message, echo_visible, allow_empty_submit: true });
                    snap.polkit.prompt_seq = snap.polkit.prompt_seq.wrapping_add(1);
                    true
                } else {
                    false
                }
            });
        }
        PolkitHelperEvent::Info(msg) => {
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap
                    .polkit
                    .active
                    .as_ref()
                    .is_some_and(|req| req.cookie == cookie)
                {
                    snap.polkit.info_message = Some(msg);
                    snap.polkit.last_error = None;
                    true
                } else {
                    false
                }
            });
        }
        PolkitHelperEvent::Error(msg) => {
            set_polkit_error(snapshot, wakeup_write_fd, &cookie, msg);
        }
        PolkitHelperEvent::Finished(Ok(())) => {
            resolve_pending_polkit(pending, helpers, snapshot, wakeup_write_fd, &cookie, Ok(()));
        }
        PolkitHelperEvent::Finished(Err(maybe_msg)) => {
            let removed = helpers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&cookie);
            let saw_progress = removed
                .as_ref()
                .is_some_and(PolkitHelperSession::saw_progress);

            let mut active_username = None;
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap
                    .polkit
                    .active
                    .as_ref()
                    .is_some_and(|req| req.cookie == cookie)
                {
                    active_username = snap.polkit.active.as_ref().map(|req| req.username.clone());
                    snap.polkit.info_message = None;
                    snap.polkit.prompt = None;
                    if let Some(msg) = maybe_msg {
                        snap.polkit.last_error = Some(msg);
                        snap.polkit.error_seq = snap.polkit.error_seq.wrapping_add(1);
                    }
                    true
                } else {
                    false
                }
            });

            if saw_progress && removed.is_some() {
                if let Some(username) = active_username {
                    spawn_and_insert_polkit_session(
                        helpers,
                        snapshot,
                        wakeup_write_fd,
                        helper_tx,
                        &username,
                        &cookie,
                        None,
                    );
                }
            }
        }
    }
}
