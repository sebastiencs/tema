use std::{
    any::Any,
    cell::{Cell, RefCell},
    fs,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    rc::Rc,
};

use drm::buffer::DrmFourcc;

use crate::{
    dmabuf::{DmaBuf, DmaBufId, DmaBufPlane},
    drm::{Modifier, ARGB8888},
    region::{DamageRegion, RectI},
    render::{
        BoundedLruCache, FrameElement, FramePhase, GraphicsApi, OffscreenTarget, OutputFrameRecipe,
        RenderCompletion, RenderFrame, RenderSyncMode, RenderTarget, Renderer,
        RendererCapabilities, RendererError, ShmImage, ShmTextureKey, ShmUploadDamage, Texture,
        TextureElement, TextureMask, TextureSource, MAX_SHM_CACHE_ENTRIES,
    },
    sync::AcquireSync,
    transform::{Mat3, OutputPresentationTransform},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Call {
    MakeCurrent,
    ImportDmabuf,
    ImportShm,
    ImportOutputTarget,
    WaitAcquire,
    CreateOffscreen,
    Render,
    Readback,
}

#[derive(Debug)]
struct MockTexture;

impl Texture for MockTexture {}

#[derive(Debug)]
struct MockTarget {
    width: i32,
    height: i32,
    live: Rc<Cell<usize>>,
}

impl Drop for MockTarget {
    fn drop(&mut self) {
        self.live.set(self.live.get().saturating_sub(1));
    }
}

impl RenderTarget for MockTarget {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn width(&self) -> i32 {
        self.width
    }

    fn height(&self) -> i32 {
        self.height
    }
}

impl OffscreenTarget for MockTarget {}

#[derive(Debug)]
pub(crate) struct MockRenderer {
    calls: RefCell<Vec<Call>>,
    capabilities: RendererCapabilities,
    live_targets: Rc<Cell<usize>>,
    output_imports: Cell<usize>,
    fail_output_import_at: Option<usize>,
    fail_dmabuf_import: bool,
    target_size_override: Option<(i32, i32)>,
    explicit_fences: bool,
    fail_render: bool,
    rendered_elements: RefCell<Vec<usize>>,
    shm_cache: BoundedLruCache<ShmTextureKey, (u64, Rc<dyn Texture>)>,
    dmabuf_invalidations: Vec<DmaBufId>,
    shm_invalidations: Vec<ShmTextureKey>,
    shm_upload_log: Vec<(ShmTextureKey, u64, usize)>,
}

impl Default for MockRenderer {
    fn default() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            capabilities: RendererCapabilities {
                sample_formats: Vec::new(),
                render_formats: Vec::new(),
                explicit_sync: false,
            },
            live_targets: Rc::new(Cell::new(0)),
            output_imports: Cell::new(0),
            fail_output_import_at: None,
            fail_dmabuf_import: false,
            target_size_override: None,
            explicit_fences: false,
            fail_render: false,
            rendered_elements: RefCell::new(Vec::new()),
            shm_cache: BoundedLruCache::new(MAX_SHM_CACHE_ENTRIES),
            dmabuf_invalidations: Vec::new(),
            shm_invalidations: Vec::new(),
            shm_upload_log: Vec::new(),
        }
    }
}

impl MockRenderer {
    fn calls(&self) -> Vec<Call> {
        self.calls.borrow().clone()
    }

    fn record(&self, call: Call) {
        self.calls.borrow_mut().push(call);
    }

    pub(crate) fn fail_output_import_at(&mut self, index: usize) {
        self.fail_output_import_at = Some(index);
    }

    pub(crate) fn fail_dmabuf_import(&mut self) {
        self.fail_dmabuf_import = true;
    }

    pub(crate) fn override_target_size(&mut self, width: i32, height: i32) {
        self.target_size_override = Some((width, height));
    }

    pub(crate) fn output_import_count(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|call| **call == Call::ImportOutputTarget)
            .count()
    }

    pub(crate) fn shm_import_count(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|call| **call == Call::ImportShm)
            .count()
    }

    pub(crate) fn live_targets(&self) -> usize {
        self.live_targets.get()
    }

    pub(crate) fn return_explicit_fences(&mut self) {
        self.explicit_fences = true;
    }

    pub(crate) fn fail_render(&mut self) {
        self.fail_render = true;
    }

    /// Element count of each recipe passed to `render`, in call order.
    pub(crate) fn rendered_element_counts(&self) -> Vec<usize> {
        self.rendered_elements.borrow().clone()
    }

    pub(crate) fn wait_acquire_count(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|call| **call == Call::WaitAcquire)
            .count()
    }

    pub(crate) fn made_current(&self) -> bool {
        self.calls.borrow().contains(&Call::MakeCurrent)
    }

    pub(crate) fn shm_upload_log(&self) -> &[(ShmTextureKey, u64, usize)] {
        &self.shm_upload_log
    }

    pub(crate) fn shm_invalidations(&self) -> &[ShmTextureKey] {
        &self.shm_invalidations
    }

    pub(crate) fn dmabuf_invalidations(&self) -> &[DmaBufId] {
        &self.dmabuf_invalidations
    }
}

impl Renderer for MockRenderer {
    fn api(&self) -> GraphicsApi {
        GraphicsApi::OpenGl
    }

    fn capabilities(&self) -> &RendererCapabilities {
        &self.capabilities
    }

    fn import_dmabuf(&mut self, _dmabuf: &DmaBuf) -> Result<Rc<dyn Texture>, RendererError> {
        self.record(Call::ImportDmabuf);
        Ok(Rc::new(MockTexture))
    }

    fn test_import_dmabuf(&mut self, dmabuf: &DmaBuf) -> Result<(), RendererError> {
        self.make_current();
        if self.fail_dmabuf_import {
            return Err(RendererError::ImportFailed);
        }
        self.import_dmabuf(dmabuf).map(drop)
    }

    fn import_shm(&mut self, _image: ShmImage<'_>) -> Result<Rc<dyn Texture>, RendererError> {
        self.record(Call::ImportShm);
        Ok(Rc::new(MockTexture))
    }

    fn cached_shm_revision(&self, key: ShmTextureKey) -> Option<u64> {
        self.shm_cache.peek(&key).map(|(rev, _)| *rev)
    }

    fn import_shm_cached(
        &mut self,
        key: ShmTextureKey,
        revision: u64,
        image: ShmImage<'_>,
        damage: ShmUploadDamage<'_>,
    ) -> Result<Rc<dyn Texture>, RendererError> {
        let damage_count = match damage {
            ShmUploadDamage::None => 0,
            ShmUploadDamage::Partial(rects) => rects.len(),
            ShmUploadDamage::Full => usize::MAX,
        };
        self.shm_upload_log.push((key, revision, damage_count));
        match damage {
            ShmUploadDamage::None | ShmUploadDamage::Partial(_) => {
                if let Some((cached_rev, tex)) = self.shm_cache.get_mut(&key) {
                    *cached_rev = revision;
                    return Ok(Rc::clone(tex));
                }
                let tex = self.import_shm(image)?;
                self.shm_cache.insert(key, (revision, Rc::clone(&tex)));
                Ok(tex)
            }
            ShmUploadDamage::Full => {
                let tex = self.import_shm(image)?;
                self.shm_cache.insert(key, (revision, Rc::clone(&tex)));
                Ok(tex)
            }
        }
    }

    fn invalidate_shm(&mut self, key: ShmTextureKey) {
        self.shm_invalidations.push(key);
        self.shm_cache.remove(&key);
    }

    fn invalidate_dmabuf(&mut self, id: DmaBufId) {
        self.dmabuf_invalidations.push(id);
    }

    fn upload_rgba(
        &mut self,
        _pixels: &[u8],
        _width: i32,
        _height: i32,
    ) -> Result<Rc<dyn Texture>, RendererError> {
        Ok(Rc::new(MockTexture))
    }

    fn import_output_target(
        &mut self,
        source: &DmaBuf,
    ) -> Result<Box<dyn RenderTarget>, RendererError> {
        self.record(Call::ImportOutputTarget);
        let index = self.output_imports.get();
        self.output_imports.set(index + 1);
        if self.fail_output_import_at == Some(index) {
            return Err(RendererError::TargetFailed);
        }
        self.live_targets.set(self.live_targets.get() + 1);
        let (width, height) = self
            .target_size_override
            .unwrap_or((source.width, source.height));
        Ok(Box::new(MockTarget { width, height, live: Rc::clone(&self.live_targets) }))
    }

    fn create_offscreen_target(
        &mut self,
        width: i32,
        height: i32,
    ) -> Result<Box<dyn OffscreenTarget>, RendererError> {
        self.record(Call::CreateOffscreen);
        self.live_targets.set(self.live_targets.get() + 1);
        Ok(Box::new(MockTarget { width, height, live: Rc::clone(&self.live_targets) }))
    }

    fn render(
        &mut self,
        _target: &mut dyn RenderTarget,
        frame: RenderFrame<'_>,
    ) -> Result<RenderCompletion, RendererError> {
        self.record(Call::Render);
        self.rendered_elements
            .borrow_mut()
            .push(frame.recipe.elements.len());
        if self.fail_render {
            return Err(RendererError::RenderFailed);
        }
        if self.explicit_fences {
            let fence = OwnedFd::from(std::fs::File::open("/dev/null").expect("dev null"));
            return Ok(RenderCompletion::explicit(fence));
        }
        Ok(RenderCompletion::blocking_fallback())
    }

    fn readback(
        &mut self,
        _target: &dyn RenderTarget,
        _rect: RectI,
        _stride: usize,
        dst: &mut [u8],
    ) -> Result<(), RendererError> {
        self.record(Call::Readback);
        dst.fill(0);
        Ok(())
    }

    fn capture_transparent(
        &mut self,
        _elements: &[FrameElement],
        _width: i32,
        _height: i32,
        _blur_reference: (i32, i32),
        _presentation_transform: OutputPresentationTransform,
    ) -> Result<Rc<dyn Texture>, RendererError> {
        Ok(Rc::new(MockTexture))
    }

    fn wait_acquire(&mut self, _acquire: &AcquireSync) -> Result<(), RendererError> {
        self.record(Call::WaitAcquire);
        Ok(())
    }

    fn make_current(&self) {
        self.record(Call::MakeCurrent);
    }

    fn wait_fence(&mut self, _fence: OwnedFd) -> Result<(), RendererError> {
        Ok(())
    }
}

/// One fake DRM device for linux-dmabuf create tests. `render_dev` is the
/// advertised render node; `primary_dev` is the primary node.
#[derive(Debug)]
pub(crate) struct MockDmabufImporter {
    pub render_dev: Option<libc::dev_t>,
    pub primary_dev: Option<libc::dev_t>,
    pub renderer: MockRenderer,
}

fn sample_dmabuf() -> DmaBuf {
    let fd = OwnedFd::from(std::fs::File::open("/dev/null").expect("dev null"));
    DmaBuf {
        id: DmaBufId::next(),
        width: 1,
        height: 1,
        format: ARGB8888,
        modifier: Modifier::LINEAR,
        planes: Box::new([DmaBufPlane { offset: 0, stride: 4, fd }]),
        sampling_device: None,
    }
}

fn sample_shm() -> ShmImage<'static> {
    ShmImage {
        bytes: &[0, 0, 255, 255],
        width: 1,
        height: 1,
        stride: 4,
        fourcc: DrmFourcc::Argb8888,
    }
}

fn composite_imported_frame(renderer: &mut dyn Renderer) {
    renderer.make_current();
    let _client = renderer
        .import_dmabuf(&sample_dmabuf())
        .expect("dmabuf import");
    let texture = renderer.import_shm(sample_shm()).expect("shm import");
    renderer.wait_acquire(&AcquireSync::None).expect("acquire");
    let mut target = renderer.create_offscreen_target(1, 1).expect("offscreen");
    let rect = RectI::new(0, 0, 1, 1).expect("rect");
    let recipe = OutputFrameRecipe {
        elements: vec![FrameElement::Texture {
            phase: FramePhase::Content,
            element: TextureElement {
                source: TextureSource::Texture,
                texture,
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                tex_transform: Mat3::identity(),
                damage: DamageRegion::from_rect(rect),
                blend: false,
                alpha: u8::MAX,
                alpha_multiplier: u32::MAX,
                color: None,
                alpha_mode: 0,
                yuv: None,
                mask: TextureMask::None,
                explicit_sync: false,
            },
        }],
    };
    let damage = DamageRegion::from_rect(rect);
    renderer
        .render(
            &mut *target,
            RenderFrame {
                recipe: &recipe,
                damage: &damage,
                preserve_contents: false,
                presentation_transform: OutputPresentationTransform::FlipY,
                sync_mode: RenderSyncMode::BlockingFinishFallback,
                blur_reference: None,
                clear_color: None,
                linear_blend: None,
            },
        )
        .expect("render");
    let mut bytes = [0u8; 4];
    renderer
        .readback(&*target, rect, 4, &mut bytes)
        .expect("readback");
}

#[test]
fn compositing_waits_before_render_and_readback() {
    let mut renderer = MockRenderer::default();
    composite_imported_frame(&mut renderer);
    assert_eq!(
        renderer.calls(),
        vec![
            Call::MakeCurrent,
            Call::ImportDmabuf,
            Call::ImportShm,
            Call::WaitAcquire,
            Call::CreateOffscreen,
            Call::Render,
            Call::Readback,
        ]
    );
}

#[test]
fn direct_scanout_imports_without_waiting_or_rendering() {
    let mut renderer = MockRenderer::default();
    let _texture = renderer
        .import_dmabuf(&sample_dmabuf())
        .expect("dmabuf import");
    assert_eq!(renderer.calls(), vec![Call::ImportDmabuf]);
}

#[test]
fn gles_types_stay_inside_the_gles_module() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_sources(&root, &mut files);
    let banned = [
        concat!("khronos_types::", "gl"),
        concat!("Egl", "Context"),
        concat!("Egl", "Frame", "Buffer"),
        concat!("Gl", "Texture"),
        concat!("Offscreen", "Color", "Target"),
    ];
    let mut leaks = Vec::new();
    for path in files {
        let text = fs::read_to_string(&path).expect("read source");
        for (index, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            if banned.iter().any(|name| code.contains(name)) {
                leaks.push(format!("{}:{}: {line}", path.display(), index + 1));
            }
        }
    }
    assert!(leaks.is_empty(), "GL types leaked outside src/render/gles:\n{}", leaks.join("\n"));
}

fn collect_sources(dir: &Path, files: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).expect("read src");
    for entry in entries {
        let path = entry.expect("src entry").path();
        if path.is_dir() {
            if path.ends_with("gles")
                && path
                    .parent()
                    .is_some_and(|parent| parent.ends_with("render"))
            {
                continue;
            }
            collect_sources(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}
