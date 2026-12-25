mod async_shm;
pub mod descriptors;
pub mod device;
pub mod effects;
pub mod ioctl;
pub mod memory;
pub mod pipeline;
pub mod pm4;
pub mod regs;
pub mod renderer;
pub mod resources;
pub mod shaders_basic;
pub mod shaders_color;
pub mod shaders_effects;
pub mod submit;
pub mod sync;
pub mod va;

#[cfg(test)]
mod compare_tests;

pub use renderer::AmdGpuRenderer;

#[cfg(test)]
pub(crate) fn open_test_navi31() -> Option<std::rc::Rc<device::AmdGpuDevice>> {
    let entries = std::fs::read_dir("/dev/dri").ok()?;
    let mut render_paths: Vec<std::path::PathBuf> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            if name.starts_with("renderD") {
                Some(entry.path())
            } else {
                None
            }
        })
        .collect();
    render_paths.sort();

    for path in render_paths {
        if let Ok(dev) = device::AmdGpuDevice::open_from_path(&path) {
            return Some(dev);
        }
    }
    None
}
