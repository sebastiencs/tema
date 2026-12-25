use std::{
    os::fd::OwnedFd,
    sync::{Arc, Mutex},
    time::Instant,
};

use zbus::{
    fdo::{DBusProxy, PropertiesChangedStream, PropertiesProxy},
    names::InterfaceName,
    Connection, ObjectPath,
};

use {
    super::{update_snapshot, DbusSnapshot},
    crate::mpris::{
        apply_mpris_properties, extract_mpris_position, player_display_name, MediaCommand,
        MediaPlayerSummary, MediaState, PlaybackStatus, MPRIS_PATH, MPRIS_PLAYER_IFACE,
        MPRIS_PREFIX,
    },
};

pub(super) const MPRIS_IFACE_NAME: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked(MPRIS_PLAYER_IFACE);

async fn fetch_mpris_position(conn: &Connection, bus_name: &str) -> Option<u64> {
    let proxy = PropertiesProxy::builder(conn)
        .destination(bus_name)
        .path(MPRIS_PATH)
        .build()
        .await
        .ok()?;
    let val = proxy.get(MPRIS_IFACE_NAME, "Position").await.ok()?;
    extract_mpris_position(&val)
}

pub(super) async fn refresh_mpris_position(
    conn: &Connection,
    bus_name: &str,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
) {
    if let Some(pos_us) = fetch_mpris_position(conn, bus_name).await {
        let now = Instant::now();
        update_snapshot(snapshot, wakeup_write_fd, |snap| {
            if snap.media.player_name.as_deref() == Some(bus_name) {
                snap.media.position_us = pos_us;
                snap.media.position_sampled_at = Some(now);
                true
            } else {
                false
            }
        });
    }
}

async fn fetch_mpris_candidate(conn: &Connection, bus_name: &str) -> Option<MediaState> {
    let proxy = PropertiesProxy::builder(conn)
        .destination(bus_name)
        .path(MPRIS_PATH)
        .build()
        .await
        .ok()?;
    let props = proxy.get_all(MPRIS_IFACE_NAME).await.ok()?;
    let mut state = MediaState {
        player_name: Some(bus_name.to_string()),
        ..MediaState::default()
    };
    apply_mpris_properties(&mut state, props.iter().map(|(k, v)| (k.as_str(), &**v)));
    if !props.contains_key("Position") {
        if let Ok(pos_val) = proxy.get(MPRIS_IFACE_NAME, "Position").await {
            if let Some(pos_us) = extract_mpris_position(&pos_val) {
                state.position_us = pos_us;
            }
        }
    }
    state.position_sampled_at = Some(Instant::now());
    Some(state)
}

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

pub(super) async fn select_mpris_player(
    conn: &Connection,
    dbus_proxy: &DBusProxy<'_>,
    preferred: Option<&str>,
) -> (MediaState, Option<PropertiesChangedStream>) {
    let names = match dbus_proxy.list_names().await {
        Ok(names) => names,
        Err(err) => {
            log::debug!("dbus list_names failed: {err}");
            return (MediaState::default(), None);
        }
    };

    let mut candidates = Vec::new();
    for bus_name in names {
        let name = bus_name.as_str();
        if !name.starts_with(MPRIS_PREFIX) {
            continue;
        }
        if let Some(candidate) = fetch_mpris_candidate(conn, name).await {
            candidates.push(candidate);
        }
    }

    let state = assemble_selected_mpris_state(candidates, preferred);
    if state.player_name.is_none() {
        return (state, None);
    }

    let stream = match state.player_name.as_deref() {
        Some(player) => match PropertiesProxy::builder(conn)
            .destination(player)
            .path(MPRIS_PATH)
            .build()
            .await
        {
            Ok(proxy) => proxy.receive_properties_changed().await.ok(),
            Err(err) => {
                log::debug!("mpris properties proxy failed for {player}: {err}");
                None
            }
        },
        None => None,
    };

    (state, stream)
}

pub(super) async fn handle_media_command(
    session_conn: Option<&Connection>,
    dbus_proxy: Option<&DBusProxy<'_>>,
    snapshot: &Arc<Mutex<DbusSnapshot>>,
    wakeup_write_fd: Option<&OwnedFd>,
    preferred_player: &mut Option<String>,
    mpris_stream: &mut Option<PropertiesChangedStream>,
    cmd: MediaCommand,
) {
    let Some(conn) = session_conn else {
        return;
    };

    if let MediaCommand::SelectPlayer(bus_name) = cmd {
        *preferred_player = Some(bus_name);
        if let Some(proxy) = dbus_proxy {
            let (new_media, new_stream) =
                select_mpris_player(conn, proxy, preferred_player.as_deref()).await;
            if new_media.player_name.as_deref() != preferred_player.as_deref() {
                *preferred_player = None;
            }
            *mpris_stream = new_stream;
            update_snapshot(snapshot, wakeup_write_fd, |snap| {
                if snap.media != new_media {
                    snap.media = new_media;
                    true
                } else {
                    false
                }
            });
        }
        return;
    }

    let (player_name, track_id, interp_pos_us, length_us) = {
        let guard = snapshot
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
                if let Err(err) = conn
                    .call_method(
                        Some(player.as_str()),
                        MPRIS_PATH,
                        Some(MPRIS_PLAYER_IFACE),
                        method,
                        &(),
                    )
                    .await
                {
                    log::debug!("mpris {method} on {player} failed: {err}");
                } else {
                    refresh_mpris_position(conn, &player, snapshot, wakeup_write_fd).await;
                }
            }
        }
        MediaCommand::SetPosition(pos_us) => {
            let clamped_pos_us = match length_us {
                Some(len) => pos_us.min(len),
                None => pos_us,
            };
            let pos_i64 = i64::try_from(clamped_pos_us).unwrap_or(i64::MAX);
            let sent = if let Some(obj_path) = track_id
                .as_deref()
                .and_then(|p| ObjectPath::try_from(p).ok())
            {
                conn.call_method(
                    Some(player.as_str()),
                    MPRIS_PATH,
                    Some(MPRIS_PLAYER_IFACE),
                    "SetPosition",
                    &(obj_path, pos_i64),
                )
                .await
                .map_err(|err| log::debug!("mpris SetPosition on {player} failed: {err}"))
                .is_ok()
            } else {
                let cur_i64 = i64::try_from(interp_pos_us).unwrap_or(i64::MAX);
                let delta = pos_i64.saturating_sub(cur_i64);
                conn.call_method(
                    Some(player.as_str()),
                    MPRIS_PATH,
                    Some(MPRIS_PLAYER_IFACE),
                    "Seek",
                    &(delta,),
                )
                .await
                .map_err(|err| log::debug!("mpris Seek on {player} failed: {err}"))
                .is_ok()
            };
            if sent {
                let now = Instant::now();
                update_snapshot(snapshot, wakeup_write_fd, |snap| {
                    if snap.media.player_name.as_deref() == Some(player.as_str()) {
                        snap.media.position_us = clamped_pos_us;
                        snap.media.position_sampled_at = Some(now);
                        true
                    } else {
                        false
                    }
                });
            }
        }
        MediaCommand::RefreshPosition => {
            refresh_mpris_position(conn, &player, snapshot, wakeup_write_fd).await;
        }
        MediaCommand::SelectPlayer(_) => {}
    }
}
