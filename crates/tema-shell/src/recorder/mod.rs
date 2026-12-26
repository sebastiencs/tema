pub mod audio;
pub mod capture;
pub mod mux;

pub use {
    audio::{
        mix_f32_stereo, AudioCaptureMode, PipeWireAudioCapture, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE,
    },
    capture::{
        negotiate_dmabuf_format, select_shm_format, CaptureEngine, CaptureEngineEvent, CaptureMode,
        CaptureRing, CaptureSlotBuffer, CaptureSourceTarget, CapturedFrame, DEFAULT_RING_SLOTS,
    },
    mux::{MkvVideoCodec, MkvWriter},
};
