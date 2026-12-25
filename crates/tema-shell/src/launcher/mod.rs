pub mod actions;
pub mod calc;
pub mod desktop;
pub mod frecency;
pub mod query;
pub mod state;

pub use {
    actions::{BuiltinAction, ShellActionKind},
    calc::CalcResult,
    desktop::{DesktopAction, DesktopEntry, DesktopWatcher},
    frecency::FrecencyStore,
    query::{
        run_query, run_query_for_mode, EffectiveMode, LauncherItem, LauncherItemKind,
        LauncherSection, QueryContext, QueryOutput,
    },
    state::{LauncherCommand, LauncherState},
};
