//! `ext_idle_notification_v1` objects.
//!
//! The timeout starts when the notification is created, as the protocol
//! requires and as wlroots, Smithay, and Hyprland do (`update(0)` in
//! Hyprland). Jay turns a zero timeout into one millisecond; a zero timeout
//! here sends `idled` immediately. Activity restarts the full timeout from
//! that event. `resumed` is sent only after `idled`, and never twice in a row.
//!
//! A notification belongs to the seat of its `wl_seat` argument; only activity on that seat restarts it.
//!
//! wlroots, Smithay, and Hyprland arm one timer per notification. Those
//! deadlines share this compositor's single idle timerfd. When inhibitors are
//! honored, an inhibitor-aware notification stays resumed with no deadline.
//! Lifting inhibition starts a fresh timeout. Input-idle notifications ignore
//! that bit.

use std::time::{Duration, Instant};

use crate::{
    clients::{
        Client, ClientAction, ClientDispatcher, ClientId, EventWriter, RawRequest, Resolved,
    },
    object::{Parser, RequestResult, WaylandObject},
    protocol_generated::{ext_idle_notification_v1, ExtIdleNotificationV1Id, WaylandId, WlSeatId},
    runner::Dispatcher,
    scheduler::idle_scheduler::{IdleDeadlineId, IdleSchedulerAction},
    seats::SeatId,
    state::{ObjectId, State},
    wayland_objects::wl_display::WlDisplay,
};

/// Which idle transition to deliver. Stored on [`ClientAction`] so the client
/// model performs the write when it is not inside this object's handler.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IdleNotice {
    Idled,
    Resumed,
}

#[derive(Debug)]
pub struct ExtIdleNotificationV1 {
    id: ExtIdleNotificationV1Id,
    client_id: ClientId,
    seat: Resolved<WlSeatId>,
    seat_id: SeatId,
    timeout: Duration,
    obey_inhibitors: bool,
    idle: bool,
    deadline: Option<Instant>,
    last_activity: Option<Instant>,
    deadline_id: IdleDeadlineId,
}

impl ExtIdleNotificationV1 {
    fn new(
        id: ExtIdleNotificationV1Id,
        client_id: ClientId,
        seat: Resolved<WlSeatId>,
        seat_id: SeatId,
        timeout_msec: u32,
        obey_inhibitors: bool,
    ) -> Self {
        Self {
            id,
            client_id,
            seat,
            seat_id,
            timeout: Duration::from_millis(u64::from(timeout_msec)),
            obey_inhibitors,
            idle: false,
            deadline: None,
            last_activity: None,
            deadline_id: IdleDeadlineId::from_raw(0),
        }
    }

    fn attach(&mut self, object_id: ObjectId) {
        self.deadline_id = IdleDeadlineId::from_raw(object_id.as_u64());
    }

    pub(crate) fn seat(&self) -> Resolved<WlSeatId> {
        self.seat
    }

    pub(crate) fn seat_id(&self) -> SeatId {
        self.seat_id
    }

    pub(crate) fn obeys_inhibitors(&self) -> bool {
        self.obey_inhibitors
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.idle
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub(crate) fn deadline_id(&self) -> IdleDeadlineId {
        self.deadline_id
    }

    pub(crate) fn send_notice(&self, notice: IdleNotice, dispatcher: &mut ClientDispatcher) {
        let event = match notice {
            IdleNotice::Idled => ext_idle_notification_v1::Event::Idled,
            IdleNotice::Resumed => ext_idle_notification_v1::Event::Resumed,
        };
        self.send_event(event, dispatcher);
    }

    fn emit(&self, dispatcher: &mut Dispatcher, notice: IdleNotice) {
        dispatcher
            .dispatch_to(self.client_id, ClientAction::IdleNotification { id: self.id, notice });
    }

    /// Arm from `now`. A zero timeout becomes idle immediately and does not
    /// start `resumed`; the object is not idle until this runs.
    fn arm_from(&mut self, dispatcher: &mut Dispatcher, now: Instant) {
        if self.timeout.is_zero() {
            self.mark_idle(dispatcher);
            return;
        }
        let at = now + self.timeout;
        self.deadline = Some(at);
        dispatcher.dispatch(IdleSchedulerAction::SetDeadline { id: self.deadline_id, at });
    }

    fn mark_idle(&mut self, dispatcher: &mut Dispatcher) {
        if self.idle {
            return;
        }
        self.idle = true;
        self.deadline = None;
        self.emit(dispatcher, IdleNotice::Idled);
        dispatcher.dispatch(IdleSchedulerAction::ClearDeadline { id: self.deadline_id });
    }

    fn handle_activity(&mut self, dispatcher: &mut Dispatcher, now: Instant, inhibited: bool) {
        self.last_activity = Some(now);
        if self.obey_inhibitors && inhibited {
            if self.idle || self.deadline.is_some() {
                self.inhibit(dispatcher);
            }
            return;
        }
        if self.idle {
            self.idle = false;
            self.deadline = None;
            self.emit(dispatcher, IdleNotice::Resumed);
        }
        if self.deadline.is_none() || self.timeout.is_zero() {
            self.arm_from(dispatcher, now);
        }
    }

    fn evaluate_at(&mut self, dispatcher: &mut Dispatcher, now: Instant, inhibited: bool) {
        if self.obey_inhibitors && inhibited {
            return;
        }
        let Some(deadline) = self.deadline else {
            return;
        };
        if self.idle || deadline > now {
            return;
        }
        let effective = self
            .last_activity
            .map(|t| t + self.timeout)
            .unwrap_or(deadline)
            .max(deadline);
        if effective > now {
            self.deadline = Some(effective);
            dispatcher
                .dispatch(IdleSchedulerAction::SetDeadline { id: self.deadline_id, at: effective });
        } else {
            self.mark_idle(dispatcher);
        }
    }

    pub(crate) fn inhibit(&mut self, dispatcher: &mut Dispatcher) {
        if !self.obey_inhibitors {
            return;
        }
        if self.idle {
            self.idle = false;
            self.emit(dispatcher, IdleNotice::Resumed);
        }
        if self.deadline.take().is_some() {
            dispatcher.dispatch(IdleSchedulerAction::ClearDeadline { id: self.deadline_id });
        }
    }

    pub(crate) fn resume_after_inhibition(&mut self, dispatcher: &mut Dispatcher, now: Instant) {
        if !self.obey_inhibitors {
            return;
        }
        self.arm_from(dispatcher, now);
    }

    fn release_deadline(&mut self, dispatcher: &mut Dispatcher) {
        self.deadline = None;
        dispatcher.dispatch(IdleSchedulerAction::ClearDeadline { id: self.deadline_id });
    }

    fn unregister(this: Resolved<ExtIdleNotificationV1Id>, state: &mut State) {
        let object_id = this.object_id();
        state
            .idle_notifications
            .retain(|notification| notification.object_id() != object_id);
    }
}

/// Real input on `seat`. Every live notification created for that seat restarts
/// from `now`. A notification stays tied to the seat it was created on, so
/// activity on another seat does not reset it.
pub(crate) fn on_activity(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    seat: SeatId,
    now: Instant,
) {
    if state.idle_notifications.is_empty() {
        return;
    }
    let inhibited = state.idle_inhibitors_honored;
    for notification_ref in &state.idle_notifications {
        let Some(notification) = state
            .objects
            .try_ref_object_mut::<ExtIdleNotificationV1>(notification_ref.object_id())
        else {
            continue;
        };
        if notification.seat_id() != seat {
            continue;
        }
        notification.handle_activity(dispatcher, now, inhibited);
    }
}

/// `seat` was removed: its notifications stop and are forgotten.
pub(crate) fn retire_seat(state: &mut State, dispatcher: &mut Dispatcher, seat: SeatId) {
    let object_ids: Vec<ObjectId> = state
        .idle_notifications
        .iter()
        .map(|notification| notification.object_id())
        .collect();
    let mut retired = Vec::new();
    for object_id in object_ids {
        let Some(notification) = state
            .objects
            .try_ref_object_mut::<ExtIdleNotificationV1>(object_id)
        else {
            continue;
        };
        if notification.seat_id() == seat {
            notification.release_deadline(dispatcher);
            retired.push(object_id);
        }
    }
    state
        .idle_notifications
        .retain(|notification| !retired.contains(&notification.object_id()));
}

/// Send `idled` for notifications whose deadline is at or before `now`.
pub(crate) fn evaluate(state: &mut State, dispatcher: &mut Dispatcher, now: Instant) {
    let inhibited = state.idle_inhibitors_honored;
    let object_ids: Vec<ObjectId> = state
        .idle_notifications
        .iter()
        .map(|notification| notification.object_id())
        .collect();
    for object_id in object_ids {
        let Some(notification) = state
            .objects
            .try_ref_object_mut::<ExtIdleNotificationV1>(object_id)
        else {
            continue;
        };
        notification.evaluate_at(dispatcher, now, inhibited);
    }
}

pub(crate) fn create_notification(
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
    id: ExtIdleNotificationV1Id,
    timeout_msec: u32,
    seat: WlSeatId,
    obey_inhibitors: bool,
    now: Instant,
) -> RequestResult {
    let seat = client.resolve_or_disconnect(seat, state, dispatcher)?;
    let seat_id = seat
        .try_ref(state)
        .map(|seat| seat.seat())
        .unwrap_or(SeatId::TOMBSTONE);
    let inhibited = obey_inhibitors && state.idle_inhibitors_honored;
    let state_has_seat = state.seats.contains(seat_id);
    let resolved = {
        let (resolved, notification) = client.insert_object(
            state,
            ExtIdleNotificationV1::new(
                id,
                client.client_id(),
                seat,
                seat_id,
                timeout_msec,
                obey_inhibitors,
            ),
        );
        notification.attach(resolved.object_id());
        if !inhibited && state_has_seat {
            notification.arm_from(dispatcher, now);
        }
        resolved
    };
    // A notification whose seat is gone is created but never fires.
    if !state_has_seat {
        return Ok(());
    }
    state.idle_notifications.push(resolved);
    Ok(())
}

impl WaylandObject for ExtIdleNotificationV1 {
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
        match client.parse::<Self>(req, dispatcher)? {
            ext_idle_notification_v1::Request::Destroy => {
                this.ref_mut(state).release_deadline(dispatcher);
                Self::unregister(this, state);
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
        this.ref_mut(state).release_deadline(dispatcher);
        Self::unregister(this, state);
    }
}

crate::object::impl_object_for_wayland!(ExtIdleNotificationV1);
