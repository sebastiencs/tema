use std::{
    collections::HashMap,
    env,
    ffi::OsString,
    io::Write,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    path::PathBuf,
    process::ExitCode,
    sync::{
        atomic::{AtomicI32, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use {
    nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal},
    tema_dbus::{
        address::BusKind,
        bridge::{command_bridge, CommandBridgeAction, CommandSender},
        bus,
        connection::{CallResult, DbusAction, DbusCallbacks, DbusConnection, DbusConnectionId},
        server::ObjectServer,
        wire::{Message, Value},
        DbusError, ReceivedMessage,
    },
    tema_runner::{
        io_uring::{
            model::{IoUringAction, IoUringState},
            ring::{PollCompleted, RingId},
        },
        Dispatcher, Model, ModelAction, ModelFailure, Redispatcher, Runner, ShutdownReason,
    },
    tema_shell::{
        config::{self, ConfigWatcher, ShellConfig},
        portal::{
            eis_client::{EisControlClient, EisSessionMode},
            global_shortcuts::{self, GlobalShortcutsPathStore, GlobalShortcutsPortalHandler},
            inhibit::{self, IdleWorkSender, InhibitMonitorPathStore, InhibitPortalHandler},
            input_capture::{
                self, EisReceiverConnectFn, InputCapturePathEvent, InputCapturePathStore,
                InputCapturePortalHandler,
            },
            ipc_watcher::{PortalIpcEvent, PortalIpcWatcherAction, PortalIpcWatcherModel},
            remote_desktop::{
                self, EisSenderConnectFn, RemoteDesktopPathStore, RemoteDesktopPortalHandler,
            },
            screencast::{
                self, ScreenCastCancelFn, ScreenCastPathStore, ScreenCastPortalHandler,
                ScreenCastReplyFn, ScreenCastStartFn, ScreenCastStartReply, ScreenCastStopFn,
                ScreenCastWork,
            },
            screenshot::{
                self, ScreenshotCancelFn, ScreenshotDispatchFn, ScreenshotPortalHandler,
                ScreenshotReply, ScreenshotReplyFn, ScreenshotWork,
            },
            server::{
                ConsentCancelFn, ConsentDispatchFn, PendingLogin1Inhibit, PortalServerState,
                GLOBAL_SHORTCUTS_IFACE, INHIBIT_IFACE, INPUT_CAPTURE_IFACE, REMOTE_DESKTOP_IFACE,
                SCREENCAST_IFACE, SCREENSHOT_IFACE, SETTINGS_IFACE,
            },
            settings::{AppearanceSettings, SettingsPortalHandler},
            wayland_worker::{
                ConsentReply, ConsentReplyFn, ConsentWork, PortalWaylandHandle, PortalWaylandSender,
            },
            FRONTEND_BUS_NAME, PORTAL_BUS_NAME, PORTAL_OBJECT_PATH,
        },
        system::{LOGIN1_DEST, LOGIN1_MANAGER_IFACE, LOGIN1_MANAGER_PATH},
    },
};

const SESSION_CONN_ID: DbusConnectionId<PortalServerState> = DbusConnectionId::new(1);
const SYSTEM_CONN_ID: DbusConnectionId<PortalServerState> = DbusConnectionId::new(2);
const DBUS_CALL_TIMEOUT: Duration = Duration::from_secs(5);
const NAME_OWNER_CHANGED_MATCH: &str =
    "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.freedesktop.portal.Desktop'";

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

#[cfg(test)]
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

enum PortalWatcherAction {
    Start,
    SigReady(std::io::Result<PollCompleted>),
    ConfigReady(std::io::Result<PollCompleted>),
    Stop,
}

impl ModelAction for PortalWatcherAction {}

struct PortalWatcherModel {
    sig_read_fd: OwnedFd,
    config_path: PathBuf,
    watcher: Option<ConfigWatcher>,
    dispatch_to: Redispatcher<PortalCommand>,
    sig_poll_id: Option<RingId>,
    config_poll_id: Option<RingId>,
    stopped: bool,
}

impl PortalWatcherModel {
    fn new(
        sig_read_fd: OwnedFd,
        config_path: PathBuf,
        watcher: Option<ConfigWatcher>,
        dispatch_to: Redispatcher<PortalCommand>,
    ) -> Self {
        Self {
            sig_read_fd,
            config_path,
            watcher,
            dispatch_to,
            sig_poll_id: None,
            config_poll_id: None,
            stopped: false,
        }
    }
}

impl Model for PortalWatcherModel {
    type State = PortalServerState;
    type Action = PortalWatcherAction;
    const START: Option<Self::Action> = Some(PortalWatcherAction::Start);
    const STOP: Option<Self::Action> = Some(PortalWatcherAction::Stop);

    fn process(
        &mut self,
        _state: &mut PortalServerState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<PortalServerState>,
    ) -> Result<(), ModelFailure> {
        match action {
            PortalWatcherAction::Start => {
                if self.stopped || self.sig_poll_id.is_some() {
                    return Ok(());
                }
                let sig_id = RingId::fresh();
                self.sig_poll_id = Some(sig_id);
                dispatcher.dispatch(IoUringAction::Poll {
                    id: Some(sig_id),
                    fd: self.sig_read_fd.as_raw_fd(),
                    dispatch_to: Redispatcher::to::<Self>(PortalWatcherAction::SigReady),
                });
                if let Some(watcher) = self.watcher.as_ref() {
                    let config_id = RingId::fresh();
                    self.config_poll_id = Some(config_id);
                    dispatcher.dispatch(IoUringAction::Poll {
                        id: Some(config_id),
                        fd: watcher.as_raw_fd(),
                        dispatch_to: Redispatcher::to::<Self>(PortalWatcherAction::ConfigReady),
                    });
                }
            }
            PortalWatcherAction::SigReady(res) => {
                if self.stopped {
                    return Ok(());
                }
                match res {
                    Ok(_) => drain_pipe(self.sig_read_fd.as_fd()),
                    Err(err) => {
                        self.sig_poll_id = None;
                        log::warn!("signal pipe poll failed: {err}");
                    }
                }
                dispatcher.redispatch_to(self.dispatch_to.clone(), PortalCommand::Shutdown);
            }
            PortalWatcherAction::ConfigReady(res) => {
                if self.stopped {
                    return Ok(());
                }
                match res {
                    Ok(_) => {
                        if self
                            .watcher
                            .as_mut()
                            .is_some_and(ConfigWatcher::drain_changed)
                        {
                            match config::load_from_path(&self.config_path) {
                                Ok(next) => {
                                    dispatcher.redispatch_to(
                                        self.dispatch_to.clone(),
                                        PortalCommand::ConfigReloaded(next),
                                    );
                                }
                                Err(err) => {
                                    log::warn!(
                                        "failed to reload config {}: {err}",
                                        self.config_path.display()
                                    );
                                }
                            }
                        }
                    }
                    Err(err) => {
                        self.config_poll_id = None;
                        self.watcher = None;
                        log::warn!("config watcher fd error ({err}); disabling live config reload");
                    }
                }
            }
            PortalWatcherAction::Stop => {
                self.stopped = true;
                if let Some(target) = self.sig_poll_id.take() {
                    dispatcher.dispatch(IoUringAction::PollRemove { target });
                }
                if let Some(target) = self.config_poll_id.take() {
                    dispatcher.dispatch(IoUringAction::PollRemove { target });
                }
            }
        }
        Ok(())
    }
}

enum PortalCommand {
    Shutdown,
    ConfigReloaded(ShellConfig),
    SessionClosed(String),
    WaylandWorkerExited(u64),
    InputCaptureEvent(InputCapturePathEvent),
    ScreenshotFinished { handle: String, reply: ScreenshotReply },
    ScreenCastFinished { handle: String, reply: ScreenCastStartReply },
    RemoteDesktopConsentFinished { handle: String, reply: ConsentReply },
    RemoteDesktopScreenCastFinished { handle: String, reply: ScreenCastStartReply },
    InputCaptureConsentFinished { handle: String, reply: ConsentReply },
    GlobalShortcutsConsentFinished { key: String, reply: ConsentReply },
}

enum PortalDaemonAction {
    Start,
    Command(PortalCommand),
    IpcEvent(PortalIpcEvent),
    InboundMethodCall(ReceivedMessage),
    InboundSignal(ReceivedMessage),
    SessionDisconnected(DbusError),
    SystemDisconnected(DbusError),
    MatchRuleReply(CallResult),
    RequestNameReply(CallResult),
    Login1InhibitReply { pending_id: u64, result: CallResult },
    Stop,
}

impl ModelAction for PortalDaemonAction {}

struct PortalDaemonModel {
    server: ObjectServer<PortalServerState>,
    system_connected: bool,
    replace: bool,
    wayland_sender: Option<PortalWaylandSender>,
    settings: SettingsPortalHandler,
    inhibit_store: InhibitMonitorPathStore,
    idle_sender: Option<IdleWorkSender>,
    screencast_store: ScreenCastPathStore,
    rd_handler: RemoteDesktopPortalHandler,
    ic_store: InputCapturePathStore,
    ic_handler: InputCapturePortalHandler,
    gs_handler: GlobalShortcutsPortalHandler,
    in_flight_login1: HashMap<u64, PendingLogin1Inhibit>,
    next_login1_id: u64,
    exit_error: Arc<Mutex<Option<String>>>,
    stopped: bool,
}

impl PortalDaemonModel {
    fn new(
        initial_config: &ShellConfig,
        system_connected: bool,
        replace: bool,
        wayland_sender: Option<PortalWaylandSender>,
        cmd_tx: &CommandSender<PortalCommand>,
        exit_error: Arc<Mutex<Option<String>>>,
    ) -> (Self, GlobalShortcutsPathStore) {
        let mut server = ObjectServer::new(SESSION_CONN_ID);

        let settings =
            SettingsPortalHandler::new(AppearanceSettings::from_shell_config(initial_config));
        server.at(PORTAL_OBJECT_PATH, SETTINGS_IFACE, settings.clone());

        let inhibit_store = InhibitMonitorPathStore::new();
        let idle_sender: Option<IdleWorkSender> = wayland_sender.as_ref().map(|ws| {
            let ws = ws.clone();
            Arc::new(move |work| {
                let _ = ws.send_inhibit(work);
            }) as IdleWorkSender
        });
        let inhibit_handler = InhibitPortalHandler::new(inhibit_store.clone(), idle_sender.clone());
        server.at(PORTAL_OBJECT_PATH, INHIBIT_IFACE, inhibit_handler);

        let screencast_store = ScreenCastPathStore::new();
        if let Some(ws) = wayland_sender.as_ref() {
            let ws_dispatch = ws.clone();
            let cmd_dispatch = cmd_tx.clone();
            let screenshot_dispatch: ScreenshotDispatchFn = Arc::new(move |handle, kind| {
                let reply_handle = handle.clone();
                let reply_tx = cmd_dispatch.clone();
                let on_reply: ScreenshotReplyFn = Arc::new(move |reply| {
                    let _ = reply_tx.send(PortalCommand::ScreenshotFinished {
                        handle: reply_handle.clone(),
                        reply,
                    });
                });
                ws_dispatch.send_screenshot(ScreenshotWork::Start { handle, kind, on_reply })
            });
            let ws_cancel = ws.clone();
            let screenshot_cancel: ScreenshotCancelFn = Arc::new(move |handle| {
                let _ = ws_cancel.send_screenshot(ScreenshotWork::Cancel { handle });
            });
            server.at(
                PORTAL_OBJECT_PATH,
                SCREENSHOT_IFACE,
                ScreenshotPortalHandler::new(screenshot_dispatch, screenshot_cancel),
            );

            let ws_start = ws.clone();
            let cmd_start = cmd_tx.clone();
            let sc_start: ScreenCastStartFn =
                Arc::new(move |handle: String, session_handle, app_id, options| {
                    let reply_handle = handle.clone();
                    let reply_tx = cmd_start.clone();
                    let on_reply: ScreenCastReplyFn = Arc::new(move |reply| {
                        let _ = reply_tx.send(PortalCommand::ScreenCastFinished {
                            handle: reply_handle.clone(),
                            reply,
                        });
                    });
                    ws_start.send_screencast(ScreenCastWork::StartSession {
                        handle,
                        session_handle,
                        app_id,
                        options,
                        on_reply,
                    })
                });
            let ws_sc_cancel = ws.clone();
            let sc_cancel: ScreenCastCancelFn = Arc::new(move |handle| {
                let _ = ws_sc_cancel.send_screencast(ScreenCastWork::CancelRequest { handle });
            });
            let ws_sc_stop = ws.clone();
            let sc_stop: ScreenCastStopFn = Arc::new(move |session_handle| {
                let _ = ws_sc_stop.send_screencast(ScreenCastWork::StopSession { session_handle });
            });
            server.at(
                PORTAL_OBJECT_PATH,
                SCREENCAST_IFACE,
                ScreenCastPortalHandler::new(
                    screencast_store.clone(),
                    sc_start,
                    sc_cancel,
                    sc_stop,
                ),
            );
        }

        let make_consent_cancel = |ws: &PortalWaylandSender| -> ConsentCancelFn {
            let ws = ws.clone();
            Arc::new(move |handle| {
                let _ = ws.send_consent(ConsentWork::Cancel { handle });
            })
        };

        let rd_consent_dispatch: Option<ConsentDispatchFn> = wayland_sender.as_ref().map(|ws| {
            let ws = ws.clone();
            let tx = cmd_tx.clone();
            Arc::new(move |handle: String, request| {
                let reply_handle = handle.clone();
                let reply_tx = tx.clone();
                let on_reply: ConsentReplyFn = Arc::new(move |reply| {
                    let _ = reply_tx.send(PortalCommand::RemoteDesktopConsentFinished {
                        handle: reply_handle.clone(),
                        reply,
                    });
                });
                ws.send_consent(ConsentWork::Prompt { handle, request, on_reply })
            }) as ConsentDispatchFn
        });
        let rd_consent_cancel = wayland_sender.as_ref().map(make_consent_cancel);
        let rd_sc_start: Option<ScreenCastStartFn> = wayland_sender.as_ref().map(|ws| {
            let ws = ws.clone();
            let tx = cmd_tx.clone();
            Arc::new(move |handle: String, session_handle, app_id, options| {
                let reply_handle = handle.clone();
                let reply_tx = tx.clone();
                let on_reply: ScreenCastReplyFn = Arc::new(move |reply| {
                    let _ = reply_tx.send(PortalCommand::RemoteDesktopScreenCastFinished {
                        handle: reply_handle.clone(),
                        reply,
                    });
                });
                ws.send_screencast(ScreenCastWork::StartSession {
                    handle,
                    session_handle,
                    app_id,
                    options,
                    on_reply,
                })
            }) as ScreenCastStartFn
        });
        let rd_sc_cancel: Option<ScreenCastCancelFn> = wayland_sender.as_ref().map(|ws| {
            let ws = ws.clone();
            Arc::new(move |handle| {
                let _ = ws.send_screencast(ScreenCastWork::CancelRequest { handle });
            }) as ScreenCastCancelFn
        });
        let rd_sc_stop: Option<ScreenCastStopFn> = wayland_sender.as_ref().map(|ws| {
            let ws = ws.clone();
            Arc::new(move |session_handle| {
                let _ = ws.send_screencast(ScreenCastWork::StopSession { session_handle });
            }) as ScreenCastStopFn
        });
        let rd_eis_connect: EisSenderConnectFn = Arc::new(|pointer, keyboard| {
            let (client, fd) = EisControlClient::connect_default(
                EisSessionMode::Sender,
                pointer,
                keyboard,
                true,
                None,
            )?;
            Ok((Box::new(client), fd))
        });
        let rd_handler = RemoteDesktopPortalHandler::new(
            RemoteDesktopPathStore::new(),
            screencast_store.clone(),
            rd_consent_dispatch,
            rd_consent_cancel,
            rd_sc_start,
            rd_sc_cancel,
            rd_sc_stop,
            rd_eis_connect,
        );
        server.at(PORTAL_OBJECT_PATH, REMOTE_DESKTOP_IFACE, rd_handler.clone());

        let ic_store = InputCapturePathStore::new();
        let ic_tx = cmd_tx.clone();
        let ic_event_sink = Arc::new(move |ev| {
            let _ = ic_tx.send(PortalCommand::InputCaptureEvent(ev));
        });
        let ic_consent_dispatch: Option<ConsentDispatchFn> = wayland_sender.as_ref().map(|ws| {
            let ws = ws.clone();
            let tx = cmd_tx.clone();
            Arc::new(move |handle: String, request| {
                let reply_handle = handle.clone();
                let reply_tx = tx.clone();
                let on_reply: ConsentReplyFn = Arc::new(move |reply| {
                    let _ = reply_tx.send(PortalCommand::InputCaptureConsentFinished {
                        handle: reply_handle.clone(),
                        reply,
                    });
                });
                ws.send_consent(ConsentWork::Prompt { handle, request, on_reply })
            }) as ConsentDispatchFn
        });
        let ic_consent_cancel = wayland_sender.as_ref().map(make_consent_cancel);
        let ic_eis_connect: EisReceiverConnectFn = Arc::new(|pointer, keyboard| {
            let (eis_tx, eis_rx) = std::sync::mpsc::channel();
            let (client, fd) = EisControlClient::connect_default(
                EisSessionMode::Receiver,
                pointer,
                keyboard,
                false,
                Some(eis_tx),
            )?;
            Ok((Box::new(client), fd, Some(eis_rx)))
        });
        let ic_handler = InputCapturePortalHandler::new(
            ic_store.clone(),
            ic_event_sink,
            ic_consent_dispatch,
            ic_consent_cancel,
            ic_eis_connect,
            Arc::new(input_capture::query_ipc_outputs),
        );
        server.at(PORTAL_OBJECT_PATH, INPUT_CAPTURE_IFACE, ic_handler.clone());

        let gs_store = GlobalShortcutsPathStore::load_default();
        let gs_consent_dispatch: Option<ConsentDispatchFn> = wayland_sender.as_ref().map(|ws| {
            let ws = ws.clone();
            let tx = cmd_tx.clone();
            Arc::new(move |key: String, request| {
                let reply_key = key.clone();
                let reply_tx = tx.clone();
                let on_reply: ConsentReplyFn = Arc::new(move |reply| {
                    let _ = reply_tx.send(PortalCommand::GlobalShortcutsConsentFinished {
                        key: reply_key.clone(),
                        reply,
                    });
                });
                ws.send_consent(ConsentWork::Prompt { handle: key, request, on_reply })
            }) as ConsentDispatchFn
        });
        let gs_consent_cancel = wayland_sender.as_ref().map(make_consent_cancel);
        let gs_handler = GlobalShortcutsPortalHandler::new(
            gs_store.clone(),
            gs_consent_dispatch,
            gs_consent_cancel,
            Arc::new(global_shortcuts::ipc_register_shortcuts),
            Arc::new(global_shortcuts::ipc_unregister_shortcuts),
        );
        server.at(PORTAL_OBJECT_PATH, GLOBAL_SHORTCUTS_IFACE, gs_handler.clone());

        let model = Self {
            server,
            system_connected,
            replace,
            wayland_sender,
            settings,
            inhibit_store,
            idle_sender,
            screencast_store,
            rd_handler,
            ic_store,
            ic_handler,
            gs_handler,
            in_flight_login1: HashMap::new(),
            next_login1_id: 1,
            exit_error,
            stopped: false,
        };
        (model, gs_store)
    }

    fn set_exit_error(&self, message: String) {
        let mut guard = self.exit_error.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_none() {
            *guard = Some(message);
        }
    }

    fn shutdown_daemon(
        &mut self,
        state: &mut PortalServerState,
        dispatcher: &mut Dispatcher<PortalServerState>,
    ) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.in_flight_login1.clear();
        state.close_all(&mut self.server);
        dispatcher.dispatch_to(SESSION_CONN_ID, DbusAction::Stop);
        if self.system_connected {
            dispatcher.dispatch_to(SYSTEM_CONN_ID, DbusAction::Stop);
        }
        dispatcher.dispatch(PortalWatcherAction::Stop);
        dispatcher.dispatch(PortalIpcWatcherAction::Stop);
        dispatcher.dispatch(CommandBridgeAction::<PortalCommand>::Stop);
        dispatcher.request_shutdown(ShutdownReason::Quit);
    }

    fn dispatch_pending_login1_inhibits(
        &mut self,
        state: &mut PortalServerState,
        dispatcher: &mut Dispatcher<PortalServerState>,
    ) {
        while let Some(pending) = state.pending_login1_inhibits.pop_front() {
            if self.system_connected {
                let msg = Message::method_call(
                    LOGIN1_DEST,
                    LOGIN1_MANAGER_PATH,
                    LOGIN1_MANAGER_IFACE,
                    "Inhibit",
                )
                .arg(pending.what)
                .arg(pending.who.as_str())
                .arg(pending.why.as_str())
                .arg("block");
                let pending_id = self.next_login1_id;
                self.next_login1_id = self.next_login1_id.wrapping_add(1);
                self.in_flight_login1.insert(pending_id, pending);
                dispatcher.dispatch_to(
                    SYSTEM_CONN_ID,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<PortalDaemonModel>(move |result| {
                            PortalDaemonAction::Login1InhibitReply { pending_id, result }
                        }),
                    },
                );
            } else {
                inhibit::complete_inhibit_with_login1_fd(
                    state,
                    &mut self.server,
                    dispatcher,
                    pending,
                    None,
                    self.idle_sender.as_ref(),
                );
            }
        }
    }

    fn handle_command(
        &mut self,
        state: &mut PortalServerState,
        dispatcher: &mut Dispatcher<PortalServerState>,
        cmd: PortalCommand,
    ) {
        match cmd {
            PortalCommand::Shutdown => {
                log::info!("shutting down on signal");
                self.shutdown_daemon(state, dispatcher);
            }
            PortalCommand::ConfigReloaded(cfg) => {
                if let Some(sender) = &self.wayland_sender {
                    sender.update_config(cfg.clone());
                }
                self.settings.update_and_emit(
                    AppearanceSettings::from_shell_config(&cfg),
                    self.server.signal_emitter(),
                    dispatcher,
                );
            }
            PortalCommand::SessionClosed(path) => {
                log::info!("closing ScreenCast session from backend: {path}");
                state.close_session_from_backend(&mut self.server, dispatcher, &path);
            }
            PortalCommand::WaylandWorkerExited(generation) => {
                if let Some(ws) = self.wayland_sender.as_ref() {
                    ws.reap_exited(generation);
                }
            }
            PortalCommand::InputCaptureEvent(ev) => {
                input_capture::emit_input_capture_event(
                    self.server.signal_emitter(),
                    dispatcher,
                    &ev,
                );
            }
            PortalCommand::ScreenshotFinished { handle, reply } => {
                screenshot::complete_screenshot_request(
                    state,
                    &mut self.server,
                    dispatcher,
                    &handle,
                    Some(reply),
                );
            }
            PortalCommand::ScreenCastFinished { handle, reply } => {
                screencast::complete_screencast_start(
                    state,
                    &mut self.server,
                    dispatcher,
                    &self.screencast_store,
                    &handle,
                    Some(reply),
                );
            }
            PortalCommand::RemoteDesktopConsentFinished { handle, reply } => {
                remote_desktop::complete_remote_desktop_consent(
                    state,
                    &mut self.server,
                    dispatcher,
                    &self.rd_handler,
                    &handle,
                    Some(reply),
                );
                state.apply_pending_ops(&mut self.server);
            }
            PortalCommand::RemoteDesktopScreenCastFinished { handle, reply } => {
                remote_desktop::complete_remote_desktop_screencast(
                    state,
                    &mut self.server,
                    dispatcher,
                    &self.rd_handler,
                    &handle,
                    Some(reply),
                );
                state.apply_pending_ops(&mut self.server);
            }
            PortalCommand::InputCaptureConsentFinished { handle, reply } => {
                input_capture::complete_input_capture_consent(
                    state,
                    &mut self.server,
                    dispatcher,
                    &self.ic_handler,
                    &handle,
                    Some(reply),
                );
                state.apply_pending_ops(&mut self.server);
            }
            PortalCommand::GlobalShortcutsConsentFinished { key, reply } => {
                if state.pending_gs_binds.contains_key(&key) {
                    global_shortcuts::complete_global_shortcuts_bind(
                        state,
                        &mut self.server,
                        dispatcher,
                        &self.gs_handler,
                        &key,
                        Some(reply),
                    );
                } else if state.pending_gs_configures.contains_key(&key) {
                    global_shortcuts::complete_global_shortcuts_configure(
                        state,
                        &mut self.server,
                        dispatcher,
                        &self.gs_handler,
                        &key,
                        Some(reply),
                    );
                }
                state.apply_pending_ops(&mut self.server);
            }
        }
    }

    fn handle_ipc_event(
        &mut self,
        dispatcher: &mut Dispatcher<PortalServerState>,
        ev: PortalIpcEvent,
    ) {
        match ev {
            PortalIpcEvent::SessionLockChanged(locked) => {
                if let Some(sessions) = self.inhibit_store.set_screensaver_active(locked) {
                    let emitter = self.server.signal_emitter();
                    for session in sessions {
                        inhibit::emit_state_changed(emitter, dispatcher, &session, locked);
                    }
                }
            }
            PortalIpcEvent::OutputsChanged(outputs) => {
                let zones = input_capture::zones_from_ipc_outputs(&outputs);
                let emitter = self.server.signal_emitter();
                for session_handle in self.ic_store.update_zones(zones) {
                    input_capture::emit_input_capture_event(
                        emitter,
                        dispatcher,
                        &InputCapturePathEvent::ZonesChanged { session_handle },
                    );
                }
            }
            PortalIpcEvent::GlobalShortcut(ev) => {
                global_shortcuts::emit_global_shortcut_event(
                    self.server.signal_emitter(),
                    dispatcher,
                    &ev.session_handle,
                    &ev.shortcut_id,
                    ev.timestamp,
                    ev.activated,
                );
            }
        }
    }
}

impl Model for PortalDaemonModel {
    type State = PortalServerState;
    type Action = PortalDaemonAction;
    const START: Option<Self::Action> = Some(PortalDaemonAction::Start);
    const STOP: Option<Self::Action> = Some(PortalDaemonAction::Stop);

    fn process(
        &mut self,
        state: &mut PortalServerState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<PortalServerState>,
    ) -> Result<(), ModelFailure> {
        match action {
            PortalDaemonAction::Start => {
                if self.stopped {
                    return Ok(());
                }
                dispatcher.dispatch_to(
                    SESSION_CONN_ID,
                    DbusAction::Call {
                        msg: bus::add_match(NAME_OWNER_CHANGED_MATCH),
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<PortalDaemonModel>(
                            PortalDaemonAction::MatchRuleReply,
                        ),
                    },
                );
                let flags = bus::NAME_FLAG_ALLOW_REPLACEMENT
                    | bus::NAME_FLAG_DO_NOT_QUEUE
                    | if self.replace { bus::NAME_FLAG_REPLACE_EXISTING } else { 0 };
                dispatcher.dispatch_to(
                    SESSION_CONN_ID,
                    DbusAction::Call {
                        msg: bus::request_name(PORTAL_BUS_NAME, flags),
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<PortalDaemonModel>(
                            PortalDaemonAction::RequestNameReply,
                        ),
                    },
                );
            }
            PortalDaemonAction::MatchRuleReply(result) => {
                if let Err(err) = result {
                    log::warn!("failed to subscribe to NameOwnerChanged: {err}");
                }
            }
            PortalDaemonAction::RequestNameReply(result) => {
                if self.stopped {
                    return Ok(());
                }
                match result {
                    Ok(reply) => match bus::decode_u32_reply(&reply.msg) {
                        Ok(code)
                            if code == bus::REQUEST_NAME_REPLY_PRIMARY_OWNER
                                || code == bus::REQUEST_NAME_REPLY_ALREADY_OWNER =>
                        {
                            log::info!("acquired D-Bus name {PORTAL_BUS_NAME}");
                        }
                        Ok(code) => {
                            let msg = format!(
                                "could not acquire D-Bus name {PORTAL_BUS_NAME}: reply code {code} (pass --replace to replace existing owner)"
                            );
                            self.set_exit_error(msg);
                            self.shutdown_daemon(state, dispatcher);
                        }
                        Err(err) => {
                            let msg = format!(
                                "failed to decode RequestName({PORTAL_BUS_NAME}) reply: {err}"
                            );
                            self.set_exit_error(msg);
                            self.shutdown_daemon(state, dispatcher);
                        }
                    },
                    Err(err) => {
                        let msg = format!("failed to request D-Bus name {PORTAL_BUS_NAME}: {err}");
                        self.set_exit_error(msg);
                        self.shutdown_daemon(state, dispatcher);
                    }
                }
            }
            PortalDaemonAction::InboundMethodCall(received) => {
                if self.stopped {
                    return Ok(());
                }
                self.server
                    .dispatch_method_call(state, received, dispatcher);
                state.apply_pending_ops(&mut self.server);
                self.dispatch_pending_login1_inhibits(state, dispatcher);
            }
            PortalDaemonAction::Login1InhibitReply { pending_id, result } => {
                let Some(pending) = self.in_flight_login1.remove(&pending_id) else {
                    return Ok(());
                };
                if self.stopped {
                    return Ok(());
                }
                let login1_fd = match result {
                    Ok(mut reply) => match reply.msg.body() {
                        [Value::UnixFd(idx)] if (*idx as usize) < reply.fds.len() => {
                            let idx = *idx as usize;
                            Some(reply.fds.swap_remove(idx))
                        }
                        _ => {
                            log::warn!(
                                "login1 Manager.Inhibit({}) returned invalid FD reply",
                                pending.what
                            );
                            None
                        }
                    },
                    Err(err) => {
                        log::warn!("login1 Manager.Inhibit({}) failed: {err}", pending.what);
                        None
                    }
                };
                inhibit::complete_inhibit_with_login1_fd(
                    state,
                    &mut self.server,
                    dispatcher,
                    pending,
                    login1_fd,
                    self.idle_sender.as_ref(),
                );
            }
            PortalDaemonAction::InboundSignal(received) => {
                if self.stopped {
                    return Ok(());
                }
                if let Some(lost_name) = bus::decode_name_lost(&received.msg) {
                    if lost_name == PORTAL_BUS_NAME {
                        log::info!(
                            "lost ownership of {PORTAL_BUS_NAME}; closing portal registry and exiting"
                        );
                        self.shutdown_daemon(state, dispatcher);
                    }
                } else if let Some(noc) = bus::decode_name_owner_changed(&received.msg) {
                    if noc.name == FRONTEND_BUS_NAME && noc.new_owner.is_empty() {
                        log::info!(
                            "{FRONTEND_BUS_NAME} lost its D-Bus owner; closing active portal objects"
                        );
                        state.close_all(&mut self.server);
                    }
                }
            }
            PortalDaemonAction::SessionDisconnected(err) => {
                log::info!("session D-Bus disconnected ({err}); shutting down");
                self.shutdown_daemon(state, dispatcher);
            }
            PortalDaemonAction::SystemDisconnected(err) => {
                log::warn!("system D-Bus disconnected ({err}); disabling login1 inhibitors");
                self.system_connected = false;
            }
            PortalDaemonAction::Command(cmd) => {
                if !self.stopped {
                    self.handle_command(state, dispatcher, cmd);
                }
            }
            PortalDaemonAction::IpcEvent(ev) => {
                if self.stopped {
                    return Ok(());
                }
                self.handle_ipc_event(dispatcher, ev);
            }
            PortalDaemonAction::Stop => {
                if !self.stopped {
                    self.stopped = true;
                    self.in_flight_login1.clear();
                    state.close_all(&mut self.server);
                }
            }
        }
        Ok(())
    }
}

fn session_callbacks() -> DbusCallbacks {
    DbusCallbacks {
        on_signal: Redispatcher::to::<PortalDaemonModel>(PortalDaemonAction::InboundSignal),
        on_method_call: Redispatcher::to::<PortalDaemonModel>(
            PortalDaemonAction::InboundMethodCall,
        ),
        on_disconnect: Redispatcher::to::<PortalDaemonModel>(
            PortalDaemonAction::SessionDisconnected,
        ),
    }
}

fn system_callbacks() -> DbusCallbacks {
    DbusCallbacks {
        on_signal: Redispatcher::None,
        on_method_call: Redispatcher::None,
        on_disconnect: Redispatcher::to::<PortalDaemonModel>(
            PortalDaemonAction::SystemDisconnected,
        ),
    }
}

fn run() -> Result<(), String> {
    tema_shell::mem_hygiene::init_gui_process();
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

    let ring = IoUringState::<PortalServerState>::try_new()
        .map_err(|e| format!("failed to initialize io_uring: {e}"))?;

    let session_conn = DbusConnection::connect(
        SESSION_CONN_ID,
        BusKind::Session,
        DBUS_CALL_TIMEOUT,
        session_callbacks(),
    )
    .map_err(|e| format!("failed to connect to session D-Bus: {e}"))?;

    let system_conn = match DbusConnection::connect(
        SYSTEM_CONN_ID,
        BusKind::System,
        DBUS_CALL_TIMEOUT,
        system_callbacks(),
    ) {
        Ok(conn) => Some(conn),
        Err(err) => {
            log::debug!("system D-Bus unavailable for login1 inhibit: {err}");
            None
        }
    };
    let system_connected = system_conn.is_some();

    let (cmd_tx, bridge_model) = command_bridge::<PortalServerState, PortalCommand>(
        Redispatcher::to::<PortalDaemonModel>(PortalDaemonAction::Command),
    )
    .map_err(|e| format!("failed to create command bridge: {e}"))?;

    let session_closed_tx = cmd_tx.clone();
    let worker_exit_tx = cmd_tx.clone();
    let mut wayland_handle = PortalWaylandHandle::new_lazy(
        initial_config.clone(),
        Arc::new(move |path| {
            let _ = session_closed_tx.send(PortalCommand::SessionClosed(path));
        }),
        Arc::new(move |generation| {
            let _ = worker_exit_tx.send(PortalCommand::WaylandWorkerExited(generation));
        }),
    );
    let wayland_sender = Some(wayland_handle.sender());

    let exit_error = Arc::new(Mutex::new(None));
    let (model, gs_store) = PortalDaemonModel::new(
        &initial_config,
        system_connected,
        opts.replace,
        wayland_sender,
        &cmd_tx,
        Arc::clone(&exit_error),
    );

    let (sig_read_fd, sig_write_fd) = create_signal_pipe()?;
    if let Err(err) = install_signal_handlers(sig_write_fd.as_fd()) {
        wayland_handle.shutdown();
        return Err(err);
    }

    let config_watcher = match ConfigWatcher::new(opts.config_path.clone()) {
        Ok(w) => Some(w),
        Err(err) => {
            log::warn!(
                "failed to watch config {}: {err}; serving initial settings only",
                opts.config_path.display()
            );
            None
        }
    };

    let mut runner = Runner::with_state(PortalServerState::new());
    runner.add_model(Box::new(ring));
    runner.add_model(Box::new(model));
    runner.add_model(Box::new(bridge_model));
    runner.add_model(Box::new(PortalWatcherModel::new(
        sig_read_fd,
        opts.config_path,
        config_watcher,
        Redispatcher::to::<PortalDaemonModel>(PortalDaemonAction::Command),
    )));
    runner.add_model(Box::new(PortalIpcWatcherModel::<PortalServerState>::new(
        tema_ipc::socket_path(),
        gs_store,
        Redispatcher::to::<PortalDaemonModel>(PortalDaemonAction::IpcEvent),
    )));
    runner.add_instance(SESSION_CONN_ID, session_conn);
    if let Some(sys_conn) = system_conn {
        runner.add_instance(SYSTEM_CONN_ID, sys_conn);
    }

    let mut dispatcher = Dispatcher::default();
    dispatcher.dispatch(PortalDaemonAction::Start);
    dispatcher.dispatch(PortalWatcherAction::Start);
    dispatcher.dispatch(PortalIpcWatcherAction::Start);
    dispatcher.dispatch(CommandBridgeAction::<PortalCommand>::Start);
    dispatcher.dispatch_to(SESSION_CONN_ID, DbusAction::Start);
    if system_connected {
        dispatcher.dispatch_to(SYSTEM_CONN_ID, DbusAction::Start);
    }

    let outcome = runner.run(dispatcher);

    SIGNAL_PIPE_WRITE_FD.store(-1, Ordering::Release);
    drop(sig_write_fd);
    wayland_handle.shutdown();

    if let Some(err) = exit_error.lock().unwrap_or_else(|p| p.into_inner()).take() {
        return Err(err);
    }
    if outcome.code != 0 {
        return Err(format!("portal runner exited with {outcome}"));
    }
    Ok(())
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
    use std::sync::atomic::AtomicUsize;

    use {
        tema_dbus::{bridge::command_bridge, bus::DBUS_INTERFACE, wire::MessageType},
        tema_shell::portal::{
            inhibit::INHIBIT_FLAG_SUSPEND,
            server::{REQUEST_IFACE, SESSION_IFACE},
        },
    };

    use super::*;

    fn test_model(
        system_connected: bool,
        replace: bool,
    ) -> (PortalDaemonModel, Arc<Mutex<Option<String>>>, CommandSender<PortalCommand>) {
        let (cmd_tx, _bridge) = command_bridge::<PortalServerState, PortalCommand>(
            Redispatcher::to::<PortalDaemonModel>(PortalDaemonAction::Command),
        )
        .unwrap();
        let exit_error = Arc::new(Mutex::new(None));
        let (model, _gs_store) = PortalDaemonModel::new(
            &ShellConfig::default(),
            system_connected,
            replace,
            None,
            &cmd_tx,
            Arc::clone(&exit_error),
        );
        (model, exit_error, cmd_tx)
    }

    fn name_owner_changed_signal(name: &str, old_owner: &str, new_owner: &str) -> ReceivedMessage {
        let msg = Message::signal("/org/freedesktop/DBus", DBUS_INTERFACE, "NameOwnerChanged")
            .arg(name)
            .arg(old_owner)
            .arg(new_owner);
        ReceivedMessage { msg, fds: Vec::new() }
    }

    fn inhibit_method_call(serial: u32, handle: &str, flags: u32) -> ReceivedMessage {
        let mut msg =
            Message::method_call(PORTAL_BUS_NAME, PORTAL_OBJECT_PATH, INHIBIT_IFACE, "Inhibit")
                .arg(Value::ObjectPath(handle.to_string()))
                .arg("org.example.App")
                .arg("")
                .arg(flags)
                .arg(Value::dict_sv(vec![(
                    "reason".to_string(),
                    Value::String("Playing media".to_string()),
                )]));
        msg.serial = serial;
        msg.sender = Some(":1.10".to_string());
        ReceivedMessage { msg, fds: Vec::new() }
    }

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

    #[test]
    fn frontend_name_loss_closes_all_without_quitting() {
        let (mut model, exit_error, _cmd_tx) = test_model(false, false);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let closed = Arc::new(AtomicUsize::new(0));
        let closed_cb = Arc::clone(&closed);
        let req_path = "/org/freedesktop/portal/desktop/request/1/r1";
        let sess_path = "/org/freedesktop/portal/desktop/session/1/s1";
        state
            .queue_export_request(
                req_path.to_string(),
                Box::new(move || {
                    closed_cb.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();
        let closed_cb2 = Arc::clone(&closed);
        state
            .queue_export_session(
                sess_path.to_string(),
                Box::new(move || {
                    closed_cb2.fetch_add(1, Ordering::SeqCst);
                }),
            )
            .unwrap();
        state.apply_pending_ops(&mut model.server);
        assert!(model.server.has_interface(req_path, REQUEST_IFACE));
        assert!(model.server.has_interface(sess_path, SESSION_IFACE));

        model
            .process(
                &mut state,
                PortalDaemonAction::InboundSignal(name_owner_changed_signal(
                    FRONTEND_BUS_NAME,
                    ":1.99",
                    "",
                )),
                &mut dispatcher,
            )
            .unwrap();

        assert_eq!(closed.load(Ordering::SeqCst), 2);
        assert!(!model.server.has_path(req_path));
        assert!(!model.server.has_path(sess_path));
        assert!(!model.stopped);
        assert!(!dispatcher.shutdown_requested());
        assert!(exit_error.lock().unwrap().is_none());
    }

    fn name_lost_signal(name: &str) -> ReceivedMessage {
        let msg = Message::signal("/org/freedesktop/DBus", DBUS_INTERFACE, "NameLost").arg(name);
        ReceivedMessage { msg, fds: Vec::new() }
    }

    fn name_acquired_signal(name: &str) -> ReceivedMessage {
        let msg =
            Message::signal("/org/freedesktop/DBus", DBUS_INTERFACE, "NameAcquired").arg(name);
        ReceivedMessage { msg, fds: Vec::new() }
    }

    #[test]
    fn portal_bus_name_loss_triggers_shutdown_but_self_acquisition_does_not() {
        let (mut model, exit_error, _cmd_tx) = test_model(false, false);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        // Losing an unrelated name (e.g. our unique name) should NOT shut down.
        model
            .process(
                &mut state,
                PortalDaemonAction::InboundSignal(name_lost_signal(":1.42")),
                &mut dispatcher,
            )
            .unwrap();
        assert!(!model.stopped);
        assert!(!dispatcher.shutdown_requested());

        // Acquiring PORTAL_BUS_NAME ourselves (NameAcquired) should NOT shut down.
        model
            .process(
                &mut state,
                PortalDaemonAction::InboundSignal(name_acquired_signal(PORTAL_BUS_NAME)),
                &mut dispatcher,
            )
            .unwrap();
        assert!(!model.stopped);
        assert!(!dispatcher.shutdown_requested());

        // NameOwnerChanged for PORTAL_BUS_NAME is ignored (only FRONTEND_BUS_NAME is watched).
        model
            .process(
                &mut state,
                PortalDaemonAction::InboundSignal(name_owner_changed_signal(
                    PORTAL_BUS_NAME,
                    ":1.42",
                    ":1.77",
                )),
                &mut dispatcher,
            )
            .unwrap();
        assert!(!model.stopped);
        assert!(!dispatcher.shutdown_requested());

        // Unicast NameLost(PORTAL_BUS_NAME) triggers shutdown.
        model
            .process(
                &mut state,
                PortalDaemonAction::InboundSignal(name_lost_signal(PORTAL_BUS_NAME)),
                &mut dispatcher,
            )
            .unwrap();

        assert!(model.stopped);
        assert!(dispatcher.shutdown_requested());
        assert!(exit_error.lock().unwrap().is_none());
        let session_actions = dispatcher.test_take_actions_for::<DbusAction, _>(SESSION_CONN_ID);
        assert!(session_actions
            .iter()
            .any(|a| matches!(a, DbusAction::Stop)));
        assert!(dispatcher.test_has_queued_action::<CommandBridgeAction<PortalCommand>>(|a| {
            matches!(a, CommandBridgeAction::Stop)
        }));
        assert!(dispatcher.test_has_queued_action::<PortalWatcherAction>(|a| {
            matches!(a, PortalWatcherAction::Stop)
        }));
    }

    #[test]
    fn request_name_unexpected_code_records_error_and_shuts_down() {
        let (mut model, exit_error, _cmd_tx) = test_model(false, false);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        // Primary owner succeeds.
        let ok_reply = ReceivedMessage {
            msg: Message::method_return(1, Some(":1.42".to_string()))
                .arg(bus::REQUEST_NAME_REPLY_PRIMARY_OWNER),
            fds: Vec::new(),
        };
        model
            .process(
                &mut state,
                PortalDaemonAction::RequestNameReply(Ok(ok_reply)),
                &mut dispatcher,
            )
            .unwrap();
        assert!(!model.stopped);
        assert!(!dispatcher.shutdown_requested());
        assert!(exit_error.lock().unwrap().is_none());

        // Unexpected reply code (EXISTS = 3) records error and shuts down.
        let exists_reply = ReceivedMessage {
            msg: Message::method_return(2, Some(":1.42".to_string()))
                .arg(bus::REQUEST_NAME_REPLY_EXISTS),
            fds: Vec::new(),
        };
        model
            .process(
                &mut state,
                PortalDaemonAction::RequestNameReply(Ok(exists_reply)),
                &mut dispatcher,
            )
            .unwrap();
        assert!(model.stopped);
        assert!(dispatcher.shutdown_requested());
        let recorded = exit_error
            .lock()
            .unwrap()
            .clone()
            .expect("recorded exit error");
        assert!(recorded.contains(PORTAL_BUS_NAME));
        assert!(recorded.contains("--replace"));
    }

    #[test]
    fn pending_login1_inhibit_without_system_bus_completes_cleanly_with_none() {
        let (mut model, _exit_error, _cmd_tx) = test_model(false, false);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let req_path = "/org/freedesktop/portal/desktop/request/1/inhibit1";
        model
            .process(
                &mut state,
                PortalDaemonAction::InboundMethodCall(inhibit_method_call(
                    10,
                    req_path,
                    INHIBIT_FLAG_SUSPEND,
                )),
                &mut dispatcher,
            )
            .unwrap();

        assert!(state.pending_login1_inhibits.is_empty());
        assert!(model.in_flight_login1.is_empty());
        assert!(model.server.has_interface(req_path, REQUEST_IFACE));

        let sent = dispatcher.test_take_actions_for::<DbusAction, _>(SESSION_CONN_ID);
        assert_eq!(sent.len(), 1);
        match &sent[0] {
            DbusAction::Send { msg, .. } => {
                assert_eq!(msg.kind, MessageType::MethodReturn);
                assert_eq!(msg.reply_serial, Some(10));
            }
            other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(other)),
        }
    }

    #[test]
    fn pending_login1_inhibit_with_system_bus_handles_reply_and_disconnect() {
        let (mut model, _exit_error, _cmd_tx) = test_model(true, false);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        let req_path = "/org/freedesktop/portal/desktop/request/1/inhibit2";
        model
            .process(
                &mut state,
                PortalDaemonAction::InboundMethodCall(inhibit_method_call(
                    20,
                    req_path,
                    INHIBIT_FLAG_SUSPEND,
                )),
                &mut dispatcher,
            )
            .unwrap();

        assert!(state.pending_login1_inhibits.is_empty());
        assert_eq!(model.in_flight_login1.len(), 1);
        assert!(!model.server.has_interface(req_path, REQUEST_IFACE));

        let sys_actions = dispatcher.test_take_actions_for::<DbusAction, _>(SYSTEM_CONN_ID);
        assert_eq!(sys_actions.len(), 1);
        match &sys_actions[0] {
            DbusAction::Call { msg, .. } => {
                assert_eq!(msg.destination(), Some(LOGIN1_DEST));
                assert_eq!(msg.path(), Some(LOGIN1_MANAGER_PATH));
                assert_eq!(msg.interface(), Some(LOGIN1_MANAGER_IFACE));
                assert_eq!(msg.member(), Some("Inhibit"));
            }
            other => panic!("unexpected system DbusAction: {:?}", std::mem::discriminant(other)),
        }

        // Simulate login1 returning an error — still completes Inhibit call cleanly.
        model
            .process(
                &mut state,
                PortalDaemonAction::Login1InhibitReply {
                    pending_id: 1,
                    result: Err(DbusError::RemoteError {
                        name: "org.freedesktop.DBus.Error.ServiceUnknown".to_string(),
                        message: "no login1".to_string(),
                    }),
                },
                &mut dispatcher,
            )
            .unwrap();

        assert!(model.in_flight_login1.is_empty());
        assert!(model.server.has_interface(req_path, REQUEST_IFACE));
        let sent = dispatcher.test_take_actions_for::<DbusAction, _>(SESSION_CONN_ID);
        assert_eq!(sent.len(), 1);
        assert!(matches!(&sent[0], DbusAction::Send { msg, .. } if msg.reply_serial == Some(20)));

        // Also test a valid UnixFd reply and an out-of-bounds UnixFd index.
        let req_path_fd = "/org/freedesktop/portal/desktop/request/1/inhibit3";
        model
            .process(
                &mut state,
                PortalDaemonAction::InboundMethodCall(inhibit_method_call(
                    21,
                    req_path_fd,
                    INHIBIT_FLAG_SUSPEND,
                )),
                &mut dispatcher,
            )
            .unwrap();
        let (_r, fd) = create_signal_pipe().unwrap();
        model
            .process(
                &mut state,
                PortalDaemonAction::Login1InhibitReply {
                    pending_id: 2,
                    result: Ok(ReceivedMessage {
                        msg: Message::method_return(1, Some(":1.42".to_string()))
                            .arg(Value::UnixFd(0)),
                        fds: vec![fd],
                    }),
                },
                &mut dispatcher,
            )
            .unwrap();
        assert!(model.server.has_interface(req_path_fd, REQUEST_IFACE));
        let sent_fd = dispatcher.test_take_actions_for::<DbusAction, _>(SESSION_CONN_ID);
        assert_eq!(sent_fd.len(), 1);
        assert!(
            matches!(&sent_fd[0], DbusAction::Send { msg, .. } if msg.reply_serial == Some(21))
        );

        // System disconnect disables system_connected without shutting down the daemon.
        model
            .process(
                &mut state,
                PortalDaemonAction::SystemDisconnected(DbusError::Closed),
                &mut dispatcher,
            )
            .unwrap();
        assert!(!model.system_connected);
        assert!(!model.stopped);
        assert!(!dispatcher.shutdown_requested());
    }

    struct DummyEisClient;

    impl tema_shell::portal::input_capture::InputCaptureEisClient for DummyEisClient {
        fn session_id(&self) -> u64 {
            1
        }
        fn set_barriers(
            &self,
            _barriers: Vec<tema_shell::portal::eis_client::EisBarrierSpec>,
        ) -> Result<Vec<u32>, String> {
            Ok(Vec::new())
        }
        fn enable_capture(&self) -> Result<(), String> {
            Ok(())
        }
        fn disable_capture(&self) -> Result<(), String> {
            Ok(())
        }
        fn release_capture(&self, _cursor_pos: Option<(f64, f64)>) -> Result<(), String> {
            Ok(())
        }
        fn close(&self) {}
    }

    #[test]
    fn ipc_event_updates_stores_emits_signals_and_shutdown_stops_watcher() {
        use tema_shell::portal::{
            global_shortcuts::GlobalShortcutPathEvent, input_capture::InputCaptureZone,
        };

        let (mut model, _exit_error, _cmd_tx) = test_model(false, false);
        let mut state = PortalServerState::new();
        let mut dispatcher = Dispatcher::<PortalServerState>::default();

        // 1. SessionLockChanged updates inhibit_store and emits StateChanged.
        let inhibit_sess = "/org/freedesktop/portal/desktop/session/1/inhibit_mon";
        model.inhibit_store.insert_session(inhibit_sess.to_string());
        model
            .process(
                &mut state,
                PortalDaemonAction::IpcEvent(PortalIpcEvent::SessionLockChanged(true)),
                &mut dispatcher,
            )
            .unwrap();
        assert!(model.inhibit_store.screensaver_active());
        let lock_sends = dispatcher.test_take_actions_for::<DbusAction, _>(SESSION_CONN_ID);
        assert_eq!(lock_sends.len(), 1);
        match &lock_sends[0] {
            DbusAction::Send { msg, .. } => {
                assert_eq!(msg.kind, MessageType::Signal);
                assert_eq!(msg.interface(), Some(INHIBIT_IFACE));
                assert_eq!(msg.member(), Some("StateChanged"));
                assert_eq!(msg.body()[0], Value::ObjectPath(inhibit_sess.to_string()));
            }
            other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(other)),
        }

        // 2. OutputsChanged updates ic_store and emits ZonesChanged for started sessions.
        let ic_sess = "/org/freedesktop/portal/desktop/session/1/ic_1";
        assert!(model
            .ic_store
            .create_session(ic_sess.to_string(), "org.example.App".to_string()));
        assert!(model.ic_store.begin_start(ic_sess).is_some());
        let (_r, eis_fd) = create_signal_pipe().unwrap();
        assert!(model
            .ic_store
            .finish_start(
                ic_sess,
                input_capture::SUPPORTED_CAPABILITIES,
                Arc::new(Mutex::new(Box::new(DummyEisClient))),
                eis_fd,
                None,
            )
            .is_ok());
        let output = tema_ipc::Output {
            name: "DP-1".to_string(),
            make: "TestMake".to_string(),
            model: "TestModel".to_string(),
            description: "Test Output".to_string(),
            enabled: true,
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
            refresh_mhz: 60_000,
            scale: 2.0,
            active_workspace: Some("1".to_string()),
            powered: true,
            modes: Vec::new(),
            mirror_of: None,
            supersample: None,
        };
        model
            .process(
                &mut state,
                PortalDaemonAction::IpcEvent(PortalIpcEvent::OutputsChanged(vec![output])),
                &mut dispatcher,
            )
            .unwrap();
        let (zones, zone_set) = model.ic_store.current_zones();
        assert_eq!(zone_set, 1);
        assert_eq!(zones, vec![InputCaptureZone { width: 1920, height: 1080, x: 0, y: 0 }]);
        let ic_sends = dispatcher.test_take_actions_for::<DbusAction, _>(SESSION_CONN_ID);
        assert_eq!(ic_sends.len(), 1);
        match &ic_sends[0] {
            DbusAction::Send { msg, .. } => {
                assert_eq!(msg.kind, MessageType::Signal);
                assert_eq!(msg.interface(), Some(INPUT_CAPTURE_IFACE));
                assert_eq!(msg.member(), Some("ZonesChanged"));
                assert_eq!(msg.body()[0], Value::ObjectPath(ic_sess.to_string()));
            }
            other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(other)),
        }

        // 3. GlobalShortcut emits Activated signal on GLOBAL_SHORTCUTS_IFACE.
        let gs_sess = "/org/freedesktop/portal/desktop/session/1/gs_1";
        model
            .process(
                &mut state,
                PortalDaemonAction::IpcEvent(PortalIpcEvent::GlobalShortcut(
                    GlobalShortcutPathEvent {
                        session_handle: gs_sess.to_string(),
                        shortcut_id: "toggle".to_string(),
                        timestamp: 1234,
                        activated: true,
                    },
                )),
                &mut dispatcher,
            )
            .unwrap();
        let gs_sends = dispatcher.test_take_actions_for::<DbusAction, _>(SESSION_CONN_ID);
        assert_eq!(gs_sends.len(), 1);
        match &gs_sends[0] {
            DbusAction::Send { msg, .. } => {
                assert_eq!(msg.kind, MessageType::Signal);
                assert_eq!(msg.interface(), Some(GLOBAL_SHORTCUTS_IFACE));
                assert_eq!(msg.member(), Some("Activated"));
                assert_eq!(msg.body()[0], Value::ObjectPath(gs_sess.to_string()));
                assert_eq!(msg.body()[1], Value::String("toggle".to_string()));
                assert_eq!(msg.body()[2], Value::Uint64(1234));
            }
            other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(other)),
        }

        // 4. shutdown_daemon dispatches PortalIpcWatcherAction::Stop and subsequent IpcEvents are ignored.
        model.shutdown_daemon(&mut state, &mut dispatcher);
        assert!(model.stopped);
        assert!(dispatcher.shutdown_requested());
        assert!(dispatcher.test_has_queued_action::<PortalIpcWatcherAction>(|a| {
            matches!(a, PortalIpcWatcherAction::Stop)
        }));
        let shutdown_sends = dispatcher.test_take_actions_for::<DbusAction, _>(SESSION_CONN_ID);
        assert!(shutdown_sends.iter().any(|a| matches!(a, DbusAction::Stop)));

        model
            .process(
                &mut state,
                PortalDaemonAction::IpcEvent(PortalIpcEvent::SessionLockChanged(false)),
                &mut dispatcher,
            )
            .unwrap();
        assert!(model.inhibit_store.screensaver_active());
        assert!(dispatcher
            .test_take_actions_for::<DbusAction, _>(SESSION_CONN_ID)
            .is_empty());
    }

    enum CollectorAction {
        Command(PortalCommand),
    }

    impl ModelAction for CollectorAction {}

    struct CollectorModel {
        commands: std::rc::Rc<std::cell::RefCell<Vec<PortalCommand>>>,
    }

    impl Model for CollectorModel {
        type State = PortalServerState;
        type Action = CollectorAction;

        fn process(
            &mut self,
            _state: &mut PortalServerState,
            action: Self::Action,
            dispatcher: &mut Dispatcher<PortalServerState>,
        ) -> Result<(), ModelFailure> {
            match action {
                CollectorAction::Command(cmd) => {
                    self.commands.borrow_mut().push(cmd);
                    dispatcher.dispatch(PortalWatcherAction::Stop);
                    dispatcher.request_shutdown(ShutdownReason::Quit);
                }
            }
            Ok(())
        }
    }

    fn unique_watcher_test_dir(prefix: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn portal_watcher_model_reloads_on_config_write() {
        let dir = unique_watcher_test_dir("tema-portal-watcher-config-test");
        let cfg_path = dir.join("config.kdl");
        std::fs::write(&cfg_path, "theme {\n    highlight \"#112233\"\n}\n").unwrap();

        let watcher = ConfigWatcher::new(cfg_path.clone()).expect("init config watcher");
        let (sig_read_fd, _sig_write_fd) = create_signal_pipe().unwrap();

        // Trigger an inotify CLOSE_WRITE event before starting Runner so Poll resolves immediately.
        std::fs::write(&cfg_path, "theme {\n    highlight \"#445566\"\n}\n").unwrap();

        let commands = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut runner = Runner::with_state(PortalServerState::new());
        runner.add_model(Box::new(IoUringState::<PortalServerState>::try_new().unwrap()));
        runner.add_model(Box::new(PortalWatcherModel::new(
            sig_read_fd,
            cfg_path,
            Some(watcher),
            Redispatcher::to::<CollectorModel>(CollectorAction::Command),
        )));
        runner.add_model(Box::new(CollectorModel { commands: std::rc::Rc::clone(&commands) }));

        let mut dispatcher = Dispatcher::default();
        dispatcher.dispatch(PortalWatcherAction::Start);
        // Duplicate Start must be idempotent.
        dispatcher.dispatch(PortalWatcherAction::Start);
        let outcome = runner.run(dispatcher);

        assert_eq!(outcome.reason, ShutdownReason::Quit);
        assert_eq!(outcome.code, 0);
        let recorded = commands.borrow();
        assert_eq!(recorded.len(), 1);
        match &recorded[0] {
            PortalCommand::ConfigReloaded(cfg) => {
                assert_eq!(cfg.theme.highlight, tema_shell::config::Rgba::rgb(0x44, 0x55, 0x66));
            }
            _ => panic!("expected PortalCommand::ConfigReloaded"),
        }

        drop(_sig_write_fd);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn portal_watcher_model_triggers_shutdown_on_signal_pipe() {
        let (sig_read_fd, sig_write_fd) = create_signal_pipe().unwrap();
        write_wakeup_byte(&sig_write_fd);

        let commands = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut runner = Runner::with_state(PortalServerState::new());
        runner.add_model(Box::new(IoUringState::<PortalServerState>::try_new().unwrap()));
        runner.add_model(Box::new(PortalWatcherModel::new(
            sig_read_fd,
            PathBuf::from("/nonexistent-tema-portal-watcher-signal-test/config.kdl"),
            None,
            Redispatcher::to::<CollectorModel>(CollectorAction::Command),
        )));
        runner.add_model(Box::new(CollectorModel { commands: std::rc::Rc::clone(&commands) }));

        let mut dispatcher = Dispatcher::default();
        dispatcher.dispatch(PortalWatcherAction::Start);
        let outcome = runner.run(dispatcher);

        assert_eq!(outcome.reason, ShutdownReason::Quit);
        assert_eq!(outcome.code, 0);
        let recorded = commands.borrow();
        assert_eq!(recorded.len(), 1);
        assert!(matches!(recorded[0], PortalCommand::Shutdown));

        drop(sig_write_fd);
    }
}
