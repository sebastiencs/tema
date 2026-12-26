use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    io::Cursor,
    os::fd::{AsRawFd, OwnedFd},
    rc::{Rc, Weak},
    sync::{mpsc, Arc},
    thread::{self, JoinHandle},
};

use pipewire::{
    context::ContextRc,
    core::CoreRc,
    keys,
    main_loop::MainLoopRc,
    properties::properties,
    spa::{
        self,
        param::{
            format::{FormatProperties, MediaSubtype, MediaType},
            video::{VideoFormat, VideoInfoRaw},
            ParamType,
        },
        pod::{
            deserialize::PodDeserializer, serialize::PodSerializer, ChoiceValue, Object, Pod,
            Property, PropertyFlags, Value,
        },
        utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes},
    },
    stream::{Stream, StreamFlags, StreamListener, StreamRc, StreamState},
};

use {
    super::screenshot::{DRM_FORMAT_ABGR8888, DRM_FORMAT_XBGR8888},
    crate::wayland::proto::{wl_shm, DRM_FORMAT_ARGB8888, DRM_FORMAT_XRGB8888},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NegotiatedBufferKind {
    /// Intersected modifiers (when `SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED` is set) or
    /// `[single_modifier]` when already fixated.
    DmaBuf {
        drm_format: u32,
        modifiers: Vec<u64>,
    },
    MemFd {
        drm_format: u32,
    },
}

#[derive(Clone, Debug)]
pub struct StreamVideoSpec {
    pub width: u32,
    pub height: u32,
    pub framerate_num: u32,
    pub framerate_denom: u32,
    /// `(drm_format, modifiers)` advertised by `ext-image-copy-capture-v1` (non-empty enables DMABUF).
    pub dmabuf_formats: Vec<(u32, Vec<u64>)>,
    /// `wl_shm` formats (`0` = ARGB8888, `1` = XRGB8888) for MemFd fallback.
    pub shm_formats: Vec<u32>,
    pub cursor_metadata: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CursorMetaState {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
}

#[derive(Debug)]
pub struct PwPlaneDescriptor {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
    pub size: usize,
}

/// Slot backing a PipeWire buffer (either GBM DMABUF plane fds or an SHM memfd),
/// owned by the stream and shared zero-copy with the Wayland capture session.
#[derive(Debug)]
pub struct PwSlotDescriptor {
    pub slot_id: u64,
    pub planes: Vec<PwPlaneDescriptor>,
    pub width: u32,
    pub height: u32,
    pub drm_format: u32,
    pub modifier: Option<u64>,
}

/// Events pushed from the PipeWire thread back to the Wayland capture worker.
#[derive(Debug)]
pub enum PwStreamEvent {
    /// PipeWire assigned a node ID and is ready to report to `ScreenCast.Start`.
    NodeReady { stream_id: u64, node_id: u32 },
    /// Consumer negotiated format + buffer kind; Wayland worker should allocate slots.
    FormatNegotiated { stream_id: u64, width: u32, height: u32, kind: NegotiatedBufferKind },
    /// Stream entered `Streaming` (true) or `Paused` (false) — gate capture accordingly!
    StreamingChanged { stream_id: u64, active: bool },
    /// PipeWire returned buffer `slot_id` to the producer pool (ready for next capture).
    BufferAvailable { stream_id: u64, slot_id: u64 },
    /// Stream encountered an unrecoverable error or closed.
    StreamError { stream_id: u64, message: String },
}

/// Commands sent from the Wayland worker to the lazy PipeWire thread.
#[derive(Debug)]
pub enum PwStreamCommand {
    CreateStream {
        stream_id: u64,
        name: String,
        spec: StreamVideoSpec,
    },
    UpdateSpec {
        stream_id: u64,
        spec: StreamVideoSpec,
    },
    /// Attach newly allocated zero-copy buffer slots (after `FormatNegotiated`).
    ProvideSlots {
        stream_id: u64,
        slots: Vec<PwSlotDescriptor>,
    },
    /// Deliver a freshly captured frame in `slot_id` (zero-copy!).
    DeliverFrame {
        stream_id: u64,
        slot_id: u64,
        pts_ns: i64,
        cursor: Option<CursorMetaState>,
    },
    DestroyStream {
        stream_id: u64,
    },
    Shutdown,
}

/// Converts a little-endian DRM fourcc format to the matching SPA `VideoFormat`.
pub fn drm_format_to_spa_video_format(drm_format: u32) -> Option<VideoFormat> {
    match drm_format {
        DRM_FORMAT_ARGB8888 => Some(VideoFormat::BGRA),
        DRM_FORMAT_XRGB8888 => Some(VideoFormat::BGRx),
        DRM_FORMAT_ABGR8888 => Some(VideoFormat::RGBA),
        DRM_FORMAT_XBGR8888 => Some(VideoFormat::RGBx),
        _ => None,
    }
}

/// Converts a SPA `VideoFormat` to the matching little-endian DRM fourcc format.
pub fn spa_video_format_to_drm_format(fmt: VideoFormat) -> Option<u32> {
    match fmt {
        VideoFormat::BGRA => Some(DRM_FORMAT_ARGB8888),
        VideoFormat::BGRx => Some(DRM_FORMAT_XRGB8888),
        VideoFormat::RGBA => Some(DRM_FORMAT_ABGR8888),
        VideoFormat::RGBx => Some(DRM_FORMAT_XBGR8888),
        _ => None,
    }
}

/// Converts a `wl_shm` format code to the matching DRM fourcc format.
pub fn shm_format_to_drm_format(shm_format: u32) -> Option<u32> {
    match shm_format {
        wl_shm::FORMAT_ARGB8888 => Some(DRM_FORMAT_ARGB8888),
        wl_shm::FORMAT_XRGB8888 => Some(DRM_FORMAT_XRGB8888),
        DRM_FORMAT_ABGR8888 => Some(DRM_FORMAT_ABGR8888),
        DRM_FORMAT_XBGR8888 => Some(DRM_FORMAT_XBGR8888),
        _ => None,
    }
}

/// Converts a DRM fourcc format to the matching `wl_shm` format code.
pub fn drm_format_to_shm_format(drm_format: u32) -> Option<u32> {
    match drm_format {
        DRM_FORMAT_ARGB8888 => Some(wl_shm::FORMAT_ARGB8888),
        DRM_FORMAT_XRGB8888 => Some(wl_shm::FORMAT_XRGB8888),
        DRM_FORMAT_ABGR8888 => Some(DRM_FORMAT_ABGR8888),
        DRM_FORMAT_XBGR8888 => Some(DRM_FORMAT_XBGR8888),
        _ => None,
    }
}

fn serialize_object_pod(obj: Object) -> Option<Vec<u8>> {
    match PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(obj)) {
        Ok((cursor, _)) => Some(cursor.into_inner()),
        Err(err) => {
            log::warn!("failed to serialize SPA object pod: {err:?}");
            None
        }
    }
}

fn build_video_raw_format_pod(
    spa_format: VideoFormat,
    width: u32,
    height: u32,
    framerate_num: u32,
    framerate_denom: u32,
    modifier_prop: Option<Property>,
) -> Option<Vec<u8>> {
    let denom = framerate_denom.max(1);
    let default_fps = Fraction { num: framerate_num, denom };
    let max_fps_default =
        if framerate_num == 0 { Fraction { num: 60, denom: 1 } } else { default_fps };
    let max_fps_upper = Fraction {
        num: if denom == 1 { framerate_num.max(240) } else { 240 },
        denom: 1,
    };

    let mut properties = vec![
        Property::new(
            FormatProperties::MediaType.as_raw(),
            Value::Id(Id(MediaType::Video.as_raw())),
        ),
        Property::new(
            FormatProperties::MediaSubtype.as_raw(),
            Value::Id(Id(MediaSubtype::Raw.as_raw())),
        ),
        Property::new(FormatProperties::VideoFormat.as_raw(), Value::Id(Id(spa_format.as_raw()))),
        Property::new(
            FormatProperties::VideoSize.as_raw(),
            Value::Rectangle(Rectangle { width, height }),
        ),
        Property::new(
            FormatProperties::VideoFramerate.as_raw(),
            Value::Choice(ChoiceValue::Fraction(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: default_fps,
                    min: Fraction { num: 0, denom: 1 },
                    max: max_fps_upper,
                },
            ))),
        ),
        Property::new(
            FormatProperties::VideoMaxFramerate.as_raw(),
            Value::Choice(ChoiceValue::Fraction(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: max_fps_default,
                    min: Fraction { num: 1, denom: 1 },
                    max: max_fps_upper,
                },
            ))),
        ),
    ];
    if let Some(mod_prop) = modifier_prop {
        properties.push(mod_prop);
    }
    serialize_object_pod(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties,
    })
}

fn build_shm_fallback_pods(spec: &StreamVideoSpec, width: u32, height: u32) -> Vec<Vec<u8>> {
    let mut pods = Vec::new();
    for &shm_fmt in &spec.shm_formats {
        let Some(drm_fmt) = shm_format_to_drm_format(shm_fmt) else {
            continue;
        };
        let Some(spa_fmt) = drm_format_to_spa_video_format(drm_fmt) else {
            continue;
        };
        if let Some(bytes) = build_video_raw_format_pod(
            spa_fmt,
            width,
            height,
            spec.framerate_num,
            spec.framerate_denom,
            None,
        ) {
            pods.push(bytes);
        }
    }
    pods
}

/// Builds ordered `SPA_PARAM_EnumFormat` pods: DMABUF formats (with `MANDATORY | DONT_FIXATE`
/// modifier choices) first, followed by SHM fallback formats without a modifier property.
pub fn build_format_param_pods(spec: &StreamVideoSpec) -> Vec<Vec<u8>> {
    let mut pods = Vec::new();
    let dmabuf_mod_flags = PropertyFlags::from_bits_retain(
        spa::sys::SPA_POD_PROP_FLAG_MANDATORY | spa::sys::SPA_POD_PROP_FLAG_DONT_FIXATE,
    );

    for (drm_fmt, modifiers) in &spec.dmabuf_formats {
        if modifiers.is_empty() {
            continue;
        }
        let Some(spa_fmt) = drm_format_to_spa_video_format(*drm_fmt) else {
            continue;
        };
        let default = modifiers[0] as i64;
        // SPA_CHOICE_Enum requires at least 2 entries (default + alternatives) and SPA compares
        // candidates starting at index 1, so include all modifiers in `alternatives`.
        let alternatives: Vec<i64> = modifiers.iter().map(|&m| m as i64).collect();
        let mod_prop = Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: dmabuf_mod_flags,
            value: Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum { default, alternatives },
            ))),
        };
        if let Some(bytes) = build_video_raw_format_pod(
            spa_fmt,
            spec.width,
            spec.height,
            spec.framerate_num,
            spec.framerate_denom,
            Some(mod_prop),
        ) {
            pods.push(bytes);
        }
    }

    pods.extend(build_shm_fallback_pods(spec, spec.width, spec.height));
    pods
}

fn build_fixated_format_param_pods(
    spec: &StreamVideoSpec,
    width: u32,
    height: u32,
    drm_format: u32,
    chosen_modifier: u64,
) -> Vec<Vec<u8>> {
    let mut pods = Vec::new();
    if let Some(spa_fmt) = drm_format_to_spa_video_format(drm_format) {
        let mod_prop = Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY,
            value: Value::Long(chosen_modifier as i64),
        };
        if let Some(bytes) = build_video_raw_format_pod(
            spa_fmt,
            width,
            height,
            spec.framerate_num,
            spec.framerate_denom,
            Some(mod_prop),
        ) {
            pods.push(bytes);
        }
    }
    pods.extend(build_shm_fallback_pods(spec, width, height));
    pods
}

fn build_meta_param_pod(meta_type: u32, meta_size: usize) -> Option<Vec<u8>> {
    serialize_object_pod(Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property::new(spa::sys::SPA_PARAM_META_type, Value::Id(Id(meta_type))),
            Property::new(spa::sys::SPA_PARAM_META_size, Value::Int(meta_size as i32)),
        ],
    })
}

fn build_buffers_and_meta_pods(slots: &[PwSlotDescriptor], cursor_metadata: bool) -> Vec<Vec<u8>> {
    let Some(first) = slots.first() else {
        return Vec::new();
    };
    let n = slots.len() as i32;
    let blocks = first.planes.len() as i32;
    let is_dmabuf = first.modifier.is_some();
    let data_type = if is_dmabuf { spa::sys::SPA_DATA_DmaBuf } else { spa::sys::SPA_DATA_MemFd };
    let data_type_mask = (1_u32 << data_type) as i32;

    let mut buffer_props = vec![
        Property::new(
            spa::sys::SPA_PARAM_BUFFERS_buffers,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range { default: n, min: 1, max: n },
            ))),
        ),
        Property::new(spa::sys::SPA_PARAM_BUFFERS_blocks, Value::Int(blocks)),
    ];
    if !is_dmabuf {
        let plane_size = first.planes.first().map_or(0, |p| p.size) as i32;
        let stride = first.planes.first().map_or(0, |p| p.stride) as i32;
        buffer_props.push(Property::new(spa::sys::SPA_PARAM_BUFFERS_size, Value::Int(plane_size)));
        buffer_props.push(Property::new(spa::sys::SPA_PARAM_BUFFERS_stride, Value::Int(stride)));
        buffer_props.push(Property::new(spa::sys::SPA_PARAM_BUFFERS_align, Value::Int(16)));
    }
    buffer_props.push(Property::new(
        spa::sys::SPA_PARAM_BUFFERS_dataType,
        Value::Choice(ChoiceValue::Int(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Flags { default: data_type_mask, flags: Vec::new() },
        ))),
    ));

    let mut pods = Vec::new();
    if let Some(buffers_pod) = serialize_object_pod(Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: buffer_props,
    }) {
        pods.push(buffers_pod);
    }

    if let Some(header_pod) = build_meta_param_pod(
        spa::sys::SPA_META_Header,
        std::mem::size_of::<spa::sys::spa_meta_header>(),
    ) {
        pods.push(header_pod);
    }
    if let Some(crop_pod) = build_meta_param_pod(
        spa::sys::SPA_META_VideoCrop,
        std::mem::size_of::<spa::sys::spa_meta_region>(),
    ) {
        pods.push(crop_pod);
    }
    if cursor_metadata {
        if let Some(cursor_pod) = build_meta_param_pod(
            spa::sys::SPA_META_Cursor,
            std::mem::size_of::<spa::sys::spa_meta_cursor>(),
        ) {
            pods.push(cursor_pod);
        }
    }

    pods
}

fn extract_modifiers_from_format_pod(pod: &Pod) -> Vec<u64> {
    let Ok((_, Value::Object(obj))) = PodDeserializer::deserialize_any_from(pod.as_bytes()) else {
        return Vec::new();
    };
    let Some(prop) = obj
        .properties
        .into_iter()
        .find(|p| p.key == FormatProperties::VideoModifier.as_raw())
    else {
        return Vec::new();
    };

    match prop.value {
        Value::Long(m) => vec![m as u64],
        Value::Choice(ChoiceValue::Long(Choice(_, choice_enum))) => match choice_enum {
            ChoiceEnum::None(m) => vec![m as u64],
            ChoiceEnum::Enum { default, alternatives } => {
                let mut out = vec![default as u64];
                for m in alternatives {
                    let u = m as u64;
                    if !out.contains(&u) {
                        out.push(u);
                    }
                }
                out
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn write_wakeup_byte(write_fd: &OwnedFd) {
    let byte = [1u8; 1];
    loop {
        let n = unsafe { libc::write(write_fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

#[derive(Clone)]
struct EventEmitter {
    event_tx: async_channel::Sender<PwStreamEvent>,
    wakeup_fd: Arc<OwnedFd>,
}

impl EventEmitter {
    fn emit(&self, event: PwStreamEvent) {
        let _ = self.event_tx.try_send(event);
        write_wakeup_byte(&self.wakeup_fd);
    }
}

fn update_stream_params(stream: &Stream, pod_bytes: &[Vec<u8>]) -> Result<(), String> {
    let mut pods: Vec<&Pod> = pod_bytes
        .iter()
        .filter_map(|b| Pod::from_bytes(b))
        .collect();
    if pods.is_empty() {
        return Err("no valid SPA pods to update stream parameters".to_string());
    }
    stream
        .update_params(&mut pods)
        .map_err(|err| format!("stream.update_params failed: {err}"))
}

struct StreamEntry {
    // Drop `_listener` before `stream` so callbacks unhook before `pw_stream` is destroyed.
    _listener: Option<StreamListener<()>>,
    stream: StreamRc,
    spec: StreamVideoSpec,
    node_ready_sent: bool,
    streaming: bool,
    fixation_pending: bool,
    pending_fixated_slots: Option<Vec<PwSlotDescriptor>>,
    unattached_slots: VecDeque<PwSlotDescriptor>,
    attached_slots: HashMap<usize, PwSlotDescriptor>,
    slot_to_buf: HashMap<u64, usize>,
    dequeued_bufs: HashMap<u64, *mut pipewire::sys::pw_buffer>,
    frame_seq: u64,
}

fn drain_available_buffers(
    stream_id: u64,
    stream: &Stream,
    entry_rc: &Rc<RefCell<StreamEntry>>,
    emitter: &EventEmitter,
) {
    loop {
        // SAFETY: Called on the PipeWire main loop thread for this stream.
        let pw_buf = unsafe { stream.dequeue_raw_buffer() };
        if pw_buf.is_null() {
            break;
        }

        let slot_id = {
            let mut entry = entry_rc.borrow_mut();
            let Some(slot_id) = entry
                .attached_slots
                .get(&(pw_buf as usize))
                .map(|s| s.slot_id)
            else {
                // Buffer is not in our attached map (e.g. removed); skip cleanly.
                continue;
            };
            entry.dequeued_bufs.insert(slot_id, pw_buf);
            slot_id
        };

        emitter.emit(PwStreamEvent::BufferAvailable { stream_id, slot_id });
    }
}

fn take_matching_fixated_slots(
    pending: &mut Option<Vec<PwSlotDescriptor>>,
    width: u32,
    height: u32,
    drm_format: u32,
    modifier: u64,
) -> Option<Vec<PwSlotDescriptor>> {
    let slots = pending.take()?;
    if slots.first().is_some_and(|s| {
        (s.width, s.height, s.drm_format, s.modifier) == (width, height, drm_format, Some(modifier))
    }) {
        Some(slots)
    } else {
        None
    }
}

fn create_pw_stream(
    core: &CoreRc,
    stream_id: u64,
    name: String,
    spec: StreamVideoSpec,
    emitter: EventEmitter,
) -> Result<Rc<RefCell<StreamEntry>>, String> {
    let props = properties! {
        *keys::MEDIA_TYPE => "Video",
        *keys::MEDIA_CATEGORY => "Capture",
        *keys::MEDIA_ROLE => "Screen",
        *keys::MEDIA_CLASS => "Video/Source",
        *keys::MEDIA_NAME => name.as_str(),
    };
    let stream = StreamRc::new(core.clone(), &name, props)
        .map_err(|err| format!("StreamRc::new failed: {err}"))?;

    let initial_pods = build_format_param_pods(&spec);
    if initial_pods.is_empty() {
        return Err("no supported DMABUF or SHM video formats in StreamVideoSpec".to_string());
    }

    let entry_rc = Rc::new(RefCell::new(StreamEntry {
        _listener: None,
        stream: stream.clone(),
        spec,
        node_ready_sent: false,
        streaming: false,
        fixation_pending: false,
        pending_fixated_slots: None,
        unattached_slots: VecDeque::new(),
        attached_slots: HashMap::new(),
        slot_to_buf: HashMap::new(),
        dequeued_bufs: HashMap::new(),
        frame_seq: 0,
    }));

    let weak_state: Weak<RefCell<StreamEntry>> = Rc::downgrade(&entry_rc);
    let weak_param: Weak<RefCell<StreamEntry>> = Rc::downgrade(&entry_rc);
    let weak_add: Weak<RefCell<StreamEntry>> = Rc::downgrade(&entry_rc);
    let weak_remove: Weak<RefCell<StreamEntry>> = Rc::downgrade(&entry_rc);
    let weak_process: Weak<RefCell<StreamEntry>> = Rc::downgrade(&entry_rc);

    let emit_state = emitter.clone();
    let emit_param = emitter.clone();
    let emit_process = emitter;

    let listener = stream
        .add_local_listener::<()>()
        .state_changed(move |stream, _, _old, new| {
            let Some(entry_rc) = weak_state.upgrade() else {
                return;
            };

            let mut node_ready = None;
            let mut streaming_changed = None;
            let mut stream_err = None;
            let should_drain;

            {
                let mut entry = entry_rc.borrow_mut();
                let node_id = stream.node_id();
                if !entry.node_ready_sent && node_id != spa::sys::SPA_ID_INVALID {
                    entry.node_ready_sent = true;
                    node_ready = Some(node_id);
                }

                let active = matches!(new, StreamState::Streaming);
                if active != entry.streaming {
                    entry.streaming = active;
                    streaming_changed = Some(active);
                }
                should_drain = active;

                if let StreamState::Error(ref msg) = new {
                    stream_err = Some(msg.clone());
                }
            }

            if let Some(node_id) = node_ready {
                emit_state.emit(PwStreamEvent::NodeReady { stream_id, node_id });
            }
            if let Some(active) = streaming_changed {
                emit_state.emit(PwStreamEvent::StreamingChanged { stream_id, active });
            }
            if should_drain {
                drain_available_buffers(stream_id, stream, &entry_rc, &emit_state);
            }
            if let Some(message) = stream_err {
                emit_state.emit(PwStreamEvent::StreamError { stream_id, message });
            }
        })
        .param_changed(move |stream, _, id, param| {
            if id != ParamType::Format.as_raw() {
                return;
            }
            let Some(pod) = param else {
                return;
            };
            let Some(entry_rc) = weak_param.upgrade() else {
                return;
            };

            let mut info = VideoInfoRaw::new();
            if let Err(err) = info.parse(pod) {
                emit_param.emit(PwStreamEvent::StreamError {
                    stream_id,
                    message: format!("failed to parse negotiated SPA video format: {err:?}"),
                });
                return;
            }

            let Some(drm_format) = spa_video_format_to_drm_format(info.format()) else {
                emit_param.emit(PwStreamEvent::StreamError {
                    stream_id,
                    message: format!("unsupported negotiated SPA video format {:?}", info.format()),
                });
                return;
            };

            let width = info.size().width;
            let height = info.size().height;
            let raw_flags = info.flags().bits();

            if (raw_flags & spa::sys::SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED) != 0 {
                let modifiers = extract_modifiers_from_format_pod(pod);
                {
                    let mut entry = entry_rc.borrow_mut();
                    entry.fixation_pending = true;
                    entry.pending_fixated_slots = None;
                }
                emit_param.emit(PwStreamEvent::FormatNegotiated {
                    stream_id,
                    width,
                    height,
                    kind: NegotiatedBufferKind::DmaBuf { drm_format, modifiers },
                });
            } else if (raw_flags & spa::sys::SPA_VIDEO_FLAG_MODIFIER) != 0 {
                let stashed_pods = {
                    let mut entry = entry_rc.borrow_mut();
                    entry.fixation_pending = false;
                    if let Some(slots) = take_matching_fixated_slots(
                        &mut entry.pending_fixated_slots,
                        width,
                        height,
                        drm_format,
                        info.modifier(),
                    ) {
                        let pods = build_buffers_and_meta_pods(&slots, entry.spec.cursor_metadata);
                        entry.unattached_slots = slots.into();
                        Some(pods)
                    } else {
                        None
                    }
                };

                if let Some(pods) = stashed_pods {
                    if let Err(msg) = update_stream_params(stream, &pods) {
                        emit_param.emit(PwStreamEvent::StreamError { stream_id, message: msg });
                    }
                } else {
                    emit_param.emit(PwStreamEvent::FormatNegotiated {
                        stream_id,
                        width,
                        height,
                        kind: NegotiatedBufferKind::DmaBuf {
                            drm_format,
                            modifiers: vec![info.modifier()],
                        },
                    });
                }
            } else {
                {
                    let mut entry = entry_rc.borrow_mut();
                    entry.fixation_pending = false;
                    entry.pending_fixated_slots = None;
                }
                emit_param.emit(PwStreamEvent::FormatNegotiated {
                    stream_id,
                    width,
                    height,
                    kind: NegotiatedBufferKind::MemFd { drm_format },
                });
            }
        })
        .add_buffer(move |_stream, _, pw_buf| {
            let Some(entry_rc) = weak_add.upgrade() else {
                return;
            };
            if pw_buf.is_null() {
                return;
            }
            let mut entry = entry_rc.borrow_mut();
            let Some(slot) = entry.unattached_slots.pop_front() else {
                log::warn!("PipeWire stream {stream_id} add_buffer called with no pending slots");
                return;
            };

            // SAFETY: `pw_buf` is non-null and owned by PipeWire until `remove_buffer`.
            let spa_buf = unsafe { (*pw_buf).buffer };
            if spa_buf.is_null() {
                log::warn!("PipeWire stream {stream_id} add_buffer received null spa_buffer");
                return;
            }

            let is_dmabuf = slot.modifier.is_some();
            let spa_data_type =
                if is_dmabuf { spa::sys::SPA_DATA_DmaBuf } else { spa::sys::SPA_DATA_MemFd };
            let data_flags = if is_dmabuf {
                spa::sys::SPA_DATA_FLAG_READABLE
            } else {
                spa::sys::SPA_DATA_FLAG_READABLE | spa::sys::SPA_DATA_FLAG_MAPPABLE
            };

            // SAFETY: `spa_buf` is valid for `n_datas` entries allocated by PipeWire.
            let n_datas = unsafe { (*spa_buf).n_datas } as usize;
            let count = n_datas.min(slot.planes.len());
            for (i, plane) in slot.planes.iter().take(count).enumerate() {
                // SAFETY: `i < n_datas`, so `datas.add(i)` is within the `spa_data` array.
                let data = unsafe { &mut *(*spa_buf).datas.add(i) };
                data.type_ = spa_data_type;
                data.flags = data_flags;
                data.fd = plane.fd.as_raw_fd() as i64;
                data.mapoffset = 0;
                data.maxsize = plane.size as u32;
                data.data = std::ptr::null_mut();
                if !data.chunk.is_null() {
                    // SAFETY: `data.chunk` is allocated by PipeWire for each `spa_data`.
                    unsafe {
                        (*data.chunk).offset = plane.offset;
                        (*data.chunk).stride = plane.stride as i32;
                        (*data.chunk).size = plane.size as u32;
                        (*data.chunk).flags = spa::sys::SPA_CHUNK_FLAG_NONE as i32;
                    }
                }
            }

            let slot_id = slot.slot_id;
            let key = pw_buf as usize;
            entry.slot_to_buf.insert(slot_id, key);
            entry.attached_slots.insert(key, slot);
        })
        .remove_buffer(move |_stream, _, pw_buf| {
            let Some(entry_rc) = weak_remove.upgrade() else {
                return;
            };
            if pw_buf.is_null() {
                return;
            }
            let removed_slot = {
                let mut entry = entry_rc.borrow_mut();
                let key = pw_buf as usize;
                let removed = entry.attached_slots.remove(&key);
                if let Some(ref slot) = removed {
                    entry.slot_to_buf.remove(&slot.slot_id);
                    entry.dequeued_bufs.remove(&slot.slot_id);
                }
                removed
            };

            // Clear raw fd references in `spa_data` before dropping `OwnedFd`s in `removed_slot`.
            // SAFETY: `pw_buf` and its `spa_buffer` remain valid for the duration of `remove_buffer`.
            let spa_buf = unsafe { (*pw_buf).buffer };
            if !spa_buf.is_null() {
                let n_datas = unsafe { (*spa_buf).n_datas } as usize;
                for i in 0..n_datas {
                    let data = unsafe { &mut *(*spa_buf).datas.add(i) };
                    data.fd = -1;
                }
            }
            drop(removed_slot);
        })
        .process(move |stream, _| {
            let Some(entry_rc) = weak_process.upgrade() else {
                return;
            };
            drain_available_buffers(stream_id, stream, &entry_rc, &emit_process);
        })
        .register()
        .map_err(|err| format!("StreamListener::register failed: {err}"))?;

    entry_rc.borrow_mut()._listener = Some(listener);

    let mut connect_pods: Vec<&Pod> = initial_pods
        .iter()
        .filter_map(|b| Pod::from_bytes(b))
        .collect();
    stream
        .connect(
            spa::utils::Direction::Output,
            None,
            StreamFlags::ALLOC_BUFFERS | StreamFlags::DRIVER,
            &mut connect_pods,
        )
        .map_err(|err| format!("stream.connect failed: {err}"))?;

    Ok(entry_rc)
}

fn handle_provide_slots(
    stream_id: u64,
    slots: Vec<PwSlotDescriptor>,
    entry_rc: &Rc<RefCell<StreamEntry>>,
    emitter: &EventEmitter,
) {
    if slots.is_empty() {
        emitter.emit(PwStreamEvent::StreamError {
            stream_id,
            message: "ProvideSlots called with empty slot list".to_string(),
        });
        return;
    }

    let (stream, pod_bytes) = {
        let mut entry = entry_rc.borrow_mut();
        let stream = entry.stream.clone();
        if entry.fixation_pending {
            if let Some(chosen_mod) = slots[0].modifier {
                let width = slots[0].width;
                let height = slots[0].height;
                let drm_format = slots[0].drm_format;
                let fixated_pods = build_fixated_format_param_pods(
                    &entry.spec,
                    width,
                    height,
                    drm_format,
                    chosen_mod,
                );
                entry.pending_fixated_slots = Some(slots);
                entry.fixation_pending = false;
                (stream, fixated_pods)
            } else {
                entry.fixation_pending = false;
                entry.pending_fixated_slots = None;
                let pods = build_buffers_and_meta_pods(&slots, entry.spec.cursor_metadata);
                entry.unattached_slots = slots.into();
                (stream, pods)
            }
        } else {
            entry.pending_fixated_slots = None;
            let pods = build_buffers_and_meta_pods(&slots, entry.spec.cursor_metadata);
            entry.unattached_slots = slots.into();
            (stream, pods)
        }
    };

    if let Err(msg) = update_stream_params(&stream, &pod_bytes) {
        emitter.emit(PwStreamEvent::StreamError { stream_id, message: msg });
    }
}

fn handle_deliver_frame(
    slot_id: u64,
    pts_ns: i64,
    cursor: Option<CursorMetaState>,
    entry_rc: &Rc<RefCell<StreamEntry>>,
) {
    let (stream, pw_buf, seq, slot_w, slot_h, plane_chunks) = {
        let mut entry = entry_rc.borrow_mut();
        let Some(pw_buf) = entry.dequeued_bufs.remove(&slot_id) else {
            // Stale or already-queued slot; ignore cleanly.
            return;
        };
        let key = pw_buf as usize;
        let Some(slot) = entry.attached_slots.get(&key) else {
            return;
        };
        let slot_w = slot.width;
        let slot_h = slot.height;
        let plane_chunks: Vec<(u32, i32, u32)> = slot
            .planes
            .iter()
            .map(|p| (p.offset, p.stride as i32, p.size as u32))
            .collect();
        entry.frame_seq = entry.frame_seq.wrapping_add(1);
        (entry.stream.clone(), pw_buf, entry.frame_seq, slot_w, slot_h, plane_chunks)
    };

    // SAFETY: `pw_buf` was dequeued from `stream` and is still attached (`attached_slots` contains `key`).
    let spa_buf = unsafe { (*pw_buf).buffer };
    if !spa_buf.is_null() {
        // Re-populate every plane's `spa_chunk` before queuing (PipeWire/consumers may reset chunk fields on recycle).
        let n_datas = unsafe { (*spa_buf).n_datas } as usize;
        for (i, &(offset, stride, size)) in plane_chunks.iter().take(n_datas).enumerate() {
            let data = unsafe { &mut *(*spa_buf).datas.add(i) };
            if !data.chunk.is_null() {
                unsafe {
                    (*data.chunk).offset = offset;
                    (*data.chunk).stride = stride;
                    (*data.chunk).size = size;
                    (*data.chunk).flags = spa::sys::SPA_CHUNK_FLAG_NONE as i32;
                }
            }
        }

        let header_ptr = unsafe {
            spa::sys::spa_buffer_find_meta_data(
                spa_buf,
                spa::sys::SPA_META_Header,
                std::mem::size_of::<spa::sys::spa_meta_header>(),
            )
        }
        .cast::<spa::sys::spa_meta_header>();
        if !header_ptr.is_null() {
            // SAFETY: `spa_buffer_find_meta_data` verified `size >= size_of::<spa_meta_header>()`.
            unsafe {
                (*header_ptr).flags = 0;
                (*header_ptr).offset = 0;
                (*header_ptr).pts = pts_ns;
                (*header_ptr).dts_offset = 0;
                (*header_ptr).seq = seq;
            }
        }

        let crop_ptr = unsafe {
            spa::sys::spa_buffer_find_meta_data(
                spa_buf,
                spa::sys::SPA_META_VideoCrop,
                std::mem::size_of::<spa::sys::spa_meta_region>(),
            )
        }
        .cast::<spa::sys::spa_meta_region>();
        if !crop_ptr.is_null() {
            // SAFETY: `spa_buffer_find_meta_data` verified `size >= size_of::<spa_meta_region>()`.
            unsafe {
                (*crop_ptr).region = spa::sys::spa_region {
                    position: spa::sys::spa_point { x: 0, y: 0 },
                    size: spa::sys::spa_rectangle { width: slot_w, height: slot_h },
                };
            }
        }

        let cursor_ptr = unsafe {
            spa::sys::spa_buffer_find_meta_data(
                spa_buf,
                spa::sys::SPA_META_Cursor,
                std::mem::size_of::<spa::sys::spa_meta_cursor>(),
            )
        }
        .cast::<spa::sys::spa_meta_cursor>();
        if !cursor_ptr.is_null() {
            // SAFETY: `spa_buffer_find_meta_data` verified `size >= size_of::<spa_meta_cursor>()`.
            unsafe {
                match cursor {
                    Some(c) if c.visible => {
                        (*cursor_ptr).id = 1;
                        (*cursor_ptr).flags = 0;
                        (*cursor_ptr).position = spa::sys::spa_point { x: c.x, y: c.y };
                        (*cursor_ptr).hotspot =
                            spa::sys::spa_point { x: c.hotspot_x, y: c.hotspot_y };
                        (*cursor_ptr).bitmap_offset = 0;
                    }
                    _ => {
                        (*cursor_ptr).id = 0;
                        (*cursor_ptr).flags = 0;
                        (*cursor_ptr).position = spa::sys::spa_point { x: 0, y: 0 };
                        (*cursor_ptr).hotspot = spa::sys::spa_point { x: 0, y: 0 };
                        (*cursor_ptr).bitmap_offset = 0;
                    }
                }
            }
        }
    }

    if seq == 1 {
        log::info!(
            "PipeWire ScreenCast delivered first frame ({slot_w}x{slot_h}, planes={}, pts_ns={pts_ns})",
            plane_chunks.len()
        );
    }

    // SAFETY: `pw_buf` belongs to `stream` and was dequeued via `dequeue_raw_buffer`.
    unsafe {
        stream.queue_raw_buffer(pw_buf);
        pipewire::sys::pw_stream_trigger_process(stream.as_raw_ptr());
    }
}

fn destroy_stream_entry(entry_rc: Rc<RefCell<StreamEntry>>) {
    let stream = entry_rc.borrow().stream.clone();
    let _ = stream.disconnect();
    drop(stream);
    drop(entry_rc);
}

fn run_pipewire_thread(
    rx: pipewire::channel::Receiver<PwStreamCommand>,
    emitter: EventEmitter,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    let mainloop = match MainLoopRc::new(None) {
        Ok(ml) => ml,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire MainLoopRc::new failed: {err}")));
            return;
        }
    };

    let context = match ContextRc::new(&mainloop, None) {
        Ok(ctx) => ctx,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire ContextRc::new failed: {err}")));
            return;
        }
    };

    let core = match context.connect_rc(None) {
        Ok(core) => core,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire connect_rc failed: {err}")));
            return;
        }
    };

    let streams: Rc<RefCell<HashMap<u64, Rc<RefCell<StreamEntry>>>>> =
        Rc::new(RefCell::new(HashMap::new()));

    let _core_listener = {
        let ml = mainloop.clone();
        let streams_err = Rc::clone(&streams);
        let emit_err = emitter.clone();
        core.add_listener_local()
            .error(move |id, _seq, res, message| {
                if id == 0 {
                    log::warn!("PipeWire ScreenCast core fatal error ({res}): {message}");
                    let ids: Vec<u64> = streams_err.borrow().keys().copied().collect();
                    for stream_id in ids {
                        emit_err.emit(PwStreamEvent::StreamError {
                            stream_id,
                            message: format!("PipeWire core fatal error ({res}): {message}"),
                        });
                    }
                    let drained: Vec<_> =
                        streams_err.borrow_mut().drain().map(|(_, e)| e).collect();
                    for entry_rc in drained {
                        destroy_stream_entry(entry_rc);
                    }
                    ml.quit();
                } else {
                    log::debug!("PipeWire ScreenCast object {id} error ({res}): {message}");
                }
            })
            .register()
    };

    let _cmd_receiver = {
        let ml = mainloop.clone();
        let core_cmd = core.clone();
        let streams_cmd = Rc::clone(&streams);
        let emit_cmd = emitter;

        rx.attach(mainloop.loop_(), move |cmd| match cmd {
            PwStreamCommand::CreateStream { stream_id, name, spec } => {
                if let Some(prev) = streams_cmd.borrow_mut().remove(&stream_id) {
                    destroy_stream_entry(prev);
                }
                match create_pw_stream(&core_cmd, stream_id, name, spec, emit_cmd.clone()) {
                    Ok(entry_rc) => {
                        streams_cmd.borrow_mut().insert(stream_id, entry_rc);
                    }
                    Err(message) => {
                        emit_cmd.emit(PwStreamEvent::StreamError { stream_id, message });
                    }
                }
            }
            PwStreamCommand::UpdateSpec { stream_id, spec } => {
                let target = streams_cmd.borrow().get(&stream_id).cloned();
                let Some(entry_rc) = target else {
                    return;
                };
                let new_pods = build_format_param_pods(&spec);
                let stream = {
                    let mut entry = entry_rc.borrow_mut();
                    entry.spec = spec;
                    entry.fixation_pending = false;
                    entry.pending_fixated_slots = None;
                    entry.unattached_slots.clear();
                    entry.stream.clone()
                };
                if let Err(message) = update_stream_params(&stream, &new_pods) {
                    emit_cmd.emit(PwStreamEvent::StreamError { stream_id, message });
                }
            }
            PwStreamCommand::ProvideSlots { stream_id, slots } => {
                let target = streams_cmd.borrow().get(&stream_id).cloned();
                if let Some(entry_rc) = target {
                    handle_provide_slots(stream_id, slots, &entry_rc, &emit_cmd);
                }
            }
            PwStreamCommand::DeliverFrame { stream_id, slot_id, pts_ns, cursor } => {
                let target = streams_cmd.borrow().get(&stream_id).cloned();
                if let Some(entry_rc) = target {
                    handle_deliver_frame(slot_id, pts_ns, cursor, &entry_rc);
                }
            }
            PwStreamCommand::DestroyStream { stream_id } => {
                let removed = streams_cmd.borrow_mut().remove(&stream_id);
                if let Some(entry_rc) = removed {
                    destroy_stream_entry(entry_rc);
                }
            }
            PwStreamCommand::Shutdown => {
                let drained: Vec<_> = streams_cmd.borrow_mut().drain().map(|(_, e)| e).collect();
                for entry_rc in drained {
                    destroy_stream_entry(entry_rc);
                }
                ml.quit();
            }
        })
    };

    let _ = ready_tx.send(Ok(()));
    mainloop.run();
}

/// Lazy handle to the `"portal-pipewire"` video streaming thread.
pub struct PipeWireStreamHandle {
    event_tx: async_channel::Sender<PwStreamEvent>,
    wakeup_fd: Arc<OwnedFd>,
    tx: Option<pipewire::channel::Sender<PwStreamCommand>>,
    thread: Option<JoinHandle<()>>,
}

impl PipeWireStreamHandle {
    /// Creates an idle handle; no PipeWire thread or connection is created until the first
    /// [`PwStreamCommand::CreateStream`] command is sent.
    pub fn new(event_tx: async_channel::Sender<PwStreamEvent>, wakeup_fd: Arc<OwnedFd>) -> Self {
        Self { event_tx, wakeup_fd, tx: None, thread: None }
    }

    fn ensure_started(&mut self) -> Result<&pipewire::channel::Sender<PwStreamCommand>, String> {
        if let Some(ref tx) = self.tx {
            return Ok(tx);
        }

        let (pw_tx, pw_rx) = pipewire::channel::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let emitter = EventEmitter {
            event_tx: self.event_tx.clone(),
            wakeup_fd: Arc::clone(&self.wakeup_fd),
        };

        let thread = thread::Builder::new()
            .name("portal-pipewire".to_string())
            .spawn(move || {
                run_pipewire_thread(pw_rx, emitter, ready_tx);
            })
            .map_err(|err| format!("failed to spawn portal-pipewire thread: {err}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => {
                self.tx = Some(pw_tx);
                self.thread = Some(thread);
                Ok(self.tx.as_ref().expect("just set"))
            }
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err("portal-pipewire thread exited during startup".to_string())
            }
        }
    }

    fn reset_dead_thread(&mut self) {
        self.tx = None;
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }

    /// Sends a command to the PipeWire thread, lazily starting it on `CreateStream`.
    pub fn send(&mut self, cmd: PwStreamCommand) -> Result<(), String> {
        if self.thread.as_ref().is_some_and(JoinHandle::is_finished) {
            self.reset_dead_thread();
        }

        if let Some(ref tx) = self.tx {
            let is_create = matches!(cmd, PwStreamCommand::CreateStream { .. });
            match tx.send(cmd) {
                Ok(()) => return Ok(()),
                Err(unsent_cmd) => {
                    self.reset_dead_thread();
                    if !is_create {
                        return if matches!(
                            unsent_cmd,
                            PwStreamCommand::Shutdown | PwStreamCommand::DestroyStream { .. }
                        ) {
                            Ok(())
                        } else {
                            Err("PipeWire stream thread is no longer running".to_string())
                        };
                    }
                    let tx = self.ensure_started()?;
                    return tx
                        .send(unsent_cmd)
                        .map_err(|_| "failed to send CreateStream to PipeWire thread".to_string());
                }
            }
        }

        match cmd {
            PwStreamCommand::Shutdown | PwStreamCommand::DestroyStream { .. } => Ok(()),
            PwStreamCommand::CreateStream { .. } => {
                let tx = self.ensure_started()?;
                tx.send(cmd)
                    .map_err(|_| "failed to send CreateStream to PipeWire thread".to_string())
            }
            _ => Err("PipeWire stream thread has not been started".to_string()),
        }
    }

    /// Shuts down the PipeWire thread cleanly if it was started, waiting for it to exit.
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(PwStreamCommand::Shutdown);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PipeWireStreamHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::wayland::proto::DRM_FORMAT_MOD_LINEAR, std::os::fd::FromRawFd};

    #[test]
    fn format_conversions_round_trip_argb_xrgb_abgr_xbgr() {
        let drm_spa_pairs = [
            (DRM_FORMAT_ARGB8888, VideoFormat::BGRA),
            (DRM_FORMAT_XRGB8888, VideoFormat::BGRx),
            (DRM_FORMAT_ABGR8888, VideoFormat::RGBA),
            (DRM_FORMAT_XBGR8888, VideoFormat::RGBx),
        ];

        for (drm, spa_fmt) in drm_spa_pairs {
            assert_eq!(drm_format_to_spa_video_format(drm), Some(spa_fmt));
            assert_eq!(spa_video_format_to_drm_format(spa_fmt), Some(drm));
        }
        assert_eq!(drm_format_to_spa_video_format(0xdead_beef), None);
        assert_eq!(spa_video_format_to_drm_format(VideoFormat::NV12), None);

        let shm_drm_pairs = [
            (wl_shm::FORMAT_ARGB8888, DRM_FORMAT_ARGB8888),
            (wl_shm::FORMAT_XRGB8888, DRM_FORMAT_XRGB8888),
            (DRM_FORMAT_ABGR8888, DRM_FORMAT_ABGR8888),
            (DRM_FORMAT_XBGR8888, DRM_FORMAT_XBGR8888),
        ];
        for (shm, drm) in shm_drm_pairs {
            assert_eq!(shm_format_to_drm_format(shm), Some(drm));
            assert_eq!(drm_format_to_shm_format(drm), Some(shm));
        }
        assert_eq!(shm_format_to_drm_format(999), None);
        assert_eq!(drm_format_to_shm_format(0xdead_beef), None);
    }

    #[test]
    fn build_format_param_pods_emits_dmabuf_before_shm_fallback() {
        let spec = StreamVideoSpec {
            width: 1920,
            height: 1080,
            framerate_num: 60,
            framerate_denom: 1,
            dmabuf_formats: vec![
                (DRM_FORMAT_ARGB8888, vec![DRM_FORMAT_MOD_LINEAR, 0x0100_0000_0000_0001]),
                (DRM_FORMAT_XRGB8888, vec![]), // empty modifiers skipped
            ],
            shm_formats: vec![wl_shm::FORMAT_ARGB8888, wl_shm::FORMAT_XRGB8888],
            cursor_metadata: true,
        };

        let pods = build_format_param_pods(&spec);
        // 1 DMABUF pod (second has empty modifiers) + 2 SHM fallback pods.
        assert_eq!(pods.len(), 3);

        let dmabuf_pod = Pod::from_bytes(&pods[0]).expect("valid DMABUF pod");
        let mut dmabuf_info = VideoInfoRaw::new();
        dmabuf_info
            .parse(dmabuf_pod)
            .expect("spa_format_video_raw_parse DMABUF");
        assert_eq!(dmabuf_info.format(), VideoFormat::BGRA);
        assert_eq!(dmabuf_info.size(), Rectangle { width: 1920, height: 1080 });
        assert_eq!(dmabuf_info.framerate(), Fraction { num: 0, denom: 0 });
        let (_, Value::Object(dmabuf_obj)) =
            PodDeserializer::deserialize_any_from(dmabuf_pod.as_bytes()).expect("deserialize pod")
        else {
            panic!("expected SPA object pod");
        };
        let fps_prop = dmabuf_obj
            .properties
            .iter()
            .find(|p| p.key == FormatProperties::VideoFramerate.as_raw())
            .expect("VideoFramerate property");
        assert!(matches!(
            fps_prop.value,
            Value::Choice(ChoiceValue::Fraction(Choice(
                _,
                ChoiceEnum::Range {
                    default: Fraction { num: 60, denom: 1 },
                    min: Fraction { num: 0, denom: 1 },
                    max: Fraction { num: 240, denom: 1 },
                }
            )))
        ));
        let max_fps_prop = dmabuf_obj
            .properties
            .iter()
            .find(|p| p.key == FormatProperties::VideoMaxFramerate.as_raw())
            .expect("VideoMaxFramerate property");
        assert!(matches!(
            max_fps_prop.value,
            Value::Choice(ChoiceValue::Fraction(Choice(
                _,
                ChoiceEnum::Range {
                    default: Fraction { num: 60, denom: 1 },
                    min: Fraction { num: 1, denom: 1 },
                    max: Fraction { num: 240, denom: 1 },
                }
            )))
        ));
        let raw_flags = dmabuf_info.flags().bits();
        assert_ne!(raw_flags & spa::sys::SPA_VIDEO_FLAG_MODIFIER, 0);
        assert_ne!(raw_flags & spa::sys::SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED, 0);
        assert_eq!(
            extract_modifiers_from_format_pod(dmabuf_pod),
            vec![DRM_FORMAT_MOD_LINEAR, 0x0100_0000_0000_0001]
        );

        let shm0_pod = Pod::from_bytes(&pods[1]).expect("valid SHM ARGB8888 pod");
        let mut shm0_info = VideoInfoRaw::new();
        shm0_info
            .parse(shm0_pod)
            .expect("spa_format_video_raw_parse SHM0");
        assert_eq!(shm0_info.format(), VideoFormat::BGRA);
        assert_eq!(shm0_info.flags().bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER, 0);

        let shm1_pod = Pod::from_bytes(&pods[2]).expect("valid SHM XRGB8888 pod");
        let mut shm1_info = VideoInfoRaw::new();
        shm1_info
            .parse(shm1_pod)
            .expect("spa_format_video_raw_parse SHM1");
        assert_eq!(shm1_info.format(), VideoFormat::BGRx);
        assert_eq!(shm1_info.flags().bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER, 0);
    }

    #[test]
    fn fixated_format_pod_clears_fixation_required_flag() {
        let spec = StreamVideoSpec {
            width: 1280,
            height: 720,
            framerate_num: 144,
            framerate_denom: 1,
            dmabuf_formats: vec![(DRM_FORMAT_XRGB8888, vec![DRM_FORMAT_MOD_LINEAR, 42])],
            shm_formats: vec![wl_shm::FORMAT_XRGB8888],
            cursor_metadata: false,
        };

        let pods = build_fixated_format_param_pods(&spec, 1280, 720, DRM_FORMAT_XRGB8888, 42);
        assert_eq!(pods.len(), 2); // fixated DMABUF + 1 SHM fallback

        let fixated_pod = Pod::from_bytes(&pods[0]).expect("valid fixated DMABUF pod");
        let mut info = VideoInfoRaw::new();
        info.parse(fixated_pod)
            .expect("spa_format_video_raw_parse fixated");
        assert_eq!(info.format(), VideoFormat::BGRx);
        assert_eq!(info.modifier(), 42);
        let raw_flags = info.flags().bits();
        assert_ne!(raw_flags & spa::sys::SPA_VIDEO_FLAG_MODIFIER, 0);
        assert_eq!(raw_flags & spa::sys::SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED, 0);
    }

    #[test]
    fn buffers_and_meta_pods_include_cursor_only_when_enabled() {
        let dummy_fd = unsafe {
            let fds = {
                let mut arr = [-1 as libc::c_int; 2];
                assert_eq!(libc::pipe2(arr.as_mut_ptr(), libc::O_CLOEXEC), 0);
                arr
            };
            let _ = libc::close(fds[1]);
            OwnedFd::from_raw_fd(fds[0])
        };
        let slot = PwSlotDescriptor {
            slot_id: 1,
            planes: vec![PwPlaneDescriptor {
                fd: dummy_fd,
                offset: 0,
                stride: 7680,
                size: 7680 * 1080,
            }],
            width: 1920,
            height: 1080,
            drm_format: DRM_FORMAT_ARGB8888,
            modifier: Some(DRM_FORMAT_MOD_LINEAR),
        };
        let slots = [slot];

        let pods_no_cursor = build_buffers_and_meta_pods(&slots, false);
        assert_eq!(pods_no_cursor.len(), 3); // Buffers, Header, VideoCrop

        let pods_with_cursor = build_buffers_and_meta_pods(&slots, true);
        assert_eq!(pods_with_cursor.len(), 4); // Buffers, Header, VideoCrop, Cursor
        for bytes in &pods_with_cursor {
            assert!(Pod::from_bytes(bytes).is_some());
        }
    }

    fn make_dummy_slot(modifier: Option<u64>) -> PwSlotDescriptor {
        let dummy_fd = unsafe {
            let mut arr = [-1 as libc::c_int; 2];
            assert_eq!(libc::pipe2(arr.as_mut_ptr(), libc::O_CLOEXEC), 0);
            let _ = libc::close(arr[1]);
            OwnedFd::from_raw_fd(arr[0])
        };
        PwSlotDescriptor {
            slot_id: 1,
            planes: vec![PwPlaneDescriptor {
                fd: dummy_fd,
                offset: 0,
                stride: 7680,
                size: 7680 * 1080,
            }],
            width: 1920,
            height: 1080,
            drm_format: DRM_FORMAT_ARGB8888,
            modifier,
        }
    }

    #[test]
    fn buffers_pod_omits_size_stride_align_for_dmabuf_and_includes_them_for_shm() {
        let dmabuf_slots = [make_dummy_slot(Some(DRM_FORMAT_MOD_LINEAR))];
        let dmabuf_pods = build_buffers_and_meta_pods(&dmabuf_slots, false);
        let (_, Value::Object(dmabuf_buf_obj)) =
            PodDeserializer::deserialize_any_from(&dmabuf_pods[0]).expect("deserialize DMABUF pod")
        else {
            panic!("expected buffers object pod");
        };
        let dmabuf_keys: Vec<u32> = dmabuf_buf_obj.properties.iter().map(|p| p.key).collect();
        assert!(dmabuf_keys.contains(&spa::sys::SPA_PARAM_BUFFERS_buffers));
        assert!(dmabuf_keys.contains(&spa::sys::SPA_PARAM_BUFFERS_blocks));
        assert!(dmabuf_keys.contains(&spa::sys::SPA_PARAM_BUFFERS_dataType));
        assert!(!dmabuf_keys.contains(&spa::sys::SPA_PARAM_BUFFERS_size));
        assert!(!dmabuf_keys.contains(&spa::sys::SPA_PARAM_BUFFERS_stride));
        assert!(!dmabuf_keys.contains(&spa::sys::SPA_PARAM_BUFFERS_align));

        let shm_slots = [make_dummy_slot(None)];
        let shm_pods = build_buffers_and_meta_pods(&shm_slots, false);
        let (_, Value::Object(shm_buf_obj)) =
            PodDeserializer::deserialize_any_from(&shm_pods[0]).expect("deserialize SHM pod")
        else {
            panic!("expected buffers object pod");
        };
        let shm_keys: Vec<u32> = shm_buf_obj.properties.iter().map(|p| p.key).collect();
        assert!(shm_keys.contains(&spa::sys::SPA_PARAM_BUFFERS_buffers));
        assert!(shm_keys.contains(&spa::sys::SPA_PARAM_BUFFERS_blocks));
        assert!(shm_keys.contains(&spa::sys::SPA_PARAM_BUFFERS_size));
        assert!(shm_keys.contains(&spa::sys::SPA_PARAM_BUFFERS_stride));
        assert!(shm_keys.contains(&spa::sys::SPA_PARAM_BUFFERS_align));
        assert!(shm_keys.contains(&spa::sys::SPA_PARAM_BUFFERS_dataType));
    }

    #[test]
    fn take_matching_fixated_slots_validates_format_size_and_modifier() {
        let mut pending = Some(vec![make_dummy_slot(Some(42))]);
        assert!(
            take_matching_fixated_slots(&mut pending, 1280, 720, DRM_FORMAT_ARGB8888, 42).is_none()
        );
        assert!(pending.is_none());

        let mut pending = Some(vec![make_dummy_slot(Some(42))]);
        let matched =
            take_matching_fixated_slots(&mut pending, 1920, 1080, DRM_FORMAT_ARGB8888, 42);
        assert!(matched.is_some());
        assert!(pending.is_none());
    }

    #[test]
    fn handle_clears_dead_thread_when_send_fails() {
        let (event_tx, _event_rx) = async_channel::unbounded();
        let mut fds = [-1 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = Arc::new(unsafe { OwnedFd::from_raw_fd(fds[1]) });

        let (pw_tx, pw_rx) = pipewire::channel::channel();
        drop(pw_rx);
        let dead_thread = thread::spawn(|| {});
        while !dead_thread.is_finished() {
            thread::yield_now();
        }

        let mut handle = PipeWireStreamHandle::new(event_tx, write_fd);
        handle.tx = Some(pw_tx);
        handle.thread = Some(dead_thread);

        let err = handle.send(PwStreamCommand::DestroyStream { stream_id: 1 });
        assert!(err.is_ok());
        assert!(handle.tx.is_none());
        assert!(handle.thread.is_none());
        drop(read_fd);
    }

    #[test]
    fn lazy_handle_does_not_spawn_thread_for_shutdown_or_destroy() {
        let (event_tx, _event_rx) = async_channel::unbounded();
        let mut fds = [-1 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = Arc::new(unsafe { OwnedFd::from_raw_fd(fds[1]) });

        let mut handle = PipeWireStreamHandle::new(event_tx, write_fd);
        assert!(handle.thread.is_none());
        handle
            .send(PwStreamCommand::DestroyStream { stream_id: 99 })
            .unwrap();
        assert!(handle.thread.is_none());
        handle.send(PwStreamCommand::Shutdown).unwrap();
        assert!(handle.thread.is_none());
        handle.shutdown();
        assert!(handle.thread.is_none());
        drop(read_fd);
    }
}
