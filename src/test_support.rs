//! Shared helpers for `#[cfg(test)]` modules under `src/`.

use crate::{
    clients::{Client, ClientId, RawEvent, RawRequest, Resolved},
    config::RuntimeConfig,
    drm::ARGB8888,
    globals::Globals,
    input::SurfaceFocus,
    protocol_generated::{
        WlBufferId, WlSubsurfaceId, WlSurfaceId, XdgSurfaceId, XdgToplevelId, XdgWmBaseId,
    },
    runner::Dispatcher,
    state::{
        BackendOutputRef, DrmId, FractionalScale, ObjectId, Output, OutputBackend, OutputMode,
        State,
    },
    wayland_objects::{
        wl_buffer::{NewWlBufferParams, WlBuffer},
        wl_shm_pool::shared_memory_from_bytes,
        wl_subsurface::WlSubsurface,
        wl_surface::{Role, WlSurface},
        xdg_surface::{xdg_toplevel::XdgToplevel, XdgSurface},
    },
    xkb::Xkb,
};

pub fn state_for_tests() -> State {
    let mut state = state_for_tests_with_config(RuntimeConfig::default());
    // The runtime default reserves a 1px frame. Tests that are not about that
    // frame start from a zero border and set `decorations.border.size` themselves.
    state.config.decorations.border.size = 0;
    state.config.animations.set_workspace_duration_msec(0);
    state
        .config
        .animations
        .set_duration_msec(crate::animation_config::AnimationNode::Windows, 0);
    state
        .config
        .animations
        .set_duration_msec(crate::animation_config::AnimationNode::WindowsMove, 0);
    state
}

pub fn state_for_tests_with_config(config: RuntimeConfig) -> State {
    let xkb = Xkb::new();
    let keyboard = xkb.create_keyboard_state();
    let mut globals = Globals::new();
    globals.initialize();
    State::new(globals, config, keyboard, xkb)
}

pub fn resolved_wl_surface(state: &State, object_id: ObjectId) -> Resolved<WlSurfaceId> {
    let surface = state
        .objects
        .try_ref_object::<WlSurface>(object_id)
        .unwrap();
    Resolved::new(surface.client_id(), surface.surface_id(), object_id)
}

/// Root `WlSurface` for client 1, wl object version 6.
pub fn insert_root_surface(state: &mut State, wl_surface_id: u32) -> ObjectId {
    let wl_id = WlSurfaceId::from(wl_surface_id);
    let object_id = state.insert_object(WlSurface::new(wl_id, ClientId::from_raw(1), 6));
    state.register_root_surface(Resolved::new(ClientId::from_raw(1), wl_id, object_id));
    object_id
}

/// Registers a window for `root` when tests need managed state without an `xdg_toplevel`.
pub fn insert_window(state: &mut State, root: Resolved<WlSurfaceId>) -> crate::window::WindowId {
    if let Some(window) = state.window_for_root(root) {
        return window;
    }
    let window = state.allocate_window_id();
    state.insert_window(window, root, ObjectId::from(1_000_000usize));
    window
}

/// Attaches an `xdg_surface` + `xdg_toplevel` role to `wl_surface` for tests.
pub fn attach_test_xdg_toplevel(
    state: &mut State,
    wl_surface: Resolved<WlSurfaceId>,
) -> (Resolved<XdgSurfaceId>, Resolved<XdgToplevelId>) {
    static NEXT_TEST_XDG_ID: std::sync::atomic::AtomicU32 =
        std::sync::atomic::AtomicU32::new(100_000);
    let xdg_raw = NEXT_TEST_XDG_ID.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
    let toplevel_raw = xdg_raw + 1;
    let client_id = wl_surface.client_id();
    let client = Client::new_for_tests(client_id);
    let mut dispatcher = Dispatcher::default();
    let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
    wl_surface
        .ref_mut(state)
        .set_role(Role::XdgSurface, &mut client_dispatcher)
        .unwrap();

    let xdg_id = XdgSurfaceId::from(xdg_raw);
    let xdg_oid = state.insert_object(XdgSurface::new(
        xdg_id,
        Resolved::new(client_id, XdgWmBaseId::from(1), ObjectId::from(1usize)),
        wl_surface,
        7,
    ));
    let xdg_surface = Resolved::new(client_id, xdg_id, xdg_oid);
    wl_surface.ref_mut(state).set_xdg_surface_impl(xdg_surface);

    let window = state
        .window_for_root(wl_surface)
        .unwrap_or_else(|| state.allocate_window_id());
    let toplevel_id = XdgToplevelId::from(toplevel_raw);
    let toplevel_oid = state.insert_object(XdgToplevel::new(toplevel_id, xdg_surface, 7, window));
    let toplevel = Resolved::new(client_id, toplevel_id, toplevel_oid);
    toplevel.ref_mut(state).bind_object_id(toplevel_oid);
    xdg_surface
        .ref_mut(state)
        .test_assign_toplevel_role(toplevel);
    (xdg_surface, toplevel)
}

/// Marks an existing root `wl_surface` as a shown unmanaged Xwayland surface for tests.
pub fn mark_test_xwayland_shown(state: &mut State, surface: Resolved<WlSurfaceId>) {
    let surface_ref = surface.ref_mut(state);
    assert!(surface_ref.assign_xwayland_role());
    surface_ref.set_xwayland_shown(true);
}

/// Registers `surface` as a root, gives it a window, and makes that window the
/// fullscreen window of its workspace. Insert the output first.
pub fn make_fullscreen_root(
    state: &mut State,
    surface: Resolved<WlSurfaceId>,
) -> crate::window::WindowId {
    state.register_root_surface(surface);
    let window = insert_window(state, surface);
    let workspace_id = state.root_surface_workspace(surface).unwrap();
    assert!(state
        .workspaces
        .try_get_mut(workspace_id)
        .unwrap()
        .layout
        .set_fullscreen(Some(window)));
    window
}

pub fn insert_wl_subsurface(
    state: &mut State,
    client_id: ClientId,
    id: WlSubsurfaceId,
    surface_object_id: ObjectId,
    parent_object_id: ObjectId,
) -> Resolved<WlSubsurfaceId> {
    let object_id = state.insert_object(WlSubsurface::new(
        id,
        resolved_wl_surface(state, surface_object_id),
        resolved_wl_surface(state, parent_object_id),
    ));
    Resolved::new(client_id, id, object_id)
}

pub fn insert_wl_subsurface_client1(
    state: &mut State,
    id: WlSubsurfaceId,
    surface_object_id: ObjectId,
    parent_object_id: ObjectId,
) -> Resolved<WlSubsurfaceId> {
    insert_wl_subsurface(state, ClientId::from_raw(1), id, surface_object_id, parent_object_id)
}

/// Synthetic [`Output`] for unit tests (60Hz mode, no gamma/CTM, scale 1).
pub fn test_output(
    backend: BackendOutputRef,
    drm_crtc_id: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    name: impl Into<String>,
) -> Output {
    Output {
        backend: OutputBackend::Drm { drm_id: backend.drm_id, crtc_id: drm_crtc_id },
        global_name: None,
        gamma_lut_size: 0,
        ctm_supported: false,
        external_ctm: None,
        vrr_capable: false,
        vrr_policy_enabled: false,
        vrr_enabled: false,
        tearing_active: false,
        vrr_range: None,
        gamma_control_object_id: None,
        x,
        y,
        physical_width: 0,
        physical_height: 0,
        scale: FractionalScale::ONE,
        transform: 0,
        make: String::new(),
        model: String::new(),
        name: name.into(),
        description: String::new(),
        enabled: true,
        powered: true,
        current_mode: OutputMode { width, height, refresh_millihz: 60_000 },
        preferred_mode: None,
        drr_refresh_millihz: None,
        drr_stepped_down: false,
        color_description: crate::color::ColorManager::new().srgb_gamma22(),
        management: Default::default(),
        mirror_of: None,
        active_supersample: None,
        scene_dirty_gen: std::cell::Cell::new(1),
        last_scale_diagnostic: std::cell::Cell::new(None),
    }
}

/// Same as [`test_output`], with display name `output-{drm_crtc_id}`.
pub fn test_output_with_crtc_name(
    backend: BackendOutputRef,
    drm_crtc_id: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Output {
    test_output(backend, drm_crtc_id, x, y, width, height, format!("output-{drm_crtc_id}"))
}

/// Output on DRM backend id **1**, CRTC **1**, name `output-1`.
pub fn test_output_drm1(x: i32, y: i32, width: i32, height: i32) -> Output {
    test_output(BackendOutputRef::new(DrmId::from(1usize)), 1, x, y, width, height, "output-1")
}

/// Output on DRM backend id **1** with a chosen CRTC id; name `output-{drm_crtc_id}`.
pub fn test_output_drm1_crtc(drm_crtc_id: u32, x: i32, y: i32, width: i32, height: i32) -> Output {
    test_output_with_crtc_name(
        BackendOutputRef::new(DrmId::from(1usize)),
        drm_crtc_id,
        x,
        y,
        width,
        height,
    )
}

/// Output on DRM backend id **0**, origin, name `test-output` (common XDG / workspace tests).
pub fn test_output_drm0_wh(width: i32, height: i32) -> Output {
    test_output(BackendOutputRef::new(DrmId::from(0usize)), 1, 0, 0, width, height, "test-output")
}

pub fn test_resolved_wl_surface(
    client_id: ClientId,
    surface_id: u32,
    object_id: ObjectId,
) -> Resolved<WlSurfaceId> {
    Resolved::new(client_id, surface_id.into(), object_id)
}

/// `ClientId::from_raw(1)`, `WlSurfaceId` and [`ObjectId`] all from the same `raw` index.
pub fn test_resolved_wl_surface_client1(raw: usize) -> Resolved<WlSurfaceId> {
    Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(raw as u32), ObjectId::from(raw))
}

pub fn test_client_and_dispatcher(raw: u64) -> (Client, Dispatcher) {
    (Client::new_for_tests(ClientId::from_raw(raw)), Dispatcher::default())
}

/// Minimal ARGB8888 SHM buffer (`stride = 4 * width`).
pub fn insert_test_shm_buffer(
    state: &mut State,
    _client_id: ClientId,
    buffer_id: WlBufferId,
    width: i32,
    height: i32,
) -> ObjectId {
    let byte_len = (width.max(1) * height.max(1) * 4) as usize;
    let bytes = vec![0u8; byte_len];
    state.insert_object(
        WlBuffer::new(NewWlBufferParams {
            id: buffer_id,
            offset: 0,
            width,
            height,
            stride: width.saturating_mul(4),
            format: &ARGB8888,
            mem: shared_memory_from_bytes(&bytes),
        })
        .unwrap(),
    )
}

/// Finalize a [`RawEvent`] built in tests (mirrors `(&*event.into_bytes()).try_into().unwrap()`).
pub fn raw_request_from_event(event: RawEvent) -> RawRequest<'static> {
    (&*event.into_bytes()).try_into().unwrap()
}

/// `xdg_surface.get_toplevel` request bytes for tests.
pub fn get_toplevel_request(
    xdg_surface_id: XdgSurfaceId,
    toplevel_id: XdgToplevelId,
) -> RawRequest<'static> {
    let mut event = RawEvent::new(xdg_surface_id.into(), 1, 1);
    event.id(toplevel_id);
    raw_request_from_event(event)
}

pub fn focus_for_surface(
    client_id: ClientId,
    surface_id: WlSurfaceId,
    object_id: ObjectId,
) -> SurfaceFocus {
    SurfaceFocus::new(Resolved::new(client_id, surface_id, object_id))
}

pub fn fake_focus(client_id: ClientId, surface_id: WlSurfaceId) -> SurfaceFocus {
    focus_for_surface(client_id, surface_id, ObjectId::from(0usize))
}

/// A memfd holding `bytes`, for requests that take a file fd.
pub fn memfd_with_bytes(bytes: &[u8]) -> std::os::fd::OwnedFd {
    use std::{
        io::Write,
        os::fd::{FromRawFd, OwnedFd},
    };
    let raw = unsafe { libc::memfd_create(c"tema-test".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(raw >= 0, "memfd_create failed: {}", std::io::Error::last_os_error());
    let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(raw) });
    file.write_all(bytes).unwrap();
    OwnedFd::from(file)
}

/// Temporary directory removed on drop.
#[derive(Debug)]
pub struct Temp(std::path::PathBuf);

impl Temp {
    pub fn new_dir() -> std::io::Result<Self> {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        loop {
            let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = base.join(format!("tema-test-{pid}-{id}"));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }

    pub fn as_path(&self) -> &std::path::Path {
        &self.0
    }
}

impl AsRef<std::path::Path> for Temp {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

impl std::ops::Deref for Temp {
    type Target = std::path::Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
