pub use tema_runner::runner::{
    exit_code, AnyAction, DefaultShutdown, ExitOutcome, Model, ModelAction, ModelFailure,
    ModelInstanceId, Redispatcher, RunnerState, ShutdownDriver, ShutdownPhase, ShutdownReason,
};
#[cfg(test)]
pub(crate) type SentClientEvent = tema_runner::SentEvent;

use crate::{io_uring::model::IoUringAction, State};

pub type Runner = tema_runner::Runner<State>;
pub type Dispatcher = tema_runner::Dispatcher<State>;

/// Execution priority phase for queued model actions.
///
/// The runner always drains the lowest-numbered non-empty phase before
/// advancing to the next phase or sleeping in `IoUringAction::WaitForCompletion`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(usize)]
pub enum Phase {
    EventHandling = 0,
    Layout = 1,
    Flush = 2,
    Present = 3,
}

impl Phase {
    pub const COUNT: usize = 4;
}

#[derive(Default)]
pub enum CompositorShutdown {
    #[default]
    StopIngress,
    ReleaseDevices,
    ReleaseSession,
    DrainRing,
}

impl ShutdownDriver<State> for CompositorShutdown {
    fn step(self, runner: &mut Runner, dispatcher: &mut Dispatcher) -> Option<Self> {
        match self {
            Self::StopIngress => {
                // Stop listeners before disconnecting clients. Output and
                // device teardown comes after the clients are gone.
                runner.stop_loaded_singleton::<crate::session_store::model::SessionStoreModel>(
                    dispatcher,
                );
                runner.stop_loaded_singleton::<crate::xwayland::Xwayland>(dispatcher);
                runner.stop_loaded_singleton::<crate::clients::ClientManager>(dispatcher);
                runner.stop_loaded_singleton::<crate::process::ProcessManager>(dispatcher);
                runner.stop_loaded_singleton::<crate::config::ConfigWatcher>(dispatcher);
                runner.stop_loaded_singleton::<crate::drm::VisualAnimationPump>(dispatcher);
                runner.stop_loaded_singleton::<crate::scheduler::IdleScheduler>(dispatcher);
                runner.stop_loaded_singleton::<crate::commit_gate::CommitGateModel>(dispatcher);
                runner.stop_loaded_singleton::<crate::content_type_timer::ContentTypeTimer>(
                    dispatcher,
                );
                runner.stop_loaded_singleton::<crate::smooth_scroll::SmoothScrollTimer>(dispatcher);
                runner.stop_loaded_singleton::<crate::cpu_worker::CpuWorkerModel>(dispatcher);
                runner.stop_loaded_singleton::<crate::async_shm::AsyncShmModel>(dispatcher);
                runner.stop_loaded_singleton::<crate::eis::control::EisControlServer>(dispatcher);
                runner.stop_loaded_singleton::<crate::anr_timer::AnrTimer>(dispatcher);
                runner.maybe_remove_models(dispatcher);
                Some(Self::ReleaseDevices)
            }
            Self::ReleaseDevices => {
                // Keep these models loaded: their follow-up actions release
                // devices before the backends and session fds are dropped.
                runner.dispatch_loaded::<crate::udev::Udev>(
                    dispatcher,
                    crate::udev::UdevAction::Stop,
                );
                runner.dispatch_loaded::<crate::libinput::Libinput>(
                    dispatcher,
                    crate::libinput::LibinputAction::Stop,
                );
                Some(Self::ReleaseSession)
            }
            Self::ReleaseSession => {
                runner.dispatch_loaded::<crate::dbus::Dbus>(
                    dispatcher,
                    crate::dbus::DbusAction::ReleaseControl,
                );
                Some(Self::DrainRing)
            }
            Self::DrainRing => {
                // Cancel outstanding io_uring work and consume the
                // completions before returning. Drop then unmaps the rings
                // and closes the descriptor.
                runner.dispatch_loaded::<crate::io_uring::model::IoUringState>(
                    dispatcher,
                    IoUringAction::Drain,
                );
                None
            }
        }
    }
}

impl RunnerState for State {
    const PHASE_COUNT: usize = Phase::COUNT;
    type Shutdown = CompositorShutdown;

    fn post_process(&mut self, dispatcher: &mut Dispatcher) {
        self.drain_pending_buffer_releases(dispatcher);
        self.drain_pending_texture_invalidations();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_faults_isolate_a_device_or_shut_the_session_down() {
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
    fn real_compositor_actions_order_event_layout_flush_present() {
        use std::time::Instant;

        use crate::{
            clients::{ClientAction, ClientId, ClientManagerAction},
            drm::DrmAction,
            scheduler::{
                frame_clock::{
                    ClockDecision, ClockDisposition, FrameClockMode, RequestFrameReason,
                },
                output_scheduler::{output_scheduler_id, OutputSchedulerAction},
            },
            state::OutputId,
        };

        let now = Instant::now();
        let output_id = OutputId::from(1usize);
        let client_id = ClientId::from_raw(1);
        let decision = ClockDecision {
            target_present: Some(now),
            latest_render_start: now,
            latest_submit_or_commit: now,
            mode: FrameClockMode::Fixed,
            disposition: ClockDisposition::RenderNow,
        };

        let mut dispatcher = Dispatcher::default();
        // Enqueue in reverse phase order: Present -> Flush -> Layout -> EventHandling.
        dispatcher.dispatch_to(output_id, DrmAction::RenderFrame { decision });
        dispatcher.dispatch_to(
            output_scheduler_id(output_id),
            OutputSchedulerAction::RequestFrame { reason: RequestFrameReason::Damage },
        );
        dispatcher.dispatch_to(client_id, ClientAction::Flush);
        dispatcher.dispatch(ClientManagerAction::ReconcileLayout);
        dispatcher.dispatch_to(client_id, ClientAction::Close);

        let close_pos =
            dispatcher.test_queued_positions::<ClientAction>(|a| matches!(a, ClientAction::Close));
        let layout_pos = dispatcher.test_queued_positions::<ClientManagerAction>(|a| {
            matches!(a, ClientManagerAction::ReconcileLayout)
        });
        let flush_pos =
            dispatcher.test_queued_positions::<ClientAction>(|a| matches!(a, ClientAction::Flush));
        let render_pos = dispatcher
            .test_queued_positions::<DrmAction>(|a| matches!(a, DrmAction::RenderFrame { .. }));
        let request_pos = dispatcher.test_queued_positions::<OutputSchedulerAction>(|a| {
            matches!(a, OutputSchedulerAction::RequestFrame { .. })
        });

        assert_eq!(close_pos, vec![0]);
        assert_eq!(layout_pos, vec![1]);
        assert_eq!(flush_pos, vec![2]);
        assert_eq!(render_pos, vec![3]);
        assert_eq!(request_pos, vec![4]);

        // Verify `pop_next()` drains in the exact same phase order.
        assert!(matches!(
            dispatcher.test_pop_next_downcast::<ClientAction>(),
            Some(ClientAction::Close)
        ));
        assert!(matches!(
            dispatcher.test_pop_next_downcast::<ClientManagerAction>(),
            Some(ClientManagerAction::ReconcileLayout)
        ));
        assert!(matches!(
            dispatcher.test_pop_next_downcast::<ClientAction>(),
            Some(ClientAction::Flush)
        ));
        assert!(matches!(
            dispatcher.test_pop_next_downcast::<DrmAction>(),
            Some(DrmAction::RenderFrame { .. })
        ));
        assert!(matches!(
            dispatcher.test_pop_next_downcast::<OutputSchedulerAction>(),
            Some(OutputSchedulerAction::RequestFrame { .. })
        ));
        assert!(dispatcher.test_is_empty());
    }
}
