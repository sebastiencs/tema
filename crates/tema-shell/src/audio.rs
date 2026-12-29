use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    io::Cursor,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use pipewire::{
    context::ContextRc,
    core::CoreRc,
    device::{Device, DeviceListener},
    keys,
    main_loop::MainLoopRc,
    metadata::{Metadata, MetadataListener},
    node::{Node, NodeListener},
    properties::properties,
    spa::{
        self,
        param::{
            audio::{AudioFormat, AudioInfoRaw},
            ParamType,
        },
        pod::{
            deserialize::PodDeserializer, serialize::PodSerializer, Object, Pod, Property, Value,
            ValueArray,
        },
    },
    stream::{StreamFlags, StreamListener, StreamRc, StreamState},
    types::ObjectType,
};

const PW_RECONNECT_INITIAL_MS: u64 = 500;
const PW_RECONNECT_MAX_MS: u64 = 5_000;
const PW_RECONNECT_POLL_MS: u64 = 100;
const PW_STABLE_SESSION_SECS: u64 = 5;

fn next_reconnect_backoff_ms(current_ms: u64) -> u64 {
    (current_ms.saturating_mul(2)).min(PW_RECONNECT_MAX_MS)
}

/// Returns true when a PipeWire `core.error` event indicates the protocol socket
/// disconnected (`id == PW_ID_CORE && res == -EPIPE`), matching WirePlumber's
/// `lib/wp/connection.c:core_error`. Other `PW_ID_CORE` errors (e.g. `-ENOENT`
/// for a race on a removed resource) are non-fatal and must not tear down the session.
fn is_pipewire_core_disconnected(id: u32, res: i32) -> bool {
    id == pipewire::core::PW_ID_CORE && res == -libc::EPIPE
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionExit {
    Shutdown,
    Reconnect { connected: bool },
}

const NOTIF_SOUND_APP_ID: &str = "tema-shell-notif-sound";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AudioNodeKind {
    Sink,
    Source,
    Stream,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioDevice {
    pub id: u32,
    pub name: String,
    pub description: String,
    pub is_sink: bool,
    pub volume_pct: u8, // 0..=150
    pub muted: bool,
    pub channels: usize, // tracked from channelVolumes, defaults to 2
    pub props_pending: bool,
    pub device_id: Option<u32>,
    pub device_bus: Option<String>,
    pub vendor_id: Option<String>,
    pub product_id: Option<String>,
}

impl AudioDevice {
    /// Whether this audio node belongs to a USB device (`device.bus == "usb"`).
    pub fn is_usb(&self) -> bool {
        self.device_bus
            .as_deref()
            .is_some_and(|b| b.eq_ignore_ascii_case("usb"))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioState {
    pub available: bool,
    pub initial_sync_done: bool,
    pub default_sink_name: Option<String>,
    pub default_source_name: Option<String>,
    pub sinks: Vec<AudioDevice>,
    pub sources: Vec<AudioDevice>,
    pub streams: Vec<AudioDevice>,
}

impl AudioState {
    pub fn default_sink(&self) -> Option<&AudioDevice> {
        if let Some(ref name) = self.default_sink_name {
            if let Some(dev) = self.sinks.iter().find(|d| &d.name == name) {
                return Some(dev);
            }
        }
        self.sinks.first()
    }

    pub fn default_source(&self) -> Option<&AudioDevice> {
        if let Some(ref name) = self.default_source_name {
            if let Some(dev) = self.sources.iter().find(|d| &d.name == name) {
                return Some(dev);
            }
        }
        self.sources.first()
    }
}

#[derive(Clone, Debug)]
pub enum AudioCommand {
    SetVolume { node_id: u32, volume_pct: u8 },
    SetMute { node_id: u32, muted: bool },
    StepDefaultSinkVolume { delta_pct: i8 },
    ToggleDefaultSinkMute,
    SetDefaultSink { name: String },
    SetDefaultSource { name: String },
    PlayPcm { samples: Vec<f32> },
    Shutdown,
}

/// Converts a linear PipeWire channel volume into perceptual percentage (`0..=150`)
/// using cubic root scaling matching WirePlumber/PulseAudio.
pub fn linear_to_pct(linear: f32) -> u8 {
    (linear.max(0.0).cbrt() * 100.0).round().clamp(0.0, 150.0) as u8
}

/// Converts a perceptual volume percentage (`0..=150`) into linear PipeWire channel volume.
pub fn pct_to_linear(pct: u8) -> f32 {
    let x = (pct.min(150) as f32) / 100.0;
    x * x * x
}

/// Parses WirePlumber `"default"` metadata JSON (`{"name":"..."}`) and extracts `"name"`.
pub fn parse_metadata_node_name(json_val: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(json_val).ok()?;
    parsed.get("name")?.as_str().map(str::to_string)
}

/// Extracts `SPA_PROP_mute` and `SPA_PROP_channelVolumes` from a `SPA_TYPE_OBJECT_Props` pod.
pub fn parse_props_pod(pod: &Pod) -> (Option<bool>, Option<Vec<f32>>) {
    let Ok((_, Value::Object(obj))) = PodDeserializer::deserialize_any_from(pod.as_bytes()) else {
        return (None, None);
    };
    if obj.type_ != spa::sys::SPA_TYPE_OBJECT_Props {
        return (None, None);
    }

    let mut mute = None;
    let mut channel_volumes = None;
    for prop in obj.properties {
        if prop.key == spa::sys::SPA_PROP_mute {
            if let Value::Bool(m) = prop.value {
                mute = Some(m);
            }
        } else if prop.key == spa::sys::SPA_PROP_channelVolumes {
            if let Value::ValueArray(ValueArray::Float(vols)) = prop.value {
                channel_volumes = Some(vols);
            }
        }
    }
    (mute, channel_volumes)
}

/// Serializes a `SPA_TYPE_OBJECT_Props` (`ParamType::Props`) pod with `SPA_PROP_mute`
/// and/or `SPA_PROP_channelVolumes`.
pub fn build_props_pod(mute: Option<bool>, channel_volumes: Option<&[f32]>) -> Vec<u8> {
    let mut properties = Vec::new();
    if let Some(m) = mute {
        properties.push(Property::new(spa::sys::SPA_PROP_mute, Value::Bool(m)));
    }
    if let Some(vols) = channel_volumes {
        properties.push(Property::new(
            spa::sys::SPA_PROP_channelVolumes,
            Value::ValueArray(ValueArray::Float(vols.to_vec())),
        ));
    }

    let obj = Value::Object(Object {
        type_: spa::sys::SPA_TYPE_OBJECT_Props,
        id: ParamType::Props.as_raw(),
        properties,
    });

    match PodSerializer::serialize(Cursor::new(Vec::new()), &obj) {
        Ok((cursor, _)) => cursor.into_inner(),
        Err(err) => {
            log::warn!("failed to serialize SPA Props pod: {err:?}");
            Vec::new()
        }
    }
}

fn create_nonblocking_pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as libc::c_int; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if rc != 0 {
        log::warn!("failed to create audio wakeup pipe2: {}", std::io::Error::last_os_error());
        return None;
    }
    // SAFETY: `pipe2` succeeded and returned two valid, distinct open file descriptors.
    Some(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn notify_wakeup(fd: Option<&OwnedFd>) {
    let Some(fd) = fd else {
        return;
    };
    let byte = [1u8];
    loop {
        let n = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        if n >= 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        // Ignore WouldBlock (wakeup already pending) and BrokenPipe (receiver dropped).
        break;
    }
}

struct AliveGuard(Arc<AtomicBool>);

impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PipeWireDeviceMeta {
    bus: Option<String>,
    vendor_id: Option<String>,
    product_id: Option<String>,
}

fn normalize_usb_hex_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if stripped.is_empty() || stripped.len() > 4 || !stripped.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let lower = stripped.to_ascii_lowercase();
    Some(format!("{lower:0>4}"))
}

struct ThreadAudioState {
    state: AudioState,
    active_sink: Option<String>,
    configured_sink: Option<String>,
    active_source: Option<String>,
    configured_source: Option<String>,
    device_meta: HashMap<u32, PipeWireDeviceMeta>,
    shared: Arc<Mutex<AudioState>>,
    wakeup_write: Option<Arc<OwnedFd>>,
}

impl ThreadAudioState {
    fn new(shared: Arc<Mutex<AudioState>>, wakeup_write: Option<Arc<OwnedFd>>) -> Self {
        Self {
            state: AudioState::default(),
            active_sink: None,
            configured_sink: None,
            active_source: None,
            configured_source: None,
            device_meta: HashMap::new(),
            shared,
            wakeup_write,
        }
    }

    fn publish(&self) {
        if let Ok(mut guard) = self.shared.lock() {
            *guard = self.state.clone();
        }
        notify_wakeup(self.wakeup_write.as_deref());
    }

    fn find_device(&self, node_id: u32) -> Option<&AudioDevice> {
        self.state
            .sinks
            .iter()
            .chain(self.state.sources.iter())
            .chain(self.state.streams.iter())
            .find(|d| d.id == node_id)
    }

    fn find_device_mut(&mut self, node_id: u32) -> Option<&mut AudioDevice> {
        self.state
            .sinks
            .iter_mut()
            .chain(self.state.sources.iter_mut())
            .chain(self.state.streams.iter_mut())
            .find(|d| d.id == node_id)
    }

    fn set_device_volume_optimistic(&mut self, node_id: u32, volume_pct: u8) {
        let clamped = volume_pct.min(150);
        if let Some(dev) = self.find_device_mut(node_id) {
            if dev.volume_pct != clamped {
                dev.volume_pct = clamped;
                self.publish();
            }
        }
    }

    fn set_device_mute_optimistic(&mut self, node_id: u32, muted: bool) {
        if let Some(dev) = self.find_device_mut(node_id) {
            if dev.muted != muted {
                dev.muted = muted;
                self.publish();
            }
        }
    }

    fn upsert_device(&mut self, kind: AudioNodeKind, dev: AudioDevice) {
        let list = match kind {
            AudioNodeKind::Sink => &mut self.state.sinks,
            AudioNodeKind::Source => &mut self.state.sources,
            AudioNodeKind::Stream => &mut self.state.streams,
        };
        if let Some(existing) = list.iter_mut().find(|d| d.id == dev.id) {
            existing.name = dev.name;
            existing.description = dev.description;
            existing.device_id = dev.device_id;
            existing.device_bus = dev.device_bus;
            existing.vendor_id = dev.vendor_id;
            existing.product_id = dev.product_id;
        } else {
            list.push(dev);
        }
        self.publish();
    }

    fn upsert_device_meta(&mut self, device_id: u32, meta: PipeWireDeviceMeta) {
        self.device_meta.insert(device_id, meta.clone());
        let mut changed = false;
        for dev in self
            .state
            .sinks
            .iter_mut()
            .chain(self.state.sources.iter_mut())
        {
            if dev.device_id != Some(device_id) {
                continue;
            }
            if meta.bus.is_some() && dev.device_bus != meta.bus {
                dev.device_bus = meta.bus.clone();
                changed = true;
            }
            if meta.vendor_id.is_some() && dev.vendor_id != meta.vendor_id {
                dev.vendor_id = meta.vendor_id.clone();
                changed = true;
            }
            if meta.product_id.is_some() && dev.product_id != meta.product_id {
                dev.product_id = meta.product_id.clone();
                changed = true;
            }
        }
        if changed {
            self.publish();
        }
    }

    fn remove_device_meta(&mut self, device_id: u32) {
        self.device_meta.remove(&device_id);
    }

    fn apply_device_meta_to_node(&self, dev: &mut AudioDevice) {
        let Some(device_id) = dev.device_id else {
            return;
        };
        let Some(meta) = self.device_meta.get(&device_id) else {
            return;
        };
        if dev.device_bus.is_none() {
            dev.device_bus = meta.bus.clone();
        }
        if dev.vendor_id.is_none() {
            dev.vendor_id = meta.vendor_id.clone();
        }
        if dev.product_id.is_none() {
            dev.product_id = meta.product_id.clone();
        }
    }

    fn update_device_props(
        &mut self,
        id: u32,
        kind: AudioNodeKind,
        mute: Option<bool>,
        vols: Option<Vec<f32>>,
    ) {
        let list = match kind {
            AudioNodeKind::Sink => &mut self.state.sinks,
            AudioNodeKind::Source => &mut self.state.sources,
            AudioNodeKind::Stream => &mut self.state.streams,
        };
        let Some(dev) = list.iter_mut().find(|d| d.id == id) else {
            return;
        };

        let mut changed = false;
        if dev.props_pending {
            dev.props_pending = false;
            changed = true;
        }
        if let Some(m) = mute {
            if dev.muted != m {
                dev.muted = m;
                changed = true;
            }
        }
        if let Some(vols) = vols {
            if !vols.is_empty() {
                let channels = vols.len();
                let max_vol = vols.into_iter().fold(0.0_f32, f32::max);
                let pct = linear_to_pct(max_vol);
                if dev.channels != channels || dev.volume_pct != pct {
                    dev.channels = channels;
                    dev.volume_pct = pct;
                    changed = true;
                }
            }
        }

        if changed {
            self.publish();
        }
    }

    fn remove_device(&mut self, id: u32) {
        let before_sinks = self.state.sinks.len();
        let before_sources = self.state.sources.len();
        let before_streams = self.state.streams.len();
        self.state.sinks.retain(|d| d.id != id);
        self.state.sources.retain(|d| d.id != id);
        self.state.streams.retain(|d| d.id != id);
        if self.state.sinks.len() != before_sinks
            || self.state.sources.len() != before_sources
            || self.state.streams.len() != before_streams
        {
            self.publish();
        }
    }

    fn sync_default_names(&mut self) {
        self.state.default_sink_name = self
            .active_sink
            .clone()
            .or_else(|| self.configured_sink.clone());
        self.state.default_source_name = self
            .active_source
            .clone()
            .or_else(|| self.configured_source.clone());
    }

    fn set_metadata_property(&mut self, key: &str, value: Option<&str>) {
        let name = value.and_then(parse_metadata_node_name);
        match key {
            "default.audio.sink" => self.active_sink = name,
            "default.configured.audio.sink" => self.configured_sink = name,
            "default.audio.source" => self.active_source = name,
            "default.configured.audio.source" => self.configured_source = name,
            _ => return,
        }
        self.sync_default_names();
        self.publish();
    }

    fn clear_metadata(&mut self) {
        self.active_sink = None;
        self.configured_sink = None;
        self.active_source = None;
        self.configured_source = None;
        self.sync_default_names();
        self.publish();
    }
}

// Field declaration order matters: Rust drops fields top-to-bottom, so `_listener`
// must precede the proxy (`node` / `device` / `metadata`) to unhook before `pw_proxy` is destroyed.
struct BoundNode {
    _listener: NodeListener,
    node: Node,
}

struct BoundDevice {
    _listener: DeviceListener,
    _device: Device,
}

struct BoundMetadata {
    id: u32,
    _listener: MetadataListener,
    metadata: Metadata,
}

struct ChimeBuffer {
    samples: Vec<f32>,
    pos: usize,
    draining: bool,
}

// `_listener` must precede `stream` so the listener hook drops before `pw_stream` is destroyed.
struct ChimeStream {
    _listener: StreamListener<()>,
    stream: StreamRc,
    state: Rc<RefCell<ChimeBuffer>>,
    errored: Rc<Cell<bool>>,
}

fn create_chime_stream(core: &CoreRc, samples: Vec<f32>) -> Result<ChimeStream, String> {
    let props = properties! {
        *keys::MEDIA_TYPE => "Audio",
        *keys::MEDIA_CATEGORY => "Playback",
        *keys::MEDIA_ROLE => "Notification",
        *keys::APP_ID => NOTIF_SOUND_APP_ID
    };
    let stream = StreamRc::new(core.clone(), "tema-shell-notification", props)
        .map_err(|err| format!("StreamRc::new failed: {err}"))?;
    let state = Rc::new(RefCell::new(ChimeBuffer { samples, pos: 0, draining: false }));
    let errored = Rc::new(Cell::new(false));
    let state_process = Rc::clone(&state);
    let state_drained = Rc::clone(&state);
    let errored_cb = Rc::clone(&errored);

    let listener = stream
        .add_local_listener::<()>()
        .state_changed(move |_stream, _, _old, new| {
            if matches!(new, StreamState::Error(_)) {
                errored_cb.set(true);
            }
        })
        .process(move |stream, _| {
            let mut should_flush = false;
            {
                let Some(mut buf) = stream.dequeue_buffer() else {
                    return;
                };
                if let Some(data) = buf.datas_mut().first_mut() {
                    let bytes_written = {
                        let mut chime = state_process.borrow_mut();
                        if chime.draining {
                            Some(0)
                        } else if let Some(slice) = data.data() {
                            let max_samples = slice.len() / 4;
                            let remaining = chime.samples.len().saturating_sub(chime.pos);
                            let to_write = remaining.min(max_samples);
                            for (dst, &sample) in slice
                                .chunks_exact_mut(4)
                                .zip(&chime.samples[chime.pos..chime.pos + to_write])
                            {
                                dst.copy_from_slice(&sample.to_le_bytes());
                            }
                            let bytes_written = to_write * 4;
                            chime.pos += to_write;
                            if chime.pos >= chime.samples.len() {
                                chime.draining = true;
                                should_flush = true;
                            }
                            Some(bytes_written)
                        } else {
                            None
                        }
                    };
                    if let Some(bytes_written) = bytes_written {
                        let chunk = data.chunk_mut();
                        *chunk.offset_mut() = 0;
                        *chunk.stride_mut() = 4;
                        *chunk.size_mut() = bytes_written as u32;
                    }
                }
            }
            if should_flush {
                let _ = stream.flush(true);
            }
        })
        .drained(move |stream, _| {
            if state_drained.borrow().draining {
                let _ = stream.set_active(false);
            }
        })
        .register()
        .map_err(|err| format!("StreamListener::register failed: {err}"))?;

    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_rate(crate::notifications::CHIME_SAMPLE_RATE_HZ);
    audio_info.set_channels(1);
    let obj = Value::Object(Object {
        type_: spa::sys::SPA_TYPE_OBJECT_Format,
        id: spa::sys::SPA_PARAM_EnumFormat,
        properties: audio_info.into(),
    });
    let (cursor, _) = PodSerializer::serialize(Cursor::new(Vec::new()), &obj)
        .map_err(|err| format!("failed to serialize notification chime format pod: {err:?}"))?;
    let param_bytes = cursor.into_inner();
    let pod = Pod::from_bytes(&param_bytes)
        .ok_or_else(|| "serialized notification chime format pod was invalid".to_string())?;
    let mut params = [pod];
    stream
        .connect(
            spa::utils::Direction::Output,
            None,
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|err| format!("stream.connect failed: {err}"))?;

    Ok(ChimeStream { _listener: listener, stream, state, errored })
}

pub struct AudioBackend {
    state: Arc<Mutex<AudioState>>,
    tx: pipewire::channel::Sender<AudioCommand>,
    wakeup_read: Option<OwnedFd>,
    wakeup_closed: AtomicBool,
    alive: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioBackend {
    pub fn start() -> Self {
        let (wakeup_read, wakeup_write) = match create_nonblocking_pipe() {
            Some((r, w)) => (Some(r), Some(w)),
            None => (None, None),
        };
        let wakeup_write = wakeup_write.map(Arc::new);

        let state = Arc::new(Mutex::new(AudioState::default()));
        let (tx, rx) = pipewire::channel::channel();
        // Set `alive = true` before spawning so Drop cannot race thread startup and skip Shutdown.
        let alive = Arc::new(AtomicBool::new(true));
        let shutdown = Arc::new(AtomicBool::new(false));

        let thread_state_arc = Arc::clone(&state);
        let thread_alive = Arc::clone(&alive);
        let thread_shutdown = Arc::clone(&shutdown);
        let thread = thread::Builder::new()
            .name("tema-audio".into())
            .spawn(move || {
                run_pipewire_thread(
                    thread_state_arc,
                    wakeup_write,
                    rx,
                    thread_alive,
                    thread_shutdown,
                );
            })
            .ok();

        if thread.is_none() {
            log::warn!("failed to spawn tema-audio PipeWire thread");
            alive.store(false, Ordering::Release);
        }

        Self {
            state,
            tx,
            wakeup_read,
            wakeup_closed: AtomicBool::new(false),
            alive,
            shutdown,
            thread,
        }
    }

    pub fn wakeup_fd(&self) -> Option<RawFd> {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return None;
        }
        self.wakeup_read.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub fn drain_wakeup(&self) -> bool {
        if self.wakeup_closed.load(Ordering::Acquire) {
            return false;
        }
        let Some(ref fd) = self.wakeup_read else {
            return false;
        };
        let mut drained = false;
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                drained = true;
            } else if n == 0 {
                self.wakeup_closed.store(true, Ordering::Release);
                break;
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
        }
        drained
    }

    pub fn state(&self) -> AudioState {
        self.state.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn send(&self, cmd: AudioCommand) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        if self.tx.send(cmd).is_err() {
            log::warn!("failed to send AudioCommand to PipeWire thread");
        }
    }

    /// Play mono `f32` PCM samples at [`crate::notifications::CHIME_SAMPLE_RATE_HZ`] on the
    /// PipeWire notification stream (no-op when `samples` is empty).
    pub fn play_pcm(&self, samples: Vec<f32>) {
        if samples.is_empty() {
            return;
        }
        self.send(AudioCommand::PlayPcm { samples });
    }
}

impl Drop for AudioBackend {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.send(AudioCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_pipewire_session(
    shared_state: &Arc<Mutex<AudioState>>,
    wakeup_write: Option<Arc<OwnedFd>>,
    rx: pipewire::channel::Receiver<AudioCommand>,
    shutdown: &Arc<AtomicBool>,
) -> (SessionExit, pipewire::channel::Receiver<AudioCommand>) {
    if shutdown.load(Ordering::Acquire) {
        return (SessionExit::Shutdown, rx);
    }

    let mainloop = match MainLoopRc::new(None) {
        Ok(ml) => ml,
        Err(err) => {
            log::warn!("PipeWire MainLoop init failed: {err}; will retry");
            return (SessionExit::Reconnect { connected: false }, rx);
        }
    };

    let context = match ContextRc::new(&mainloop, None) {
        Ok(ctx) => ctx,
        Err(err) => {
            log::warn!("PipeWire Context init failed: {err}; will retry");
            return (SessionExit::Reconnect { connected: false }, rx);
        }
    };

    let core = match context.connect_rc(None) {
        Ok(core) => core,
        Err(err) => {
            log::warn!("PipeWire daemon unavailable ({err}); will retry");
            return (SessionExit::Reconnect { connected: false }, rx);
        }
    };

    let registry = match core.get_registry_rc() {
        Ok(reg) => reg,
        Err(err) => {
            log::warn!("PipeWire get_registry failed: {err}; will retry");
            return (SessionExit::Reconnect { connected: false }, rx);
        }
    };

    let thread_state =
        Rc::new(RefCell::new(ThreadAudioState::new(Arc::clone(shared_state), wakeup_write)));
    thread_state.borrow_mut().state.available = true;
    thread_state.borrow().publish();

    let nodes: Rc<RefCell<HashMap<u32, BoundNode>>> = Rc::new(RefCell::new(HashMap::new()));
    let devices: Rc<RefCell<HashMap<u32, BoundDevice>>> = Rc::new(RefCell::new(HashMap::new()));
    let default_metadata: Rc<RefCell<Option<BoundMetadata>>> = Rc::new(RefCell::new(None));
    let sync_seq: Rc<Cell<Option<pipewire::spa::utils::result::AsyncSeq>>> =
        Rc::new(Cell::new(None));
    let shutdown_requested = Rc::new(Cell::new(false));

    let _core_listener = {
        let ml = mainloop.clone();
        let ts = Rc::clone(&thread_state);
        let ts_done = Rc::clone(&thread_state);
        let sync_seq_done = Rc::clone(&sync_seq);
        core.add_listener_local()
            .done(move |id, seq| {
                if id == pipewire::core::PW_ID_CORE && sync_seq_done.get() == Some(seq) {
                    let mut st = ts_done.borrow_mut();
                    if !st.state.initial_sync_done {
                        st.state.initial_sync_done = true;
                        st.publish();
                    }
                }
            })
            .error(move |id, _seq, res, message| {
                if is_pipewire_core_disconnected(id, res) {
                    log::warn!("PipeWire core disconnected ({res}): {message}");
                    let mut st = ts.borrow_mut();
                    st.state = AudioState::default();
                    st.publish();
                    ml.quit();
                } else {
                    log::debug!("PipeWire object {id} error ({res}): {message}");
                }
            })
            .register()
    };

    let _registry_listener = {
        let core_weak = core.downgrade();
        let sync_seq_reg = Rc::clone(&sync_seq);
        let registry_weak = registry.downgrade();
        let nodes_add = Rc::clone(&nodes);
        let nodes_remove = Rc::clone(&nodes);
        let devices_add = Rc::clone(&devices);
        let devices_remove = Rc::clone(&devices);
        let meta_add = Rc::clone(&default_metadata);
        let meta_remove = Rc::clone(&default_metadata);
        let ts_add = Rc::clone(&thread_state);
        let ts_remove = Rc::clone(&thread_state);

        registry
            .add_listener_local()
            .global(move |global| {
                let Some(reg) = registry_weak.upgrade() else {
                    return;
                };
                let Some(props) = global.props else {
                    return;
                };

                match global.type_ {
                    ObjectType::Device => {
                        if props.get("media.class") != Some("Audio/Device") {
                            return;
                        }
                        let Ok(device) = reg.bind::<Device, _>(global) else {
                            return;
                        };
                        let device_id = global.id;
                        let ts_dev = Rc::clone(&ts_add);
                        let listener = device
                            .add_listener_local()
                            .info(move |info| {
                                if let Some(p) = info.props() {
                                    let meta = PipeWireDeviceMeta {
                                        bus: p.get("device.bus").map(str::to_string),
                                        vendor_id: p
                                            .get("device.vendor.id")
                                            .and_then(normalize_usb_hex_id),
                                        product_id: p
                                            .get("device.product.id")
                                            .and_then(normalize_usb_hex_id),
                                    };
                                    ts_dev.borrow_mut().upsert_device_meta(device_id, meta);
                                }
                            })
                            .register();
                        devices_add.borrow_mut().insert(
                            device_id,
                            BoundDevice { _listener: listener, _device: device },
                        );
                        if !ts_add.borrow().state.initial_sync_done {
                            if let Some(c) = core_weak.upgrade() {
                                if let Ok(seq) = c.sync(0) {
                                    sync_seq_reg.set(Some(seq));
                                }
                            }
                        }
                    }
                    ObjectType::Node => {
                        let Some(media_class) = props.get("media.class") else {
                            return;
                        };
                        let kind = match media_class {
                            "Audio/Sink" => AudioNodeKind::Sink,
                            "Audio/Source" | "Audio/Source/Virtual" => AudioNodeKind::Source,
                            "Stream/Output/Audio" => AudioNodeKind::Stream,
                            _ => return,
                        };
                        if kind == AudioNodeKind::Stream
                            && props.get("application.id") == Some(NOTIF_SOUND_APP_ID)
                        {
                            return;
                        }
                        let is_sink = kind == AudioNodeKind::Sink;

                        let name = props.get("node.name").unwrap_or("").to_string();
                        let description = if kind == AudioNodeKind::Stream {
                            props
                                .get("application.name")
                                .or_else(|| props.get("media.name"))
                                .or_else(|| props.get("node.description"))
                                .or_else(|| props.get("node.name"))
                                .unwrap_or("")
                                .to_string()
                        } else {
                            props
                                .get("node.description")
                                .or_else(|| props.get("node.nick"))
                                .or_else(|| props.get("node.name"))
                                .unwrap_or("")
                                .to_string()
                        };

                        let device_id = props.get("device.id").and_then(|s| s.parse::<u32>().ok());
                        let device_bus = props.get("device.bus").map(str::to_string);
                        let vendor_id =
                            props.get("device.vendor.id").and_then(normalize_usb_hex_id);
                        let product_id = props
                            .get("device.product.id")
                            .and_then(normalize_usb_hex_id);

                        let node: Node = match reg.bind(global) {
                            Ok(n) => n,
                            Err(err) => {
                                log::warn!("failed to bind PipeWire node {}: {err}", global.id);
                                return;
                            }
                        };

                        let mut dev = AudioDevice {
                            id: global.id,
                            name,
                            description,
                            is_sink,
                            volume_pct: 100,
                            muted: false,
                            channels: 2,
                            props_pending: true,
                            device_id,
                            device_bus,
                            vendor_id,
                            product_id,
                        };
                        {
                            let mut st = ts_add.borrow_mut();
                            st.apply_device_meta_to_node(&mut dev);
                            st.upsert_device(kind, dev);
                        }

                        let node_id = global.id;
                        let ts_param = Rc::clone(&ts_add);
                        let listener = node
                            .add_listener_local()
                            .param(move |_seq, param_id, _index, _next, param| {
                                if param_id != ParamType::Props {
                                    return;
                                }
                                let Some(pod) = param else {
                                    return;
                                };
                                let (mute, vols) = parse_props_pod(pod);
                                if mute.is_some() || vols.is_some() {
                                    ts_param
                                        .borrow_mut()
                                        .update_device_props(node_id, kind, mute, vols);
                                }
                            })
                            .register();

                        node.subscribe_params(&[ParamType::Props]);
                        node.enum_params(0, Some(ParamType::Props), 0, u32::MAX);
                        nodes_add
                            .borrow_mut()
                            .insert(global.id, BoundNode { _listener: listener, node });
                        if !ts_add.borrow().state.initial_sync_done {
                            if let Some(core) = core_weak.upgrade() {
                                if let Ok(seq) = core.sync(0) {
                                    sync_seq_reg.set(Some(seq));
                                }
                            }
                        }
                    }
                    ObjectType::Metadata => {
                        if props.get("metadata.name") != Some("default") {
                            return;
                        }
                        let metadata: Metadata = match reg.bind(global) {
                            Ok(m) => m,
                            Err(err) => {
                                log::warn!(
                                    "failed to bind PipeWire default metadata {}: {err}",
                                    global.id
                                );
                                return;
                            }
                        };

                        let ts_meta = Rc::clone(&ts_add);
                        let listener = metadata
                            .add_listener_local()
                            .property(move |subject, key, _type_, value| {
                                if subject != pipewire::core::PW_ID_CORE {
                                    return 0;
                                }
                                if let Some(key) = key {
                                    ts_meta.borrow_mut().set_metadata_property(key, value);
                                } else {
                                    ts_meta.borrow_mut().clear_metadata();
                                }
                                0
                            })
                            .register();

                        *meta_add.borrow_mut() =
                            Some(BoundMetadata { id: global.id, _listener: listener, metadata });
                        if !ts_add.borrow().state.initial_sync_done {
                            if let Some(core) = core_weak.upgrade() {
                                if let Ok(seq) = core.sync(0) {
                                    sync_seq_reg.set(Some(seq));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            })
            .global_remove(move |id| {
                if devices_remove.borrow_mut().remove(&id).is_some() {
                    ts_remove.borrow_mut().remove_device_meta(id);
                }
                if nodes_remove.borrow_mut().remove(&id).is_some() {
                    ts_remove.borrow_mut().remove_device(id);
                }
                let remove_meta = meta_remove.borrow().as_ref().is_some_and(|m| m.id == id);
                if remove_meta {
                    *meta_remove.borrow_mut() = None;
                    ts_remove.borrow_mut().clear_metadata();
                }
            })
            .register()
    };

    if let Ok(seq) = core.sync(0) {
        sync_seq.set(Some(seq));
    }

    let cmd_receiver = {
        let ml = mainloop.clone();
        let ts = Rc::clone(&thread_state);
        let nodes = Rc::clone(&nodes);
        let meta = Rc::clone(&default_metadata);
        let core_play = core.clone();
        let chime_stream: Rc<RefCell<Option<ChimeStream>>> = Rc::new(RefCell::new(None));
        let shutdown_req = Rc::clone(&shutdown_requested);

        rx.attach(mainloop.loop_(), move |cmd| match cmd {
            AudioCommand::SetVolume { node_id, volume_pct } => {
                let clamped_pct = volume_pct.min(150);
                let channels = ts
                    .borrow()
                    .find_device(node_id)
                    .map(|d| d.channels)
                    .unwrap_or(2);
                if let Some(bound) = nodes.borrow().get(&node_id) {
                    let vols = vec![pct_to_linear(clamped_pct); channels.max(1)];
                    let bytes = build_props_pod(None, Some(&vols));
                    if let Some(pod) = Pod::from_bytes(&bytes) {
                        bound.node.set_param(ParamType::Props, 0, pod);
                        ts.borrow_mut()
                            .set_device_volume_optimistic(node_id, clamped_pct);
                    }
                }
            }
            AudioCommand::SetMute { node_id, muted } => {
                if let Some(bound) = nodes.borrow().get(&node_id) {
                    let bytes = build_props_pod(Some(muted), None);
                    if let Some(pod) = Pod::from_bytes(&bytes) {
                        bound.node.set_param(ParamType::Props, 0, pod);
                        ts.borrow_mut().set_device_mute_optimistic(node_id, muted);
                    }
                }
            }
            AudioCommand::StepDefaultSinkVolume { delta_pct } => {
                let target = ts.borrow().state.default_sink().cloned();
                if let Some(dev) = target {
                    if let Some(bound) = nodes.borrow().get(&dev.id) {
                        let new_pct =
                            (dev.volume_pct as i16 + delta_pct as i16).clamp(0, 150) as u8;
                        let vols = vec![pct_to_linear(new_pct); dev.channels.max(1)];
                        let bytes = build_props_pod(None, Some(&vols));
                        if let Some(pod) = Pod::from_bytes(&bytes) {
                            bound.node.set_param(ParamType::Props, 0, pod);
                            ts.borrow_mut()
                                .set_device_volume_optimistic(dev.id, new_pct);
                        }
                    }
                }
            }
            AudioCommand::ToggleDefaultSinkMute => {
                let target = ts.borrow().state.default_sink().cloned();
                if let Some(dev) = target {
                    if let Some(bound) = nodes.borrow().get(&dev.id) {
                        let new_muted = !dev.muted;
                        let bytes = build_props_pod(Some(new_muted), None);
                        if let Some(pod) = Pod::from_bytes(&bytes) {
                            bound.node.set_param(ParamType::Props, 0, pod);
                            ts.borrow_mut()
                                .set_device_mute_optimistic(dev.id, new_muted);
                        }
                    }
                }
            }
            AudioCommand::SetDefaultSink { name } => {
                if let Some(ref bound) = *meta.borrow() {
                    let json = serde_json::json!({ "name": name }).to_string();
                    bound.metadata.set_property(
                        0,
                        "default.configured.audio.sink",
                        Some("Spa:String:JSON"),
                        Some(&json),
                    );
                }
            }
            AudioCommand::SetDefaultSource { name } => {
                if let Some(ref bound) = *meta.borrow() {
                    let json = serde_json::json!({ "name": name }).to_string();
                    bound.metadata.set_property(
                        0,
                        "default.configured.audio.source",
                        Some("Spa:String:JSON"),
                        Some(&json),
                    );
                }
            }
            AudioCommand::PlayPcm { samples } => {
                if samples.is_empty() {
                    return;
                }
                let mut slot = chime_stream.borrow_mut();
                if slot.as_ref().is_some_and(|cs| cs.errored.get()) {
                    *slot = None;
                }
                if let Some(cs) = slot.as_ref() {
                    {
                        let mut buf = cs.state.borrow_mut();
                        buf.samples = samples;
                        buf.pos = 0;
                        buf.draining = false;
                    }
                    if let Err(err) = cs.stream.set_active(true) {
                        log::debug!("failed to activate notification chime stream: {err}");
                        *slot = None;
                    }
                } else {
                    match create_chime_stream(&core_play, samples) {
                        Ok(cs) => {
                            if let Err(err) = cs.stream.set_active(true) {
                                log::debug!(
                                    "failed to activate new notification chime stream: {err}"
                                );
                            } else {
                                *slot = Some(cs);
                            }
                        }
                        Err(err) => {
                            log::warn!(
                                "failed to create notification chime PipeWire stream: {err}"
                            );
                        }
                    }
                }
            }
            AudioCommand::Shutdown => {
                shutdown_req.set(true);
                ml.quit();
            }
        })
    };

    let started = Instant::now();
    mainloop.run();
    let rx = cmd_receiver.deattach();
    if shutdown_requested.get() || shutdown.load(Ordering::Acquire) {
        (SessionExit::Shutdown, rx)
    } else {
        (
            SessionExit::Reconnect {
                connected: started.elapsed() >= Duration::from_secs(PW_STABLE_SESSION_SECS),
            },
            rx,
        )
    }
}

fn run_pipewire_thread(
    shared_state: Arc<Mutex<AudioState>>,
    wakeup_write: Option<Arc<OwnedFd>>,
    mut rx: pipewire::channel::Receiver<AudioCommand>,
    alive: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) {
    let _alive_guard = AliveGuard(Arc::clone(&alive));
    let mut backoff_ms = PW_RECONNECT_INITIAL_MS;

    loop {
        let (exit, next_rx) =
            run_pipewire_session(&shared_state, wakeup_write.clone(), rx, &shutdown);
        rx = next_rx;

        match exit {
            SessionExit::Shutdown => break,
            SessionExit::Reconnect { connected } => {
                if connected {
                    backoff_ms = PW_RECONNECT_INITIAL_MS;
                }
                let mut remaining_ms = backoff_ms;
                while remaining_ms > 0 {
                    if shutdown.load(Ordering::Acquire) {
                        return;
                    }
                    let step = remaining_ms.min(PW_RECONNECT_POLL_MS);
                    thread::sleep(Duration::from_millis(step));
                    remaining_ms -= step;
                }
                if !connected {
                    backoff_ms = next_reconnect_backoff_ms(backoff_ms);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_cubic_volume_conversion_round_trips_and_clamps() {
        assert_eq!(linear_to_pct(-0.5), 0);
        assert_eq!(linear_to_pct(0.0), 0);
        assert_eq!(linear_to_pct(1.0), 100);
        assert_eq!(linear_to_pct(10.0), 150);

        assert!((pct_to_linear(0) - 0.0).abs() < 1e-6);
        assert!((pct_to_linear(100) - 1.0).abs() < 1e-6);
        assert!((pct_to_linear(200) - pct_to_linear(150)).abs() < 1e-6);

        for pct in 0..=150 {
            let linear = pct_to_linear(pct);
            assert_eq!(linear_to_pct(linear), pct, "round-trip failed for {pct}%");
        }
    }

    #[test]
    fn audio_state_default_sink_prefers_named_sink_and_falls_back_to_first() {
        let sink1 = AudioDevice {
            id: 10,
            name: "alsa_output.pci-1".into(),
            description: "Speakers".into(),
            is_sink: true,
            volume_pct: 50,
            muted: false,
            channels: 2,
            ..Default::default()
        };
        let sink2 = AudioDevice {
            id: 20,
            name: "alsa_output.usb-2".into(),
            description: "Headphones".into(),
            is_sink: true,
            volume_pct: 80,
            muted: true,
            channels: 2,
            ..Default::default()
        };

        let mut state = AudioState {
            available: true,
            default_sink_name: Some("alsa_output.usb-2".into()),
            sinks: vec![sink1.clone(), sink2.clone()],
            ..Default::default()
        };
        assert_eq!(state.default_sink(), Some(&sink2));

        state.default_sink_name = Some("nonexistent".into());
        assert_eq!(state.default_sink(), Some(&sink1));

        state.default_sink_name = None;
        assert_eq!(state.default_sink(), Some(&sink1));

        state.sinks.clear();
        assert_eq!(state.default_sink(), None);
    }

    #[test]
    fn audio_parses_metadata_json_and_round_trips_props_pod() {
        assert_eq!(
            parse_metadata_node_name(r#"{"name":"alsa_output.pci-0000_00_1f.3.analog-stereo"}"#),
            Some("alsa_output.pci-0000_00_1f.3.analog-stereo".into())
        );
        assert_eq!(parse_metadata_node_name(r#"{"other":"value"}"#), None);
        assert_eq!(parse_metadata_node_name("not-json"), None);

        let vols = [0.25_f32, 0.5_f32, 0.75_f32];
        let bytes = build_props_pod(Some(true), Some(&vols));
        let pod = Pod::from_bytes(&bytes).expect("serialized Props pod must parse");
        let (mute, parsed_vols) = parse_props_pod(pod);
        assert_eq!(mute, Some(true));
        let parsed_vols = parsed_vols.expect("channelVolumes must be present");
        assert_eq!(parsed_vols.len(), 3);
        for (a, b) in parsed_vols.iter().zip(vols.iter()) {
            assert!((a - b).abs() < 1e-6);
        }

        let mute_only = build_props_pod(Some(false), None);
        let pod = Pod::from_bytes(&mute_only).expect("mute-only Props pod must parse");
        assert_eq!(parse_props_pod(pod), (Some(false), None));

        assert_eq!(Pod::from_bytes(&[1, 2, 3]).map(parse_props_pod), None);
    }

    #[test]
    fn wakeup_pipe_eof_disables_wakeup_fd_without_spinning() {
        let (read_fd, write_fd) = create_nonblocking_pipe().expect("pipe2 should succeed");
        let (tx, _rx) = pipewire::channel::channel();
        let backend = AudioBackend {
            state: Arc::new(Mutex::new(AudioState::default())),
            tx,
            wakeup_read: Some(read_fd),
            wakeup_closed: AtomicBool::new(false),
            alive: Arc::new(AtomicBool::new(false)),
            shutdown: Arc::new(AtomicBool::new(false)),
            thread: None,
        };

        assert!(backend.wakeup_fd().is_some());
        notify_wakeup(Some(&write_fd));
        drop(write_fd);

        // Drains the pending byte and observes EOF on the second read.
        assert!(backend.drain_wakeup());
        assert_eq!(backend.wakeup_fd(), None);
        assert!(!backend.drain_wakeup());
    }

    #[test]
    fn wakeup_pipe_immediate_eof_marks_closed() {
        let (read_fd, write_fd) = create_nonblocking_pipe().expect("pipe2 should succeed");
        let (tx, _rx) = pipewire::channel::channel();
        let backend = AudioBackend {
            state: Arc::new(Mutex::new(AudioState::default())),
            tx,
            wakeup_read: Some(read_fd),
            wakeup_closed: AtomicBool::new(false),
            alive: Arc::new(AtomicBool::new(false)),
            shutdown: Arc::new(AtomicBool::new(false)),
            thread: None,
        };

        drop(write_fd);
        assert!(!backend.drain_wakeup());
        assert_eq!(backend.wakeup_fd(), None);
    }

    #[test]
    fn thread_audio_state_optimistic_updates_accumulate_and_param_overrides() {
        let shared = Arc::new(Mutex::new(AudioState::default()));
        let mut ts = ThreadAudioState::new(Arc::clone(&shared), None);
        ts.state.available = true;
        ts.upsert_device(
            AudioNodeKind::Sink,
            AudioDevice {
                id: 42,
                name: "sink".into(),
                description: "Speakers".into(),
                is_sink: true,
                volume_pct: 50,
                muted: false,
                channels: 2,
                ..Default::default()
            },
        );

        // Simulate rapid scroll steps in one batch before PipeWire replies.
        for delta in [5_i8, 5, 5] {
            let dev = ts.state.default_sink().cloned().unwrap();
            let next = (dev.volume_pct as i16 + delta as i16).clamp(0, 150) as u8;
            ts.set_device_volume_optimistic(dev.id, next);
        }
        assert_eq!(shared.lock().unwrap().default_sink().unwrap().volume_pct, 65);

        // Clamped SetVolume
        ts.set_device_volume_optimistic(42, 200);
        assert_eq!(shared.lock().unwrap().default_sink().unwrap().volume_pct, 150);

        // Toggle mute twice in one batch
        let muted1 = !ts.state.default_sink().unwrap().muted;
        ts.set_device_mute_optimistic(42, muted1);
        assert!(shared.lock().unwrap().default_sink().unwrap().muted);
        let muted2 = !ts.state.default_sink().unwrap().muted;
        ts.set_device_mute_optimistic(42, muted2);
        assert!(!shared.lock().unwrap().default_sink().unwrap().muted);

        // Authoritative PipeWire param callback overrides optimistic state.
        ts.update_device_props(
            42,
            AudioNodeKind::Sink,
            Some(true),
            Some(vec![pct_to_linear(70); 2]),
        );
        let snap = shared.lock().unwrap().clone();
        let dev = snap.default_sink().unwrap();
        assert_eq!(dev.volume_pct, 70);
        assert!(dev.muted);

        // Fatal core error reset clears stale sinks/sources.
        ts.state = AudioState::default();
        ts.publish();
        let cleared = shared.lock().unwrap().clone();
        assert!(!cleared.available);
        assert!(cleared.sinks.is_empty());
        assert!(cleared.sources.is_empty());
        assert!(cleared.streams.is_empty());
    }

    #[test]
    fn audio_state_default_source_and_streams_optimistic_updates() {
        let shared = Arc::new(Mutex::new(AudioState::default()));
        let mut ts = ThreadAudioState::new(Arc::clone(&shared), None);
        ts.state.available = true;

        let src1 = AudioDevice {
            id: 100,
            name: "alsa_input.pci-1".into(),
            description: "Internal Mic".into(),
            is_sink: false,
            volume_pct: 100,
            muted: false,
            channels: 1,
            ..Default::default()
        };
        let src2 = AudioDevice {
            id: 101,
            name: "alsa_input.usb-2".into(),
            description: "USB Mic".into(),
            is_sink: false,
            volume_pct: 80,
            muted: false,
            channels: 2,
            ..Default::default()
        };
        ts.upsert_device(AudioNodeKind::Source, src1.clone());
        ts.upsert_device(AudioNodeKind::Source, src2.clone());

        // default_source() falls back to first source when unset or nonexistent, and prefers named match.
        assert_eq!(ts.state.default_source(), Some(&src1));
        ts.state.default_source_name = Some("missing-source".into());
        assert_eq!(ts.state.default_source(), Some(&src1));
        ts.state.default_source_name = Some("alsa_input.usb-2".into());
        assert_eq!(ts.state.default_source(), Some(&src2));

        // Optimistic volume and mute updates on a source.
        ts.set_device_volume_optimistic(101, 130);
        ts.set_device_mute_optimistic(101, true);
        let snap = shared.lock().unwrap().clone();
        let updated_src = snap.default_source().unwrap();
        assert_eq!(updated_src.volume_pct, 130);
        assert!(updated_src.muted);

        // Stream upsert, optimistic volume/mute updates, param props override, and removal.
        ts.upsert_device(
            AudioNodeKind::Stream,
            AudioDevice {
                id: 200,
                name: "Firefox".into(),
                description: "Firefox".into(),
                is_sink: false,
                volume_pct: 100,
                muted: false,
                channels: 2,
                ..Default::default()
            },
        );
        assert_eq!(shared.lock().unwrap().streams.len(), 1);
        assert_eq!(shared.lock().unwrap().streams[0].id, 200);

        ts.set_device_volume_optimistic(200, 65);
        ts.set_device_mute_optimistic(200, true);
        {
            let snap = shared.lock().unwrap();
            assert_eq!(snap.streams[0].volume_pct, 65);
            assert!(snap.streams[0].muted);
        }

        ts.update_device_props(
            200,
            AudioNodeKind::Stream,
            Some(false),
            Some(vec![pct_to_linear(90); 2]),
        );
        {
            let snap = shared.lock().unwrap();
            assert_eq!(snap.streams[0].volume_pct, 90);
            assert!(!snap.streams[0].muted);
        }

        ts.remove_device(200);
        assert!(shared.lock().unwrap().streams.is_empty());

        ts.state.sources.clear();
        assert_eq!(ts.state.default_source(), None);
    }

    #[test]
    fn device_meta_propagates_to_nodes_regardless_of_arrival_order() {
        let shared = Arc::new(Mutex::new(AudioState::default()));
        let mut ts = ThreadAudioState::new(Arc::clone(&shared), None);

        // Device-before-Node: metadata arrives before the sink node.
        ts.upsert_device_meta(
            42,
            PipeWireDeviceMeta {
                bus: Some("usb".into()),
                vendor_id: Some("1234".into()),
                product_id: Some("abcd".into()),
            },
        );
        let mut sink = AudioDevice {
            id: 10,
            name: "alsa_output.usb-headset".into(),
            description: "USB Headset".into(),
            is_sink: true,
            volume_pct: 100,
            muted: false,
            channels: 2,
            device_id: Some(42),
            ..Default::default()
        };
        ts.apply_device_meta_to_node(&mut sink);
        ts.upsert_device(AudioNodeKind::Sink, sink);

        {
            let snap = shared.lock().unwrap();
            assert_eq!(snap.sinks.len(), 1);
            let s = &snap.sinks[0];
            assert!(s.is_usb());
            assert_eq!(s.device_id, Some(42));
            assert_eq!(s.device_bus.as_deref(), Some("usb"));
            assert_eq!(s.vendor_id.as_deref(), Some("1234"));
            assert_eq!(s.product_id.as_deref(), Some("abcd"));
        }

        // Node-before-Device: source node arrives before its Device object.
        let mut src = AudioDevice {
            id: 20,
            name: "alsa_input.usb-mic".into(),
            description: "USB Mic".into(),
            is_sink: false,
            volume_pct: 100,
            muted: false,
            channels: 1,
            device_id: Some(99),
            ..Default::default()
        };
        ts.apply_device_meta_to_node(&mut src);
        assert!(!src.is_usb());
        ts.upsert_device(AudioNodeKind::Source, src);

        ts.upsert_device_meta(
            99,
            PipeWireDeviceMeta {
                bus: Some("USB".into()),
                vendor_id: Some("046d".into()),
                product_id: Some("0a8f".into()),
            },
        );

        {
            let snap = shared.lock().unwrap();
            assert_eq!(snap.sources.len(), 1);
            let s = &snap.sources[0];
            assert!(s.is_usb());
            assert_eq!(s.device_bus.as_deref(), Some("USB"));
            assert_eq!(s.vendor_id.as_deref(), Some("046d"));
            assert_eq!(s.product_id.as_deref(), Some("0a8f"));
        }

        // Re-upserting existing node refreshes metadata fields.
        ts.upsert_device(
            AudioNodeKind::Sink,
            AudioDevice {
                id: 10,
                name: "alsa_output.pci".into(),
                description: "Built-in".into(),
                is_sink: true,
                volume_pct: 100,
                muted: false,
                channels: 2,
                props_pending: false,
                device_id: Some(7),
                device_bus: Some("pci".into()),
                vendor_id: None,
                product_id: None,
            },
        );
        {
            let snap = shared.lock().unwrap();
            let s = &snap.sinks[0];
            assert!(!s.is_usb());
            assert_eq!(s.device_id, Some(7));
            assert_eq!(s.device_bus.as_deref(), Some("pci"));
            assert_eq!(s.vendor_id, None);
            assert_eq!(s.product_id, None);
        }

        // remove_device_meta drops stored metadata for future nodes.
        ts.remove_device_meta(42);
        let mut future = AudioDevice { id: 30, device_id: Some(42), ..Default::default() };
        ts.apply_device_meta_to_node(&mut future);
        assert_eq!(future.device_bus, None);
    }

    #[test]
    fn normalize_usb_hex_id_handles_prefixes_case_and_invalid() {
        assert_eq!(normalize_usb_hex_id("0x046D"), Some("046d".into()));
        assert_eq!(normalize_usb_hex_id("0X1A"), Some("001a".into()));
        assert_eq!(normalize_usb_hex_id("  ab1  "), Some("0ab1".into()));
        assert_eq!(normalize_usb_hex_id("ffff"), Some("ffff".into()));
        assert_eq!(normalize_usb_hex_id("0"), Some("0000".into()));

        assert_eq!(normalize_usb_hex_id(""), None);
        assert_eq!(normalize_usb_hex_id("   "), None);
        assert_eq!(normalize_usb_hex_id("0x"), None);
        assert_eq!(normalize_usb_hex_id("12345"), None);
        assert_eq!(normalize_usb_hex_id("0x12345"), None);
        assert_eq!(normalize_usb_hex_id("zzzz"), None);
        assert_eq!(normalize_usb_hex_id("12g4"), None);
    }

    #[test]
    fn reconnect_backoff_doubles_and_caps_at_5s() {
        let mut backoff = PW_RECONNECT_INITIAL_MS;
        assert_eq!(backoff, 500);
        backoff = next_reconnect_backoff_ms(backoff);
        assert_eq!(backoff, 1_000);
        backoff = next_reconnect_backoff_ms(backoff);
        assert_eq!(backoff, 2_000);
        backoff = next_reconnect_backoff_ms(backoff);
        assert_eq!(backoff, 4_000);
        backoff = next_reconnect_backoff_ms(backoff);
        assert_eq!(backoff, 5_000);
        backoff = next_reconnect_backoff_ms(backoff);
        assert_eq!(backoff, 5_000);
    }

    #[test]
    fn is_pipewire_core_disconnected_matches_only_core_epipe() {
        assert!(is_pipewire_core_disconnected(pipewire::core::PW_ID_CORE, -libc::EPIPE));
        assert!(!is_pipewire_core_disconnected(pipewire::core::PW_ID_CORE, -libc::ENOENT));
        assert!(!is_pipewire_core_disconnected(pipewire::core::PW_ID_CORE, -libc::EINVAL));
        assert!(!is_pipewire_core_disconnected(8, -libc::EPIPE));
    }
}
