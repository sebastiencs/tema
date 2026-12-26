use std::{
    io::{self, BufWriter, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

#[cfg(test)]
use std::sync::{Arc, Mutex};

use nix::fcntl::{fcntl, FcntlArg, FdFlag};

use crate::{
    recorder::{
        audio::{AudioCaptureMode, PipeWireAudioCapture, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE},
        capture::{
            CaptureEngine, CaptureEngineEvent, CaptureMode, CaptureSlotBuffer, CaptureSourceTarget,
            DEFAULT_RING_SLOTS,
        },
        mux::{MkvVideoCodec, MkvWriter},
        vaapi_h264::{VaapiH264Config, VaapiH264Encoder},
        vaapi_vpp::{VaapiContext, VaapiSurface, VaapiVpp},
    },
    render::gbm::GbmBo,
    screenshot::CropRect,
    wayland::client::{ShellEvent, WaylandClient},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecordingContainer {
    #[default]
    Mp4,
    Mkv,
    Webm,
}

impl RecordingContainer {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
            Self::Webm => "webm",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordingConfig {
    pub output_path: PathBuf,
    pub container: RecordingContainer,
    pub fps_cap: u32,
    pub paint_cursors: bool,
    pub crop: Option<CropRect>,
    pub audio: AudioCaptureMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordingState {
    Idle,
    Recording { output_path: PathBuf, started_at: Instant, frames_encoded: u64 },
    Finalizing,
    Failed(String),
}

/// Clamps `crop` (or full `(0, 0, src_w, src_h)`) to `(src_w, src_h)` and rounds
/// `width` and `height` down to even dimensions required by `yuv420p` encoders.
pub fn resolve_even_crop(
    src_w: u32,
    src_h: u32,
    crop: Option<CropRect>,
) -> Result<CropRect, String> {
    let (x, y, raw_w, raw_h) = match crop {
        Some(rect) => {
            let x = rect.x.min(src_w);
            let y = rect.y.min(src_h);
            let w = rect.width.min(src_w.saturating_sub(x));
            let h = rect.height.min(src_h.saturating_sub(y));
            (x, y, w, h)
        }
        None => (0, 0, src_w, src_h),
    };
    let width = raw_w & !1;
    let height = raw_h & !1;
    if width < 2 || height < 2 {
        return Err("recording area too small".to_string());
    }
    Ok(CropRect { x, y, width, height })
}

/// Crops a BGRA/BGRx row-strided frame into `dst` (reusing allocation, zero RGBA swizzle).
pub fn crop_bgra_frame(
    src: &[u8],
    src_stride: usize,
    src_w: u32,
    src_h: u32,
    crop: CropRect,
    dst: &mut Vec<u8>,
) -> (u32, u32) {
    dst.clear();
    let Ok(resolved) = resolve_even_crop(src_w, src_h, Some(crop)) else {
        return (0, 0);
    };

    let row_bytes = (resolved.width as usize) * 4;
    let x_bytes = (resolved.x as usize) * 4;
    let min_row_end = x_bytes.saturating_add(row_bytes);
    if src_stride < min_row_end {
        return (0, 0);
    }
    let last_row_end = ((resolved.y + resolved.height - 1) as usize)
        .saturating_mul(src_stride)
        .saturating_add(min_row_end);
    if src.len() < last_row_end {
        return (0, 0);
    }

    dst.reserve(row_bytes.saturating_mul(resolved.height as usize));
    for row in resolved.y..(resolved.y + resolved.height) {
        let start = (row as usize) * src_stride + x_bytes;
        dst.extend_from_slice(&src[start..start + row_bytes]);
    }

    (resolved.width, resolved.height)
}

/// Probes `ffmpeg -hide_banner -encoders` once and caches whether `h264_nvenc` is available.
pub fn probe_nvenc_available() -> bool {
    static HAS_NVENC: OnceLock<bool> = OnceLock::new();
    *HAS_NVENC.get_or_init(|| {
        let Ok(output) = Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        if !output.status.success() {
            return false;
        }
        String::from_utf8_lossy(&output.stdout).contains("h264_nvenc")
    })
}

pub fn build_ffmpeg_args(
    config: &RecordingConfig,
    use_nvenc: bool,
    audio_fd: Option<i32>,
) -> Vec<String> {
    let mut args = vec![
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-f".to_string(),
        "matroska".to_string(),
        "-i".to_string(),
        "pipe:0".to_string(),
    ];

    if let Some(fd) = audio_fd {
        args.extend([
            "-f".to_string(),
            "f32le".to_string(),
            "-ar".to_string(),
            AUDIO_SAMPLE_RATE.to_string(),
            "-ac".to_string(),
            AUDIO_CHANNELS.to_string(),
            "-i".to_string(),
            format!("/dev/fd/{fd}"),
        ]);
    }

    args.extend(["-fps_mode".to_string(), "vfr".to_string()]);

    match config.container {
        RecordingContainer::Mp4 | RecordingContainer::Mkv => {
            if use_nvenc {
                args.extend([
                    "-c:v".to_string(),
                    "h264_nvenc".to_string(),
                    "-preset".to_string(),
                    "p4".to_string(),
                    "-pix_fmt".to_string(),
                    "yuv420p".to_string(),
                ]);
            } else {
                args.extend([
                    "-c:v".to_string(),
                    "libx264".to_string(),
                    "-preset".to_string(),
                    "ultrafast".to_string(),
                    "-crf".to_string(),
                    "20".to_string(),
                    "-pix_fmt".to_string(),
                    "yuv420p".to_string(),
                ]);
            }
            if config.container == RecordingContainer::Mp4 {
                args.extend(["-movflags".to_string(), "+faststart".to_string()]);
            }
        }
        RecordingContainer::Webm => {
            args.extend([
                "-c:v".to_string(),
                "libvpx-vp9".to_string(),
                "-deadline".to_string(),
                "realtime".to_string(),
                "-cpu-used".to_string(),
                "6".to_string(),
                "-pix_fmt".to_string(),
                "yuv420p".to_string(),
            ]);
        }
    }

    if audio_fd.is_some() {
        match config.container {
            RecordingContainer::Mp4 | RecordingContainer::Mkv => {
                args.extend([
                    "-c:a".to_string(),
                    "aac".to_string(),
                    "-b:a".to_string(),
                    "192k".to_string(),
                ]);
            }
            RecordingContainer::Webm => {
                args.extend([
                    "-c:a".to_string(),
                    "libopus".to_string(),
                    "-b:a".to_string(),
                    "128k".to_string(),
                ]);
            }
        }
    }

    args.push(config.output_path.to_string_lossy().into_owned());
    args
}

/// Builds `ffmpeg` arguments for muxing already-encoded H.264 packets (`-c:v copy -fps_mode passthrough`)
/// from a streaming Matroska pipe (`pipe:0`) into MP4 or MKV, with optional PipeWire PCM audio.
pub fn build_ffmpeg_copy_args(config: &RecordingConfig, audio_fd: Option<i32>) -> Vec<String> {
    let mut args = vec![
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-f".to_string(),
        "matroska".to_string(),
        "-i".to_string(),
        "pipe:0".to_string(),
    ];

    if let Some(fd) = audio_fd {
        args.extend([
            "-f".to_string(),
            "f32le".to_string(),
            "-ar".to_string(),
            AUDIO_SAMPLE_RATE.to_string(),
            "-ac".to_string(),
            AUDIO_CHANNELS.to_string(),
            "-i".to_string(),
            format!("/dev/fd/{fd}"),
        ]);
    }

    args.extend([
        "-c:v".to_string(),
        "copy".to_string(),
        "-fps_mode".to_string(),
        "passthrough".to_string(),
    ]);

    if config.container == RecordingContainer::Mp4 {
        args.extend(["-movflags".to_string(), "+faststart".to_string()]);
    }

    if audio_fd.is_some() {
        args.extend([
            "-c:a".to_string(),
            "aac".to_string(),
            "-b:a".to_string(),
            "192k".to_string(),
        ]);
    }

    args.push(config.output_path.to_string_lossy().into_owned());
    args
}

fn create_audio_pipe_for_child() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!("audio pipe2 failed: {}", io::Error::last_os_error()));
    }
    // SAFETY: `pipe2` succeeded and returned two valid, distinct open file descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

    let raw_flags = fcntl(&read_fd, FcntlArg::F_GETFD)
        .map_err(|err| format!("failed to get audio read fd flags: {err}"))?;
    let mut flags = FdFlag::from_bits_truncate(raw_flags);
    flags.remove(FdFlag::FD_CLOEXEC);
    fcntl(&read_fd, FcntlArg::F_SETFD(flags))
        .map_err(|err| format!("failed to clear FD_CLOEXEC on audio read fd: {err}"))?;

    Ok((read_fd, write_fd))
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct SharedMkvSink(Arc<Mutex<Vec<u8>>>);

#[cfg(test)]
impl SharedMkvSink {
    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.0.lock().expect("test sink lock").clone()
    }
}

#[cfg(test)]
impl Write for SharedMkvSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("test sink lock")
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FfmpegSinkProcess {
    child: Child,
    mkv_writer: MkvWriter<Box<dyn Write + Send>>,
    audio_capture: Option<PipeWireAudioCapture>,
}

fn spawn_ffmpeg_mkv_sink(
    config: &RecordingConfig,
    out_w: u32,
    out_h: u32,
    codec: MkvVideoCodec,
    codec_private: Option<&[u8]>,
    build_args: impl FnOnce(&RecordingConfig, Option<i32>) -> Vec<String>,
) -> Result<FfmpegSinkProcess, String> {
    let (audio_read_fd, audio_write_fd) = if config.audio != AudioCaptureMode::None {
        let (r, w) = create_audio_pipe_for_child()?;
        (Some(r), Some(w))
    } else {
        (None, None)
    };

    let args = build_args(config, audio_read_fd.as_ref().map(|fd| fd.as_raw_fd()));

    let mut child = Command::new("ffmpeg")
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn ffmpeg: {err}"))?;

    // Close parent's read end immediately after spawn so PipeWireAudioCapture
    // receives EPIPE if ffmpeg exits early.
    drop(audio_read_fd);

    let audio_capture = if let Some(write_fd) = audio_write_fd {
        match PipeWireAudioCapture::start(config.audio, write_fd) {
            Ok(cap) => Some(cap),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        }
    } else {
        None
    };

    let Some(stdin) = child.stdin.take() else {
        drop(audio_capture);
        let _ = child.kill();
        let _ = child.wait();
        return Err("ffmpeg child missing stdin pipe".to_string());
    };

    let writer: Box<dyn Write + Send> = Box::new(BufWriter::new(stdin));
    let mkv_writer = match MkvWriter::new_video(writer, out_w, out_h, codec, codec_private) {
        Ok(w) => w,
        Err(err) => {
            drop(audio_capture);
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("failed to initialize MKV stream to ffmpeg: {err}"));
        }
    };

    Ok(FfmpegSinkProcess { child, mkv_writer, audio_capture })
}

fn finish_ffmpeg_process(
    mkv_writer: &mut Option<MkvWriter<Box<dyn Write + Send>>>,
    audio_capture: &mut Option<PipeWireAudioCapture>,
    child: &mut Option<Child>,
    output_path: &Path,
) -> Result<PathBuf, String> {
    let flush_res = mkv_writer.as_mut().map(MkvWriter::flush);
    drop(mkv_writer.take());

    if let Some(audio) = audio_capture.take() {
        audio.stop();
    }

    if let Some(child) = child.take() {
        let output = child
            .wait_with_output()
            .map_err(|err| format!("failed to wait on ffmpeg: {err}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                format!("ffmpeg exited with {}", output.status)
            } else {
                format!("ffmpeg failed ({}): {stderr}", output.status)
            });
        }
    }

    if let Some(Err(err)) = flush_res {
        return Err(format!("failed to flush video stream to ffmpeg: {err}"));
    }

    Ok(output_path.to_path_buf())
}

fn drop_ffmpeg_process(
    mkv_writer: &mut Option<MkvWriter<Box<dyn Write + Send>>>,
    audio_capture: &mut Option<PipeWireAudioCapture>,
    child: &mut Option<Child>,
) {
    drop(mkv_writer.take());
    if let Some(audio) = audio_capture.take() {
        audio.stop();
    }
    if let Some(mut child) = child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub struct FfmpegFallbackEncoder {
    child: Option<Child>,
    mkv_writer: Option<MkvWriter<Box<dyn Write + Send>>>,
    audio_capture: Option<PipeWireAudioCapture>,
    crop_scratch: Vec<u8>,
    out_w: u32,
    out_h: u32,
    crop: CropRect,
    has_crop: bool,
    output_path: PathBuf,
}

impl FfmpegFallbackEncoder {
    pub fn start(config: &RecordingConfig, src_w: u32, src_h: u32) -> Result<Self, String> {
        let crop = resolve_even_crop(src_w, src_h, config.crop)?;
        let out_w = crop.width;
        let out_h = crop.height;

        let use_nvenc =
            matches!(config.container, RecordingContainer::Mp4 | RecordingContainer::Mkv)
                && probe_nvenc_available();
        let proc = spawn_ffmpeg_mkv_sink(
            config,
            out_w,
            out_h,
            MkvVideoCodec::RawBgra32,
            None,
            |cfg, audio_fd| build_ffmpeg_args(cfg, use_nvenc, audio_fd),
        )?;

        Ok(Self {
            child: Some(proc.child),
            mkv_writer: Some(proc.mkv_writer),
            audio_capture: proc.audio_capture,
            crop_scratch: Vec::new(),
            out_w,
            out_h,
            crop,
            has_crop: config.crop.is_some(),
            output_path: config.output_path.clone(),
        })
    }

    #[cfg(test)]
    pub(crate) fn start_in_memory<W: Write + Send + 'static>(
        config: &RecordingConfig,
        src_w: u32,
        src_h: u32,
        writer: W,
    ) -> Result<Self, String> {
        let crop = resolve_even_crop(src_w, src_h, config.crop)?;
        let out_w = crop.width;
        let out_h = crop.height;
        let writer: Box<dyn Write + Send> = Box::new(writer);
        let mkv_writer = MkvWriter::new_video(writer, out_w, out_h, MkvVideoCodec::RawBgra32, None)
            .map_err(|err| format!("failed to initialize MKV stream: {err}"))?;

        Ok(Self {
            child: None,
            mkv_writer: Some(mkv_writer),
            audio_capture: None,
            crop_scratch: Vec::new(),
            out_w,
            out_h,
            crop,
            has_crop: config.crop.is_some(),
            output_path: config.output_path.clone(),
        })
    }

    pub fn push_bgra_frame(
        &mut self,
        pts_ms: u64,
        bytes: &[u8],
        stride: usize,
        src_w: u32,
        src_h: u32,
    ) -> Result<(), String> {
        if src_w < self.crop.x.saturating_add(self.out_w)
            || src_h < self.crop.y.saturating_add(self.out_h)
        {
            return Err("capture size changed".to_string());
        }

        let row_bytes = (self.out_w as usize) * 4;
        let min_row_end = (self.crop.x as usize) * 4 + row_bytes;
        let last_row_end = ((self.crop.y + self.out_h - 1) as usize)
            .saturating_mul(stride)
            .saturating_add(min_row_end);
        if stride < min_row_end || bytes.len() < last_row_end {
            return Err("capture buffer smaller than expected frame".to_string());
        }

        let writer = self
            .mkv_writer
            .as_mut()
            .ok_or_else(|| "encoder already finished".to_string())?;

        if !self.has_crop
            && self.crop.x == 0
            && self.crop.y == 0
            && self.out_w == src_w
            && self.out_h == src_h
            && stride == row_bytes
        {
            let expected_len = row_bytes * (self.out_h as usize);
            writer
                .write_frame(pts_ms, true, &bytes[..expected_len])
                .map_err(|err| format!("failed to write video frame to ffmpeg: {err}"))?;
        } else {
            let (w, h) =
                crop_bgra_frame(bytes, stride, src_w, src_h, self.crop, &mut self.crop_scratch);
            if w != self.out_w || h != self.out_h {
                return Err("capture size changed".to_string());
            }
            writer
                .write_frame(pts_ms, true, &self.crop_scratch)
                .map_err(|err| format!("failed to write video frame to ffmpeg: {err}"))?;
        }

        Ok(())
    }

    /// Closes video/audio pipes so ffmpeg flushes and writes the container trailer (`moov`/Cues),
    /// then waits and verifies exit status.
    pub fn finish(mut self) -> Result<PathBuf, String> {
        finish_ffmpeg_process(
            &mut self.mkv_writer,
            &mut self.audio_capture,
            &mut self.child,
            &self.output_path,
        )
    }
}

impl Drop for FfmpegFallbackEncoder {
    fn drop(&mut self) {
        drop_ffmpeg_process(&mut self.mkv_writer, &mut self.audio_capture, &mut self.child);
    }
}

/// Zero-copy GPU recording pipeline: imports DMABUF capture slots directly into VA-API surfaces,
/// converts/crops to NV12 via `VaapiVpp`, encodes H.264 via `VaapiH264Encoder`, and muxes AVCC
/// packets with real PTS into `ffmpeg -c:v copy`.
pub struct VaapiPipelineEncoder {
    // CRITICAL drop order: `imported_slots` MUST drop before `ctx` (and before `CaptureEngine`'s `GbmBo`s).
    imported_slots: Vec<Option<VaapiSurface>>,
    nv12_surface: VaapiSurface,
    vpp: VaapiVpp,
    h264: VaapiH264Encoder,
    ctx: VaapiContext,
    crop: Option<CropRect>,
    child: Option<Child>,
    mkv_writer: Option<MkvWriter<Box<dyn Write + Send>>>,
    audio_capture: Option<PipeWireAudioCapture>,
    output_path: PathBuf,
}

impl VaapiPipelineEncoder {
    pub fn start(
        ctx: VaapiContext,
        config: &RecordingConfig,
        src_w: u32,
        src_h: u32,
        slot_count: usize,
    ) -> Result<Self, String> {
        let resolved = resolve_even_crop(src_w, src_h, config.crop)?;
        let out_w = resolved.width;
        let out_h = resolved.height;
        let nominal_fps = if config.fps_cap == 0 { 60 } else { config.fps_cap.clamp(1, 240) };

        let vpp = VaapiVpp::new(&ctx, out_w, out_h)?;
        let nv12_surface = ctx.create_nv12_surface(out_w, out_h)?;
        let h264 = VaapiH264Encoder::new(
            &ctx,
            VaapiH264Config {
                width: out_w,
                height: out_h,
                fps: nominal_fps,
                keyframe_interval: nominal_fps,
                qp: 22,
            },
        )?;

        let proc = spawn_ffmpeg_mkv_sink(
            config,
            out_w,
            out_h,
            MkvVideoCodec::H264,
            Some(h264.codec_private()),
            build_ffmpeg_copy_args,
        )?;

        let mut imported_slots = Vec::with_capacity(slot_count);
        imported_slots.resize_with(slot_count, || None);

        Ok(Self {
            imported_slots,
            nv12_surface,
            vpp,
            h264,
            ctx,
            crop: config.crop,
            child: Some(proc.child),
            mkv_writer: Some(proc.mkv_writer),
            audio_capture: proc.audio_capture,
            output_path: config.output_path.clone(),
        })
    }

    pub fn clear_imported_slots(&mut self) {
        for slot in &mut self.imported_slots {
            *slot = None;
        }
    }

    pub fn push_dmabuf_slot(
        &mut self,
        pts_ms: u64,
        slot_index: usize,
        bo: &GbmBo,
    ) -> Result<(), String> {
        if slot_index >= self.imported_slots.len() {
            self.imported_slots.resize_with(slot_index + 1, || None);
        }
        if self.imported_slots[slot_index].is_none() {
            let imported = self.ctx.import_gbm_bo(bo)?;
            self.imported_slots[slot_index] = Some(imported);
        }
        let src_surface = self.imported_slots[slot_index]
            .as_ref()
            .expect("imported slot surface initialized");

        self.vpp
            .convert_to_nv12(src_surface, &self.nv12_surface, self.crop, false)?;
        let (keyframe, avcc) = self.h264.encode_surface(&self.nv12_surface)?;

        let writer = self
            .mkv_writer
            .as_mut()
            .ok_or_else(|| "encoder already finished".to_string())?;
        writer
            .write_frame(pts_ms, keyframe, avcc)
            .map_err(|err| format!("failed to write video frame to ffmpeg: {err}"))?;
        Ok(())
    }

    pub fn finish(mut self) -> Result<PathBuf, String> {
        let res = finish_ffmpeg_process(
            &mut self.mkv_writer,
            &mut self.audio_capture,
            &mut self.child,
            &self.output_path,
        );
        self.clear_imported_slots();
        res
    }
}

impl Drop for VaapiPipelineEncoder {
    fn drop(&mut self) {
        drop_ffmpeg_process(&mut self.mkv_writer, &mut self.audio_capture, &mut self.child);
        self.clear_imported_slots();
    }
}

enum ActiveEncoder {
    Ffmpeg(FfmpegFallbackEncoder),
    Vaapi(VaapiPipelineEncoder),
}

impl ActiveEncoder {
    fn finish(self) -> Result<PathBuf, String> {
        match self {
            Self::Ffmpeg(enc) => enc.finish(),
            Self::Vaapi(enc) => enc.finish(),
        }
    }
}

pub struct RecorderSession {
    config: RecordingConfig,
    // CRITICAL drop order: `encoder` MUST be declared BEFORE `capture` so even an implicit
    // `Drop` without `stop()` destroys `imported_slots` (`VaapiSurface`s) before `CaptureEngine`'s `GbmBo`s!
    encoder: Option<ActiveEncoder>,
    pending_vaapi: Option<VaapiContext>,
    capture: CaptureEngine,
    state: RecordingState,
    pts_origin_ns: Option<u64>,
    last_frame_at: Option<Instant>,
    #[cfg(test)]
    test_sink: Option<SharedMkvSink>,
}

impl RecorderSession {
    pub fn start(
        client: &mut WaylandClient,
        target: CaptureSourceTarget,
        config: RecordingConfig,
    ) -> Result<Self, String> {
        let capture = CaptureEngine::start(
            client,
            target,
            CaptureMode::ShmOnly,
            config.paint_cursors,
            DEFAULT_RING_SLOTS,
            None,
        )?;
        let state = RecordingState::Recording {
            output_path: config.output_path.clone(),
            started_at: Instant::now(),
            frames_encoded: 0,
        };

        Ok(Self {
            config,
            encoder: None,
            pending_vaapi: None,
            capture,
            state,
            pts_origin_ns: None,
            last_frame_at: None,
            #[cfg(test)]
            test_sink: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn set_test_sink(&mut self, sink: SharedMkvSink) {
        self.test_sink = Some(sink);
    }

    pub fn handle_event(
        &mut self,
        client: &mut WaylandClient,
        event: &ShellEvent,
        now: Instant,
    ) -> bool {
        if let ShellEvent::CaptureConstraints { session_id, constraints } = event {
            if *session_id == self.capture.session_id() {
                if let Some(ActiveEncoder::Vaapi(vaapi)) = self.encoder.as_mut() {
                    vaapi.clear_imported_slots();
                }
                if self.encoder.is_none()
                    && matches!(
                        self.config.container,
                        RecordingContainer::Mp4 | RecordingContainer::Mkv
                    )
                {
                    if let Some(dev) = constraints.dmabuf_device {
                        match VaapiContext::open_for_drm_dev(dev) {
                            Ok(ctx)
                                if ctx.capabilities().has_vpp
                                    && ctx.capabilities().has_h264_encode =>
                            {
                                let allowed_mods = ctx.capture_allowed_modifiers();
                                self.pending_vaapi = Some(ctx);
                                self.capture.set_mode_and_modifiers(
                                    CaptureMode::PreferDmabuf,
                                    allowed_mods,
                                );
                            }
                            Ok(_) => {
                                log::debug!(
                                    "VA-API device lacks VPP or H.264 encode; keeping SHM capture"
                                );
                            }
                            Err(err) => {
                                log::debug!("VA-API open failed ({err}); keeping SHM capture");
                            }
                        }
                    }
                }
            }
        }

        let Some(cap_event) = self.capture.handle_event(client, event) else {
            return false;
        };

        match cap_event {
            CaptureEngineEvent::Configured { width, height, dmabuf } => {
                if self.encoder.is_none() && matches!(self.state, RecordingState::Recording { .. })
                {
                    if dmabuf {
                        let vaapi_res = match self.pending_vaapi.take() {
                            Some(ctx) => VaapiPipelineEncoder::start(
                                ctx,
                                &self.config,
                                width,
                                height,
                                self.capture.ring().slot_count(),
                            ),
                            None => Err("missing VA-API context for DMABUF capture".to_string()),
                        };
                        match vaapi_res {
                            Ok(vaapi) => self.encoder = Some(ActiveEncoder::Vaapi(vaapi)),
                            Err(err) => {
                                log::warn!(
                                    "VA-API pipeline startup failed ({err}); falling back to SHM"
                                );
                                match self.capture.fallback_to_shm(client) {
                                    Ok(()) => {
                                        match self.start_encoder(
                                            self.capture.ring().width(),
                                            self.capture.ring().height(),
                                        ) {
                                            Ok(enc) => {
                                                self.encoder = Some(ActiveEncoder::Ffmpeg(enc));
                                            }
                                            Err(msg) => self.state = RecordingState::Failed(msg),
                                        }
                                    }
                                    Err(fb_err) => self.state = RecordingState::Failed(fb_err),
                                }
                            }
                        }
                    } else {
                        self.pending_vaapi = None;
                        match self.start_encoder(width, height) {
                            Ok(enc) => self.encoder = Some(ActiveEncoder::Ffmpeg(enc)),
                            Err(msg) => self.state = RecordingState::Failed(msg),
                        }
                    }
                }
            }
            CaptureEngineEvent::Frame(frame) => {
                let RecordingState::Recording { started_at, frames_encoded, .. } = &mut self.state
                else {
                    self.capture.release_slot(frame.slot_index);
                    return true;
                };
                let Some(encoder) = self.encoder.as_mut() else {
                    self.capture.release_slot(frame.slot_index);
                    return true;
                };

                if self.config.fps_cap > 0 {
                    let min_interval = Duration::from_secs(1) / self.config.fps_cap;
                    if let Some(last) = self.last_frame_at {
                        if now.saturating_duration_since(last) < min_interval {
                            self.capture.release_slot(frame.slot_index);
                            self.capture.request_next_frame(client);
                            return true;
                        }
                    }
                }

                let pts_ms = match frame.info.presentation_time_ns {
                    Some(ns) => {
                        let origin = *self.pts_origin_ns.get_or_insert(ns);
                        ns.saturating_sub(origin) / 1_000_000
                    }
                    None => now.saturating_duration_since(*started_at).as_millis() as u64,
                };

                let push_result = match encoder {
                    ActiveEncoder::Vaapi(vaapi) => {
                        match self.capture.ring().slot_buffer(frame.slot_index) {
                            Some(CaptureSlotBuffer::Dmabuf { bo, .. }) => {
                                vaapi.push_dmabuf_slot(pts_ms, frame.slot_index, bo)
                            }
                            Some(CaptureSlotBuffer::Shm(_)) => {
                                Err("VA-API encoder received SHM capture slot".to_string())
                            }
                            None => Err(format!("missing capture slot {}", frame.slot_index)),
                        }
                    }
                    ActiveEncoder::Ffmpeg(ffmpeg) => {
                        match self.capture.shm_slot_bytes(frame.slot_index) {
                            Some((bytes, stride)) => ffmpeg.push_bgra_frame(
                                pts_ms,
                                bytes,
                                stride as usize,
                                frame.width,
                                frame.height,
                            ),
                            None => Err("capture slot has no readable SHM buffer".to_string()),
                        }
                    }
                };

                self.capture.release_slot(frame.slot_index);

                match push_result {
                    Ok(()) => {
                        *frames_encoded += 1;
                        self.last_frame_at = Some(now);
                        self.capture.request_next_frame(client);
                    }
                    Err(msg) => {
                        self.state = RecordingState::Failed(msg);
                    }
                }
            }
            CaptureEngineEvent::Stopped => {
                self.pending_vaapi = None;
                if matches!(self.state, RecordingState::Recording { .. }) {
                    self.state = RecordingState::Failed("capture session stopped".to_string());
                }
            }
            CaptureEngineEvent::Error(msg) => {
                self.pending_vaapi = None;
                if matches!(self.state, RecordingState::Recording { .. }) {
                    self.state = RecordingState::Failed(msg);
                }
            }
        }

        true
    }

    fn start_encoder(&self, width: u32, height: u32) -> Result<FfmpegFallbackEncoder, String> {
        #[cfg(test)]
        if let Some(sink) = &self.test_sink {
            return FfmpegFallbackEncoder::start_in_memory(
                &self.config,
                width,
                height,
                sink.clone(),
            );
        }
        FfmpegFallbackEncoder::start(&self.config, width, height)
    }

    pub fn state(&self) -> &RecordingState {
        &self.state
    }

    pub fn elapsed(&self, now: Instant) -> Option<Duration> {
        match &self.state {
            RecordingState::Recording { started_at, .. } => {
                Some(now.saturating_duration_since(*started_at))
            }
            _ => None,
        }
    }

    pub fn stop(mut self, client: &mut WaylandClient) -> Result<PathBuf, String> {
        self.pending_vaapi = None;
        let encoder = self.encoder.take();
        if let RecordingState::Failed(msg) = &self.state {
            let msg = msg.clone();
            drop(encoder);
            self.capture.stop(client);
            return Err(msg);
        }
        self.state = RecordingState::Finalizing;
        let finish_res = match encoder {
            Some(encoder) => encoder.finish(),
            None => Err("no frames captured".to_string()),
        };
        self.capture.stop(client);
        finish_res
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use {
        super::*,
        crate::wayland::{
            proto::{
                ext_image_copy_capture_frame_v1, ext_image_copy_capture_manager_v1,
                ext_image_copy_capture_session_v1, wl_callback, wl_display, wl_output, wl_registry,
                wl_shm,
            },
            wire::{EncodedMessage, MsgBuilder, MsgReader, WaylandSocket, WL_DISPLAY_ID},
        },
    };

    fn test_config(container: RecordingContainer, output: &str) -> RecordingConfig {
        RecordingConfig {
            output_path: PathBuf::from(output),
            container,
            fps_cap: 60,
            paint_cursors: true,
            crop: None,
            audio: AudioCaptureMode::None,
        }
    }

    #[test]
    fn build_ffmpeg_args_uses_matroska_vfr_never_rawvideo() {
        let mp4_cfg = test_config(RecordingContainer::Mp4, "/tmp/out.mp4");
        let mp4_x264 = build_ffmpeg_args(&mp4_cfg, false, None);
        assert!(!mp4_x264.windows(2).any(|w| w == ["-f", "rawvideo"]));
        assert!(mp4_x264
            .windows(4)
            .any(|w| w == ["-f", "matroska", "-i", "pipe:0"]));
        assert!(mp4_x264.windows(2).any(|w| w == ["-fps_mode", "vfr"]));
        assert!(mp4_x264.windows(2).any(|w| w == ["-c:v", "libx264"]));
        assert!(mp4_x264.windows(2).any(|w| w == ["-preset", "ultrafast"]));
        assert!(mp4_x264
            .windows(2)
            .any(|w| w == ["-movflags", "+faststart"]));
        assert!(!mp4_x264.iter().any(|a| a == "-c:a"));
        assert_eq!(mp4_x264.last().map(String::as_str), Some("/tmp/out.mp4"));

        let mp4_nvenc = build_ffmpeg_args(&mp4_cfg, true, Some(7));
        assert!(mp4_nvenc.windows(2).any(|w| w == ["-c:v", "h264_nvenc"]));
        assert!(mp4_nvenc.windows(2).any(|w| w == ["-preset", "p4"]));
        assert!(mp4_nvenc
            .windows(8)
            .any(|w| { w == ["-f", "f32le", "-ar", "48000", "-ac", "2", "-i", "/dev/fd/7"] }));
        assert!(mp4_nvenc
            .windows(4)
            .any(|w| w == ["-c:a", "aac", "-b:a", "192k"]));

        let mkv_cfg = test_config(RecordingContainer::Mkv, "/tmp/out.mkv");
        let mkv_args = build_ffmpeg_args(&mkv_cfg, false, Some(9));
        assert!(mkv_args.windows(2).any(|w| w == ["-fps_mode", "vfr"]));
        assert!(mkv_args.windows(2).any(|w| w == ["-c:v", "libx264"]));
        assert!(!mkv_args.iter().any(|a| a == "-movflags"));
        assert!(mkv_args
            .windows(4)
            .any(|w| w == ["-c:a", "aac", "-b:a", "192k"]));

        let webm_cfg = test_config(RecordingContainer::Webm, "/tmp/out.webm");
        let webm_args = build_ffmpeg_args(&webm_cfg, true, Some(11));
        assert!(webm_args.windows(2).any(|w| w == ["-fps_mode", "vfr"]));
        assert!(webm_args.windows(2).any(|w| w == ["-c:v", "libvpx-vp9"]));
        assert!(webm_args.windows(2).any(|w| w == ["-deadline", "realtime"]));
        assert!(webm_args.windows(2).any(|w| w == ["-cpu-used", "6"]));
        assert!(!webm_args
            .iter()
            .any(|a| a == "libx264" || a == "h264_nvenc"));
        assert!(!webm_args.iter().any(|a| a == "-movflags"));
        assert!(webm_args
            .windows(4)
            .any(|w| w == ["-c:a", "libopus", "-b:a", "128k"]));

        assert_eq!(RecordingContainer::Mp4.extension(), "mp4");
        assert_eq!(RecordingContainer::Mkv.extension(), "mkv");
        assert_eq!(RecordingContainer::Webm.extension(), "webm");
    }

    #[test]
    fn build_ffmpeg_copy_args_uses_matroska_copy_and_faststart() {
        let mp4_cfg = test_config(RecordingContainer::Mp4, "/tmp/vaapi.mp4");
        let mp4_no_audio = build_ffmpeg_copy_args(&mp4_cfg, None);
        assert!(mp4_no_audio
            .windows(4)
            .any(|w| w == ["-f", "matroska", "-i", "pipe:0"]));
        assert!(mp4_no_audio.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(mp4_no_audio
            .windows(2)
            .any(|w| w == ["-fps_mode", "passthrough"]));
        assert!(mp4_no_audio
            .windows(2)
            .any(|w| w == ["-movflags", "+faststart"]));
        assert!(!mp4_no_audio.iter().any(|a| a == "-c:a"));
        assert_eq!(mp4_no_audio.last().map(String::as_str), Some("/tmp/vaapi.mp4"));

        let mp4_audio = build_ffmpeg_copy_args(&mp4_cfg, Some(5));
        assert!(mp4_audio
            .windows(8)
            .any(|w| w == ["-f", "f32le", "-ar", "48000", "-ac", "2", "-i", "/dev/fd/5"]));
        assert!(mp4_audio
            .windows(4)
            .any(|w| w == ["-c:a", "aac", "-b:a", "192k"]));

        let mkv_cfg = test_config(RecordingContainer::Mkv, "/tmp/vaapi.mkv");
        let mkv_audio = build_ffmpeg_copy_args(&mkv_cfg, Some(8));
        assert!(mkv_audio.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(mkv_audio
            .windows(2)
            .any(|w| w == ["-fps_mode", "passthrough"]));
        assert!(!mkv_audio.iter().any(|a| a == "-movflags"));
        assert!(mkv_audio
            .windows(4)
            .any(|w| w == ["-c:a", "aac", "-b:a", "192k"]));
        assert_eq!(mkv_audio.last().map(String::as_str), Some("/tmp/vaapi.mkv"));
    }

    #[test]
    fn crop_bgra_frame_clamps_to_even_dimensions_and_reuses_buffer() {
        let src_w = 10u32;
        let src_h = 8u32;
        let stride = (src_w as usize) * 4 + 8; // padded row stride = 48
        let mut src = vec![0u8; stride * (src_h as usize)];
        for y in 0..src_h {
            for x in 0..src_w {
                let off = (y as usize) * stride + (x as usize) * 4;
                src[off] = x as u8;
                src[off + 1] = y as u8;
                src[off + 2] = 0xAA;
                src[off + 3] = 0xFF;
            }
        }

        let mut dst = Vec::with_capacity(256);
        let initial_cap = dst.capacity();
        let initial_ptr = dst.as_ptr();

        // x=5, y=3 leaves max 5x5 -> clamped & rounded down to even 4x4.
        let (out_w, out_h) = crop_bgra_frame(
            &src,
            stride,
            src_w,
            src_h,
            CropRect { x: 5, y: 3, width: 7, height: 9 },
            &mut dst,
        );
        assert_eq!((out_w, out_h), (4, 4));
        assert_eq!(dst.len(), 4 * 4 * 4);
        assert_eq!(dst.capacity(), initial_cap);
        assert_eq!(dst.as_ptr(), initial_ptr);

        // Verify exact BGRA byte order (no swizzle) at top-left and bottom-right cropped pixels.
        assert_eq!(&dst[0..4], &[5, 3, 0xAA, 0xFF]);
        assert_eq!(&dst[60..64], &[8, 6, 0xAA, 0xFF]);

        // Second call reuses the same allocation.
        let (out_w2, out_h2) = crop_bgra_frame(
            &src,
            stride,
            src_w,
            src_h,
            CropRect { x: 0, y: 0, width: 5, height: 5 },
            &mut dst,
        );
        assert_eq!((out_w2, out_h2), (4, 4));
        assert_eq!(dst.capacity(), initial_cap);
        assert_eq!(dst.as_ptr(), initial_ptr);

        assert_eq!(
            resolve_even_crop(1921, 1081, None),
            Ok(CropRect { x: 0, y: 0, width: 1920, height: 1080 })
        );
        assert_eq!(resolve_even_crop(1, 100, None), Err("recording area too small".to_string()));
        assert_eq!(
            resolve_even_crop(100, 100, Some(CropRect { x: 99, y: 0, width: 10, height: 10 })),
            Err("recording area too small".to_string())
        );
    }

    fn send_evt(server: &mut WaylandSocket, msg: EncodedMessage) {
        server.send(msg);
        server.flush().unwrap();
    }

    fn evt_global(registry_id: u32, name: u32, iface: &str, version: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(name).str(iface).u32(version);
        b.finish(registry_id, wl_registry::evt::GLOBAL)
    }

    fn evt_callback_done(cb_id: u32) -> EncodedMessage {
        let mut b = MsgBuilder::new();
        b.u32(0);
        b.finish(cb_id, wl_callback::evt::DONE)
    }

    fn connect_mock_capture_client() -> (WaylandClient, WaylandSocket, u32) {
        static NEXT_SOCK_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sock_seq = NEXT_SOCK_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let sock_path = std::env::temp_dir()
            .join(format!("tema-recorder-pipeline-test-{}-{sock_seq}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server_thread = std::thread::spawn(move || {
            let (server_stream, _) = listener.accept().unwrap();
            let mut server = WaylandSocket::from_stream(server_stream);

            let mut registry_id = None;
            let mut sync1_id = None;
            while registry_id.is_none() || sync1_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::GET_REGISTRY {
                        registry_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync1_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let registry_id = registry_id.unwrap();
            let sync1_id = sync1_id.unwrap();

            send_evt(&mut server, evt_global(registry_id, 1, "wl_compositor", 4));
            send_evt(&mut server, evt_global(registry_id, 2, "wl_shm", 1));
            send_evt(&mut server, evt_global(registry_id, 3, "wl_output", 4));
            send_evt(
                &mut server,
                evt_global(registry_id, 4, "ext_output_image_capture_source_manager_v1", 1),
            );
            send_evt(
                &mut server,
                evt_global(registry_id, 5, "ext_image_copy_capture_manager_v1", 1),
            );
            send_evt(&mut server, evt_callback_done(sync1_id));

            let mut output_id = None;
            let mut sync2_id = None;
            while sync2_id.is_none() || output_id.is_none() {
                for m in server.read_messages().unwrap() {
                    if m.object_id == registry_id && m.opcode == wl_registry::req::BIND {
                        let mut r = MsgReader::new(&m.payload);
                        let _name = r.u32().unwrap();
                        let iface = r.str().unwrap();
                        let _ver = r.u32().unwrap();
                        let new_id = r.u32().unwrap();
                        if iface == wl_output::INTERFACE {
                            output_id = Some(new_id);
                        }
                    } else if m.object_id == WL_DISPLAY_ID && m.opcode == wl_display::req::SYNC {
                        sync2_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                    }
                }
            }
            let output_id = output_id.unwrap();
            let sync2_id = sync2_id.unwrap();

            send_evt(&mut server, MsgBuilder::new().finish(output_id, wl_output::evt::DONE));
            send_evt(&mut server, evt_callback_done(sync2_id));
            (server, output_id)
        });

        let prev_wayland_display = std::env::var_os("WAYLAND_DISPLAY");
        std::env::set_var("WAYLAND_DISPLAY", &sock_path);
        let client_res = WaylandClient::connect();
        match prev_wayland_display {
            Some(val) => std::env::set_var("WAYLAND_DISPLAY", val),
            None => std::env::remove_var("WAYLAND_DISPLAY"),
        }
        let _ = std::fs::remove_file(&sock_path);
        let client = client_res.unwrap();
        let (server, output_id) = server_thread.join().unwrap();
        (client, server, output_id)
    }

    fn read_next_capture_frame_id(server: &mut WaylandSocket, session_id: u32) -> u32 {
        loop {
            for m in server.read_messages().unwrap() {
                if m.object_id == session_id
                    && m.opcode == ext_image_copy_capture_session_v1::req::CREATE_FRAME
                {
                    return MsgReader::new(&m.payload).u32().unwrap();
                }
            }
        }
    }

    fn send_frame_ready(server: &mut WaylandSocket, frame_id: u32, pts_ns: Option<u64>) {
        if let Some(ns) = pts_ns {
            let secs = ns / 1_000_000_000;
            let nsec = (ns % 1_000_000_000) as u32;
            let mut b = MsgBuilder::new();
            b.u32((secs >> 32) as u32).u32(secs as u32).u32(nsec);
            send_evt(
                server,
                b.finish(frame_id, ext_image_copy_capture_frame_v1::evt::PRESENTATION_TIME),
            );
        }
        send_evt(
            server,
            MsgBuilder::new().finish(frame_id, ext_image_copy_capture_frame_v1::evt::READY),
        );
    }

    fn extract_mkv_simple_block_pts(bytes: &[u8]) -> Vec<u64> {
        let cluster_marker =
            [0x1F, 0x43, 0xB6, 0x75, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        let pos = bytes
            .windows(cluster_marker.len())
            .position(|w| w == cluster_marker)
            .expect("MKV cluster present");
        let mut cursor = &bytes[pos + cluster_marker.len()..];

        // Read Cluster Timestamp (0xE7)
        assert_eq!(cursor[0], 0xE7);
        let ts_len = (cursor[1] & 0x7F) as usize;
        let mut cluster_ts = 0u64;
        for &b in &cursor[2..2 + ts_len] {
            cluster_ts = (cluster_ts << 8) | u64::from(b);
        }
        cursor = &cursor[2 + ts_len..];

        let mut pts_list = Vec::new();
        while !cursor.is_empty() {
            assert_eq!(cursor[0], 0xA3);
            let first = cursor[1];
            let sz_width = first.leading_zeros() as usize + 1;
            let mask = (1u8 << (8 - sz_width)) - 1;
            let mut sz = u64::from(first & mask);
            for &b in &cursor[2..1 + sz_width] {
                sz = (sz << 8) | u64::from(b);
            }
            let payload_start = 1 + sz_width;
            let payload = &cursor[payload_start..payload_start + sz as usize];
            let rel_pts = i16::from_be_bytes([payload[1], payload[2]]) as i64;
            pts_list.push((cluster_ts as i64 + rel_pts) as u64);
            cursor = &cursor[payload_start + sz as usize..];
        }
        pts_list
    }

    #[test]
    fn recorder_session_normalizes_pts_and_respects_fps_cap() {
        let (mut client, mut server, output_id) = connect_mock_capture_client();
        let config = test_config(RecordingContainer::Mp4, "/tmp/test-rec.mp4");

        let mut session =
            RecorderSession::start(&mut client, CaptureSourceTarget::Output { output_id }, config)
                .unwrap();
        let sink = SharedMkvSink::default();
        session.set_test_sink(sink.clone());

        let t0 = match *session.state() {
            RecordingState::Recording { started_at, .. } => started_at,
            ref other => panic!("unexpected initial state: {other:?}"),
        };

        client.flush().unwrap();
        let mut session_id = None;
        while session_id.is_none() {
            for m in server.read_messages().unwrap() {
                if m.opcode == ext_image_copy_capture_manager_v1::req::CREATE_SESSION {
                    session_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                }
            }
        }
        let session_id = session_id.unwrap();

        // Unrelated event must return false.
        assert!(!session.handle_event(
            &mut client,
            &ShellEvent::CaptureSessionStopped { session_id: session_id + 99 },
            t0,
        ));

        // Send CaptureConstraints (8x6, XRGB8888) -> triggers Configured & frame1 request.
        let mut b = MsgBuilder::new();
        b.u32(8).u32(6);
        send_evt(
            &mut server,
            b.finish(session_id, ext_image_copy_capture_session_v1::evt::BUFFER_SIZE),
        );
        let mut b = MsgBuilder::new();
        b.u32(wl_shm::FORMAT_XRGB8888);
        send_evt(
            &mut server,
            b.finish(session_id, ext_image_copy_capture_session_v1::evt::SHM_FORMAT),
        );
        send_evt(
            &mut server,
            MsgBuilder::new().finish(session_id, ext_image_copy_capture_session_v1::evt::DONE),
        );

        for ev in client.dispatch_pending().unwrap() {
            assert!(session.handle_event(&mut client, &ev, t0));
        }
        client.flush().unwrap();

        // Frame 1: origin pts = 1_000_000_000 ns -> normalized 0 ms.
        let frame1_id = read_next_capture_frame_id(&mut server, session_id);
        send_frame_ready(&mut server, frame1_id, Some(1_000_000_000));
        for ev in client.dispatch_pending().unwrap() {
            assert!(session.handle_event(&mut client, &ev, t0));
        }
        client.flush().unwrap();

        // Frame 2: +5 ms (< 16.67 ms interval for 60 fps) -> dropped, still requests next frame.
        let frame2_id = read_next_capture_frame_id(&mut server, session_id);
        send_frame_ready(&mut server, frame2_id, Some(1_005_000_000));
        for ev in client.dispatch_pending().unwrap() {
            assert!(session.handle_event(&mut client, &ev, t0 + Duration::from_millis(5)));
        }
        client.flush().unwrap();

        // Frame 3: +33 ms -> accepted, normalized 33 ms.
        let frame3_id = read_next_capture_frame_id(&mut server, session_id);
        send_frame_ready(&mut server, frame3_id, Some(1_033_000_000));
        for ev in client.dispatch_pending().unwrap() {
            assert!(session.handle_event(&mut client, &ev, t0 + Duration::from_millis(33)));
        }
        client.flush().unwrap();

        // Frame 4: presentation_time_ns == None -> falls back to `now - started_at` (100 ms).
        let frame4_id = read_next_capture_frame_id(&mut server, session_id);
        send_frame_ready(&mut server, frame4_id, None);
        for ev in client.dispatch_pending().unwrap() {
            assert!(session.handle_event(&mut client, &ev, t0 + Duration::from_millis(100)));
        }

        assert_eq!(
            session.elapsed(t0 + Duration::from_millis(100)),
            Some(Duration::from_millis(100))
        );
        assert!(matches!(session.state(), RecordingState::Recording { frames_encoded: 3, .. }));

        let output_path = session.stop(&mut client).unwrap();
        assert_eq!(output_path, PathBuf::from("/tmp/test-rec.mp4"));

        let pts = extract_mkv_simple_block_pts(&sink.bytes());
        assert_eq!(pts, vec![0, 33, 100]);
    }

    #[test]
    fn capture_engine_fallback_to_shm_requires_constraints_then_reconfigures_shm() {
        let (mut client, mut server, output_id) = connect_mock_capture_client();
        let mut engine = CaptureEngine::start(
            &mut client,
            CaptureSourceTarget::Output { output_id },
            CaptureMode::PreferDmabuf,
            true,
            DEFAULT_RING_SLOTS,
            Some(vec![0x0100_0000_0000_0001u64]),
        )
        .unwrap();

        // Missing last_constraints returns Err.
        assert!(engine.fallback_to_shm(&mut client).is_err());

        client.flush().unwrap();
        let mut session_id = None;
        while session_id.is_none() {
            for m in server.read_messages().unwrap() {
                if m.opcode == ext_image_copy_capture_manager_v1::req::CREATE_SESSION {
                    session_id = Some(MsgReader::new(&m.payload).u32().unwrap());
                }
            }
        }
        let session_id = session_id.unwrap();

        let mut b = MsgBuilder::new();
        b.u32(8).u32(6);
        send_evt(
            &mut server,
            b.finish(session_id, ext_image_copy_capture_session_v1::evt::BUFFER_SIZE),
        );
        let mut b = MsgBuilder::new();
        b.u32(wl_shm::FORMAT_XRGB8888);
        send_evt(
            &mut server,
            b.finish(session_id, ext_image_copy_capture_session_v1::evt::SHM_FORMAT),
        );
        send_evt(
            &mut server,
            MsgBuilder::new().finish(session_id, ext_image_copy_capture_session_v1::evt::DONE),
        );

        let mut configured = false;
        for ev in client.dispatch_pending().unwrap() {
            if let Some(CaptureEngineEvent::Configured { width, height, dmabuf }) =
                engine.handle_event(&mut client, &ev)
            {
                assert_eq!((width, height, dmabuf), (8, 6, false));
                configured = true;
            }
        }
        assert!(configured);
        client.flush().unwrap();
        let first_frame_id = read_next_capture_frame_id(&mut server, session_id);

        // Fallback destroys the in-flight frame, forces SHM, reconfigures, and requests a new frame.
        engine.fallback_to_shm(&mut client).unwrap();
        assert!(!engine.ring().is_dmabuf());
        assert_eq!(engine.ring().width(), 8);
        assert_eq!(engine.ring().height(), 6);
        client.flush().unwrap();
        let second_frame_id = read_next_capture_frame_id(&mut server, session_id);
        assert_ne!(first_frame_id, second_frame_id);

        engine.stop(&mut client);
    }
}
