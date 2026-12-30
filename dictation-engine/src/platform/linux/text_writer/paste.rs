use super::clipboard_owner::{self, Snapshot};
use super::shortcut::Keyboard;
use super::WriteError;
use crate::command_mode::CapturedWindow;
use anyhow::{Context, Result};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tracing::{debug, info, warn};

const TEXT_MIME: &str = "text/plain;charset=utf-8";
const META_TARGETS: &[&str] = &["TARGETS", "MULTIPLE", "TIMESTAMP", "SAVE_TARGETS", "DELETE"];
const EMPTY_CLIPBOARD_MESSAGES: &[&str] = &["Nothing is copied", "No selection"];
const READ_TIMEOUT: Duration = Duration::from_secs(1);
const SET_VERIFY_TRIES: u32 = 15;
const SET_VERIFY_INTERVAL: Duration = Duration::from_millis(20);
const RESTORE_RECHECK_INTERVAL: Duration = Duration::from_millis(100);
const SNAPSHOT_LIMITS: SnapshotLimits =
    SnapshotLimits { deadline: Duration::from_millis(1500), max_bytes: 64 * 1024 * 1024 };

pub(super) trait Clipboard {
    type Keys;

    async fn list_types(&mut self) -> Result<Option<Vec<String>>>;
    async fn read(&self, mime: &str) -> Result<Vec<u8>>;
    async fn set(&mut self, mime: Option<&str>, data: &[u8]) -> Result<()>;
    async fn clear(&mut self) -> Result<()>;
    async fn restore(&mut self, snapshot: Snapshot) -> Result<()>;
    async fn open_keys(&mut self) -> Result<Self::Keys>;
    async fn press_paste(&mut self, keys: Self::Keys, terminal: bool) -> Result<()>;
    async fn sleep(&mut self, d: Duration);
}

fn snapshot_types(types: &[String]) -> Vec<&str> {
    types.iter().map(String::as_str).filter(|t| !META_TARGETS.contains(t)).collect()
}

fn best_single_type(snapshot: &Snapshot) -> Option<usize> {
    let pos = |pred: &dyn Fn(&str) -> bool| snapshot.iter().position(|(m, _)| pred(m));
    pos(&|m| m == TEXT_MIME || m == "UTF8_STRING")
        .or_else(|| pos(&|m| m == "text/plain"))
        .or_else(|| pos(&|m| m.starts_with("text/")))
        .or(if snapshot.is_empty() { None } else { Some(0) })
}

fn is_empty_clipboard_message(stderr: &str) -> bool {
    EMPTY_CLIPBOARD_MESSAGES.iter().any(|m| stderr.contains(m))
}

#[derive(Debug, Clone, Copy)]
struct SnapshotLimits {
    deadline: Duration,
    max_bytes: usize,
}

async fn take_snapshot<C: Clipboard>(c: &mut C, limits: SnapshotLimits) -> Result<Snapshot> {
    tokio::time::timeout(limits.deadline, read_every_type(c, limits.max_bytes)).await.map_err(
        |_| {
            anyhow::anyhow!(
                "reading the clipboard took longer than {} ms",
                limits.deadline.as_millis()
            )
        },
    )?
}

async fn read_every_type<C: Clipboard>(c: &mut C, max_bytes: usize) -> Result<Snapshot> {
    let Some(types) = c.list_types().await? else {
        return Ok(Vec::new());
    };
    let c: &C = c;
    let reads = snapshot_types(&types).into_iter().map(|mime| async move {
        let bytes = c.read(mime).await.with_context(|| format!("cannot read {mime}"))?;
        anyhow::Ok((mime.to_string(), bytes))
    });
    let snapshot = futures_util::future::try_join_all(reads).await?;
    let total: usize = snapshot.iter().map(|(_, bytes)| bytes.len()).sum();
    anyhow::ensure!(
        total <= max_bytes,
        "the clipboard holds {total} bytes, over the {max_bytes} byte snapshot cap"
    );
    Ok(snapshot)
}

async fn wait_for_selection<C: Clipboard>(c: &mut C, text: &str) -> bool {
    for _ in 0..SET_VERIFY_TRIES {
        if c.read(TEXT_MIME).await.is_ok_and(|b| b == text.as_bytes()) {
            return true;
        }
        c.sleep(SET_VERIFY_INTERVAL).await;
    }
    false
}

async fn put_back<C: Clipboard>(c: &mut C, snapshot: Snapshot) -> Result<()> {
    if snapshot.is_empty() {
        return c.clear().await;
    }
    c.restore(snapshot).await
}

async fn put_back_quietly<C: Clipboard>(c: &mut C, snapshot: Option<Snapshot>) {
    if let Some(snapshot) = snapshot {
        if let Err(e) = put_back(c, snapshot).await {
            warn!("Failed to restore clipboard: {:#}", e);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Selection {
    Ours,
    Replaced,
    Unknown,
}

async fn put_back_unless_replaced<C: Clipboard>(c: &mut C, text: &str, snapshot: Option<Snapshot>) {
    if snapshot.is_some() && selection(c, text).await != Selection::Replaced {
        put_back_quietly(c, snapshot).await;
    }
}

async fn selection<C: Clipboard>(c: &mut C, text: &str) -> Selection {
    let read_error = match c.read(TEXT_MIME).await {
        Ok(bytes) if bytes == text.as_bytes() => return Selection::Ours,
        Ok(_) => return Selection::Replaced,
        Err(e) => e,
    };
    match c.list_types().await {
        Ok(Some(types)) if !types.iter().any(|t| t == TEXT_MIME) => Selection::Replaced,
        listing => {
            debug!(
                "Clipboard state unknown before restore: {:#}; listing: {:?}",
                read_error,
                listing.map_err(|e| format!("{e:#}"))
            );
            Selection::Unknown
        }
    }
}

#[derive(Debug)]
pub(super) struct PendingRestore {
    text: String,
    snapshot: Snapshot,
    delay: Duration,
}

impl PendingRestore {
    pub(super) async fn run<C: Clipboard>(self, c: &mut C) {
        c.sleep(self.delay).await;
        let mut state = selection(c, &self.text).await;
        if state == Selection::Unknown {
            c.sleep(RESTORE_RECHECK_INTERVAL).await;
            state = selection(c, &self.text).await;
        }
        if state == Selection::Replaced {
            info!("Clipboard changed during the paste; leaving the new contents in place");
            return;
        }
        let types = self.snapshot.len();
        match put_back(c, self.snapshot).await {
            Ok(()) => debug!("Restored clipboard snapshot ({} type(s))", types),
            Err(e) => warn!("Failed to restore clipboard: {:#}", e),
        }
    }
}

pub(super) async fn paste<C: Clipboard>(
    c: &mut C,
    window: &impl CapturedWindow,
    text: &str,
    terminal: bool,
    restore: bool,
    restore_delay: Duration,
) -> Result<Option<PendingRestore>, WriteError> {
    let unavailable =
        |what: &str, e: anyhow::Error| WriteError::Unavailable(format!("{what}: {e:#}"));

    let snapshot = if restore {
        Some(
            take_snapshot(c, SNAPSHOT_LIMITS)
                .await
                .map_err(|e| unavailable("cannot snapshot clipboard", e))?,
        )
    } else {
        None
    };

    let keys =
        c.open_keys().await.map_err(|e| unavailable("cannot press the paste shortcut", e))?;

    if let Err(e) = c.set(Some(TEXT_MIME), text.as_bytes()).await {
        put_back_quietly(c, snapshot).await;
        return Err(unavailable("wl-copy failed", e));
    }

    if !wait_for_selection(c, text).await {
        put_back_unless_replaced(c, text, snapshot).await;
        return Err(WriteError::Unavailable(
            "clipboard never reported the dictation text after wl-copy".into(),
        ));
    }

    if !window.bring_back().await {
        put_back_unless_replaced(c, text, snapshot).await;
        return Err(WriteError::Failed(anyhow::anyhow!(
            "another window became active before the paste"
        )));
    }

    if let Err(e) = c.press_paste(keys, terminal).await {
        put_back_unless_replaced(c, text, snapshot).await;
        return Err(WriteError::Failed(e.context("the paste shortcut may not have arrived")));
    }

    Ok(snapshot.map(|snapshot| PendingRestore {
        text: text.to_string(),
        snapshot,
        delay: restore_delay,
    }))
}

async fn wl_copy(mime: Option<&str>, data: &[u8]) -> Result<()> {
    let mut cmd = tokio::process::Command::new("wl-copy");
    if let Some(mime) = mime {
        cmd.args(["--type", mime]);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("cannot run wl-copy")?;
    let mut stdin = child.stdin.take().context("wl-copy stdin")?;
    let copied = async {
        stdin.write_all(data).await?;
        drop(stdin);
        child.wait().await
    };
    let status =
        tokio::time::timeout(READ_TIMEOUT, copied).await.context("wl-copy timed out")??;
    anyhow::ensure!(status.success(), "wl-copy exited with {status}");
    Ok(())
}

pub(super) struct SystemClipboard;

impl SystemClipboard {
    async fn wl_paste(args: &[&str]) -> Result<std::process::Output> {
        tokio::time::timeout(
            READ_TIMEOUT,
            tokio::process::Command::new("wl-paste")
                .args(args)
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .context("wl-paste timed out")?
        .context("cannot run wl-paste")
    }
}

impl Clipboard for SystemClipboard {
    type Keys = Keyboard;

    async fn list_types(&mut self) -> Result<Option<Vec<String>>> {
        let out = Self::wl_paste(&["--list-types"]).await?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if is_empty_clipboard_message(&stderr) {
                return Ok(None);
            }
            anyhow::bail!("wl-paste --list-types: {}", stderr.trim());
        }
        let types: Vec<String> =
            String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect();
        Ok(if types.is_empty() { None } else { Some(types) })
    }

    async fn read(&self, mime: &str) -> Result<Vec<u8>> {
        let out = Self::wl_paste(&["--no-newline", "--type", mime]).await?;
        if !out.status.success() {
            anyhow::bail!(
                "wl-paste --type {}: {}",
                mime,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(out.stdout)
    }

    async fn set(&mut self, mime: Option<&str>, data: &[u8]) -> Result<()> {
        wl_copy(mime, data).await
    }

    async fn clear(&mut self) -> Result<()> {
        let clear = tokio::process::Command::new("wl-copy")
            .arg("--clear")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status();
        let status = tokio::time::timeout(READ_TIMEOUT, clear)
            .await
            .context("wl-copy --clear timed out")??;
        anyhow::ensure!(status.success(), "wl-copy --clear failed");
        Ok(())
    }

    async fn restore(&mut self, snapshot: Snapshot) -> Result<()> {
        let fallback = best_single_type(&snapshot).map(|i| snapshot[i].clone());
        let types = snapshot.len();
        match tokio::task::spawn_blocking(move || clipboard_owner::restore(snapshot)).await? {
            Ok(()) => Ok(()),
            Err(e) => {
                let Some((mime, bytes)) = fallback else { return Ok(()) };
                info!(
                    "Full clipboard restore unavailable ({}); restoring {} only (of {} type(s))",
                    e, mime, types
                );
                wl_copy(Some(&mime), &bytes).await
            }
        }
    }

    async fn open_keys(&mut self) -> Result<Keyboard> {
        tokio::task::spawn_blocking(Keyboard::open).await?
    }

    async fn press_paste(&mut self, keys: Keyboard, terminal: bool) -> Result<()> {
        tokio::task::spawn_blocking(move || keys.press_paste(terminal)).await?
    }

    async fn sleep(&mut self, d: Duration) {
        tokio::time::sleep(d).await;
    }
}

#[cfg(test)]
pub(super) mod fake_window {
    use super::*;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(in super::super) enum Window {
        Active,
        Lost,
    }

    impl CapturedWindow for Window {
        fn class(&self) -> &str {
            "firefox"
        }
        async fn refocus(&self) -> Result<()> {
            Ok(())
        }
        async fn is_active(&self) -> bool {
            *self == Window::Active
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake_window::Window;
    use super::*;
    use std::cell::Cell;

    #[derive(Default)]
    struct FakeClipboard {
        contents: Snapshot,
        log: Vec<String>,
        fail_paste: bool,
        no_keyboard: bool,
        fail_set_after_taking: bool,
        set_is_ignored: bool,
        steal_after_paste: Option<Snapshot>,
        restored: Option<Snapshot>,
        unreadable: Option<&'static str>,
        hangs: Option<&'static str>,
        pasted: bool,
        failed_checks_after_paste: Cell<u32>,
        listing_fails_after_paste: bool,
    }

    impl Clipboard for FakeClipboard {
        type Keys = ();

        async fn list_types(&mut self) -> Result<Option<Vec<String>>> {
            self.log.push("list".into());
            if self.pasted && self.listing_fails_after_paste {
                anyhow::bail!("wl-paste timed out");
            }
            Ok((!self.contents.is_empty())
                .then(|| self.contents.iter().map(|(m, _)| m.clone()).collect()))
        }
        async fn read(&self, mime: &str) -> Result<Vec<u8>> {
            if self.hangs == Some(mime) {
                std::future::pending::<()>().await;
            }
            if self.unreadable == Some(mime) {
                anyhow::bail!("wl-paste timed out");
            }
            let failed = self.failed_checks_after_paste.get();
            if self.pasted && failed > 0 && mime == TEXT_MIME {
                self.failed_checks_after_paste.set(failed - 1);
                anyhow::bail!("wl-paste timed out");
            }
            self.contents
                .iter()
                .find(|(m, _)| m == mime)
                .map(|(_, b)| b.clone())
                .ok_or_else(|| anyhow::anyhow!("no {mime}"))
        }
        async fn set(&mut self, mime: Option<&str>, data: &[u8]) -> Result<()> {
            self.log.push(format!("set {}", mime.unwrap_or("-")));
            if !self.set_is_ignored {
                self.contents = vec![(mime.unwrap_or(TEXT_MIME).to_string(), data.to_vec())];
            }
            if self.fail_set_after_taking {
                anyhow::bail!("wl-copy timed out (killed)");
            }
            Ok(())
        }
        async fn clear(&mut self) -> Result<()> {
            self.log.push("clear".into());
            self.contents.clear();
            Ok(())
        }
        async fn restore(&mut self, snapshot: Snapshot) -> Result<()> {
            self.log.push("restore".into());
            self.contents = snapshot.clone();
            self.restored = Some(snapshot);
            Ok(())
        }
        async fn open_keys(&mut self) -> Result<()> {
            anyhow::ensure!(!self.no_keyboard, "no virtual keyboard");
            Ok(())
        }
        async fn press_paste(&mut self, _: (), terminal: bool) -> Result<()> {
            self.log.push(format!("paste terminal={terminal}"));
            if let Some(stolen) = self.steal_after_paste.take() {
                self.contents = stolen;
            }
            if self.fail_paste {
                anyhow::bail!("broken pipe");
            }
            self.pasted = true;
            Ok(())
        }
        async fn sleep(&mut self, _d: Duration) {}
    }

    fn snap(items: &[(&str, &str)]) -> Snapshot {
        items.iter().map(|(m, b)| (m.to_string(), b.as_bytes().to_vec())).collect()
    }

    const DELAY: Duration = Duration::from_millis(500);

    async fn paste_then_restore(
        c: &mut FakeClipboard,
        text: &str,
        terminal: bool,
        restore: bool,
    ) -> Result<(), WriteError> {
        if let Some(pending) = paste(c, &Window::Active, text, terminal, restore, DELAY).await? {
            pending.run(c).await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn every_snapshotted_type_is_put_back_after_the_paste() {
        let original = snap(&[
            ("text/uri-list", "file:///tmp/a"),
            ("x-special/gnome-copied-files", "copy\nfile:///tmp/a"),
            ("text/plain", "/tmp/a"),
            ("TARGETS", "junk"),
        ]);
        let mut c = FakeClipboard { contents: original.clone(), ..Default::default() };
        paste_then_restore(&mut c, "hello world", false, true).await.unwrap();
        assert_eq!(c.restored, Some(original[..3].to_vec()));
        assert_eq!(c.contents, original[..3].to_vec());
        assert_eq!(
            c.log,
            vec!["list", "set text/plain;charset=utf-8", "paste terminal=false", "restore"]
        );
    }

    #[tokio::test]
    async fn the_paste_returns_after_the_keystroke_and_leaves_the_restore_to_the_caller() {
        let original = snap(&[(TEXT_MIME, "old")]);
        let mut c = FakeClipboard { contents: original.clone(), ..Default::default() };
        let pending =
            paste(&mut c, &Window::Active, "dictated", false, true, DELAY).await.unwrap().unwrap();
        assert_eq!(c.log.last().unwrap(), "paste terminal=false");
        assert_eq!(c.contents, snap(&[(TEXT_MIME, "dictated")]));
        pending.run(&mut c).await;
        assert_eq!(c.contents, original);
    }

    #[tokio::test]
    async fn a_lost_window_gets_no_keystroke_and_stops_the_chain_with_the_clipboard_put_back() {
        let original = snap(&[(TEXT_MIME, "old"), ("text/html", "<b>old</b>")]);
        let mut c = FakeClipboard { contents: original.clone(), ..Default::default() };
        let err = paste(&mut c, &Window::Lost, "dictated", false, true, DELAY).await.unwrap_err();
        assert!(matches!(err, WriteError::Failed(_)), "{err:?}");
        assert!(!c.log.iter().any(|entry| entry.starts_with("paste")), "{:?}", c.log);
        assert_eq!(c.contents, original);
    }

    #[tokio::test]
    async fn an_empty_clipboard_is_empty_again_after_the_paste() {
        let mut c = FakeClipboard::default();
        paste_then_restore(&mut c, "hi", true, true).await.unwrap();
        assert!(c.contents.is_empty());
        assert_eq!(c.log.last().unwrap(), "clear");
        assert!(c.log.contains(&"paste terminal=true".to_string()));
    }

    #[tokio::test]
    async fn a_copy_the_user_makes_during_the_delay_is_kept() {
        let stolen = snap(&[(TEXT_MIME, "user copied this")]);
        let mut c = FakeClipboard {
            contents: snap(&[(TEXT_MIME, "old")]),
            steal_after_paste: Some(stolen.clone()),
            ..Default::default()
        };
        paste_then_restore(&mut c, "dictated", false, true).await.unwrap();
        assert_eq!(c.contents, stolen);
        assert_eq!(c.restored, None);
    }

    #[tokio::test]
    async fn a_copy_the_user_makes_before_a_failed_keystroke_is_kept() {
        let stolen = snap(&[(TEXT_MIME, "user copied this")]);
        let mut c = FakeClipboard {
            contents: snap(&[(TEXT_MIME, "old")]),
            steal_after_paste: Some(stolen.clone()),
            fail_paste: true,
            ..Default::default()
        };
        let err = paste(&mut c, &Window::Active, "dictated", false, true, DELAY).await.unwrap_err();
        assert!(matches!(err, WriteError::Failed(_)), "{err:?}");
        assert_eq!(c.contents, stolen);
        assert_eq!(c.restored, None);
    }

    #[tokio::test]
    async fn an_image_the_user_copies_during_the_delay_is_kept() {
        let stolen = snap(&[("image/png", "\u{89}PNG")]);
        let mut c = FakeClipboard {
            contents: snap(&[(TEXT_MIME, "old")]),
            steal_after_paste: Some(stolen.clone()),
            ..Default::default()
        };
        paste_then_restore(&mut c, "dictated", false, true).await.unwrap();
        assert_eq!(c.contents, stolen);
        assert_eq!(c.restored, None);
    }

    #[tokio::test]
    async fn a_read_error_at_the_restore_check_is_retried_and_does_not_discard_the_snapshot() {
        let original = snap(&[(TEXT_MIME, "old")]);
        let mut c = FakeClipboard {
            contents: original.clone(),
            failed_checks_after_paste: Cell::new(1),
            ..Default::default()
        };
        paste_then_restore(&mut c, "dictated", false, true).await.unwrap();
        assert_eq!(c.failed_checks_after_paste.get(), 0);
        assert_eq!(c.restored, Some(original.clone()));
        assert_eq!(c.contents, original);
    }

    #[tokio::test]
    async fn a_clipboard_that_stays_unreadable_is_still_restored() {
        let original = snap(&[(TEXT_MIME, "old")]);
        let mut c = FakeClipboard {
            contents: original.clone(),
            failed_checks_after_paste: Cell::new(2),
            listing_fails_after_paste: true,
            ..Default::default()
        };
        paste_then_restore(&mut c, "dictated", false, true).await.unwrap();
        assert_eq!(c.restored, Some(original.clone()));
        assert_eq!(c.contents, original);
    }

    #[tokio::test]
    async fn keeping_the_result_skips_the_snapshot_and_the_restore() {
        let mut c = FakeClipboard { contents: snap(&[(TEXT_MIME, "old")]), ..Default::default() };
        let pending =
            paste(&mut c, &Window::Active, "dictated", false, false, DELAY).await.unwrap();
        assert!(pending.is_none());
        assert_eq!(c.contents, snap(&[(TEXT_MIME, "dictated")]));
        assert!(!c.log.contains(&"list".to_string()));
        assert_eq!(c.restored, None);
    }

    #[tokio::test]
    async fn a_type_that_cannot_be_read_leaves_the_clipboard_untouched_and_falls_through() {
        let original = snap(&[("image/png", "\u{89}PNG"), (TEXT_MIME, "old")]);
        let mut c = FakeClipboard {
            contents: original.clone(),
            unreadable: Some("image/png"),
            ..Default::default()
        };
        let err = paste(&mut c, &Window::Active, "dictated", false, true, DELAY).await.unwrap_err();
        assert!(matches!(err, WriteError::Unavailable(ref m) if m.contains("image/png")));
        assert_eq!(c.log, vec!["list"]);
        assert_eq!(c.contents, original);
    }

    #[tokio::test]
    async fn a_snapshot_that_overruns_its_deadline_is_abandoned() {
        let mut c = FakeClipboard {
            contents: snap(&[("image/png", "x"), (TEXT_MIME, "old")]),
            hangs: Some("image/png"),
            ..Default::default()
        };
        let limits = SnapshotLimits { deadline: Duration::from_millis(20), max_bytes: 1024 };
        let err = take_snapshot(&mut c, limits).await.unwrap_err();
        assert!(err.to_string().contains("longer than 20 ms"));
    }

    #[tokio::test]
    async fn a_snapshot_over_the_size_cap_is_refused() {
        let mut c = FakeClipboard {
            contents: snap(&[("text/html", "<b>12345</b>"), (TEXT_MIME, "12345")]),
            ..Default::default()
        };
        let limits = SnapshotLimits { deadline: Duration::from_secs(1), max_bytes: 16 };
        let err = take_snapshot(&mut c, limits).await.unwrap_err();
        assert!(err.to_string().contains("over the 16 byte snapshot cap"));
        let limits = SnapshotLimits { deadline: Duration::from_secs(1), max_bytes: 17 };
        assert_eq!(take_snapshot(&mut c, limits).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_paste_shortcut_that_may_not_have_arrived_stops_the_chain_and_restores() {
        let original = snap(&[(TEXT_MIME, "old")]);
        let mut c =
            FakeClipboard { contents: original.clone(), fail_paste: true, ..Default::default() };
        let err = paste(&mut c, &Window::Active, "dictated", false, true, DELAY).await.unwrap_err();
        assert!(matches!(err, WriteError::Failed(_)), "{err:?}");
        assert_eq!(c.contents, original);
    }

    #[tokio::test]
    async fn a_compositor_without_virtual_keyboards_falls_through_with_the_clipboard_untouched() {
        let original = snap(&[(TEXT_MIME, "old")]);
        let mut c =
            FakeClipboard { contents: original.clone(), no_keyboard: true, ..Default::default() };
        let err = paste(&mut c, &Window::Active, "dictated", false, true, DELAY).await.unwrap_err();
        assert!(matches!(err, WriteError::Unavailable(_)), "{err:?}");
        assert_eq!(c.log, vec!["list"]);
        assert_eq!(c.contents, original);
    }

    #[tokio::test]
    async fn a_wl_copy_that_takes_the_selection_then_fails_is_undone_before_falling_through() {
        let original = snap(&[("text/html", "<b>old</b>"), (TEXT_MIME, "old")]);
        let mut c = FakeClipboard {
            contents: original.clone(),
            fail_set_after_taking: true,
            ..Default::default()
        };
        let err = paste(&mut c, &Window::Active, "dictated", false, true, DELAY).await.unwrap_err();
        assert!(matches!(err, WriteError::Unavailable(ref m) if m.contains("wl-copy failed")));
        assert!(!c.log.iter().any(|l| l.starts_with("paste")));
        assert_eq!(c.contents, original);
    }

    #[tokio::test]
    async fn a_selection_that_is_never_taken_falls_through_without_pasting() {
        let original = snap(&[(TEXT_MIME, "old")]);
        let mut c = FakeClipboard {
            contents: original.clone(),
            set_is_ignored: true,
            ..Default::default()
        };
        let err = paste(&mut c, &Window::Active, "dictated", false, true, DELAY).await.unwrap_err();
        assert!(matches!(err, WriteError::Unavailable(_)));
        assert!(!c.log.iter().any(|l| l.starts_with("paste")));
        assert_eq!(c.contents, original);
    }

    #[test]
    fn x11_meta_targets_are_not_snapshotted() {
        let types: Vec<String> =
            ["TARGETS", "text/plain", "SAVE_TARGETS", "image/png", "TIMESTAMP"]
                .iter()
                .map(|s| s.to_string())
                .collect();
        assert_eq!(snapshot_types(&types), vec!["text/plain", "image/png"]);
    }

    #[test]
    fn the_single_type_fallback_prefers_utf8_text() {
        let s = snap(&[("image/png", "x"), ("text/html", "<b>"), ("UTF8_STRING", "b")]);
        assert_eq!(best_single_type(&s), Some(2));
        let s = snap(&[("image/png", "x"), ("text/html", "<b>")]);
        assert_eq!(best_single_type(&s), Some(1));
        let s = snap(&[("image/png", "x")]);
        assert_eq!(best_single_type(&s), Some(0));
        assert_eq!(best_single_type(&Vec::new()), None);
    }

    #[test]
    fn wl_paste_empty_clipboard_messages_mean_empty() {
        assert!(is_empty_clipboard_message("Nothing is copied\n"));
        assert!(is_empty_clipboard_message("No selection\n"));
        assert!(!is_empty_clipboard_message("Failed to connect to a Wayland server\n"));
    }

    struct NoKeystroke {
        inner: SystemClipboard,
        pastes: Vec<bool>,
    }

    impl Clipboard for NoKeystroke {
        type Keys = ();

        async fn list_types(&mut self) -> Result<Option<Vec<String>>> {
            self.inner.list_types().await
        }
        async fn read(&self, mime: &str) -> Result<Vec<u8>> {
            self.inner.read(mime).await
        }
        async fn set(&mut self, mime: Option<&str>, data: &[u8]) -> Result<()> {
            self.inner.set(mime, data).await
        }
        async fn clear(&mut self) -> Result<()> {
            self.inner.clear().await
        }
        async fn restore(&mut self, snapshot: Snapshot) -> Result<()> {
            self.inner.restore(snapshot).await
        }
        async fn open_keys(&mut self) -> Result<()> {
            Ok(())
        }
        async fn press_paste(&mut self, _: (), terminal: bool) -> Result<()> {
            self.pastes.push(terminal);
            Ok(())
        }
        async fn sleep(&mut self, d: Duration) {
            self.inner.sleep(d).await
        }
    }

    async fn current(c: &mut NoKeystroke) -> Snapshot {
        let types = c.list_types().await.unwrap().unwrap_or_default();
        let mut out = Vec::new();
        for mime in snapshot_types(&types) {
            out.push((mime.to_string(), c.read(mime).await.unwrap()));
        }
        out
    }

    async fn paste_now(c: &mut NoKeystroke, text: &str, terminal: bool) {
        let pending = paste(c, &Window::Active, text, terminal, true, Duration::from_millis(200))
            .await
            .unwrap();
        pending.unwrap().run(c).await;
    }

    #[tokio::test]
    #[ignore = "needs a nested headless compositor, see super::nested"]
    async fn a_real_multi_type_clipboard_survives_a_paste_in_a_nested_compositor() {
        super::super::nested::require_nested_compositor();
        let mut c = NoKeystroke { inner: SystemClipboard, pastes: Vec::new() };

        let original = snap(&[
            (TEXT_MIME, "original text"),
            ("text/html", "<b>original</b>"),
            ("application/x-voice-dictation-test", "\u{1}\u{2}binary"),
        ]);
        c.restore(original.clone()).await.unwrap();
        assert_eq!(current(&mut c).await, original);

        paste_now(&mut c, "dictated words", false).await;
        assert_eq!(c.pastes, vec![false]);
        assert_eq!(current(&mut c).await, original);

        c.clear().await.unwrap();
        assert_eq!(c.list_types().await.unwrap(), None);
        paste_now(&mut c, "dictated again", true).await;
        assert_eq!(c.pastes, vec![false, true]);
        assert_eq!(c.list_types().await.unwrap(), None);
    }
}
