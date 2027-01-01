use std::{collections::HashMap, sync::Arc, time::Instant};

use {
    tema_dbus::{
        bus::{self, NameOwnerChanged},
        connection::{CallResult, DbusAction, DbusConnectionId},
        wire::{Message, Value},
    },
    tema_runner::{Dispatcher, Model, ModelAction, ModelFailure, Redispatcher},
};

use {
    super::{
        session_worker::{SessionState, DBUS_CALL_TIMEOUT},
        update_snapshot,
    },
    crate::mpris::{
        apply_mpris_properties, extract_mpris_position, player_display_name, MediaCommand,
        MediaPlayerSummary, MediaState, PlaybackStatus, MPRIS_PATH, MPRIS_PLAYER_IFACE,
        MPRIS_PREFIX,
    },
};

const PROPERTIES_IFACE: &str = "org.freedesktop.DBus.Properties";

pub(super) fn assemble_selected_mpris_state(
    mut candidates: Vec<MediaState>,
    preferred: Option<&str>,
) -> MediaState {
    if candidates.is_empty() {
        return MediaState::default();
    }

    let mut players: Vec<MediaPlayerSummary> = candidates
        .iter()
        .map(|c| {
            let bus_name = c.player_name.clone().unwrap_or_default();
            MediaPlayerSummary {
                display_name: player_display_name(&bus_name),
                bus_name,
                status: c.status,
                title: c.title.clone(),
            }
        })
        .collect();
    players.sort_by(|a, b| {
        (a.status != PlaybackStatus::Playing, &a.display_name, &a.bus_name).cmp(&(
            b.status != PlaybackStatus::Playing,
            &b.display_name,
            &b.bus_name,
        ))
    });

    let preferred_idx = preferred.and_then(|pref| {
        candidates
            .iter()
            .position(|c| c.player_name.as_deref() == Some(pref))
    });
    let selected_idx = preferred_idx.unwrap_or_else(|| {
        let top_bus = &players[0].bus_name;
        candidates
            .iter()
            .position(|c| c.player_name.as_deref() == Some(top_bus.as_str()))
            .unwrap_or(0)
    });

    let mut state = candidates.swap_remove(selected_idx);
    state.players = players;
    state
}

#[derive(Debug)]
pub(super) enum MprisAction {
    Start,
    Command(MediaCommand),
    NameOwnerChanged(NameOwnerChanged),
    PropertiesChanged(Arc<Message>),
    ListNamesReply { gen: u64, result: CallResult },
    CandidatePropsReply { gen: u64, bus_name: String, result: CallResult },
    CandidatePosFallbackReply { gen: u64, bus_name: String, result: CallResult },
    RefreshPositionReply { bus_name: String, result: CallResult },
    ControlMethodReply { bus_name: String, result: CallResult },
    SeekReply { bus_name: String, pos_us: u64, result: CallResult },
    MatchRuleReply(CallResult),
    Stop,
}

impl ModelAction for MprisAction {}

enum CandidateSlot {
    WaitingProps,
    WaitingPosition(MediaState),
    Ready(MediaState),
}

#[derive(Default)]
pub(super) struct MprisModel {
    preferred_player: Option<String>,
    active_match_rule: Option<String>,
    discovery_gen: u64,
    pending_candidates: HashMap<String, CandidateSlot>,
}

impl Model for MprisModel {
    type State = SessionState;
    type Action = MprisAction;
    const START: Option<Self::Action> = Some(MprisAction::Start);
    const STOP: Option<Self::Action> = Some(MprisAction::Stop);

    fn process(
        &mut self,
        state: &mut SessionState,
        action: Self::Action,
        dispatcher: &mut Dispatcher<SessionState>,
    ) -> Result<(), ModelFailure> {
        match action {
            MprisAction::Start => {
                if let Some(conn_id) = state.session_conn_id() {
                    self.start(conn_id, dispatcher);
                }
            }
            MprisAction::Command(cmd) => {
                if let Some(conn_id) = state.session_conn_id() {
                    self.handle_command(state, conn_id, dispatcher, cmd);
                }
            }
            MprisAction::NameOwnerChanged(noc) => {
                if let Some(conn_id) = state.session_conn_id() {
                    self.handle_name_owner_changed(conn_id, dispatcher, &noc);
                }
            }
            MprisAction::PropertiesChanged(msg) => {
                if let Some(conn_id) = state.session_conn_id() {
                    self.handle_properties_changed(state, conn_id, dispatcher, &msg);
                }
            }
            MprisAction::Stop => {}
            other => {
                if let Some(conn_id) = state.session_conn_id() {
                    self.handle_action(state, conn_id, dispatcher, other);
                }
            }
        }
        Ok(())
    }
}

fn properties_changed_match_rule(player: &str) -> String {
    format!(
        "type='signal',sender='{player}',path='{MPRIS_PATH}',interface='{PROPERTIES_IFACE}',member='PropertiesChanged'"
    )
}

fn is_valid_object_path(path: &str) -> bool {
    if path == "/" {
        return true;
    }
    path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains("//")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
}

fn decode_props_array(val: &Value) -> Option<Vec<(&str, &Value)>> {
    let Value::Array { elem_sig, items } = val else {
        return None;
    };
    if elem_sig != "{sv}" {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Value::DictEntry(key, val) = item else {
            return None;
        };
        let Value::String(k) = key.as_ref() else {
            return None;
        };
        let inner = match val.as_ref() {
            Value::Variant(v) => v.as_ref(),
            other => other,
        };
        out.push((k.as_str(), inner));
    }
    Some(out)
}

fn dispatch_match_call(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    msg: Message,
) {
    dispatcher.dispatch_to(
        conn_id,
        DbusAction::Call {
            msg,
            fds: Vec::new(),
            timeout: DBUS_CALL_TIMEOUT,
            dispatch_to: Redispatcher::to::<MprisModel>(MprisAction::MatchRuleReply),
        },
    );
}

fn refresh_position(
    conn_id: DbusConnectionId<SessionState>,
    dispatcher: &mut Dispatcher<SessionState>,
    bus_name: &str,
) {
    let target = bus_name.to_owned();
    let msg = Message::property_get(bus_name, MPRIS_PATH, MPRIS_PLAYER_IFACE, "Position");
    dispatcher.dispatch_to(
        conn_id,
        DbusAction::Call {
            msg,
            fds: Vec::new(),
            timeout: DBUS_CALL_TIMEOUT,
            dispatch_to: Redispatcher::to::<MprisModel>(move |result| {
                MprisAction::RefreshPositionReply { bus_name: target.clone(), result }
            }),
        },
    );
}

impl MprisModel {
    pub(super) fn start(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        self.start_discovery(conn_id, dispatcher);
    }

    fn start_discovery(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        self.discovery_gen = self.discovery_gen.wrapping_add(1);
        let gen = self.discovery_gen;
        self.pending_candidates.clear();
        dispatcher.dispatch_to(
            conn_id,
            DbusAction::Call {
                msg: bus::list_names(),
                fds: Vec::new(),
                timeout: DBUS_CALL_TIMEOUT,
                dispatch_to: Redispatcher::to::<MprisModel>(move |result| {
                    MprisAction::ListNamesReply { gen, result }
                }),
            },
        );
    }

    fn try_finalize_discovery(
        &mut self,
        state: &SessionState,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        if !self
            .pending_candidates
            .values()
            .all(|slot| matches!(slot, CandidateSlot::Ready(_)))
        {
            return;
        }

        let candidates: Vec<MediaState> = self
            .pending_candidates
            .drain()
            .filter_map(|(_, slot)| match slot {
                CandidateSlot::Ready(media) => Some(media),
                CandidateSlot::WaitingProps | CandidateSlot::WaitingPosition(_) => None,
            })
            .collect();

        let new_media = assemble_selected_mpris_state(candidates, self.preferred_player.as_deref());
        if new_media.player_name.as_deref() != self.preferred_player.as_deref() {
            self.preferred_player = None;
        }

        let new_rule = new_media
            .player_name
            .as_deref()
            .map(properties_changed_match_rule);
        if new_rule != self.active_match_rule {
            if let Some(old_rule) = self.active_match_rule.take() {
                dispatch_match_call(conn_id, dispatcher, bus::remove_match(&old_rule));
            }
            if let Some(ref rule) = new_rule {
                dispatch_match_call(conn_id, dispatcher, bus::add_match(rule));
            }
            self.active_match_rule = new_rule;
        }

        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            if snap.media != new_media {
                snap.media = new_media;
                true
            } else {
                false
            }
        });
    }

    pub(super) fn handle_command(
        &mut self,
        state: &SessionState,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        cmd: MediaCommand,
    ) {
        if let MediaCommand::SelectPlayer(bus_name) = cmd {
            self.preferred_player = Some(bus_name);
            self.start_discovery(conn_id, dispatcher);
            return;
        }

        let (player_name, track_id, interp_pos_us, length_us) = {
            let guard = state
                .snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                guard.media.player_name.clone(),
                guard.media.track_id.clone(),
                guard.media.interpolated_position_us(Instant::now()),
                guard.media.length_us,
            )
        };
        let Some(player) = player_name else {
            return;
        };

        match cmd {
            MediaCommand::PlayPause | MediaCommand::Next | MediaCommand::Previous => {
                if let Some(method) = cmd.dbus_method() {
                    let msg = Message::method_call(
                        player.clone(),
                        MPRIS_PATH,
                        MPRIS_PLAYER_IFACE,
                        method,
                    );
                    dispatcher.dispatch_to(
                        conn_id,
                        DbusAction::Call {
                            msg,
                            fds: Vec::new(),
                            timeout: DBUS_CALL_TIMEOUT,
                            dispatch_to: Redispatcher::to::<MprisModel>(move |result| {
                                MprisAction::ControlMethodReply { bus_name: player.clone(), result }
                            }),
                        },
                    );
                }
            }
            MediaCommand::SetPosition(pos_us) => {
                let clamped_pos_us = match length_us {
                    Some(len) => pos_us.min(len),
                    None => pos_us,
                };
                let pos_i64 = i64::try_from(clamped_pos_us).unwrap_or(i64::MAX);
                let msg = match track_id.filter(|p| is_valid_object_path(p)) {
                    Some(valid_track_id) => Message::method_call(
                        player.clone(),
                        MPRIS_PATH,
                        MPRIS_PLAYER_IFACE,
                        "SetPosition",
                    )
                    .arg(Value::ObjectPath(valid_track_id))
                    .arg(Value::Int64(pos_i64)),
                    None => {
                        let cur_i64 = i64::try_from(interp_pos_us).unwrap_or(i64::MAX);
                        let delta = pos_i64.saturating_sub(cur_i64);
                        Message::method_call(player.clone(), MPRIS_PATH, MPRIS_PLAYER_IFACE, "Seek")
                            .arg(Value::Int64(delta))
                    }
                };
                dispatcher.dispatch_to(
                    conn_id,
                    DbusAction::Call {
                        msg,
                        fds: Vec::new(),
                        timeout: DBUS_CALL_TIMEOUT,
                        dispatch_to: Redispatcher::to::<MprisModel>(move |result| {
                            MprisAction::SeekReply {
                                bus_name: player.clone(),
                                pos_us: clamped_pos_us,
                                result,
                            }
                        }),
                    },
                );
            }
            MediaCommand::RefreshPosition => {
                refresh_position(conn_id, dispatcher, &player);
            }
            MediaCommand::SelectPlayer(_) => {}
        }
    }

    pub(super) fn handle_action(
        &mut self,
        state: &SessionState,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        action: MprisAction,
    ) {
        match action {
            MprisAction::ListNamesReply { gen, result } => {
                if gen != self.discovery_gen {
                    return;
                }
                let names = match result {
                    Ok(reply) => match bus::decode_string_array_reply(&reply.msg) {
                        Ok(names) => names,
                        Err(err) => {
                            log::debug!("dbus ListNames decode failed: {err}");
                            Vec::new()
                        }
                    },
                    Err(err) => {
                        log::debug!("dbus ListNames failed: {err}");
                        Vec::new()
                    }
                };

                self.pending_candidates.clear();
                let mpris_names: Vec<String> = names
                    .into_iter()
                    .filter(|n| n.starts_with(MPRIS_PREFIX))
                    .collect();

                if mpris_names.is_empty() {
                    self.try_finalize_discovery(state, conn_id, dispatcher);
                    return;
                }

                for bus_name in mpris_names {
                    if self
                        .pending_candidates
                        .insert(bus_name.clone(), CandidateSlot::WaitingProps)
                        .is_some()
                    {
                        continue;
                    }
                    let msg = Message::method_call(
                        bus_name.clone(),
                        MPRIS_PATH,
                        PROPERTIES_IFACE,
                        "GetAll",
                    )
                    .arg(MPRIS_PLAYER_IFACE);
                    dispatcher.dispatch_to(
                        conn_id,
                        DbusAction::Call {
                            msg,
                            fds: Vec::new(),
                            timeout: DBUS_CALL_TIMEOUT,
                            dispatch_to: Redispatcher::to::<MprisModel>(move |result| {
                                MprisAction::CandidatePropsReply {
                                    gen,
                                    bus_name: bus_name.clone(),
                                    result,
                                }
                            }),
                        },
                    );
                }
            }
            MprisAction::CandidatePropsReply { gen, bus_name, result } => {
                if gen != self.discovery_gen {
                    return;
                }
                if !matches!(
                    self.pending_candidates.get(&bus_name),
                    Some(CandidateSlot::WaitingProps)
                ) {
                    return;
                }

                let reply_msg = match result {
                    Ok(reply) => reply,
                    Err(err) => {
                        log::debug!("mpris GetAll on {bus_name} failed: {err}");
                        self.pending_candidates.remove(&bus_name);
                        self.try_finalize_discovery(state, conn_id, dispatcher);
                        return;
                    }
                };

                let Some(props) = (match reply_msg.msg.body() {
                    [arr] => decode_props_array(arr),
                    _ => None,
                }) else {
                    self.pending_candidates.remove(&bus_name);
                    self.try_finalize_discovery(state, conn_id, dispatcher);
                    return;
                };

                let has_position = props.iter().any(|(k, _)| *k == "Position");
                let mut candidate_state =
                    MediaState { player_name: Some(bus_name.clone()), ..MediaState::default() };
                apply_mpris_properties(&mut candidate_state, props);

                if has_position {
                    candidate_state.position_sampled_at = Some(Instant::now());
                    self.pending_candidates
                        .insert(bus_name, CandidateSlot::Ready(candidate_state));
                    self.try_finalize_discovery(state, conn_id, dispatcher);
                } else {
                    self.pending_candidates
                        .insert(bus_name.clone(), CandidateSlot::WaitingPosition(candidate_state));
                    let msg = Message::property_get(
                        bus_name.clone(),
                        MPRIS_PATH,
                        MPRIS_PLAYER_IFACE,
                        "Position",
                    );
                    dispatcher.dispatch_to(
                        conn_id,
                        DbusAction::Call {
                            msg,
                            fds: Vec::new(),
                            timeout: DBUS_CALL_TIMEOUT,
                            dispatch_to: Redispatcher::to::<MprisModel>(move |result| {
                                MprisAction::CandidatePosFallbackReply {
                                    gen,
                                    bus_name: bus_name.clone(),
                                    result,
                                }
                            }),
                        },
                    );
                }
            }
            MprisAction::CandidatePosFallbackReply { gen, bus_name, result } => {
                if gen != self.discovery_gen {
                    return;
                }
                let Some(CandidateSlot::WaitingPosition(mut candidate_state)) =
                    self.pending_candidates.remove(&bus_name)
                else {
                    return;
                };
                if let Ok(reply) = result {
                    if let [val] = reply.msg.body() {
                        if let Some(pos_us) = extract_mpris_position(val) {
                            candidate_state.position_us = pos_us;
                        }
                    }
                }
                candidate_state.position_sampled_at = Some(Instant::now());
                self.pending_candidates
                    .insert(bus_name, CandidateSlot::Ready(candidate_state));
                self.try_finalize_discovery(state, conn_id, dispatcher);
            }
            MprisAction::RefreshPositionReply { bus_name, result } => {
                if let Ok(reply) = result {
                    if let [val] = reply.msg.body() {
                        if let Some(pos_us) = extract_mpris_position(val) {
                            let now = Instant::now();
                            update_snapshot(
                                &state.snapshot,
                                state.wakeup_write_fd.as_deref(),
                                |snap| {
                                    if snap.media.player_name.as_deref() == Some(bus_name.as_str())
                                    {
                                        snap.media.position_us = pos_us;
                                        snap.media.position_sampled_at = Some(now);
                                        true
                                    } else {
                                        false
                                    }
                                },
                            );
                        }
                    }
                }
            }
            MprisAction::ControlMethodReply { bus_name, result } => match result {
                Ok(_) => refresh_position(conn_id, dispatcher, &bus_name),
                Err(err) => log::debug!("mpris control method on {bus_name} failed: {err}"),
            },
            MprisAction::SeekReply { bus_name, pos_us, result } => match result {
                Ok(_) => {
                    let now = Instant::now();
                    update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
                        if snap.media.player_name.as_deref() == Some(bus_name.as_str()) {
                            snap.media.position_us = pos_us;
                            snap.media.position_sampled_at = Some(now);
                            true
                        } else {
                            false
                        }
                    });
                }
                Err(err) => log::debug!("mpris seek on {bus_name} failed: {err}"),
            },
            MprisAction::MatchRuleReply(result) => {
                if let Err(err) = result {
                    log::debug!("mpris match rule update failed: {err}");
                }
            }
            MprisAction::Start
            | MprisAction::Command(_)
            | MprisAction::NameOwnerChanged(_)
            | MprisAction::PropertiesChanged(_)
            | MprisAction::Stop => {}
        }
    }

    pub(super) fn handle_name_owner_changed(
        &mut self,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        noc: &NameOwnerChanged,
    ) {
        if !noc.name.starts_with(MPRIS_PREFIX) {
            return;
        }
        if noc.new_owner.is_empty() && self.preferred_player.as_deref() == Some(noc.name.as_str()) {
            self.preferred_player = None;
        }
        self.start_discovery(conn_id, dispatcher);
    }

    pub(super) fn handle_properties_changed(
        &mut self,
        state: &SessionState,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
        msg: &Message,
    ) {
        if msg.path() != Some(MPRIS_PATH) {
            return;
        }
        let [Value::String(iface), changed_val, ..] = msg.body() else {
            return;
        };
        if iface != MPRIS_PLAYER_IFACE {
            return;
        }
        let Some(changed_props) = decode_props_array(changed_val) else {
            return;
        };

        let metadata_changed = changed_props.iter().any(|(k, _)| *k == "Metadata");
        let position_in_signal = changed_props.iter().any(|(k, _)| *k == "Position");
        let mut active_player_for_pos: Option<String> = None;

        update_snapshot(&state.snapshot, state.wakeup_write_fd.as_deref(), |snap| {
            if snap.media.player_name.is_none() {
                return false;
            }
            let now = Instant::now();
            let old_status = snap.media.status;
            let old_title = snap.media.title.clone();
            let old_interp_pos = snap.media.interpolated_position_us(now);

            let mut changed = apply_mpris_properties(&mut snap.media, changed_props);

            if !position_in_signal && !metadata_changed && snap.media.status != old_status {
                if old_status == PlaybackStatus::Playing
                    && snap.media.status == PlaybackStatus::Paused
                {
                    snap.media.position_us = old_interp_pos;
                    snap.media.position_sampled_at = Some(now);
                    changed = true;
                } else if snap.media.status == PlaybackStatus::Playing {
                    snap.media.position_sampled_at = Some(now);
                    changed = true;
                }
            }

            if snap.media.status != old_status || snap.media.title != old_title {
                if let Some(active_name) = snap.media.player_name.as_deref() {
                    if let Some(entry) = snap
                        .media
                        .players
                        .iter_mut()
                        .find(|p| p.bus_name == active_name)
                    {
                        entry.status = snap.media.status;
                        entry.title = snap.media.title.clone();
                        changed = true;
                    }
                }
            }

            let transitioned = snap.media.status != old_status
                && matches!(snap.media.status, PlaybackStatus::Playing | PlaybackStatus::Paused);
            if !position_in_signal && (transitioned || metadata_changed) {
                active_player_for_pos = snap.media.player_name.clone();
            }

            changed
        });

        if let Some(player) = active_player_for_pos {
            refresh_position(conn_id, dispatcher, &player);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Read, sync::Arc, time::Duration};

    use tema_dbus::{bus::DBUS_INTERFACE, ReceivedMessage};

    use {
        super::*,
        crate::dbus::{
            create_wakeup_pipe, new_shared_snapshot, with_snapshot_mut_for_test, DbusSnapshot,
        },
    };

    struct DispatchedCall {
        msg: Message,
        dispatch_to: Redispatcher<CallResult>,
    }

    fn take_calls(
        dispatcher: &mut Dispatcher<SessionState>,
        conn_id: DbusConnectionId<SessionState>,
    ) -> Vec<DispatchedCall> {
        dispatcher
            .test_take_actions_for::<DbusAction, _>(conn_id)
            .into_iter()
            .map(|action| match action {
                DbusAction::Call { msg, dispatch_to, .. } => DispatchedCall { msg, dispatch_to },
                other => panic!("unexpected DbusAction: {:?}", std::mem::discriminant(&other)),
            })
            .collect()
    }

    fn drain_mpris_actions(
        mgr: &mut MprisModel,
        state: &SessionState,
        conn_id: DbusConnectionId<SessionState>,
        dispatcher: &mut Dispatcher<SessionState>,
    ) {
        for mpris_action in dispatcher.test_take_queued_actions::<MprisAction>() {
            mgr.handle_action(state, conn_id, dispatcher, mpris_action);
        }
    }

    fn ok_reply(body: Vec<Value>) -> CallResult {
        let mut msg = Message::method_return(1, Some(":1.50".to_string()));
        msg.body = body;
        Ok(ReceivedMessage { msg, fds: Vec::new() })
    }

    #[test]
    fn mpris_discovery_fans_out_concurrently_and_ignores_stale_generation() {
        let conn_id = DbusConnectionId::<SessionState>::new(1);
        let (read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let state = SessionState::new_for_test(
            new_shared_snapshot(DbusSnapshot::default()),
            Some(Arc::new(write_fd)),
        );
        let mut dispatcher = Dispatcher::default();
        let mut mgr = MprisModel::default();

        // Gen 1: start discovery -> ListNames.
        mgr.start(conn_id, &mut dispatcher);
        let mut calls = take_calls(&mut dispatcher, conn_id);
        assert_eq!(calls.len(), 1);
        let list_call_1 = calls.pop().unwrap();
        assert_eq!(list_call_1.msg.member(), Some("ListNames"));

        dispatcher.redispatch_to(
            list_call_1.dispatch_to,
            ok_reply(vec![Value::string_array(vec![
                "org.freedesktop.Notifications".to_string(),
                "org.mpris.MediaPlayer2.spotify".to_string(),
                "org.mpris.MediaPlayer2.mpv".to_string(),
            ])]),
        );
        drain_mpris_actions(&mut mgr, &state, conn_id, &mut dispatcher);

        // Concurrent GetAll fan-out for both MPRIS players (skipping non-MPRIS).
        let gen1_calls = take_calls(&mut dispatcher, conn_id);
        assert_eq!(gen1_calls.len(), 2);
        let mut gen1_by_dest: HashMap<String, Redispatcher<CallResult>> = gen1_calls
            .into_iter()
            .map(|c| {
                assert_eq!(c.msg.member(), Some("GetAll"));
                assert_eq!(c.msg.path(), Some(MPRIS_PATH));
                (c.msg.destination.unwrap(), c.dispatch_to)
            })
            .collect();
        assert!(gen1_by_dest.contains_key("org.mpris.MediaPlayer2.spotify"));
        assert!(gen1_by_dest.contains_key("org.mpris.MediaPlayer2.mpv"));

        // Bump generation via NameOwnerChanged before gen 1 replies arrive -> gen 2.
        mgr.handle_name_owner_changed(
            conn_id,
            &mut dispatcher,
            &NameOwnerChanged {
                name: "org.mpris.MediaPlayer2.mpv".to_string(),
                old_owner: String::new(),
                new_owner: ":1.88".to_string(),
            },
        );
        let mut calls = take_calls(&mut dispatcher, conn_id);
        assert_eq!(calls.len(), 1);
        let list_call_2 = calls.pop().unwrap();
        assert_eq!(list_call_2.msg.member(), Some("ListNames"));

        // Stale gen 1 GetAll reply must be completely ignored.
        let stale_spotify = gen1_by_dest
            .remove("org.mpris.MediaPlayer2.spotify")
            .unwrap();
        dispatcher.redispatch_to(
            stale_spotify,
            ok_reply(vec![Value::dict_sv(vec![
                ("PlaybackStatus".to_string(), Value::String("Playing".to_string())),
                ("Position".to_string(), Value::Int64(99_000_000)),
                (
                    "Metadata".to_string(),
                    Value::dict_sv(vec![(
                        "xesam:title".to_string(),
                        Value::String("Stale Track".to_string()),
                    )]),
                ),
            ])]),
        );
        drain_mpris_actions(&mut mgr, &state, conn_id, &mut dispatcher);
        assert!(take_calls(&mut dispatcher, conn_id).is_empty());
        assert_eq!(state.snapshot.lock().unwrap().media, MediaState::default());

        // Gen 2 ListNames returns mpv and spotify.
        dispatcher.redispatch_to(
            list_call_2.dispatch_to,
            ok_reply(vec![Value::string_array(vec![
                "org.mpris.MediaPlayer2.mpv".to_string(),
                "org.mpris.MediaPlayer2.spotify".to_string(),
            ])]),
        );
        drain_mpris_actions(&mut mgr, &state, conn_id, &mut dispatcher);

        let gen2_calls = take_calls(&mut dispatcher, conn_id);
        assert_eq!(gen2_calls.len(), 2);
        let mut gen2_by_dest: HashMap<String, Redispatcher<CallResult>> = gen2_calls
            .into_iter()
            .map(|c| (c.msg.destination.unwrap(), c.dispatch_to))
            .collect();

        // mpv replies without Position -> triggers Properties.Get("Position") fallback.
        dispatcher.redispatch_to(
            gen2_by_dest.remove("org.mpris.MediaPlayer2.mpv").unwrap(),
            ok_reply(vec![Value::dict_sv(vec![
                ("PlaybackStatus".to_string(), Value::String("Paused".to_string())),
                (
                    "Metadata".to_string(),
                    Value::dict_sv(vec![(
                        "xesam:title".to_string(),
                        Value::String("Clip".to_string()),
                    )]),
                ),
            ])]),
        );
        drain_mpris_actions(&mut mgr, &state, conn_id, &mut dispatcher);
        let mut pos_calls = take_calls(&mut dispatcher, conn_id);
        assert_eq!(pos_calls.len(), 1);
        let mpv_pos_call = pos_calls.pop().unwrap();
        assert_eq!(mpv_pos_call.msg.destination.as_deref(), Some("org.mpris.MediaPlayer2.mpv"));
        assert_eq!(mpv_pos_call.msg.member(), Some("Get"));

        // spotify replies with Position -> still waiting on mpv's Position fallback.
        dispatcher.redispatch_to(
            gen2_by_dest
                .remove("org.mpris.MediaPlayer2.spotify")
                .unwrap(),
            ok_reply(vec![Value::dict_sv(vec![
                ("PlaybackStatus".to_string(), Value::String("Playing".to_string())),
                ("Position".to_string(), Value::Int64(42_000_000)),
                (
                    "Metadata".to_string(),
                    Value::dict_sv(vec![(
                        "xesam:title".to_string(),
                        Value::String("Fresh Track".to_string()),
                    )]),
                ),
            ])]),
        );
        drain_mpris_actions(&mut mgr, &state, conn_id, &mut dispatcher);
        assert!(take_calls(&mut dispatcher, conn_id).is_empty());
        assert_eq!(state.snapshot.lock().unwrap().media.player_name, None);

        // mpv Position fallback arrives -> discovery finalizes, AddMatch dispatched, snapshot updated.
        dispatcher.redispatch_to(
            mpv_pos_call.dispatch_to,
            ok_reply(vec![Value::Variant(Box::new(Value::Int64(5_000_000)))]),
        );
        drain_mpris_actions(&mut mgr, &state, conn_id, &mut dispatcher);

        let match_calls = take_calls(&mut dispatcher, conn_id);
        assert_eq!(match_calls.len(), 1);
        assert_eq!(match_calls[0].msg.member(), Some("AddMatch"));
        assert_eq!(
            match_calls[0].msg.body(),
            &[Value::String(properties_changed_match_rule("org.mpris.MediaPlayer2.spotify"))]
        );

        let snap = state.snapshot.lock().unwrap();
        assert_eq!(snap.media.player_name.as_deref(), Some("org.mpris.MediaPlayer2.spotify"));
        assert_eq!(snap.media.title, "Fresh Track");
        assert_eq!(snap.media.position_us, 42_000_000);
        assert_eq!(snap.media.players.len(), 2);
        drop(snap);

        let mut wake_buf = [0u8; 8];
        let mut read_file = std::fs::File::from(read_fd);
        assert!(read_file.read(&mut wake_buf).unwrap() > 0);
    }

    #[test]
    fn mpris_properties_changed_updates_state_and_requests_position_refresh() {
        let conn_id = DbusConnectionId::<SessionState>::new(1);
        let (_read_fd, write_fd) = create_wakeup_pipe().unwrap();
        let snapshot = new_shared_snapshot(DbusSnapshot::default());
        with_snapshot_mut_for_test(&snapshot, |snap| {
            snap.media = MediaState {
                player_name: Some("org.mpris.MediaPlayer2.spotify".to_string()),
                title: "Song A".to_string(),
                status: PlaybackStatus::Playing,
                position_us: 10_000_000,
                position_sampled_at: Some(Instant::now() - Duration::from_secs(2)),
                players: vec![MediaPlayerSummary {
                    bus_name: "org.mpris.MediaPlayer2.spotify".to_string(),
                    display_name: "Spotify".to_string(),
                    status: PlaybackStatus::Playing,
                    title: "Song A".to_string(),
                }],
                ..MediaState::default()
            };
        });
        let state = SessionState::new_for_test(snapshot, Some(Arc::new(write_fd)));
        let mut dispatcher = Dispatcher::default();
        let mut mgr = MprisModel::default();

        // Transition Playing -> Paused without Position in signal: interpolates position & refreshes.
        let sig = Message::signal(MPRIS_PATH, PROPERTIES_IFACE, "PropertiesChanged")
            .with_sender(":1.42")
            .arg(MPRIS_PLAYER_IFACE)
            .arg(Value::dict_sv(vec![(
                "PlaybackStatus".to_string(),
                Value::String("Paused".to_string()),
            )]))
            .arg(Value::string_array(Vec::new()));
        mgr.handle_properties_changed(&state, conn_id, &mut dispatcher, &sig);

        {
            let snap = state.snapshot.lock().unwrap();
            assert_eq!(snap.media.status, PlaybackStatus::Paused);
            assert!(snap.media.position_us >= 12_000_000);
            assert_eq!(snap.media.players[0].status, PlaybackStatus::Paused);
        }

        let mut calls = take_calls(&mut dispatcher, conn_id);
        assert_eq!(calls.len(), 1);
        let refresh_call = calls.pop().unwrap();
        assert_eq!(refresh_call.msg.destination.as_deref(), Some("org.mpris.MediaPlayer2.spotify"));
        assert_eq!(refresh_call.msg.member(), Some("Get"));
        assert_eq!(
            refresh_call.msg.body(),
            &[Value::String(MPRIS_PLAYER_IFACE.to_string()), Value::String("Position".to_string()),]
        );

        dispatcher.redispatch_to(
            refresh_call.dispatch_to,
            ok_reply(vec![Value::Variant(Box::new(Value::Int64(12_345_000)))]),
        );
        drain_mpris_actions(&mut mgr, &state, conn_id, &mut dispatcher);
        assert_eq!(state.snapshot.lock().unwrap().media.position_us, 12_345_000);

        // Non-MPRIS path or interface (even with DBUS_INTERFACE) is ignored.
        let wrong_path = Message::signal("/other", PROPERTIES_IFACE, "PropertiesChanged")
            .arg(MPRIS_PLAYER_IFACE)
            .arg(Value::dict_sv(vec![("CanSeek".to_string(), Value::Boolean(true))]))
            .arg(Value::string_array(Vec::new()));
        mgr.handle_properties_changed(&state, conn_id, &mut dispatcher, &wrong_path);
        assert!(take_calls(&mut dispatcher, conn_id).is_empty());

        let wrong_iface = Message::signal(MPRIS_PATH, PROPERTIES_IFACE, "PropertiesChanged")
            .arg(DBUS_INTERFACE)
            .arg(Value::dict_sv(vec![("CanSeek".to_string(), Value::Boolean(true))]))
            .arg(Value::string_array(Vec::new()));
        mgr.handle_properties_changed(&state, conn_id, &mut dispatcher, &wrong_iface);
        assert!(!state.snapshot.lock().unwrap().media.can_seek);
    }
}
