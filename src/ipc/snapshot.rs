//! A read-only copy of the compositor state the IPC socket publishes.
//!
//! Built from [`State`] on demand. Nothing here talks to a client or the dispatcher.

use crate::{
    capture,
    state::{ManagedWindowMode, OutputId, State, WorkspaceGroupId, WorkspaceId},
    window::WindowId,
};

use super::{proto, TopicMask};

#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) struct IpcSnapshot {
    pub focused_window: Option<proto::Window>,
    pub windows: Vec<proto::Window>,
    pub workspaces: Vec<proto::Workspace>,
    pub outputs: Vec<proto::Output>,
    pub night_light: proto::NightLightInfo,
    pub window_switcher: proto::WindowSwitcherState,
    pub config_errors: Vec<String>,
    pub anr: Vec<proto::AnrWindow>,
    pub(crate) session_locked: bool,
    pub keyboard_state: proto::KeyboardStateInfo,
}

#[cfg(test)]
pub(crate) fn build(state: &State) -> IpcSnapshot {
    let mut snap = IpcSnapshot::default();
    update_topics(state, &mut snap, TopicMask::ALL);
    snap
}

pub(crate) fn update_topics(state: &State, target: &mut IpcSnapshot, mask: TopicMask) {
    if mask.contains(TopicMask::FOCUSED_WINDOW) {
        target.focused_window = focused_window(state);
    }
    if mask.contains(TopicMask::WINDOWS) {
        target.windows = windows(state);
    }
    if mask.contains(TopicMask::WORKSPACES) {
        target.workspaces = workspaces(state);
    }
    if mask.contains(TopicMask::OUTPUTS) {
        target.outputs = outputs(state);
    }
    if mask.contains(TopicMask::NIGHT_LIGHT) {
        target.night_light = night_light(state);
    }
    if mask.contains(TopicMask::WINDOW_SWITCHER) {
        target.window_switcher = window_switcher(state);
    }
    if mask.contains(TopicMask::CONFIG_ERRORS) {
        target.config_errors = config_errors(state);
    }
    if mask.contains(TopicMask::ANR) {
        target.anr = anr(state);
    }
    if mask.contains(TopicMask::SESSION_LOCK) {
        target.session_locked = session_locked(state);
    }
    if mask.contains(TopicMask::KEYBOARD_STATE) {
        target.keyboard_state = keyboard_state(state);
    }
}

fn diff_field<T: PartialEq>(slot: &mut T, next: T) -> bool {
    if *slot == next {
        return false;
    }
    *slot = next;
    true
}

pub(crate) fn diff_and_update_topic(
    state: &State,
    last: &mut IpcSnapshot,
    topic: proto::Topic,
) -> Option<proto::Event> {
    let changed = match topic {
        proto::Topic::FocusedWindow => diff_field(&mut last.focused_window, focused_window(state)),
        proto::Topic::Windows => diff_field(&mut last.windows, windows(state)),
        proto::Topic::Workspaces => diff_field(&mut last.workspaces, workspaces(state)),
        proto::Topic::Outputs => diff_field(&mut last.outputs, outputs(state)),
        proto::Topic::NightLight => diff_field(&mut last.night_light, night_light(state)),
        proto::Topic::ConfigErrors => diff_field(&mut last.config_errors, config_errors(state)),
        proto::Topic::WindowSwitcher => {
            diff_field(&mut last.window_switcher, window_switcher(state))
        }
        proto::Topic::Anr => diff_field(&mut last.anr, anr(state)),
        proto::Topic::SessionLock => diff_field(&mut last.session_locked, session_locked(state)),
        proto::Topic::KeyboardState => diff_field(&mut last.keyboard_state, keyboard_state(state)),
        proto::Topic::Bell | proto::Topic::GlobalShortcuts | proto::Topic::PresentationStats => {
            return None
        }
    };
    changed.then(|| self::topic(last, topic)).flatten()
}

fn window_switcher(state: &State) -> proto::WindowSwitcherState {
    state
        .window_switcher
        .as_ref()
        .map_or_else(proto::WindowSwitcherState::default, |s| s.to_ipc_state())
}

fn session_locked(state: &State) -> bool {
    state.session_lock.input_gated()
}

fn keyboard_state(state: &State) -> proto::KeyboardStateInfo {
    let seat = &state.seats[crate::seats::SeatId::SEAT0];
    proto::KeyboardStateInfo {
        seat: crate::seats::SEAT0_NAME.to_string(),
        layout_index: seat.keyboard.active_layout_index(),
        layout_name: seat.keyboard.active_layout_name(),
        caps_lock: seat.keyboard.caps_lock(),
        num_lock: seat.keyboard.num_lock(),
    }
}

fn anr(state: &State) -> Vec<proto::AnrWindow> {
    crate::anr::active_unresponsive(state)
        .into_iter()
        .map(|info| proto::AnrWindow {
            window_id: info.window_id.as_u64(),
            app_id: info.app_id,
            title: info.title,
            pid: info.pid,
            xwayland: info.xwayland,
            snoozed: info.snoozed,
        })
        .collect()
}

pub(crate) fn system_info(state: &State) -> proto::SystemInfo {
    crate::drm::build_system_info(state)
}

pub(crate) fn presentation_stats(state: &State) -> proto::PresentationStatsSnapshot {
    crate::drm::build_presentation_stats(state)
}

pub(crate) fn config_errors(state: &State) -> Vec<String> {
    state.config_errors.clone()
}

pub(crate) fn night_light(state: &State) -> proto::NightLightInfo {
    proto::NightLightInfo {
        enabled: state.night_light.enabled,
        temperature: state.night_light.temperature,
        brightness: state.night_light.brightness.as_f32(),
    }
}

pub(crate) fn topic(snapshot: &IpcSnapshot, topic: proto::Topic) -> Option<proto::Event> {
    match topic {
        proto::Topic::FocusedWindow => {
            Some(proto::Event::FocusedWindow { window: snapshot.focused_window.clone() })
        }
        proto::Topic::Windows => Some(proto::Event::Windows { windows: snapshot.windows.clone() }),
        proto::Topic::Workspaces => {
            Some(proto::Event::Workspaces { workspaces: snapshot.workspaces.clone() })
        }
        proto::Topic::Outputs => Some(proto::Event::Outputs { outputs: snapshot.outputs.clone() }),
        proto::Topic::NightLight => Some(proto::Event::NightLight(snapshot.night_light)),
        proto::Topic::ConfigErrors => {
            Some(proto::Event::ConfigErrors { errors: snapshot.config_errors.clone() })
        }
        proto::Topic::Bell => None,
        proto::Topic::WindowSwitcher => {
            Some(proto::Event::WindowSwitcher(snapshot.window_switcher.clone()))
        }
        proto::Topic::Anr => Some(proto::Event::Anr { windows: snapshot.anr.clone() }),
        proto::Topic::SessionLock => {
            Some(proto::Event::SessionLock { locked: snapshot.session_locked })
        }
        proto::Topic::GlobalShortcuts => None,
        proto::Topic::KeyboardState => {
            Some(proto::Event::KeyboardState(snapshot.keyboard_state.clone()))
        }
        proto::Topic::PresentationStats => None,
    }
}

/// `None` when nothing has keyboard focus, or the focused window has no open toplevel record.
pub(crate) fn focused_window(state: &State) -> Option<proto::Window> {
    window_info(state, state.focused_window()?)
}

pub(crate) fn windows(state: &State) -> Vec<proto::Window> {
    capture::mapped_window_ids(state)
        .into_iter()
        .filter_map(|window| window_info(state, window))
        .collect()
}

/// `focused_window` request with a seat name. `Err` for an unknown seat.
pub(crate) fn focused_window_on(
    state: &State,
    seat: &str,
) -> Result<Option<proto::Window>, String> {
    let seat = state
        .seats
        .by_name(seat)
        .ok_or_else(|| format!("unknown seat `{seat}`"))?;
    Ok(state
        .focused_window_for_seat(seat)
        .and_then(|window| window_info(state, window)))
}

pub(crate) fn seats(state: &State) -> Vec<proto::Seat> {
    state
        .seats
        .ids()
        .into_iter()
        .map(|seat| proto::Seat {
            name: state.seats[seat].name().to_string(),
            origin: match state.seats[seat].origin() {
                crate::seats::SeatOrigin::Default => proto::SeatOrigin::Default,
                crate::seats::SeatOrigin::Config => proto::SeatOrigin::Config,
                crate::seats::SeatOrigin::Ipc => proto::SeatOrigin::Ipc,
                crate::seats::SeatOrigin::Transient => proto::SeatOrigin::Transient,
            },
            focused_window: state
                .focused_window_for_seat(seat)
                .map(|window| window.as_u64()),
            devices: state
                .inputs
                .iter()
                .filter(|(_, input)| input.seat() == seat)
                .map(|(_, input)| proto::InputDevice {
                    name: input.info().name.clone(),
                    sysname: input.info().sysname.clone(),
                    id_path: input.info().id_path.clone(),
                    pointer: input.has_pointer(),
                    keyboard: input.has_keyboard(),
                })
                .collect(),
        })
        .collect()
}

fn window_info(state: &State, window: WindowId) -> Option<proto::Window> {
    let info = capture::toplevel_info(state, window)?;
    let managed = state.managed_window_state(window);
    let workspace_id = managed.map(|managed| managed.workspace_id);
    Some(proto::Window {
        id: window.as_u64(),
        title: info.title.to_string(),
        app_id: info.app_id.to_string(),
        workspace: workspace_id.and_then(|id| stable_id(state, id)),
        output: workspace_id.and_then(|id| first_output_name(state, id)),
        floating: managed.is_some_and(|managed| managed.mode == ManagedWindowMode::Floating),
        fullscreen: info.fullscreen,
        maximized: state.window_is_maximized(window),
        tag: info.tag.map(str::to_owned),
        description: info.description.map(str::to_owned),
        icon: info.icon.map(|icon| proto::WindowIconInfo {
            name: icon.name.clone(),
            sizes: icon
                .sizes
                .iter()
                .map(|&(size, scale)| proto::IconSize { size, scale })
                .collect(),
        }),
        modal: state
            .toplevel(window)
            .and_then(|toplevel| toplevel.modal_parent())
            .is_some_and(|parent| state.windows.contains_key(&parent)),
        sandbox: state
            .window_root_surface(window)
            .and_then(|root| state.client_security_context(root.client_id()))
            .map(|metadata| proto::WindowSandbox {
                engine: metadata.sandbox_engine.clone(),
                app_id: metadata.app_id.clone(),
                instance_id: metadata.instance_id.clone(),
            }),
        content_type: window_content_type(state, window),
        workspace_index: workspace_id
            .map(|id| workspace_index(state, id))
            .filter(|&index| index > 0),
        foreign_toplevel_id: Some(info.identifier),
        rect: window_rect(state, window, workspace_id),
        xwayland: state
            .window_root_surface(window)
            .and_then(|root| root.try_ref(state))
            .is_some_and(|surface| surface.has_xwayland_role()),
    })
}

fn window_rect(
    state: &State,
    window: WindowId,
    workspace_id: Option<WorkspaceId>,
) -> Option<proto::WindowRect> {
    let root = state.window_root_surface(window)?;
    let geometry = state.committed_root_geometry(root)?;
    let r = geometry.content_rect_global();
    if r.width <= 0 || r.height <= 0 {
        return None;
    }
    let (out_x, out_y) = workspace_id
        .and_then(|id| first_output_origin(state, id))
        .unwrap_or((0, 0));
    Some(proto::WindowRect {
        x: r.x - out_x,
        y: r.y - out_y,
        width: u32::try_from(r.width).ok()?,
        height: u32::try_from(r.height).ok()?,
    })
}

/// Content type of the window's root surface. X11 windows have none.
fn window_content_type(state: &State, window: crate::window::WindowId) -> String {
    state
        .window_root_surface(window)
        .and_then(|root| root.try_ref(state))
        .map_or(crate::wayland_objects::wp_content_type_v1::ContentType::None, |surface| {
            surface.committed_content_type()
        })
        .name()
        .to_string()
}

pub(crate) fn window_icon(
    state: &State,
    id: u64,
    size: u32,
    scale: u32,
) -> Result<proto::WindowIcon, String> {
    let window = state
        .window_from_ipc_id(id)
        .ok_or_else(|| "no such window".to_string())?;
    let toplevel = state
        .toplevel(window)
        .ok_or_else(|| "no such window".to_string())?;
    let icon = toplevel.icon();
    let name = icon.and_then(|icon| icon.name.clone());
    let pixmap = icon.and_then(|icon| icon.best(size, scale));
    let (pixmap_size, pixmap_scale, data) = match pixmap {
        Some(pixmap) => {
            (Some(pixmap.size), Some(pixmap.scale), Some(proto::base64_encode(&pixmap.argb8888)))
        }
        None => (None, None, None),
    };
    Ok(proto::WindowIcon {
        id,
        name,
        size: pixmap_size,
        scale: pixmap_scale,
        format: "argb8888_premultiplied".to_string(),
        data,
    })
}

pub(crate) fn workspaces(state: &State) -> Vec<proto::Workspace> {
    let focused = state.focused_window().and_then(|window| {
        state
            .managed_window_state(window)
            .map(|managed| managed.workspace_id)
    });
    let mut mapped_counts: std::collections::HashMap<WorkspaceId, u32> =
        std::collections::HashMap::new();
    for window in capture::mapped_window_ids(state) {
        if let Some(workspace_id) = state
            .managed_window_state(window)
            .map(|managed| managed.workspace_id)
        {
            let count = mapped_counts.entry(workspace_id).or_insert(0);
            *count = count.saturating_add(1);
        }
    }
    let mut rows = Vec::new();
    for (id, workspace) in state.workspaces.iter() {
        let outputs = workspace
            .group
            .map(|group| group_output_names(state, group))
            .unwrap_or_default();
        let index = workspace_index(state, id);
        let (monocle, monocle_index, monocle_count) = if workspace.layout.monocle {
            let ring = state.workspace_monocle_ring(id);
            let count = u32::try_from(ring.len()).unwrap_or(u32::MAX);
            let active_index = state
                .active_monocle_root(id)
                .and_then(|active| ring.iter().position(|&w| w == active))
                .map(|i| u32::try_from(i + 1).unwrap_or(u32::MAX))
                .unwrap_or(0);
            (true, active_index, count)
        } else {
            (false, 0, 0)
        };
        rows.push((
            outputs.clone(),
            index,
            proto::Workspace {
                id: workspace.stable_id.clone(),
                name: workspace.name.clone(),
                index,
                coordinates: workspace.coordinates.clone(),
                outputs,
                active: state.workspace_is_active(id),
                focused: focused == Some(id),
                windows: mapped_counts.get(&id).copied().unwrap_or(0),
                monocle,
                monocle_index,
                monocle_count,
            },
        ));
    }
    rows.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then(left.1.cmp(&right.1))
            .then(left.2.id.cmp(&right.2.id))
    });
    rows.into_iter()
        .map(|(_, _, workspace)| workspace)
        .collect()
}

pub(crate) fn outputs(state: &State) -> Vec<proto::Output> {
    let mut rows: Vec<proto::Output> = state
        .outputs
        .iter()
        .map(|(id, output)| proto::Output {
            name: output.name.clone(),
            make: output.make.clone(),
            model: output.model.clone(),
            description: output.description.clone(),
            enabled: output.enabled,
            x: output.x,
            y: output.y,
            width: output.current_mode.width,
            height: output.current_mode.height,
            refresh_mhz: output.current_mode.refresh_millihz,
            scale: output.scale.as_f64(),
            active_workspace: active_workspace(state, id),
            powered: output.powered,
            modes: output
                .management
                .modes
                .iter()
                .map(|m| proto::OutputModeInfo {
                    width: m.width,
                    height: m.height,
                    refresh_mhz: m.refresh_millihz,
                    preferred: output.preferred_mode.as_ref() == Some(m),
                })
                .collect(),
            mirror_of: output.mirror_of.clone(),
            supersample: output.supersample_ipc_label(),
        })
        .collect();
    rows.sort_by(|left, right| left.name.cmp(&right.name));
    rows
}

fn active_workspace(state: &State, output_id: OutputId) -> Option<String> {
    let group_id = state.workspace_group_for_output(output_id)?;
    let workspace_id = state.workspace_groups.try_get(group_id)?.active_workspace?;
    stable_id(state, workspace_id)
}

fn stable_id(state: &State, workspace_id: WorkspaceId) -> Option<String> {
    state
        .workspaces
        .try_get(workspace_id)
        .map(|workspace| workspace.stable_id.clone())
}

fn first_output_name(state: &State, workspace_id: WorkspaceId) -> Option<String> {
    let group = state.workspaces.try_get(workspace_id)?.group?;
    group_output_names(state, group).into_iter().next()
}

fn first_output_origin(state: &State, workspace_id: WorkspaceId) -> Option<(i32, i32)> {
    let group = state.workspaces.try_get(workspace_id)?.group?;
    let output_id = group_outputs_sorted(state, group).into_iter().next()?.1;
    let output = state.outputs.try_get(output_id)?;
    Some((output.x, output.y))
}

/// Names of the group's outputs, sorted by name. Empty when the group is gone.
fn group_output_names(state: &State, group_id: WorkspaceGroupId) -> Vec<String> {
    group_outputs_sorted(state, group_id)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

fn group_outputs_sorted(state: &State, group_id: WorkspaceGroupId) -> Vec<(String, OutputId)> {
    let Some(group) = state.workspace_groups.try_get(group_id) else {
        return Vec::new();
    };
    let mut named: Vec<(String, OutputId)> = group
        .outputs
        .iter()
        .filter_map(|output_id| {
            let output = state.outputs.try_get(*output_id)?;
            Some((output.name.clone(), *output_id))
        })
        .collect();
    named.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
    named
}

/// 1-based position in the group's workspace list. `0` when the workspace has no group.
fn workspace_index(state: &State, workspace_id: WorkspaceId) -> u32 {
    let Some(group_id) = state
        .workspaces
        .try_get(workspace_id)
        .and_then(|workspace| workspace.group)
    else {
        return 0;
    };
    let Some(position) = state
        .workspace_groups
        .try_get(group_id)
        .and_then(|group| group.workspaces.iter().position(|id| *id == workspace_id))
    else {
        return 0;
    };
    u32::try_from(position + 1).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use crate::{
        capture::{self, toplevel_info},
        clients::{Client, Resolved},
        input::SurfaceFocus,
        protocol_generated::{WlSurfaceId, XdgSurfaceId, XdgToplevelId, XdgWmBaseId},
        runner::Dispatcher,
        state::{BackendOutputRef, DrmId, ManagedWindowMode, ObjectId, State},
        test_support::{
            get_toplevel_request, state_for_tests, test_client_and_dispatcher, test_output,
        },
        wayland_objects::{
            wl_surface::{Role, WlSurface},
            xdg_surface::{xdg_toplevel::XdgToplevel, XdgSurface},
        },
        window::WindowId,
    };

    use super::*;

    #[test]
    fn an_empty_state_has_no_focus_and_no_lists() {
        let state = state_for_tests();
        let snapshot = build(&state);
        let expected_keyboard = keyboard_state(&state);
        assert_eq!(expected_keyboard.seat, crate::seats::SEAT0_NAME);
        assert_eq!(expected_keyboard.layout_index, 0);
        assert!(!expected_keyboard.layout_name.is_empty());
        assert!(!expected_keyboard.caps_lock);
        assert!(!expected_keyboard.num_lock);
        assert_eq!(
            snapshot,
            IpcSnapshot {
                keyboard_state: expected_keyboard.clone(),
                ..IpcSnapshot::default()
            }
        );
        assert_eq!(
            topic(&snapshot, proto::Topic::FocusedWindow),
            Some(proto::Event::FocusedWindow { window: None })
        );
        assert_eq!(
            topic(&snapshot, proto::Topic::Windows),
            Some(proto::Event::Windows { windows: Vec::new() })
        );
        assert_eq!(
            topic(&snapshot, proto::Topic::Workspaces),
            Some(proto::Event::Workspaces { workspaces: Vec::new() })
        );
        assert_eq!(
            topic(&snapshot, proto::Topic::Outputs),
            Some(proto::Event::Outputs { outputs: Vec::new() })
        );
        assert_eq!(
            topic(&snapshot, proto::Topic::NightLight),
            Some(proto::Event::NightLight(proto::NightLightInfo::default()))
        );
        assert_eq!(
            topic(&snapshot, proto::Topic::ConfigErrors),
            Some(proto::Event::ConfigErrors { errors: Vec::new() })
        );
        assert_eq!(topic(&snapshot, proto::Topic::Bell), None);
        assert_eq!(
            topic(&snapshot, proto::Topic::WindowSwitcher),
            Some(proto::Event::WindowSwitcher(proto::WindowSwitcherState::default()))
        );
        assert_eq!(
            topic(&snapshot, proto::Topic::Anr),
            Some(proto::Event::Anr { windows: Vec::new() })
        );
        assert_eq!(
            topic(&snapshot, proto::Topic::SessionLock),
            Some(proto::Event::SessionLock { locked: false })
        );
        assert_eq!(topic(&snapshot, proto::Topic::GlobalShortcuts), None);
        assert_eq!(
            topic(&snapshot, proto::Topic::KeyboardState),
            Some(proto::Event::KeyboardState(expected_keyboard))
        );
        assert!(toplevel_info(&state, WindowId::for_tests(1)).is_none());
    }

    #[test]
    fn active_window_switcher_populates_snapshot_and_topic() {
        let mut state = state_for_tests();
        let w1 = WindowId::for_tests(10);
        let w2 = WindowId::for_tests(20);
        state.window_switcher = Some(crate::window_switcher::WindowSwitcherSession {
            seat: crate::seats::SeatId::SEAT0,
            trigger_mods: 8,
            window_ids: vec![w1, w2],
            center_range: 0..2,
            current_workspace_index: Some(2),
            include_other_workspaces: true,
            selected: 1,
            output: Some("DP-1".to_string()),
        });
        let snapshot = build(&state);
        let expected = proto::WindowSwitcherState {
            active: true,
            selected_id: Some(w2.as_u64()),
            window_ids: vec![w1.as_u64(), w2.as_u64()],
            output: Some("DP-1".to_string()),
            current_workspace_index: Some(2),
            include_other_workspaces: true,
        };
        assert_eq!(snapshot.window_switcher, expected);
        assert_eq!(
            topic(&snapshot, proto::Topic::WindowSwitcher),
            Some(proto::Event::WindowSwitcher(expected))
        );
    }

    #[test]
    fn one_output_publishes_its_four_workspaces() {
        let mut state = state_for_tests();
        let output_id = insert_named_output(&mut state, "DP-1");
        let snapshot = build(&state);
        let stored = state.outputs.try_get(output_id).unwrap();

        assert!(snapshot.focused_window.is_none());
        assert_eq!(snapshot.outputs.len(), 1);
        let output = &snapshot.outputs[0];
        assert_eq!(output.name, "DP-1");
        assert_eq!(output.make, "Dell");
        assert_eq!(output.model, "U2723QE");
        assert_eq!(output.description, "Dell Inc. U2723QE");
        assert!(output.enabled);
        assert_eq!((output.x, output.y), (10, 20));
        assert_eq!((output.width, output.height), (2560, 1440));
        assert_eq!(output.refresh_mhz, stored.current_mode.refresh_millihz);
        assert_eq!(output.scale, stored.scale.as_f64());
        assert_eq!(output.active_workspace.as_deref(), Some("workspace-1"));

        assert_eq!(snapshot.workspaces.len(), crate::config::DEFAULT_WORKSPACES_PER_OUTPUT);
        assert_eq!(
            snapshot
                .workspaces
                .iter()
                .filter(|workspace| workspace.active)
                .count(),
            1
        );
        for (offset, workspace) in snapshot.workspaces.iter().enumerate() {
            let position = u32::try_from(offset + 1).unwrap();
            assert_eq!(workspace.index, position);
            assert_eq!(workspace.name, position.to_string());
            assert_eq!(workspace.id, format!("workspace-{position}"));
            assert_eq!(workspace.coordinates, vec![position]);
            assert_eq!(workspace.outputs, vec!["DP-1".to_string()]);
            assert_eq!(workspace.windows, 0);
            assert!(!workspace.focused);
            assert_eq!(workspace.active, position == 1);
        }
    }

    #[test]
    fn workspaces_follow_output_name_and_disabled_outputs_stay_listed() {
        let mut state = state_for_tests();
        state.config.general.workspaces = 4;
        let later = insert_named_output(&mut state, "B");
        let _earlier = insert_named_output(&mut state, "A");
        state.outputs.try_get_mut(later).unwrap().enabled = false;

        let snapshot = build(&state);
        assert_eq!(
            snapshot
                .outputs
                .iter()
                .map(|output| output.name.as_str())
                .collect::<Vec<_>>(),
            vec!["A", "B"]
        );
        assert!(snapshot.outputs[0].enabled);
        assert!(!snapshot.outputs[1].enabled);
        assert_eq!(snapshot.outputs[0].active_workspace.as_deref(), Some("workspace-5"));
        assert_eq!(snapshot.outputs[1].active_workspace.as_deref(), Some("workspace-1"));
        assert_eq!(
            snapshot
                .workspaces
                .iter()
                .map(|workspace| {
                    (workspace.outputs[0].as_str(), workspace.index, workspace.id.as_str())
                })
                .collect::<Vec<_>>(),
            vec![
                ("A", 1, "workspace-5"),
                ("A", 2, "workspace-6"),
                ("A", 3, "workspace-7"),
                ("A", 4, "workspace-8"),
                ("B", 1, "workspace-1"),
                ("B", 2, "workspace-2"),
                ("B", 3, "workspace-3"),
                ("B", 4, "workspace-4"),
            ]
        );
        assert_eq!(
            snapshot
                .workspaces
                .iter()
                .filter(|workspace| workspace.active)
                .count(),
            2
        );
    }

    #[test]
    fn a_mapped_focused_window_fills_the_snapshot() {
        let mut fixture = mapped_window("nvim — ~/src", "Alacritty");
        fixture
            .state
            .managed_window_state_mut(fixture.window)
            .unwrap()
            .mode = ManagedWindowMode::Floating;
        capture::note_window_state(
            &mut fixture.state,
            &mut fixture.dispatcher,
            fixture.window,
            false,
            true,
        );

        let snapshot = build(&fixture.state);
        assert_eq!(build(&fixture.state), snapshot);
        let window = snapshot.focused_window.clone().expect("focused window");
        assert_eq!(window.id, fixture.window.as_u64());
        assert_eq!(window.title, "nvim — ~/src");
        assert_eq!(window.app_id, "Alacritty");
        assert_eq!(window.workspace.as_deref(), Some("workspace-1"));
        assert_eq!(window.output.as_deref(), Some("DP-1"));
        assert!(window.floating);
        assert!(window.fullscreen);
        assert!(window.icon.is_none());
        assert_eq!(
            topic(&snapshot, proto::Topic::FocusedWindow),
            Some(proto::Event::FocusedWindow { window: Some(window) })
        );

        let focused: Vec<_> = snapshot
            .workspaces
            .iter()
            .filter(|workspace| workspace.focused)
            .map(|workspace| (workspace.id.as_str(), workspace.windows))
            .collect();
        assert_eq!(focused, vec![("workspace-1", 1)]);
        assert!(snapshot
            .workspaces
            .iter()
            .filter(|workspace| workspace.id != "workspace-1")
            .all(|workspace| !workspace.focused && workspace.windows == 0));

        capture::unmap_window(&mut fixture.state, &mut fixture.dispatcher, fixture.window);
        assert!(toplevel_info(&fixture.state, fixture.window).is_none());
        let after_close = build(&fixture.state);
        assert!(after_close.focused_window.is_none());
        assert!(after_close
            .workspaces
            .iter()
            .any(|workspace| workspace.focused));
        assert!(after_close
            .workspaces
            .iter()
            .all(|workspace| workspace.windows == 0));
    }

    #[test]
    fn focused_window_reports_the_content_type_of_its_root() {
        let mut fixture = mapped_window("nvim — ~/src", "Alacritty");
        assert_eq!(
            build(&fixture.state)
                .focused_window
                .expect("focused window")
                .content_type,
            "none"
        );

        let root = fixture.state.window_root_surface(fixture.window).unwrap();
        fixture
            .state
            .objects
            .get_mut(root.object_id())
            .downcast_mut::<WlSurface>()
            .unwrap()
            .test_set_committed_content_type(
                crate::wayland_objects::wp_content_type_v1::ContentType::Game,
            );
        assert_eq!(
            build(&fixture.state)
                .focused_window
                .expect("focused window")
                .content_type,
            "game"
        );
    }

    #[test]
    fn focused_window_reports_the_sandbox_of_its_client() {
        let mut fixture = mapped_window("nvim — ~/src", "Alacritty");
        assert!(build(&fixture.state)
            .focused_window
            .expect("focused window")
            .sandbox
            .is_none());

        let metadata = std::rc::Rc::new(crate::security_context::SecurityContextMetadata {
            sandbox_engine: Some("org.flatpak".to_string()),
            app_id: Some("org.example.App".to_string()),
            instance_id: None,
        });
        fixture
            .state
            .set_client_security_context(crate::clients::ClientId::from_raw(1), Some(metadata));
        let sandbox = build(&fixture.state)
            .focused_window
            .expect("focused window")
            .sandbox
            .expect("sandbox of the focused window");
        assert_eq!(sandbox.engine.as_deref(), Some("org.flatpak"));
        assert_eq!(sandbox.app_id.as_deref(), Some("org.example.App"));
        assert_eq!(sandbox.instance_id, None);
    }

    struct Fixture {
        state: State,
        dispatcher: Dispatcher,
        window: WindowId,
        _client: Client,
    }

    fn insert_named_output(state: &mut State, name: &str) -> crate::state::OutputId {
        let backend = BackendOutputRef::new(DrmId::from(0usize));
        let mut output = test_output(backend, 1, 10, 20, 2560, 1440, name);
        output.make = "Dell".to_string();
        output.model = "U2723QE".to_string();
        output.description = "Dell Inc. U2723QE".to_string();
        state.insert_output(output)
    }

    fn mapped_window(title: &str, app_id: &str) -> Fixture {
        let mut state = state_for_tests();
        insert_named_output(&mut state, "DP-1");
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let (window, root) = {
            let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
            let (root, _) = client.insert_object(
                &mut state,
                WlSurface::new(WlSurfaceId::from(20), client.client_id(), 6),
            );
            {
                let surface = root.ref_mut(&mut state);
                assert!(surface
                    .set_role(Role::XdgSurface, &mut client_dispatcher)
                    .is_ok());
            }
            state.register_root_surface(root);
            let xdg_surface_id = XdgSurfaceId::from(21);
            let (xdg_surface, _) = client.insert_object(
                &mut state,
                XdgSurface::new(
                    xdg_surface_id,
                    Resolved::new(
                        client.client_id(),
                        XdgWmBaseId::from(1),
                        ObjectId::from(1_000_000usize),
                    ),
                    root,
                    7,
                ),
            );
            root.ref_mut(&mut state).set_xdg_surface_impl(xdg_surface);
            client
                .dispatch_request_for_tests(
                    xdg_surface_id,
                    &mut state,
                    get_toplevel_request(xdg_surface_id, XdgToplevelId::from(22)),
                    &mut client_dispatcher,
                )
                .unwrap();
            let window = state.window_for_root(root).unwrap();
            let role = state.window_role_object(window).unwrap();
            state
                .objects
                .try_ref_object_mut::<XdgToplevel>(role)
                .unwrap()
                .test_set_identity(title, app_id);
            (window, root)
        };
        capture::map_window(&mut state, &mut dispatcher, window);
        state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(root));
        assert_eq!(state.focused_window(), Some(window));
        Fixture { state, dispatcher, window, _client: client }
    }

    #[test]
    fn a_workspace_outside_a_group_has_no_outputs_and_index_zero() {
        let mut state = state_for_tests();
        state.create_workspace(None, Some("loose".to_string()));
        let snapshot = build(&state);
        assert_eq!(snapshot.workspaces.len(), 1);
        let workspace = &snapshot.workspaces[0];
        assert_eq!(workspace.name, "loose");
        assert_eq!(workspace.index, 0);
        assert!(workspace.outputs.is_empty());
        assert!(workspace.coordinates.is_empty());
        assert!(!workspace.active);
    }

    fn pixmap(size: u32, scale: u32, byte: u8) -> crate::toplevel_icon::IconPixmap {
        let len = (size as usize)
            .saturating_mul(size as usize)
            .saturating_mul(4);
        crate::toplevel_icon::IconPixmap {
            size,
            scale,
            argb8888: vec![byte; len].into_boxed_slice(),
        }
    }

    fn install_icon(state: &mut State, window: WindowId, icon: crate::toplevel_icon::ToplevelIcon) {
        let role = state.window_role_object(window).unwrap();
        let toplevel = state
            .objects
            .try_ref_object_mut::<XdgToplevel>(role)
            .unwrap();
        toplevel.set_pending_icon(Some(std::rc::Rc::new(icon)));
        assert!(toplevel
            .take_pending_icon()
            .map(|icon| toplevel.set_icon(icon))
            .is_some());
    }

    #[test]
    fn window_icon_reports_an_unknown_window_and_selects_a_pixmap() {
        let mut fixture = mapped_window("nvim — ~/src", "Alacritty");
        let id = fixture.window.as_u64();
        assert_eq!(window_icon(&fixture.state, id + 1, 32, 1), Err("no such window".to_string()));

        let empty = window_icon(&fixture.state, id, 32, 1).unwrap();
        assert_eq!(empty.id, id);
        assert_eq!(empty.name, None);
        assert_eq!(empty.size, None);
        assert_eq!(empty.scale, None);
        assert_eq!(empty.data, None);
        assert_eq!(empty.format, "argb8888_premultiplied");

        install_icon(
            &mut fixture.state,
            fixture.window,
            crate::toplevel_icon::ToplevelIcon {
                name: Some("firefox".to_string()),
                pixmaps: vec![],
            },
        );
        let named = window_icon(&fixture.state, id, 32, 1).unwrap();
        assert_eq!(named.name.as_deref(), Some("firefox"));
        assert_eq!(named.size, None);
        assert_eq!(named.scale, None);
        assert_eq!(named.data, None);

        install_icon(
            &mut fixture.state,
            fixture.window,
            crate::toplevel_icon::ToplevelIcon {
                name: Some("firefox".to_string()),
                pixmaps: vec![pixmap(1, 1, 1), pixmap(4, 1, 4)],
            },
        );
        let exact = window_icon(&fixture.state, id, 1, 1).unwrap();
        assert_eq!(exact.size, Some(1));
        assert_eq!(exact.scale, Some(1));
        assert_eq!(proto::base64_decode(exact.data.as_deref().unwrap()), Ok(vec![1, 1, 1, 1]));
        let larger = window_icon(&fixture.state, id, 2, 1).unwrap();
        assert_eq!(larger.size, Some(4));
        assert_eq!(larger.scale, Some(1));
        assert_eq!(
            proto::base64_decode(larger.data.as_deref().unwrap())
                .unwrap()
                .len(),
            4 * 4 * 4
        );
        assert!(proto::base64_decode(larger.data.as_deref().unwrap())
            .unwrap()
            .iter()
            .all(|byte| *byte == 4));

        let summary = fixture
            .state
            .toplevel(fixture.window)
            .unwrap()
            .icon()
            .unwrap()
            .summary();
        capture::note_window_metadata(
            &mut fixture.state,
            &mut fixture.dispatcher,
            fixture.window,
            None,
            None,
            Some(summary),
        );
        let listed = build(&fixture.state).focused_window.unwrap().icon.unwrap();
        assert_eq!(listed.name.as_deref(), Some("firefox"));
        assert_eq!(
            listed.sizes,
            vec![proto::IconSize { size: 1, scale: 1 }, proto::IconSize { size: 4, scale: 1 }]
        );
    }

    #[test]
    fn seats_lists_devices_on_their_seat() {
        let mut state = state_for_tests();
        let seat1 = state.seats.insert_test_seat("seat1");
        state.inputs.insert(crate::libinput::Input::test_new(
            crate::config::InputDeviceInfo {
                name: "Mouse".into(),
                sysname: "event3".into(),
                id_path: None,
            },
            true,
            false,
            seat1,
        ));
        let listed = seats(&state);
        let seat = listed
            .iter()
            .find(|seat| seat.name == "seat1")
            .expect("seat1 is listed");
        assert_eq!(
            seat.devices,
            vec![proto::InputDevice {
                name: "Mouse".into(),
                sysname: "event3".into(),
                id_path: None,
                pointer: true,
                keyboard: false,
            }]
        );
        assert!(listed
            .iter()
            .any(|seat| seat.name == "seat0" && seat.devices.is_empty()));
    }

    #[test]
    fn focused_window_reports_output_local_rect_relative_to_output_origin() {
        let mut fixture = mapped_window("nvim — ~/src", "Alacritty");
        let root = fixture.state.window_root_surface(fixture.window).unwrap();
        {
            let surface = fixture
                .state
                .objects
                .try_ref_object_mut::<WlSurface>(root.object_id())
                .unwrap();
            surface.test_map(ObjectId::from(0usize), 0, 0, 640, 480);
            surface.set_root_position(50, 80);
        }
        fixture.state.mark_root_geometry_dirty(root);

        let win = build(&fixture.state)
            .focused_window
            .expect("focused window");
        assert_eq!(win.rect, Some(proto::WindowRect { x: 40, y: 60, width: 640, height: 480 }));
    }

    #[test]
    fn xwayland_role_window_reports_xwayland_true_and_wayland_reports_false() {
        let wayland = mapped_window("nvim — ~/src", "Alacritty");
        let wayland_snapshot = build(&wayland.state);
        assert!(
            !wayland_snapshot
                .focused_window
                .expect("focused wayland window")
                .xwayland
        );
        assert!(!wayland_snapshot.windows[0].xwayland);

        let mut state = state_for_tests();
        insert_named_output(&mut state, "DP-1");
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let (root, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(30), client.client_id(), 6),
        );
        assert!(root.ref_mut(&mut state).assign_xwayland_role());
        state.register_root_surface(root);
        let xdg_surface_id = XdgSurfaceId::from(31);
        let xdg_surface =
            Resolved::new(client.client_id(), xdg_surface_id, ObjectId::from(1_000_001usize));
        let window = state.allocate_window_id();
        let (toplevel, _) = client.insert_object(
            &mut state,
            XdgToplevel::new(XdgToplevelId::from(32), xdg_surface, 7, window),
        );
        state.insert_window(window, root, toplevel.object_id());
        state
            .objects
            .try_ref_object_mut::<XdgToplevel>(toplevel.object_id())
            .unwrap()
            .test_set_identity("xterm", "XTerm");
        capture::map_window(&mut state, &mut dispatcher, window);
        state.seats.seat0.keyboard_focus = Some(SurfaceFocus::new(root));

        let xw_snapshot = build(&state);
        assert!(
            xw_snapshot
                .focused_window
                .expect("focused xwayland window")
                .xwayland
        );
        assert_eq!(xw_snapshot.windows.len(), 1);
        assert!(xw_snapshot.windows[0].xwayland);
    }

    #[test]
    fn output_snapshot_populates_modes_and_preferred_flag() {
        let mut state = state_for_tests();
        let output_id = insert_named_output(&mut state, "DP-1");
        let preferred =
            crate::state::OutputMode { width: 2560, height: 1440, refresh_millihz: 239_960 };
        let secondary =
            crate::state::OutputMode { width: 1920, height: 1080, refresh_millihz: 60_000 };
        {
            let stored = state.outputs.try_get_mut(output_id).unwrap();
            stored.preferred_mode = Some(preferred.clone());
            stored.management.modes = vec![preferred, secondary];
        }

        let snapshot = build(&state);
        assert_eq!(snapshot.outputs.len(), 1);
        assert_eq!(
            snapshot.outputs[0].modes,
            vec![
                proto::OutputModeInfo {
                    width: 2560,
                    height: 1440,
                    refresh_mhz: 239_960,
                    preferred: true,
                },
                proto::OutputModeInfo {
                    width: 1920,
                    height: 1080,
                    refresh_mhz: 60_000,
                    preferred: false,
                },
            ]
        );
    }

    #[test]
    fn output_supersample_ipc_snapshot_populates_label() {
        let mut state = state_for_tests();
        let output_id = insert_named_output(&mut state, "DP-1");
        let snapshot_off = build(&state);
        assert_eq!(snapshot_off.outputs[0].supersample, None);

        {
            let stored = state.outputs.try_get_mut(output_id).unwrap();
            stored.current_mode =
                crate::state::OutputMode { width: 3840, height: 2160, refresh_millihz: 60_000 };
            stored.active_supersample = Some(crate::state::ActiveSupersample {
                mode: crate::state::ActiveSupersampleMode::HwKms,
                render_width: 5120,
                render_height: 2880,
            });
        }
        let snapshot_on = build(&state);
        assert_eq!(
            snapshot_on.outputs[0].supersample.as_deref(),
            Some("hw-kms (5120x2880 -> 3840x2160)")
        );
    }

    #[test]
    fn workspace_snapshot_reports_monocle_state_index_and_count() {
        let mut fixture = mapped_window("One", "App1");
        let workspace_id = fixture
            .state
            .managed_window_state(fixture.window)
            .unwrap()
            .workspace_id;

        let off = build(&fixture.state);
        let ws_off = off
            .workspaces
            .iter()
            .find(|ws| ws.active)
            .expect("active workspace");
        assert!(!ws_off.monocle);
        assert_eq!(ws_off.monocle_index, 0);
        assert_eq!(ws_off.monocle_count, 0);

        let (mut client, mut wl_dispatcher) = test_client_and_dispatcher(2);
        let w2 = {
            let mut client_dispatcher = client.test_dispatcher(&mut wl_dispatcher);
            let (root, _) = client.insert_object(
                &mut fixture.state,
                WlSurface::new(WlSurfaceId::from(40), client.client_id(), 6),
            );
            root.ref_mut(&mut fixture.state)
                .set_role(Role::XdgSurface, &mut client_dispatcher)
                .unwrap();
            fixture.state.register_root_surface(root);
            let xdg_surface_id = XdgSurfaceId::from(41);
            let (xdg_surface, _) = client.insert_object(
                &mut fixture.state,
                XdgSurface::new(
                    xdg_surface_id,
                    Resolved::new(
                        client.client_id(),
                        XdgWmBaseId::from(2),
                        ObjectId::from(2_000_000usize),
                    ),
                    root,
                    7,
                ),
            );
            root.ref_mut(&mut fixture.state)
                .set_xdg_surface_impl(xdg_surface);
            client
                .dispatch_request_for_tests(
                    xdg_surface_id,
                    &mut fixture.state,
                    get_toplevel_request(xdg_surface_id, XdgToplevelId::from(42)),
                    &mut client_dispatcher,
                )
                .unwrap();
            let window = fixture.state.window_for_root(root).unwrap();
            let role = fixture.state.window_role_object(window).unwrap();
            fixture
                .state
                .objects
                .try_ref_object_mut::<XdgToplevel>(role)
                .unwrap()
                .test_set_identity("Two", "App2");
            window
        };
        capture::map_window(&mut fixture.state, &mut wl_dispatcher, w2);

        for window in [fixture.window, w2] {
            let root = fixture.state.window_root_surface(window).unwrap();
            fixture
                .state
                .objects
                .try_ref_object_mut::<WlSurface>(root.object_id())
                .unwrap()
                .test_map(ObjectId::from(0usize), 0, 0, 100, 100);
            fixture
                .state
                .managed_window_state_mut(window)
                .unwrap()
                .mapped = true;
        }

        {
            let ws = fixture.state.workspaces.try_get_mut(workspace_id).unwrap();
            ws.layout.insert_tiled(fixture.window);
            ws.layout.insert_tiled(w2);
            ws.layout.set_monocle(true);
            ws.layout.set_monocle_window(Some(w2));
        }
        let on = build(&fixture.state);
        let ws_on = on
            .workspaces
            .iter()
            .find(|ws| ws.active)
            .expect("active workspace");
        assert!(ws_on.monocle);
        assert_eq!(ws_on.monocle_index, 2);
        assert_eq!(ws_on.monocle_count, 2);

        // Empty workspace in monocle mode reports monocle=true, index=0, count=0.
        let second_ws = fixture
            .state
            .workspaces
            .iter()
            .map(|(id, _)| id)
            .find(|&id| id != workspace_id)
            .unwrap();
        fixture
            .state
            .workspaces
            .try_get_mut(second_ws)
            .unwrap()
            .layout
            .set_monocle(true);
        let empty_mono = build(&fixture.state);
        let empty_ws = empty_mono
            .workspaces
            .iter()
            .find(|ws| ws.id == fixture.state.workspaces[second_ws].stable_id)
            .unwrap();
        assert!(empty_ws.monocle);
        assert_eq!(empty_ws.monocle_index, 0);
        assert_eq!(empty_ws.monocle_count, 0);
    }
}
