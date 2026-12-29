use std::{
    collections::HashMap,
    env,
    ffi::OsString,
    io::Write,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    path::PathBuf,
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, AtomicI32, Ordering},
        Arc,
    },
    thread,
};

use {
    futures_lite::{future, StreamExt},
    nix::{
        poll::{poll, PollFd, PollFlags, PollTimeout},
        sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal},
    },
    tema_shell::{
        config::{self, ConfigWatcher, ShellConfig},
        portal::{
            global_shortcuts::{
                self, GlobalShortcutSignalEvent, GlobalShortcutsPortal, GlobalShortcutsStore,
            },
            inhibit::{self, build_state_changed_map, InhibitMonitorStore, InhibitPortal},
            input_capture::{
                self, build_activated_options, build_deactivated_options, InputCaptureEvent,
                InputCapturePortal, InputCaptureStore,
            },
            remote_desktop::RemoteDesktopPortal,
            request::PortalRegistry,
            screencast::{ScreenCastPortal, ScreenCastSessionStore, ScreenCastWork},
            screenshot::ScreenshotPortal,
            settings::{AppearanceSettings, SettingsPortal, APPEARANCE_NAMESPACE},
            wayland_worker::{ConsentWork, PortalWaylandHandle},
            FRONTEND_BUS_NAME, PORTAL_BUS_NAME, PORTAL_OBJECT_PATH,
        },
    },
    zbus::{
        fdo::{DBusProxy, NameOwnerChanged, RequestNameFlags, RequestNameReply},
        object_server::SignalEmitter,
        Connection, ObjectPath, OwnedObjectPath,
    },
};

static SIGNAL_PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_signal(_: libc::c_int) {
    let fd = SIGNAL_PIPE_WRITE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte = [1u8; 1];
        loop {
            let n = unsafe { libc::write(fd, byte.as_ptr().cast(), 1) };
            if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
    }
}

struct StderrLogger {
    max_level: log::LevelFilter,
}

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= self.max_level
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let _ = writeln!(std::io::stderr(), "[{}] {}", record.level(), record.args());
        }
    }

    fn flush(&self) {
        let _ = std::io::stderr().flush();
    }
}

fn init_logger() {
    let max_level = match env::var("RUST_LOG").as_deref() {
        Ok("trace") => log::LevelFilter::Trace,
        Ok("debug") => log::LevelFilter::Debug,
        Ok("warn") => log::LevelFilter::Warn,
        Ok("error") => log::LevelFilter::Error,
        Ok("off") => log::LevelFilter::Off,
        _ => log::LevelFilter::Info,
    };
    let logger = Box::new(StderrLogger { max_level });
    let _ = log::set_boxed_logger(logger);
    log::set_max_level(max_level);
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CliOptions {
    config_path: PathBuf,
    replace: bool,
    show_help: bool,
}

fn parse_cli_args_from<I>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut config_path = None;
    let mut replace = false;
    let mut show_help = false;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--config" {
            let path = iter
                .next()
                .ok_or_else(|| "missing path after --config".to_string())?;
            config_path = Some(PathBuf::from(path));
        } else if arg == "--replace" || arg == "-r" {
            replace = true;
        } else if arg == "--help" || arg == "-h" {
            show_help = true;
        } else {
            return Err(format!("unknown argument: {}", arg.to_string_lossy()));
        }
    }

    Ok(CliOptions {
        config_path: config_path.unwrap_or_else(config::default_config_path),
        replace,
        show_help,
    })
}

fn print_usage() {
    println!(
        "Usage: xdg-desktop-portal-tema [--config <path>] [--replace|-r] [-h|--help]\n\
         \n\
         Options:\n\
               --config <path>  Path to tema-shell KDL config file\n\
           -r, --replace        Replace an existing org.freedesktop.impl.portal.desktop.tema owner\n\
           -h, --help           Show this help message"
    );
}

fn create_signal_pipe() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(format!("pipe2 signal wakeup: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: `pipe2` succeeded and returned two valid, distinct open file descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn drain_pipe(read_fd: BorrowedFd<'_>) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            continue;
        }
        if n == 0 {
            break;
        }
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

fn write_wakeup_byte(write_fd: &OwnedFd) {
    let byte = [1u8; 1];
    loop {
        let n = unsafe { libc::write(write_fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

fn install_signal_handlers(write_fd: BorrowedFd<'_>) -> Result<(), String> {
    SIGNAL_PIPE_WRITE_FD.store(write_fd.as_raw_fd(), Ordering::Release);
    let action =
        SigAction::new(SigHandler::Handler(handle_signal), SaFlags::SA_RESTART, SigSet::empty());
    unsafe {
        if let Err(err) = sigaction(Signal::SIGINT, &action) {
            SIGNAL_PIPE_WRITE_FD.store(-1, Ordering::Release);
            return Err(format!("sigaction SIGINT: {err}"));
        }
        if let Err(err) = sigaction(Signal::SIGTERM, &action) {
            SIGNAL_PIPE_WRITE_FD.store(-1, Ordering::Release);
            return Err(format!("sigaction SIGTERM: {err}"));
        }
    }
    Ok(())
}

fn spawn_watcher_thread(
    config_path: PathBuf,
    sig_read_fd: OwnedFd,
    config_tx: async_channel::Sender<ShellConfig>,
    shutdown_tx: async_channel::Sender<()>,
) -> Result<thread::JoinHandle<()>, String> {
    thread::Builder::new()
        .name("portal-config-watcher".to_string())
        .spawn(move || {
            let mut watcher = match ConfigWatcher::new(config_path.clone()) {
                Ok(w) => Some(w),
                Err(err) => {
                    log::warn!(
                        "failed to watch config {}: {err}; serving initial settings only",
                        config_path.display()
                    );
                    None
                }
            };

            loop {
                let mut pollfds = Vec::with_capacity(2);
                pollfds.push(PollFd::new(sig_read_fd.as_fd(), PollFlags::POLLIN));
                if let Some(w) = watcher.as_ref() {
                    // SAFETY: `w` owns the inotify fd and remains alive across `poll()`.
                    let w_fd = unsafe { BorrowedFd::borrow_raw(w.as_raw_fd()) };
                    pollfds.push(PollFd::new(w_fd, PollFlags::POLLIN));
                }

                match poll(&mut pollfds, PollTimeout::NONE) {
                    Ok(_) => {}
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(err) => {
                        log::warn!("watcher poll failed: {err}");
                        let _ = shutdown_tx.try_send(());
                        break;
                    }
                }

                let sig_revents = pollfds[0].revents().unwrap_or_else(PollFlags::empty);
                let watch_revents = pollfds
                    .get(1)
                    .and_then(|p| p.revents())
                    .unwrap_or_else(PollFlags::empty);
                drop(pollfds);

                if sig_revents
                    .intersects(PollFlags::POLLIN | PollFlags::POLLERR | PollFlags::POLLHUP)
                {
                    drain_pipe(sig_read_fd.as_fd());
                    let _ = shutdown_tx.try_send(());
                    break;
                }

                if watch_revents.intersects(PollFlags::POLLIN) {
                    if watcher.as_mut().is_some_and(ConfigWatcher::drain_changed) {
                        match config::load_from_path(&config_path) {
                            Ok(next_config) => {
                                if config_tx.send_blocking(next_config).is_err() {
                                    break;
                                }
                            }
                            Err(err) => {
                                log::warn!(
                                    "failed to reload config {}: {err}",
                                    config_path.display()
                                );
                            }
                        }
                    }
                } else if watch_revents
                    .intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL)
                {
                    log::warn!(
                        "config watcher fd error ({watch_revents:?}); disabling live config reload"
                    );
                    watcher = None;
                }
            }
        })
        .map_err(|e| format!("failed to spawn config watcher thread: {e}"))
}

enum DaemonEvent {
    Shutdown,
    ConfigClosed,
    ConfigReloaded(Box<ShellConfig>),
    BusDisconnected,
    NameOwnerChanged(NameOwnerChanged),
    SessionClosed(String),
    SessionLockChanged(bool),
    InputCaptureEvent(InputCaptureEvent),
    GlobalShortcutEvent(GlobalShortcutSignalEvent),
    OutputsChanged(Vec<tema_ipc::Output>),
}

struct PortalServices {
    settings: SettingsPortal,
    inhibit: InhibitPortal,
    screenshot: Option<ScreenshotPortal>,
    screencast: Option<ScreenCastPortal>,
    remote_desktop: RemoteDesktopPortal,
    input_capture: InputCapturePortal,
    global_shortcuts: GlobalShortcutsPortal,
}

struct DaemonChannels {
    config_rx: async_channel::Receiver<ShellConfig>,
    lock_rx: async_channel::Receiver<bool>,
    ic_event_rx: async_channel::Receiver<InputCaptureEvent>,
    gs_event_rx: async_channel::Receiver<GlobalShortcutSignalEvent>,
    outputs_rx: async_channel::Receiver<Vec<tema_ipc::Output>>,
    session_closed_rx: async_channel::Receiver<String>,
    shutdown_rx: async_channel::Receiver<()>,
}

async fn emit_zones_changed(emitter: &SignalEmitter<'_>, session_handle: ObjectPath<'_>) {
    if let Err(err) =
        InputCapturePortal::zones_changed(emitter, session_handle.clone(), HashMap::new()).await
    {
        log::warn!("failed to emit InputCapture.ZonesChanged for {session_handle}: {err}");
    }
}

async fn run_dbus_daemon(
    opts: &CliOptions,
    portals: PortalServices,
    wayland_handle: Option<&PortalWaylandHandle>,
    registry: PortalRegistry,
    channels: DaemonChannels,
) -> Result<(), String> {
    let monitor_store = portals.inhibit.monitor_store().clone();
    let ic_store = portals.input_capture.store().clone();
    let conn = Connection::session()
        .await
        .map_err(|e| format!("failed to connect to session D-Bus: {e}"))?;

    conn.object_server()
        .at(PORTAL_OBJECT_PATH, portals.settings)
        .await
        .map_err(|e| format!("failed to export Settings at {PORTAL_OBJECT_PATH}: {e}"))?;

    conn.object_server()
        .at(PORTAL_OBJECT_PATH, portals.inhibit)
        .await
        .map_err(|e| format!("failed to export Inhibit at {PORTAL_OBJECT_PATH}: {e}"))?;

    if let Some(screenshot_portal) = portals.screenshot {
        conn.object_server()
            .at(PORTAL_OBJECT_PATH, screenshot_portal)
            .await
            .map_err(|e| format!("failed to export Screenshot at {PORTAL_OBJECT_PATH}: {e}"))?;
    }

    if let Some(screencast_portal) = portals.screencast {
        conn.object_server()
            .at(PORTAL_OBJECT_PATH, screencast_portal)
            .await
            .map_err(|e| format!("failed to export ScreenCast at {PORTAL_OBJECT_PATH}: {e}"))?;
    }

    conn.object_server()
        .at(PORTAL_OBJECT_PATH, portals.remote_desktop)
        .await
        .map_err(|e| format!("failed to export RemoteDesktop at {PORTAL_OBJECT_PATH}: {e}"))?;

    conn.object_server()
        .at(PORTAL_OBJECT_PATH, portals.input_capture)
        .await
        .map_err(|e| format!("failed to export InputCapture at {PORTAL_OBJECT_PATH}: {e}"))?;

    conn.object_server()
        .at(PORTAL_OBJECT_PATH, portals.global_shortcuts)
        .await
        .map_err(|e| format!("failed to export GlobalShortcuts at {PORTAL_OBJECT_PATH}: {e}"))?;

    let iface_ref = conn
        .object_server()
        .interface::<_, SettingsPortal>(PORTAL_OBJECT_PATH)
        .await
        .map_err(|e| format!("failed to look up exported Settings interface: {e}"))?;

    let inhibit_iface_ref = conn
        .object_server()
        .interface::<_, InhibitPortal>(PORTAL_OBJECT_PATH)
        .await
        .map_err(|e| format!("failed to look up exported Inhibit interface: {e}"))?;

    let ic_iface_ref = conn
        .object_server()
        .interface::<_, InputCapturePortal>(PORTAL_OBJECT_PATH)
        .await
        .map_err(|e| format!("failed to look up exported InputCapture interface: {e}"))?;

    let gs_iface_ref = conn
        .object_server()
        .interface::<_, GlobalShortcutsPortal>(PORTAL_OBJECT_PATH)
        .await
        .map_err(|e| format!("failed to look up exported GlobalShortcuts interface: {e}"))?;

    let dbus_proxy = DBusProxy::new(&conn)
        .await
        .map_err(|e| format!("failed to create org.freedesktop.DBus proxy: {e}"))?;
    let mut name_owner_stream = dbus_proxy
        .receive_name_owner_changed()
        .await
        .map_err(|e| format!("failed to subscribe to NameOwnerChanged: {e}"))?;

    let mut flags = RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::DO_NOT_QUEUE;
    if opts.replace {
        flags |= RequestNameFlags::REPLACE_EXISTING;
    }

    let reply = conn
        .request_name_with_flags(PORTAL_BUS_NAME, flags)
        .await
        .map_err(|e| format!("failed to request D-Bus name {PORTAL_BUS_NAME}: {e}"))?;

    match reply {
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => {
            log::info!("acquired D-Bus name {PORTAL_BUS_NAME}");
        }
        other => {
            return Err(format!(
                "could not acquire D-Bus name {PORTAL_BUS_NAME}: {other:?} (pass --replace to replace existing owner)"
            ));
        }
    }

    loop {
        let event = future::or(
            async {
                let _ = channels.shutdown_rx.recv().await;
                DaemonEvent::Shutdown
            },
            future::or(
                async {
                    match channels.config_rx.recv().await {
                        Ok(cfg) => DaemonEvent::ConfigReloaded(Box::new(cfg)),
                        Err(_) => DaemonEvent::ConfigClosed,
                    }
                },
                future::or(
                    async {
                        match name_owner_stream.next().await {
                            Some(sig) => DaemonEvent::NameOwnerChanged(sig),
                            None => DaemonEvent::BusDisconnected,
                        }
                    },
                    future::or(
                        async {
                            match channels.session_closed_rx.recv().await {
                                Ok(path) => DaemonEvent::SessionClosed(path),
                                Err(_) => future::pending().await,
                            }
                        },
                        future::or(
                            async {
                                match channels.lock_rx.recv().await {
                                    Ok(locked) => DaemonEvent::SessionLockChanged(locked),
                                    Err(_) => future::pending().await,
                                }
                            },
                            future::or(
                                async {
                                    match channels.ic_event_rx.recv().await {
                                        Ok(ev) => DaemonEvent::InputCaptureEvent(ev),
                                        Err(_) => future::pending().await,
                                    }
                                },
                                future::or(
                                    async {
                                        match channels.gs_event_rx.recv().await {
                                            Ok(ev) => DaemonEvent::GlobalShortcutEvent(ev),
                                            Err(_) => future::pending().await,
                                        }
                                    },
                                    async {
                                        match channels.outputs_rx.recv().await {
                                            Ok(outputs) => DaemonEvent::OutputsChanged(outputs),
                                            Err(_) => future::pending().await,
                                        }
                                    },
                                ),
                            ),
                        ),
                    ),
                ),
            ),
        )
        .await;

        match event {
            DaemonEvent::Shutdown => {
                log::info!("shutting down on signal");
                registry.close_all(&conn).await;
                break;
            }
            DaemonEvent::ConfigClosed => {
                log::info!("config watcher exited; shutting down");
                registry.close_all(&conn).await;
                break;
            }
            DaemonEvent::BusDisconnected => {
                log::info!("session D-Bus disconnected; shutting down");
                registry.close_all(&conn).await;
                break;
            }
            DaemonEvent::NameOwnerChanged(sig) => {
                let Ok(args) = sig.args() else {
                    continue;
                };
                let name = args.name().as_str();
                if name == FRONTEND_BUS_NAME && args.new_owner().is_none() {
                    log::info!(
                        "{FRONTEND_BUS_NAME} lost its D-Bus owner; closing active portal objects"
                    );
                    registry.close_all(&conn).await;
                } else if name == PORTAL_BUS_NAME
                    && args.new_owner().as_ref().map(|u| u.as_str())
                        != conn.unique_name().map(|u| u.as_str())
                {
                    log::info!(
                        "lost ownership of {PORTAL_BUS_NAME}; closing portal registry and exiting"
                    );
                    registry.close_all(&conn).await;
                    break;
                }
            }
            DaemonEvent::SessionClosed(path) => match OwnedObjectPath::try_from(path) {
                Ok(path) => {
                    log::info!("closing ScreenCast session from backend: {path}");
                    registry.close_session_from_backend(&conn, &path).await;
                }
                Err(err) => {
                    log::warn!("ignoring invalid SessionClosed object path from backend: {err}");
                }
            },
            DaemonEvent::SessionLockChanged(locked) => {
                if let Some(sessions) = monitor_store.set_screensaver_active(locked) {
                    for session in sessions {
                        if let Err(err) = InhibitPortal::state_changed(
                            inhibit_iface_ref.signal_emitter(),
                            session.as_ref(),
                            build_state_changed_map(locked),
                        )
                        .await
                        {
                            log::warn!("failed to emit Inhibit.StateChanged for {session}: {err}");
                        }
                    }
                }
            }
            DaemonEvent::InputCaptureEvent(ev) => match ev {
                InputCaptureEvent::Activated {
                    session_handle,
                    activation_id,
                    barrier_id,
                    cursor_pos,
                } => {
                    if let Err(err) = InputCapturePortal::activated(
                        ic_iface_ref.signal_emitter(),
                        session_handle.as_ref(),
                        build_activated_options(activation_id, barrier_id, cursor_pos),
                    )
                    .await
                    {
                        log::warn!(
                            "failed to emit InputCapture.Activated for {session_handle}: {err}"
                        );
                    }
                }
                InputCaptureEvent::Deactivated { session_handle, activation_id, cursor_pos } => {
                    if let Err(err) = InputCapturePortal::deactivated(
                        ic_iface_ref.signal_emitter(),
                        session_handle.as_ref(),
                        build_deactivated_options(activation_id, cursor_pos),
                    )
                    .await
                    {
                        log::warn!(
                            "failed to emit InputCapture.Deactivated for {session_handle}: {err}"
                        );
                    }
                }
                InputCaptureEvent::Disabled { session_handle } => {
                    if let Err(err) = InputCapturePortal::disabled(
                        ic_iface_ref.signal_emitter(),
                        session_handle.as_ref(),
                        HashMap::new(),
                    )
                    .await
                    {
                        log::warn!(
                            "failed to emit InputCapture.Disabled for {session_handle}: {err}"
                        );
                    }
                }
                InputCaptureEvent::ZonesChanged { session_handle } => {
                    emit_zones_changed(ic_iface_ref.signal_emitter(), session_handle.as_ref())
                        .await;
                }
            },
            DaemonEvent::GlobalShortcutEvent(ev) => match ev {
                GlobalShortcutSignalEvent::Activated { session_handle, shortcut_id, timestamp } => {
                    if let Err(err) = GlobalShortcutsPortal::activated(
                        gs_iface_ref.signal_emitter(),
                        session_handle.as_ref(),
                        &shortcut_id,
                        timestamp,
                        HashMap::new(),
                    )
                    .await
                    {
                        log::warn!(
                            "failed to emit GlobalShortcuts.Activated for {session_handle}: {err}"
                        );
                    }
                }
                GlobalShortcutSignalEvent::Deactivated {
                    session_handle,
                    shortcut_id,
                    timestamp,
                } => {
                    if let Err(err) = GlobalShortcutsPortal::deactivated(
                        gs_iface_ref.signal_emitter(),
                        session_handle.as_ref(),
                        &shortcut_id,
                        timestamp,
                        HashMap::new(),
                    )
                    .await
                    {
                        log::warn!(
                            "failed to emit GlobalShortcuts.Deactivated for {session_handle}: {err}"
                        );
                    }
                }
            },
            DaemonEvent::OutputsChanged(outputs) => {
                for session in ic_store.update_zones(&outputs) {
                    emit_zones_changed(ic_iface_ref.signal_emitter(), session.as_ref()).await;
                }
            }
            DaemonEvent::ConfigReloaded(next_config) => {
                if let Some(handle) = wayland_handle {
                    handle.update_config((*next_config).clone());
                }
                let changed = iface_ref
                    .get()
                    .await
                    .update_and_diff(AppearanceSettings::from_shell_config(&next_config));
                for (key, val) in changed {
                    if let Err(err) = SettingsPortal::setting_changed(
                        iface_ref.signal_emitter(),
                        APPEARANCE_NAMESPACE,
                        key,
                        zbus::Variant::from(val),
                    )
                    .await
                    {
                        log::warn!("failed to emit SettingChanged({key}): {err}");
                    }
                }
            }
        }
    }

    Ok(())
}

fn run() -> Result<(), String> {
    init_logger();

    let opts = parse_cli_args_from(env::args_os().skip(1))?;
    if opts.show_help {
        print_usage();
        return Ok(());
    }

    let initial_config = match config::load_from_path(&opts.config_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            log::warn!(
                "failed to load config {}: {err}; using default settings",
                opts.config_path.display()
            );
            ShellConfig::default()
        }
    };

    let settings_portal =
        SettingsPortal::new(AppearanceSettings::from_shell_config(&initial_config));
    let registry = PortalRegistry::new();

    let (session_closed_tx, session_closed_rx) = async_channel::unbounded();
    let mut wayland_handle = match PortalWaylandHandle::spawn(
        initial_config.clone(),
        Arc::new(move |path| {
            let _ = session_closed_tx.try_send(path);
        }),
    ) {
        Ok(handle) => Some(handle),
        Err(err) => {
            log::warn!(
                "Wayland unavailable ({err}); serving Settings/Inhibit portals without Screenshot/PickColor/ScreenCast/idle-inhibit"
            );
            None
        }
    };
    let wayland_sender = wayland_handle.as_ref().map(|handle| handle.sender());
    let monitor_store = InhibitMonitorStore::new();
    let inhibit_portal = InhibitPortal::new(
        registry.clone(),
        monitor_store.clone(),
        wayland_sender.as_ref().map(|s| {
            let s = s.clone();
            Arc::new(move |w| {
                let _ = s.send_inhibit(w);
            }) as inhibit::IdleWorkSender
        }),
    );
    let screencast_store = ScreenCastSessionStore::new();
    let screenshot_portal = wayland_sender.as_ref().map(|s| {
        let s = s.clone();
        ScreenshotPortal::new(registry.clone(), Arc::new(move |w| s.send_screenshot(w)))
    });
    let screencast_portal = wayland_sender.as_ref().map(|s| {
        let s = s.clone();
        ScreenCastPortal::new(
            registry.clone(),
            screencast_store.clone(),
            Arc::new(move |w| s.send_screencast(w)),
        )
    });
    let screencast_sender = wayland_sender.as_ref().map(|s| {
        let s = s.clone();
        Arc::new(move |w| s.send_screencast(w)) as Arc<dyn Fn(ScreenCastWork) -> bool + Send + Sync>
    });
    let consent_sender = wayland_sender.as_ref().map(|s| {
        let s = s.clone();
        Arc::new(move |w| s.send_consent(w)) as Arc<dyn Fn(ConsentWork) -> bool + Send + Sync>
    });
    let remote_desktop_portal = RemoteDesktopPortal::new(
        registry.clone(),
        screencast_store,
        screencast_sender,
        consent_sender.clone(),
    );
    let ic_store = InputCaptureStore::new();
    let (ic_event_tx, ic_event_rx) = async_channel::unbounded();
    let input_capture_portal =
        InputCapturePortal::new(registry.clone(), ic_store, consent_sender.clone(), ic_event_tx);
    let gs_store = GlobalShortcutsStore::load_default();
    let global_shortcuts_portal =
        GlobalShortcutsPortal::new(registry.clone(), gs_store.clone(), consent_sender);

    let (sig_read_fd, sig_write_fd) = create_signal_pipe()?;
    install_signal_handlers(sig_write_fd.as_fd())?;

    let (config_tx, config_rx) = async_channel::unbounded();
    let (shutdown_tx, shutdown_rx) = async_channel::bounded(1);
    let watcher_handle =
        spawn_watcher_thread(opts.config_path.clone(), sig_read_fd, config_tx, shutdown_tx)?;

    let (lock_tx, lock_rx) = async_channel::unbounded();
    let lock_stop_flag = Arc::new(AtomicBool::new(false));
    let lock_watcher_handle = inhibit::spawn_session_lock_watcher(
        move |locked| lock_tx.send_blocking(locked).is_ok(),
        Arc::clone(&lock_stop_flag),
    );
    let (outputs_tx, outputs_rx) = async_channel::unbounded();
    let outputs_watcher_handle = input_capture::spawn_outputs_watcher(
        move |outputs| outputs_tx.send_blocking(outputs).is_ok(),
        Arc::clone(&lock_stop_flag),
    );
    let (gs_event_tx, gs_event_rx) = async_channel::unbounded();
    let gs_watcher_handle = global_shortcuts::spawn_global_shortcuts_watcher(
        gs_store,
        move |ev| gs_event_tx.send_blocking(ev).is_ok(),
        Arc::clone(&lock_stop_flag),
    );

    let result = zbus::block_on(run_dbus_daemon(
        &opts,
        PortalServices {
            settings: settings_portal,
            inhibit: inhibit_portal,
            screenshot: screenshot_portal,
            screencast: screencast_portal,
            remote_desktop: remote_desktop_portal,
            input_capture: input_capture_portal,
            global_shortcuts: global_shortcuts_portal,
        },
        wayland_handle.as_ref(),
        registry,
        DaemonChannels {
            config_rx,
            lock_rx,
            ic_event_rx,
            gs_event_rx,
            outputs_rx,
            session_closed_rx,
            shutdown_rx,
        },
    ));

    lock_stop_flag.store(true, Ordering::Release);
    SIGNAL_PIPE_WRITE_FD.store(-1, Ordering::Release);
    write_wakeup_byte(&sig_write_fd);
    let _ = watcher_handle.join();
    let _ = lock_watcher_handle.join();
    let _ = outputs_watcher_handle.join();
    let _ = gs_watcher_handle.join();
    if let Some(handle) = wayland_handle.as_mut() {
        handle.shutdown();
    }

    result
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("xdg-desktop-portal-tema: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_default_config_replace_and_help() {
        let defaults = parse_cli_args_from(Vec::<OsString>::new()).expect("default cli args");
        assert_eq!(defaults.config_path, config::default_config_path());
        assert!(!defaults.replace);
        assert!(!defaults.show_help);

        let custom = parse_cli_args_from([
            OsString::from("--config"),
            OsString::from("/tmp/tema-custom.kdl"),
            OsString::from("--replace"),
        ])
        .expect("custom config + --replace");
        assert_eq!(custom.config_path, PathBuf::from("/tmp/tema-custom.kdl"));
        assert!(custom.replace);
        assert!(!custom.show_help);

        let short =
            parse_cli_args_from([OsString::from("-r"), OsString::from("-h")]).expect("short flags");
        assert!(short.replace);
        assert!(short.show_help);

        let help = parse_cli_args_from([OsString::from("--help")]).expect("--help");
        assert!(help.show_help);

        assert!(parse_cli_args_from([OsString::from("--unknown")]).is_err());
        assert!(parse_cli_args_from([OsString::from("--config")]).is_err());
    }
}
