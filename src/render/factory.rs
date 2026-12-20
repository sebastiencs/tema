use crate::{
    config::RendererSelection,
    gbm::GbmDevice,
    render::{amdgpu::AmdGpuRenderer, gles::GlesRenderer, vulkan::VulkanRenderer, Renderer},
};

/// Build the renderer for one allocator.
///
/// `gbm` owns the independent render-node file description. OpenGL uses its GBM
/// platform display. Vulkan matches that same file description. The KMS primary
/// file description is not a renderer input.
///
/// `auto` tries OpenGL and then Vulkan. An explicit choice that cannot be
/// created fails this device.
pub fn create_renderer(
    selection: RendererSelection,
    gbm: &GbmDevice,
) -> Result<Box<dyn Renderer>, String> {
    match selection {
        RendererSelection::OpenGl => open_gl(selection, gbm),
        RendererSelection::Vulkan => vulkan(selection, gbm),
        RendererSelection::AmdGpu => amdgpu(selection, gbm),
        RendererSelection::Auto => match open_gl(selection, gbm) {
            Ok(renderer) => Ok(renderer),
            Err(opengl_error) => {
                log::info!("opengl renderer failed ({opengl_error}); trying vulkan");
                vulkan(selection, gbm)
                    .map_err(|vulkan_error| format!("{opengl_error}; {vulkan_error}"))
            }
        },
    }
}

fn open_gl(selection: RendererSelection, gbm: &GbmDevice) -> Result<Box<dyn Renderer>, String> {
    let renderer = GlesRenderer::from_gbm(gbm)?;
    log::info!("using opengl renderer for selection {selection} on {}", gbm.describe_node());
    Ok(Box::new(renderer))
}

fn vulkan(selection: RendererSelection, gbm: &GbmDevice) -> Result<Box<dyn Renderer>, String> {
    let renderer = VulkanRenderer::from_drm(gbm)?;
    log::info!("using vulkan renderer for selection {selection} on {}", gbm.describe_node());
    Ok(Box::new(renderer))
}

fn amdgpu(selection: RendererSelection, gbm: &GbmDevice) -> Result<Box<dyn Renderer>, String> {
    let renderer = AmdGpuRenderer::from_drm(gbm)?;
    log::info!("using amdgpu renderer for selection {selection} on {}", gbm.describe_node());
    Ok(Box::new(renderer))
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            drm::{node::open_matching_render_node, DrmFd},
            render::{amdgpu::open_test_navi31, GraphicsApi},
        },
    };

    #[test]
    fn create_renderer_amdgpu_selection_opens_gfx1100() {
        let Some(dev) = open_test_navi31() else {
            return;
        };
        let render_fd =
            open_matching_render_node(dev.raw_fd()).expect("open matching render node for GBM");
        let drm = DrmFd::from_owned(render_fd);
        let gbm = GbmDevice::new(&drm).expect("create GbmDevice");
        let renderer =
            create_renderer(RendererSelection::AmdGpu, &gbm).expect("create AmdGpuRenderer");
        assert_eq!(renderer.api(), GraphicsApi::AmdGpu);
    }
}
