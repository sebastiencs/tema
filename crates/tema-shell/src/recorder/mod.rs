pub mod audio;
pub mod capture;
pub mod mux;
pub mod paths;
pub mod pipeline;

pub use {
    audio::{
        mix_f32_stereo, AudioCaptureMode, PipeWireAudioCapture, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE,
    },
    capture::{
        negotiate_dmabuf_format, select_shm_format, CaptureEngine, CaptureEngineEvent, CaptureMode,
        CaptureRing, CaptureSlotBuffer, CaptureSourceTarget, CapturedFrame, DEFAULT_RING_SLOTS,
    },
    mux::{MkvVideoCodec, MkvWriter},
    paths::{build_unique_recording_path, parse_xdg_videos_dir, resolve_recording_dir},
    pipeline::{
        build_ffmpeg_args, crop_bgra_frame, probe_nvenc_available, resolve_even_crop,
        FfmpegFallbackEncoder, RecorderSession, RecordingConfig, RecordingContainer,
        RecordingState,
    },
};
