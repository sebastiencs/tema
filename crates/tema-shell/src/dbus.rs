use std::{
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
};

use {
    futures_lite::{future, stream::StreamExt},
    zbus::{
        fdo::{DBusProxy, NameOwnerChangedStream, PropertiesChangedStream, PropertiesProxy},
        names::InterfaceName,
        Connection,
    },
};

use crate::{
    battery::{
        apply_upower_properties, BatteryState, UPOWER_DEST, UPOWER_DEVICE_IFACE,
        UPOWER_DISPLAY_PATH,
    },
    mpris::{
        apply_mpris_properties, MediaCommand, MediaState, PlaybackStatus, MPRIS_PATH,
        MPRIS_PLAYER_IFACE, MPRIS_PREFIX,
    },
};

const UPOWER_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(UPOWER_DEVICE_IFACE);
const MPRIS_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(MPRIS_PLAYER_IFACE);

/// Combined snapshot of D-Bus-backed shell state published to the UI thread.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DbusSnapshot {
    pub battery: BatteryState,
    pub media: MediaState,
}

enum RuntimeCommand {
    Media(MediaCommand),
    Shutdown,
}

enum LoopEvent {
    Cmd(Result<RuntimeCommand, async_channel::RecvError>),
    Upower(Option<zbus::fdo::PropertiesChanged>),
    NameOwner(Option<zbus::fdo::NameOwnerChanged>),
    Mpris(Option<zbus::fdo::PropertiesChanged>),
}

/// Shared single-thread `zbus` async D-Bus runtime with a non-blocking `poll()` wakeup pipe.
pub struct DbusRuntime {
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_read_fd: Option<OwnedFd>,
    wakeup_closed: AtomicBool,
    cmd_tx: async_channel::Sender<RuntimeCommand>,
    thread: Option<JoinHandle<()>>,
}

impl DbusRuntime {
    /// Start the background D-Bus runtime thread and wakeup pipe.
    pub fn start() -> Self {
        let snapshot = Arc::new(Mutex::new(DbusSnapshot::default()));
        let (wakeup_read_fd, wakeup_write_fd) = match create_wakeup_pipe() {
            Ok((r, w)) => (Some(r), Some(w)),
            Err(err) => {
                log::warn!("failed to create dbus wakeup pipe: {err}");
                (None, None)
            }
        };
        let (cmd_tx, cmd_rx) = async_channel::unbounded();

        let snap_bg = Arc::clone(&snapshot);
        let thread = match thread::Builder::new()
            .name("tema-dbus".to_string())
            .spawn(move || {
                zbus::block_on(run_dbus_loop(snap_bg, wakeup_write_fd, cmd_rx));
            }) {
            Ok(handle) => Some(handle),
            Err(err) => {
                log::warn!("failed to spawn tema-dbus thread: {err}");
                None
            }
        };

        let wakeup_closed = AtomicBool::new(thread.is_none());

        Self { snapshot, wakeup_read_fd, wakeup_closed, cmd_tx, thread }
    }

    /// Return the read end of the wakeup pipe for registration with `poll()`.
    pub fn wakeup_fd(&self) -> Option<RawFd> {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return None;
        }
        self.wakeup_read_fd.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Drain any pending wakeup bytes, returning `true` if at least one byte was read.
    pub fn drain_wakeup(&self) -> bool {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return false;
        }
        let Some(fd) = self.wakeup_read_fd.as_ref() else {
            return false;
        };
        let mut buf = [0u8; 64];
        let mut drained = false;
        loop {
            let rc = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if rc > 0 {
                drained = true;
                continue;
            }
            if rc == 0 {
                self.wakeup_closed.store(true, Ordering::Release);
                break;
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => break,
                _ => break,
            }
        }
        drained
    }

    /// Return a cloned snapshot of the latest battery and media state.
    pub fn snapshot(&self) -> DbusSnapshot {
        self.snapshot
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    /// Queue an MPRIS transport command for the active media player.
    pub fn send_media(&self, cmd: MediaCommand) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Media(cmd));
    }
}

impl Drop for DbusRuntime {
    fn drop(&mut self) {
        let _ = self.cmd_tx.try_send(RuntimeCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn create_wakeup_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as RawFd; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn notify_wakeup(write_fd: Option<&OwnedFd>) {
    let Some(fd) = write_fd else {
        return;
    };
    let byte = [1u8; 1];
    loop {
        let rc = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if rc >= 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        break;
    }
}

fn update_snapshot(
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    write_fd: Option<&OwnedFd>,
    update: impl FnOnce(&mut DbusSnapshot) -> bool,
) {
    let changed = match snapshot.lock() {
        Ok(mut guard) => update(&mut guard),
        Err(poisoned) => update(&mut poisoned.into_inner()),
    };
    if changed {
        notify_wakeup(write_fd);
    }
}

async fn next_opt<S>(stream: &mut Option<S>) -> Option<S::Item>
where
    S: futures_lite::Stream + Unpin,
{
    match stream.as_mut() {
        Some(s) => s.next().await,
        None => std::future::pending().await,
    }
}

async fn setup_upower(
    conn: &Connection,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    write_fd: Option<&OwnedFd>,
) -> Option<PropertiesChangedStream> {
    let proxy = match PropertiesProxy::builder(conn)
        .destination(UPOWER_DEST)
        .path(UPOWER_DISPLAY_PATH)
        .build()
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::debug!("upower properties proxy unavailable: {err}");
            return None;
        }
    };

    match proxy.get_all(UPOWER_IFACE_NAME).await {
        Ok(props) => {
            update_snapshot(snapshot, write_fd, |snap| {
                apply_upower_properties(
                    &mut snap.battery,
                    props.iter().map(|(k, v)| (k.as_str(), &**v)),
                )
            });
        }
        Err(err) => {
            log::debug!("upower DisplayDevice get_all failed: {err}");
        }
    }

    match proxy.receive_properties_changed().await {
        Ok(stream) => Some(stream),
        Err(err) => {
            log::debug!("upower receive_properties_changed failed: {err}");
            None
        }
    }
}

async fn fetch_mpris_candidate(conn: &Connection, bus_name: &str) -> Option<MediaState> {
    let proxy = PropertiesProxy::builder(conn)
        .destination(bus_name)
        .path(MPRIS_PATH)
        .build()
        .await
        .ok()?;
    let props = proxy.get_all(MPRIS_IFACE_NAME).await.ok()?;
    let mut state = MediaState {
        player_name: Some(bus_name.to_string()),
        ..MediaState::default()
    };
    apply_mpris_properties(&mut state, props.iter().map(|(k, v)| (k.as_str(), &**v)));
    Some(state)
}

async fn select_mpris_player(
    conn: &Connection,
    dbus_proxy: &DBusProxy<'_>,
) -> (MediaState, Option<PropertiesChangedStream>) {
    let names = match dbus_proxy.list_names().await {
        Ok(names) => names,
        Err(err) => {
            log::debug!("dbus list_names failed: {err}");
            return (MediaState::default(), None);
        }
    };

    let mut fallback: Option<MediaState> = None;
    let mut selected: Option<MediaState> = None;

    for bus_name in names {
        let name = bus_name.as_str();
        if !name.starts_with(MPRIS_PREFIX) {
            continue;
        }
        let Some(candidate) = fetch_mpris_candidate(conn, name).await else {
            continue;
        };
        if candidate.status == PlaybackStatus::Playing {
            selected = Some(candidate);
            break;
        }
        if fallback.is_none() {
            fallback = Some(candidate);
        }
    }

    let Some(state) = selected.or(fallback) else {
        return (MediaState::default(), None);
    };

    let stream = match state.player_name.as_deref() {
        Some(player) => match PropertiesProxy::builder(conn)
            .destination(player)
            .path(MPRIS_PATH)
            .build()
            .await
        {
            Ok(proxy) => proxy.receive_properties_changed().await.ok(),
            Err(err) => {
                log::debug!("mpris properties proxy failed for {player}: {err}");
                None
            }
        },
        None => None,
    };

    (state, stream)
}

async fn run_dbus_loop(
    snapshot: Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<OwnedFd>,
    cmd_rx: async_channel::Receiver<RuntimeCommand>,
) {
    let system_conn = match Connection::system().await {
        Ok(conn) => Some(conn),
        Err(err) => {
            log::debug!("system D-Bus unavailable: {err}");
            None
        }
    };
    let session_conn = match Connection::session().await {
        Ok(conn) => Some(conn),
        Err(err) => {
            log::debug!("session D-Bus unavailable: {err}");
            None
        }
    };

    let mut upower_stream = match system_conn.as_ref() {
        Some(conn) => setup_upower(conn, &snapshot, wakeup_write_fd.as_ref()).await,
        None => None,
    };

    let dbus_proxy = match session_conn.as_ref() {
        Some(conn) => DBusProxy::new(conn).await.ok(),
        None => None,
    };
    let mut name_owner_stream: Option<NameOwnerChangedStream> = match dbus_proxy.as_ref() {
        Some(proxy) => proxy.receive_name_owner_changed().await.ok(),
        None => None,
    };

    let mut mpris_stream: Option<PropertiesChangedStream> =
        match (session_conn.as_ref(), dbus_proxy.as_ref()) {
            (Some(conn), Some(proxy)) => {
                let (initial_media, stream) = select_mpris_player(conn, proxy).await;
                update_snapshot(&snapshot, wakeup_write_fd.as_ref(), |snap| {
                    if snap.media != initial_media {
                        snap.media = initial_media;
                        true
                    } else {
                        false
                    }
                });
                stream
            }
            _ => None,
        };

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                RuntimeCommand::Shutdown => return,
                RuntimeCommand::Media(media_cmd) => {
                    handle_media_command(session_conn.as_ref(), &snapshot, media_cmd).await;
                }
            }
        }

        let event = future::or(
            async { LoopEvent::Cmd(cmd_rx.recv().await) },
            future::or(
                async { LoopEvent::Upower(next_opt(&mut upower_stream).await) },
                future::or(
                    async { LoopEvent::NameOwner(next_opt(&mut name_owner_stream).await) },
                    async { LoopEvent::Mpris(next_opt(&mut mpris_stream).await) },
                ),
            ),
        )
        .await;

        match event {
            LoopEvent::Cmd(Ok(RuntimeCommand::Shutdown)) | LoopEvent::Cmd(Err(_)) => break,
            LoopEvent::Cmd(Ok(RuntimeCommand::Media(media_cmd))) => {
                handle_media_command(session_conn.as_ref(), &snapshot, media_cmd).await;
            }
            LoopEvent::Upower(None) => {
                upower_stream = None;
            }
            LoopEvent::Upower(Some(signal)) => {
                if let Ok(args) = signal.args() {
                    if args.interface_name == UPOWER_IFACE_NAME {
                        update_snapshot(&snapshot, wakeup_write_fd.as_ref(), |snap| {
                            apply_upower_properties(
                                &mut snap.battery,
                                args.changed_properties.iter().map(|(k, v)| (*k, v)),
                            )
                        });
                    }
                }
            }
            LoopEvent::NameOwner(None) => {
                name_owner_stream = None;
            }
            LoopEvent::NameOwner(Some(signal)) => {
                if let (Some(conn), Some(proxy), Ok(args)) =
                    (session_conn.as_ref(), dbus_proxy.as_ref(), signal.args())
                {
                    let name = args.name().as_str();
                    if name.starts_with(MPRIS_PREFIX) {
                        let (active_name, active_status) = snapshot
                            .lock()
                            .ok()
                            .map(|s| (s.media.player_name.clone(), s.media.status))
                            .unwrap_or((None, PlaybackStatus::Stopped));
                        let active_disappeared =
                            active_name.as_deref() == Some(name) && args.new_owner().is_none();
                        let appeared_while_not_playing = args.new_owner().is_some()
                            && (active_name.is_none() || active_status != PlaybackStatus::Playing);
                        if active_disappeared || appeared_while_not_playing {
                            let (new_media, new_stream) = select_mpris_player(conn, proxy).await;
                            mpris_stream = new_stream;
                            update_snapshot(&snapshot, wakeup_write_fd.as_ref(), |snap| {
                                if snap.media != new_media {
                                    snap.media = new_media;
                                    true
                                } else {
                                    false
                                }
                            });
                        }
                    }
                }
            }
            LoopEvent::Mpris(None) => {
                mpris_stream = None;
            }
            LoopEvent::Mpris(Some(signal)) => {
                if let Ok(args) = signal.args() {
                    if args.interface_name == MPRIS_IFACE_NAME {
                        update_snapshot(&snapshot, wakeup_write_fd.as_ref(), |snap| {
                            apply_mpris_properties(
                                &mut snap.media,
                                args.changed_properties.iter().map(|(k, v)| (*k, v)),
                            )
                        });
                    }
                }
            }
        }
    }
}

async fn handle_media_command(
    session_conn: Option<&Connection>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    cmd: MediaCommand,
) {
    let Some(conn) = session_conn else {
        return;
    };
    let player_name = snapshot
        .lock()
        .ok()
        .and_then(|s| s.media.player_name.clone());
    let Some(player) = player_name else {
        return;
    };
    if let Err(err) = conn
        .call_method(
            Some(player.as_str()),
            MPRIS_PATH,
            Some(MPRIS_PLAYER_IFACE),
            cmd.dbus_method(),
            &(),
        )
        .await
    {
        log::debug!("mpris {} on {player} failed: {err}", cmd.dbus_method());
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::battery::BatteryStatus};

    #[test]
    fn dbus_snapshot_defaults_are_empty_and_absent() {
        let snap = DbusSnapshot::default();
        assert!(!snap.battery.is_present);
        assert_eq!(snap.battery.status, BatteryStatus::Unknown);
        assert_eq!(snap.media.player_name, None);
        assert_eq!(snap.media.status, PlaybackStatus::Stopped);
        assert!(snap.media.title.is_empty());
        assert!(snap.media.artist.is_empty());
        assert_eq!(snap.media.art_url, None);
    }

    #[test]
    fn wakeup_pipe_notifies_and_drains() {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let runtime_stub = DbusRuntime {
            snapshot: Arc::new(Mutex::new(DbusSnapshot::default())),
            wakeup_read_fd: Some(read_fd),
            wakeup_closed: AtomicBool::new(false),
            cmd_tx: async_channel::unbounded().0,
            thread: None,
        };
        assert!(!runtime_stub.drain_wakeup());
        notify_wakeup(Some(&write_fd));
        notify_wakeup(Some(&write_fd));
        assert!(runtime_stub.drain_wakeup());
        assert!(!runtime_stub.drain_wakeup());
    }

    #[test]
    fn wakeup_pipe_eof_disables_wakeup_fd_without_spinning() {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let runtime_stub = DbusRuntime {
            snapshot: Arc::new(Mutex::new(DbusSnapshot::default())),
            wakeup_read_fd: Some(read_fd),
            wakeup_closed: AtomicBool::new(false),
            cmd_tx: async_channel::unbounded().0,
            thread: None,
        };
        assert!(runtime_stub.wakeup_fd().is_some());
        notify_wakeup(Some(&write_fd));
        drop(write_fd);

        assert!(runtime_stub.drain_wakeup());
        assert_eq!(runtime_stub.wakeup_fd(), None);
        assert!(!runtime_stub.drain_wakeup());
    }

    #[test]
    fn wakeup_pipe_immediate_eof_disables_wakeup_fd() {
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let runtime_stub = DbusRuntime {
            snapshot: Arc::new(Mutex::new(DbusSnapshot::default())),
            wakeup_read_fd: Some(read_fd),
            wakeup_closed: AtomicBool::new(false),
            cmd_tx: async_channel::unbounded().0,
            thread: None,
        };
        assert!(runtime_stub.wakeup_fd().is_some());
        drop(write_fd);

        assert!(!runtime_stub.drain_wakeup());
        assert_eq!(runtime_stub.wakeup_fd(), None);
    }
}
