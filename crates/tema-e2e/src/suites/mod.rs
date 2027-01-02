pub mod blur;
pub mod color;
pub mod damage;
pub mod occlusion;
pub mod planes;
pub mod protocol;
pub mod stress;
pub mod timing;

use std::path::PathBuf;

use crate::{ipc::IpcClient, runner::TestCase, wayland::WaylandTestClient};

pub struct SuiteContext<'a> {
    pub ipc: &'a mut IpcClient,
    pub wl: &'a mut WaylandTestClient,
    pub target_output: String,
    pub config_path: Option<PathBuf>,
    pub artifacts_dir: PathBuf,
}

pub fn all_tests<'a>() -> Vec<TestCase<SuiteContext<'a>>> {
    let mut tests = Vec::new();
    tests.extend(damage::tests());
    tests.extend(occlusion::tests());
    tests.extend(blur::tests());
    tests.extend(color::tests());
    tests.extend(planes::tests());
    tests.extend(protocol::tests());
    tests.extend(timing::tests());
    tests.extend(stress::tests());
    tests
}
