mod context;
mod import;
mod loader;
mod offscreen;
mod pipeline;
mod readback;
mod renderer;
mod resources;
mod sync;

pub use {loader::init, renderer::GlesRenderer};

pub use crate::render::{RenderCompletion, TextureMask as RenderItemMask};

#[cfg(test)]
mod smoke;

pub type RenderItem = crate::render::TextureElement;

pub(super) fn drain_gl_errors() {
    // Bounded: on GL_CONTEXT_LOST `glGetError` may never return NO_ERROR.
    for _ in 0..16 {
        if unsafe { khronos_types::gl::GetError() }
            == khronos_types::gl::NO_ERROR as khronos_types::gl::Enum
        {
            break;
        }
    }
}
