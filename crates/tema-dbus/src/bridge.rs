use std::{
    collections::VecDeque,
    io,
    marker::PhantomData,
    os::fd::{AsRawFd, OwnedFd},
    sync::{Arc, Mutex},
};

use {
    rustix::{
        event::{eventfd, EventfdFlags},
        io::Errno,
    },
    tema_runner::{
        io_uring::{
            model::IoUringAction,
            ring::{PollCompleted, RingId},
        },
        Dispatcher, Model, ModelAction, ModelFailure, Redispatcher, RunnerState,
    },
};

/// Thread-safe sender half of a [`command_bridge`] pair.
///
/// Enqueues commands into a shared mutex-protected FIFO and signals an `eventfd`
/// so a [`CommandBridgeModel`] running on a `tema_runner::Runner` thread wakes up
/// promptly without polling.
pub struct CommandSender<C> {
    event_fd: Arc<OwnedFd>,
    queue: Arc<Mutex<VecDeque<C>>>,
}

impl<C> Clone for CommandSender<C> {
    fn clone(&self) -> Self {
        Self {
            event_fd: Arc::clone(&self.event_fd),
            queue: Arc::clone(&self.queue),
        }
    }
}

impl<C> CommandSender<C> {
    /// Pushes `cmd` onto the bridge queue and wakes the runner via `eventfd`.
    pub fn send(&self, cmd: C) -> io::Result<()> {
        {
            let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            queue.push_back(cmd);
        }

        let bytes = 1u64.to_ne_bytes();
        loop {
            match rustix::io::write(&*self.event_fd, &bytes) {
                Ok(_) => return Ok(()),
                Err(Errno::INTR) => continue,
                // Counter saturated at u64::MAX - 1; fd is already readable and will wake Poll.
                Err(Errno::AGAIN) => return Ok(()),
                Err(err) => return Err(io::Error::from(err)),
            }
        }
    }
}

/// Actions handled by [`CommandBridgeModel`].
pub enum CommandBridgeAction<C: 'static> {
    Start,
    #[doc(hidden)]
    Wake(io::Result<PollCompleted>),
    Stop,
    #[doc(hidden)]
    _Marker(PhantomData<fn() -> C>),
}

impl<C: 'static> ModelAction for CommandBridgeAction<C> {}

/// `tema_runner::Model` that drains cross-thread commands from a [`CommandSender`]
/// whenever its `eventfd` becomes readable under `IoUringAction::Poll`.
pub struct CommandBridgeModel<S: RunnerState, C: Send + 'static> {
    event_fd: Arc<OwnedFd>,
    queue: Arc<Mutex<VecDeque<C>>>,
    dispatch_to: Redispatcher<C>,
    poll_id: Option<RingId>,
    stopped: bool,
    _state: PhantomData<fn() -> S>,
}

/// Creates a paired `(CommandSender<C>, CommandBridgeModel<S, C>)` backed by a
/// non-blocking `EFD_CLOEXEC | EFD_NONBLOCK` `eventfd(2)`.
pub fn command_bridge<S, C>(
    dispatch_to: Redispatcher<C>,
) -> io::Result<(CommandSender<C>, CommandBridgeModel<S, C>)>
where
    S: RunnerState,
    C: Send + 'static,
{
    let event_fd = Arc::new(
        eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK).map_err(io::Error::from)?,
    );
    let queue = Arc::new(Mutex::new(VecDeque::new()));

    let sender = CommandSender { event_fd: Arc::clone(&event_fd), queue: Arc::clone(&queue) };
    let model = CommandBridgeModel {
        event_fd,
        queue,
        dispatch_to,
        poll_id: None,
        stopped: false,
        _state: PhantomData,
    };
    Ok((sender, model))
}

impl<S: RunnerState, C: Send + 'static> CommandBridgeModel<S, C> {
    fn drain_queued(&self, dispatcher: &mut Dispatcher<S>) {
        let mut buf = [0u8; 8];
        loop {
            match rustix::io::read(&*self.event_fd, &mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(Errno::INTR) => continue,
                Err(Errno::AGAIN) => break,
                Err(err) => {
                    log::warn!("command bridge eventfd read failed: {err}");
                    break;
                }
            }
        }

        let commands = {
            let mut guard = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };

        for cmd in commands {
            dispatcher.redispatch_to(self.dispatch_to.clone(), cmd);
        }
    }
}

impl<S: RunnerState, C: Send + 'static> Model for CommandBridgeModel<S, C> {
    type State = S;
    type Action = CommandBridgeAction<C>;
    const START: Option<Self::Action> = Some(CommandBridgeAction::Start);
    const STOP: Option<Self::Action> = Some(CommandBridgeAction::Stop);

    fn process(
        &mut self,
        _state: &mut S,
        action: Self::Action,
        dispatcher: &mut Dispatcher<S>,
    ) -> Result<(), ModelFailure> {
        match action {
            CommandBridgeAction::Start => {
                if self.stopped || self.poll_id.is_some() {
                    return Ok(());
                }
                self.drain_queued(dispatcher);
                let id = RingId::fresh();
                self.poll_id = Some(id);
                dispatcher.dispatch(IoUringAction::Poll {
                    id: Some(id),
                    fd: self.event_fd.as_raw_fd(),
                    dispatch_to: Redispatcher::to::<Self>(CommandBridgeAction::Wake),
                });
            }
            CommandBridgeAction::Wake(res) => {
                if self.stopped {
                    return Ok(());
                }
                if let Err(err) = res {
                    self.poll_id = None;
                    log::warn!("command bridge poll failed: {err}");
                    return Ok(());
                }
                self.drain_queued(dispatcher);
            }
            CommandBridgeAction::Stop => {
                self.stopped = true;
                if let Some(id) = self.poll_id.take() {
                    dispatcher.dispatch(IoUringAction::PollRemove { target: id });
                }
            }
            CommandBridgeAction::_Marker(_) => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        rc::Rc,
        time::{Duration, Instant},
    };

    use tema_runner::{
        io_uring::model::IoUringState, DefaultShutdown, Dispatcher, Model, ModelAction,
        ModelFailure, Redispatcher, Runner, RunnerState, ShutdownReason,
    };

    use super::{command_bridge, CommandBridgeModel};

    struct TestState;

    impl RunnerState for TestState {
        type Shutdown = DefaultShutdown;
    }

    #[derive(Debug, PartialEq, Eq)]
    enum TestCmd {
        Item(u32),
        Quit,
    }

    enum SinkAction {
        Cmd(TestCmd),
    }

    impl ModelAction for SinkAction {}

    struct TestCmdModel {
        received: Rc<RefCell<Vec<u32>>>,
    }

    impl Model for TestCmdModel {
        type State = TestState;
        type Action = SinkAction;

        fn process(
            &mut self,
            _state: &mut TestState,
            action: SinkAction,
            dispatcher: &mut Dispatcher<TestState>,
        ) -> Result<(), ModelFailure> {
            match action {
                SinkAction::Cmd(TestCmd::Item(v)) => {
                    self.received.borrow_mut().push(v);
                }
                SinkAction::Cmd(TestCmd::Quit) => {
                    dispatcher.stop_singleton::<CommandBridgeModel<TestState, TestCmd>>();
                    dispatcher.request_shutdown(ShutdownReason::Quit);
                }
            }
            Ok(())
        }
    }

    #[test]
    fn cross_thread_sender_wakes_runner_in_fifo_order_and_shuts_down_cleanly() {
        let Ok(ring) = IoUringState::<TestState>::try_new() else {
            return;
        };

        let received = Rc::new(RefCell::new(Vec::new()));
        let sink = TestCmdModel { received: Rc::clone(&received) };
        let (sender, bridge) =
            command_bridge::<TestState, TestCmd>(Redispatcher::to::<TestCmdModel>(SinkAction::Cmd))
                .unwrap();

        let mut runner = Runner::with_state(TestState);
        runner.add_model(Box::new(ring));
        runner.add_model(Box::new(sink));

        let mut dispatcher = Dispatcher::default();
        dispatcher.start_model2(bridge);

        let sender_clone = sender.clone();
        let worker = std::thread::spawn(move || {
            // Let Runner enter WaitForCompletion on Poll before sending.
            std::thread::sleep(Duration::from_millis(20));
            sender_clone.send(TestCmd::Item(10)).unwrap();
            sender_clone.send(TestCmd::Item(20)).unwrap();
            sender_clone.send(TestCmd::Item(30)).unwrap();
            sender_clone.send(TestCmd::Quit).unwrap();
        });

        let start = Instant::now();
        let outcome = runner.run(dispatcher);
        assert_eq!(outcome.code, 0);
        assert!(start.elapsed() < Duration::from_secs(1));
        worker.join().unwrap();

        assert_eq!(&*received.borrow(), &[10, 20, 30]);
    }

    #[test]
    fn commands_queued_before_start_are_drained_on_start() {
        let Ok(ring) = IoUringState::<TestState>::try_new() else {
            return;
        };

        let received = Rc::new(RefCell::new(Vec::new()));
        let sink = TestCmdModel { received: Rc::clone(&received) };
        let (sender, bridge) =
            command_bridge::<TestState, TestCmd>(Redispatcher::to::<TestCmdModel>(SinkAction::Cmd))
                .unwrap();

        sender.send(TestCmd::Item(1)).unwrap();
        sender.send(TestCmd::Item(2)).unwrap();
        sender.send(TestCmd::Item(3)).unwrap();
        sender.send(TestCmd::Quit).unwrap();

        let mut runner = Runner::with_state(TestState);
        runner.add_model(Box::new(ring));
        runner.add_model(Box::new(sink));

        let mut dispatcher = Dispatcher::default();
        dispatcher.start_model2(bridge);

        let start = Instant::now();
        let outcome = runner.run(dispatcher);
        assert_eq!(outcome.code, 0);
        assert!(start.elapsed() < Duration::from_secs(1));

        assert_eq!(&*received.borrow(), &[1, 2, 3]);
    }
}
