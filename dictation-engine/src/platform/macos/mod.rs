mod control;
#[cfg(feature = "correction")]
pub(super) mod correction;
mod focus;
mod keyboard;
mod media;
mod permissions;
#[cfg(feature = "tray")]
mod tray;
mod ui;
mod wezterm;

use anyhow::Result;
use std::path::Path;

use crate::command_mode::CapturedWindow;
use crate::platform::{ImeProbeOptions, WriteRequest};

#[cfg(not(feature = "tray"))]
pub use super::no_tray::spawn_tray;
pub use control::{daemon_exe, daemon_running, send_request, serve_control, ControlServer};
pub use focus::FocusTarget;
pub(crate) use keyboard::type_text_with_progress;
pub use media::{pause_media_if_playing, resume_media, PausedMedia};
pub use permissions::{missing_permissions, request_permissions};
#[cfg(feature = "tray")]
pub use tray::spawn_tray;
pub use ui::{run_daemon, spawn_overlay};
pub use wezterm::wezterm_install;

pub const TERMINAL_WORD_DELAY_MS: u64 = 50;
pub const SERVICE_STATUS_HINT: &str =
    "launchctl print gui/$(id -u)/com.voicedictation.daemon (log: ~/Library/Logs/voice-dictation.log)";
pub const SERVICE_START_HINT: &str = "launchctl kickstart gui/$(id -u)/com.voicedictation.daemon";
pub const SERVICE_RESTART_HINT: &str =
    "launchctl kickstart -k gui/$(id -u)/com.voicedictation.daemon";

pub fn notify_ready() -> Result<()> {
    Ok(())
}

pub async fn notify_user(_message: &str) -> Result<()> {
    anyhow::bail!("notifications are not supported on macOS yet")
}

pub fn notify_watchdog() -> Result<()> {
    Ok(())
}

pub fn copy_to_clipboard(_text: &str) -> Result<bool> {
    Ok(false)
}

pub(crate) async fn take_window_picture(_area: Option<&str>) -> Result<Vec<u8>> {
    anyhow::bail!("window pictures are not supported on macOS yet")
}

pub(crate) async fn read_picture(_picture: &[u8], _text: super::PictureText) -> Result<String> {
    anyhow::bail!("window pictures are not supported on macOS yet")
}

pub(crate) async fn write_text(
    req: &WriteRequest<'_>,
    on_progress: impl FnMut(usize, usize),
) -> Result<String> {
    if let Some(target) = req.target {
        target.refocus_or_warn().await;
    }
    type_text_with_progress(req.text, req.word_delay_ms, on_progress).await?;
    Ok("keyboard events".to_string())
}

pub fn text_writer_report() -> Vec<String> {
    Vec::new()
}

const COMMAND_MODE_UNSUPPORTED: &str = "command mode is not supported on macOS yet";

pub fn command_mode_problem() -> Option<String> {
    Some(COMMAND_MODE_UNSUPPORTED.into())
}

pub async fn read_primary_selection() -> Result<String> {
    anyhow::bail!(COMMAND_MODE_UNSUPPORTED)
}

pub fn audio_hotplug_dir() -> Option<&'static Path> {
    None
}

pub fn check_runtime_dependencies(_require_injector: bool, _require_display: bool) -> Result<()> {
    Ok(())
}

pub fn run_ime_probe(_opts: ImeProbeOptions) -> Result<()> {
    anyhow::bail!("ime-probe is only available on Wayland")
}
