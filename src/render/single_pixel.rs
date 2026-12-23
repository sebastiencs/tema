//! One 1x1 texture per single-pixel color, per renderer.

use std::rc::Rc;

use crate::{
    kms::DrmFourcc,
    render::{Renderer, RendererError, ShmImage, Texture},
};

/// Distinct colors kept per renderer. A client cycling colors cannot grow it.
pub(crate) const SINGLE_PIXEL_TEXTURE_CAPACITY: usize = 64;

/// Textures for `wp_single_pixel_buffer_manager_v1` colors, most recently
/// used first. Owned next to the renderer that created them and dropped
/// before it.
#[derive(Debug, Default)]
pub(crate) struct SinglePixelTextures {
    entries: Vec<([u8; 4], Rc<dyn Texture>)>,
}

impl SinglePixelTextures {
    /// The texture for `bgra` (`ARGB8888` bytes), uploaded on first use.
    pub(crate) fn get_or_upload(
        &mut self,
        renderer: &mut dyn Renderer,
        bgra: [u8; 4],
    ) -> Result<Rc<dyn Texture>, RendererError> {
        if let Some(index) = self.entries.iter().position(|(key, _)| *key == bgra) {
            let entry = self.entries.remove(index);
            let texture = Rc::clone(&entry.1);
            self.entries.insert(0, entry);
            return Ok(texture);
        }
        let fourcc = if bgra[3] == u8::MAX { DrmFourcc::Xrgb8888 } else { DrmFourcc::Argb8888 };
        let texture = renderer.import_shm(ShmImage {
            bytes: &bgra,
            width: 1,
            height: 1,
            stride: 4,
            fourcc,
        })?;
        if self.entries.len() >= SINGLE_PIXEL_TEXTURE_CAPACITY {
            // Dropping a GLES texture deletes a GPU object.
            renderer.make_current();
            self.entries.truncate(SINGLE_PIXEL_TEXTURE_CAPACITY - 1);
        }
        self.entries.insert(0, (bgra, Rc::clone(&texture)));
        Ok(texture)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{SinglePixelTextures, SINGLE_PIXEL_TEXTURE_CAPACITY},
        crate::render::mock::MockRenderer,
    };

    fn color(index: usize) -> [u8; 4] {
        [index as u8, 0, 0, 255]
    }

    #[test]
    fn the_same_color_is_uploaded_once() {
        let mut renderer = MockRenderer::default();
        let mut cache = SinglePixelTextures::default();
        cache.get_or_upload(&mut renderer, color(1)).unwrap();
        cache.get_or_upload(&mut renderer, color(1)).unwrap();
        assert_eq!(renderer.shm_import_count(), 1);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn distinct_colors_each_get_a_texture() {
        let mut renderer = MockRenderer::default();
        let mut cache = SinglePixelTextures::default();
        cache.get_or_upload(&mut renderer, color(1)).unwrap();
        cache.get_or_upload(&mut renderer, [0, 0, 0, 128]).unwrap();
        assert_eq!(renderer.shm_import_count(), 2);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn the_least_recently_used_color_is_evicted_at_capacity() {
        let mut renderer = MockRenderer::default();
        let mut cache = SinglePixelTextures::default();
        for index in 0..SINGLE_PIXEL_TEXTURE_CAPACITY {
            cache.get_or_upload(&mut renderer, color(index)).unwrap();
        }
        // Touch color 0 so color 1 becomes the oldest.
        cache.get_or_upload(&mut renderer, color(0)).unwrap();
        cache
            .get_or_upload(&mut renderer, color(SINGLE_PIXEL_TEXTURE_CAPACITY))
            .unwrap();
        assert_eq!(cache.len(), SINGLE_PIXEL_TEXTURE_CAPACITY);
        assert!(renderer.made_current());
        let imports = renderer.shm_import_count();
        cache.get_or_upload(&mut renderer, color(0)).unwrap();
        assert_eq!(renderer.shm_import_count(), imports, "color 0 stayed cached");
        cache.get_or_upload(&mut renderer, color(1)).unwrap();
        assert_eq!(renderer.shm_import_count(), imports + 1, "color 1 was evicted");
    }
}
