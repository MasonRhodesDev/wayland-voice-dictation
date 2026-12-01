use std::fmt;
use std::path::PathBuf;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as imp;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as imp;

#[cfg(any(target_os = "macos", test))]
mod applescript;
#[cfg(any(target_os = "macos", test))]
mod lsappinfo;
#[cfg(any(target_os = "macos", test))]
mod unix_socket;
#[cfg(any(target_os = "macos", test))]
mod utf16;

#[cfg(feature = "correction")]
mod correction;
mod idle;
#[cfg(not(feature = "correction"))]
mod no_correction;
#[cfg(not(feature = "tray"))]
mod no_tray;
#[cfg(all(feature = "correction", any(target_os = "macos", test)))]
mod text_edits;
#[cfg(feature = "tray")]
mod tray_menu;

#[cfg(feature = "correction")]
pub(crate) use correction::wezterm_cli;
#[cfg(feature = "correction")]
pub use correction::CorrectionLearning;
pub use idle::{inhibit_idle, IdleInhibitor};
#[cfg(feature = "correction")]
pub(crate) use imp::correction::WEZTERM_APP_ID;
pub use imp::{
    audio_hotplug_dir, check_runtime_dependencies, copy_to_clipboard, daemon_exe, daemon_running,
    missing_permissions, notify_ready, notify_watchdog, pause_media_if_playing,
    request_permissions, resume_media, run_daemon, run_ime_probe, send_request, serve_control,
    spawn_overlay, spawn_tray, type_text_with_progress, wezterm_install, ControlServer,
    FocusTarget, PausedMedia, SERVICE_RESTART_HINT, SERVICE_START_HINT, SERVICE_STATUS_HINT,
    TERMINAL_WORD_DELAY_MS,
};
#[cfg(not(feature = "correction"))]
pub use no_correction::CorrectionLearning;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Permission {
    pub name: &'static str,
    pub remedy: String,
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} permission is missing: {}", self.name, self.remedy)
    }
}

#[derive(Debug)]
pub struct WeztermInstall {
    pub program: PathBuf,
    pub socket_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct CorrectionSettings {
    pub enabled: bool,
    pub monitor_duration_secs: u64,
    pub auto_promote_threshold: u32,
    pub max_age_days: u32,
    pub accessibility_bridge: bool,
    pub wezterm_backend: bool,
}

#[derive(Debug, Clone)]
pub struct ImeProbeOptions {
    pub secs: u64,
    pub json: bool,
    pub commit_text: Option<String>,
    pub commit_class: Option<String>,
}
