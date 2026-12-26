pub mod audio;
pub mod capture;
pub mod h264_bitstream;
pub mod mux;
pub mod paths;
pub mod pipeline;
pub mod vaapi_ffi;
pub mod vaapi_h264;
pub mod vaapi_vpp;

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
        build_ffmpeg_args, build_ffmpeg_copy_args, crop_bgra_frame, probe_nvenc_available,
        resolve_even_crop, FfmpegFallbackEncoder, RecorderSession, RecordingConfig,
        RecordingContainer, RecordingState, VaapiPipelineEncoder,
    },
    vaapi_h264::{VaapiH264Config, VaapiH264Encoder},
    vaapi_vpp::{
        build_drm_prime_descriptor, build_vpp_source_rect, VaapiCapabilities, VaapiContext,
        VaapiSurface, VaapiVpp,
    },
};
