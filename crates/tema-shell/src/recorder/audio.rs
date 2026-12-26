use std::{
    cell::RefCell,
    collections::VecDeque,
    io::{self, Cursor, Write},
    os::fd::OwnedFd,
    rc::Rc,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use {
    nix::fcntl::{fcntl, FcntlArg, OFlag},
    pipewire::{
        context::ContextRc,
        keys,
        main_loop::MainLoopRc,
        properties::properties,
        spa::{
            self,
            buffer::ChunkFlags,
            param::audio::{AudioFormat, AudioInfoRaw},
            pod::{serialize::PodSerializer, Object, Pod, Value},
        },
        stream::{Stream, StreamFlags, StreamListener, StreamRc},
    },
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioCaptureMode {
    #[default]
    None,
    SystemMonitor,
    Microphone,
    Both,
}

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;

const APP_ID: &str = "tema-shell-recorder";
/// Linux `PIPE_BUF` (4096 bytes = 512 stereo `f32le` frames): non-blocking pipe writes
/// up to this size are atomic so partial writes cannot misalign stereo frames.
const PIPE_CHUNK_BYTES: usize = 4096;
/// Cap per-stream ring buffer at ~1 second of 48 kHz stereo `f32` samples.
const MAX_RING_SAMPLES: usize = (AUDIO_SAMPLE_RATE as usize) * (AUDIO_CHANNELS as usize);
const BOTH_TIMER_INTERVAL: Duration = Duration::from_millis(10);
const MONITOR_IDLE_THRESHOLD: Duration = Duration::from_millis(30);

/// Mixes two `f32` stereo slices into `out` (reusing allocation, clamping to `[-1.0, 1.0]`).
pub fn mix_f32_stereo(a: &[f32], b: &[f32], out: &mut Vec<f32>) {
    out.clear();
    let len = a.len().max(b.len());
    out.reserve(len);
    for i in 0..len {
        let sa = a.get(i).copied().unwrap_or(0.0);
        let sb = b.get(i).copied().unwrap_or(0.0);
        let sum = sa + sb;
        let clamped = if sum.is_nan() { 0.0 } else { sum.clamp(-1.0, 1.0) };
        out.push(clamped);
    }
}

pub struct PipeWireAudioCapture {
    quit_tx: Option<pipewire::channel::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl PipeWireAudioCapture {
    /// Spawns PipeWire capture thread writing interleaved `f32le` 48kHz stereo PCM to `output_fd`.
    /// For `AudioCaptureMode::None`, returns an idle no-op handle immediately (closing `output_fd`).
    pub fn start(mode: AudioCaptureMode, output_fd: OwnedFd) -> Result<Self, String> {
        if mode == AudioCaptureMode::None {
            drop(output_fd);
            return Ok(Self { quit_tx: None, thread: None });
        }

        let raw_flags = fcntl(&output_fd, FcntlArg::F_GETFL)
            .map_err(|err| format!("failed to get audio pipe flags: {err}"))?;
        let nonblock_flags = OFlag::from_bits_truncate(raw_flags) | OFlag::O_NONBLOCK;
        fcntl(&output_fd, FcntlArg::F_SETFL(nonblock_flags))
            .map_err(|err| format!("failed to set O_NONBLOCK on audio pipe: {err}"))?;

        let (quit_tx, quit_rx) = pipewire::channel::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        let thread = thread::Builder::new()
            .name("tema-rec-audio".into())
            .spawn(move || {
                run_pipewire_capture(mode, output_fd, quit_rx, ready_tx);
            })
            .map_err(|err| format!("failed to spawn PipeWire audio capture thread: {err}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self { quit_tx: Some(quit_tx), thread: Some(thread) }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err("PipeWire audio capture thread exited during initialization".into())
            }
        }
    }

    fn shutdown(&mut self) {
        if let Some(tx) = self.quit_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }

    pub fn stop(mut self) {
        self.shutdown();
    }
}

impl Drop for PipeWireAudioCapture {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// `_listener` MUST precede `_stream` so the listener hook drops before `pw_stream` is destroyed.
struct CaptureStream {
    _listener: StreamListener<()>,
    _stream: StreamRc,
}

struct BothMixState {
    monitor_q: VecDeque<f32>,
    mic_q: VecDeque<f32>,
    a_scratch: Vec<f32>,
    b_scratch: Vec<f32>,
    mix_scratch: Vec<f32>,
    byte_scratch: Vec<u8>,
    last_monitor_at: Instant,
    output: std::fs::File,
}

impl BothMixState {
    fn new(output: std::fs::File) -> Self {
        Self {
            monitor_q: VecDeque::with_capacity(4096),
            mic_q: VecDeque::with_capacity(4096),
            a_scratch: Vec::with_capacity(2048),
            b_scratch: Vec::with_capacity(2048),
            mix_scratch: Vec::with_capacity(2048),
            byte_scratch: Vec::with_capacity(8192),
            last_monitor_at: Instant::now(),
            output,
        }
    }

    fn push_samples(queue: &mut VecDeque<f32>, bytes: &[u8]) {
        // Align to 8-byte stereo frames (`2 * f32`) so channels never drift.
        let aligned = bytes.len() & !7;
        let sample_count = aligned / 4;
        if sample_count == 0 {
            return;
        }
        if queue.len() + sample_count > MAX_RING_SAMPLES {
            let overflow = (queue.len() + sample_count - MAX_RING_SAMPLES) & !1;
            let drop_n = overflow.min(queue.len());
            queue.drain(..drop_n);
        }
        for chunk in bytes[..aligned].chunks_exact(4) {
            queue.push_back(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
    }

    fn drain_and_write(&mut self) {
        let count = self.monitor_q.len().max(self.mic_q.len()) & !1;
        if count == 0 {
            return;
        }

        self.a_scratch.clear();
        let mon_take = count.min(self.monitor_q.len()) & !1;
        self.a_scratch.extend(self.monitor_q.drain(..mon_take));

        self.b_scratch.clear();
        let mic_take = count.min(self.mic_q.len()) & !1;
        self.b_scratch.extend(self.mic_q.drain(..mic_take));

        mix_f32_stereo(&self.a_scratch, &self.b_scratch, &mut self.mix_scratch);

        self.byte_scratch.clear();
        self.byte_scratch.reserve(self.mix_scratch.len() * 4);
        for &sample in &self.mix_scratch {
            self.byte_scratch.extend_from_slice(&sample.to_le_bytes());
        }

        write_nonblocking_stereo_chunks(&mut self.output, &self.byte_scratch);
    }
}

/// Writes `bytes` (already 8-byte stereo-aligned) to `O_NONBLOCK` pipe in `<= PIPE_BUF`
/// chunks so a full pipe drops audio cleanly without blocking or misaligning frames.
fn write_nonblocking_stereo_chunks(output: &mut std::fs::File, bytes: &[u8]) {
    let aligned_len = bytes.len() & !7;
    let mut offset = 0;
    while offset < aligned_len {
        let end = (offset + PIPE_CHUNK_BYTES).min(aligned_len);
        let chunk = &bytes[offset..end];
        match output.write(chunk) {
            Ok(0) => break,
            Ok(n) => {
                offset += n;
                if n < chunk.len() {
                    // Partial non-pipe write guard: stop rather than risking misaligned remainder.
                    break;
                }
            }
            Err(err)
                if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::BrokenPipe) =>
            {
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                log::debug!("audio pipe write error: {err}");
                break;
            }
        }
    }
}

fn dequeue_stereo_bytes<F>(stream: &Stream, mut on_bytes: F)
where
    F: FnMut(&[u8]),
{
    while let Some(mut buf) = stream.dequeue_buffer() {
        let Some(data) = buf.datas_mut().first_mut() else {
            continue;
        };
        let chunk = data.chunk();
        if chunk.flags().contains(ChunkFlags::CORRUPTED) {
            continue;
        }
        let offset = chunk.offset() as usize;
        let size = chunk.size() as usize;
        if size == 0 {
            continue;
        }
        let Some(slice) = data.data() else {
            continue;
        };
        let end = offset.saturating_add(size).min(slice.len());
        if end > offset {
            let aligned_end = offset + ((end - offset) & !7);
            if aligned_end > offset {
                on_bytes(&slice[offset..aligned_end]);
            }
        }
    }
}

fn build_f32_stereo_format_pod() -> Result<Vec<u8>, String> {
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_rate(AUDIO_SAMPLE_RATE);
    audio_info.set_channels(AUDIO_CHANNELS);

    let obj = Value::Object(Object {
        type_: spa::sys::SPA_TYPE_OBJECT_Format,
        id: spa::sys::SPA_PARAM_EnumFormat,
        properties: audio_info.into(),
    });
    let (cursor, _) = PodSerializer::serialize(Cursor::new(Vec::new()), &obj)
        .map_err(|err| format!("failed to serialize PipeWire capture format pod: {err:?}"))?;
    Ok(cursor.into_inner())
}

fn connect_capture_stream<F>(
    core: &pipewire::core::CoreRc,
    name: &str,
    capture_sink: bool,
    mut on_bytes: F,
) -> Result<CaptureStream, String>
where
    F: FnMut(&[u8]) + 'static,
{
    let props = if capture_sink {
        properties! {
            *keys::MEDIA_TYPE => "Audio",
            *keys::MEDIA_CATEGORY => "Capture",
            *keys::MEDIA_ROLE => "Screen",
            *keys::STREAM_CAPTURE_SINK => "true",
            *keys::APP_ID => APP_ID,
        }
    } else {
        properties! {
            *keys::MEDIA_TYPE => "Audio",
            *keys::MEDIA_CATEGORY => "Capture",
            *keys::MEDIA_ROLE => "Screen",
            *keys::APP_ID => APP_ID,
        }
    };

    let stream = StreamRc::new(core.clone(), name, props)
        .map_err(|err| format!("PipeWire StreamRc::new({name}) failed: {err}"))?;

    let listener = stream
        .add_local_listener::<()>()
        .process(move |stream, _| {
            dequeue_stereo_bytes(stream, &mut on_bytes);
        })
        .register()
        .map_err(|err| format!("PipeWire StreamListener::register({name}) failed: {err}"))?;

    let param_bytes = build_f32_stereo_format_pod()?;
    let pod = Pod::from_bytes(&param_bytes)
        .ok_or_else(|| "serialized PipeWire audio format pod was invalid".to_string())?;
    let mut params = [pod];

    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|err| format!("PipeWire stream.connect({name}) failed: {err}"))?;

    Ok(CaptureStream { _listener: listener, _stream: stream })
}

fn run_pipewire_capture(
    mode: AudioCaptureMode,
    output_fd: OwnedFd,
    quit_rx: pipewire::channel::Receiver<()>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    pipewire::init();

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

    let ml_err = mainloop.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _seq, res, message| {
            if id == 0 {
                log::warn!("PipeWire audio capture core fatal error ({res}): {message}");
                ml_err.quit();
            }
        })
        .register();

    let ml_quit = mainloop.clone();
    let _quit_rx = quit_rx.attach(mainloop.loop_(), move |()| {
        ml_quit.quit();
    });

    let output_file = std::fs::File::from(output_fd);

    let mut streams: Vec<CaptureStream> = Vec::new();
    let mut _idle_timer = None;

    match mode {
        AudioCaptureMode::None => {
            let _ = ready_tx.send(Ok(()));
            return;
        }
        AudioCaptureMode::SystemMonitor => {
            let file = Rc::new(RefCell::new(output_file));
            match connect_capture_stream(&core, "tema-recorder-monitor", true, move |bytes| {
                write_nonblocking_stereo_chunks(&mut file.borrow_mut(), bytes);
            }) {
                Ok(s) => streams.push(s),
                Err(err) => {
                    drop(streams);
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            }
        }
        AudioCaptureMode::Microphone => {
            let file = Rc::new(RefCell::new(output_file));
            match connect_capture_stream(&core, "tema-recorder-mic", false, move |bytes| {
                write_nonblocking_stereo_chunks(&mut file.borrow_mut(), bytes);
            }) {
                Ok(s) => streams.push(s),
                Err(err) => {
                    drop(streams);
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            }
        }
        AudioCaptureMode::Both => {
            let mix_state = Rc::new(RefCell::new(BothMixState::new(output_file)));

            let mon_state = Rc::clone(&mix_state);
            let monitor_stream =
                match connect_capture_stream(&core, "tema-recorder-monitor", true, move |bytes| {
                    let mut st = mon_state.borrow_mut();
                    st.last_monitor_at = Instant::now();
                    BothMixState::push_samples(&mut st.monitor_q, bytes);
                    st.drain_and_write();
                }) {
                    Ok(s) => s,
                    Err(err) => {
                        drop(streams);
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
            streams.push(monitor_stream);

            let mic_state = Rc::clone(&mix_state);
            let mic_stream =
                match connect_capture_stream(&core, "tema-recorder-mic", false, move |bytes| {
                    let mut st = mic_state.borrow_mut();
                    BothMixState::push_samples(&mut st.mic_q, bytes);
                }) {
                    Ok(s) => s,
                    Err(err) => {
                        drop(streams);
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
            streams.push(mic_stream);

            // Fallback timer drains microphone samples as silence-mixed when the system
            // monitor stream is idle/suspended so one silent stream never stalls the other.
            let timer_state = Rc::clone(&mix_state);
            let timer = mainloop.loop_().add_timer(move |_| {
                let mut st = timer_state.borrow_mut();
                if st.last_monitor_at.elapsed() >= MONITOR_IDLE_THRESHOLD && !st.mic_q.is_empty() {
                    st.drain_and_write();
                }
            });
            let _ = timer.update_timer(Some(BOTH_TIMER_INTERVAL), Some(BOTH_TIMER_INTERVAL));
            _idle_timer = Some(timer);
        }
    }

    let _ = ready_tx.send(Ok(()));
    mainloop.run();

    // Explicit teardown order: drop TimerSource and CaptureStreams (StreamListener before
    // StreamRc) while MainLoopRc/CoreRc are still alive.
    drop(_idle_timer);
    drop(streams);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_f32_stereo_clamps_and_reuses_output_buffer() {
        let mut out = Vec::with_capacity(64);
        let initial_cap = out.capacity();
        let initial_ptr = out.as_ptr();

        let a = [0.8_f32, -0.8, 0.25, -0.5];
        let b = [0.6_f32, -0.7, 0.25, 0.5];
        mix_f32_stereo(&a, &b, &mut out);

        assert_eq!(out, vec![1.0, -1.0, 0.5, 0.0]);
        assert_eq!(out.capacity(), initial_cap);
        assert_eq!(out.as_ptr(), initial_ptr);

        // Unequal lengths treat missing samples as silence (0.0) and reuse allocation.
        let short = [0.5_f32, -0.25];
        let long = [0.25_f32, 0.25, 0.9, -1.2];
        mix_f32_stereo(&short, &long, &mut out);
        assert_eq!(out, vec![0.75, 0.0, 0.9, -1.0]);
        assert_eq!(out.capacity(), initial_cap);
        assert_eq!(out.as_ptr(), initial_ptr);

        // Empty slice on one side acts as pure pass-through/clamp.
        mix_f32_stereo(&[], &[-1.5, 1.5], &mut out);
        assert_eq!(out, vec![-1.0, 1.0]);
        assert_eq!(out.capacity(), initial_cap);
        assert_eq!(out.as_ptr(), initial_ptr);
    }
}
