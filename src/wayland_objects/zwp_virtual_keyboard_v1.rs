//! `zwp_virtual_keyboard_v1`.
//!
//! Keys and modifiers are delivered to the focused client. They do not enter
//! `handle_keyboard_key`, so compositor bindings and the input-method grab
//! never see them.

use std::{collections::BTreeSet, os::fd::AsRawFd, rc::Rc};

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{
        wl_display, wl_keyboard, zwp_virtual_keyboard_v1, WaylandId, ZwpVirtualKeyboardV1Id,
    },
    seat,
    seats::SeatId,
    state::State,
    wayland_objects::wl_display::WlDisplay,
    xkb::{KeymapBlob, Xkb},
};

const MAX_KEYMAP_BYTES: u32 = 1024 * 1024;

#[derive(Debug)]
pub struct ZwpVirtualKeyboardV1 {
    id: ZwpVirtualKeyboardV1Id,
    keymap: Option<Rc<KeymapBlob>>,
    pressed: BTreeSet<u32>,
    /// Seat of the `wl_seat` this virtual keyboard was created for.
    seat: SeatId,
}

impl ZwpVirtualKeyboardV1 {
    pub(crate) fn new(id: ZwpVirtualKeyboardV1Id, _version: u32) -> Self {
        Self {
            id,
            keymap: None,
            pressed: BTreeSet::new(),
            seat: SeatId::SEAT0,
        }
    }

    pub(crate) fn on_seat(mut self, seat: SeatId) -> Self {
        self.seat = seat;
        self
    }

    fn keymap_error(
        this: Resolved<ZwpVirtualKeyboardV1Id>,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher,
        message: &str,
    ) {
        client.protocol_violation_disconnect(
            dispatcher,
            this.wayland_id().into(),
            zwp_virtual_keyboard_v1::Error::NoKeymap as u32,
            message,
        );
    }

    fn invalid(
        this: Resolved<ZwpVirtualKeyboardV1Id>,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher,
        message: &str,
    ) {
        client.protocol_violation_disconnect(
            dispatcher,
            this.wayland_id().into(),
            wl_display::Error::InvalidMethod as u32,
            message,
        );
    }

    /// Releases still held by this keyboard, under the keymap the client has.
    fn release_pressed(
        this: Resolved<ZwpVirtualKeyboardV1Id>,
        state: &mut State,
        dispatcher: &mut crate::runner::Dispatcher,
    ) {
        let (keys, seat_id) = {
            let obj = this.ref_mut(state);
            if obj.pressed.is_empty() {
                return;
            }
            let keys: Vec<u32> = obj.pressed.iter().copied().collect();
            obj.pressed.clear();
            (keys, obj.seat)
        };
        if !state.seats.contains(seat_id) {
            return;
        }
        let Some(focus) = state.seats[seat_id].keyboard_focus() else {
            return;
        };
        let time = seat::InputTime::now();
        for key in keys {
            let serial = state.seats[seat_id].next_serial();
            seat::dispatch_client_event(
                dispatcher,
                seat_id,
                focus.client_id(),
                seat::SeatClientEvent::KeyboardKey { serial, time, key, state: 0 },
            );
        }
    }
}

impl WaylandObject for ZwpVirtualKeyboardV1 {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zwp_virtual_keyboard_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Keymap { format, fd, size } => {
                if format != wl_keyboard::KeymapFormat::XkbV1 as u32 {
                    Self::invalid(
                        this,
                        client,
                        dispatcher,
                        "zwp_virtual_keyboard_v1.keymap format must be xkb_v1",
                    );
                    return Ok(());
                }
                if size == 0 || size > MAX_KEYMAP_BYTES {
                    Self::invalid(
                        this,
                        client,
                        dispatcher,
                        "zwp_virtual_keyboard_v1.keymap size must be between 1 and 1048576 bytes",
                    );
                    return Ok(());
                }
                let text = match read_keymap(fd.as_raw_fd(), size as usize) {
                    Ok(text) => text,
                    Err(message) => {
                        Self::invalid(this, client, dispatcher, &message);
                        return Ok(());
                    }
                };
                let keymap = match Xkb::compile_keymap_from_string(&text) {
                    Ok(keymap) => keymap,
                    Err(message) => {
                        Self::invalid(
                            this,
                            client,
                            dispatcher,
                            &format!("zwp_virtual_keyboard_v1.keymap: {message}"),
                        );
                        return Ok(());
                    }
                };
                Self::release_pressed(this, state, dispatcher);
                this.ref_mut(state).keymap = Some(keymap);
            }
            Key { time, key, state: key_state } => {
                let Some(keymap) = this.rref(state).keymap.clone() else {
                    Self::keymap_error(
                        this,
                        client,
                        dispatcher,
                        "zwp_virtual_keyboard_v1.key requires a keymap",
                    );
                    return Ok(());
                };
                let pressed = key_state == 1;
                if key_state > 1 {
                    Self::invalid(
                        this,
                        client,
                        dispatcher,
                        "zwp_virtual_keyboard_v1.key state must be released or pressed",
                    );
                    return Ok(());
                }
                let seat_id = {
                    let obj = this.rref(state);
                    let legal = if pressed {
                        !obj.pressed.contains(&key)
                    } else {
                        obj.pressed.contains(&key)
                    };
                    if !legal {
                        return Ok(());
                    }
                    obj.seat
                };
                if pressed {
                    crate::output_power::wake_on_input(state, dispatcher);
                    // Typing is user activity on this seat (and on seat0 for a
                    // transient seat, see `seats::note_seat_activity`).
                    seat::record_real_input(state, dispatcher, seat_id);
                }
                if !state.seats.contains(seat_id) {
                    return Ok(());
                }
                let Some(focus) = state.seats[seat_id].keyboard_focus() else {
                    return Ok(());
                };
                let held = state.seats[seat_id].keyboard.pressed_keys();
                let modifiers = state.seats[seat_id].keyboard.modifiers();
                seat::ensure_client_keymap(
                    state, dispatcher, seat_id, focus, keymap, held, modifiers,
                );
                {
                    let obj = this.ref_mut(state);
                    if pressed {
                        obj.pressed.insert(key);
                    } else {
                        obj.pressed.remove(&key);
                    }
                }
                let serial = state.seats[seat_id].next_serial();
                seat::dispatch_client_event(
                    dispatcher,
                    seat_id,
                    focus.client_id(),
                    seat::SeatClientEvent::KeyboardKey {
                        serial,
                        time: seat::InputTime::from_msec(time),
                        key,
                        state: key_state,
                    },
                );
            }
            Modifiers { mods_depressed, mods_latched, mods_locked, group } => {
                let (keymap, seat_id) = {
                    let obj = this.rref(state);
                    let Some(keymap) = obj.keymap.clone() else {
                        Self::keymap_error(
                            this,
                            client,
                            dispatcher,
                            "zwp_virtual_keyboard_v1.modifiers requires a keymap",
                        );
                        return Ok(());
                    };
                    (keymap, obj.seat)
                };
                if !state.seats.contains(seat_id) {
                    return Ok(());
                }
                let Some(focus) = state.seats[seat_id].keyboard_focus() else {
                    return Ok(());
                };
                let held = state.seats[seat_id].keyboard.pressed_keys();
                seat::ensure_client_keymap(
                    state,
                    dispatcher,
                    seat_id,
                    focus,
                    keymap,
                    held,
                    crate::xkb::KeyboardModifiers {
                        mods_depressed,
                        mods_latched,
                        mods_locked,
                        group,
                    },
                );
                let serial = state.seats[seat_id].next_serial();
                seat::dispatch_client_event(
                    dispatcher,
                    seat_id,
                    focus.client_id(),
                    seat::SeatClientEvent::KeyboardModifiers {
                        serial,
                        mods_depressed,
                        mods_latched,
                        mods_locked,
                        group,
                    },
                );
            }
            Destroy => {
                Self::release_pressed(this, state, dispatcher);
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        this: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        Self::release_pressed(this, state, dispatcher);
    }
}

crate::object::impl_object_for_wayland!(ZwpVirtualKeyboardV1);

/// Reads the keymap into owned memory. The fd is never mapped: a client can
/// shrink its file at any time, and touching a mapping past the end of the
/// file raises `SIGBUS`.
fn read_keymap(fd: std::os::fd::RawFd, size: usize) -> Result<String, String> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } == -1 {
        return Err(format!(
            "zwp_virtual_keyboard_v1.keymap fstat failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    if u64::try_from(stat.st_size).unwrap_or(0) < size as u64 {
        return Err("zwp_virtual_keyboard_v1.keymap file is smaller than its size".to_string());
    }
    let mut bytes = vec![0u8; size];
    let mut filled = 0;
    while filled < size {
        let read = unsafe {
            libc::pread(
                fd,
                bytes[filled..].as_mut_ptr().cast(),
                size - filled,
                filled as libc::off_t,
            )
        };
        match read {
            -1 => {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("zwp_virtual_keyboard_v1.keymap read failed: {error}"));
            }
            // Truncated after the `fstat`.
            0 => {
                return Err(
                    "zwp_virtual_keyboard_v1.keymap file is smaller than its size".to_string()
                )
            }
            read => filled += read as usize,
        }
    }
    if bytes.last() != Some(&0) {
        return Err("zwp_virtual_keyboard_v1.keymap is not NUL terminated".to_string());
    }
    let text = std::str::from_utf8(&bytes[..bytes.len() - 1])
        .map_err(|_| "zwp_virtual_keyboard_v1.keymap is not UTF-8".to_string())?;
    Ok(text.to_string())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        os::fd::{FromRawFd, OwnedFd},
    };

    use crate::{
        clients::{Arguments, Client, ClientAction, ClientId, RawRequest},
        input::SurfaceFocus,
        object::RequestResult,
        protocol_generated::{
            wl_display, wl_keyboard, WaylandId, WlSeatId, WlSurfaceId,
            ZwpVirtualKeyboardManagerV1Id,
        },
        runner::{Dispatcher, Model},
        state::State,
        test_support::state_for_tests,
        wayland_objects::{
            wl_keyboard::WlKeyboard, wl_seat::WlSeat, wl_surface::WlSurface,
            zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
        },
    };

    const KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes "(unnamed)" {
    minimum = 8;
    maximum = 255;
    <ESC> = 9;
};
xkb_types "(unnamed)" {
    virtual_modifiers NumLock;
    type "ONE_LEVEL" {
        modifiers= none;
        level_name[Level1]= "Any";
    };
};
xkb_compatibility "(unnamed)" {
};
xkb_symbols "(unnamed)" {
    name[group1]="Virtual";
    key <ESC> { [ Escape ] };
};
};
"#;

    struct Fixture {
        state: State,
        dispatcher: Dispatcher,
        app: Client,
        vk: Client,
    }

    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let mut app = Client::new_for_tests(ClientId::from_raw(1));
        let surface = {
            let (surface, _) = app.insert_object(
                &mut state,
                WlSurface::new(WlSurfaceId::from(5), app.client_id(), 6),
            );
            state.register_root_surface(surface);
            surface
        };
        let _ = app
            .insert_object(&mut state, WlSeat::new(WlSeatId::from(4)))
            .0;
        let mut vk = Client::new_for_tests(ClientId::from_raw(2));
        let _ = vk
            .insert_object(&mut state, WlSeat::new(WlSeatId::from(4)))
            .0;
        let _ = vk
            .insert_object(
                &mut state,
                ZwpVirtualKeyboardManagerV1::new(ZwpVirtualKeyboardManagerV1Id::from(6), 1),
            )
            .0;
        let mut fixture = Fixture { state, dispatcher, app, vk };
        call(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher, 4, 1, &[8], None)
            .unwrap();
        let surface = surface;
        crate::input::set_keyboard_focus(
            &mut fixture.state,
            &mut fixture.dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(SurfaceFocus::new(surface)),
        );
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        call(&mut fixture.vk, &mut fixture.state, &mut fixture.dispatcher, 6, 0, &[4, 40], None)
            .unwrap();
        fixture
    }

    fn request(object_id: u32, request_id: u16, words: &[u32]) -> RawRequest<'static> {
        RawRequest {
            object_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        }
    }

    fn call(
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut Dispatcher,
        wire_id: u32,
        request_id: u16,
        words: &[u32],
        fd: Option<OwnedFd>,
    ) -> RequestResult {
        let mut fds = fd.into_iter().collect::<VecDeque<_>>();
        let mut request = request(wire_id, request_id, words);
        request.fds = Some(&mut fds);
        let mut client_dispatcher = client.test_dispatcher(dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        client.dispatch_request_for_tests(
            WaylandId::from(wire_id),
            state,
            request,
            &mut client_dispatcher,
        )
    }

    fn drain(client: &mut Client, state: &mut State, dispatcher: &mut Dispatcher) {
        let actions =
            dispatcher.test_take_actions_for::<ClientAction, ClientId>(client.client_id());
        for action in actions {
            if matches!(action, ClientAction::SeatEvent { seat: _, .. }) {
                client.process(state, action, dispatcher).unwrap();
            }
        }
    }

    fn text_fd(text: &str) -> (OwnedFd, u32) {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        let fd = unsafe { libc::memfd_create(c"keymap".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        assert_eq!(written, bytes.len() as isize);
        (unsafe { OwnedFd::from_raw_fd(fd) }, bytes.len() as u32)
    }

    fn dummy_fd() -> OwnedFd {
        text_fd("x").0
    }

    fn send_keymap(fixture: &mut Fixture, text: &str) {
        let (fd, size) = text_fd(text);
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            0,
            &[wl_keyboard::KeymapFormat::XkbV1 as u32, size],
            Some(fd),
        )
        .unwrap();
    }

    fn events(dispatcher: &Dispatcher, object: u32) -> Vec<(u32, Vec<u32>)> {
        let mut events = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            if buffer.len() >= 8 && u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) == object {
                let opcode = u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff;
                let mut args = Vec::new();
                let mut offset = 8;
                while offset + 4 <= buffer.len() {
                    args.push(u32::from_ne_bytes(buffer[offset..offset + 4].try_into().unwrap()));
                    offset += 4;
                }
                events.push((opcode, args));
            }
        });
        events
    }

    fn closed(dispatcher: &Dispatcher, client: ClientId) -> bool {
        dispatcher.test_has_queued_action(|action: &crate::clients::ClientManagerAction| {
            matches!(action, crate::clients::ClientManagerAction::Close { id } if *id == client)
        })
    }

    fn error_code(dispatcher: &Dispatcher) -> Option<u32> {
        events(dispatcher, 1)
            .into_iter()
            .find_map(|(opcode, args)| (opcode == 0 && args.len() >= 2).then_some(args[1]))
    }

    fn keymap_id(fixture: &Fixture) -> u64 {
        fixture
            .state
            .seats
            .seat0
            .client_keymap(fixture.app.client_id())
            .map(|keymap| keymap.id)
            .unwrap_or(0)
    }

    #[test]
    fn keymap_validation_errors_disconnect_the_client() {
        let mut fixture = new_fixture();
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            0,
            &[0, 1],
            Some(dummy_fd()),
        )
        .unwrap();
        assert!(closed(&fixture.dispatcher, fixture.vk.client_id()));
        assert_eq!(error_code(&fixture.dispatcher), Some(wl_display::Error::InvalidMethod as u32));

        let mut fixture = new_fixture();
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            0,
            &[1, 0],
            Some(dummy_fd()),
        )
        .unwrap();
        assert!(closed(&fixture.dispatcher, fixture.vk.client_id()));

        let mut fixture = new_fixture();
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            0,
            &[1, 1024 * 1024 + 1],
            Some(dummy_fd()),
        )
        .unwrap();
        assert!(closed(&fixture.dispatcher, fixture.vk.client_id()));

        let mut fixture = new_fixture();
        send_keymap(&mut fixture, "not a keymap");
        assert!(closed(&fixture.dispatcher, fixture.vk.client_id()));
        assert_eq!(error_code(&fixture.dispatcher), Some(wl_display::Error::InvalidMethod as u32));

        let mut fixture = new_fixture();
        call(&mut fixture.vk, &mut fixture.state, &mut fixture.dispatcher, 40, 1, &[0, 1, 1], None)
            .unwrap();
        assert!(closed(&fixture.dispatcher, fixture.vk.client_id()));
        assert_eq!(error_code(&fixture.dispatcher), Some(0));
    }

    #[test]
    fn a_keymap_file_smaller_than_its_size_disconnects_without_touching_a_mapping() {
        // Two bytes of file, two pages of declared size.
        let mut fixture = new_fixture();
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            0,
            &[wl_keyboard::KeymapFormat::XkbV1 as u32, 8192],
            Some(dummy_fd()),
        )
        .unwrap();
        assert!(closed(&fixture.dispatcher, fixture.vk.client_id()));
        assert_eq!(error_code(&fixture.dispatcher), Some(wl_display::Error::InvalidMethod as u32));

        // An empty file.
        let mut fixture = new_fixture();
        let empty = unsafe { libc::memfd_create(c"keymap".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(empty >= 0);
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            0,
            &[wl_keyboard::KeymapFormat::XkbV1 as u32, 16],
            Some(unsafe { OwnedFd::from_raw_fd(empty) }),
        )
        .unwrap();
        assert!(closed(&fixture.dispatcher, fixture.vk.client_id()));
        assert_eq!(error_code(&fixture.dispatcher), Some(wl_display::Error::InvalidMethod as u32));

        // A pipe has no size and cannot be read at an offset.
        let mut fixture = new_fixture();
        let (read_end, _write_end) = std::io::pipe().unwrap();
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            0,
            &[wl_keyboard::KeymapFormat::XkbV1 as u32, 16],
            Some(OwnedFd::from(read_end)),
        )
        .unwrap();
        assert!(closed(&fixture.dispatcher, fixture.vk.client_id()));
        assert_eq!(error_code(&fixture.dispatcher), Some(wl_display::Error::InvalidMethod as u32));
    }

    #[test]
    fn a_virtual_key_switches_the_keymap_and_a_hardware_key_switches_back() {
        let mut fixture = new_fixture();
        let before = events(&fixture.dispatcher, 8).len();
        send_keymap(&mut fixture, KEYMAP);
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            1,
            &[10, 1, 1],
            None,
        )
        .unwrap();
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        let switched: Vec<u32> = events(&fixture.dispatcher, 8)[before..]
            .iter()
            .map(|(opcode, _)| *opcode)
            .collect();
        assert_eq!(switched, vec![0, 4, 3]);
        assert_ne!(keymap_id(&fixture), 0);
        assert!(fixture
            .state
            .seats
            .seat0
            .keyboard
            .pressed_keys()
            .0
            .is_empty());

        let before_mods = events(&fixture.dispatcher, 8).len();
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            2,
            &[5, 0, 0, 0],
            None,
        )
        .unwrap();
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        let mods = &events(&fixture.dispatcher, 8)[before_mods..];
        assert_eq!(mods.len(), 1);
        assert_eq!(mods[0].0, 4);
        assert_eq!(mods[0].1[1], 5);

        let before_hardware = events(&fixture.dispatcher, 8).len();
        crate::seat::handle_keyboard_key(
            &mut fixture.state,
            &mut fixture.dispatcher,
            crate::seats::SeatId::SEAT0,
            30,
            1,
            20,
        );
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        let back: Vec<u32> = events(&fixture.dispatcher, 8)[before_hardware..]
            .iter()
            .map(|(opcode, _)| *opcode)
            .collect();
        assert_eq!(back.first().copied(), Some(0));
        assert_eq!(keymap_id(&fixture), 0);
    }

    #[test]
    fn held_keys_wrap_the_keymap_in_leave_and_enter() {
        let mut fixture = new_fixture();
        crate::seat::handle_keyboard_key(
            &mut fixture.state,
            &mut fixture.dispatcher,
            crate::seats::SeatId::SEAT0,
            30,
            1,
            5,
        );
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        let before = events(&fixture.dispatcher, 8).len();
        send_keymap(&mut fixture, KEYMAP);
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            1,
            &[11, 16, 1],
            None,
        )
        .unwrap();
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        let opcodes: Vec<u32> = events(&fixture.dispatcher, 8)[before..]
            .iter()
            .map(|(opcode, _)| *opcode)
            .collect();
        assert_eq!(opcodes, vec![2, 0, 1, 4, 3]);
    }

    #[test]
    fn destroying_the_virtual_keyboard_releases_stuck_keys() {
        let mut fixture = new_fixture();
        send_keymap(&mut fixture, KEYMAP);
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            1,
            &[7, 16, 1],
            None,
        )
        .unwrap();
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        let before = events(&fixture.dispatcher, 8).len();
        call(&mut fixture.vk, &mut fixture.state, &mut fixture.dispatcher, 40, 3, &[], None)
            .unwrap();
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        let release = events(&fixture.dispatcher, 8)[before..]
            .iter()
            .find(|(opcode, _)| *opcode == 3)
            .cloned();
        let (_, args) = release.expect("release");
        assert_eq!(args[2], 16);
        assert_eq!(args[3], 0);
    }

    #[test]
    fn a_key_with_no_focus_is_dropped() {
        let mut fixture = new_fixture();
        crate::input::set_keyboard_focus(
            &mut fixture.state,
            &mut fixture.dispatcher,
            crate::seats::SeatId::SEAT0,
            None,
        );
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        send_keymap(&mut fixture, KEYMAP);
        let before = events(&fixture.dispatcher, 8).len();
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            1,
            &[4, 16, 1],
            None,
        )
        .unwrap();
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        assert_eq!(events(&fixture.dispatcher, 8).len(), before);
        let surface = fixture
            .state
            .seats
            .seat0
            .keyboard_focus_history()
            .last()
            .copied()
            .expect("remembered focus");
        crate::input::set_keyboard_focus(
            &mut fixture.state,
            &mut fixture.dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(surface),
        );
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        let before = events(&fixture.dispatcher, 8).len();
        call(&mut fixture.vk, &mut fixture.state, &mut fixture.dispatcher, 40, 3, &[], None)
            .unwrap();
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        assert!(events(&fixture.dispatcher, 8)[before..]
            .iter()
            .all(|(opcode, _)| *opcode != 3));
    }

    #[test]
    fn get_keyboard_sends_the_clients_current_keymap() {
        let mut fixture = new_fixture();
        send_keymap(&mut fixture, KEYMAP);
        call(&mut fixture.vk, &mut fixture.state, &mut fixture.dispatcher, 40, 1, &[9, 1, 1], None)
            .unwrap();
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        let current = fixture
            .state
            .seats
            .seat0
            .client_keymap(fixture.app.client_id())
            .expect("virtual keymap")
            .fd
            .len() as u32;
        call(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher, 8, 0, &[], None)
            .unwrap();
        call(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher, 4, 1, &[9], None)
            .unwrap();
        let sizes: Vec<u32> = events(&fixture.dispatcher, 9)
            .into_iter()
            .filter_map(|(opcode, args)| (opcode == 0).then(|| args[1]))
            .collect();
        assert_eq!(sizes, vec![current]);
    }

    #[test]
    fn a_virtual_key_press_wakes_powered_off_outputs() {
        let mut fixture = new_fixture();
        let output = fixture
            .state
            .insert_output(crate::test_support::test_output_drm1(0, 0, 800, 600));
        fixture.state.outputs.get_mut(output).powered = false;
        send_keymap(&mut fixture, KEYMAP);
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            1,
            &[10, 1, 1],
            None,
        )
        .unwrap();
        assert!(fixture.state.output_powered(output));
    }

    #[test]
    fn a_virtual_key_release_does_not_wake() {
        let mut fixture = new_fixture();
        let output = fixture
            .state
            .insert_output(crate::test_support::test_output_drm1(0, 0, 800, 600));
        send_keymap(&mut fixture, KEYMAP);
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            1,
            &[10, 1, 1],
            None,
        )
        .unwrap();
        fixture.state.outputs.get_mut(output).powered = false;
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            1,
            &[11, 1, 0],
            None,
        )
        .unwrap();
        assert!(!fixture.state.output_powered(output));
    }

    #[test]
    fn key_on_a_removed_seat_is_ignored() {
        use {
            super::ZwpVirtualKeyboardV1,
            crate::{protocol_generated::ZwpVirtualKeyboardV1Id, seats::SeatId},
        };
        let mut fixture = new_fixture();
        let mut keyboard = ZwpVirtualKeyboardV1::new(ZwpVirtualKeyboardV1Id::from(41), 1)
            .on_seat(SeatId::TOMBSTONE);
        // A key still held when its seat is gone: destroy must not release it
        // through the dead seat.
        keyboard.pressed.insert(30);
        let _ = fixture.vk.insert_object(&mut fixture.state, keyboard).0;
        let (fd, size) = text_fd(KEYMAP);
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            41,
            0,
            &[wl_keyboard::KeymapFormat::XkbV1 as u32, size],
            Some(fd),
        )
        .unwrap();
        let focus_before = fixture.state.seats.seat0.keyboard_focus().is_some();
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            41,
            1,
            &[4, 16, 1],
            None,
        )
        .unwrap();
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            41,
            2,
            &[0, 0, 0, 0],
            None,
        )
        .unwrap();
        call(&mut fixture.vk, &mut fixture.state, &mut fixture.dispatcher, 41, 3, &[], None)
            .unwrap();
        drain(&mut fixture.app, &mut fixture.state, &mut fixture.dispatcher);
        assert_eq!(fixture.state.seats.seat0.keyboard_focus().is_some(), focus_before);
        assert!(fixture.state.seats.tombstone_is_pristine());
    }

    #[test]
    fn a_virtual_key_on_a_transient_seat_is_activity_on_seat0_too() {
        let mut fixture = new_fixture();
        let transient = crate::seats::create_transient_seat(
            &mut fixture.state,
            &mut fixture.dispatcher,
            fixture.vk.client_id(),
        )
        .unwrap();
        // wl_seat 41 is the transient seat; virtual keyboard 42 on it.
        let _ = fixture
            .vk
            .insert_object(&mut fixture.state, WlSeat::new_on(WlSeatId::from(41), transient));
        call(&mut fixture.vk, &mut fixture.state, &mut fixture.dispatcher, 6, 0, &[41, 42], None)
            .unwrap();
        let (fd, size) = text_fd(KEYMAP);
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            42,
            0,
            &[wl_keyboard::KeymapFormat::XkbV1 as u32, size],
            Some(fd),
        )
        .unwrap();
        let long_ago = std::time::Instant::now() - std::time::Duration::from_secs(60);
        fixture.state.seats.seat0.note_real_input(long_ago);
        // key(time 10, key 1, pressed)
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            42,
            1,
            &[10, 1, 1],
            None,
        )
        .unwrap();
        assert!(fixture.state.seats[transient].last_real_input().is_some());
        assert!(fixture.state.seats.seat0.last_real_input() > Some(long_ago));
    }

    #[test]
    fn a_virtual_key_release_is_not_activity() {
        let mut fixture = new_fixture();
        send_keymap(&mut fixture, KEYMAP);
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            1,
            &[10, 1, 1],
            None,
        )
        .unwrap();
        let long_ago = std::time::Instant::now() - std::time::Duration::from_secs(60);
        fixture.state.seats.seat0.note_real_input(long_ago);
        call(
            &mut fixture.vk,
            &mut fixture.state,
            &mut fixture.dispatcher,
            40,
            1,
            &[11, 1, 0],
            None,
        )
        .unwrap();
        assert_eq!(fixture.state.seats.seat0.last_real_input(), Some(long_ago));
    }
}
