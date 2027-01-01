//! Built-in multi-stage idle policy engine scheduled on [`IdleScheduler`].

use std::time::{Duration, Instant};

use crate::{
    config::{execute_action, CompositorAction, IdleTimeoutConfig},
    runner::Dispatcher,
    scheduler::idle_scheduler::{IdleDeadlineId, IdleSchedulerAction},
    seats::SeatId,
    state::{DrmId, State},
};

pub(crate) const IDLE_CACHE_TRIM_DELAY: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Default)]
pub(crate) struct IdlePolicyState {
    entries: Vec<IdleTimeoutEntry>,
    /// True when `state.dim_brightness` was applied by an idle timeout entry (so
    /// `on_activity` auto-undims even without an explicit `on_resume`, without
    /// breaking manual `dim` keybindings on key release).
    dimmed_by_idle: bool,
    last_activity: Option<Instant>,
    cache_trim_deadline: Option<Instant>,
    #[cfg(test)]
    pub(crate) cache_trim_count: usize,
}

fn sync_cache_trim_deadline(state: &mut State, dispatcher: &mut Dispatcher, now: Instant) {
    if state.session_active {
        if state.idle_policy.cache_trim_deadline.is_none() {
            let deadline = now + IDLE_CACHE_TRIM_DELAY;
            state.idle_policy.cache_trim_deadline = Some(deadline);
            dispatcher.dispatch(IdleSchedulerAction::SetDeadline {
                id: IdleDeadlineId::CacheTrim,
                at: deadline,
            });
        }
    } else if state.idle_policy.cache_trim_deadline.take().is_some() {
        dispatcher.dispatch(IdleSchedulerAction::ClearDeadline { id: IdleDeadlineId::CacheTrim });
    }
}

#[derive(Clone, Debug)]
struct IdleTimeoutEntry {
    config: IdleTimeoutConfig,
    deadline: Option<Instant>,
    fired: bool,
}

/// Replace active timeout entries from `state.config.idle.timeouts`, clearing old
/// deadlines and scheduling new ones from `now` (respecting `state.idle_inhibitors_honored`).
pub(crate) fn sync_config(state: &mut State, dispatcher: &mut Dispatcher, now: Instant) {
    let old_len = state.idle_policy.entries.len();
    for i in 0..old_len {
        dispatcher
            .dispatch(IdleSchedulerAction::ClearDeadline { id: IdleDeadlineId::PolicyTimeout(i) });
    }

    if state.dim_brightness.is_none() {
        state.idle_policy.dimmed_by_idle = false;
    }

    let session_active = state.session_active;
    let inhibited = state.idle_inhibitors_honored;
    let timeouts = state.config.idle.timeouts.clone();
    let mut entries = Vec::with_capacity(timeouts.len());
    for (i, config) in timeouts.into_iter().enumerate() {
        let deadline = if session_active && (config.ignore_inhibitors || !inhibited) {
            let at = now + Duration::from_secs(config.timeout_secs);
            dispatcher.dispatch(IdleSchedulerAction::SetDeadline {
                id: IdleDeadlineId::PolicyTimeout(i),
                at,
            });
            Some(at)
        } else {
            None
        };
        entries.push(IdleTimeoutEntry { config, deadline, fired: false });
    }
    state.idle_policy.entries = entries;
    sync_cache_trim_deadline(state, dispatcher, now);
}

/// Called on real user activity: records `last_activity`, runs `on_resume` for every fired
/// entry (in order), auto-clears `state.dim_brightness` if still set by idle, and lazily arms
/// only eligible entries whose `deadline` is currently `None` (when `state.session_active` is true).
pub(crate) fn on_activity(state: &mut State, dispatcher: &mut Dispatcher, now: Instant) {
    state.idle_policy.last_activity = Some(now);
    let session_active = state.session_active;
    let inhibited = state.idle_inhibitors_honored;
    let mut resume_actions = Vec::new();
    for (i, entry) in state.idle_policy.entries.iter_mut().enumerate() {
        if entry.fired {
            entry.fired = false;
            entry.deadline = None;
            if let Some(action) = entry.config.on_resume.clone() {
                resume_actions.push(action);
            }
        }
        if !session_active || (!entry.config.ignore_inhibitors && inhibited) {
            if entry.deadline.take().is_some() {
                dispatcher.dispatch(IdleSchedulerAction::ClearDeadline {
                    id: IdleDeadlineId::PolicyTimeout(i),
                });
            }
        } else if entry.deadline.is_none() {
            let at = now + Duration::from_secs(entry.config.timeout_secs);
            entry.deadline = Some(at);
            dispatcher.dispatch(IdleSchedulerAction::SetDeadline {
                id: IdleDeadlineId::PolicyTimeout(i),
                at,
            });
        }
    }

    for action in resume_actions {
        execute_action(state, dispatcher, SeatId::SEAT0, action);
    }

    if state.idle_policy.dimmed_by_idle {
        state.idle_policy.dimmed_by_idle = false;
        if state.dim_brightness.is_some() {
            state.set_dim_brightness(None, dispatcher);
        }
    }
    sync_cache_trim_deadline(state, dispatcher, now);
}

/// Called when `state.session_active` changes (e.g. VT switch):
/// - When inactive (`false`): clears all scheduled idle deadlines so timeouts do not fire
///   while the user is on another VT.
/// - When active (`true`): treats VT return as user activity, undimming/resuming any
///   previously fired entries and arming all timeouts fresh from `now`.
pub(crate) fn on_session_active_changed(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    now: Instant,
) {
    if state.session_active {
        on_activity(state, dispatcher, now);
    } else {
        for (i, entry) in state.idle_policy.entries.iter_mut().enumerate() {
            if entry.deadline.take().is_some() {
                dispatcher.dispatch(IdleSchedulerAction::ClearDeadline {
                    id: IdleDeadlineId::PolicyTimeout(i),
                });
            }
        }
        sync_cache_trim_deadline(state, dispatcher, now);
    }
}

/// Called when `state.idle_inhibitors_honored` flips: pauses (`ClearDeadline`) non-ignoring
/// unfired entries when inhibited, or re-arms them from `now` when uninhibited (and session active).
pub(crate) fn on_inhibit_changed(state: &mut State, dispatcher: &mut Dispatcher, now: Instant) {
    if !state.session_active {
        return;
    }
    let inhibited = state.idle_inhibitors_honored;
    for (i, entry) in state.idle_policy.entries.iter_mut().enumerate() {
        if entry.config.ignore_inhibitors || entry.fired {
            continue;
        }
        if inhibited {
            if entry.deadline.take().is_some() {
                dispatcher.dispatch(IdleSchedulerAction::ClearDeadline {
                    id: IdleDeadlineId::PolicyTimeout(i),
                });
            }
        } else if entry.deadline.is_none() {
            let at = now + Duration::from_secs(entry.config.timeout_secs);
            entry.deadline = Some(at);
            dispatcher.dispatch(IdleSchedulerAction::SetDeadline {
                id: IdleDeadlineId::PolicyTimeout(i),
                at,
            });
        }
    }
}

/// Called from `IdleScheduler` on `Evaluate`/`Fired`: fires every unfired entry whose
/// `deadline <= now` (and is not currently inhibited unless `ignore_inhibitors`), in index order.
pub(crate) fn evaluate(state: &mut State, dispatcher: &mut Dispatcher, now: Instant) {
    if !state.session_active {
        return;
    }
    let inhibited = state.idle_inhibitors_honored;
    let last_activity = state.idle_policy.last_activity;
    let mut to_rearm = Vec::new();
    let mut to_fire = Vec::new();
    for (i, entry) in state.idle_policy.entries.iter_mut().enumerate() {
        if entry.fired || !(entry.config.ignore_inhibitors || !inhibited) {
            continue;
        }
        let Some(deadline) = entry.deadline.filter(|&d| d <= now) else {
            continue;
        };
        let timeout = Duration::from_secs(entry.config.timeout_secs);
        let effective = last_activity
            .map(|t| t + timeout)
            .unwrap_or(deadline)
            .max(deadline);
        if effective > now {
            entry.deadline = Some(effective);
            to_rearm.push((i, effective));
        } else {
            entry.fired = true;
            entry.deadline = None;
            to_fire.push((i, entry.config.on_timeout.clone()));
        }
    }

    for (i, at) in to_rearm {
        dispatcher.dispatch(IdleSchedulerAction::SetDeadline {
            id: IdleDeadlineId::PolicyTimeout(i),
            at,
        });
    }

    for (i, _) in &to_fire {
        dispatcher
            .dispatch(IdleSchedulerAction::ClearDeadline { id: IdleDeadlineId::PolicyTimeout(*i) });
    }

    for (_, action) in to_fire {
        let is_dim = matches!(action, CompositorAction::Dim { .. });
        let is_undim = matches!(action, CompositorAction::Undim);
        execute_action(state, dispatcher, SeatId::SEAT0, action);
        if is_dim {
            state.idle_policy.dimmed_by_idle = true;
        } else if is_undim {
            state.idle_policy.dimmed_by_idle = false;
        }
    }

    if let Some(deadline) = state.idle_policy.cache_trim_deadline.filter(|&d| d <= now) {
        let effective = last_activity
            .map(|t| t + IDLE_CACHE_TRIM_DELAY)
            .unwrap_or(deadline)
            .max(deadline);
        if effective > now {
            state.idle_policy.cache_trim_deadline = Some(effective);
            dispatcher.dispatch(IdleSchedulerAction::SetDeadline {
                id: IdleDeadlineId::CacheTrim,
                at: effective,
            });
        } else {
            state.idle_policy.cache_trim_deadline = None;
            dispatcher
                .dispatch(IdleSchedulerAction::ClearDeadline { id: IdleDeadlineId::CacheTrim });
            #[cfg(test)]
            {
                state.idle_policy.cache_trim_count += 1;
            }
            let drm_ids: Vec<DrmId> = state.drm.iter().map(|(id, _)| id).collect();
            for drm_id in drm_ids {
                if let Some(drm) = state.drm.try_get_mut(drm_id) {
                    drm.trim_caches();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        time::{Duration, Instant},
    };

    use crate::{
        clients::{ClientId, Resolved},
        config::{
            execute_action, reload_from_disk, CompositorAction, IdleTimeoutConfig, ReloadTrigger,
            RuntimeConfig,
        },
        idle_inhibit::{refresh as refresh_inhibitors, register_inhibitor},
        night_light::NightBrightness,
        process::ProcessManagerAction,
        protocol_generated::{WlSurfaceId, ZwpIdleInhibitorV1Id},
        runner::{Dispatcher, Model},
        scheduler::idle_scheduler::{IdleDeadlineId, IdleScheduler, IdleSchedulerAction},
        seats::{note_seat_activity, SeatId},
        state::{BackendOutputRef, DrmId, State},
        test_support::{state_for_tests, test_output_with_crtc_name},
        wayland_objects::{wl_surface::WlSurface, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1},
        xkb::Xkb,
    };

    fn drain_scheduler(
        state: &mut State,
        scheduler: &mut IdleScheduler,
        dispatcher: &mut Dispatcher,
    ) {
        loop {
            let actions = dispatcher.test_take_queued_actions::<IdleSchedulerAction>();
            if actions.is_empty() {
                break;
            }
            for action in actions {
                scheduler.process(state, action, dispatcher).unwrap();
            }
        }
    }

    fn insert_test_output(state: &mut State) -> crate::state::OutputId {
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        state.insert_output(test_output_with_crtc_name(backend, 1, 0, 0, 100, 100))
    }

    #[test]
    fn multi_stage_timeouts_fire_in_order_and_resume_on_activity() {
        let mut state = state_for_tests();
        let output_id = insert_test_output(&mut state);
        let dim_brightness = NightBrightness::from_f32(0.3).unwrap();
        state.config.idle.timeouts = vec![
            IdleTimeoutConfig {
                timeout_secs: 180,
                on_timeout: CompositorAction::Dim { brightness: dim_brightness },
                on_resume: Some(CompositorAction::Undim),
                ignore_inhibitors: false,
            },
            IdleTimeoutConfig {
                timeout_secs: 300,
                on_timeout: CompositorAction::PowerOffOutputs,
                on_resume: Some(CompositorAction::PowerOnOutputs),
                ignore_inhibitors: false,
            },
            IdleTimeoutConfig {
                timeout_secs: 600,
                on_timeout: CompositorAction::Spawn { command: "loginctl lock-session".into() },
                on_resume: None,
                ignore_inhibitors: false,
            },
        ];

        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        let t0 = Instant::now();
        super::sync_config(&mut state, &mut dispatcher, t0);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);

        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(0)),
            Some(t0 + Duration::from_secs(180))
        );
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(1)),
            Some(t0 + Duration::from_secs(300))
        );
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(2)),
            Some(t0 + Duration::from_secs(600))
        );

        // Stage 1 fires at 180s -> dimmed.
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::Evaluate { now: t0 + Duration::from_secs(180) },
                &mut dispatcher,
            )
            .unwrap();
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(state.dim_brightness, Some(dim_brightness));
        assert!(state.outputs.try_get(output_id).unwrap().powered);

        // Stage 2 fires at 300s -> outputs powered off; stage 3 still pending.
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::Evaluate { now: t0 + Duration::from_secs(300) },
                &mut dispatcher,
            )
            .unwrap();
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert!(!state.outputs.try_get(output_id).unwrap().powered);
        assert!(!dispatcher.test_has_queued_action(|action: &ProcessManagerAction| {
            matches!(action, ProcessManagerAction::Spawn(_))
        }));

        // Activity at 350s runs on_resume for stages 1 & 2, re-arms them, and leaves unfired stage 3 lazily at t0 + 600s.
        let t_resume = t0 + Duration::from_secs(350);
        note_seat_activity(&mut state, &mut dispatcher, SeatId::SEAT0, t_resume);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(state.dim_brightness, None);
        assert!(state.outputs.try_get(output_id).unwrap().powered);
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(0)),
            Some(t_resume + Duration::from_secs(180))
        );
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(1)),
            Some(t_resume + Duration::from_secs(300))
        );
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(2)),
            Some(t0 + Duration::from_secs(600))
        );

        // Evaluating at t0 + 600s must not spawn stage 2 yet, and instead lazily defers it to t_resume + 600s.
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::Evaluate { now: t0 + Duration::from_secs(600) },
                &mut dispatcher,
            )
            .unwrap();
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert!(!dispatcher.test_has_queued_action(|action: &ProcessManagerAction| {
            matches!(action, ProcessManagerAction::Spawn(_))
        }));
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(2)),
            Some(t_resume + Duration::from_secs(600))
        );
    }

    #[test]
    fn activity_auto_undims_without_explicit_on_resume() {
        let mut state = state_for_tests();
        let dim_brightness = NightBrightness::from_f32(0.3).unwrap();
        state.config.idle.timeouts = vec![IdleTimeoutConfig {
            timeout_secs: 60,
            on_timeout: CompositorAction::Dim { brightness: dim_brightness },
            on_resume: None,
            ignore_inhibitors: false,
        }];

        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        let t0 = Instant::now();
        super::sync_config(&mut state, &mut dispatcher, t0);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);

        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::Evaluate { now: t0 + Duration::from_secs(60) },
                &mut dispatcher,
            )
            .unwrap();
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(state.dim_brightness, Some(dim_brightness));

        // Activity clears idle dim even though on_resume was None.
        let t1 = t0 + Duration::from_secs(70);
        super::on_activity(&mut state, &mut dispatcher, t1);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(state.dim_brightness, None);

        // Manual dim keybinding must NOT be cleared by subsequent activity.
        let manual_dim = NightBrightness::from_f32(0.4).unwrap();
        execute_action(
            &mut state,
            &mut dispatcher,
            SeatId::SEAT0,
            CompositorAction::Dim { brightness: manual_dim },
        );
        assert_eq!(state.dim_brightness, Some(manual_dim));

        super::on_activity(&mut state, &mut dispatcher, t1 + Duration::from_secs(1));
        assert_eq!(state.dim_brightness, Some(manual_dim));
    }

    #[test]
    fn inhibitor_pauses_normal_timeouts_but_not_ignore_inhibitors() {
        let mut state = state_for_tests();
        let _output_id = insert_test_output(&mut state);
        let dim_brightness = NightBrightness::from_f32(0.3).unwrap();
        state.config.idle.timeouts = vec![
            IdleTimeoutConfig {
                timeout_secs: 60,
                on_timeout: CompositorAction::Dim { brightness: dim_brightness },
                on_resume: None,
                ignore_inhibitors: false,
            },
            IdleTimeoutConfig {
                timeout_secs: 120,
                on_timeout: CompositorAction::PowerOffOutputs,
                on_resume: None,
                ignore_inhibitors: true,
            },
        ];

        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        let t0 = Instant::now();
        super::sync_config(&mut state, &mut dispatcher, t0);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);

        // Create and map a window holding an idle inhibitor.
        let root_obj =
            state.insert_object(WlSurface::new(WlSurfaceId::from(10), ClientId::from_raw(1), 6));
        let root = Resolved::new(ClientId::from_raw(1), WlSurfaceId::from(10), root_obj);
        state.register_root_surface(root);
        crate::test_support::insert_window(&mut state, root);
        crate::test_support::attach_test_xdg_toplevel(&mut state, root);
        state.managed_window_mut(root).unwrap().mapped = true;
        let inh_obj =
            state.insert_object(ZwpIdleInhibitorV1::new(ZwpIdleInhibitorV1Id::from(20), root));
        let inhibitor =
            Resolved::new(ClientId::from_raw(1), ZwpIdleInhibitorV1Id::from(20), inh_obj);
        root.try_ref_mut(&mut state)
            .unwrap()
            .add_idle_inhibitor(inhibitor);
        register_inhibitor(&mut state, inhibitor);

        let t_inh = t0 + Duration::from_secs(10);
        refresh_inhibitors(&mut state, &mut dispatcher, t_inh);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert!(state.idle_inhibitors_honored);
        assert_eq!(scheduler.deadline(IdleDeadlineId::PolicyTimeout(0)), None);
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(1)),
            Some(t0 + Duration::from_secs(120))
        );

        // At 120s only the ignore_inhibitors timeout fires.
        let t_120 = t0 + Duration::from_secs(120);
        scheduler
            .process(&mut state, IdleSchedulerAction::Evaluate { now: t_120 }, &mut dispatcher)
            .unwrap();
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(state.dim_brightness, None);
        assert!(!state.outputs.iter().next().unwrap().1.powered);

        // Release inhibitor -> normal timeout is re-armed from now.
        state.managed_window_mut(root).unwrap().mapped = false;
        let t_rel = t0 + Duration::from_secs(150);
        refresh_inhibitors(&mut state, &mut dispatcher, t_rel);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert!(!state.idle_inhibitors_honored);
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(0)),
            Some(t_rel + Duration::from_secs(60))
        );
    }

    #[test]
    fn config_reload_replaces_deadlines_and_clears_removed_entries() {
        let temp_dir = crate::test_support::Temp::new_dir().unwrap();
        let path = temp_dir.to_path_buf().join("config.kdl");
        fs::write(
            &path,
            r#"
            idle {
                timeout 60 {
                    on-timeout { dim; }
                }
                timeout 120 {
                    on-timeout { power-off-outputs; }
                }
                timeout 300 {
                    on-timeout { spawn "true"; }
                }
            }
            "#,
        )
        .unwrap();

        let xkb = Xkb::new();
        let config = RuntimeConfig::load_from_path(&path, &xkb).unwrap();
        let mut state = crate::test_support::state_for_tests_with_config(config);
        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();

        scheduler
            .process(&mut state, IdleSchedulerAction::Start, &mut dispatcher)
            .unwrap();
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert!(scheduler
            .deadline(IdleDeadlineId::PolicyTimeout(0))
            .is_some());
        assert!(scheduler
            .deadline(IdleDeadlineId::PolicyTimeout(1))
            .is_some());
        assert!(scheduler
            .deadline(IdleDeadlineId::PolicyTimeout(2))
            .is_some());

        // Reload with only 1 entry: stale entries 1 and 2 must be cleared.
        fs::write(
            &path,
            r#"
            idle {
                timeout 45 {
                    on-timeout { dim 0.5; }
                }
            }
            "#,
        )
        .unwrap();

        let before = Instant::now();
        let changed =
            reload_from_disk(&mut state, &mut dispatcher, ReloadTrigger::ManualBinding).unwrap();
        let after = Instant::now();
        assert!(changed);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);

        let d0 = scheduler
            .deadline(IdleDeadlineId::PolicyTimeout(0))
            .expect("new timeout 0 should be scheduled");
        assert!(d0 >= before + Duration::from_secs(45));
        assert!(d0 <= after + Duration::from_secs(45));
        assert_eq!(scheduler.deadline(IdleDeadlineId::PolicyTimeout(1)), None);
        assert_eq!(scheduler.deadline(IdleDeadlineId::PolicyTimeout(2)), None);
    }

    #[test]
    fn inactive_session_pauses_timeouts_and_resume_rearms_and_undims() {
        let mut state = state_for_tests();
        let _output_id = insert_test_output(&mut state);
        let dim_brightness = NightBrightness::from_f32(0.3).unwrap();
        state.config.idle.timeouts = vec![
            IdleTimeoutConfig {
                timeout_secs: 180,
                on_timeout: CompositorAction::Dim { brightness: dim_brightness },
                on_resume: None,
                ignore_inhibitors: false,
            },
            IdleTimeoutConfig {
                timeout_secs: 300,
                on_timeout: CompositorAction::PowerOffOutputs,
                on_resume: Some(CompositorAction::PowerOnOutputs),
                ignore_inhibitors: true,
            },
        ];

        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        let t0 = Instant::now();
        super::sync_config(&mut state, &mut dispatcher, t0);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(0)),
            Some(t0 + Duration::from_secs(180))
        );
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(1)),
            Some(t0 + Duration::from_secs(300))
        );

        // Switch to another VT before any timeout fires: all deadlines (even ignore_inhibitors)
        // must be cleared and evaluate must not fire while inactive.
        state.session_active = false;
        super::on_session_active_changed(&mut state, &mut dispatcher, t0 + Duration::from_secs(10));
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(scheduler.deadline(IdleDeadlineId::PolicyTimeout(0)), None);
        assert_eq!(scheduler.deadline(IdleDeadlineId::PolicyTimeout(1)), None);

        super::evaluate(&mut state, &mut dispatcher, t0 + Duration::from_secs(600));
        assert_eq!(state.dim_brightness, None);

        // Inhibitor changes while inactive must not re-arm deadlines.
        state.idle_inhibitors_honored = false;
        super::on_inhibit_changed(&mut state, &mut dispatcher, t0 + Duration::from_secs(605));
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(scheduler.deadline(IdleDeadlineId::PolicyTimeout(0)), None);

        // Switch back to tema VT: deadlines re-arm fresh from return time.
        let t_return = t0 + Duration::from_secs(700);
        state.session_active = true;
        super::on_session_active_changed(&mut state, &mut dispatcher, t_return);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(0)),
            Some(t_return + Duration::from_secs(180))
        );
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(1)),
            Some(t_return + Duration::from_secs(300))
        );

        // If already dimmed before leaving VT, returning to the VT automatically undims.
        super::evaluate(&mut state, &mut dispatcher, t_return + Duration::from_secs(180));
        assert_eq!(state.dim_brightness, Some(dim_brightness));
        state.session_active = false;
        super::on_session_active_changed(
            &mut state,
            &mut dispatcher,
            t_return + Duration::from_secs(190),
        );
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        let t_return2 = t_return + Duration::from_secs(200);
        state.session_active = true;
        super::on_session_active_changed(&mut state, &mut dispatcher, t_return2);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(state.dim_brightness, None);
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::PolicyTimeout(0)),
            Some(t_return2 + Duration::from_secs(180))
        );
    }

    #[test]
    fn cache_trim_deadline_arms_on_activity_fires_once_and_does_not_rearm() {
        let mut state = state_for_tests();
        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        let t0 = Instant::now();

        super::on_activity(&mut state, &mut dispatcher, t0);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::CacheTrim),
            Some(t0 + super::IDLE_CACHE_TRIM_DELAY)
        );
        assert_eq!(state.idle_policy.cache_trim_count, 0);

        // Before 60s, evaluate does not fire.
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::Evaluate { now: t0 + Duration::from_secs(59) },
                &mut dispatcher,
            )
            .unwrap();
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(state.idle_policy.cache_trim_count, 0);
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::CacheTrim),
            Some(t0 + super::IDLE_CACHE_TRIM_DELAY)
        );

        // At 60s, evaluate fires once and clears the deadline.
        let t_fire = t0 + super::IDLE_CACHE_TRIM_DELAY;
        scheduler
            .process(&mut state, IdleSchedulerAction::Evaluate { now: t_fire }, &mut dispatcher)
            .unwrap();
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(state.idle_policy.cache_trim_count, 1);
        assert_eq!(scheduler.deadline(IdleDeadlineId::CacheTrim), None);

        // Subsequent evaluate while still idle does not re-arm or fire again.
        scheduler
            .process(
                &mut state,
                IdleSchedulerAction::Evaluate { now: t_fire + Duration::from_secs(120) },
                &mut dispatcher,
            )
            .unwrap();
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(state.idle_policy.cache_trim_count, 1);
        assert_eq!(scheduler.deadline(IdleDeadlineId::CacheTrim), None);

        // Re-arm on activity, then disarm on session pause.
        let t_active = t_fire + Duration::from_secs(130);
        super::on_activity(&mut state, &mut dispatcher, t_active);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(
            scheduler.deadline(IdleDeadlineId::CacheTrim),
            Some(t_active + super::IDLE_CACHE_TRIM_DELAY)
        );

        state.session_active = false;
        super::on_session_active_changed(
            &mut state,
            &mut dispatcher,
            t_active + Duration::from_secs(10),
        );
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(scheduler.deadline(IdleDeadlineId::CacheTrim), None);
        assert_eq!(state.idle_policy.cache_trim_count, 1);
    }

    #[test]
    fn repeated_activity_while_active_dispatches_zero_deadlines_and_defers_on_expiry() {
        let mut state = state_for_tests();
        let dim_brightness = NightBrightness::from_f32(0.3).unwrap();
        state.config.idle.timeouts = vec![
            IdleTimeoutConfig {
                timeout_secs: 60,
                on_timeout: CompositorAction::Dim { brightness: dim_brightness },
                on_resume: None,
                ignore_inhibitors: false,
            },
            IdleTimeoutConfig {
                timeout_secs: 120,
                on_timeout: CompositorAction::PowerOffOutputs,
                on_resume: None,
                ignore_inhibitors: true,
            },
        ];

        let mut scheduler = IdleScheduler::new();
        let mut dispatcher = Dispatcher::default();
        let t0 = Instant::now();
        super::sync_config(&mut state, &mut dispatcher, t0);
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);

        // Repeated activity while active dispatches zero IdleSchedulerActions.
        for offset in [10, 20, 30] {
            super::on_activity(&mut state, &mut dispatcher, t0 + Duration::from_secs(offset));
            assert_eq!(dispatcher.test_count_queued_action(|_: &IdleSchedulerAction| true), 0);
        }

        // At t0 + 60s, PolicyTimeout(0) and CacheTrim lazily defer to t0 + 30s + 60s = t0 + 90s.
        let t_orig = t0 + Duration::from_secs(60);
        scheduler
            .process(&mut state, IdleSchedulerAction::Evaluate { now: t_orig }, &mut dispatcher)
            .unwrap();
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(state.dim_brightness, None);
        assert_eq!(state.idle_policy.cache_trim_count, 0);
        let t_deferred = t0 + Duration::from_secs(90);
        assert_eq!(scheduler.deadline(IdleDeadlineId::PolicyTimeout(0)), Some(t_deferred));
        assert_eq!(scheduler.deadline(IdleDeadlineId::CacheTrim), Some(t_deferred));

        // At t0 + 90s, both fire.
        scheduler
            .process(&mut state, IdleSchedulerAction::Evaluate { now: t_deferred }, &mut dispatcher)
            .unwrap();
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        assert_eq!(state.dim_brightness, Some(dim_brightness));
        assert_eq!(state.idle_policy.cache_trim_count, 1);

        // While inhibited, repeated activity dispatches zero ClearDeadline actions.
        state.idle_inhibitors_honored = true;
        super::on_inhibit_changed(&mut state, &mut dispatcher, t_deferred + Duration::from_secs(1));
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        super::on_activity(&mut state, &mut dispatcher, t_deferred + Duration::from_secs(2));
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        super::on_activity(&mut state, &mut dispatcher, t_deferred + Duration::from_secs(3));
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &IdleSchedulerAction| matches!(
                a,
                IdleSchedulerAction::ClearDeadline { .. }
            )),
            0
        );

        // While session is inactive, repeated activity dispatches zero ClearDeadline actions.
        state.session_active = false;
        super::on_session_active_changed(
            &mut state,
            &mut dispatcher,
            t_deferred + Duration::from_secs(4),
        );
        drain_scheduler(&mut state, &mut scheduler, &mut dispatcher);
        super::on_activity(&mut state, &mut dispatcher, t_deferred + Duration::from_secs(5));
        assert_eq!(
            dispatcher.test_count_queued_action(|a: &IdleSchedulerAction| matches!(
                a,
                IdleSchedulerAction::ClearDeadline { .. }
            )),
            0
        );
    }
}
