use std::{
    any::{Any, TypeId},
    cmp::Ordering,
    collections::{BTreeMap, VecDeque},
    rc::Rc,
};

use crate::{io_uring::model::IoUringAction, utils::strip_type_name, State};

type Result<T> = std::result::Result<T, ModelFailure>;

/// How one model action ended.
///
/// `Ok(())` continues the session. These variants are the only recoverable
/// exits from [`Model::process`].
///
/// Panics and aborts that remain are ownership or post-validation invariants,
/// not device or protocol failures. Dropping an [`crate::indexmap::IndexMap`]
/// while a grab is live aborts. A dispatcher aimed at the wrong model type,
/// a missing `Model::STOP`, and a value that was checked and then found
/// absent (a live output id, a KMS property required by an object the kernel
/// just returned) still panic. Expected startup, poll, modeset, buffer, and
/// EGL failures return [`ModelFailure::Shutdown`] or skip that output.
#[derive(Debug)]
pub enum ModelFailure {
    /// This model cannot continue. The runner stops it and keeps the session.
    StopModel,
    /// The session cannot continue. The first such request owns the exit.
    Shutdown(ShutdownReason),
}

/// Why the compositor is leaving the run loop.
///
/// The first request wins. Later requests are recorded as diagnostics and do
/// not change the exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShutdownReason {
    Quit,
    /// `signo` is the libc signal number. The exit code is `128 + signo`.
    Signal(i32),
    Fatal {
        source: &'static str,
        message: String,
    },
}

impl std::fmt::Display for ShutdownReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShutdownReason::Quit => write!(f, "quit"),
            ShutdownReason::Signal(signo) => write!(f, "signal {signo}"),
            ShutdownReason::Fatal { source, message } => write!(f, "{source}: {message}"),
        }
    }
}

/// One pause/resume failure, and whether the session can continue after it.
///
/// A device or output fault drops only that device or output. Losing the
/// logind session, the system bus, or the last usable output uses the
/// Milestone 2 shutdown path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionFault {
    MalformedSignal,
    PauseAckWrite,
    MissingResumeFd,
    UnusableResumeFd,
    InputRestore,
    KmsRefresh,
    Modeset,
    SessionGone,
    BusClosed,
    NoUsableOutput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionOutcome {
    Isolate,
    Shutdown,
}

impl SessionFault {
    pub(crate) fn outcome(self) -> SessionOutcome {
        match self {
            Self::MalformedSignal
            | Self::PauseAckWrite
            | Self::MissingResumeFd
            | Self::UnusableResumeFd
            | Self::InputRestore
            | Self::KmsRefresh
            | Self::Modeset => SessionOutcome::Isolate,
            Self::SessionGone | Self::BusClosed | Self::NoUsableOutput => SessionOutcome::Shutdown,
        }
    }

    fn source(self) -> &'static str {
        match self {
            Self::NoUsableOutput => "drm",
            Self::MalformedSignal
            | Self::PauseAckWrite
            | Self::MissingResumeFd
            | Self::UnusableResumeFd
            | Self::InputRestore
            | Self::KmsRefresh
            | Self::Modeset
            | Self::SessionGone
            | Self::BusClosed => "dbus",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::MalformedSignal => "malformed logind signal",
            Self::PauseAckWrite => "pause acknowledgement failed",
            Self::MissingResumeFd => "resume signal has no file descriptor",
            Self::UnusableResumeFd => "resume file descriptor is unusable",
            Self::InputRestore => "input restore failed",
            Self::KmsRefresh => "KMS property refresh failed",
            Self::Modeset => "restore modeset failed",
            Self::SessionGone => "logind session is gone",
            Self::BusClosed => "system bus closed",
            Self::NoUsableOutput => "no usable output",
        }
    }
}

pub(crate) fn isolate_session_fault(fault: SessionFault, detail: impl std::fmt::Display) {
    assert_eq!(fault.outcome(), SessionOutcome::Isolate);
    log::warn!("{}: {detail}", fault.label());
}

pub(crate) fn session_shutdown(fault: SessionFault, message: impl Into<String>) -> ShutdownReason {
    assert_eq!(fault.outcome(), SessionOutcome::Shutdown);
    ShutdownReason::Fatal { source: fault.source(), message: message.into() }
}

/// Shell convention: a signal exits as `128 + signo` (SIGINT is 130, SIGTERM is 143).
pub fn exit_code(reason: &ShutdownReason) -> i32 {
    match reason {
        ShutdownReason::Quit => 0,
        ShutdownReason::Signal(signo) => 128 + signo,
        ShutdownReason::Fatal { .. } => 1,
    }
}

/// Where a requested shutdown is. Later phases insert device and client stops
/// before the runner reports [`ShutdownPhase::Finished`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownPhase {
    Draining,
    Finished,
}

#[derive(Debug)]
pub struct ExitOutcome {
    pub code: i32,
    pub reason: ShutdownReason,
    pub phase: ShutdownPhase,
    pub diagnostics: Vec<String>,
}

impl std::fmt::Display for ExitOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit {} ({})", self.code, self.reason)?;
        for note in &self.diagnostics {
            write!(f, "; ignored {note}")?;
        }
        Ok(())
    }
}

struct ShutdownState {
    reason: ShutdownReason,
    phase: ShutdownPhase,
    diagnostics: Vec<String>,
}

pub trait ModelInstanceId: Copy + 'static {
    type Model: Model;

    fn into_raw(self) -> u64;
}

#[cfg(test)]
pub(crate) struct SentClientEvent {
    pub(crate) buffer: Box<[u8]>,
    pub(crate) fd_count: usize,
}

pub struct Dispatcher {
    /// Actions to dispatch
    queue: VecDeque<AnyAction>,
    /// Models to add
    pending_add: VecDeque<(ActionId, AnyModel)>,
    /// Models to remove
    pending_remove: VecDeque<ActionId>,
    shutdown: Option<ShutdownState>,
    #[cfg(test)]
    sent_events: Vec<SentClientEvent>,
}

impl Default for Dispatcher {
    fn default() -> Self {
        Self {
            queue: VecDeque::with_capacity(1024),
            pending_add: VecDeque::with_capacity(1024),
            pending_remove: VecDeque::with_capacity(1024),
            shutdown: None,
            #[cfg(test)]
            sent_events: Vec::new(),
        }
    }
}

impl Dispatcher {
    pub fn dispatch<A>(&mut self, action: A)
    where
        A: Sized + 'static,
    {
        assert_ne!(TypeId::of::<A>(), TypeId::of::<AnyAction>());
        self.queue.push_back(AnyAction::from(action));
    }

    pub fn dispatch_to<I>(&mut self, id: I, action: <I::Model as Model>::Action)
    where
        I: ModelInstanceId,
    {
        self.queue.push_back(AnyAction::from_id(id, action));
    }

    pub fn redispatch_to<R: 'static>(&mut self, redispatcher: Redispatcher<R>, action: R) {
        if let Some(action) = redispatcher.make(action) {
            self.queue.push_back(action);
        };
    }

    pub fn start<M>(&mut self)
    where
        M: Model,
    {
        self.dispatch(M::START.unwrap());
    }

    pub fn add_model<I>(&mut self, id: I, model: I::Model)
    where
        I: ModelInstanceId,
    {
        let action_id = ActionId::of_model::<I>(id);
        self.pending_add
            .push_back((action_id, Box::new(model).into_vtable()));
    }

    pub fn start_model<I>(&mut self, id: I, model: I::Model)
    where
        I: ModelInstanceId,
    {
        self.add_model(id, model);
        self.dispatch_to(id, <I::Model as Model>::START.unwrap());
    }

    pub fn start_model2<M>(&mut self, model: M)
    where
        M: Model,
    {
        let action_id = ActionId::of::<M::Action>();
        self.pending_add
            .push_back((action_id, Box::new(model).into_vtable()));
        self.dispatch(M::START.unwrap());
    }

    pub fn stop_model<I>(&mut self, id: I)
    where
        I: ModelInstanceId,
    {
        let action_id = ActionId::of_model::<I>(id);
        self.pending_remove.push_back(action_id);
    }

    /// Record a session shutdown. The first reason owns the exit code.
    pub fn request_shutdown(&mut self, reason: ShutdownReason) {
        match &mut self.shutdown {
            Some(state) => {
                let note = reason.to_string();
                log::info!(
                    "shutdown already in progress ({}); additional request ignored: {note}",
                    state.reason
                );
                state.diagnostics.push(note);
            }
            None => {
                log::info!("shutdown requested: {reason}");
                self.shutdown = Some(ShutdownState {
                    reason,
                    phase: ShutdownPhase::Draining,
                    diagnostics: Vec::new(),
                });
            }
        }
    }

    pub fn shutdown_requested(&self) -> bool {
        self.shutdown.is_some()
    }

    /// Queue removal of a singleton model. Repeated calls stay idempotent.
    pub fn stop_singleton<M>(&mut self)
    where
        M: Model,
    {
        let id = ActionId::of::<M::Action>();
        if !self.pending_remove.contains(&id) {
            self.pending_remove.push_back(id);
        }
    }

    fn take_exit(&mut self) -> Option<ExitOutcome> {
        let ShutdownState { reason, phase, diagnostics } = self.shutdown.take()?;
        debug_assert_eq!(phase, ShutdownPhase::Draining);
        Some(ExitOutcome {
            code: exit_code(&reason),
            reason,
            phase: ShutdownPhase::Finished,
            diagnostics,
        })
    }
}

#[cfg(test)]
impl Dispatcher {
    pub(crate) fn test_has_queued_action<T: 'static>(
        &self,
        predicate: impl Fn(&T) -> bool,
    ) -> bool {
        self.queue
            .iter()
            .filter_map(|action| action.ptr.downcast_ref::<T>())
            .any(predicate)
    }

    pub(crate) fn test_for_each_queued_action<T: 'static>(&self, mut visit: impl FnMut(&T)) {
        for action in self.queue.iter() {
            if let Some(action) = action.ptr.downcast_ref::<T>() {
                visit(action);
            }
        }
    }

    pub(crate) fn test_matching_actions_for<T: 'static, I: ModelInstanceId>(
        &self,
        id: I,
        mut visit: impl FnMut(&T),
    ) {
        let id = Some(id.into_raw());
        for action in self.queue.iter().filter(|action| action.id.specifier == id) {
            if let Some(action) = action.ptr.downcast_ref::<T>() {
                visit(action);
            }
        }
    }

    pub(crate) fn test_take_actions_for<T: 'static, I: ModelInstanceId>(
        &mut self,
        id: I,
    ) -> Vec<T> {
        let specifier = Some(id.into_raw());
        let mut taken = Vec::new();
        let mut kept = VecDeque::new();
        while let Some(action) = self.queue.pop_front() {
            if action.id.specifier == specifier {
                match action.ptr.downcast::<T>() {
                    Ok(value) => {
                        taken.push(*value);
                        continue;
                    }
                    Err(ptr) => {
                        kept.push_back(AnyAction {
                            id: action.id,
                            ptr,
                            type_name: action.type_name,
                        });
                        continue;
                    }
                }
            }
            kept.push_back(action);
        }
        self.queue = kept;
        taken
    }

    pub(crate) fn test_has_queued_action_for<T: 'static, I: ModelInstanceId>(
        &self,
        id: I,
        predicate: impl Fn(&T) -> bool,
    ) -> bool {
        let id = Some(id.into_raw());
        self.queue
            .iter()
            .filter(|action| action.id.specifier == id)
            .filter_map(|action| action.ptr.downcast_ref::<T>())
            .any(predicate)
    }

    pub(crate) fn test_stop_queued<I: ModelInstanceId>(&self, id: I) -> bool {
        let id = ActionId::of_model::<I>(id);
        self.pending_remove.iter().any(|queued| *queued == id)
    }

    pub(crate) fn test_count_queued_action<T: 'static>(
        &self,
        predicate: impl Fn(&T) -> bool,
    ) -> usize {
        self.queue
            .iter()
            .filter_map(|action| action.ptr.downcast_ref::<T>())
            .filter(|action| predicate(action))
            .count()
    }

    /// Queue indexes of every `T` that matches, in the order the runner would run them.
    pub(crate) fn test_queued_positions<T: 'static>(
        &self,
        predicate: impl Fn(&T) -> bool,
    ) -> Vec<usize> {
        self.queue
            .iter()
            .enumerate()
            .filter_map(|(index, action)| {
                action
                    .ptr
                    .downcast_ref::<T>()
                    .filter(|action| predicate(action))
                    .map(|_| index)
            })
            .collect()
    }

    /// Removes every queued `T` and returns those values. Other actions stay queued.
    pub(crate) fn test_take_queued_actions<T: 'static>(&mut self) -> Vec<T> {
        let mut kept = VecDeque::new();
        let mut taken = Vec::new();
        for action in self.queue.drain(..) {
            match action.ptr.downcast::<T>() {
                Ok(value) => taken.push(*value),
                Err(ptr) => {
                    kept.push_back(AnyAction { id: action.id, ptr, type_name: action.type_name })
                }
            }
        }
        self.queue = kept;
        taken
    }

    pub(crate) fn test_record_sent_event(&mut self, event: SentClientEvent) {
        self.sent_events.push(event);
    }

    pub(crate) fn test_for_each_sent_event(&self, mut visit: impl FnMut(&SentClientEvent)) {
        for event in &self.sent_events {
            visit(event);
        }
    }

    pub(crate) fn test_has_sent_event(&self, predicate: impl Fn(&SentClientEvent) -> bool) -> bool {
        self.sent_events.iter().any(predicate)
    }

    pub(crate) fn test_count_sent_events(
        &self,
        predicate: impl Fn(&SentClientEvent) -> bool,
    ) -> usize {
        self.sent_events
            .iter()
            .filter(|event| predicate(event))
            .count()
    }

    pub(crate) fn test_clear_sent_events(&mut self) {
        self.sent_events.clear();
    }
}

pub enum Redispatcher<R> {
    Fun {
        ptr: Rc<dyn Fn(R) -> AnyAction>,
        type_name: &'static str,
    },
    WithId {
        ptr: Rc<dyn Fn(R) -> AnyAction>,
        id: u64,
        /// For printing/debug purpose only
        /// So we know to which model we redispatch
        type_name: &'static str,
    },
    Into {
        ptr: Rc<dyn Fn(R) -> AnyAction>,
        /// For printing/debug purpose only
        /// So we know to which model we redispatch
        type_name: &'static str,
    },
    None,
}

impl<R> Clone for Redispatcher<R> {
    fn clone(&self) -> Self {
        match self {
            Self::Fun { ptr, type_name } => Self::Fun { ptr: Rc::clone(ptr), type_name },
            Self::WithId { ptr, id, type_name } => {
                Self::WithId { ptr: Rc::clone(ptr), id: *id, type_name }
            }
            Self::Into { ptr, type_name } => Self::Into { ptr: Rc::clone(ptr), type_name },
            Self::None => Self::None,
        }
    }
}

impl<R: std::fmt::Debug> std::fmt::Debug for Redispatcher<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fun { ptr: _, type_name } => f.write_str(strip_type_name(type_name)),
            Self::WithId { id, ptr: _, type_name } => {
                f.write_fmt(format_args!("{}({:?})", strip_type_name(type_name), id))
            }
            Self::Into { ptr: _, type_name } => {
                f.write_fmt(format_args!("{}", strip_type_name(type_name)))
            }
            Self::None => f.write_str("None"),
        }
    }
}

impl<R: 'static> Redispatcher<R> {
    pub fn to<T: Model>(callback: impl Fn(R) -> T::Action + 'static) -> Self {
        let type_name = std::any::type_name::<T>();
        let ptr = Rc::new(move |result| AnyAction::from(callback(result)));
        Self::Fun { ptr, type_name }
    }

    pub fn to_instance<I>(
        id: I,
        callback: impl Fn(R) -> <I::Model as Model>::Action + 'static,
    ) -> Self
    where
        I: ModelInstanceId,
    {
        let raw_id = id.into_raw();
        let ptr = Rc::new(move |result| AnyAction::from_id(id, callback(result)));
        let type_name = std::any::type_name::<I::Model>();
        Self::WithId { id: raw_id, ptr, type_name }
    }

    pub fn to_any(callback: impl Fn(R) -> AnyAction + 'static) -> Self {
        let ptr = Rc::new(callback);
        Self::Fun { ptr, type_name: "" }
    }
}

impl<R: 'static> Redispatcher<R> {
    pub fn make(self, value: R) -> Option<AnyAction> {
        match self {
            Self::Fun { ptr, type_name: _ } => Some(ptr(value)),
            Self::Into { ptr, type_name: _ } => Some(ptr(value)),
            Self::WithId { id: _, ptr, type_name: _ } => Some(ptr(value)),
            Self::None => None,
        }
    }
}

// pub type Redispatcher<R> = fn(R) -> AnyAction;

struct ActionId {
    type_id: TypeId,
    /// This is an additional information about the action's model.
    /// It could be a `PeerId`, `ClientId`, etc, or any model
    /// having different instances alive.
    /// So the action go straight to the model instance.
    specifier: Option<u64>,
    /// `std::any::type_name` of the action type `T` (for logs / `Debug`).
    /// Not used for [`PartialEq`] / [`Ord`]; identity is only `type_id` + `specifier`.
    type_name: &'static str,
}

impl Copy for ActionId {}

impl Clone for ActionId {
    fn clone(&self) -> Self {
        *self
    }
}

impl PartialEq for ActionId {
    fn eq(&self, other: &Self) -> bool {
        let &ActionId { type_id, specifier, type_name: _ } = self;
        type_id == other.type_id && specifier == other.specifier
    }
}

impl Eq for ActionId {}

impl PartialOrd for ActionId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ActionId {
    fn cmp(&self, other: &Self) -> Ordering {
        let &ActionId { type_id, specifier, type_name: _ } = self;
        type_id
            .cmp(&other.type_id)
            .then_with(|| specifier.cmp(&other.specifier))
    }
}

impl std::fmt::Debug for ActionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let &ActionId { type_name, specifier, type_id: _ } = self;
        f.debug_struct("ActionId")
            .field("type_name", &strip_type_name(type_name))
            .field("specifier", &specifier)
            .finish()
    }
}

impl ActionId {
    pub fn of<T>() -> Self
    where
        T: 'static,
    {
        Self {
            type_id: TypeId::of::<T>(),
            specifier: None,
            type_name: std::any::type_name::<T>(),
        }
    }

    pub fn of_with<T, S>(spec: S) -> Self
    where
        T: 'static,
        S: Into<u64>,
    {
        Self {
            type_id: TypeId::of::<T>(),
            specifier: Some(spec.into()),
            type_name: std::any::type_name::<T>(),
        }
    }

    pub fn of_model<I>(id: I) -> Self
    where
        I: ModelInstanceId,
    {
        Self {
            type_id: TypeId::of::<<I::Model as Model>::Action>(),
            specifier: Some(id.into_raw()),
            type_name: std::any::type_name::<<I::Model as Model>::Action>(),
        }
    }
}

pub struct Runner {
    models: BTreeMap<ActionId, AnyModel>,
    state: State,
}

impl Runner {
    pub fn with_state(state: State) -> Self {
        Self { models: BTreeMap::default(), state }
    }

    pub fn add_model<M>(&mut self, model: Box<M>)
    where
        M: Model,
    {
        self.models
            .insert(ActionId::of::<M::Action>(), model.into_vtable());
    }

    #[cfg(test)]
    pub(crate) fn test_has_model<M: Model>(&self) -> bool {
        self.models.contains_key(&ActionId::of::<M::Action>())
    }

    #[cfg(test)]
    pub(crate) fn test_has_instance<I: ModelInstanceId>(&self, id: I) -> bool {
        self.models.contains_key(&ActionId::of_model::<I>(id))
    }

    pub fn run(&mut self, mut dispatcher: Dispatcher) -> ExitOutcome {
        let mut ingress_stopped = false;
        let mut devices_released = false;
        let mut session_released = false;
        let mut ring_drained = false;
        loop {
            while let Some(action) = dispatcher.queue.pop_front() {
                self.process_action(action, &mut dispatcher)
            }
            if dispatcher.shutdown_requested() {
                if !ingress_stopped {
                    // Stop listeners before disconnecting clients. Output and
                    // device teardown comes after the clients are gone.
                    ingress_stopped = true;
                    self.stop_loaded_singleton::<crate::session_store::model::SessionStoreModel>(
                        &mut dispatcher,
                    );
                    self.stop_loaded_singleton::<crate::xwayland::Xwayland>(&mut dispatcher);
                    self.stop_loaded_singleton::<crate::clients::ClientManager>(&mut dispatcher);
                    self.stop_loaded_singleton::<crate::process::ProcessManager>(&mut dispatcher);
                    self.stop_loaded_singleton::<crate::config::ConfigWatcher>(&mut dispatcher);
                    self.stop_loaded_singleton::<crate::drm::VisualAnimationPump>(&mut dispatcher);
                    self.stop_loaded_singleton::<crate::scheduler::IdleScheduler>(&mut dispatcher);
                    self.stop_loaded_singleton::<crate::commit_gate::CommitGateModel>(
                        &mut dispatcher,
                    );
                    self.stop_loaded_singleton::<crate::content_type_timer::ContentTypeTimer>(
                        &mut dispatcher,
                    );
                    self.maybe_remove_models(&mut dispatcher);
                    continue;
                }
                if !devices_released {
                    // Keep these models loaded: their follow-up actions release
                    // devices before the backends and session fds are dropped.
                    devices_released = true;
                    self.dispatch_loaded::<crate::udev::Udev>(
                        &mut dispatcher,
                        crate::udev::UdevAction::Stop,
                    );
                    self.dispatch_loaded::<crate::libinput::Libinput>(
                        &mut dispatcher,
                        crate::libinput::LibinputAction::Stop,
                    );
                    continue;
                }
                if !session_released {
                    session_released = true;
                    self.dispatch_loaded::<crate::dbus::Dbus>(
                        &mut dispatcher,
                        crate::dbus::DbusAction::ReleaseControl,
                    );
                    continue;
                }
                if !ring_drained {
                    // Cancel outstanding io_uring work and consume the
                    // completions before returning. Drop then unmaps the rings
                    // and closes the descriptor.
                    ring_drained = true;
                    self.dispatch_loaded::<crate::io_uring::model::IoUringState>(
                        &mut dispatcher,
                        crate::io_uring::model::IoUringAction::Drain,
                    );
                    continue;
                }
                return dispatcher.take_exit().expect("shutdown was requested");
            }
            dispatcher.dispatch(IoUringAction::WaitForCompletion);
        }
    }

    fn dispatch_loaded<M>(&self, dispatcher: &mut Dispatcher, action: M::Action)
    where
        M: Model,
    {
        if self.models.contains_key(&ActionId::of::<M::Action>()) {
            dispatcher.dispatch(action);
        }
    }

    fn stop_loaded_singleton<M>(&mut self, dispatcher: &mut Dispatcher)
    where
        M: Model,
    {
        let id = ActionId::of::<M::Action>();
        if self.models.contains_key(&id) {
            dispatcher.stop_singleton::<M>();
        }
    }

    fn process_action(&mut self, action: AnyAction, dispatcher: &mut Dispatcher) {
        assert_ne!(action.id, ActionId::of::<AnyAction>());

        let Some(AnyModel { model, vtable }) = self.models.get_mut(action.action_id()) else {
            log::warn!("dropping action for removed model {}", action.type_name);
            return;
        };
        let model_id = action.id;
        match (vtable.try_process)(model, &mut self.state, action, dispatcher) {
            Ok(()) => {}
            Err(ModelFailure::StopModel) => {
                log::info!(
                    "stopping model {} after a recoverable failure",
                    strip_type_name(model_id.type_name)
                );
                dispatcher.pending_remove.push_back(model_id);
            }
            Err(ModelFailure::Shutdown(reason)) => dispatcher.request_shutdown(reason),
        }
        self.post_process(dispatcher);
    }

    fn post_process(&mut self, dispatcher: &mut Dispatcher) {
        self.maybe_add_models(dispatcher);
        self.maybe_remove_models(dispatcher);
        self.state.drain_pending_buffer_releases(dispatcher);
        self.state.drain_pending_texture_invalidations();
    }

    fn maybe_add_models(&mut self, dispatcher: &mut Dispatcher) {
        // Add new models
        while let Some((action_id, model)) = dispatcher.pending_add.pop_front() {
            self.models.insert(action_id, model);
        }
    }

    fn maybe_remove_models(&mut self, dispatcher: &mut Dispatcher) {
        // Stop models
        if dispatcher.pending_remove.is_empty() {
            return;
        }
        // We use an index here because `try_stop` might add new ids to `dispatcher.pending_remove`
        let mut index = 0;
        while let Some(id) = dispatcher.pending_remove.get(index) {
            if let Some(AnyModel { model, vtable }) = self.models.get_mut(id) {
                match (vtable.try_stop)(model, &mut self.state, dispatcher) {
                    Ok(()) | Err(ModelFailure::StopModel) => {}
                    Err(ModelFailure::Shutdown(reason)) => dispatcher.request_shutdown(reason),
                }
            } else {
                log::warn!(
                    "dropping stop action for removed model {}",
                    strip_type_name(id.type_name)
                );
            }
            index += 1;
        }
        // Remove them in reverse order
        while let Some(id) = dispatcher.pending_remove.pop_back() {
            self.models.remove(&id);
        }
    }
}

pub struct AnyAction {
    id: ActionId,
    ptr: Box<dyn Any>,
    /// For printing/debug purpose only
    type_name: &'static str,
}

impl AnyAction {
    fn action_id(&self) -> &ActionId {
        &self.id
    }

    pub fn empty() -> Self {
        Self {
            id: ActionId::of::<()>(),
            ptr: Box::new(()),
            type_name: std::any::type_name::<()>(),
        }
    }

    pub fn from<T: 'static>(v: T) -> Self {
        // Panic when calling `AnyAction::from(AnyAction { .. })`
        assert_ne!(TypeId::of::<T>(), TypeId::of::<AnyAction>());
        Self {
            id: ActionId::of::<T>(),
            ptr: Box::new(v),
            type_name: std::any::type_name::<T>(),
        }
    }

    pub fn from_id<I>(id: I, v: <I::Model as Model>::Action) -> Self
    where
        I: ModelInstanceId,
    {
        // Panic when calling `AnyAction::from(AnyAction { .. })`
        assert_ne!(TypeId::of::<<I::Model as Model>::Action>(), TypeId::of::<AnyAction>());
        Self {
            id: ActionId::of_model(id),
            ptr: Box::new(v),
            type_name: std::any::type_name::<<I::Model as Model>::Action>(),
        }
    }
}

pub struct AnyModel {
    model: Box<dyn Any>,
    vtable: ModelVTable,
}

struct ModelVTable {
    try_process: fn(
        model: &mut Box<dyn Any>,
        state: &mut State,
        action: AnyAction,
        dispatcher: &mut Dispatcher,
    ) -> Result<()>,
    try_stop:
        fn(model: &mut Box<dyn Any>, state: &mut State, dispatcher: &mut Dispatcher) -> Result<()>,
}

pub trait PrivateModel
where
    Self: Sized + 'static,
{
    fn into_vtable(self: Box<Self>) -> AnyModel;
    fn try_process(
        model: &mut Box<dyn Any>,
        state: &mut State,
        action: AnyAction,
        dispatcher: &mut Dispatcher,
    ) -> Result<()>;
    fn try_stop(
        model: &mut Box<dyn Any>,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) -> Result<()>;
}

impl<T> PrivateModel for T
where
    T: Model,
{
    fn into_vtable(self: Box<Self>) -> AnyModel {
        let model = self;
        let vtable = ModelVTable { try_process: Self::try_process, try_stop: Self::try_stop };
        AnyModel { model, vtable }
    }

    fn try_process(
        model: &mut Box<dyn Any>,
        state: &mut State,
        action: AnyAction,
        dispatcher: &mut Dispatcher,
    ) -> Result<()> {
        let Some(model) = model.downcast_mut::<Self>() else {
            eprintln!("model not found");
            return Ok(());
        };
        let Ok(action) = action.ptr.downcast::<T::Action>() else {
            eprintln!("action not found2");
            return Ok(());
        };
        model.process(state, *action, dispatcher)?;
        Ok(())
    }

    fn try_stop(
        model: &mut Box<dyn Any>,
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) -> Result<()> {
        let Some(model) = model.downcast_mut::<Self>() else {
            panic!("model not found");
        };
        let Some(action) = Self::STOP else {
            panic!("Model::STOP is not defined for {}", std::any::type_name::<T>());
        };
        model.process(state, action, dispatcher)?;
        Ok(())
    }
}

pub trait Model
where
    Self: Sized + 'static,
{
    type Action: Sized + 'static;
    const START: Option<Self::Action> = None;
    const STOP: Option<Self::Action> = None;

    fn process(
        &mut self,
        state: &mut State,
        action: Self::Action,
        dispatcher: &mut Dispatcher,
    ) -> Result<()>;
}

mod backend {
    use super::*;

    enum BackendAction {
        NewDrmDevice,
        NewConnector,
        NewInputDevice,
        DevicesEnumerated,
    }

    struct Backend;
    struct BackendState;

    impl Model for BackendState {
        // type State = BackendState;
        type Action = BackendAction;

        fn process(
            &mut self,
            _state: &mut State,
            action: Self::Action,
            _dispatcher: &mut Dispatcher,
        ) -> Result<()> {
            match action {
                Self::Action::NewDrmDevice => todo!(),
                Self::Action::NewConnector => todo!(),
                Self::Action::NewInputDevice => todo!(),
                Self::Action::DevicesEnumerated => todo!(),
            }
        }
    }
}

mod frontend {
    use super::*;

    enum FrontendAction {
        Push,
        Click,
    }

    // struct Frontend;
    struct FrontendState;

    impl Model for FrontendState {
        // type State = FrontendState;
        type Action = FrontendAction;

        fn process(
            &mut self,
            _state: &mut State,
            action: Self::Action,
            _dispatcher: &mut Dispatcher,
        ) -> Result<()> {
            match action {
                Self::Action::Push => todo!(),
                Self::Action::Click => todo!(),
            }
        }
    }
}

#[cfg(test)]
mod shutdown_tests {
    use std::{cell::RefCell, rc::Rc};

    use crate::test_support::state_for_tests;

    use super::*;

    struct Probe {
        steps: Rc<RefCell<Vec<&'static str>>>,
    }

    enum ProbeAction {
        QuitThenFatal,
        Fatal,
        StopAndQuit,
        First,
        Second,
        Stop,
    }

    impl Model for Probe {
        type Action = ProbeAction;
        const STOP: Option<Self::Action> = Some(ProbeAction::Stop);

        fn process(
            &mut self,
            _state: &mut State,
            action: Self::Action,
            dispatcher: &mut Dispatcher,
        ) -> Result<()> {
            match action {
                ProbeAction::QuitThenFatal => {
                    dispatcher.request_shutdown(ShutdownReason::Quit);
                    dispatcher.request_shutdown(ShutdownReason::Fatal {
                        source: "probe",
                        message: "later".into(),
                    });
                }
                ProbeAction::Fatal => {
                    return Err(ModelFailure::Shutdown(ShutdownReason::Fatal {
                        source: "probe",
                        message: "boom".into(),
                    }));
                }
                ProbeAction::StopAndQuit => {
                    self.steps.borrow_mut().push("stopping");
                    dispatcher.request_shutdown(ShutdownReason::Quit);
                    return Err(ModelFailure::StopModel);
                }
                ProbeAction::First => {
                    self.steps.borrow_mut().push("first");
                    dispatcher.dispatch(ProbeAction::Second);
                    dispatcher.request_shutdown(ShutdownReason::Quit);
                }
                ProbeAction::Second => self.steps.borrow_mut().push("second"),
                ProbeAction::Stop => {}
            }
            Ok(())
        }
    }

    fn run_probe(action: ProbeAction) -> (ExitOutcome, Rc<RefCell<Vec<&'static str>>>, bool) {
        let steps = Rc::new(RefCell::new(Vec::new()));
        let mut runner = Runner::with_state(state_for_tests());
        runner.add_model(Box::new(Probe { steps: steps.clone() }));
        let mut dispatcher = Dispatcher::default();
        dispatcher.dispatch(action);
        let outcome = runner.run(dispatcher);
        let still_loaded = runner.models.contains_key(&ActionId::of::<ProbeAction>());
        (outcome, steps, still_loaded)
    }

    #[test]
    fn first_shutdown_reason_wins() {
        let (outcome, _, _) = run_probe(ProbeAction::QuitThenFatal);
        assert_eq!(outcome.code, 0);
        assert_eq!(outcome.reason, ShutdownReason::Quit);
        assert_eq!(outcome.phase, ShutdownPhase::Finished);
        assert_eq!(outcome.diagnostics, vec!["probe: later".to_string()]);
    }

    #[test]
    fn fatal_model_failure_exits_nonzero() {
        let (outcome, _, _) = run_probe(ProbeAction::Fatal);
        assert_eq!(outcome.code, 1);
        assert_eq!(
            outcome.reason,
            ShutdownReason::Fatal { source: "probe", message: "boom".into() }
        );
    }

    #[test]
    fn stop_model_removes_it_and_quit_still_returns() {
        let (outcome, steps, still_loaded) = run_probe(ProbeAction::StopAndQuit);
        assert_eq!(outcome.code, 0);
        assert_eq!(steps.borrow().as_slice(), ["stopping"]);
        assert!(!still_loaded);
    }

    #[test]
    fn shutdown_drains_queued_actions_without_waiting() {
        let (outcome, steps, _) = run_probe(ProbeAction::First);
        assert_eq!(outcome.code, 0);
        assert_eq!(steps.borrow().as_slice(), ["first", "second"]);
    }

    #[test]
    fn shutdown_drains_a_blocked_ring_before_returning() {
        use std::{
            cell::Cell,
            os::fd::{AsRawFd, FromRawFd, OwnedFd},
        };

        use crate::io_uring::model::{IoUringAction, IoUringState};

        let Ok(ring) = IoUringState::try_new() else {
            return;
        };
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let _write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let hit = Rc::new(Cell::new(false));
        let hit2 = hit.clone();

        let mut runner = Runner::with_state(state_for_tests());
        runner.add_model(Box::new(ring));
        runner.add_model(Box::new(Probe { steps: Rc::new(RefCell::new(Vec::new())) }));
        let mut dispatcher = Dispatcher::default();
        dispatcher.dispatch(IoUringAction::Poll {
            id: None,
            fd: read.as_raw_fd(),
            dispatch_to: Redispatcher::to_any(move |_| {
                hit2.set(true);
                AnyAction::from(IoUringAction::Completion)
            }),
        });
        dispatcher.dispatch(ProbeAction::QuitThenFatal);
        let outcome = runner.run(dispatcher);
        assert_eq!(outcome.code, 0);
        assert!(!hit.get());
    }

    #[test]
    fn session_faults_isolate_a_device_or_shut_the_session_down() {
        use super::{SessionFault, SessionOutcome};

        for fault in [
            SessionFault::MalformedSignal,
            SessionFault::PauseAckWrite,
            SessionFault::MissingResumeFd,
            SessionFault::UnusableResumeFd,
            SessionFault::InputRestore,
            SessionFault::KmsRefresh,
            SessionFault::Modeset,
        ] {
            assert_eq!(fault.outcome(), SessionOutcome::Isolate);
        }
        assert_eq!(SessionFault::SessionGone.outcome(), SessionOutcome::Shutdown);
        assert_eq!(SessionFault::BusClosed.outcome(), SessionOutcome::Shutdown);
        assert_eq!(SessionFault::NoUsableOutput.outcome(), SessionOutcome::Shutdown);
        assert_eq!(
            session_shutdown(SessionFault::NoUsableOutput, "no usable output"),
            ShutdownReason::Fatal { source: "drm", message: "no usable output".into() }
        );
        assert_eq!(
            session_shutdown(SessionFault::BusClosed, "system bus closed").to_string(),
            "dbus: system bus closed"
        );
    }

    #[test]
    fn test_take_queued_actions_leaves_the_other_actions_queued() {
        let mut dispatcher = Dispatcher::default();
        dispatcher.dispatch(1u32);
        dispatcher.dispatch("kept".to_string());
        dispatcher.dispatch(2u32);
        assert_eq!(dispatcher.test_take_queued_actions::<u32>(), vec![1, 2]);
        assert_eq!(dispatcher.test_take_queued_actions::<String>(), vec!["kept".to_string()]);
        assert!(dispatcher.test_take_queued_actions::<u32>().is_empty());
    }
}
