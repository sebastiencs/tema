use std::{
    collections::{HashMap, HashSet},
    os::fd::{BorrowedFd, RawFd},
};

use nix::{
    errno::Errno,
    poll::{poll, PollFd, PollFlags, PollTimeout},
};

use {
    super::{
        proto::{
            self, wl_buffer, wl_callback, wl_display, wl_keyboard, wl_output, wl_pointer,
            wl_registry, wl_seat, wl_shm, wl_surface, wp_cursor_shape_manager_v1,
            wp_fractional_scale_manager_v1, wp_fractional_scale_v1, wp_viewport, wp_viewporter,
            zwlr_layer_shell_v1, zwlr_layer_surface_v1, Anchor, SeatCapabilities,
        },
        shm::ShmBuffer,
        wire::{WaylandSocket, WireError, WL_DISPLAY_ID},
        xkb::ClientXkb,
    },
    crate::config::Rgba,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputInfo {
    pub global_name: u32,
    pub wl_output_id: u32,
    pub name: Option<String>,
    pub width: i32,
    pub height: i32,
    pub scale: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerSurfaceIds {
    pub surface_id: u32,
    pub layer_surface_id: u32,
    pub fractional_scale_id: Option<u32>,
    pub viewport_id: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ShellEvent {
    OutputReady(OutputInfo),
    OutputRemoved { wl_output_id: u32 },
    LayerConfigured { surface_id: u32, serial: u32, width: u32, height: u32 },
    LayerClosed { surface_id: u32 },
    FractionalScale { surface_id: u32, scale_120: u32 },
    PointerEnter { surface_id: u32, serial: u32, x: f64, y: f64 },
    PointerLeave { surface_id: u32 },
    PointerMotion { surface_id: u32, x: f64, y: f64 },
    PointerButton { surface_id: u32, button: u32, pressed: bool },
    Key { keysym: u32, utf8: String, pressed: bool },
    BufferReleased { buffer_id: u32 },
    FrameDone { surface_id: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObjectKind {
    Display,
    Registry,
    SyncCallback,
    FrameCallback { surface_id: u32 },
    Compositor,
    Shm,
    Output,
    Seat,
    Pointer,
    Keyboard,
    CursorShapeManager,
    CursorShapeDevice,
    FractionalScaleManager,
    FractionalScale { surface_id: u32 },
    Viewporter,
    Viewport,
    LayerShell,
    Surface,
    LayerSurface { surface_id: u32 },
    Buffer,
}

pub struct WaylandClient {
    socket: WaylandSocket,
    objects: HashMap<u32, ObjectKind>,
    completed_syncs: HashSet<u32>,
    compositor_id: Option<u32>,
    shm_id: Option<u32>,
    seat_id: Option<u32>,
    pointer_id: Option<u32>,
    keyboard_id: Option<u32>,
    cursor_shape_manager_id: Option<u32>,
    cursor_shape_device_id: Option<u32>,
    fractional_scale_manager_id: Option<u32>,
    viewporter_id: Option<u32>,
    layer_shell_id: Option<u32>,
    layer_shell_version: u32,
    outputs: Vec<OutputInfo>,
    output_versions: HashMap<u32, u32>,
    pointer_surface_id: Option<u32>,
    xkb: ClientXkb,
}

impl WaylandClient {
    pub fn connect() -> Result<Self, WireError> {
        let socket = WaylandSocket::connect_env()?;
        Self::connect_with_socket(socket)
    }

    fn connect_with_socket(socket: WaylandSocket) -> Result<Self, WireError> {
        let mut objects = HashMap::new();
        objects.insert(WL_DISPLAY_ID, ObjectKind::Display);

        let mut client = Self {
            socket,
            objects,
            completed_syncs: HashSet::new(),
            compositor_id: None,
            shm_id: None,
            seat_id: None,
            pointer_id: None,
            keyboard_id: None,
            cursor_shape_manager_id: None,
            cursor_shape_device_id: None,
            fractional_scale_manager_id: None,
            viewporter_id: None,
            layer_shell_id: None,
            layer_shell_version: 0,
            outputs: Vec::new(),
            output_versions: HashMap::new(),
            pointer_surface_id: None,
            xkb: ClientXkb::new(),
        };

        let registry_id = client.socket.alloc_id();
        client.objects.insert(registry_id, ObjectKind::Registry);
        client
            .socket
            .send(wl_display::get_registry(WL_DISPLAY_ID, registry_id));

        // Roundtrip 1: collect and bind globals.
        client.roundtrip()?;
        // Roundtrip 2: receive initial wl_output v4 metadata and wl_seat capabilities.
        client.roundtrip()?;

        if client.compositor_id.is_none() {
            return Err(WireError::InvalidMessage("missing Wayland global wl_compositor".into()));
        }
        if client.shm_id.is_none() {
            return Err(WireError::InvalidMessage("missing Wayland global wl_shm".into()));
        }
        if client.layer_shell_id.is_none() {
            return Err(WireError::InvalidMessage(
                "missing Wayland global zwlr_layer_shell_v1".into(),
            ));
        }

        Ok(client)
    }

    fn roundtrip(&mut self) -> Result<(), WireError> {
        let cb_id = self.socket.alloc_id();
        self.objects.insert(cb_id, ObjectKind::SyncCallback);
        self.socket.send(wl_display::sync(WL_DISPLAY_ID, cb_id));

        loop {
            let _ = self.dispatch_pending()?;
            if self.completed_syncs.remove(&cb_id) {
                return Ok(());
            }

            self.flush()?;

            let mut events = PollFlags::POLLIN;
            if self.has_pending_write() {
                events |= PollFlags::POLLOUT;
            }
            let fd = unsafe { BorrowedFd::borrow_raw(self.socket.as_raw_fd()) };
            let mut pollfds = [PollFd::new(fd, events)];
            match poll(&mut pollfds, PollTimeout::NONE) {
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(e) => return Err(WireError::Io(e.into())),
            }
        }
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }

    pub fn has_pending_write(&self) -> bool {
        self.socket.has_pending_write()
    }

    pub fn flush(&mut self) -> Result<(), WireError> {
        self.socket.flush()
    }

    pub fn outputs(&self) -> &[OutputInfo] {
        &self.outputs
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_layer_surface(
        &mut self,
        output_id: Option<u32>,
        layer: u32,
        namespace: &str,
        width: u32,
        height: u32,
        anchor: Anchor,
        exclusive_zone: i32,
        kb_interactivity: u32,
    ) -> Result<LayerSurfaceIds, WireError> {
        let compositor_id = self
            .compositor_id
            .ok_or_else(|| WireError::InvalidMessage("missing wl_compositor".into()))?;
        let layer_shell_id = self
            .layer_shell_id
            .ok_or_else(|| WireError::InvalidMessage("missing zwlr_layer_shell_v1".into()))?;

        let surface_id = self.socket.alloc_id();
        self.objects.insert(surface_id, ObjectKind::Surface);
        self.socket
            .send(proto::wl_compositor::create_surface(compositor_id, surface_id));

        let layer_surface_id = self.socket.alloc_id();
        self.objects
            .insert(layer_surface_id, ObjectKind::LayerSurface { surface_id });
        self.socket.send(zwlr_layer_shell_v1::get_layer_surface(
            layer_shell_id,
            layer_surface_id,
            surface_id,
            output_id,
            layer,
            namespace,
        ));

        self.socket
            .send(zwlr_layer_surface_v1::set_size(layer_surface_id, width, height));
        self.socket
            .send(zwlr_layer_surface_v1::set_anchor(layer_surface_id, anchor));
        self.socket
            .send(zwlr_layer_surface_v1::set_exclusive_zone(layer_surface_id, exclusive_zone));

        let effective_kb = if kb_interactivity == zwlr_layer_surface_v1::KB_ON_DEMAND
            && self.layer_shell_version < 4
        {
            zwlr_layer_surface_v1::KB_NONE
        } else {
            kb_interactivity
        };
        self.socket
            .send(zwlr_layer_surface_v1::set_keyboard_interactivity(
                layer_surface_id,
                effective_kb,
            ));

        let fractional_scale_id = self.fractional_scale_manager_id.map(|mgr_id| {
            let fs_id = self.socket.alloc_id();
            self.objects
                .insert(fs_id, ObjectKind::FractionalScale { surface_id });
            self.socket
                .send(wp_fractional_scale_manager_v1::get_fractional_scale(
                    mgr_id, fs_id, surface_id,
                ));
            fs_id
        });

        let viewport_id = self.viewporter_id.map(|vp_mgr_id| {
            let vp_id = self.socket.alloc_id();
            self.objects.insert(vp_id, ObjectKind::Viewport);
            self.socket
                .send(wp_viewporter::get_viewport(vp_mgr_id, vp_id, surface_id));
            vp_id
        });

        self.socket.send(wl_surface::commit(surface_id));

        Ok(LayerSurfaceIds {
            surface_id,
            layer_surface_id,
            fractional_scale_id,
            viewport_id,
        })
    }

    pub fn ack_and_present_solid(
        &mut self,
        ids: &LayerSurfaceIds,
        serial: Option<u32>,
        logical_w: u32,
        logical_h: u32,
        scale_120: u32,
        color: Rgba,
    ) -> Result<ShmBuffer, WireError> {
        let shm_id = self
            .shm_id
            .ok_or_else(|| WireError::InvalidMessage("missing wl_shm".into()))?;

        let logical_w = logical_w.max(1);
        let logical_h = logical_h.max(1);

        if let Some(serial) = serial {
            self.socket
                .send(zwlr_layer_surface_v1::ack_configure(ids.layer_surface_id, serial));
        }

        let (phys_w, phys_h) = if let Some(viewport_id) = ids.viewport_id {
            self.socket.send(wp_viewport::set_destination(
                viewport_id,
                logical_w as i32,
                logical_h as i32,
            ));
            let w = ((u64::from(logical_w) * u64::from(scale_120) + 60) / 120).max(1) as u32;
            let h = ((u64::from(logical_h) * u64::from(scale_120) + 60) / 120).max(1) as u32;
            (w, h)
        } else {
            (logical_w, logical_h)
        };

        let mut buffer = ShmBuffer::create_solid(&mut self.socket, shm_id, phys_w, phys_h, color)?;
        buffer.busy = true;
        self.objects.insert(buffer.buffer_id, ObjectKind::Buffer);

        self.socket
            .send(wl_surface::attach(ids.surface_id, Some(buffer.buffer_id), 0, 0));
        self.socket.send(wl_surface::damage_buffer(
            ids.surface_id,
            0,
            0,
            phys_w as i32,
            phys_h as i32,
        ));
        self.socket.send(wl_surface::commit(ids.surface_id));

        Ok(buffer)
    }

    pub fn update_layer_surface_bar(
        &mut self,
        ids: &LayerSurfaceIds,
        anchor: Anchor,
        height: u32,
        exclusive_zone: i32,
    ) {
        self.socket
            .send(zwlr_layer_surface_v1::set_size(ids.layer_surface_id, 0, height));
        self.socket
            .send(zwlr_layer_surface_v1::set_anchor(ids.layer_surface_id, anchor));
        self.socket
            .send(zwlr_layer_surface_v1::set_exclusive_zone(ids.layer_surface_id, exclusive_zone));
        self.socket.send(wl_surface::commit(ids.surface_id));
    }

    pub fn destroy_buffer(&mut self, buffer_id: u32) {
        self.socket.send(wl_buffer::destroy(buffer_id));
    }

    pub fn request_frame(&mut self, surface_id: u32) {
        let cb_id = self.socket.alloc_id();
        self.objects
            .insert(cb_id, ObjectKind::FrameCallback { surface_id });
        self.socket.send(wl_surface::frame(surface_id, cb_id));
    }

    pub fn set_cursor_shape(&mut self, enter_serial: u32, shape: u32) {
        if let Some(device_id) = self.cursor_shape_device_id {
            self.socket
                .send(proto::wp_cursor_shape_device_v1::set_shape(device_id, enter_serial, shape));
        }
    }

    pub fn dispatch_pending(&mut self) -> Result<Vec<ShellEvent>, WireError> {
        let messages = self.socket.read_messages()?;
        let mut events = Vec::new();

        for msg in messages {
            let Some(&kind) = self.objects.get(&msg.object_id) else {
                continue;
            };

            match kind {
                ObjectKind::Display => {
                    if let Some(evt) = wl_display::decode(msg.opcode, &msg.payload)? {
                        match evt {
                            wl_display::Event::Error { object_id, code, message } => {
                                return Err(WireError::ProtocolError {
                                    object_id,
                                    code,
                                    message: message.to_string(),
                                });
                            }
                            wl_display::Event::DeleteId { id } => {
                                self.objects.remove(&id);
                                self.socket.recycle_id(id);
                            }
                        }
                    }
                }
                ObjectKind::Registry => {
                    if let Some(evt) = wl_registry::decode(msg.opcode, &msg.payload)? {
                        match evt {
                            wl_registry::Event::Global { name, interface, version } => {
                                self.bind_global(msg.object_id, name, interface, version);
                            }
                            wl_registry::Event::GlobalRemove { name } => {
                                if let Some(pos) =
                                    self.outputs.iter().position(|o| o.global_name == name)
                                {
                                    let info = self.outputs.remove(pos);
                                    if let Some(ver) =
                                        self.output_versions.remove(&info.wl_output_id)
                                    {
                                        if ver >= 3 {
                                            self.socket.send(wl_output::release(info.wl_output_id));
                                        }
                                    }
                                    events.push(ShellEvent::OutputRemoved {
                                        wl_output_id: info.wl_output_id,
                                    });
                                }
                            }
                        }
                    }
                }
                ObjectKind::SyncCallback => {
                    if let Some(wl_callback::Event::Done { .. }) =
                        wl_callback::decode(msg.opcode, &msg.payload)?
                    {
                        self.completed_syncs.insert(msg.object_id);
                    }
                }
                ObjectKind::FrameCallback { surface_id } => {
                    if let Some(wl_callback::Event::Done { .. }) =
                        wl_callback::decode(msg.opcode, &msg.payload)?
                    {
                        events.push(ShellEvent::FrameDone { surface_id });
                    }
                }
                ObjectKind::Shm => {
                    let _ = wl_shm::decode(msg.opcode, &msg.payload)?;
                }
                ObjectKind::Output => {
                    if let Some(evt) = wl_output::decode(msg.opcode, &msg.payload)? {
                        if let Some(info) = self
                            .outputs
                            .iter_mut()
                            .find(|o| o.wl_output_id == msg.object_id)
                        {
                            match evt {
                                wl_output::Event::Mode { flags, width, height, .. } => {
                                    if flags.contains(proto::OutputModeFlags::CURRENT) {
                                        info.width = width;
                                        info.height = height;
                                    }
                                }
                                wl_output::Event::Scale { factor } => {
                                    info.scale = factor;
                                }
                                wl_output::Event::Name { name } => {
                                    info.name = Some(name.to_string());
                                }
                                wl_output::Event::Done => {
                                    events.push(ShellEvent::OutputReady(info.clone()));
                                }
                                wl_output::Event::Geometry { .. }
                                | wl_output::Event::Description { .. } => {}
                            }
                        }
                    }
                }
                ObjectKind::Seat => {
                    if let Some(evt) = wl_seat::decode(msg.opcode, &msg.payload)? {
                        match evt {
                            wl_seat::Event::Capabilities { capabilities } => {
                                self.handle_seat_capabilities(msg.object_id, capabilities);
                            }
                            wl_seat::Event::Name { .. } => {}
                        }
                    }
                }
                ObjectKind::Pointer => {
                    if let Some(evt) = wl_pointer::decode(msg.opcode, &msg.payload)? {
                        match evt {
                            wl_pointer::Event::Enter {
                                serial,
                                surface_id,
                                surface_x,
                                surface_y,
                            } => {
                                self.pointer_surface_id = Some(surface_id);
                                events.push(ShellEvent::PointerEnter {
                                    surface_id,
                                    serial,
                                    x: surface_x,
                                    y: surface_y,
                                });
                            }
                            wl_pointer::Event::Leave { surface_id, .. } => {
                                if self.pointer_surface_id == Some(surface_id) {
                                    self.pointer_surface_id = None;
                                }
                                events.push(ShellEvent::PointerLeave { surface_id });
                            }
                            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                                if let Some(surface_id) = self.pointer_surface_id {
                                    events.push(ShellEvent::PointerMotion {
                                        surface_id,
                                        x: surface_x,
                                        y: surface_y,
                                    });
                                }
                            }
                            wl_pointer::Event::Button { button, state, .. } => {
                                events.push(ShellEvent::PointerButton {
                                    surface_id: self.pointer_surface_id.unwrap_or(0),
                                    button,
                                    pressed: state == wl_pointer::BUTTON_PRESSED,
                                });
                            }
                            wl_pointer::Event::Axis { .. } | wl_pointer::Event::Frame => {}
                        }
                    }
                }
                ObjectKind::Keyboard => {
                    if let Some(evt) = wl_keyboard::decode(
                        msg.opcode,
                        &msg.payload,
                        self.socket.inbound_fds_mut(),
                    )? {
                        match evt {
                            wl_keyboard::Event::Keymap { format, fd, size } => {
                                if format == wl_keyboard::KEYMAP_FORMAT_XKB_V1 {
                                    if let Err(err) = self.xkb.load_keymap_fd(fd, size) {
                                        log::warn!("failed to load XKB keymap: {err}");
                                    }
                                } else {
                                    // Always pop and drop the fd even when format != XKB_V1 so the
                                    // connection-level SCM_RIGHTS queue never drifts out of sync.
                                    drop(fd);
                                }
                            }
                            wl_keyboard::Event::Key { key, state, .. } => {
                                let pressed = state != wl_keyboard::KEY_RELEASED;
                                let (keysym, utf8) = self.xkb.decode_key(key);
                                events.push(ShellEvent::Key { keysym, utf8, pressed });
                            }
                            wl_keyboard::Event::Modifiers {
                                mods_depressed,
                                mods_latched,
                                mods_locked,
                                group,
                                ..
                            } => {
                                self.xkb.update_modifiers(
                                    mods_depressed,
                                    mods_latched,
                                    mods_locked,
                                    group,
                                );
                            }
                            wl_keyboard::Event::Enter { .. }
                            | wl_keyboard::Event::Leave { .. }
                            | wl_keyboard::Event::RepeatInfo { .. } => {}
                        }
                    }
                }
                ObjectKind::Surface => {
                    let _ = wl_surface::decode(msg.opcode, &msg.payload)?;
                }
                ObjectKind::Buffer => {
                    if let Some(wl_buffer::Event::Release) =
                        wl_buffer::decode(msg.opcode, &msg.payload)?
                    {
                        events.push(ShellEvent::BufferReleased { buffer_id: msg.object_id });
                    }
                }
                ObjectKind::FractionalScale { surface_id } => {
                    if let Some(wp_fractional_scale_v1::Event::PreferredScale { scale_120 }) =
                        wp_fractional_scale_v1::decode(msg.opcode, &msg.payload)?
                    {
                        events.push(ShellEvent::FractionalScale { surface_id, scale_120 });
                    }
                }
                ObjectKind::LayerSurface { surface_id } => {
                    if let Some(evt) = zwlr_layer_surface_v1::decode(msg.opcode, &msg.payload)? {
                        match evt {
                            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                                events.push(ShellEvent::LayerConfigured {
                                    surface_id,
                                    serial,
                                    width,
                                    height,
                                });
                            }
                            zwlr_layer_surface_v1::Event::Closed => {
                                events.push(ShellEvent::LayerClosed { surface_id });
                            }
                        }
                    }
                }
                ObjectKind::Compositor
                | ObjectKind::CursorShapeManager
                | ObjectKind::CursorShapeDevice
                | ObjectKind::FractionalScaleManager
                | ObjectKind::Viewporter
                | ObjectKind::Viewport
                | ObjectKind::LayerShell => {}
            }
        }

        Ok(events)
    }

    fn bind_global(&mut self, registry_id: u32, name: u32, interface: &str, version: u32) {
        match interface {
            proto::wl_compositor::INTERFACE if self.compositor_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(4);
                self.objects.insert(id, ObjectKind::Compositor);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.compositor_id = Some(id);
            }
            wl_shm::INTERFACE if self.shm_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::Shm);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.shm_id = Some(id);
            }
            wl_output::INTERFACE => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(4);
                self.objects.insert(id, ObjectKind::Output);
                self.output_versions.insert(id, bind_ver);
                self.outputs.push(OutputInfo {
                    global_name: name,
                    wl_output_id: id,
                    name: None,
                    width: 0,
                    height: 0,
                    scale: 1,
                });
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
            }
            wl_seat::INTERFACE if self.seat_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(5);
                self.objects.insert(id, ObjectKind::Seat);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.seat_id = Some(id);
            }
            wp_cursor_shape_manager_v1::INTERFACE if self.cursor_shape_manager_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::CursorShapeManager);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.cursor_shape_manager_id = Some(id);
                if let (Some(ptr_id), None) = (self.pointer_id, self.cursor_shape_device_id) {
                    let dev_id = self.socket.alloc_id();
                    self.objects.insert(dev_id, ObjectKind::CursorShapeDevice);
                    self.socket
                        .send(wp_cursor_shape_manager_v1::get_pointer(id, dev_id, ptr_id));
                    self.cursor_shape_device_id = Some(dev_id);
                }
            }
            wp_fractional_scale_manager_v1::INTERFACE
                if self.fractional_scale_manager_id.is_none() =>
            {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::FractionalScaleManager);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.fractional_scale_manager_id = Some(id);
            }
            wp_viewporter::INTERFACE if self.viewporter_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(1);
                self.objects.insert(id, ObjectKind::Viewporter);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.viewporter_id = Some(id);
            }
            zwlr_layer_shell_v1::INTERFACE if self.layer_shell_id.is_none() => {
                let id = self.socket.alloc_id();
                let bind_ver = version.min(4);
                self.objects.insert(id, ObjectKind::LayerShell);
                self.socket
                    .send(wl_registry::bind(registry_id, name, interface, bind_ver, id));
                self.layer_shell_id = Some(id);
                self.layer_shell_version = bind_ver;
            }
            _ => {}
        }
    }

    fn handle_seat_capabilities(&mut self, seat_id: u32, caps: SeatCapabilities) {
        if caps.contains(SeatCapabilities::POINTER) && self.pointer_id.is_none() {
            let ptr_id = self.socket.alloc_id();
            self.objects.insert(ptr_id, ObjectKind::Pointer);
            self.socket.send(wl_seat::get_pointer(seat_id, ptr_id));
            self.pointer_id = Some(ptr_id);

            if let (Some(mgr_id), None) =
                (self.cursor_shape_manager_id, self.cursor_shape_device_id)
            {
                let dev_id = self.socket.alloc_id();
                self.objects.insert(dev_id, ObjectKind::CursorShapeDevice);
                self.socket
                    .send(wp_cursor_shape_manager_v1::get_pointer(mgr_id, dev_id, ptr_id));
                self.cursor_shape_device_id = Some(dev_id);
            }
        }

        if caps.contains(SeatCapabilities::KEYBOARD) && self.keyboard_id.is_none() {
            let kb_id = self.socket.alloc_id();
            self.objects.insert(kb_id, ObjectKind::Keyboard);
            self.socket.send(wl_seat::get_keyboard(seat_id, kb_id));
            self.keyboard_id = Some(kb_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::wayland::wire::{MsgBuilder, MsgReader},
        nix::sys::memfd::{memfd_create, MFdFlags},
        std::{ffi::CStr, os::unix::net::UnixStream},
    };

    fn send_evt(server: &mut WaylandSocket, msg: crate::wayland::wire::EncodedMessage) {
        server.send(msg);
        server.flush().unwrap();
    }

    fn evt_global(
        registry_id: u32,
        name: u32,
        iface: &str,
        version: u32,
    ) -> crate::wayland::wire::EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(name).str(iface).u32(version);
        b.finish(registry_id, wl_registry::evt::GLOBAL)
    }

    fn evt_callback_done(cb_id: u32) -> crate::wayland::wire::EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(0);
        b.finish(cb_id, wl_callback::evt::DONE)
    }

    #[test]
    fn client_two_roundtrip_startup_handles_non_xkb_keymap_unknown_opcode_and_zero_scale() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();

        let server_thread = std::thread::spawn(move || {
            let mut server = WaylandSocket::from_stream(server_stream);

            // Wait for get_registry + sync #1
            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        let mut r = MsgReader::new(&m.payload);
                        registry_id = Some(r.u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        let mut r = MsgReader::new(&m.payload);
                        sync1_id = Some(r.u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            // Advertise globals
            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "wl_output", 4));
            send_evt(&mut server, evt_global(registry_id, 4, "wl_seat", 5));
            send_evt(&mut server, evt_global(registry_id, 5, "wp_viewporter", 1));
            send_evt(&mut server, evt_global(registry_id, 6, "wp_fractional_scale_manager_v1", 1));
            send_evt(&mut server, evt_global(registry_id, 7, "zwlr_layer_shell_v1", 4));
            send_evt(&mut server, evt_callback_done(sync1_id));

            // Read binds + sync #2
            let mut output_id = None;
            let mut seat_id = None;
            let mut sync2_id = None;
            while sync2_id.is_none() || output_id.is_none() || seat_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == "wl_output" {
                            output_id = Some(new_id);
                        } else if iface == "wl_seat" {
                            seat_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        let mut r = MsgReader::new(&m.payload);
                        sync2_id = Some(r.u32().unwrap());
                    }
                }
            }
            let output_id = output_id.unwrap();
            let seat_id = seat_id.unwrap();
            let sync2_id = sync2_id.unwrap();

            // Send output v4 metadata + seat capabilities
            let mut m = MsgBuilder::new();
            m.u32(proto::OutputModeFlags::CURRENT.bits())
                .i32(1920)
                .i32(1080)
                .i32(60000);
            send_evt(&mut server, m.finish(output_id, wl_output::evt::MODE));

            let mut m = MsgBuilder::new();
            m.str("eDP-1");
            send_evt(&mut server, m.finish(output_id, wl_output::evt::NAME));

            send_evt(&mut server, MsgBuilder::new().finish(output_id, wl_output::evt::DONE));

            let mut m = MsgBuilder::new();
            m.u32(SeatCapabilities::KEYBOARD.bits());
            send_evt(&mut server, m.finish(seat_id, wl_seat::evt::CAPABILITIES));
            send_evt(&mut server, evt_callback_done(sync2_id));

            // Wait for wl_seat.get_keyboard
            let mut kb_id = None;
            while kb_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == seat_id && m.opcode == wl_seat::req::GET_KEYBOARD {
                        let mut r = MsgReader::new(&m.payload);
                        kb_id = Some(r.u32().unwrap());
                    }
                }
            }
            let kb_id = kb_id.unwrap();

            // Send NO_KEYMAP (format = 0) WITH an fd, followed by a key event, plus an unknown opcode on kb_id.
            let dummy_fd = memfd_create(
                CStr::from_bytes_with_nul(b"nokeymap\0").unwrap(),
                MFdFlags::MFD_CLOEXEC,
            )
            .unwrap();
            let mut km = MsgBuilder::new();
            km.u32(wl_keyboard::KEYMAP_FORMAT_NO_KEYMAP);
            km.fd(&dummy_fd).unwrap();
            km.u32(0);
            send_evt(&mut server, km.finish(kb_id, wl_keyboard::evt::KEYMAP));

            let mut key = MsgBuilder::new();
            key.u32(1).u32(10).u32(30).u32(wl_keyboard::KEY_PRESSED);
            send_evt(&mut server, key.finish(kb_id, wl_keyboard::evt::KEY));

            // Unknown opcode 99 on known object kb_id must be ignored cleanly.
            send_evt(&mut server, MsgBuilder::new().finish(kb_id, 99));

            server
        });

        let mut client =
            WaylandClient::connect_with_socket(WaylandSocket::from_stream(client_stream)).unwrap();
        assert_eq!(client.outputs().len(), 1);
        assert_eq!(client.outputs()[0].name.as_deref(), Some("eDP-1"));
        assert_eq!(client.outputs()[0].width, 1920);
        assert_eq!(client.outputs()[0].height, 1080);

        let ids = client
            .create_layer_surface(
                Some(client.outputs()[0].wl_output_id),
                zwlr_layer_shell_v1::LAYER_TOP,
                "tema-shell-bar",
                0,
                38,
                Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                38,
                zwlr_layer_surface_v1::KB_ON_DEMAND,
            )
            .unwrap();

        // Defensive note 3: scale_120 == 0 must clamp physical (w, h) to >= 1.
        let buf = client
            .ack_and_present_solid(&ids, Some(1), 1920, 38, 0, Rgba::rgb(0x14, 0x19, 0x23))
            .unwrap();
        assert_eq!(buf.width, 1);
        assert_eq!(buf.height, 1);

        client.flush().unwrap();

        let _server = server_thread.join().unwrap();
        let events = client.dispatch_pending().unwrap();
        assert!(client.socket.inbound_fds_mut().is_empty());
        assert!(events
            .iter()
            .any(|e| matches!(e, ShellEvent::Key { pressed: true, .. })));
    }
}
