//! The desktop app: a frame over what to record, a toolbar, and an editor for trimming
//! and cropping. `geometry`, `state` and `worker` hold every rule and name no window type;
//! `app`, `overlay` and `editor` only draw `state::App` and turn input into events.

use std::path::PathBuf;

use crate::error::Result;

pub mod geometry;
pub mod state;
pub mod worker;

#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", not(target_env = "musl"))
))]
mod app;
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", not(target_env = "musl"))
))]
mod editor;
#[cfg(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", not(target_env = "musl"))
))]
mod overlay;

/// Opens the app and returns when it is closed.
#[cfg(any(windows, target_os = "macos"))]
pub fn run(out: PathBuf) -> Result<()> {
    app::run(out)
}

/// Opens the app and returns when it is closed. Without a screen it can record, the app
/// is refused before a window opens.
#[cfg(all(target_os = "linux", not(target_env = "musl")))]
pub fn run(out: PathBuf) -> Result<()> {
    crate::control::list_monitors()?;
    app::run(out)
}

/// Opens the app and returns when it is closed. There is no app on this system.
#[cfg(not(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", not(target_env = "musl"))
)))]
pub fn run(_out: PathBuf) -> Result<()> {
    Err(crate::error::Error::NoApp)
}
