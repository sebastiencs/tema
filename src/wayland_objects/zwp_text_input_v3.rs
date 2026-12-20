//! `zwp_text_input_v3`.
//!
//! Requests double-buffer until `commit`. `done.serial` is how many commits this
//! object has received. `leave` resets the object to its initial state, and a
//! `commit` while the object has no `enter` only counts: the spec says requests
//! after `leave` are ignored until the next `enter`.

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawEvent, RawRequest, Resolved},
    input::ime::{self, TextInputCommitKind, TextInputRelayChanges, TextInputRelayState},
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{wl_display, zwp_text_input_v3, WaylandId, WlSurfaceId, ZwpTextInputV3Id},
    region::RectI,
    seats::SeatId,
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

const MAX_SURROUNDING_BYTES: usize = 4000;

#[derive(Clone, Debug)]
struct TextInputState {
    enabled: bool,
    surrounding: Option<(String, u32, u32)>,
    change_cause: u32,
    content_type: Option<(u32, u32)>,
    cursor_rect: Option<RectI>,
}

impl Default for TextInputState {
    fn default() -> Self {
        Self {
            enabled: false,
            surrounding: None,
            change_cause: zwp_text_input_v3::ChangeCause::InputMethod as u32,
            content_type: None,
            cursor_rect: None,
        }
    }
}

#[derive(Debug)]
pub struct ZwpTextInputV3 {
    id: ZwpTextInputV3Id,
    version: u32,
    pending: TextInputState,
    current: TextInputState,
    enable_requested: bool,
    surrounding_set: bool,
    cause_set: bool,
    content_type_set: bool,
    commit_count: u32,
    entered: Option<Resolved<WlSurfaceId>>,
    /// Seat of the `wl_seat` this text input was created for.
    seat: SeatId,
}

impl ZwpTextInputV3 {
    pub(crate) fn new(id: ZwpTextInputV3Id, version: u32) -> Self {
        Self {
            id,
            version,
            pending: TextInputState::default(),
            current: TextInputState::default(),
            enable_requested: false,
            surrounding_set: false,
            cause_set: false,
            content_type_set: false,
            commit_count: 0,
            entered: None,
            seat: SeatId::SEAT0,
        }
    }

    pub(crate) fn on_seat(mut self, seat: SeatId) -> Self {
        self.seat = seat;
        self
    }

    pub(crate) fn seat(&self) -> SeatId {
        self.seat
    }

    pub(crate) fn commit_count(&self) -> u32 {
        self.commit_count
    }

    pub(crate) fn entered(&self) -> Option<Resolved<WlSurfaceId>> {
        self.entered
    }

    pub(crate) fn set_entered(&mut self, entered: Option<Resolved<WlSurfaceId>>) {
        self.entered = entered;
    }

    /// `leave` was queued for this object: back to the initial state. The commit
    /// count is kept, since `done` carries the number of commits ever received.
    pub(crate) fn reset_for_leave(&mut self) {
        self.discard_pending();
        self.current = TextInputState::default();
        self.entered = None;
    }

    fn discard_pending(&mut self) {
        self.pending = TextInputState::default();
        self.enable_requested = false;
        self.surrounding_set = false;
        self.cause_set = false;
        self.content_type_set = false;
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.current.enabled
    }

    pub(crate) fn surrounding(&self) -> Option<&(String, u32, u32)> {
        self.current.surrounding.as_ref()
    }

    pub(crate) fn cursor_rect(&self) -> Option<RectI> {
        self.current.cursor_rect
    }

    #[cfg(test)]
    pub(crate) fn set_cursor_rect_for_tests(&mut self, cursor_rect: Option<RectI>) {
        self.current.cursor_rect = cursor_rect;
    }

    pub(crate) fn relay_state(&self) -> TextInputRelayState {
        TextInputRelayState {
            surrounding: self.current.surrounding.clone(),
            change_cause: self.current.change_cause,
            content_type: self.current.content_type,
        }
    }

    pub(crate) fn send_preedit(
        &self,
        text: Option<String>,
        cursor_begin: i32,
        cursor_end: i32,
        dispatcher: &mut ClientDispatcher,
    ) {
        match text {
            Some(text) => self.send_event(
                zwp_text_input_v3::Event::PreeditString { text, cursor_begin, cursor_end },
                dispatcher,
            ),
            None => self.send_nullable_text(2, None, Some((cursor_begin, cursor_end)), dispatcher),
        }
    }

    pub(crate) fn send_commit_string(
        &self,
        text: Option<String>,
        dispatcher: &mut ClientDispatcher,
    ) {
        match text {
            Some(text) => {
                self.send_event(zwp_text_input_v3::Event::CommitString { text }, dispatcher);
            }
            None => self.send_nullable_text(3, None, None, dispatcher),
        }
    }

    pub(crate) fn send_delete_surrounding(
        &self,
        before_length: u32,
        after_length: u32,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.send_event(
            zwp_text_input_v3::Event::DeleteSurroundingText { before_length, after_length },
            dispatcher,
        );
    }

    fn send_nullable_text(
        &self,
        opcode: u16,
        text: Option<String>,
        cursors: Option<(i32, i32)>,
        dispatcher: &mut ClientDispatcher,
    ) {
        let nargs = 1 + usize::from(cursors.is_some()) * 2;
        let mut raw = RawEvent::new(self.wayland_id(), opcode, nargs);
        match text {
            Some(text) => raw.string(text),
            None => raw.null_string(),
        }
        if let Some((begin, end)) = cursors {
            raw.int(begin);
            raw.int(end);
        }
        dispatcher.send_event(raw);
    }

    fn unregister(
        id: Resolved<ZwpTextInputV3Id>,
        client: &Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        disconnecting: bool,
    ) {
        let seat = id.rref(state).seat;
        if !state.seats.contains(seat) {
            return;
        }
        if state.seats[seat].ime.unregister_text_input(id) {
            let skip = disconnecting.then_some(client.client_id());
            ime::deactivate_input_method(state, dispatcher, seat, skip);
            // No active text input any more: hide the popups and damage where
            // they were drawn.
            ime::reposition_popups(state, dispatcher);
        }
    }
}

impl WaylandObject for ZwpTextInputV3 {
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
        use zwp_text_input_v3::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                Self::unregister(this, client, state, dispatcher, false);
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            Enable => {
                let mut obj = this.ref_mut(state);
                obj.pending = TextInputState::default();
                obj.pending.enabled = true;
                obj.enable_requested = true;
                obj.surrounding_set = false;
                obj.cause_set = false;
                obj.content_type_set = false;
            }
            Disable => {
                this.ref_mut(state).pending.enabled = false;
            }
            SetSurroundingText { text, cursor, anchor } => {
                if let Err(message) = check_surrounding(&text, cursor, anchor) {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        wl_display::Error::InvalidMethod as u32,
                        message,
                    );
                    return Ok(());
                }
                let mut obj = this.ref_mut(state);
                obj.pending.surrounding = Some((text, cursor as u32, anchor as u32));
                obj.surrounding_set = true;
            }
            SetTextChangeCause { cause } => {
                let mut obj = this.ref_mut(state);
                obj.pending.change_cause = cause;
                obj.cause_set = true;
            }
            SetContentType { hint, purpose } => {
                let mut obj = this.ref_mut(state);
                obj.pending.content_type = Some((hint, purpose));
                obj.content_type_set = true;
            }
            SetCursorRectangle { x, y, width, height } => {
                let Some(rect) = RectI::new(x, y, width, height) else {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        wl_display::Error::InvalidMethod as u32,
                        "zwp_text_input_v3.set_cursor_rectangle width and height must be non-negative",
                    );
                    return Ok(());
                };
                this.ref_mut(state).pending.cursor_rect = Some(rect);
            }
            Commit => Self::commit(this, state, dispatcher),
            SetAvailableActions { .. } | ShowInputPanel | HideInputPanel => {
                // Version 2 requests. The manager is advertised at version 1, so
                // no text input reaches version 2.
                let version = this.rref(state).version;
                client.protocol_violation_disconnect(
                    dispatcher,
                    this.wayland_id().into(),
                    wl_display::Error::InvalidMethod as u32,
                    format!(
                        "zwp_text_input_v3 request needs version 2; this object is version {}",
                        version
                    ),
                );
                return Ok(());
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        Self::unregister(this, client, state, dispatcher, true);
    }
}

crate::object::impl_object_for_wayland!(ZwpTextInputV3);

impl ZwpTextInputV3 {
    fn commit(
        id: Resolved<ZwpTextInputV3Id>,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        let (seat, entered, relay, kind, changes) = {
            let mut this = id.ref_mut(state);
            let was_enabled = this.current.enabled;
            this.commit_count = this.commit_count.wrapping_add(1);
            if this.entered.is_none() {
                log::debug!(
                    "text-input ignored commit without enter id={} count={}",
                    u32::from(WaylandId::from(this.id)),
                    this.commit_count
                );
                this.discard_pending();
                return;
            }
            this.current = this.pending.clone();
            let enable_requested = this.enable_requested;
            let changes = TextInputRelayChanges {
                surrounding: this.surrounding_set,
                change_cause: this.cause_set,
                content_type: this.content_type_set,
            };
            this.enable_requested = false;
            this.surrounding_set = false;
            this.cause_set = false;
            this.content_type_set = false;
            this.pending.change_cause = zwp_text_input_v3::ChangeCause::InputMethod as u32;

            let kind = ime::commit_kind(was_enabled, this.current.enabled, enable_requested);
            log::debug!(
                "text-input commit id={} count={} kind={:?} enabled={}",
                u32::from(WaylandId::from(this.id)),
                this.commit_count,
                kind,
                this.current.enabled
            );
            (this.seat, this.entered, this.relay_state(), kind, changes)
        };
        if !state.seats.contains(seat) {
            return;
        }
        let was_active = state.seats[seat].ime.active_text_input() == Some(id);
        let focused = state.seats[seat]
            .keyboard_focus()
            .map(|focus| focus.surface);
        state.seats[seat]
            .ime
            .note_commit(id, kind, entered, focused);
        ime::relay_text_input_commit(
            state, dispatcher, seat, id, kind, was_active, &relay, changes,
        );
        dispatcher.dispatch_post_action(ime::RepositionInputPopups);
    }
}

fn check_surrounding(text: &str, cursor: i32, anchor: i32) -> Result<(), String> {
    if text.len() > MAX_SURROUNDING_BYTES {
        return Err(format!(
            "zwp_text_input_v3.set_surrounding_text text is {} bytes; the maximum is {MAX_SURROUNDING_BYTES}",
            text.len()
        ));
    }
    for (name, offset) in [("cursor", cursor), ("anchor", anchor)] {
        if offset < 0 || offset as usize > text.len() || !text.is_char_boundary(offset as usize) {
            return Err(format!(
                "zwp_text_input_v3.set_surrounding_text {name} {offset} is not a byte offset on a code point boundary"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::{
        capture::test_sent_opcodes,
        clients::{Arguments, Client, ClientAction, ClientId, RawRequest, Resolved},
        input::{ime::TextInputCommitKind, SurfaceFocus},
        object::RequestResult,
        protocol_generated::{WlSeatId, WlSurfaceId, ZwpTextInputManagerV3Id, ZwpTextInputV3Id},
        runner::{Dispatcher, Model},
        test_support::state_for_tests,
        wayland_objects::{
            wl_seat::WlSeat, wl_surface::WlSurface,
            zwp_text_input_manager_v3::ZwpTextInputManagerV3,
        },
    };

    struct Fixture {
        state: crate::state::State,
        client: Client,
        dispatcher: Dispatcher,
        surface: Resolved<WlSurfaceId>,
        manager: Resolved<ZwpTextInputManagerV3Id>,
    }

    fn new_fixture() -> Fixture {
        let mut state = state_for_tests();
        let mut client = Client::new_for_tests(ClientId::from_raw(1));
        let dispatcher = Dispatcher::default();
        let surface = insert_surface(&mut client, &mut state, 5);
        let _seat = client
            .insert_object(&mut state, WlSeat::new(WlSeatId::from(4)))
            .0;
        let manager = client
            .insert_object(
                &mut state,
                ZwpTextInputManagerV3::new(ZwpTextInputManagerV3Id::from(6), 1),
            )
            .0;
        Fixture { state, client, dispatcher, surface, manager }
    }

    fn insert_surface(
        client: &mut Client,
        state: &mut crate::state::State,
        id: u32,
    ) -> Resolved<WlSurfaceId> {
        let wl_id = WlSurfaceId::from(id);
        let (surface, _) =
            client.insert_object(state, WlSurface::new(wl_id, client.client_id(), 6));
        state.register_root_surface(surface);
        surface
    }

    fn request(object_id: u32, request_id: u16, words: &[u32]) -> RawRequest<'static> {
        RawRequest {
            object_id,
            request_id,
            arguments: Arguments::from_words(VecDeque::from(words.to_vec())),
            fds: None,
        }
    }

    fn dispatch(
        fixture: &mut Fixture,
        wire_id: u32,
        request_id: u16,
        words: &[u32],
    ) -> RequestResult {
        let request = request(wire_id, request_id, words);
        let mut client_dispatcher = fixture.client.test_dispatcher(&mut fixture.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(wire_id.into());
        fixture.client.dispatch_request_for_tests(
            wire_id,
            &mut fixture.state,
            request,
            &mut client_dispatcher,
        )
    }

    fn string_words(text: &str) -> Vec<u32> {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        let len = bytes.len() as u32;
        while bytes.len() % 4 != 0 {
            bytes.push(0);
        }
        let mut words = vec![len];
        for chunk in bytes.chunks(4) {
            words.push(u32::from_ne_bytes(chunk.try_into().unwrap()));
        }
        words
    }

    fn get_text_input(fixture: &mut Fixture, id: u32) -> RequestResult {
        let manager = u32::from(fixture.manager.wayland_id());
        dispatch(fixture, manager, 1, &[id, 4])
    }

    fn text_input(fixture: &Fixture, id: u32) -> Resolved<ZwpTextInputV3Id> {
        fixture
            .client
            .resolve(ZwpTextInputV3Id::from(id), &fixture.state)
            .unwrap()
    }

    fn enable(fixture: &mut Fixture, id: u32) {
        let _ = text_input(fixture, id);
        dispatch(fixture, id, 1, &[]).unwrap();
    }

    fn disable(fixture: &mut Fixture, id: u32) {
        let _ = text_input(fixture, id);
        dispatch(fixture, id, 2, &[]).unwrap();
    }

    fn set_surrounding(fixture: &mut Fixture, id: u32, text: &str, cursor: i32, anchor: i32) {
        let _ = text_input(fixture, id);
        let mut words = string_words(text);
        words.push(cursor as u32);
        words.push(anchor as u32);
        dispatch(fixture, id, 3, &words).unwrap();
    }

    fn commit(fixture: &mut Fixture, id: u32) {
        let _ = text_input(fixture, id);
        dispatch(fixture, id, 7, &[]).unwrap();
    }

    fn focus_surface(fixture: &mut Fixture, surface: Resolved<WlSurfaceId>) {
        crate::input::set_keyboard_focus(
            &mut fixture.state,
            &mut fixture.dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(SurfaceFocus::new(surface)),
        );
        drain(fixture);
    }

    fn drain(fixture: &mut Fixture) {
        let actions = fixture
            .dispatcher
            .test_take_actions_for::<ClientAction, ClientId>(fixture.client.client_id());
        for action in actions {
            if let ClientAction::TextInputEvent { .. } = &action {
                fixture
                    .client
                    .process(&mut fixture.state, action, &mut fixture.dispatcher)
                    .unwrap();
            }
        }
    }

    fn opcodes(fixture: &Fixture, object: u32) -> Vec<u32> {
        test_sent_opcodes(&fixture.dispatcher, object)
    }

    #[test]
    fn commit_kinds_follow_the_enabled_edge() {
        use crate::input::ime::commit_kind;
        assert_eq!(commit_kind(false, true, true), TextInputCommitKind::Enable);
        assert_eq!(commit_kind(true, false, false), TextInputCommitKind::Disable);
        assert_eq!(commit_kind(true, false, true), TextInputCommitKind::Disable);
        assert_eq!(commit_kind(true, true, true), TextInputCommitKind::Reset);
        assert_eq!(commit_kind(true, true, false), TextInputCommitKind::Update);
        assert_eq!(commit_kind(false, false, false), TextInputCommitKind::Update);
    }

    #[test]
    fn a_second_enable_while_enabled_keeps_the_slot_and_counts() {
        let mut fixture = new_fixture();
        let surface = fixture.surface;
        focus_surface(&mut fixture, surface);
        get_text_input(&mut fixture, 7).unwrap();
        enable(&mut fixture, 7);
        set_surrounding(&mut fixture, 7, "one", 0, 0);
        commit(&mut fixture, 7);
        enable(&mut fixture, 7);
        commit(&mut fixture, 7);

        let text_input = text_input(&fixture, 7);
        assert_eq!(fixture.state.seats.seat0.ime.active_text_input(), Some(text_input));
        assert_eq!(text_input.rref(&fixture.state).commit_count(), 2);
        // `enable` reset the pending state, so the old surrounding text is gone.
        assert!(text_input.rref(&fixture.state).surrounding().is_none());
    }

    #[test]
    fn enable_wipes_pending_state_and_commit_counts() {
        let mut fixture = new_fixture();
        let surface = fixture.surface;
        focus_surface(&mut fixture, surface);
        get_text_input(&mut fixture, 7).unwrap();
        set_surrounding(&mut fixture, 7, "before", 0, 0);
        enable(&mut fixture, 7);
        set_surrounding(&mut fixture, 7, "after", 1, 1);
        commit(&mut fixture, 7);

        let text_input = text_input(&fixture, 7);
        let object = text_input.rref(&fixture.state);
        assert_eq!(object.commit_count(), 1);
        assert!(object.is_enabled());
        assert_eq!(object.surrounding().map(|text| text.0.as_str()), Some("after"));
        assert_eq!(fixture.state.seats.seat0.ime.active_text_input(), Some(text_input));

        commit(&mut fixture, 7);
        assert_eq!(text_input.rref(&fixture.state).commit_count(), 2);
    }

    #[test]
    fn a_second_enable_on_the_seat_is_ignored() {
        let mut fixture = new_fixture();
        let surface = fixture.surface;
        focus_surface(&mut fixture, surface);
        get_text_input(&mut fixture, 7).unwrap();
        get_text_input(&mut fixture, 8).unwrap();
        enable(&mut fixture, 7);
        commit(&mut fixture, 7);
        enable(&mut fixture, 8);
        commit(&mut fixture, 8);
        assert_eq!(
            fixture.state.seats.seat0.ime.active_text_input(),
            Some(text_input(&fixture, 7))
        );

        disable(&mut fixture, 8);
        commit(&mut fixture, 8);
        assert_eq!(
            fixture.state.seats.seat0.ime.active_text_input(),
            Some(text_input(&fixture, 7))
        );

        disable(&mut fixture, 7);
        commit(&mut fixture, 7);
        assert!(fixture.state.seats.seat0.ime.active_text_input().is_none());
        assert!(!text_input(&fixture, 7).rref(&fixture.state).is_enabled());

        enable(&mut fixture, 8);
        commit(&mut fixture, 8);
        assert_eq!(
            fixture.state.seats.seat0.ime.active_text_input(),
            Some(text_input(&fixture, 8))
        );
    }

    #[test]
    fn reset_keeps_the_text_input_active() {
        let mut fixture = new_fixture();
        let surface = fixture.surface;
        focus_surface(&mut fixture, surface);
        get_text_input(&mut fixture, 7).unwrap();
        enable(&mut fixture, 7);
        commit(&mut fixture, 7);
        disable(&mut fixture, 7);
        enable(&mut fixture, 7);
        set_surrounding(&mut fixture, 7, "again", 0, 0);
        commit(&mut fixture, 7);

        let text_input = text_input(&fixture, 7);
        assert_eq!(fixture.state.seats.seat0.ime.active_text_input(), Some(text_input));
        assert!(text_input.rref(&fixture.state).is_enabled());
        assert_eq!(
            text_input
                .rref(&fixture.state)
                .surrounding()
                .map(|text| text.0.as_str()),
            Some("again")
        );
    }

    #[test]
    fn enter_before_any_commit_uses_serial_zero() {
        let mut fixture = new_fixture();
        let surface = fixture.surface;
        get_text_input(&mut fixture, 7).unwrap();
        focus_surface(&mut fixture, surface);
        assert_eq!(opcodes(&fixture, 7), vec![0, 5]);
        assert!(crate::capture::test_sent_arg(&fixture.dispatcher, 7, 5, 0));
        assert_eq!(text_input(&fixture, 7).rref(&fixture.state).entered(), Some(surface));
    }

    #[test]
    fn get_text_input_while_focused_enters_immediately() {
        let mut fixture = new_fixture();
        let surface = fixture.surface;
        focus_surface(&mut fixture, surface);
        get_text_input(&mut fixture, 7).unwrap();
        assert_eq!(opcodes(&fixture, 7), vec![0, 5]);
        assert_eq!(text_input(&fixture, 7).rref(&fixture.state).entered(), Some(surface));
    }

    #[test]
    fn focus_change_between_two_surfaces_leaves_then_enters() {
        let mut fixture = new_fixture();
        let first = fixture.surface;
        let other = insert_surface(&mut fixture.client, &mut fixture.state, 9);
        get_text_input(&mut fixture, 7).unwrap();
        focus_surface(&mut fixture, first);
        let first = opcodes(&fixture, 7);
        focus_surface(&mut fixture, other);
        let second = opcodes(&fixture, 7);
        assert_eq!(&second[first.len()..], &[1, 5, 0, 5]);
        assert_eq!(text_input(&fixture, 7).rref(&fixture.state).entered(), Some(other));
        assert!(fixture.state.seats.seat0.ime.active_text_input().is_none());
    }

    #[test]
    fn focus_change_between_clients_leaves_the_old_client() {
        let mut fixture = new_fixture();
        let surface = fixture.surface;
        get_text_input(&mut fixture, 20).unwrap();
        focus_surface(&mut fixture, surface);
        enable(&mut fixture, 20);
        commit(&mut fixture, 20);

        let mut other_client = Client::new_for_tests(ClientId::from_raw(2));
        let other_surface = insert_surface(&mut other_client, &mut fixture.state, 11);
        let _seat = other_client
            .insert_object(&mut fixture.state, WlSeat::new(WlSeatId::from(4)))
            .0;
        let _manager = other_client
            .insert_object(
                &mut fixture.state,
                ZwpTextInputManagerV3::new(ZwpTextInputManagerV3Id::from(6), 1),
            )
            .0;
        let request = request(6, 1, &[30, 4]);
        let mut client_dispatcher = other_client.test_dispatcher(&mut fixture.dispatcher);
        client_dispatcher.set_requester_object_id_for_tests(6.into());
        other_client
            .dispatch_request_for_tests(6u32, &mut fixture.state, request, &mut client_dispatcher)
            .unwrap();
        crate::input::set_keyboard_focus(
            &mut fixture.state,
            &mut fixture.dispatcher,
            crate::seats::SeatId::SEAT0,
            Some(SurfaceFocus::new(other_surface)),
        );
        drain(&mut fixture);
        drain_client(&mut other_client, &mut fixture);

        let left = opcodes(&fixture, 20);
        assert_eq!(&left[left.len() - 2..], &[1, 5]);
        assert_eq!(opcodes(&fixture, 30), vec![0, 5]);
        assert!(fixture.state.seats.seat0.ime.active_text_input().is_none());
        assert!(!text_input(&fixture, 20).rref(&fixture.state).is_enabled());
        assert_eq!(
            other_client
                .resolve(ZwpTextInputV3Id::from(30), &fixture.state)
                .unwrap()
                .rref(&fixture.state)
                .entered(),
            Some(other_surface)
        );
    }

    fn drain_client(client: &mut Client, fixture: &mut Fixture) {
        let actions = fixture
            .dispatcher
            .test_take_actions_for::<ClientAction, ClientId>(client.client_id());
        for action in actions {
            if let ClientAction::TextInputEvent { .. } = &action {
                client
                    .process(&mut fixture.state, action, &mut fixture.dispatcher)
                    .unwrap();
            }
        }
    }

    #[test]
    fn destroying_the_active_text_input_clears_it() {
        let mut fixture = new_fixture();
        let surface = fixture.surface;
        focus_surface(&mut fixture, surface);
        get_text_input(&mut fixture, 7).unwrap();
        enable(&mut fixture, 7);
        commit(&mut fixture, 7);
        let _ = text_input(&fixture, 7);
        dispatch(&mut fixture, 7, 0, &[]).unwrap();
        assert!(fixture.state.seats.seat0.ime.active_text_input().is_none());
        assert!(fixture
            .client
            .resolve(ZwpTextInputV3Id::from(7), &fixture.state)
            .is_none());
    }

    #[test]
    fn a_commit_without_enter_counts_but_is_ignored() {
        let mut fixture = new_fixture();
        get_text_input(&mut fixture, 7).unwrap();
        enable(&mut fixture, 7);
        set_surrounding(&mut fixture, 7, "x", 0, 0);
        commit(&mut fixture, 7);

        let text_input = text_input(&fixture, 7);
        assert_eq!(text_input.rref(&fixture.state).commit_count(), 1);
        assert!(!text_input.rref(&fixture.state).is_enabled());
        assert!(text_input.rref(&fixture.state).surrounding().is_none());
        assert!(fixture.state.seats.seat0.ime.active_text_input().is_none());

        let surface = fixture.surface;
        focus_surface(&mut fixture, surface);
        assert!(crate::capture::test_sent_arg(&fixture.dispatcher, 7, 5, 1));
        enable(&mut fixture, 7);
        commit(&mut fixture, 7);
        assert_eq!(fixture.state.seats.seat0.ime.active_text_input(), Some(text_input));
    }

    #[test]
    fn leave_resets_the_state_and_the_next_enable_is_an_edge() {
        let mut fixture = new_fixture();
        let first = fixture.surface;
        let other = insert_surface(&mut fixture.client, &mut fixture.state, 9);
        focus_surface(&mut fixture, first);
        get_text_input(&mut fixture, 7).unwrap();
        enable(&mut fixture, 7);
        set_surrounding(&mut fixture, 7, "abc", 1, 1);
        commit(&mut fixture, 7);

        focus_surface(&mut fixture, other);
        let text_input = text_input(&fixture, 7);
        assert!(!text_input.rref(&fixture.state).is_enabled());
        assert!(text_input.rref(&fixture.state).surrounding().is_none());
        assert_eq!(text_input.rref(&fixture.state).entered(), Some(other));
        assert_eq!(text_input.rref(&fixture.state).commit_count(), 1);

        enable(&mut fixture, 7);
        commit(&mut fixture, 7);
        assert_eq!(fixture.state.seats.seat0.ime.active_text_input(), Some(text_input));
    }

    #[test]
    fn a_cursor_inside_a_code_point_disconnects() {
        let mut fixture = new_fixture();
        get_text_input(&mut fixture, 7).unwrap();
        let _ = text_input(&fixture, 7);
        let mut words = string_words("é");
        words.push(1);
        words.push(1);
        dispatch(&mut fixture, 7, 3, &words).unwrap();
        assert!(fixture.dispatcher.test_has_queued_action(|action: &crate::clients::ClientManagerAction| {
            matches!(action, crate::clients::ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        }));
    }

    #[test]
    fn a_version_two_request_on_a_version_one_object_disconnects() {
        let mut fixture = new_fixture();
        get_text_input(&mut fixture, 7).unwrap();
        let _ = text_input(&fixture, 7);
        dispatch(&mut fixture, 7, 9, &[]).unwrap();
        assert!(fixture.dispatcher.test_has_queued_action(|action: &crate::clients::ClientManagerAction| {
            matches!(action, crate::clients::ClientManagerAction::Close { id } if *id == ClientId::from_raw(1))
        }));
        let mut code = None;
        fixture.dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            if buffer.len() >= 16
                && u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) == 1
                && u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff == 0
            {
                code = Some(u32::from_ne_bytes(buffer[12..16].try_into().unwrap()));
            }
        });
        assert_eq!(code, Some(crate::protocol_generated::wl_display::Error::InvalidMethod as u32));
    }

    #[test]
    fn commit_on_a_removed_seat_is_ignored() {
        let mut fixture = new_fixture();
        let _ = fixture
            .client
            .insert_object(
                &mut fixture.state,
                WlSeat::new_on(WlSeatId::from(9), crate::seats::SeatId::TOMBSTONE),
            )
            .0;
        let manager = u32::from(fixture.manager.wayland_id());
        dispatch(&mut fixture, manager, 1, &[10, 9]).unwrap();
        enable(&mut fixture, 10);
        // Entered, so `commit` gets past its early return and meets the seat guard.
        let surface = fixture.surface;
        text_input(&fixture, 10)
            .ref_mut(&mut fixture.state)
            .set_entered(Some(surface));
        commit(&mut fixture, 10);
        let _ = text_input(&fixture, 10);
        dispatch(&mut fixture, 10, 0, &[]).unwrap(); // destroy
        assert!(fixture.state.seats.seat0.ime.active_text_input().is_none());
        assert!(fixture.state.seats.tombstone_is_pristine());
    }
}
