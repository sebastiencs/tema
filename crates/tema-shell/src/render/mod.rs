pub mod colrv1;
pub mod egl;
pub(crate) mod fontconfig;
pub mod gbm;
pub mod scene;
pub mod text;

pub use {
    egl::{EglContext, EglError, EglRenderTarget},
    gbm::{DmabufSwapchain, GbmAllocator, GbmBo, GbmError, SwapchainError},
    scene::{
        cover_uv_rect, GlesOffscreenTarget, GlesRenderer, GlesTexture, GradientKind, RectF,
        RedactMode, RenderError, RoundedRectStyle,
    },
    text::{
        AtlasDirtyRect, GlyphAtlas, GlyphQuad, ShapedText, TextEngine, COMPACT_ATLAS_SIZE,
        INITIAL_ATLAS_SIZE, MAX_ATLAS_SIZE,
    },
};
