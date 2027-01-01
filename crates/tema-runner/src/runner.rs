use std::{
    any::{Any, TypeId},
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::Rc,
};

use crate::io_uring::model::{IoUringAction, IoUringState};

pub fn strip_type_name(s: &str) -> &str {
    let index = s.rfind("::").map(|i| i + 2).unwrap_or(0);
    s.get(index..).unwrap()
}

/// How one model action ended.
///
/// `Ok(())` continues the session. These variants are the only recoverable
/// exits from [`Model::process`].
///
/// Panics and aborts that remain are ownership or post-validation invariants,
/// not device or protocol failures. A dispatcher aimed at the wrong model type,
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

/// Why the runner is leaving the run loop.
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

#[cfg(any(test, feature = "test-support"))]
pub struct SentEvent {
    pub buffer: Box<[u8]>,
    pub fd_count: usize,
}

/// Iterative shutdown driver invoked by [`Runner::run`] each time the action
/// queue empties after shutdown has been requested.
///
/// Each [`step`](Self::step) consumes the current stage and returns
/// `Some(next_stage)` to drain any follow-up actions before advancing, or `None`
/// once shutdown is complete.
pub trait ShutdownDriver<S: RunnerState>: Sized + Default {
    fn step(self, runner: &mut Runner<S>, dispatcher: &mut Dispatcher<S>) -> Option<Self>;
}

/// Default single-stage shutdown driver that drains `IoUringState` and exits.
#[derive(Default)]
pub struct DefaultShutdown;

impl<S: RunnerState> ShutdownDriver<S> for DefaultShutdown {
    fn step(self, runner: &mut Runner<S>, dispatcher: &mut Dispatcher<S>) -> Option<Self> {
        runner.dispatch_loaded::<IoUringState<S>>(dispatcher, IoUringAction::Drain);
        None
    }
}

pub trait RunnerState: Sized + 'static {
    const PHASE_COUNT: usize = 1;
    type Shutdown: ShutdownDriver<Self>;

    fn post_process(&mut self, _dispatcher: &mut Dispatcher<Self>) {}
}

/// Scheduling metadata implemented by every [`Model::Action`].
pub trait ModelAction: Sized + 'static {
    /// Priority queue index in `0..S::PHASE_COUNT` (0 = highest priority).
    fn phase(&self) -> usize {
        0
    }

    /// When `true`, at most one queued action with the same `(ActionId, variant)`
    /// is kept in [`Self::phase`]; later duplicates are dropped until popped.
    fn coalesce(&self) -> bool {
        false
    }
}

#[derive(Default)]
struct DiscriminantHasher(u64);

impl DiscriminantHasher {
    #[inline]
    fn mix(&mut self, value: u64) {
        // Odd multiplier: bijective on a single write and safe across multiple writes.
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x517cc1b727220a95);
    }
}

impl std::hash::Hasher for DiscriminantHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.mix(u64::from(b));
        }
    }

    fn write_u8(&mut self, i: u8) {
        self.mix(u64::from(i));
    }
    fn write_u16(&mut self, i: u16) {
        self.mix(u64::from(i));
    }
    fn write_u32(&mut self, i: u32) {
        self.mix(u64::from(i));
    }
    fn write_u64(&mut self, i: u64) {
        self.mix(i);
    }
    fn write_usize(&mut self, i: usize) {
        self.mix(i as u64);
    }
    fn write_i8(&mut self, i: i8) {
        self.mix(i as u64);
    }
    fn write_i16(&mut self, i: i16) {
        self.mix(i as u64);
    }
    fn write_i32(&mut self, i: i32) {
        self.mix(i as u64);
    }
    fn write_i64(&mut self, i: i64) {
        self.mix(i as u64);
    }
    fn write_isize(&mut self, i: isize) {
        self.mix(i as u64);
    }
}

fn discriminant_tag<A>(v: &A) -> u64 {
    use std::hash::Hash;
    let mut hasher = DiscriminantHasher::default();
    std::mem::discriminant(v).hash(&mut hasher);
    std::hash::Hasher::finish(&hasher)
}

pub struct Dispatcher<S: RunnerState> {
    /// Actions to dispatch, one FIFO queue per priority phase.
    queues: Box<[VecDeque<AnyAction>]>,
    /// Coalesced `(ActionId, discriminant_tag)` pairs currently queued.
    coalesced: BTreeSet<(ActionId, u64)>,
    /// Models to add
    pending_add: VecDeque<(ActionId, AnyModel<S>)>,
    /// Models to remove
    pending_remove: VecDeque<ActionId>,
    shutdown: Option<ShutdownState>,
    #[cfg(any(test, feature = "test-support"))]
    sent_events: Vec<SentEvent>,
}

const INITIAL_PHASE_QUEUE_CAP: usize = 16;

impl<S: RunnerState> Default for Dispatcher<S> {
    fn default() -> Self {
        assert!(S::PHASE_COUNT >= 1, "RunnerState::PHASE_COUNT must be at least 1");
        let queues = (0..S::PHASE_COUNT)
            .map(|_| VecDeque::with_capacity(INITIAL_PHASE_QUEUE_CAP))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            queues,
            coalesced: BTreeSet::new(),
            pending_add: VecDeque::new(),
            pending_remove: VecDeque::new(),
            shutdown: None,
            #[cfg(any(test, feature = "test-support"))]
            sent_events: Vec::new(),
        }
    }
}

impl<S: RunnerState> Dispatcher<S> {
    fn push_action(&mut self, action: AnyAction) {
        assert!(
            action.phase < self.queues.len(),
            "action phase {} out of bounds for PHASE_COUNT {}",
            action.phase,
            self.queues.len(),
        );
        if let Some(tag) = action.coalesce_tag {
            if !self.coalesced.insert((action.id, tag)) {
                return;
            }
        }
        self.queues[action.phase].push_back(action);
    }

    fn pop_next(&mut self) -> Option<AnyAction> {
        for queue in self.queues.iter_mut() {
            if let Some(action) = queue.pop_front() {
                if let Some(tag) = action.coalesce_tag {
                    self.coalesced.remove(&(action.id, tag));
                }
                return Some(action);
            }
        }
        None
    }

    pub fn dispatch<A: ModelAction>(&mut self, action: A) {
        self.push_action(AnyAction::from_action(action));
    }

    pub fn dispatch_to<I>(&mut self, id: I, action: <I::Model as Model>::Action)
    where
        I: ModelInstanceId,
    {
        self.push_action(AnyAction::from_id(id, action));
    }

    pub fn redispatch_to<R: 'static>(&mut self, redispatcher: Redispatcher<R>, action: R) {
        if let Some(action) = redispatcher.make(action) {
            self.push_action(action);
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
        I::Model: Model<State = S>,
    {
        let action_id = ActionId::of_model::<I>(id);
        self.pending_add
            .push_back((action_id, Box::new(model).into_vtable()));
    }

    pub fn start_model<I>(&mut self, id: I, model: I::Model)
    where
        I: ModelInstanceId,
        I::Model: Model<State = S>,
    {
        self.add_model(id, model);
        self.dispatch_to(id, <I::Model as Model>::START.unwrap());
    }

    pub fn start_model2<M>(&mut self, model: M)
    where
        M: Model<State = S>,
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
        M: Model<State = S>,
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

#[cfg(any(test, feature = "test-support"))]
impl<S: RunnerState> Dispatcher<S> {
    pub fn test_has_queued_action<T: 'static>(&self, predicate: impl Fn(&T) -> bool) -> bool {
        self.queues
            .iter()
            .flat_map(|q| q.iter())
            .filter_map(|action| action.ptr.downcast_ref::<T>())
            .any(predicate)
    }

    pub fn test_for_each_queued_action<T: 'static>(&self, mut visit: impl FnMut(&T)) {
        for action in self.queues.iter().flat_map(|q| q.iter()) {
            if let Some(action) = action.ptr.downcast_ref::<T>() {
                visit(action);
            }
        }
    }

    pub fn test_matching_actions_for<T: 'static, I: ModelInstanceId>(
        &self,
        id: I,
        mut visit: impl FnMut(&T),
    ) {
        let id = Some(id.into_raw());
        for action in self
            .queues
            .iter()
            .flat_map(|q| q.iter())
            .filter(|action| action.id.specifier == id)
        {
            if let Some(action) = action.ptr.downcast_ref::<T>() {
                visit(action);
            }
        }
    }

    pub fn test_take_actions_for<T: 'static, I: ModelInstanceId>(&mut self, id: I) -> Vec<T> {
        let specifier = Some(id.into_raw());
        let mut taken = Vec::new();
        for queue in self.queues.iter_mut() {
            let mut kept = VecDeque::with_capacity(queue.len());
            while let Some(action) = queue.pop_front() {
                if action.id.specifier == specifier {
                    match action.ptr.downcast::<T>() {
                        Ok(value) => {
                            if let Some(tag) = action.coalesce_tag {
                                self.coalesced.remove(&(action.id, tag));
                            }
                            taken.push(*value);
                            continue;
                        }
                        Err(ptr) => {
                            kept.push_back(AnyAction {
                                id: action.id,
                                ptr,
                                phase: action.phase,
                                coalesce_tag: action.coalesce_tag,
                                type_name: action.type_name,
                            });
                            continue;
                        }
                    }
                }
                kept.push_back(action);
            }
            *queue = kept;
        }
        taken
    }

    pub fn test_has_queued_action_for<T: 'static, I: ModelInstanceId>(
        &self,
        id: I,
        predicate: impl Fn(&T) -> bool,
    ) -> bool {
        let id = Some(id.into_raw());
        self.queues
            .iter()
            .flat_map(|q| q.iter())
            .filter(|action| action.id.specifier == id)
            .filter_map(|action| action.ptr.downcast_ref::<T>())
            .any(predicate)
    }

    pub fn test_stop_queued<I: ModelInstanceId>(&self, id: I) -> bool {
        let id = ActionId::of_model::<I>(id);
        self.pending_remove.iter().any(|queued| *queued == id)
    }

    pub fn test_count_queued_action<T: 'static>(&self, predicate: impl Fn(&T) -> bool) -> usize {
        self.queues
            .iter()
            .flat_map(|q| q.iter())
            .filter_map(|action| action.ptr.downcast_ref::<T>())
            .filter(|action| predicate(action))
            .count()
    }

    /// Queue indexes of every `T` that matches, in the order the runner would run them.
    pub fn test_queued_positions<T: 'static>(&self, predicate: impl Fn(&T) -> bool) -> Vec<usize> {
        self.queues
            .iter()
            .flat_map(|q| q.iter())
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

    pub fn test_queued_phase<T: 'static>(&self, predicate: impl Fn(&T) -> bool) -> Option<usize> {
        self.queues
            .iter()
            .flat_map(|q| q.iter())
            .find_map(|action| {
                action
                    .ptr
                    .downcast_ref::<T>()
                    .filter(|inner| predicate(inner))
                    .map(|_| action.phase)
            })
    }

    /// Removes every queued `T` and returns those values. Other actions stay queued.
    pub fn test_take_queued_actions<T: 'static>(&mut self) -> Vec<T> {
        let mut taken = Vec::new();
        for queue in self.queues.iter_mut() {
            let mut kept = VecDeque::with_capacity(queue.len());
            for action in queue.drain(..) {
                match action.ptr.downcast::<T>() {
                    Ok(value) => {
                        if let Some(tag) = action.coalesce_tag {
                            self.coalesced.remove(&(action.id, tag));
                        }
                        taken.push(*value);
                    }
                    Err(ptr) => kept.push_back(AnyAction {
                        id: action.id,
                        ptr,
                        phase: action.phase,
                        coalesce_tag: action.coalesce_tag,
                        type_name: action.type_name,
                    }),
                }
            }
            *queue = kept;
        }
        taken
    }

    pub fn test_record_sent_event(&mut self, event: SentEvent) {
        self.sent_events.push(event);
    }

    pub fn test_for_each_sent_event(&self, mut visit: impl FnMut(&SentEvent)) {
        for event in &self.sent_events {
            visit(event);
        }
    }

    pub fn test_has_sent_event(&self, predicate: impl Fn(&SentEvent) -> bool) -> bool {
        self.sent_events.iter().any(predicate)
    }

    pub fn test_count_sent_events(&self, predicate: impl Fn(&SentEvent) -> bool) -> usize {
        self.sent_events
            .iter()
            .filter(|event| predicate(event))
            .count()
    }

    pub fn test_clear_sent_events(&mut self) {
        self.sent_events.clear();
    }

    pub fn test_pop_next_downcast<T: 'static>(&mut self) -> Option<T> {
        self.pop_next()
            .and_then(|action| action.ptr.downcast::<T>().ok().map(|b| *b))
    }

    pub fn test_is_empty(&self) -> bool {
        self.queues.iter().all(VecDeque::is_empty)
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
        let ptr = Rc::new(move |result| AnyAction::from_action(callback(result)));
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

pub struct Runner<S: RunnerState> {
    models: BTreeMap<ActionId, AnyModel<S>>,
    state: S,
}

impl<S: RunnerState> Runner<S> {
    pub fn with_state(state: S) -> Self {
        Self { models: BTreeMap::default(), state }
    }

    pub fn add_model<M>(&mut self, model: Box<M>)
    where
        M: Model<State = S>,
    {
        self.models
            .insert(ActionId::of::<M::Action>(), model.into_vtable());
    }

    pub fn add_instance<I>(&mut self, id: I, model: I::Model)
    where
        I: ModelInstanceId,
        I::Model: Model<State = S>,
    {
        self.models
            .insert(ActionId::of_model::<I>(id), Box::new(model).into_vtable());
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_has_model<M: Model<State = S>>(&self) -> bool {
        self.models.contains_key(&ActionId::of::<M::Action>())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_has_instance<I: ModelInstanceId>(&self, id: I) -> bool {
        self.models.contains_key(&ActionId::of_model::<I>(id))
    }

    pub fn run(&mut self, mut dispatcher: Dispatcher<S>) -> ExitOutcome {
        self.maybe_add_models(&mut dispatcher);
        let mut shutdown = Some(S::Shutdown::default());
        loop {
            while let Some(action) = dispatcher.pop_next() {
                self.process_action(action, &mut dispatcher);
            }
            if dispatcher.shutdown_requested() {
                if let Some(stage) = shutdown.take() {
                    shutdown = stage.step(self, &mut dispatcher);
                    continue;
                }
                return dispatcher.take_exit().expect("shutdown was requested");
            }
            dispatcher.dispatch(IoUringAction::WaitForCompletion);
        }
    }

    pub fn dispatch_loaded<M>(&self, dispatcher: &mut Dispatcher<S>, action: M::Action)
    where
        M: Model<State = S>,
    {
        if self.models.contains_key(&ActionId::of::<M::Action>()) {
            dispatcher.dispatch(action);
        }
    }

    pub fn stop_loaded_singleton<M>(&mut self, dispatcher: &mut Dispatcher<S>)
    where
        M: Model<State = S>,
    {
        let id = ActionId::of::<M::Action>();
        if self.models.contains_key(&id) {
            dispatcher.stop_singleton::<M>();
        }
    }

    fn process_action(&mut self, action: AnyAction, dispatcher: &mut Dispatcher<S>) {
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

    fn post_process(&mut self, dispatcher: &mut Dispatcher<S>) {
        self.maybe_add_models(dispatcher);
        self.maybe_remove_models(dispatcher);
        self.state.post_process(dispatcher);
    }

    fn maybe_add_models(&mut self, dispatcher: &mut Dispatcher<S>) {
        // Add new models
        while let Some((action_id, model)) = dispatcher.pending_add.pop_front() {
            self.models.insert(action_id, model);
        }
    }

    pub fn maybe_remove_models(&mut self, dispatcher: &mut Dispatcher<S>) {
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
    phase: usize,
    coalesce_tag: Option<u64>,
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
            phase: 0,
            coalesce_tag: None,
            type_name: std::any::type_name::<()>(),
        }
    }

    pub fn from<T: 'static>(v: T) -> Self {
        // Panic when calling `AnyAction::from(AnyAction { .. })`
        assert_ne!(TypeId::of::<T>(), TypeId::of::<AnyAction>());
        Self {
            id: ActionId::of::<T>(),
            ptr: Box::new(v),
            phase: 0,
            coalesce_tag: None,
            type_name: std::any::type_name::<T>(),
        }
    }

    pub fn from_action<A: ModelAction>(v: A) -> Self {
        // Panic when calling `AnyAction::from_action(AnyAction { .. })`
        assert_ne!(TypeId::of::<A>(), TypeId::of::<AnyAction>());
        let phase = v.phase();
        let coalesce_tag = v.coalesce().then(|| discriminant_tag(&v));
        Self {
            id: ActionId::of::<A>(),
            ptr: Box::new(v),
            phase,
            coalesce_tag,
            type_name: std::any::type_name::<A>(),
        }
    }

    pub fn from_id<I>(id: I, v: <I::Model as Model>::Action) -> Self
    where
        I: ModelInstanceId,
    {
        // Panic when calling `AnyAction::from_id(..., AnyAction { .. })`
        assert_ne!(TypeId::of::<<I::Model as Model>::Action>(), TypeId::of::<AnyAction>());
        let phase = v.phase();
        let coalesce_tag = v.coalesce().then(|| discriminant_tag(&v));
        Self {
            id: ActionId::of_model(id),
            ptr: Box::new(v),
            phase,
            coalesce_tag,
            type_name: std::any::type_name::<<I::Model as Model>::Action>(),
        }
    }
}

struct AnyModel<S: RunnerState> {
    model: Box<dyn Any>,
    vtable: ModelVTable<S>,
}

struct ModelVTable<S: RunnerState> {
    try_process: fn(
        model: &mut Box<dyn Any>,
        state: &mut S,
        action: AnyAction,
        dispatcher: &mut Dispatcher<S>,
    ) -> Result<(), ModelFailure>,
    try_stop: fn(
        model: &mut Box<dyn Any>,
        state: &mut S,
        dispatcher: &mut Dispatcher<S>,
    ) -> Result<(), ModelFailure>,
}

trait PrivateModel<S: RunnerState>
where
    Self: Sized + 'static,
{
    fn into_vtable(self: Box<Self>) -> AnyModel<S>;
    fn try_process(
        model: &mut Box<dyn Any>,
        state: &mut S,
        action: AnyAction,
        dispatcher: &mut Dispatcher<S>,
    ) -> Result<(), ModelFailure>;
    fn try_stop(
        model: &mut Box<dyn Any>,
        state: &mut S,
        dispatcher: &mut Dispatcher<S>,
    ) -> Result<(), ModelFailure>;
}

impl<T, S> PrivateModel<S> for T
where
    S: RunnerState,
    T: Model<State = S>,
{
    fn into_vtable(self: Box<Self>) -> AnyModel<S> {
        let model = self;
        let vtable = ModelVTable { try_process: Self::try_process, try_stop: Self::try_stop };
        AnyModel { model, vtable }
    }

    fn try_process(
        model: &mut Box<dyn Any>,
        state: &mut S,
        action: AnyAction,
        dispatcher: &mut Dispatcher<S>,
    ) -> Result<(), ModelFailure> {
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
        state: &mut S,
        dispatcher: &mut Dispatcher<S>,
    ) -> Result<(), ModelFailure> {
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
    type State: RunnerState;
    type Action: ModelAction;
    const START: Option<Self::Action> = None;
    const STOP: Option<Self::Action> = None;

    fn process(
        &mut self,
        state: &mut Self::State,
        action: Self::Action,
        dispatcher: &mut Dispatcher<Self::State>,
    ) -> Result<(), ModelFailure>;
}

#[cfg(test)]
mod shutdown_tests {
    use std::{cell::RefCell, rc::Rc};

    use super::*;

    struct DummyState;

    impl RunnerState for DummyState {
        type Shutdown = DefaultShutdown;
    }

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

    impl ModelAction for ProbeAction {}

    impl Model for Probe {
        type State = DummyState;
        type Action = ProbeAction;
        const STOP: Option<Self::Action> = Some(ProbeAction::Stop);

        fn process(
            &mut self,
            _state: &mut DummyState,
            action: Self::Action,
            dispatcher: &mut Dispatcher<DummyState>,
        ) -> Result<(), ModelFailure> {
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
        let mut runner = Runner::with_state(DummyState);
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

        let Ok(ring) = IoUringState::<DummyState>::try_new() else {
            return;
        };
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let _write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let hit = Rc::new(Cell::new(false));
        let hit2 = hit.clone();

        let mut runner = Runner::with_state(DummyState);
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
    fn test_take_queued_actions_leaves_the_other_actions_queued() {
        #[derive(Debug, PartialEq)]
        struct NumAction(u32);
        impl ModelAction for NumAction {}

        #[derive(Debug, PartialEq)]
        struct TextAction(&'static str);
        impl ModelAction for TextAction {}

        let mut dispatcher = Dispatcher::<DummyState>::default();
        dispatcher.dispatch(NumAction(1));
        dispatcher.dispatch(TextAction("kept"));
        dispatcher.dispatch(NumAction(2));
        assert_eq!(
            dispatcher.test_take_queued_actions::<NumAction>(),
            vec![NumAction(1), NumAction(2)]
        );
        assert_eq!(dispatcher.test_take_queued_actions::<TextAction>(), vec![TextAction("kept")]);
        assert!(dispatcher
            .test_take_queued_actions::<NumAction>()
            .is_empty());
    }

    #[test]
    fn start_model_before_run_delivers_start_to_instanced_model() {
        use std::cell::Cell;

        #[derive(Clone, Copy)]
        struct PreStartId(u64);

        impl ModelInstanceId for PreStartId {
            type Model = PreStartModel;

            fn into_raw(self) -> u64 {
                self.0
            }
        }

        enum PreStartAction {
            Start,
        }

        impl ModelAction for PreStartAction {}

        struct PreStartModel {
            started: Rc<Cell<bool>>,
        }

        impl Model for PreStartModel {
            type State = DummyState;
            type Action = PreStartAction;
            const START: Option<Self::Action> = Some(PreStartAction::Start);

            fn process(
                &mut self,
                _state: &mut DummyState,
                action: Self::Action,
                dispatcher: &mut Dispatcher<DummyState>,
            ) -> Result<(), ModelFailure> {
                match action {
                    PreStartAction::Start => {
                        self.started.set(true);
                        dispatcher.request_shutdown(ShutdownReason::Quit);
                    }
                }
                Ok(())
            }
        }

        let started = Rc::new(Cell::new(false));
        let mut runner = Runner::with_state(DummyState);
        let mut dispatcher = Dispatcher::default();
        dispatcher.start_model(PreStartId(1), PreStartModel { started: started.clone() });

        let outcome = runner.run(dispatcher);
        assert_eq!(outcome.code, 0);
        assert!(started.get());
    }

    #[test]
    fn add_instance_registers_instanced_model() {
        use std::cell::Cell;

        #[derive(Clone, Copy)]
        struct InstId(u64);

        impl ModelInstanceId for InstId {
            type Model = InstModel;

            fn into_raw(self) -> u64 {
                self.0
            }
        }

        enum InstAction {
            Ping,
        }

        impl ModelAction for InstAction {}

        struct InstModel {
            pinged: Rc<Cell<bool>>,
        }

        impl Model for InstModel {
            type State = DummyState;
            type Action = InstAction;

            fn process(
                &mut self,
                _state: &mut DummyState,
                action: Self::Action,
                dispatcher: &mut Dispatcher<DummyState>,
            ) -> Result<(), ModelFailure> {
                match action {
                    InstAction::Ping => {
                        self.pinged.set(true);
                        dispatcher.request_shutdown(ShutdownReason::Quit);
                    }
                }
                Ok(())
            }
        }

        let pinged = Rc::new(Cell::new(false));
        let id = InstId(42);
        let mut runner = Runner::with_state(DummyState);
        runner.add_instance(id, InstModel { pinged: pinged.clone() });
        assert!(runner.test_has_instance(id));

        let mut dispatcher = Dispatcher::default();
        dispatcher.dispatch_to(id, InstAction::Ping);
        let outcome = runner.run(dispatcher);
        assert_eq!(outcome.code, 0);
        assert!(pinged.get());
    }
}

#[cfg(test)]
mod phase_tests {
    use std::{cell::RefCell, rc::Rc};

    use super::*;

    struct MultiPhaseState;

    impl RunnerState for MultiPhaseState {
        const PHASE_COUNT: usize = 4;
        type Shutdown = DefaultShutdown;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum PhaseAction {
        Event(&'static str),
        Layout(&'static str),
        LayoutPreempt(&'static str),
        Flush(&'static str),
        Present(&'static str),
        PresentThenFlushAndQuit(&'static str),
        CoalescedA { phase: usize, seq: u32 },
        CoalescedB { phase: usize, seq: u32 },
    }

    impl ModelAction for PhaseAction {
        fn phase(&self) -> usize {
            match self {
                Self::Event(_) => 0,
                Self::Layout(_) | Self::LayoutPreempt(_) => 1,
                Self::Flush(_) => 2,
                Self::Present(_) | Self::PresentThenFlushAndQuit(_) => 3,
                Self::CoalescedA { phase, .. } | Self::CoalescedB { phase, .. } => *phase,
            }
        }

        fn coalesce(&self) -> bool {
            matches!(self, Self::CoalescedA { .. } | Self::CoalescedB { .. })
        }
    }

    struct PhaseModel {
        log: Rc<RefCell<Vec<&'static str>>>,
    }

    impl Model for PhaseModel {
        type State = MultiPhaseState;
        type Action = PhaseAction;

        fn process(
            &mut self,
            _state: &mut MultiPhaseState,
            action: Self::Action,
            dispatcher: &mut Dispatcher<MultiPhaseState>,
        ) -> Result<(), ModelFailure> {
            match action {
                PhaseAction::Event(label)
                | PhaseAction::Layout(label)
                | PhaseAction::Flush(label)
                | PhaseAction::Present(label) => {
                    self.log.borrow_mut().push(label);
                }
                PhaseAction::LayoutPreempt(label) => {
                    self.log.borrow_mut().push(label);
                    dispatcher.dispatch(PhaseAction::Event("preempt_event"));
                }
                PhaseAction::PresentThenFlushAndQuit(label) => {
                    self.log.borrow_mut().push(label);
                    dispatcher.dispatch(PhaseAction::Flush("present_flush"));
                    dispatcher.request_shutdown(ShutdownReason::Quit);
                }
                PhaseAction::CoalescedA { .. } | PhaseAction::CoalescedB { .. } => {}
            }
            Ok(())
        }
    }

    #[derive(Clone, Copy)]
    struct InstId(u64);

    impl ModelInstanceId for InstId {
        type Model = InstModel;

        fn into_raw(self) -> u64 {
            self.0
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum InstAction {
        Coalesced { phase: usize, label: &'static str },
        Uncoalesced { phase: usize, label: &'static str },
    }

    impl ModelAction for InstAction {
        fn phase(&self) -> usize {
            match self {
                Self::Coalesced { phase, .. } | Self::Uncoalesced { phase, .. } => *phase,
            }
        }

        fn coalesce(&self) -> bool {
            matches!(self, Self::Coalesced { .. })
        }
    }

    struct InstModel;

    impl Model for InstModel {
        type State = MultiPhaseState;
        type Action = InstAction;

        fn process(
            &mut self,
            _state: &mut MultiPhaseState,
            _action: Self::Action,
            _dispatcher: &mut Dispatcher<MultiPhaseState>,
        ) -> Result<(), ModelFailure> {
            Ok(())
        }
    }

    #[test]
    fn phases_drain_in_strict_priority_order() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut runner = Runner::with_state(MultiPhaseState);
        runner.add_model(Box::new(PhaseModel { log: log.clone() }));

        let mut dispatcher = Dispatcher::default();
        dispatcher.dispatch(PhaseAction::Present("present_1"));
        dispatcher.dispatch(PhaseAction::Flush("flush_1"));
        dispatcher.dispatch(PhaseAction::Layout("layout_1"));
        dispatcher.dispatch(PhaseAction::Event("event_1"));
        dispatcher.dispatch(PhaseAction::Present("present_2"));
        dispatcher.dispatch(PhaseAction::Flush("flush_2"));
        dispatcher.dispatch(PhaseAction::Layout("layout_2"));
        dispatcher.dispatch(PhaseAction::Event("event_2"));
        dispatcher.request_shutdown(ShutdownReason::Quit);

        let outcome = runner.run(dispatcher);
        assert_eq!(outcome.code, 0);
        assert_eq!(
            log.borrow().as_slice(),
            [
                "event_1",
                "event_2",
                "layout_1",
                "layout_2",
                "flush_1",
                "flush_2",
                "present_1",
                "present_2",
            ]
        );
    }

    #[test]
    fn reentrant_higher_priority_phase_preempts_lower_phases() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut runner = Runner::with_state(MultiPhaseState);
        runner.add_model(Box::new(PhaseModel { log: log.clone() }));

        let mut dispatcher = Dispatcher::default();
        dispatcher.dispatch(PhaseAction::Present("present"));
        dispatcher.dispatch(PhaseAction::Flush("flush"));
        dispatcher.dispatch(PhaseAction::LayoutPreempt("layout"));
        dispatcher.request_shutdown(ShutdownReason::Quit);

        let outcome = runner.run(dispatcher);
        assert_eq!(outcome.code, 0);
        assert_eq!(log.borrow().as_slice(), ["layout", "preempt_event", "flush", "present"]);
    }

    #[test]
    fn present_enqueued_flush_runs_before_shutdown_or_wait() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut runner = Runner::with_state(MultiPhaseState);
        runner.add_model(Box::new(PhaseModel { log: log.clone() }));

        let mut dispatcher = Dispatcher::default();
        dispatcher.dispatch(PhaseAction::PresentThenFlushAndQuit("present"));

        let outcome = runner.run(dispatcher);
        assert_eq!(outcome.code, 0);
        assert_eq!(log.borrow().as_slice(), ["present", "present_flush"]);
    }

    #[test]
    fn coalesce_deduplicates_per_action_id_and_variant() {
        let mut dispatcher = Dispatcher::<MultiPhaseState>::default();

        dispatcher.dispatch(PhaseAction::CoalescedA { phase: 1, seq: 1 });
        dispatcher.dispatch(PhaseAction::CoalescedA { phase: 1, seq: 2 });
        dispatcher.dispatch(PhaseAction::CoalescedB { phase: 1, seq: 3 });

        assert_eq!(
            dispatcher.test_count_queued_action::<PhaseAction>(|a| matches!(
                a,
                PhaseAction::CoalescedA { .. }
            )),
            1
        );
        assert_eq!(
            dispatcher.test_count_queued_action::<PhaseAction>(|a| matches!(
                a,
                PhaseAction::CoalescedB { .. }
            )),
            1
        );
        assert!(dispatcher.test_has_queued_action::<PhaseAction>(|a| matches!(
            a,
            PhaseAction::CoalescedA { seq: 1, .. }
        )));

        // Different ModelInstanceId values do not coalesce with each other.
        dispatcher.dispatch_to(InstId(1), InstAction::Coalesced { phase: 1, label: "a" });
        dispatcher.dispatch_to(InstId(1), InstAction::Coalesced { phase: 1, label: "b" });
        dispatcher.dispatch_to(InstId(2), InstAction::Coalesced { phase: 1, label: "c" });
        assert_eq!(dispatcher.test_count_queued_action::<InstAction>(|_| true), 2);
        assert!(dispatcher.test_has_queued_action_for::<InstAction, _>(InstId(1), |a| {
            matches!(a, InstAction::Coalesced { label: "a", .. })
        }));
        assert!(dispatcher.test_has_queued_action_for::<InstAction, _>(InstId(2), |a| {
            matches!(a, InstAction::Coalesced { label: "c", .. })
        }));

        // Popping an action clears its coalescing entry so a fresh copy can be queued.
        let popped = dispatcher.pop_next().expect("queued CoalescedA action");
        assert!(matches!(
            popped.ptr.downcast_ref::<PhaseAction>(),
            Some(PhaseAction::CoalescedA { seq: 1, .. })
        ));
        dispatcher.dispatch(PhaseAction::CoalescedA { phase: 1, seq: 4 });
        assert_eq!(
            dispatcher.test_count_queued_action::<PhaseAction>(|a| matches!(
                a,
                PhaseAction::CoalescedA { .. }
            )),
            1
        );
        assert!(dispatcher.test_has_queued_action::<PhaseAction>(|a| matches!(
            a,
            PhaseAction::CoalescedA { seq: 4, .. }
        )));

        // test_take_queued_actions clears coalescing entries for taken actions.
        let taken = dispatcher.test_take_queued_actions::<PhaseAction>();
        assert_eq!(taken.len(), 2);
        dispatcher.dispatch(PhaseAction::CoalescedB { phase: 1, seq: 5 });
        assert_eq!(
            dispatcher.test_count_queued_action::<PhaseAction>(|a| matches!(
                a,
                PhaseAction::CoalescedB { .. }
            )),
            1
        );
        assert!(dispatcher.test_has_queued_action::<PhaseAction>(|a| matches!(
            a,
            PhaseAction::CoalescedB { seq: 5, .. }
        )));

        // test_take_actions_for clears coalescing entries for that instance's taken actions.
        let taken_inst1 = dispatcher.test_take_actions_for::<InstAction, _>(InstId(1));
        assert_eq!(taken_inst1.len(), 1);
        dispatcher.dispatch_to(InstId(1), InstAction::Coalesced { phase: 1, label: "d" });
        assert!(dispatcher.test_has_queued_action_for::<InstAction, _>(InstId(1), |a| {
            matches!(a, InstAction::Coalesced { label: "d", .. })
        }));
    }

    #[test]
    fn redispatcher_routes_to_action_phase() {
        let mut dispatcher = Dispatcher::<MultiPhaseState>::default();

        let singleton = Redispatcher::<()>::to::<PhaseModel>(|()| PhaseAction::Flush("r_flush"));
        dispatcher.redispatch_to(singleton, ());
        assert_eq!(
            dispatcher.test_queued_phase::<PhaseAction>(|a| matches!(a, PhaseAction::Flush(_))),
            Some(2)
        );

        let inst = Redispatcher::<()>::to_instance(InstId(9), |()| InstAction::Uncoalesced {
            phase: 3,
            label: "r_present",
        });
        dispatcher.redispatch_to(inst, ());
        assert_eq!(
            dispatcher.test_queued_phase::<InstAction>(|a| matches!(
                a,
                InstAction::Uncoalesced { label: "r_present", .. }
            )),
            Some(3)
        );
    }

    #[test]
    fn test_queued_positions_follows_phase_priority_order() {
        let mut dispatcher = Dispatcher::<MultiPhaseState>::default();
        dispatcher.dispatch(PhaseAction::Present("p"));
        dispatcher.dispatch(PhaseAction::Flush("f"));
        dispatcher.dispatch(PhaseAction::Layout("l"));
        dispatcher.dispatch(PhaseAction::Event("e"));

        assert_eq!(
            dispatcher.test_queued_positions::<PhaseAction>(|a| matches!(a, PhaseAction::Event(_))),
            vec![0]
        );
        assert_eq!(
            dispatcher
                .test_queued_positions::<PhaseAction>(|a| matches!(a, PhaseAction::Layout(_))),
            vec![1]
        );
        assert_eq!(
            dispatcher.test_queued_positions::<PhaseAction>(|a| matches!(a, PhaseAction::Flush(_))),
            vec![2]
        );
        assert_eq!(
            dispatcher
                .test_queued_positions::<PhaseAction>(|a| matches!(a, PhaseAction::Present(_))),
            vec![3]
        );
    }

    #[test]
    fn discriminant_tag_distinguishes_variants_and_ignores_payloads() {
        #[allow(dead_code)]
        enum Mixed {
            UnitA,
            UnitB,
            Tuple(u64, &'static str),
            Struct { x: i32, y: bool },
        }

        let mixed_tags: BTreeSet<u64> = [
            discriminant_tag(&Mixed::UnitA),
            discriminant_tag(&Mixed::UnitB),
            discriminant_tag(&Mixed::Tuple(1, "one")),
            discriminant_tag(&Mixed::Struct { x: 10, y: true }),
        ]
        .into_iter()
        .collect();
        assert_eq!(mixed_tags.len(), 4);

        assert_eq!(
            discriminant_tag(&Mixed::Tuple(1, "one")),
            discriminant_tag(&Mixed::Tuple(999, "two"))
        );
        assert_eq!(
            discriminant_tag(&Mixed::Struct { x: -5, y: false }),
            discriminant_tag(&Mixed::Struct { x: 42, y: true })
        );

        #[repr(i64)]
        enum ReprI64 {
            Min = i64::MIN,
            NegOne = -1,
            Zero = 0,
            One = 1,
            Max = i64::MAX,
        }

        let i64_tags: BTreeSet<u64> = [
            discriminant_tag(&ReprI64::Min),
            discriminant_tag(&ReprI64::NegOne),
            discriminant_tag(&ReprI64::Zero),
            discriminant_tag(&ReprI64::One),
            discriminant_tag(&ReprI64::Max),
        ]
        .into_iter()
        .collect();
        assert_eq!(i64_tags.len(), 5);

        #[repr(u128)]
        enum ReprU128 {
            Zero = 0,
            One = 1,
            Max = u128::MAX,
        }

        let u128_tags: BTreeSet<u64> = [
            discriminant_tag(&ReprU128::Zero),
            discriminant_tag(&ReprU128::One),
            discriminant_tag(&ReprU128::Max),
        ]
        .into_iter()
        .collect();
        assert_eq!(u128_tags.len(), 3);
    }

    #[test]
    fn dispatcher_default_uses_small_initial_capacities() {
        let dispatcher = Dispatcher::<MultiPhaseState>::default();
        assert_eq!(dispatcher.pending_add.capacity(), 0);
        assert_eq!(dispatcher.pending_remove.capacity(), 0);
        assert_eq!(dispatcher.queues.len(), MultiPhaseState::PHASE_COUNT);
        for queue in &dispatcher.queues {
            assert!(queue.capacity() <= 32);
        }
    }
}
