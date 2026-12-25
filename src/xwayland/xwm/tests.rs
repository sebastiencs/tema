use std::{
    os::fd::{AsRawFd, OwnedFd},
    rc::Rc,
};

use crate::{
    clients::{ClientId, Resolved},
    cursor::CursorImage,
    io_uring::{
        model::IoUringAction,
        ring::{ReadWriteCompleted, RingId},
    },
    process::ProcessEvent,
    protocol_generated::WlSurfaceId,
    runner::{Dispatcher, Model, Redispatcher},
    test_support::state_for_tests,
    wayland_objects::wl_surface::WlSurface,
    x11::{
        change_property_atoms, change_property_u32s, change_property_utf8, event_bytes,
        testing::{
            self, ATOM_BASE, COMPOSITE_MAJOR_OPCODE, RENDER_MAJOR_OPCODE, RES_MAJOR_OPCODE,
            XFIXES_MAJOR_OPCODE,
        },
        Atom, ChangeWindowAttributes, ChangeWindowAttributesAux, ClientDisconnectFlags,
        ClientIdMask, ClientIdSpec, ClientIdValue, ClientMessage, ClientMessageData, Colormap,
        CompositeRedirectSubwindows, ConfigWindow, ConfigureNotify, ConfigureRequest,
        ConfigureWindow, ConfigureWindowAux, CreateGc, CreateGcAux, CreateNotify, CreatePixmap,
        CreateWindow, CreateWindowAux, Cursor, DestroyNotify, Directformat, Drawable, Event,
        EventMask, FreeCursor, FreeGc, FreePixmap, Gcontext, GetProperty, ImageFormat, MapNotify,
        MapRequest, MapWindow, PictType, Pictformat, Pictforminfo, Picture, Pixmap, PropertyNotify,
        PropertyState, PutImage, Redirect, RenderCreateCursor, RenderCreatePicture,
        RenderCreatePictureAux, RenderFreePicture, RenderQueryPictFormats, ResQueryClientIds,
        ResQueryClientIdsReply, SelectionEventMask, SendEvent, SetSelectionOwner, StackMode,
        UnmapNotify, Window, WindowClass, XConnection, XFixesSelectSelectionInput,
        XFixesSetClientDisconnectMode, XReplyError, NAMES,
    },
};

use super::super::{Phase, SurfaceEvent, SurfaceSerials, Xwayland, XwaylandAction};

use super::{Wm, WmCtx, WmEvent, WmPhase};

const X11_READ: usize = 64 * 1024;

#[test]
fn setup_bytes_are_queued_at_start() {
    let fd = std::fs::File::open("/dev/null").unwrap();
    let mut dispatcher = Dispatcher::default();
    let _wm = Wm::start(fd.as_raw_fd(), 1, 1, &mut dispatcher);
    let (_, expected) = XConnection::new();
    let io = drain_io(&mut dispatcher);
    assert_eq!(io.writes.len(), 1);
    assert_eq!(&*io.writes[0].0, expected.as_slice());
    assert_eq!(io.reads.len(), 1);
}

#[test]
fn a_setup_reply_then_startup_reaches_ready() {
    let (wm, _state, _dispatcher, _surfaces) = drive_to_ready(None);
    let WmPhase::Ready(ready) = &wm.phase else { panic!("startup did not become ready") };
    assert_eq!(ready.root, Window(0x100));
    let index = |name: &str| NAMES.iter().position(|entry| *entry == name).unwrap() as u32;
    assert_eq!(ready.atoms.WM_S0, Atom(ATOM_BASE + index("WM_S0")));
    assert_eq!(ready.extensions.xfixes.major_version, 6);
}

#[test]
fn a_setup_failure_is_a_wm_failure() {
    let fd = std::fs::File::open("/dev/null").unwrap();
    let mut state = state_for_tests();
    let mut dispatcher = Dispatcher::default();
    let mut wm = Wm::start(fd.as_raw_fd(), 1, 1, &mut dispatcher);
    let surfaces = SurfaceSerials::default();
    let io = drain_io(&mut dispatcher);
    let read = io.reads.into_iter().next().unwrap();
    let action = complete(&mut dispatcher, read, Ok(completed(testing::setup_failed("no").into())));
    let error = apply(&mut wm, &mut state, &mut dispatcher, &surfaces, action).unwrap_err();
    assert!(error.to_string().contains("no"), "{error}");
    assert!(matches!(wm.phase, WmPhase::Failed));
}

#[test]
fn the_claim_matches_the_encoded_requests_and_uses_the_resource_base() {
    let (wm, _state, mut dispatcher, _surfaces) = drive_to_ready(None);
    let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
    let base = Window(0x20);
    assert_eq!(ready.check_window, base);
    assert_eq!(ready.selections.clipboard.window, Window(base.0 + 1));
    assert_eq!(ready.selections.primary.window, Window(base.0 + 2));
    assert_eq!(ready.selections.clipboard.atom, ready.atoms.CLIPBOARD);
    assert_eq!(ready.selections.primary.atom, ready.atoms.PRIMARY);
    assert!(!ready.selections.clipboard.owned);
    assert_eq!(ready.selections.clipboard.own_timestamp, 0);
    assert_eq!(ready.atom_cache.atom(b"CLIPBOARD"), Some(ready.atoms.CLIPBOARD));
    assert_eq!(ready.atom_cache.name(ready.atoms.PRIMARY), Some(b"PRIMARY".as_slice()));
    let io = drain_io(&mut dispatcher);
    assert_eq!(io.writes.len(), 1);
    let sent = testing::split_requests(&io.writes[0].0);
    let expected = claim_requests(
        ready.root,
        ready.check_window,
        ready.selections.clipboard.window,
        ready.selections.primary.window,
        &ready.atoms,
    );
    assert_eq!(&sent[..expected.len()], expected.as_slice());
    assert_eq!(sent.len(), expected.len() + 1);
    assert_eq!(sent.last().unwrap()[0], 20);
}

#[test]
fn a_protocol_error_on_the_root_mask_is_logged_and_the_wm_stays_up() {
    let (mut wm, mut state, mut dispatcher, surfaces) = drive_to_ready(None);
    let io = drain_io(&mut dispatcher);
    let read = io.reads.into_iter().next().expect("x11 read");
    let sequence = u16::try_from(10 + NAMES.len() + 1).unwrap();
    feed_read(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        read,
        testing::error_bytes(sequence, 10),
    );
    assert_eq!(wm.conn.logged_errors(), &["ChangeWindowAttributes Access".to_string()]);
    assert!(matches!(wm.phase, WmPhase::Ready(_)));
}

#[test]
fn no_cursor_request_is_sent_without_an_image() {
    let (_wm, _state, mut dispatcher, _surfaces) = drive_to_ready(None);
    let io = drain_io(&mut dispatcher);
    let sent = testing::split_requests(&io.writes[0].0);
    assert!(sent
        .iter()
        .all(|request| request.first().copied() != Some(RENDER_MAJOR_OPCODE)));
}

#[test]
fn a_pict_formats_reply_uploads_the_root_cursor() {
    let image =
        CursorImage::new("default".to_string(), 1, 1, 2, 5, 1, vec![0x11, 0x22, 0x33, 0x44]);
    let (mut wm, mut state, mut dispatcher, surfaces) = drive_to_ready(Some(image.clone()));
    let io = drain_io(&mut dispatcher);
    let (buffer, dispatch_to) = io.writes.into_iter().next().unwrap();
    let sent = testing::split_requests(&buffer);
    let query = testing::encode(&RenderQueryPictFormats, RENDER_MAJOR_OPCODE);
    assert_eq!(sent.last().unwrap(), &query);
    ack_write(&mut wm, &mut state, &mut dispatcher, &surfaces, dispatch_to);
    let sequence = u16::try_from(10 + NAMES.len() + sent.len()).unwrap();
    let read = io.reads.into_iter().next().unwrap();
    feed_read(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        read,
        testing::pict_formats_reply(sequence, vec![argb_format()]),
    );
    pump_events(&mut wm, &mut state, &mut dispatcher, &surfaces);
    let io = drain_io(&mut dispatcher);
    assert_eq!(io.writes.len(), 1);
    let uploaded = testing::split_requests(&io.writes[0].0);
    let expected = cursor_requests(&image);
    assert_eq!(&uploaded[..expected.len()], expected.as_slice());
    assert_eq!(uploaded.len(), expected.len() + 1);
    assert_eq!(uploaded.last().unwrap()[0], 43);
    assert!(matches!(wm.phase, WmPhase::Ready(_)));
}

#[test]
fn a_pict_formats_error_skips_the_cursor() {
    let image = CursorImage::new("default".to_string(), 1, 1, 0, 0, 1, vec![1, 2, 3, 4]);
    let (mut wm, mut state, mut dispatcher, surfaces) = drive_to_ready(Some(image));
    let io = drain_io(&mut dispatcher);
    let sent = testing::split_requests(&io.writes[0].0);
    let sequence = u16::try_from(10 + NAMES.len() + sent.len()).unwrap();
    ack_write(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        io.writes.into_iter().next().unwrap().1,
    );
    feed_read(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        io.reads.into_iter().next().unwrap(),
        testing::error_bytes(sequence, 10),
    );
    pump_events(&mut wm, &mut state, &mut dispatcher, &surfaces);
    assert!(drain_io(&mut dispatcher).writes.is_empty());
    assert!(matches!(wm.phase, WmPhase::Ready(_)));
}

#[test]
fn default_mode_writes_cursor_hints_without_touching_dpi() {
    let (mut wm, mut state, mut dispatcher, surfaces) = drive_prepared(None, |state| {
        state.config.general.cursor_size = 16;
        state.config.general.cursor_theme = "Adwaita".to_string();
    });
    let io = drain_io(&mut dispatcher);
    let sent = testing::split_requests(&io.writes[0].0);
    let index = sent
        .iter()
        .position(|request| request.first().copied() == Some(20))
        .expect("GetProperty");
    let sequence = u16::try_from(10 + NAMES.len() + index + 1).unwrap();
    ack_write(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        io.writes.into_iter().next().unwrap().1,
    );
    feed_read(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        io.reads.into_iter().next().unwrap(),
        testing::property_reply(
            sequence,
            8,
            Atom::STRING,
            0,
            b"Xft.antialias:\t1\nXft.dpi:\t144\n",
        ),
    );
    pump_events(&mut wm, &mut state, &mut dispatcher, &surfaces);
    let io = drain_io(&mut dispatcher);
    let merged = String::from_utf8_lossy(&io.writes[0].0);
    assert!(merged.contains("Xft.antialias:\t1"), "{merged}");
    assert!(merged.contains("Xft.dpi:\t144"), "{merged}");
    assert!(merged.contains("Xcursor.size:\t16"), "{merged}");
    assert!(merged.contains("Xcursor.theme:\tAdwaita"), "{merged}");
    let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
    assert!(!ready.hints_written);
}

#[test]
fn downscaled_hints_merge_dpi_and_cursor_size() {
    let (mut wm, mut state, mut dispatcher, surfaces) = drive_prepared(None, |state| {
        state.config.xwayland.scaling_mode = crate::config::XwaylandScalingMode::Downscaled;
        state.xwayland_wire_scale = crate::wire_scale::WireScale::new(2);
        state.config.general.cursor_size = 24;
    });
    let io = drain_io(&mut dispatcher);
    let sent = testing::split_requests(&io.writes[0].0);
    let index = sent
        .iter()
        .position(|request| request.first().copied() == Some(20))
        .expect("GetProperty");
    let sequence = u16::try_from(10 + NAMES.len() + index + 1).unwrap();
    ack_write(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        io.writes.into_iter().next().unwrap().1,
    );
    feed_read(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        io.reads.into_iter().next().unwrap(),
        testing::property_reply(sequence, 8, Atom::STRING, 0, b"Xft.antialias:\t1\nXft.dpi:\t96\n"),
    );
    pump_events(&mut wm, &mut state, &mut dispatcher, &surfaces);
    let io = drain_io(&mut dispatcher);
    let merged = String::from_utf8_lossy(&io.writes[0].0);
    assert!(merged.contains("Xft.antialias:\t1"), "{merged}");
    assert!(merged.contains("Xft.dpi:\t192"), "{merged}");
    assert!(merged.contains("Xcursor.size:\t48"), "{merged}");
    let antialias = merged.find("Xft.antialias").unwrap();
    let dpi = merged.find("Xft.dpi:\t192").unwrap();
    let size = merged.find("Xcursor.size").unwrap();
    assert!(antialias < dpi && dpi < size, "{merged}");
    {
        let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
        assert!(ready.hints_written);
    }
    let read = io.reads.into_iter().next().expect("x11 read");
    ack_write(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        io.writes.into_iter().next().unwrap().1,
    );

    state.config.xwayland.scaling_mode = crate::config::XwaylandScalingMode::Default;
    state.xwayland_wire_scale = crate::wire_scale::WireScale::ONE;
    let sequence = wm.conn.test_next_sequence();
    let mut ctx = WmCtx {
        run: 1,
        state: &mut state,
        dispatcher: &mut dispatcher,
        surfaces: &surfaces,
        client: None,
    };
    wm.handle(WmEvent::RefreshHints, &mut ctx).unwrap();
    let io = drain_io(&mut dispatcher);
    let sent = testing::split_requests(&io.writes[0].0);
    assert_eq!(sent[0].first().copied(), Some(20));
    ack_write(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        io.writes.into_iter().next().unwrap().1,
    );
    feed_read(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        read,
        testing::property_reply(
            u16::try_from(sequence).unwrap(),
            8,
            Atom::STRING,
            0,
            b"Xft.antialias:\t1\nXft.dpi:\t192\nXcursor.size:\t48\n",
        ),
    );
    pump_events(&mut wm, &mut state, &mut dispatcher, &surfaces);
    let io = drain_io(&mut dispatcher);
    let restored = String::from_utf8_lossy(&io.writes[0].0);
    assert!(restored.contains("Xft.antialias:\t1"), "{restored}");
    assert!(restored.contains("Xft.dpi:\t96"), "{restored}");
    assert!(restored.contains("Xcursor.size:\t24"), "{restored}");
    assert!(!restored.contains("Xft.dpi:\t192"), "{restored}");
    {
        let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
        assert!(!ready.hints_written);
    }
    let read = io.reads.into_iter().next().expect("x11 read");
    ack_write(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        io.writes.into_iter().next().unwrap().1,
    );

    state.config.general.cursor_size = 16;
    let sequence = wm.conn.test_next_sequence();
    let mut ctx = WmCtx {
        run: 1,
        state: &mut state,
        dispatcher: &mut dispatcher,
        surfaces: &surfaces,
        client: None,
    };
    wm.handle(WmEvent::RefreshHints, &mut ctx).unwrap();
    let io = drain_io(&mut dispatcher);
    let sent = testing::split_requests(&io.writes[0].0);
    assert_eq!(sent[0].first().copied(), Some(20));
    ack_write(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        io.writes.into_iter().next().unwrap().1,
    );
    feed_read(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        read,
        testing::property_reply(
            u16::try_from(sequence).unwrap(),
            8,
            Atom::STRING,
            0,
            b"Xft.antialias:\t1\nXft.dpi:\t144\nXcursor.size:\t24\n",
        ),
    );
    pump_events(&mut wm, &mut state, &mut dispatcher, &surfaces);
    let io = drain_io(&mut dispatcher);
    let updated = String::from_utf8_lossy(&io.writes[0].0);
    assert!(updated.contains("Xft.dpi:\t144"), "{updated}");
    assert!(updated.contains("Xcursor.size:\t16"), "{updated}");
}

#[test]
fn a_downscaled_root_cursor_uses_cursor_size_times_scale() {
    let image = CursorImage::new("default".to_string(), 48, 48, 2, 5, 1, vec![0x11; 48 * 48 * 4]);
    let (mut wm, mut state, mut dispatcher, surfaces) =
        drive_prepared(Some(image.clone()), |state| {
            state.config.xwayland.scaling_mode = crate::config::XwaylandScalingMode::Downscaled;
            state.xwayland_wire_scale = crate::wire_scale::WireScale::new(2);
            state.config.general.cursor_size = 24;
        });
    let io = drain_io(&mut dispatcher);
    let (buffer, dispatch_to) = io.writes.into_iter().next().unwrap();
    let sent = testing::split_requests(&buffer);
    let query = testing::encode(&RenderQueryPictFormats, RENDER_MAJOR_OPCODE);
    assert_eq!(sent.last().unwrap(), &query);
    ack_write(&mut wm, &mut state, &mut dispatcher, &surfaces, dispatch_to);
    let sequence = u16::try_from(10 + NAMES.len() + sent.len()).unwrap();
    let read = io.reads.into_iter().next().unwrap();
    feed_read(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        read,
        testing::pict_formats_reply(sequence, vec![argb_format()]),
    );
    {
        let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
        assert_eq!(
            ready
                .cursor
                .as_ref()
                .map(|cursor| (cursor.width, cursor.height)),
            Some((image.width, image.height))
        );
    }
    pump_events(&mut wm, &mut state, &mut dispatcher, &surfaces);
    let io = drain_io(&mut dispatcher);
    let uploaded = testing::split_requests(&io.writes[0].0);
    let pixmap = testing::encode(
        &CreatePixmap {
            depth: 32,
            pid: Pixmap(0x23),
            drawable: Drawable(0x100),
            width: 48,
            height: 48,
        },
        0,
    );
    assert_eq!(uploaded.first(), Some(&pixmap));
    assert!(matches!(wm.phase, WmPhase::Ready(_)));
}

#[test]
fn a_second_root_cursor_frees_the_previous() {
    let image =
        CursorImage::new("default".to_string(), 1, 1, 2, 5, 1, vec![0x11, 0x22, 0x33, 0x44]);
    let (mut wm, mut state, mut dispatcher, surfaces) = drive_to_ready(Some(image));
    let io = drain_io(&mut dispatcher);
    let (buffer, dispatch_to) = io.writes.into_iter().next().unwrap();
    let sent = testing::split_requests(&buffer);
    ack_write(&mut wm, &mut state, &mut dispatcher, &surfaces, dispatch_to);
    let sequence = u16::try_from(10 + NAMES.len() + sent.len()).unwrap();
    feed_read(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        io.reads.into_iter().next().unwrap(),
        testing::pict_formats_reply(sequence, vec![argb_format()]),
    );
    pump_events(&mut wm, &mut state, &mut dispatcher, &surfaces);
    let io = drain_io(&mut dispatcher);
    let read = io.reads.into_iter().next().expect("x11 read");
    ack_write(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        io.writes.into_iter().next().unwrap().1,
    );

    let before = wm.conn.test_next_sequence();
    let mut ctx = WmCtx {
        run: 1,
        state: &mut state,
        dispatcher: &mut dispatcher,
        surfaces: &surfaces,
        client: None,
    };
    wm.handle(WmEvent::RefreshHints, &mut ctx).unwrap();
    let io = drain_io(&mut dispatcher);
    let sent = testing::split_requests(&io.writes[0].0);
    let query_at = sent
        .iter()
        .position(|request| request.first().copied() == Some(RENDER_MAJOR_OPCODE))
        .expect("picture formats");
    let sequence = u16::try_from(before + query_at as u64).unwrap();
    ack_write(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        io.writes.into_iter().next().unwrap().1,
    );
    feed_read(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        read,
        testing::pict_formats_reply(sequence, vec![argb_format()]),
    );
    pump_events(&mut wm, &mut state, &mut dispatcher, &surfaces);
    let io = drain_io(&mut dispatcher);
    let uploaded = testing::split_requests(&io.writes[0].0);
    let freed = testing::encode(&FreeCursor { cursor: Cursor(0x26) }, 0);
    assert!(uploaded.iter().any(|request| request == &freed));
    assert!(matches!(wm.phase, WmPhase::Ready(_)));
}

#[test]
fn display_ready_starts_the_wm_and_a_failure_kills_the_run() {
    let _lock = crate::process::lock_forks();
    let (pidfd, _reap) = sleeping_child();
    let (mut xwayland, mut state, mut dispatcher) = running_with(Rc::clone(&pidfd));
    xwayland
        .process(
            &mut state,
            XwaylandAction::DisplayReady {
                run: 1,
                read: RingId::fresh(),
                result: Ok(completed(b"1\n".to_vec().into_boxed_slice())),
            },
            &mut dispatcher,
        )
        .unwrap();
    assert!(wm_is_some(&xwayland));

    xwayland
        .process(
            &mut state,
            XwaylandAction::Wm {
                run: 0,
                event: WmEvent::Written {
                    generation: 99,
                    token: 99,
                    result: Ok(completed(Box::new([]))),
                },
            },
            &mut dispatcher,
        )
        .unwrap();
    assert!(wm_is_some(&xwayland));

    let mut x11_read = None;
    for action in dispatcher.test_take_queued_actions::<IoUringAction>() {
        match action {
            IoUringAction::ReadSome { length, dispatch_to, .. } if length == X11_READ => {
                x11_read = Some(dispatch_to);
            }
            other => dispatcher.dispatch(other),
        }
    }
    let action = complete(
        &mut dispatcher,
        x11_read.expect("x11 read"),
        Ok(completed(testing::setup_failed("no").into())),
    );
    xwayland
        .process(&mut state, action, &mut dispatcher)
        .unwrap();
    assert!(!wm_is_some(&xwayland));
    assert!(pidfd_readable(pidfd.as_ref(), 5_000));
}

#[test]
fn create_notify_tracks_the_window_and_selects_its_events() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    let sent = deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::CreateNotify(CreateNotify {
            send_event: false,
            sequence: 0,
            parent: Window(0x100),
            window,
            x: -4,
            y: 8,
            width: 40,
            height: 20,
            border_width: 0,
            override_redirect: 1,
        }),
    );
    let tracked = wm.windows.get(&window).unwrap();
    let rect = super::window::Rect { x: -4, y: 8, width: 40, height: 20 };
    assert_eq!(tracked.geometry, rect);
    assert_eq!(tracked.pending, rect);
    assert!(tracked.override_redirect);
    assert!(!tracked.mapped);
    assert!(!tracked.shown);
    assert!(tracked.serial.is_none());
    assert!(tracked.surface.is_none());
    expect_requests(
        sent,
        vec![testing::encode(
            &ChangeWindowAttributes {
                window,
                value_list: ChangeWindowAttributesAux::default()
                    .event_mask(EventMask::PropertyChange.union(EventMask::FocusChange)),
            },
            0,
        )],
    );
    let check = {
        let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
        ready.check_window
    };
    let before = wm.windows.len();
    let sent = deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::CreateNotify(CreateNotify {
            send_event: false,
            sequence: 0,
            parent: Window(0x100),
            window: check,
            x: 0,
            y: 0,
            width: 10,
            height: 10,
            border_width: 0,
            override_redirect: 0,
        }),
    );
    assert_eq!(wm.windows.len(), before);
    assert!(sent.is_empty());
}

#[test]
fn map_request_places_a_sized_window_and_ignores_an_unknown_one() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 3, 4, 30, 12, 0));
    let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
    let atoms = ready.atoms;
    let state_property = change_property_u32s(window, atoms.WM_STATE, atoms.WM_STATE, &[1, 0]);
    let net_wm_state = change_property_atoms(window, atoms._NET_WM_STATE, atoms.ATOM, &[]);
    let sent = deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, map_request(window));
    expect_requests(
        sent,
        vec![
            testing::encode(&state_property.request(), 0),
            testing::encode(
                &ConfigureWindow {
                    window,
                    value_list: ConfigureWindowAux::default().x(0).y(0).width(1).height(1),
                },
                0,
            ),
            testing::encode(
                &ConfigureWindow {
                    window,
                    value_list: ConfigureWindowAux::default().x(3).y(4).width(30).height(12),
                },
                0,
            ),
            testing::encode(&net_wm_state.request(), 0),
            testing::encode(&client_list(&atoms, &[window]).request(), 0),
            testing::encode(&MapWindow { window }, 0),
        ],
    );
    assert!(deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, map_request(Window(0x51)))
        .is_empty());
}

#[test]
fn map_request_skips_configure_when_the_pending_size_is_empty() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 0, 0, 0, 10, 0));
    let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
    let atoms = ready.atoms;
    let state_property = change_property_u32s(window, atoms.WM_STATE, atoms.WM_STATE, &[1, 0]);
    let net_wm_state = change_property_atoms(window, atoms._NET_WM_STATE, atoms.ATOM, &[]);
    let sent = deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, map_request(window));
    expect_requests(
        sent,
        vec![
            testing::encode(&state_property.request(), 0),
            testing::encode(&net_wm_state.request(), 0),
            testing::encode(&client_list(&atoms, &[window]).request(), 0),
            testing::encode(&MapWindow { window }, 0),
        ],
    );
}

fn client_list(atoms: &crate::x11::Atoms, windows: &[Window]) -> crate::x11::PropertyChange {
    change_property_u32s(
        Window(0x100),
        atoms._NET_CLIENT_LIST,
        atoms.WINDOW,
        &windows.iter().map(|window| window.0).collect::<Vec<_>>(),
    )
}

#[test]
fn map_and_unmap_update_mapped_and_wm_state() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 8, 9, 0));
    assert!(deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::MapNotify(MapNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window,
            override_redirect: 1,
        }),
    )
    .is_empty());
    let tracked = wm.windows.get(&window).unwrap();
    assert!(tracked.mapped);
    assert!(tracked.override_redirect);
    let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
    let wm_state = ready.atoms.WM_STATE;
    let withdrawn = change_property_u32s(window, wm_state, wm_state, &[0, 0]);
    let sent = deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::UnmapNotify(UnmapNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window,
            from_configure: 0,
        }),
    );
    expect_requests(sent, vec![testing::encode(&withdrawn.request(), 0)]);
    assert!(!wm.windows.get(&window).unwrap().mapped);
    assert!(deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::UnmapNotify(UnmapNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window: Window(0x51),
            from_configure: 0,
        }),
    )
    .is_empty());
}

fn forwarded_configure(window: Window, x: i32, y: i32, width: u32, height: u32) -> Vec<u8> {
    testing::encode(
        &ConfigureWindow {
            window,
            value_list: ConfigureWindowAux::default()
                .x(x)
                .y(y)
                .width(width)
                .height(height),
        },
        0,
    )
}

fn synthetic_configure(window: Window, x: i16, y: i16, width: u16, height: u16) -> Vec<u8> {
    let notify = ConfigureNotify {
        send_event: true,
        sequence: 0,
        event: window,
        window,
        above_sibling: Window(0),
        x,
        y,
        width,
        height,
        border_width: 0,
        override_redirect: 0,
    };
    let event = event_bytes(|writer| notify.serialize(writer));
    testing::encode(
        &SendEvent {
            propagate: 0,
            destination: window,
            event_mask: EventMask::StructureNotify,
            event: &event,
        },
        0,
    )
}

#[test]
fn configure_request_is_forwarded_and_merges_until_the_window_is_shown() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 3, 4, 30, 12, 0));
    let sent = deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        configure_request(window, ConfigWindow::Width | ConfigWindow::Height, 9, 10, 11, 13),
    );
    expect_requests(sent, vec![forwarded_configure(window, 3, 4, 11, 13)]);
    let tracked = wm.windows.get(&window).unwrap();
    assert_eq!(tracked.pending, super::window::Rect { x: 3, y: 4, width: 11, height: 13 });
    assert_eq!(tracked.geometry, super::window::Rect { x: 3, y: 4, width: 30, height: 12 });
    wm.windows.get_mut(&window).unwrap().shown = true;
    let sent = deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        configure_request(window, ConfigWindow::X | ConfigWindow::Y, 80, 90, 1, 1),
    );
    expect_requests(sent, vec![forwarded_configure(window, 80, 90, 30, 12)]);
    assert_eq!(
        wm.windows.get(&window).unwrap().pending,
        super::window::Rect { x: 3, y: 4, width: 11, height: 13 }
    );
}

#[test]
fn a_configure_request_after_the_map_request_is_forwarded_before_pairing() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 3, 4, 30, 12, 0));
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, map_request(window));
    let sent = deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        configure_request(window, ConfigWindow::Width | ConfigWindow::Height, 0, 0, 200, 100),
    );
    expect_requests(sent, vec![forwarded_configure(window, 3, 4, 200, 100)]);
}

#[test]
fn a_configure_request_that_changes_nothing_gets_a_synthetic_notify() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 3, 4, 30, 12, 0));
    for request in [
        configure_request(window, ConfigWindow::Width | ConfigWindow::Height, 0, 0, 30, 12),
        // X rejects a zero size, so it is never forwarded.
        configure_request(window, ConfigWindow::Width | ConfigWindow::Height, 0, 0, 0, 0),
        configure_request(window, ConfigWindow::StackMode, 0, 0, 0, 0),
    ] {
        let sent = deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, request);
        expect_requests(sent, vec![synthetic_configure(window, 3, 4, 30, 12)]);
    }
    assert_eq!(
        wm.windows.get(&window).unwrap().pending,
        super::window::Rect { x: 3, y: 4, width: 30, height: 12 }
    );
}

#[test]
fn configure_notify_updates_geometry_and_pending_while_hidden() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 3, 4, 30, 12, 0));
    wm.windows.get_mut(&window).unwrap().pending.x = 7;
    assert!(deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::ConfigureNotify(ConfigureNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window,
            above_sibling: Window(0),
            x: 5,
            y: 6,
            width: 15,
            height: 16,
            border_width: 0,
            override_redirect: 1,
        }),
    )
    .is_empty());
    let tracked = wm.windows.get(&window).unwrap();
    let next = super::window::Rect { x: 5, y: 6, width: 15, height: 16 };
    assert_eq!(tracked.geometry, next);
    assert_eq!(tracked.pending, next);
    assert!(tracked.override_redirect);
    wm.windows.get_mut(&window).unwrap().shown = true;
    wm.windows.get_mut(&window).unwrap().pending.x = 7;
    assert!(deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::ConfigureNotify(ConfigureNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window,
            above_sibling: Window(0),
            x: 1,
            y: 2,
            width: 3,
            height: 4,
            border_width: 0,
            override_redirect: 0,
        }),
    )
    .is_empty());
    let tracked = wm.windows.get(&window).unwrap();
    assert_eq!(tracked.geometry, super::window::Rect { x: 1, y: 2, width: 3, height: 4 });
    assert_eq!(tracked.pending.x, 7);
    assert!(!tracked.override_redirect);
    assert!(deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::ConfigureNotify(ConfigureNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window: Window(0x51),
            above_sibling: Window(0),
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            border_width: 0,
            override_redirect: 0,
        }),
    )
    .is_empty());
}

#[test]
fn destroy_notify_removes_the_window() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 1, 2, 2, 0));
    assert!(deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::DestroyNotify(DestroyNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window,
        }),
    )
    .is_empty());
    assert!(wm.windows.get(&window).is_none());
    assert!(deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::DestroyNotify(DestroyNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window,
        }),
    )
    .is_empty());
}

#[test]
fn the_client_message_then_the_surface_pairs() {
    let (mut wm, mut state, mut dispatcher, mut surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 3, 4, 0));
    let atom = serial_atom(&wm);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, serial_message(window, atom, 1));
    assert_eq!(wm.windows.get(&window).unwrap().serial, Some(1));
    assert!(wm.windows.get(&window).unwrap().surface.is_none());
    let surface = x_surface(&mut state, 4, 1);
    let event = SurfaceEvent::SerialAssigned { serial: 1, surface };
    surfaces.apply(event);
    note_surface(&mut wm, &mut state, &mut dispatcher, &surfaces, &event);
    assert_eq!(wm.windows.get(&window).unwrap().surface, Some(surface));
}

#[test]
fn the_surface_then_the_client_message_pairs() {
    let (mut wm, mut state, mut dispatcher, mut surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 3, 4, 0));
    let surface = x_surface(&mut state, 4, 1);
    let event = SurfaceEvent::SerialAssigned { serial: 1, surface };
    surfaces.apply(event);
    note_surface(&mut wm, &mut state, &mut dispatcher, &surfaces, &event);
    assert!(wm.windows.get(&window).unwrap().surface.is_none());
    let atom = serial_atom(&wm);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, serial_message(window, atom, 1));
    assert_eq!(wm.windows.get(&window).unwrap().surface, Some(surface));
}

#[test]
fn a_non_monotonic_serial_is_ignored() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 3, 4, 0));
    let atom = serial_atom(&wm);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, serial_message(window, atom, 2));
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, serial_message(window, atom, 2));
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, serial_message(window, atom, 1));
    assert_eq!(wm.last_serial, 2);
    assert_eq!(wm.windows.get(&window).unwrap().serial, Some(2));
    assert_eq!(wm.by_serial.get(&2), Some(&window));
    assert!(wm.by_serial.get(&1).is_none());
}

#[test]
fn a_new_serial_unpairs_the_old_surface() {
    let (mut wm, mut state, mut dispatcher, mut surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 3, 4, 0));
    let atom = serial_atom(&wm);
    let first = x_surface(&mut state, 4, 1);
    let assigned = SurfaceEvent::SerialAssigned { serial: 1, surface: first };
    surfaces.apply(assigned);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, serial_message(window, atom, 1));
    assert_eq!(wm.windows.get(&window).unwrap().surface, Some(first));
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, serial_message(window, atom, 2));
    let tracked = wm.windows.get(&window).unwrap();
    assert_eq!(tracked.serial, Some(2));
    assert!(tracked.surface.is_none());
    assert!(wm.by_serial.get(&1).is_none());
    assert_eq!(wm.by_serial.get(&2), Some(&window));
}

#[test]
fn destroyed_unpairs_the_window() {
    let (mut wm, mut state, mut dispatcher, mut surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 3, 4, 0));
    let surface = x_surface(&mut state, 4, 1);
    let assigned = SurfaceEvent::SerialAssigned { serial: 1, surface };
    surfaces.apply(assigned);
    let atom = serial_atom(&wm);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, serial_message(window, atom, 1));
    let destroyed = SurfaceEvent::Destroyed { serial: 1, surface };
    surfaces.apply(destroyed);
    note_surface(&mut wm, &mut state, &mut dispatcher, &surfaces, &destroyed);
    assert!(wm.windows.get(&window).unwrap().surface.is_none());
    assert_eq!(wm.by_serial.get(&1), Some(&window));
}

#[test]
fn destroy_notify_drops_the_serial() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 3, 4, 0));
    let atom = serial_atom(&wm);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, serial_message(window, atom, 1));
    deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::DestroyNotify(DestroyNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window,
        }),
    );
    assert!(wm.windows.get(&window).is_none());
    assert!(wm.by_serial.get(&1).is_none());
}

#[test]
fn pairing_requests_every_window_property() {
    let (mut wm, mut state, mut dispatcher, mut surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 3, 4, 0));
    let atoms = {
        let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
        ready.atoms
    };
    let surface = x_surface(&mut state, 4, 1);
    let assigned = SurfaceEvent::SerialAssigned { serial: 1, surface };
    surfaces.apply(assigned);
    let sent = deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        serial_message(window, atoms.WL_SURFACE_SERIAL, 1),
    );
    let loaded = super::props::loads(&atoms);
    assert_eq!(
        loaded.map(|(property, _)| property),
        [
            atoms.WM_CLASS,
            atoms.WM_NAME,
            atoms._NET_WM_NAME,
            atoms.WM_TRANSIENT_FOR,
            atoms.WM_PROTOCOLS,
            atoms.WM_HINTS,
            atoms.WM_NORMAL_HINTS,
            atoms._MOTIF_WM_HINTS,
            atoms._NET_STARTUP_ID,
            atoms._NET_WM_STATE,
            atoms._NET_WM_WINDOW_TYPE,
            atoms.WM_WINDOW_ROLE,
            atoms._NET_WM_SYNC_REQUEST_COUNTER,
        ]
    );
    assert_eq!(
        loaded.map(|(_, ty)| ty),
        [
            Atom::Any,
            Atom::Any,
            Atom::Any,
            atoms.WINDOW,
            atoms.ATOM,
            Atom::Any,
            atoms.WM_SIZE_HINTS,
            Atom::Any,
            Atom::Any,
            Atom::Any,
            atoms.ATOM,
            Atom::Any,
            atoms.CARDINAL,
        ]
    );
    let mut expected: Vec<Vec<u8>> = loaded
        .into_iter()
        .map(|(property, ty)| property_request(window, property, ty))
        .collect();
    expected.push(testing::encode(
        &ResQueryClientIds {
            specs: &[ClientIdSpec { client: window.0, mask: ClientIdMask::LocalClientPID }],
        },
        RES_MAJOR_OPCODE,
    ));
    assert_eq!(sent, expected);
}

#[test]
fn a_client_pid_reply_stores_the_pid() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 3, 4, 0));
    set_pid(&mut wm, &mut state, &mut dispatcher, &surfaces, window, 4242);
    assert_eq!(wm.windows.get(&window).unwrap().pid, Some(4242));
}

#[test]
fn a_client_pid_error_clears_the_pid() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 3, 4, 0));
    set_pid(&mut wm, &mut state, &mut dispatcher, &surfaces, window, 4242);
    deliver_client_pid(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        window,
        Err(XReplyError::MissingReply),
    );
    assert_eq!(wm.windows.get(&window).unwrap().pid, None);
}

#[test]
fn a_client_pid_reply_without_the_pid_mask_leaves_none() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 3, 4, 0));
    set_pid(&mut wm, &mut state, &mut dispatcher, &surfaces, window, 4242);
    deliver_client_pid(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        window,
        Ok(ResQueryClientIdsReply {
            sequence: 0,
            ids: vec![ClientIdValue {
                spec: ClientIdSpec { client: window.0, mask: ClientIdMask::ClientXID },
                length: 4,
                value: vec![7],
            }],
        }),
    );
    assert_eq!(wm.windows.get(&window).unwrap().pid, None);
}

#[test]
fn a_client_pid_reply_for_a_destroyed_window_is_dropped() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    let kept = Window(0x51);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 3, 4, 0));
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(kept, 1, 2, 3, 4, 0));
    set_pid(&mut wm, &mut state, &mut dispatcher, &surfaces, kept, 9);
    deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::DestroyNotify(DestroyNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window,
        }),
    );
    deliver_client_pid(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        window,
        Ok(ResQueryClientIdsReply {
            sequence: 0,
            ids: vec![ClientIdValue {
                spec: ClientIdSpec { client: window.0, mask: ClientIdMask::LocalClientPID },
                length: 4,
                value: vec![4242],
            }],
        }),
    );
    assert!(wm.windows.get(&window).is_none());
    assert_eq!(wm.windows.get(&kept).unwrap().pid, Some(9));
    assert!(matches!(wm.phase, WmPhase::Ready(_)));
}

#[test]
fn property_notify_reloads_that_atom() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 3, 4, 0));
    let atoms = {
        let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
        ready.atoms
    };
    let sent = deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::PropertyNotify(PropertyNotify {
            send_event: false,
            sequence: 0,
            window,
            atom: atoms.WM_NAME,
            time: 0,
            state: PropertyState::NewValue,
        }),
    );
    assert_eq!(sent, vec![property_request(window, atoms.WM_NAME, Atom::Any)]);
    assert!(deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::PropertyNotify(PropertyNotify {
            send_event: false,
            sequence: 0,
            window,
            atom: atoms.WM_DELETE_WINDOW,
            time: 0,
            state: PropertyState::NewValue,
        }),
    )
    .is_empty());
    assert!(deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::PropertyNotify(PropertyNotify {
            send_event: false,
            sequence: 0,
            window: Window(0x51),
            atom: atoms.WM_NAME,
            time: 0,
            state: PropertyState::NewValue,
        }),
    )
    .is_empty());
}

#[test]
fn a_property_reply_fills_the_window_and_a_destroyed_window_drops_it() {
    let (mut wm, mut state, mut dispatcher, mut surfaces, read) = open_with_read();
    let window = Window(0x50);
    let other = Window(0x51);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 1, 2, 3, 4, 0));
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(other, 1, 2, 3, 4, 0));
    let atoms = {
        let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
        ready.atoms
    };
    let surface = x_surface(&mut state, 4, 1);
    let assigned = SurfaceEvent::SerialAssigned { serial: 1, surface };
    surfaces.apply(assigned);
    deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        serial_message(window, atoms.WL_SURFACE_SERIAL, 1),
    );
    // Thirteen property fetches, then the X-Resource pid query.
    let sequence = u16::try_from(wm.conn.test_next_sequence() - 14).unwrap();
    feed_read(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        read,
        testing::property_reply(sequence, 8, atoms.STRING, 4, b"inst\0App"),
    );
    pump_events(&mut wm, &mut state, &mut dispatcher, &surfaces);
    let props = &wm.windows.get(&window).unwrap().props;
    assert_eq!(props.instance.as_deref(), Some("inst"));
    assert_eq!(props.class.as_deref(), Some("App"));
    assert!(props.title.is_none());

    {
        let mut ctx = WmCtx {
            run: 1,
            state: &mut state,
            dispatcher: &mut dispatcher,
            surfaces: &surfaces,
            client: None,
        };
        wm.on_core_event(
            Event::DestroyNotify(DestroyNotify {
                send_event: false,
                sequence: 0,
                event: Window(0x100),
                window,
            }),
            &mut ctx,
        )
        .unwrap();
    }
    wm.io.flush(&mut wm.conn, &mut dispatcher);
    let io = drain_io(&mut dispatcher);
    let read = io.reads.into_iter().next().expect("rearmed read");
    feed_read(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        read,
        testing::property_reply(sequence + 1, 8, atoms.STRING, 0, b"gone"),
    );
    pump_events(&mut wm, &mut state, &mut dispatcher, &surfaces);
    assert!(wm.windows.get(&window).is_none());
    assert!(wm.windows.get(&other).unwrap().props.title.is_none());
    assert!(matches!(wm.phase, WmPhase::Ready(_)));
}

#[test]
fn map_request_writes_net_wm_state_from_the_flags() {
    let (mut wm, mut state, mut dispatcher, surfaces) = open_wm();
    let window = Window(0x50);
    deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, created(window, 3, 4, 30, 12, 0));
    {
        let props = &mut wm.windows.get_mut(&window).unwrap().props;
        props.modal = true;
        props.fullscreen = true;
        props.hidden = true;
    }
    let atoms = {
        let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
        ready.atoms
    };
    let state_atoms =
        [atoms._NET_WM_STATE_MODAL, atoms._NET_WM_STATE_FULLSCREEN, atoms._NET_WM_STATE_HIDDEN];
    let net_wm_state = change_property_atoms(window, atoms._NET_WM_STATE, atoms.ATOM, &state_atoms);
    let sent = deliver(&mut wm, &mut state, &mut dispatcher, &surfaces, map_request(window));
    assert!(sent
        .iter()
        .any(|request| request == &testing::encode(&net_wm_state.request(), 0)));
}

#[test]
fn a_paired_mapped_window_is_shown_at_its_x_geometry() {
    let (mut wm, mut state, mut dispatcher, mut surfaces) = open_wm();
    let surface =
        show_at(&mut wm, &mut state, &mut dispatcher, &mut surfaces, Window(0x50), 80, 1, 1);
    assert!(wm.windows.get(&Window(0x50)).unwrap().shown);
    assert!(!hidden(&state, surface));
    assert_eq!(root_position(&state, surface), (30, 40));
    assert!(scene_has(&state, surface));
    assert_eq!(picked(&state, (30.5, 40.5)), Some(surface));
    assert!(picked(&state, (0.5, 0.5)).is_none());

    state
        .objects
        .get_mut(surface.object_id())
        .downcast_mut::<WlSurface>()
        .unwrap()
        .test_clear_committed_buffer();
    assert!(picked(&state, (30.5, 40.5)).is_none());
}

#[test]
fn unmap_destroy_and_unpair_each_hide() {
    let (mut wm, mut state, mut dispatcher, mut surfaces) = open_wm();

    let unmapped =
        show_at(&mut wm, &mut state, &mut dispatcher, &mut surfaces, Window(0x50), 80, 1, 0);
    deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::UnmapNotify(UnmapNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window: Window(0x50),
            from_configure: 0,
        }),
    );
    assert!(!wm.windows.get(&Window(0x50)).unwrap().shown);
    assert!(hidden(&state, unmapped));
    assert!(!scene_has(&state, unmapped));

    let destroyed =
        show_at(&mut wm, &mut state, &mut dispatcher, &mut surfaces, Window(0x51), 81, 2, 0);
    deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::DestroyNotify(DestroyNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window: Window(0x51),
        }),
    );
    assert!(wm.windows.get(&Window(0x51)).is_none());
    assert!(hidden(&state, destroyed));
    assert!(!scene_has(&state, destroyed));

    let unpaired =
        show_at(&mut wm, &mut state, &mut dispatcher, &mut surfaces, Window(0x52), 82, 3, 0);
    let event = SurfaceEvent::Destroyed { serial: 3, surface: unpaired };
    surfaces.apply(event);
    note_surface(&mut wm, &mut state, &mut dispatcher, &surfaces, &event);
    assert!(!wm.windows.get(&Window(0x52)).unwrap().shown);
    assert!(hidden(&state, unpaired));
    assert!(!scene_has(&state, unpaired));
}

#[test]
fn configure_notify_while_shown_moves_the_root() {
    let (mut wm, mut state, mut dispatcher, mut surfaces) = open_wm();
    let window = Window(0x50);
    let surface = show_at(&mut wm, &mut state, &mut dispatcher, &mut surfaces, window, 80, 1, 1);
    deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::ConfigureNotify(ConfigureNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window,
            above_sibling: Window(0),
            x: 80,
            y: 90,
            width: 10,
            height: 12,
            border_width: 0,
            override_redirect: 1,
        }),
    );
    let tracked = wm.windows.get(&window).unwrap();
    assert!(tracked.shown);
    assert_eq!(tracked.pending, super::window::Rect { x: 30, y: 40, width: 10, height: 12 });
    assert_eq!(root_position(&state, surface), (80, 90));
    assert_eq!(picked(&state, (80.5, 90.5)), Some(surface));
    assert!(picked(&state, (30.5, 40.5)).is_none());
}

pub(super) fn open_wm() -> (Wm, crate::State, Dispatcher, SurfaceSerials) {
    let (mut wm, mut state, mut dispatcher, surfaces) = drive_to_ready(None);
    let io = drain_io(&mut dispatcher);
    let (_, dispatch_to) = io.writes.into_iter().next().expect("claim write");
    ack_write(&mut wm, &mut state, &mut dispatcher, &surfaces, dispatch_to);
    (wm, state, dispatcher, surfaces)
}

pub(super) fn deliver(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &SurfaceSerials,
    event: Event,
) -> Vec<Vec<u8>> {
    {
        let mut ctx = WmCtx { run: 1, state, dispatcher, surfaces, client: None };
        wm.on_core_event(event, &mut ctx).unwrap();
    }
    wm.io.flush(&mut wm.conn, dispatcher);
    let io = drain_io(dispatcher);
    let sent = io
        .writes
        .iter()
        .flat_map(|(buffer, _)| testing::split_requests(buffer))
        .collect();
    for (_, dispatch_to) in io.writes {
        ack_write(wm, state, dispatcher, surfaces, dispatch_to);
    }
    sent
}

pub(super) fn reconfigure(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &SurfaceSerials,
) -> Vec<Vec<u8>> {
    handle_event(wm, state, dispatcher, surfaces, WmEvent::Reconfigure)
}

pub(super) fn handle_event(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &SurfaceSerials,
    event: WmEvent,
) -> Vec<Vec<u8>> {
    {
        let mut ctx = WmCtx { run: 1, state, dispatcher, surfaces, client: None };
        wm.handle(event, &mut ctx).unwrap();
    }
    take_writes(wm, state, dispatcher, surfaces)
}

pub(super) fn take_writes(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &SurfaceSerials,
) -> Vec<Vec<u8>> {
    wm.flush_outgoing(dispatcher);
    let io = drain_io(dispatcher);
    let sent = io
        .writes
        .iter()
        .flat_map(|(buffer, _)| testing::split_requests(buffer))
        .collect();
    for (_, dispatch_to) in io.writes {
        ack_write(wm, state, dispatcher, surfaces, dispatch_to);
    }
    sent
}

pub(super) fn expect_requests(sent: Vec<Vec<u8>>, expected: Vec<Vec<u8>>) {
    assert_eq!(&sent[..expected.len()], expected.as_slice());
    assert_eq!(sent.len(), expected.len() + 1);
    assert_eq!(sent.last().unwrap()[0], 43);
}

pub(super) fn created(
    window: Window,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    override_redirect: u8,
) -> Event {
    Event::CreateNotify(CreateNotify {
        send_event: false,
        sequence: 0,
        parent: Window(0x100),
        window,
        x,
        y,
        width,
        height,
        border_width: 0,
        override_redirect,
    })
}

pub(super) fn map_request(window: Window) -> Event {
    Event::MapRequest(MapRequest {
        send_event: false,
        sequence: 0,
        parent: Window(0x100),
        window,
    })
}

fn serial_atom(wm: &Wm) -> Atom {
    let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
    ready.atoms.WL_SURFACE_SERIAL
}

pub(super) fn serial_message(window: Window, atom: Atom, serial: u64) -> Event {
    let mut data = ClientMessageData::default();
    data.set_data32([serial as u32, (serial >> 32) as u32, 0, 0, 0]);
    Event::ClientMessage(ClientMessage {
        send_event: false,
        sequence: 0,
        format: 32,
        window,
        r#type: atom,
        data,
    })
}

fn show_at(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &mut SurfaceSerials,
    window: Window,
    raw: u32,
    serial: u64,
    override_redirect: u8,
) -> Resolved<WlSurfaceId> {
    deliver(wm, state, dispatcher, surfaces, created(window, 30, 40, 10, 12, 0));
    deliver(
        wm,
        state,
        dispatcher,
        surfaces,
        Event::MapNotify(MapNotify {
            send_event: false,
            sequence: 0,
            event: Window(0x100),
            window,
            override_redirect,
        }),
    );
    let surface = buffered_x_root(state, raw, serial, 10, 12);
    let assigned = SurfaceEvent::SerialAssigned { serial, surface };
    surfaces.apply(assigned);
    let atom = serial_atom(wm);
    deliver(wm, state, dispatcher, surfaces, serial_message(window, atom, serial));
    finish_properties(wm, state, dispatcher, surfaces, window);
    surface
}

pub(super) fn set_pid(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &SurfaceSerials,
    window: Window,
    pid: u32,
) {
    deliver_client_pid(
        wm,
        state,
        dispatcher,
        surfaces,
        window,
        Ok(ResQueryClientIdsReply {
            sequence: 0,
            ids: vec![ClientIdValue {
                spec: ClientIdSpec { client: window.0, mask: ClientIdMask::LocalClientPID },
                length: 4,
                value: vec![pid],
            }],
        }),
    );
}

fn deliver_client_pid(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &SurfaceSerials,
    window: Window,
    result: Result<ResQueryClientIdsReply, XReplyError>,
) {
    let mut ctx = WmCtx { run: 1, state, dispatcher, surfaces, client: None };
    wm.handle(WmEvent::ClientPid { window, result }, &mut ctx)
        .unwrap();
}

pub(super) fn deliver_property(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &SurfaceSerials,
    window: Window,
    atom: Atom,
    result: Result<crate::x11::Property, crate::x11::PropertyError>,
) {
    let mut ctx = WmCtx { run: 1, state, dispatcher, surfaces, client: None };
    wm.handle(WmEvent::Property { window, atom, result }, &mut ctx)
        .unwrap();
}

fn finish_properties(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &SurfaceSerials,
    window: Window,
) {
    let atoms = {
        let WmPhase::Ready(ready) = &wm.phase else { panic!("ready") };
        ready.atoms
    };
    for (property, _) in super::props::loads(&atoms) {
        deliver_property(
            wm,
            state,
            dispatcher,
            surfaces,
            window,
            property,
            Ok(crate::x11::Property {
                r#type: Atom(0),
                format: 0,
                data: Vec::new(),
                truncated: false,
            }),
        );
    }
}

pub(super) fn buffered_x_root(
    state: &mut crate::State,
    raw: u32,
    serial: u64,
    width: i32,
    height: i32,
) -> Resolved<WlSurfaceId> {
    let surface = x_surface(state, raw, serial);
    state
        .objects
        .get_mut(surface.object_id())
        .downcast_mut::<WlSurface>()
        .unwrap()
        .test_map(crate::state::ObjectId::from(900 + raw as usize), 0, 0, width, height);
    state.register_root_surface(surface);
    surface
}

pub(super) fn hidden(state: &crate::State, surface: Resolved<WlSurfaceId>) -> bool {
    surface.try_ref(state).unwrap().is_hidden_xwayland_surface()
}

pub(super) fn root_position(state: &crate::State, surface: Resolved<WlSurfaceId>) -> (i32, i32) {
    surface.try_ref(state).unwrap().root_position()
}

pub(super) fn scene_has(state: &crate::State, surface: Resolved<WlSurfaceId>) -> bool {
    state.build_scene_model().entries.iter().any(|entry| {
        entry.root_surface == surface && entry.role == crate::scene::SceneRole::UnmanagedRoot
    })
}

pub(super) fn picked(state: &crate::State, at: (f64, f64)) -> Option<Resolved<WlSurfaceId>> {
    crate::input::pick::scene_pick_at(state, at)
        .surface_focus
        .map(|focus| focus.target.surface)
}

fn property_request(window: Window, property: Atom, ty: Atom) -> Vec<u8> {
    testing::encode(
        &GetProperty {
            delete: 0,
            window,
            property,
            r#type: ty,
            long_offset: 0,
            long_length: 1024,
        },
        0,
    )
}

fn open_with_read(
) -> (Wm, crate::State, Dispatcher, SurfaceSerials, Redispatcher<std::io::Result<ReadWriteCompleted>>)
{
    let (mut wm, mut state, mut dispatcher, surfaces) = drive_to_ready(None);
    let io = drain_io(&mut dispatcher);
    let read = io.reads.into_iter().next().expect("x11 read");
    let (_, dispatch_to) = io.writes.into_iter().next().expect("claim write");
    ack_write(&mut wm, &mut state, &mut dispatcher, &surfaces, dispatch_to);
    (wm, state, dispatcher, surfaces, read)
}

pub(super) fn x_surface(state: &mut crate::State, raw: u32, serial: u64) -> Resolved<WlSurfaceId> {
    let wl_id = WlSurfaceId::from(raw);
    let mut surface = WlSurface::new(wl_id, ClientId::from_raw(1), 1);
    assert!(surface.assign_xwayland_role());
    surface.test_set_xwayland_serial(serial);
    let object_id = state.insert_object(surface);
    Resolved::new(ClientId::from_raw(1), wl_id, object_id)
}

pub(super) fn note_surface(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &SurfaceSerials,
    event: &SurfaceEvent,
) {
    let mut ctx = WmCtx { run: 1, state, dispatcher, surfaces, client: None };
    wm.on_surface_event(event, &mut ctx).unwrap();
}

pub(super) fn configure_request(
    window: Window,
    mask: ConfigWindow,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
) -> Event {
    Event::ConfigureRequest(ConfigureRequest {
        send_event: false,
        sequence: 0,
        stack_mode: StackMode::Above,
        parent: Window(0x100),
        window,
        sibling: Window(0),
        x,
        y,
        width,
        height,
        border_width: 0,
        value_mask: mask,
    })
}

fn drive_to_ready(
    cursor: Option<crate::cursor::CursorImage>,
) -> (Wm, crate::State, Dispatcher, SurfaceSerials) {
    drive_prepared(cursor, |_| {})
}

pub(super) fn drive_prepared(
    cursor: Option<crate::cursor::CursorImage>,
    prepare: impl FnOnce(&mut crate::State),
) -> (Wm, crate::State, Dispatcher, SurfaceSerials) {
    let fd = std::fs::File::open("/dev/null").unwrap();
    let mut state = state_for_tests();
    state
        .seats
        .seat0
        .test_block_cursor_icons(&["default", "left_ptr"]);
    if let Some(image) = cursor {
        state.seats.seat0.test_cache_cursor_icon("default", image);
    }
    prepare(&mut state);
    let mut dispatcher = Dispatcher::default();
    let mut wm = Wm::start(fd.as_raw_fd(), 1, 1, &mut dispatcher);
    let surfaces = SurfaceSerials::default();
    let mut sequence = 1u16;
    let mut next_atom = ATOM_BASE;
    let mut setup_sent = false;
    for _ in 0..6 {
        if matches!(wm.phase, WmPhase::Ready(_)) {
            return (wm, state, dispatcher, surfaces);
        }
        let io = drain_io(&mut dispatcher);
        if !setup_sent {
            assert_eq!(io.writes.len(), 1);
            let (_, expected) = XConnection::new();
            assert_eq!(&*io.writes[0].0, expected.as_slice());
            setup_sent = true;
            ack_write(
                &mut wm,
                &mut state,
                &mut dispatcher,
                &surfaces,
                io.writes.into_iter().next().unwrap().1,
            );
            let read = io.reads.into_iter().next().expect("setup read");
            feed_read(
                &mut wm,
                &mut state,
                &mut dispatcher,
                &surfaces,
                read,
                testing::setup_bytes(Window(0x100), 0x20, 0x1f),
            );
            continue;
        }
        pump_events(&mut wm, &mut state, &mut dispatcher, &surfaces);
        if matches!(wm.phase, WmPhase::Ready(_)) {
            return (wm, state, dispatcher, surfaces);
        }
        assert_eq!(io.writes.len(), 1, "startup batch");
        let (buffer, dispatch_to) = io.writes.into_iter().next().unwrap();
        ack_write(&mut wm, &mut state, &mut dispatcher, &surfaces, dispatch_to);
        let replies = testing::reply_batch(&buffer, &mut sequence, &mut next_atom);
        let read = io.reads.into_iter().next().expect("startup read");
        feed_read(&mut wm, &mut state, &mut dispatcher, &surfaces, read, replies);
        pump_events(&mut wm, &mut state, &mut dispatcher, &surfaces);
    }
    panic!("startup did not become ready");
}

pub(super) fn claim_requests(
    root: Window,
    check: Window,
    clipboard: Window,
    primary: Window,
    atoms: &crate::x11::Atoms,
) -> Vec<Vec<u8>> {
    let mask = EventMask::SubstructureNotify
        .union(EventMask::SubstructureRedirect)
        .union(EventMask::PropertyChange);
    let supported = [
        atoms._NET_WM_STATE,
        atoms._NET_ACTIVE_WINDOW,
        atoms._NET_WM_MOVERESIZE,
        atoms._NET_WM_STATE_FOCUSED,
        atoms._NET_WM_STATE_MODAL,
        atoms._NET_WM_STATE_FULLSCREEN,
        atoms._NET_WM_STATE_MAXIMIZED_VERT,
        atoms._NET_WM_STATE_MAXIMIZED_HORZ,
        atoms._NET_WM_STATE_HIDDEN,
        atoms._NET_CLIENT_LIST,
        atoms._NET_CLIENT_LIST_STACKING,
        atoms._NET_WM_SYNC_REQUEST,
        atoms._NET_WM_PING,
    ];
    let name = change_property_utf8(check, atoms._NET_WM_NAME, atoms.UTF8_STRING, "tema");
    let on_root =
        change_property_u32s(root, atoms._NET_SUPPORTING_WM_CHECK, atoms.WINDOW, &[check.0]);
    let on_check =
        change_property_u32s(check, atoms._NET_SUPPORTING_WM_CHECK, atoms.WINDOW, &[check.0]);
    let advertised = change_property_atoms(root, atoms._NET_SUPPORTED, atoms.ATOM, &supported);
    let active = change_property_u32s(root, atoms._NET_ACTIVE_WINDOW, atoms.WINDOW, &[0]);
    vec![
        testing::encode(
            &ChangeWindowAttributes {
                window: root,
                value_list: ChangeWindowAttributesAux::default().event_mask(mask),
            },
            0,
        ),
        testing::encode(
            &CompositeRedirectSubwindows { window: root, update: Redirect::Manual },
            COMPOSITE_MAJOR_OPCODE,
        ),
        testing::encode(
            &CreateWindow {
                depth: 0,
                wid: check,
                parent: root,
                x: 0,
                y: 0,
                width: 10,
                height: 10,
                border_width: 0,
                class: WindowClass::InputOutput,
                visual: 0,
                value_list: CreateWindowAux::default(),
            },
            0,
        ),
        testing::encode(&name.request(), 0),
        testing::encode(&on_root.request(), 0),
        testing::encode(&on_check.request(), 0),
        testing::encode(
            &XFixesSetClientDisconnectMode { disconnect_mode: ClientDisconnectFlags::Terminate },
            XFIXES_MAJOR_OPCODE,
        ),
        testing::encode(&SetSelectionOwner { owner: check, selection: atoms.WM_S0, time: 0 }, 0),
        testing::encode(
            &SetSelectionOwner { owner: check, selection: atoms._NET_WM_CM_S0, time: 0 },
            0,
        ),
        selection_window_request(clipboard, root),
        testing::encode(
            &XFixesSelectSelectionInput {
                window: clipboard,
                selection: atoms.CLIPBOARD,
                event_mask: selection_event_mask(),
            },
            XFIXES_MAJOR_OPCODE,
        ),
        selection_window_request(primary, root),
        testing::encode(
            &XFixesSelectSelectionInput {
                window: primary,
                selection: atoms.PRIMARY,
                event_mask: selection_event_mask(),
            },
            XFIXES_MAJOR_OPCODE,
        ),
        testing::encode(&advertised.request(), 0),
        testing::encode(&active.request(), 0),
    ]
}

fn selection_event_mask() -> SelectionEventMask {
    SelectionEventMask::SetSelectionOwner
        .union(SelectionEventMask::SelectionWindowDestroy)
        .union(SelectionEventMask::SelectionClientClose)
}

fn selection_window_request(window: Window, parent: Window) -> Vec<u8> {
    testing::encode(
        &CreateWindow {
            depth: 0,
            wid: window,
            parent,
            x: 0,
            y: 0,
            width: 10,
            height: 10,
            border_width: 0,
            class: WindowClass::InputOnly,
            visual: 0,
            value_list: CreateWindowAux::default().event_mask(EventMask::PropertyChange),
        },
        0,
    )
}

fn cursor_requests(image: &CursorImage) -> Vec<Vec<u8>> {
    // 0x20 is the check window. 0x21 and 0x22 are the selection windows.
    let pixmap = Pixmap(0x23);
    let gc = Gcontext(0x24);
    let picture = Picture(0x25);
    let cursor = Cursor(0x26);
    let root = Drawable(0x100);
    let pixels = super::cursor::argb_words(image);
    let width = u16::try_from(image.width).unwrap();
    let height = u16::try_from(image.height).unwrap();
    vec![
        testing::encode(&CreatePixmap { depth: 32, pid: pixmap, drawable: root, width, height }, 0),
        testing::encode(
            &CreateGc {
                cid: gc,
                drawable: Drawable(pixmap.0),
                value_list: CreateGcAux::default(),
            },
            0,
        ),
        testing::encode(
            &PutImage {
                format: ImageFormat::ZPixmap,
                drawable: Drawable(pixmap.0),
                gc,
                width,
                height,
                dst_x: 0,
                dst_y: 0,
                left_pad: 0,
                depth: 32,
                data: &pixels,
            },
            0,
        ),
        testing::encode(
            &RenderCreatePicture {
                pid: picture,
                drawable: Drawable(pixmap.0),
                format: Pictformat(0x51),
                value_list: RenderCreatePictureAux::default(),
            },
            RENDER_MAJOR_OPCODE,
        ),
        testing::encode(
            &RenderCreateCursor {
                cid: cursor,
                source: picture,
                x: u16::try_from(image.hotspot_x).unwrap(),
                y: u16::try_from(image.hotspot_y).unwrap(),
            },
            RENDER_MAJOR_OPCODE,
        ),
        testing::encode(
            &ChangeWindowAttributes {
                window: Window(0x100),
                value_list: ChangeWindowAttributesAux::default().cursor(cursor),
            },
            0,
        ),
        testing::encode(&RenderFreePicture { picture }, RENDER_MAJOR_OPCODE),
        testing::encode(&FreeGc { gc }, 0),
        testing::encode(&FreePixmap { pixmap }, 0),
    ]
}

fn argb_format() -> Pictforminfo {
    Pictforminfo {
        id: Pictformat(0x51),
        r#type: PictType::Direct,
        depth: 32,
        direct: Directformat {
            red_shift: 16,
            red_mask: 0xff,
            green_shift: 8,
            green_mask: 0xff,
            blue_shift: 0,
            blue_mask: 0xff,
            alpha_shift: 24,
            alpha_mask: 0xff,
        },
        colormap: Colormap(0),
    }
}

fn pump_events(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &SurfaceSerials,
) {
    for action in dispatcher.test_take_queued_actions::<XwaylandAction>() {
        apply(wm, state, dispatcher, surfaces, action).unwrap();
    }
}

fn ack_write(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &SurfaceSerials,
    dispatch_to: Redispatcher<std::io::Result<ReadWriteCompleted>>,
) {
    let action = complete(dispatcher, dispatch_to, Ok(completed(Box::new([]))));
    apply(wm, state, dispatcher, surfaces, action).unwrap();
}

fn feed_read(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &SurfaceSerials,
    dispatch_to: Redispatcher<std::io::Result<ReadWriteCompleted>>,
    bytes: Vec<u8>,
) {
    let action = complete(dispatcher, dispatch_to, Ok(completed(bytes.into())));
    apply(wm, state, dispatcher, surfaces, action).unwrap();
}

fn apply(
    wm: &mut Wm,
    state: &mut crate::State,
    dispatcher: &mut Dispatcher,
    surfaces: &SurfaceSerials,
    action: XwaylandAction,
) -> Result<(), super::WmFailure> {
    let XwaylandAction::Wm { event, .. } = action else { panic!("x11 completion is a wm event") };
    let mut ctx = WmCtx { run: 1, state, dispatcher, surfaces, client: None };
    wm.handle(event, &mut ctx)
}

fn complete(
    dispatcher: &mut Dispatcher,
    dispatch_to: Redispatcher<std::io::Result<ReadWriteCompleted>>,
    result: std::io::Result<ReadWriteCompleted>,
) -> XwaylandAction {
    dispatcher.redispatch_to(dispatch_to, result);
    let mut actions = dispatcher.test_take_queued_actions::<XwaylandAction>();
    actions.retain(|action| {
        !matches!(
            action,
            XwaylandAction::KeyboardFocus
                | XwaylandAction::SelectionChanged(_)
                | XwaylandAction::SelectionCancelled { .. }
                | XwaylandAction::Wm { event: WmEvent::Ping { .. }, .. }
        )
    });
    assert_eq!(actions.len(), 1);
    actions.pop().unwrap()
}

struct PendingIo {
    reads: Vec<Redispatcher<std::io::Result<ReadWriteCompleted>>>,
    writes: Vec<(Box<[u8]>, Redispatcher<std::io::Result<ReadWriteCompleted>>)>,
}

fn drain_io(dispatcher: &mut Dispatcher) -> PendingIo {
    let mut reads = Vec::new();
    let mut writes = Vec::new();
    for action in dispatcher.test_take_queued_actions::<IoUringAction>() {
        match action {
            IoUringAction::ReadSome { dispatch_to, .. } => reads.push(dispatch_to),
            IoUringAction::Write { buffer, dispatch_to, .. } => writes.push((buffer, dispatch_to)),
            other => dispatcher.dispatch(other),
        }
    }
    PendingIo { reads, writes }
}

fn completed(buffer: Box<[u8]>) -> ReadWriteCompleted {
    ReadWriteCompleted { fd: 0, offset: 0, buffer }
}

fn wm_is_some(xwayland: &Xwayland) -> bool {
    matches!(xwayland.phase, Phase::Running(ref run) if run.wm.is_some())
}

fn running_with(pidfd: Rc<OwnedFd>) -> (Xwayland, crate::State, Dispatcher) {
    let mut xwayland = Xwayland::new();
    let mut state = state_for_tests();
    let mut dispatcher = Dispatcher::default();
    xwayland
        .process(&mut state, XwaylandAction::Start, &mut dispatcher)
        .unwrap();
    xwayland
        .process(
            &mut state,
            XwaylandAction::ListenReadable { result: Ok(crate::io_uring::ring::PollCompleted {}) },
            &mut dispatcher,
        )
        .unwrap();
    xwayland
        .process(
            &mut state,
            XwaylandAction::Process { run: 1, event: ProcessEvent::Spawned { pid: 42, pidfd } },
            &mut dispatcher,
        )
        .unwrap();
    (xwayland, state, dispatcher)
}

fn sleeping_child() -> (Rc<OwnedFd>, Reap) {
    let pid = match unsafe { nix::unistd::fork() }.expect("fork") {
        nix::unistd::ForkResult::Parent { child } => child,
        nix::unistd::ForkResult::Child => {
            nix::unistd::sleep(30);
            unsafe { libc::_exit(0) }
        }
    };
    let pidfd = crate::process::pidfd_open(pid.as_raw()).expect("pidfd_open");
    let reap = Reap(pidfd.try_clone().expect("dup pidfd"));
    (Rc::new(pidfd), reap)
}

fn pidfd_readable(pidfd: &OwnedFd, timeout_ms: u16) -> bool {
    use std::os::fd::AsFd;
    let mut polls = [nix::poll::PollFd::new(pidfd.as_fd(), nix::poll::PollFlags::POLLIN)];
    nix::poll::poll(&mut polls, timeout_ms).expect("poll") > 0
}

struct Reap(OwnedFd);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = crate::process::pidfd_send_signal(&self.0, libc::SIGKILL);
        let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(self.0.as_raw_fd()) };
        let _ = nix::sys::wait::waitid(
            nix::sys::wait::Id::PIDFd(borrowed),
            nix::sys::wait::WaitPidFlag::WEXITED,
        );
    }
}

#[test]
fn net_wm_ping_root_pong_and_legacy_window_exempt() {
    use std::time::{Duration, Instant};

    let (mut wm, mut state, mut dispatcher, mut surfaces) = open_wm();
    let ready_atoms = super::manage_tests::atoms(&wm);
    let root = match &wm.phase {
        WmPhase::Ready(ready) => ready.root,
        _ => panic!("ready"),
    };

    // 1. Window advertising _NET_WM_PING receives a ping, times out into ANR,
    //    and clears ANR when the client forwards the ClientMessage to root.
    let window = Window(0x50);
    let managed = super::manage_tests::manage_with(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &mut surfaces,
        window,
        80,
        1,
        10,
        12,
        "PingApp",
        "PingClass",
        |atoms, prop| {
            (prop == atoms.WM_PROTOCOLS)
                .then(|| super::manage_tests::cardinals(&[atoms._NET_WM_PING.0]))
        },
    );

    let t0 = Instant::now();
    crate::anr::ping_window(&mut state, managed.window, t0, &mut dispatcher);
    let ping_action = dispatcher
        .test_take_queued_actions::<XwaylandAction>()
        .into_iter()
        .find(|action| {
            matches!(
                action,
                XwaylandAction::Wm { event: WmEvent::Ping { window: w, .. }, .. } if *w == window
            )
        })
        .expect("WmEvent::Ping queued");
    let serial = match &ping_action {
        XwaylandAction::Wm { event: WmEvent::Ping { serial, .. }, .. } => *serial,
        _ => unreachable!(),
    };

    let sent = {
        let mut ctx = WmCtx {
            run: 1,
            state: &mut state,
            dispatcher: &mut dispatcher,
            surfaces: &surfaces,
            client: None,
        };
        wm.handle(
            match ping_action {
                XwaylandAction::Wm { event, .. } => event,
                _ => unreachable!(),
            },
            &mut ctx,
        )
        .unwrap();
        take_writes(&mut wm, &mut state, &mut dispatcher, &surfaces)
    };
    let mut ping_data = ClientMessageData::default();
    ping_data.set_data32([ready_atoms._NET_WM_PING.0, serial, window.0, 0, 0]);
    let ping_msg = ClientMessage {
        send_event: true,
        sequence: 0,
        format: 32,
        window,
        r#type: ready_atoms.WM_PROTOCOLS,
        data: ping_data,
    };
    let ping_bytes = event_bytes(|writer| ping_msg.serialize(writer));
    expect_requests(
        sent,
        vec![testing::encode(
            &SendEvent {
                propagate: 0,
                destination: window,
                event_mask: EventMask::NoEvent,
                event: &ping_bytes,
            },
            0,
        )],
    );

    crate::anr::on_timer_fired(&mut state, t0 + Duration::from_millis(5000), &mut dispatcher);
    assert!(crate::anr::has_unresponsive(&state));

    let mut pong_data = ClientMessageData::default();
    pong_data.set_data32([ready_atoms._NET_WM_PING.0, serial, window.0, 0, 0]);
    deliver(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &surfaces,
        Event::ClientMessage(ClientMessage {
            send_event: false,
            sequence: 0,
            format: 32,
            window: root,
            r#type: ready_atoms.WM_PROTOCOLS,
            data: pong_data,
        }),
    );
    assert!(!crate::anr::has_unresponsive(&state));

    // 2. Legacy window without _NET_WM_PING in WM_PROTOCOLS is immediately resolved
    //    and never flagged ANR.
    let legacy = Window(0x51);
    let legacy_managed = super::manage_tests::manage(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &mut surfaces,
        legacy,
        81,
        2,
        "Legacy",
        "XTerm",
    );
    crate::anr::ping_window(&mut state, legacy_managed.window, t0, &mut dispatcher);
    let legacy_sent = {
        let actions = dispatcher.test_take_queued_actions::<XwaylandAction>();
        let mut ctx = WmCtx {
            run: 1,
            state: &mut state,
            dispatcher: &mut dispatcher,
            surfaces: &surfaces,
            client: None,
        };
        for action in actions {
            if let XwaylandAction::Wm { event: event @ WmEvent::Ping { .. }, .. } = action {
                wm.handle(event, &mut ctx).unwrap();
            }
        }
        take_writes(&mut wm, &mut state, &mut dispatcher, &surfaces)
    };
    assert!(legacy_sent.is_empty());
    crate::anr::on_timer_fired(&mut state, t0 + Duration::from_millis(5000), &mut dispatcher);
    assert!(!crate::anr::has_unresponsive(&state));
}

#[test]
fn kill_window_on_xwayland_dispatches_wm_kill_and_sends_kill_client() {
    let (mut wm, mut state, mut dispatcher, mut surfaces) = open_wm();
    let window = Window(0x60);
    let managed = super::manage_tests::manage(
        &mut wm,
        &mut state,
        &mut dispatcher,
        &mut surfaces,
        window,
        82,
        1,
        "HungX",
        "XApp",
    );
    set_pid(&mut wm, &mut state, &mut dispatcher, &surfaces, window, 4242);

    assert_eq!(
        state
            .toplevel(managed.window)
            .and_then(|toplevel| toplevel.xwayland_pid()),
        Some(4242)
    );

    assert!(crate::anr::kill_window(&mut state, managed.window, &mut dispatcher));
    let kill_action = dispatcher
        .test_take_queued_actions::<XwaylandAction>()
        .into_iter()
        .find(|action| {
            matches!(
                action,
                XwaylandAction::Wm { event: WmEvent::Kill { window: killed }, .. }
                    if *killed == window
            )
        })
        .expect("WmEvent::Kill queued");
    let sent = match kill_action {
        XwaylandAction::Wm { event, .. } => {
            handle_event(&mut wm, &mut state, &mut dispatcher, &surfaces, event)
        }
        _ => unreachable!(),
    };
    expect_requests(sent, vec![testing::encode(&crate::x11::KillClient { resource: window.0 }, 0)]);
}
