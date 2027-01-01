#![feature(iter_array_chunks, arbitrary_self_types)]
#![allow(dead_code)]

macro_rules! wayland_id {
    ($($name:ident,)+) => ($(
        #[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, derive_more::From, derive_more::Into)]
        pub struct $name(pub(super) u32);
        impl From<WaylandId> for $name {
            fn from(value: WaylandId) -> Self {
                Self(value.0)
            }
        }
        impl From<NewId> for $name {
            fn from(value: NewId) -> Self {
                Self(value.0)
            }
        }
        impl From<$name> for WaylandId {
            fn from(value: $name) -> Self {
                Self(value.0)
            }
        }
        impl $name {
            pub fn null_or<T, F: FnOnce($name) -> T>(self, fun: F) -> Option<T> {
                if u32::from(self) == 0 {
                    None
                } else {
                    Some(fun(self))
                }
            }
            pub fn null_or_ok<T, E, F: FnOnce($name) -> Result<T, E>>(self, fun: F) -> Result<Option<T>, E> {
                if u32::from(self) == 0 {
                    Ok(None)
                } else {
                    Ok(Some(fun(self)?))
                }
            }
            pub fn to_opt(self) -> Option<Self> {
                if u32::from(self) == 0 {
                    None
                } else {
                    Some(self)
                }
            }
        }
        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                let Self(this) = self;
                // no vertical alignment
                f.write_fmt(format_args!("{}({})", stringify!($name), this))
            }
        }
    )+)
}

macro_rules! index_map_id {
    ($name:ident) => {
        #[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name {
            index: u32,
            generation: u32,
        }
        impl $name {
            pub const fn from_parts(index: u32, generation: u32) -> Self {
                Self { index, generation }
            }

            pub fn invalid() -> Self {
                Self { index: u32::MAX, generation: u32::MAX }
            }

            pub const fn index(self) -> u32 {
                self.index
            }

            pub const fn generation(self) -> u32 {
                self.generation
            }

            pub const fn as_u64(self) -> u64 {
                ((self.generation as u64) << 32) | (self.index as u64)
            }
        }

        impl crate::state::IndexMapKey for $name {
            fn from_parts(index: u32, generation: u32) -> Self {
                Self { index, generation }
            }

            fn index(self) -> u32 {
                self.index
            }

            fn generation(self) -> u32 {
                self.generation
            }
        }

        #[cfg(test)]
        impl From<usize> for $name {
            fn from(value: usize) -> Self {
                Self::from_parts(value.try_into().unwrap(), 0)
            }
        }
    };
}

macro_rules! model_instance_id {
    ($vis:vis $name:ident => $model:path) => {
        #[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, derive_more::From)]
        $vis struct $name(u64);

        impl crate::runner::ModelInstanceId for $name {
            type Model = $model;

            fn into_raw(self) -> u64 {
                self.0
            }
        }
    };
}

/// Cache any data
#[allow(unused)]
macro_rules! cache {
    ($F:ty, $compute:expr) => {{
        // Initializer is `const`.
        // Note that the macro `thread_local!` uses internally the
        // unstable `#[thread_local]`.
        // We use `ManuallyDrop` to avoid dealing with destructor state
        // so it's fast.
        // The destructor won't be run, but we don't care.
        //
        // See
        // https://github.com/rust-lang/rust/blob/635c4a5e612b0ee8af6615635599702d3dce9906/library/std/src/sys/common/thread_local/fast_local.rs#

        use std::cell::RefCell;
        use std::mem::ManuallyDrop;

        thread_local! {
            static CACHE: ManuallyDrop<RefCell<Option<Box<$F>>>> =
                const { ManuallyDrop::new(RefCell::new(Option::None)) };
        }

        CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if let Some(cached) = cache.as_ref() {
                return (**cached).clone();
            }
            let data = $compute;
            let _ = cache.insert(Box::new(data.clone()));
            data
        })
    }};
}

use std::time::Duration;

use nix::sys::timerfd::{self, TimerFd, TimerFlags, TimerSetTimeFlags};

use {globals::Globals, state::State};

use crate::{
    clients::ClientManager,
    io_uring::model::IoUringState,
    runner::{Dispatcher, ExitOutcome, Runner},
    udev::Udev,
};

mod animation_config;
mod anr;
mod anr_timer;
mod async_shm;
mod buffer_content;
mod capture;
mod capture_dmabuf;
mod clients;
mod color;
mod commit_gate;
mod config;
mod content_type_timer;
mod cpu_worker;
mod cursor;
mod dbus;
pub(crate) use tema_dbus::wire as dbus_wire;
mod dmabuf;
mod dmabuf_feedback;
mod drm;
mod eis;
mod gbm;
mod global_shortcuts;
mod globals;
mod idle_inhibit;
mod idle_policy;
mod indexmap;
mod input;
mod io_uring;
mod ipc;
mod kdl_config;
mod kms;
mod libinput;
mod logger;
mod night_light;
mod object;
mod output_management;
mod output_power;
mod output_scale;
mod process;
#[cfg(test)]
mod protocol;
mod protocol_generated;
mod queue;
mod region;
mod render;
mod root_geometry;
pub mod runner;
mod scene;
mod scheduler;
mod seat;
mod seats;
mod security_context;
mod session;
mod session_lock;
mod session_store;
mod shm_sigbus;
mod signals;
mod smooth_scroll;
mod state;
pub(crate) mod svg_cursor;
mod sync;
#[cfg(test)]
mod test_support;
mod tiling;
mod toplevel_icon;
mod transform;
mod udev;
mod udmabuf;
mod utils;
mod virtual_output;
mod visual_animation;
mod wayland_objects;
mod window;
mod window_rules;
mod window_switcher;
mod wire_scale;
mod x11;
mod xkb;
mod xwayland;

/// Master switch for incremental damage (surface commits, output damage, partial GL redraw,
/// `FB_DAMAGE_CLIPS`, buffer age, occlusion, etc.). When `false`, code paths should fall back
/// to full-frame invalidation and full redraws. Compile-time only; change and rebuild to toggle.
pub const ENABLE_DAMAGE: bool = true;

fn make_timer(duration: Duration) -> TimerFd {
    let timer = timerfd::TimerFd::new(
        timerfd::ClockId::CLOCK_MONOTONIC,
        TimerFlags::TFD_CLOEXEC | TimerFlags::TFD_NONBLOCK,
    )
    .unwrap();
    timer
        .set(timerfd::Expiration::OneShot(duration.into()), TimerSetTimeFlags::empty())
        .unwrap();
    timer
}

fn main() -> std::process::ExitCode {
    if std::env::var_os("RUST_BACKTRACE").is_none() {
        std::env::set_var("RUST_BACKTRACE", "1");
    }
    // Limit glibc arenas before spawning `reaper` and `forker` so all three
    // processes stay bounded; `mallopt` resets automatically across `exec`.
    tune_glibc_arenas();
    let reaper = process::become_reaped();
    match process::count_threads() {
        Ok(1) => {}
        Ok(threads) => abort_startup(&format!(
            "tema: expected one thread before starting the forker, found {threads}"
        )),
        Err(error) => abort_startup(&format!("tema: could not count threads: {error}")),
    }
    let forker = process::spawn_forker(Some(reaper));
    // Set after `spawn_forker` (still single-threaded) so user apps launched
    // by the forker never inherit `mesa_glthread=false`.
    if std::env::var_os("mesa_glthread").is_none() {
        std::env::set_var("mesa_glthread", "false");
    }
    if let Err(error) = logger::install() {
        eprintln!("failed to install logger: {error}");
        if let Err(error) = &forker {
            eprintln!("failed to start the forker: {error}");
        }
        return std::process::ExitCode::from(1);
    }
    if let Err(error) = &forker {
        log::error!("failed to start the forker: {error}");
    }
    // After the forker exists: it, and the programs it spawns, keep the original soft
    // limit, which is what they expect. Only the compositor needs the room.
    match process::raise_nofile_limit() {
        Ok(previous) => log::debug!("RLIMIT_NOFILE soft limit was {previous}"),
        Err(error) => log::warn!("could not raise RLIMIT_NOFILE: {error}"),
    }
    match start_compositor(forker.ok()) {
        Ok(outcome) => {
            log::info!("compositor stopped: {outcome}");
            log::logger().flush();
            std::process::ExitCode::from(u8::try_from(outcome.code).unwrap_or(1))
        }
        Err(error) => {
            log::error!("startup failed: {error}");
            log::logger().flush();
            std::process::ExitCode::from(1)
        }
    }
}

fn tune_glibc_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

pub(crate) fn trim_glibc_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        let _ = libc::malloc_trim(0);
    }
}

fn abort_startup(message: &str) -> ! {
    eprintln!("{message}");
    let _ = std::io::Write::flush(&mut std::io::stderr());
    std::process::abort();
}

fn start_compositor(forker: Option<process::ForkerHandle>) -> Result<ExitOutcome, StartupError> {
    // use std::any::Any;

    // dbus2::init().unwrap();

    // egl::init();

    // return;

    // use khronos_egl::api::EGL1_5;
    // let lib = unsafe {
    //     libloading::Library::new("libEGL.so.1").expect("unable to find libEGL.so.1")
    // };

    // const EGL_PLATFORM_GBM_KHR: u32 = 0x31D7;

    // let egl = unsafe {
    //     khronos_egl::DynamicInstance::<khronos_egl::EGL1_5>::load_required()
    //         .expect("Unable to load libEGL.so or libEGL.so.1")
    // };

    // let egl = Arc::new(egl);

    // // let egl2 = egl.clone();

    // egl.bind_api(khronos_egl::OPENGL_ES_API)
    //    .expect("unable to select OpenGL API");

    render::gles::init().map_err(StartupError::Egl)?;

    // egl.get_platform_display(EGL_PLATFORM_GBM_KHR, native_display, &[]);

    // let get_platform_display_ext = egl.get_proc_address("eglGetPlatformDisplayEXT").unwrap();

    // eglCreatePlatformWindowSurface

    // return;

    // egl.

    // egl.

    // khronos_egl::Instance::new(khronos_egl::Static);

    // let xkb = xkb::Xkb::new();

    // log::info!("hello");

    let mut xkb = xkb::Xkb::try_new().map_err(StartupError::Xkb)?;
    let (config, config_errors) = config::RuntimeConfig::load_initial_with_errors(&xkb);
    if config.input.keyboard.layout != "us"
        || !config.input.keyboard.variant.is_empty()
        || !config.input.keyboard.options.is_empty()
    {
        if let Err(err) = xkb.reload_names(
            &config.input.keyboard.layout,
            &config.input.keyboard.variant,
            Some(&config.input.keyboard.options),
        ) {
            log::warn!("failed to apply configured keyboard layout: {err}; falling back to us");
        }
    }
    let keyboard = xkb.create_keyboard_state();

    let mut globals = Globals::new();
    globals.initialize();
    if !config.color_management.enabled {
        globals.remove_interface("wp_color_manager_v1");
    }

    let mut state = State::new(globals, config, keyboard, xkb);
    state.config_errors = config_errors;
    let mut startup_dispatcher = Dispatcher::default();
    config::apply_general_settings(&mut state, &mut startup_dispatcher);

    let dbus = dbus::Dbus::new().map_err(StartupError::Dbus)?;

    let udev = Udev::new().map_err(StartupError::Udev)?;
    let libinput = libinput::Libinput::new();

    // protocol::gen().unwrap();
    // return;

    let uring = Box::new(IoUringState::try_new().map_err(StartupError::Ring)?);
    let client_manager = ClientManager::new().map_err(StartupError::Socket)?;
    let ipc_server = match ipc::IpcServer::new() {
        Ok(server) => Some(server),
        Err(error) => {
            log::error!("ipc socket bind failed: {error}");
            None
        }
    };
    let eis_server = match eis::control::EisControlServer::new() {
        Ok(server) => Some(server),
        Err(error) => {
            log::error!("eis control socket bind failed: {error}");
            None
        }
    };
    let config_watcher =
        Box::new(config::ConfigWatcher::try_new(&state.config).map_err(StartupError::Config)?);

    let general = state.config.general.clone();
    let import_environment = general.import_environment;
    let exec_once = general.exec_once.clone();
    state.ipc_enabled = ipc_server.is_some();
    state.session_store =
        session_store::SessionStore::default_path().map(session_store::SessionStore::load);
    session::sync_session_manager_global(&mut state, &mut startup_dispatcher);
    let start_session_store = state.session_store.is_some();
    shm_sigbus::install().map_err(StartupError::ShmSigbus)?;
    let signals = Box::new(signals::SignalHandler::install().map_err(StartupError::Signals)?);
    state.cpu_worker = Some(cpu_worker::CpuWorker::new_default().map_err(StartupError::CpuWorker)?);
    let xwayland_enabled = state.config.xwayland.enabled;
    let mut runner = Runner::with_state(state);
    runner.add_model(uring);
    runner.add_model(dbus);
    runner.add_model(udev);
    runner.add_model(libinput);
    runner.add_model(Box::new(scheduler::IdleScheduler::new()));
    runner.add_model(Box::new(commit_gate::CommitGateModel::new()));
    runner.add_model(Box::new(content_type_timer::ContentTypeTimer::new()));
    runner.add_model(Box::new(smooth_scroll::SmoothScrollTimer::new()));
    runner.add_model(Box::new(cpu_worker::CpuWorkerModel::new()));
    runner.add_model(Box::new(async_shm::AsyncShmModel::new()));
    runner.add_model(Box::new(anr_timer::AnrTimer::new()));
    if start_session_store {
        runner.add_model(Box::new(
            session_store::model::SessionStoreModel::new().map_err(StartupError::SessionStore)?,
        ));
    }
    runner.add_model(client_manager);
    let start_ipc = ipc_server.is_some();
    if let Some(ipc_server) = ipc_server {
        runner.add_model(ipc_server);
    }
    let start_eis = eis_server.is_some();
    if let Some(eis_server) = eis_server {
        runner.add_model(eis_server);
    }
    runner.add_model(config_watcher);
    runner.add_model(Box::new(drm::VisualAnimationPump::new()));
    runner.add_model(signals);
    runner.add_model(Box::new(process::ProcessManager::new(forker, !utils::is_x11())));
    let mut xwayland = xwayland::Xwayland::new();

    let mut dispatcher = Dispatcher::default();
    dispatcher.start::<ClientManager>();
    if start_ipc {
        dispatcher.start::<ipc::IpcServer>();
    }
    if start_eis {
        dispatcher.start::<eis::control::EisControlServer>();
    }
    dispatcher.start::<process::ProcessManager>();
    for (key, value) in process::default_environment() {
        dispatcher.dispatch(process::ProcessManagerAction::SetEnv { key, value: Some(value) });
    }
    // After the forker has the default environment, and before Xwayland, so
    // DISPLAY is queued ahead of any later spawn. The compositor's own
    // environment is unchanged. The Wayland socket already exists.
    dispatcher.dispatch(process::ProcessManagerAction::SetExportEnabled(import_environment));
    dispatcher.dispatch(process::ProcessManagerAction::ExportEnv {
        vars: process::activation_environment(),
    });
    config::dispatch_cursor_environment(&general, &mut dispatcher);
    xwayland.start_at_boot(xwayland_enabled, &mut dispatcher);
    runner.add_model(Box::new(xwayland));
    dispatcher.start::<xwayland::Xwayland>();
    dispatcher.start::<libinput::Libinput>();
    dispatcher.start::<scheduler::IdleScheduler>();
    dispatcher.start::<config::ConfigWatcher>();
    dispatcher.start::<drm::VisualAnimationPump>();
    dispatcher.start::<signals::SignalHandler>();
    dispatcher.start::<cpu_worker::CpuWorkerModel>();
    config::dispatch_exec_once(&exec_once, &mut dispatcher);

    // let timer = make_timer(Duration::from_secs(10));

    // if !utils::is_x11() {
    //     dispatcher.dispatch(IoUringAction::Poll {
    //         id: None,
    //         fd: timer.as_fd().as_raw_fd(),
    //         dispatch_to: Redispatcher::to_any(|_res| {
    //             eprintln!("ON_TIMEOUT");
    //             std::process::abort();
    //         }),
    //     });

    //     std::thread::spawn(|| {
    //         std::thread::sleep(Duration::from_millis(500));
    //         let _output = std::process::Command::new("fish")
    //             .args(&[
    //                 "-c",
    //                 // "env -u DISPLAY env WAYLAND_DISPLAY=/var/run/user/1000/wayland-1 vlc",
    //                 // "env -u DISPLAY env WAYLAND_DISPLAY=/var/run/user/1000/wayland-1 alacritty",
    //                 // "env -u DISPLAY env WAYLAND_DISPLAY=/var/run/user/1000/wayland-1 /home/sebastien/github/client-toolkit/target/debug/examples/generic_simple_window",
    //                 // "env -u DISPLAY env WAYLAND_DISPLAY=/var/run/user/1000/tema-0 /home/sebastien/github/wayland-rs/target/debug/examples/simple_window",
    //                 // "env -u DISPLAY env WAYLAND_DISPLAY=/var/run/user/1000/tema-0 /usr/bin/wev",
    //                 "env -u DISPLAY env WAYLAND_DISPLAY=/var/run/user/1000/tema-0 alacritty",
    //                 // "env -u DISPLAY env WAYLAND_DISPLAY=/var/run/user/1000/tema-0 /home/sebastien/github/weston/build/clients/weston-simple-egl",
    //             ])
    //             .status()
    //             .unwrap();
    //         //     .piped()
    //         //     .output()
    //         //     .unwrap();
    //         // eprintln!("command stdout={}", String::from_utf8(output.stdout).unwrap());
    //         // eprintln!("command stderr={}", String::from_utf8(output.stderr).unwrap());
    //     });
    // }

    Ok(runner.run(dispatcher))
}

enum StartupError {
    Egl(String),
    Xkb(String),
    Dbus(dbus::DbusError),
    Udev(std::io::Error),
    Ring(std::io::Error),
    Socket(clients::SocketBindError),
    Config(std::io::Error),
    ShmSigbus(std::io::Error),
    Signals(signals::SignalInstallError),
    SessionStore(std::io::Error),
    CpuWorker(std::io::Error),
}

impl std::fmt::Display for StartupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Egl(error) => write!(formatter, "egl: {error}"),
            Self::Xkb(error) => write!(formatter, "xkb: {error}"),
            Self::Dbus(error) => write!(formatter, "dbus: {error}"),
            Self::Udev(error) => write!(formatter, "udev: {error}"),
            Self::Ring(error) => write!(formatter, "io_uring: {error}"),
            Self::Socket(error) => write!(formatter, "wayland socket: {error}"),
            Self::Config(error) => write!(formatter, "config watcher: {error}"),
            Self::ShmSigbus(error) => write!(formatter, "SIGBUS handler: {error}"),
            Self::Signals(error) => write!(formatter, "signals: {error}"),
            Self::SessionStore(error) => write!(formatter, "session store: {error}"),
            Self::CpuWorker(error) => write!(formatter, "cpu worker: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{trim_glibc_heap, tune_glibc_arenas};

    #[test]
    fn main_glibc_hygiene_smoke() {
        tune_glibc_arenas();
        trim_glibc_heap();
    }
}
