mod clipboard_owner;
mod ime;
mod paste;
mod shortcut;

use crate::command_mode::CapturedWindow;
use crate::platform::typing::refuse_in_unit_tests;
use crate::platform::WriteRequest;
use crate::window_detect::AppCategory;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tracing::{info, warn};

const IME_ACTIVATE_TIMEOUT: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WriterKind {
    Ime,
    Paste,
    Wtype,
}

impl WriterKind {
    fn as_str(self) -> &'static str {
        match self {
            WriterKind::Ime => "ime",
            WriterKind::Paste => "paste",
            WriterKind::Wtype => "wtype",
        }
    }
}

impl std::fmt::Display for WriterKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

const FULL_CHAIN: [WriterKind; 3] = [WriterKind::Ime, WriterKind::Paste, WriterKind::Wtype];

fn chain_for(preferred: &str) -> &'static [WriterKind] {
    match preferred.trim().to_lowercase().as_str() {
        "ime" | "auto" | "" => &FULL_CHAIN,
        "paste" => &FULL_CHAIN[1..],
        "wtype" => &FULL_CHAIN[2..],
        other => {
            warn!("Unknown text_writer '{}', using the full ime, paste, wtype chain", other);
            &FULL_CHAIN
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowKind {
    Terminal,
    Editor,
    Other,
    Unknown,
}

impl WindowKind {
    fn of(window_class: Option<&str>, category: AppCategory) -> Self {
        match (window_class, category) {
            (None, _) => WindowKind::Unknown,
            (Some(_), AppCategory::Terminal) => WindowKind::Terminal,
            (Some(_), AppCategory::Editor) => WindowKind::Editor,
            (Some(_), _) => WindowKind::Other,
        }
    }
}

fn chain_for_target(
    preferred: &str,
    window: WindowKind,
    ime_in_terminals: bool,
) -> Vec<WriterKind> {
    let chain = chain_for(preferred);
    match window {
        WindowKind::Terminal | WindowKind::Unknown if !ime_in_terminals => vec![WriterKind::Wtype],
        WindowKind::Unknown | WindowKind::Editor => {
            chain.iter().copied().filter(|&w| w != WriterKind::Paste).collect()
        }
        _ => chain.to_vec(),
    }
}

#[derive(Debug)]
enum WriteError {
    Unavailable(String),
    Failed(anyhow::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Fallthrough {
    writer: WriterKind,
    reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WriteReport {
    writer: WriterKind,
    fell_through: Vec<Fallthrough>,
}

impl WriteReport {
    fn describe(&self) -> String {
        if self.fell_through.is_empty() {
            self.writer.to_string()
        } else {
            let skipped: Vec<String> =
                self.fell_through.iter().map(|f| format!("{}: {}", f.writer, f.reason)).collect();
            format!("{} (fell through: {})", self.writer, skipped.join("; "))
        }
    }
}

trait Attempt {
    async fn attempt(&mut self, writer: WriterKind) -> Result<(), WriteError>;
}

async fn run_chain<A: Attempt>(
    chain: &[WriterKind],
    window: Option<&impl CapturedWindow>,
    attempt: &mut A,
) -> Result<WriteReport> {
    let mut fell_through = Vec::new();
    for &writer in chain {
        if let (false, Some(window)) = (fell_through.is_empty(), window) {
            anyhow::ensure!(
                window.bring_back().await,
                "another window became active before the text writer '{writer}' could run"
            );
        }
        match attempt.attempt(writer).await {
            Ok(()) => return Ok(WriteReport { writer, fell_through }),
            Err(WriteError::Unavailable(reason)) => {
                info!("Text writer '{}' unavailable: {}", writer, reason);
                fell_through.push(Fallthrough { writer, reason });
            }
            Err(WriteError::Failed(e)) => {
                return Err(e.context(format!("text writer '{}' failed", writer)));
            }
        }
    }
    let reasons: Vec<String> =
        fell_through.iter().map(|f| format!("{}: {}", f.writer, f.reason)).collect();
    anyhow::bail!("no text writer could write the text ({})", reasons.join("; "))
}

struct LiveWriters<'a, P: FnMut(usize, usize)> {
    req: &'a WriteRequest<'a>,
    on_progress: P,
    total_words: usize,
}

impl<P: FnMut(usize, usize)> Attempt for LiveWriters<'_, P> {
    async fn attempt(&mut self, writer: WriterKind) -> Result<(), WriteError> {
        match writer {
            WriterKind::Ime => {
                let text = self.req.text.to_string();
                tokio::task::spawn_blocking(move || ime::commit(&text, IME_ACTIVATE_TIMEOUT))
                    .await
                    .map_err(|e| WriteError::Failed(anyhow::anyhow!("IME task panicked: {e}")))??;
            }
            WriterKind::Paste => {
                let window = self
                    .req
                    .target
                    .ok_or_else(|| WriteError::Unavailable("the window is unknown".into()))?;
                let pending = paste::paste(
                    &mut paste::SystemClipboard,
                    window,
                    self.req.text,
                    self.req.category == AppCategory::Terminal,
                    !self.req.keep_in_clipboard,
                    self.req.paste_restore_delay,
                )
                .await?;
                if let Some(pending) = pending {
                    restore_in_background(pending);
                }
            }
            WriterKind::Wtype => {
                return super::keyboard::type_text_with_progress(
                    self.req.text,
                    self.req.word_delay_ms,
                    &mut self.on_progress,
                )
                .await
                .map_err(WriteError::Failed);
            }
        }
        (self.on_progress)(self.total_words, self.total_words);
        Ok(())
    }
}

static PENDING_RESTORE: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);

fn restore_in_background(pending: paste::PendingRestore) {
    let task = tokio::spawn(async move { pending.run(&mut paste::SystemClipboard).await });
    *PENDING_RESTORE.lock().unwrap_or_else(PoisonError::into_inner) = Some(task);
}

async fn finish_clipboard_restore() {
    let task = PENDING_RESTORE.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(task) = task {
        if let Err(e) = task.await {
            warn!("Clipboard restore task ended abnormally: {}", e);
        }
    }
}

pub(crate) async fn write_text(
    req: &WriteRequest<'_>,
    mut on_progress: impl FnMut(usize, usize),
) -> Result<String> {
    if req.text.is_empty() {
        return Ok("nothing (empty text)".to_string());
    }
    refuse_in_unit_tests()?;
    finish_clipboard_restore().await;
    if let Some(target) = req.target {
        target.refocus_or_warn().await;
    }
    let total_words = req.text.split_whitespace().count();
    on_progress(0, total_words);

    let window_class = req.target.map(|target| target.class());
    let chain = chain_for_target(
        req.preferred_writer,
        WindowKind::of(window_class, req.category),
        req.ime_in_terminals,
    );
    let mut live = LiveWriters { req, on_progress, total_words };
    let report = run_chain(&chain, req.target, &mut live).await?;
    if let Err(e) = save_last_write(&LastWrite::new(&report, window_class, req.text)) {
        warn!("Failed to record the last text writer: {:#}", e);
    }
    Ok(report.describe())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LastWrite {
    writer: WriterKind,
    fell_through: Vec<Fallthrough>,
    window_class: Option<String>,
    chars: usize,
    at: chrono::DateTime<chrono::Utc>,
}

impl LastWrite {
    fn new(report: &WriteReport, window_class: Option<&str>, text: &str) -> Self {
        Self {
            writer: report.writer,
            fell_through: report.fell_through.clone(),
            window_class: window_class.map(str::to_string),
            chars: text.chars().count(),
            at: chrono::Utc::now(),
        }
    }

    fn describe(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "Last text: {} ({} chars into {}, {})",
            self.writer,
            self.chars,
            self.window_class.as_deref().unwrap_or("an unknown window"),
            self.at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S")
        )];
        lines.extend(
            self.fell_through.iter().map(|f| format!("  fell through {}: {}", f.writer, f.reason)),
        );
        lines
    }
}

fn last_write_path() -> Result<PathBuf> {
    let dirs = xdg_paths::BaseDirs::from_env()
        .map_err(|e| anyhow::anyhow!("cannot resolve the XDG runtime dir: {e}"))?;
    Ok(dirs.runtime_path("voice-dictation").join("last-write.json"))
}

fn save_last_write(record: &LastWrite) -> Result<()> {
    write_last_write_to(&last_write_path()?, record)
}

fn write_last_write_to(path: &Path, record: &LastWrite) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_vec_pretty(record)?)?;
    Ok(())
}

fn read_last_write_from(path: &Path) -> Result<Option<LastWrite>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn command_found(cmd: &str) -> String {
    let found = std::process::Command::new("which")
        .arg(cmd)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    format!("{cmd} {}", if found { "found" } else { "MISSING" })
}

pub fn text_writer_report() -> Vec<String> {
    let mut lines = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        lines.push("(no WAYLAND_DISPLAY: run from your Wayland session to probe writers)".into());
    } else {
        let restore = match clipboard_owner::data_control_available() {
            Ok(true) => "full-snapshot restore via wlr-data-control".to_string(),
            Ok(false) => "no wlr-data-control: restores the best single MIME type".to_string(),
            Err(e) => format!("data-control check failed: {e}"),
        };
        lines.push(format!("ime    {}", ime::probe_slot(IME_ACTIVATE_TIMEOUT)));
        lines.push(format!(
            "paste  {}, {}, {}; {}",
            command_found("wl-copy"),
            command_found("wl-paste"),
            shortcut::availability(),
            restore
        ));
        lines.push(format!("wtype  {}", command_found("wtype")));
    }
    match last_write_path().and_then(|p| read_last_write_from(&p)) {
        Ok(Some(last)) => lines.extend(last.describe()),
        Ok(None) => lines.push("Last text: none recorded since login".into()),
        Err(e) => lines.push(format!("Last text: unreadable ({e:#})")),
    }
    lines
}

#[cfg(test)]
pub(super) mod nested {
    pub(crate) fn require_nested_compositor() {
        let var = |name: &str| {
            std::env::var(name).unwrap_or_else(|_| {
                panic!(
                    "{name} is not set; run this test only against a nested headless compositor \
                     with its own XDG_RUNTIME_DIR"
                )
            })
        };
        let display = var("VOICE_DICTATION_NESTED_WAYLAND_DISPLAY");
        let runtime_dir = var("VOICE_DICTATION_NESTED_RUNTIME_DIR");
        assert!(!display.contains('/'), "the nested display must be a socket name, not a path");
        assert_eq!(var("WAYLAND_DISPLAY"), display);
        assert_eq!(var("XDG_RUNTIME_DIR"), runtime_dir);
        let session_runtime_dir = format!("/run/user/{}", unsafe { libc::getuid() });
        assert_ne!(runtime_dir, session_runtime_dir, "refusing the login session's runtime dir");
        assert!(
            std::path::Path::new(&runtime_dir).join(&display).exists(),
            "no socket {display} in {runtime_dir}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::paste::fake_window::Window;
    use super::*;
    use std::collections::HashMap;

    type Outcome = fn() -> Result<(), WriteError>;

    struct Scripted {
        results: HashMap<WriterKind, Outcome>,
        calls: Vec<WriterKind>,
    }

    impl Scripted {
        fn new(results: &[(WriterKind, Outcome)]) -> Self {
            Self { results: results.iter().copied().collect(), calls: Vec::new() }
        }
    }

    impl Attempt for Scripted {
        async fn attempt(&mut self, writer: WriterKind) -> Result<(), WriteError> {
            self.calls.push(writer);
            (self.results[&writer])()
        }
    }

    fn ok() -> Result<(), WriteError> {
        Ok(())
    }
    fn unavailable() -> Result<(), WriteError> {
        Err(WriteError::Unavailable("nope".into()))
    }
    fn failed() -> Result<(), WriteError> {
        Err(WriteError::Failed(anyhow::anyhow!("boom")))
    }

    #[tokio::test]
    async fn the_input_method_writes_when_it_can() {
        let mut s = Scripted::new(&[
            (WriterKind::Ime, ok),
            (WriterKind::Paste, ok),
            (WriterKind::Wtype, ok),
        ]);
        let r = run_chain(&FULL_CHAIN, Some(&Window::Active), &mut s).await.unwrap();
        assert_eq!(r.writer, WriterKind::Ime);
        assert!(r.fell_through.is_empty());
        assert_eq!(s.calls, vec![WriterKind::Ime]);
        assert_eq!(r.describe(), "ime");
    }

    #[tokio::test]
    async fn an_unavailable_input_method_falls_through_to_paste() {
        let mut s = Scripted::new(&[
            (WriterKind::Ime, unavailable),
            (WriterKind::Paste, ok),
            (WriterKind::Wtype, ok),
        ]);
        let r = run_chain(&FULL_CHAIN, Some(&Window::Active), &mut s).await.unwrap();
        assert_eq!(r.writer, WriterKind::Paste);
        assert_eq!(s.calls, vec![WriterKind::Ime, WriterKind::Paste]);
        assert_eq!(r.describe(), "paste (fell through: ime: nope)");
    }

    #[tokio::test]
    async fn unavailable_writers_fall_through_in_order_to_wtype() {
        let mut s = Scripted::new(&[
            (WriterKind::Ime, unavailable),
            (WriterKind::Paste, unavailable),
            (WriterKind::Wtype, ok),
        ]);
        let r = run_chain(&FULL_CHAIN, Some(&Window::Active), &mut s).await.unwrap();
        assert_eq!(r.writer, WriterKind::Wtype);
        assert_eq!(r.describe(), "wtype (fell through: ime: nope; paste: nope)");
    }

    #[tokio::test]
    async fn a_writer_that_may_have_written_stops_the_chain() {
        let mut s = Scripted::new(&[
            (WriterKind::Ime, failed),
            (WriterKind::Paste, ok),
            (WriterKind::Wtype, ok),
        ]);
        let err = run_chain(&FULL_CHAIN, Some(&Window::Active), &mut s).await.unwrap_err();
        assert!(format!("{err:#}").contains("text writer 'ime' failed"));
        assert_eq!(s.calls, vec![WriterKind::Ime]);
    }

    #[tokio::test]
    async fn every_writer_unavailable_is_an_error_naming_each_reason() {
        let mut s = Scripted::new(&[
            (WriterKind::Ime, unavailable),
            (WriterKind::Paste, unavailable),
            (WriterKind::Wtype, unavailable),
        ]);
        let err = run_chain(&FULL_CHAIN, Some(&Window::Active), &mut s).await.unwrap_err();
        assert!(err.to_string().contains("ime: nope; paste: nope; wtype: nope"));
        assert_eq!(s.calls.len(), 3);
    }

    #[test]
    fn the_chain_starts_at_the_configured_writer() {
        assert_eq!(chain_for("ime"), &FULL_CHAIN);
        assert_eq!(chain_for("auto"), &FULL_CHAIN);
        assert_eq!(chain_for(" Paste "), &[WriterKind::Paste, WriterKind::Wtype]);
        assert_eq!(chain_for("wtype"), &[WriterKind::Wtype]);
        assert_eq!(chain_for("bogus"), &FULL_CHAIN);
    }

    #[test]
    fn the_default_setting_selects_the_full_chain() {
        assert_eq!(chain_for(&dictation_config::DaemonConfig::default().text_writer), &FULL_CHAIN);
    }

    #[test]
    fn terminals_keep_wtype_unless_opted_in() {
        use WindowKind::*;
        assert_eq!(chain_for_target("ime", Terminal, false), [WriterKind::Wtype]);
        assert_eq!(chain_for_target("paste", Terminal, false), [WriterKind::Wtype]);
        assert_eq!(chain_for_target("ime", Terminal, true), FULL_CHAIN);
        assert_eq!(
            chain_for_target("paste", Terminal, true),
            [WriterKind::Paste, WriterKind::Wtype]
        );
        assert_eq!(chain_for_target("ime", Other, false), FULL_CHAIN);
    }

    #[test]
    fn an_unknown_window_is_typed_into_like_a_terminal_and_never_gets_a_paste_keystroke() {
        use WindowKind::*;
        assert_eq!(chain_for_target("ime", Unknown, false), [WriterKind::Wtype]);
        assert_eq!(chain_for_target("paste", Unknown, false), [WriterKind::Wtype]);
        assert_eq!(chain_for_target("wtype", Unknown, false), [WriterKind::Wtype]);
        assert_eq!(chain_for_target("ime", Unknown, true), [WriterKind::Ime, WriterKind::Wtype]);
        assert_eq!(chain_for_target("paste", Unknown, true), [WriterKind::Wtype]);
    }

    fn request(text: &str) -> WriteRequest<'_> {
        WriteRequest {
            text,
            target: None,
            category: AppCategory::General,
            word_delay_ms: 0,
            preferred_writer: "ime",
            ime_in_terminals: true,
            keep_in_clipboard: false,
            paste_restore_delay: Duration::ZERO,
        }
    }

    #[test]
    fn an_editor_never_gets_a_paste_keystroke_because_its_terminal_would_swallow_it() {
        use WindowKind::Editor;
        assert_eq!(chain_for_target("ime", Editor, false), [WriterKind::Ime, WriterKind::Wtype]);
        assert_eq!(chain_for_target("paste", Editor, false), [WriterKind::Wtype]);
    }

    #[tokio::test]
    async fn a_window_lost_during_a_fall_through_stops_the_chain() {
        let mut s = Scripted::new(&[(WriterKind::Ime, unavailable), (WriterKind::Wtype, ok)]);
        let chain = [WriterKind::Ime, WriterKind::Wtype];
        let error = run_chain(&chain, Some(&Window::Lost), &mut s).await.unwrap_err();
        assert!(error.to_string().contains("another window became active"), "{error:#}");
        assert_eq!(s.calls, vec![WriterKind::Ime]);
    }

    #[tokio::test]
    async fn an_empty_text_runs_no_writer() {
        let mut progress = Vec::new();
        let request = request("");
        let writer = write_text(&request, |done, total| progress.push((done, total))).await;
        assert_eq!(writer.unwrap(), "nothing (empty text)");
        assert!(progress.is_empty());
    }

    #[tokio::test]
    async fn the_real_writers_refuse_to_run_in_a_unit_test() {
        let mut progress = Vec::new();
        let request = request("written by a test");
        let written = write_text(&request, |done, total| progress.push((done, total))).await;
        assert!(written.unwrap_err().to_string().contains("unit tests must not type"));
        assert!(progress.is_empty());
    }

    #[test]
    fn the_window_kind_comes_from_the_captured_class() {
        assert_eq!(WindowKind::of(None, AppCategory::General), WindowKind::Unknown);
        assert_eq!(WindowKind::of(Some("kitty"), AppCategory::Terminal), WindowKind::Terminal);
        assert_eq!(WindowKind::of(Some("code"), AppCategory::Editor), WindowKind::Editor);
        assert_eq!(WindowKind::of(Some("firefox"), AppCategory::Browser), WindowKind::Other);
    }

    #[test]
    fn the_last_write_round_trips_for_diagnose() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/last-write.json");
        assert_eq!(read_last_write_from(&path).unwrap(), None);

        let record = LastWrite {
            writer: WriterKind::Paste,
            fell_through: vec![Fallthrough {
                writer: WriterKind::Ime,
                reason: "another input method owns the slot".into(),
            }],
            window_class: Some("firefox".into()),
            chars: 12,
            at: chrono::Utc::now(),
        };
        write_last_write_to(&path, &record).unwrap();
        assert_eq!(read_last_write_from(&path).unwrap(), Some(record.clone()));

        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["writer"], "paste");
        assert_eq!(v["fell_through"][0]["writer"], "ime");

        let lines = record.describe();
        assert!(lines[0].starts_with("Last text: paste (12 chars into firefox"));
        assert_eq!(lines[1], "  fell through ime: another input method owns the slot");
    }
}
