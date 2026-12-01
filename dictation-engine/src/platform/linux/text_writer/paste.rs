use super::clipboard_owner::{self, Snapshot};
use super::WriteError;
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

pub(super) trait Clipboard {
    async fn list_types(&mut self) -> Result<Option<Vec<String>>>;
    async fn read(&mut self, mime: &str) -> Result<Vec<u8>>;
    async fn set(&mut self, mime: Option<&str>, data: &[u8]) -> Result<()>;
    async fn clear(&mut self) -> Result<()>;
    async fn restore(&mut self, snapshot: Snapshot) -> Result<()>;
    async fn send_paste(&mut self, terminal: bool) -> Result<()>;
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

fn paste_keystroke_args(terminal: bool) -> &'static [&'static str] {
    if terminal {
        &["-M", "ctrl", "-M", "shift", "-k", "v", "-m", "shift", "-m", "ctrl"]
    } else {
        &["-M", "ctrl", "-k", "v", "-m", "ctrl"]
    }
}

fn is_empty_clipboard_message(stderr: &str) -> bool {
    EMPTY_CLIPBOARD_MESSAGES.iter().any(|m| stderr.contains(m))
}

async fn take_snapshot<C: Clipboard>(c: &mut C) -> Result<Snapshot> {
    let Some(types) = c.list_types().await? else {
        return Ok(Vec::new());
    };
    let wanted = snapshot_types(&types);
    let mut snapshot = Vec::new();
    for &mime in &wanted {
        match c.read(mime).await {
            Ok(bytes) => snapshot.push((mime.to_string(), bytes)),
            Err(e) => warn!(
                "Clipboard snapshot: {} could not be read and will not be restored: {:#}",
                mime, e
            ),
        }
    }
    if snapshot.is_empty() && !wanted.is_empty() {
        anyhow::bail!("clipboard offers {} type(s) but none could be read", wanted.len());
    }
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

pub(super) async fn paste<C: Clipboard>(
    c: &mut C,
    text: &str,
    terminal: bool,
    restore: bool,
    restore_delay: Duration,
) -> Result<(), WriteError> {
    let unavailable =
        |what: &str, e: anyhow::Error| WriteError::Unavailable(format!("{what}: {e:#}"));

    let snapshot = if restore {
        Some(take_snapshot(c).await.map_err(|e| unavailable("cannot snapshot clipboard", e))?)
    } else {
        None
    };

    if let Err(e) = c.set(Some(TEXT_MIME), text.as_bytes()).await {
        put_back_quietly(c, snapshot).await;
        return Err(unavailable("wl-copy failed", e));
    }

    if !wait_for_selection(c, text).await {
        put_back_quietly(c, snapshot).await;
        return Err(WriteError::Unavailable(
            "clipboard never reported the dictation text after wl-copy".into(),
        ));
    }

    if let Err(e) = c.send_paste(terminal).await {
        put_back_quietly(c, snapshot).await;
        return Err(unavailable("paste keystroke failed", e));
    }

    if let Some(snapshot) = snapshot {
        c.sleep(restore_delay).await;
        let still_ours = c.read(TEXT_MIME).await.is_ok_and(|b| b == text.as_bytes());
        if !still_ours {
            info!("Clipboard changed during the paste; leaving the new contents in place");
        } else {
            let types = snapshot.len();
            match put_back(c, snapshot).await {
                Ok(()) => debug!("Restored clipboard snapshot ({} type(s))", types),
                Err(e) => warn!("Failed to restore clipboard: {:#}", e),
            }
        }
    }
    Ok(())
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
        .spawn()
        .context("cannot run wl-copy")?;
    let mut stdin = child.stdin.take().context("wl-copy stdin")?;
    stdin.write_all(data).await?;
    drop(stdin);
    let status = match tokio::time::timeout(READ_TIMEOUT, child.wait()).await {
        Ok(status) => status?,
        Err(_) => {
            let _ = child.kill().await;
            anyhow::bail!("wl-copy timed out (killed)");
        }
    };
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

    async fn read(&mut self, mime: &str) -> Result<Vec<u8>> {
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
        let status = tokio::process::Command::new("wl-copy")
            .arg("--clear")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await?;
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

    async fn send_paste(&mut self, terminal: bool) -> Result<()> {
        let out = tokio::process::Command::new("wtype")
            .args(paste_keystroke_args(terminal))
            .stdin(Stdio::null())
            .output()
            .await
            .context("cannot run wtype")?;
        if !out.status.success() {
            anyhow::bail!("wtype: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    async fn sleep(&mut self, d: Duration) {
        tokio::time::sleep(d).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeClipboard {
        contents: Snapshot,
        log: Vec<String>,
        fail_paste: bool,
        fail_set_after_taking: bool,
        set_is_ignored: bool,
        steal_after_paste: Option<Snapshot>,
        restored: Option<Snapshot>,
    }

    impl Clipboard for FakeClipboard {
        async fn list_types(&mut self) -> Result<Option<Vec<String>>> {
            self.log.push("list".into());
            Ok((!self.contents.is_empty())
                .then(|| self.contents.iter().map(|(m, _)| m.clone()).collect()))
        }
        async fn read(&mut self, mime: &str) -> Result<Vec<u8>> {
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
        async fn send_paste(&mut self, terminal: bool) -> Result<()> {
            self.log.push(format!("paste terminal={terminal}"));
            if self.fail_paste {
                anyhow::bail!("wtype missing");
            }
            if let Some(stolen) = self.steal_after_paste.take() {
                self.contents = stolen;
            }
            Ok(())
        }
        async fn sleep(&mut self, _d: Duration) {}
    }

    fn snap(items: &[(&str, &str)]) -> Snapshot {
        items.iter().map(|(m, b)| (m.to_string(), b.as_bytes().to_vec())).collect()
    }

    const DELAY: Duration = Duration::from_millis(500);

    #[tokio::test]
    async fn every_snapshotted_type_is_put_back_after_the_paste() {
        let original = snap(&[
            ("text/uri-list", "file:///tmp/a"),
            ("x-special/gnome-copied-files", "copy\nfile:///tmp/a"),
            ("text/plain", "/tmp/a"),
            ("TARGETS", "junk"),
        ]);
        let mut c = FakeClipboard { contents: original.clone(), ..Default::default() };
        paste(&mut c, "hello world", false, true, DELAY).await.unwrap();
        assert_eq!(c.restored, Some(original[..3].to_vec()));
        assert_eq!(c.contents, original[..3].to_vec());
        assert_eq!(
            c.log,
            vec!["list", "set text/plain;charset=utf-8", "paste terminal=false", "restore"]
        );
    }

    #[tokio::test]
    async fn an_empty_clipboard_is_empty_again_after_the_paste() {
        let mut c = FakeClipboard::default();
        paste(&mut c, "hi", true, true, DELAY).await.unwrap();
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
        paste(&mut c, "dictated", false, true, DELAY).await.unwrap();
        assert_eq!(c.contents, stolen);
        assert_eq!(c.restored, None);
    }

    #[tokio::test]
    async fn keeping_the_result_skips_the_snapshot_and_the_restore() {
        let mut c = FakeClipboard { contents: snap(&[(TEXT_MIME, "old")]), ..Default::default() };
        paste(&mut c, "dictated", false, false, DELAY).await.unwrap();
        assert_eq!(c.contents, snap(&[(TEXT_MIME, "dictated")]));
        assert!(!c.log.contains(&"list".to_string()));
        assert_eq!(c.restored, None);
    }

    #[tokio::test]
    async fn a_failed_keystroke_restores_the_clipboard_and_falls_through() {
        let original = snap(&[(TEXT_MIME, "old")]);
        let mut c =
            FakeClipboard { contents: original.clone(), fail_paste: true, ..Default::default() };
        let err = paste(&mut c, "dictated", false, true, DELAY).await.unwrap_err();
        assert!(matches!(err, WriteError::Unavailable(ref m) if m.contains("paste keystroke")));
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
        let err = paste(&mut c, "dictated", false, true, DELAY).await.unwrap_err();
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
        let err = paste(&mut c, "dictated", false, true, DELAY).await.unwrap_err();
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
    fn terminals_paste_with_ctrl_shift_v() {
        assert_eq!(paste_keystroke_args(false), ["-M", "ctrl", "-k", "v", "-m", "ctrl"]);
        assert_eq!(
            paste_keystroke_args(true),
            ["-M", "ctrl", "-M", "shift", "-k", "v", "-m", "shift", "-m", "ctrl"]
        );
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
        async fn list_types(&mut self) -> Result<Option<Vec<String>>> {
            self.inner.list_types().await
        }
        async fn read(&mut self, mime: &str) -> Result<Vec<u8>> {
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
        async fn send_paste(&mut self, terminal: bool) -> Result<()> {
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

        paste(&mut c, "dictated words", false, true, Duration::from_millis(200)).await.unwrap();
        assert_eq!(c.pastes, vec![false]);
        assert_eq!(current(&mut c).await, original);

        c.clear().await.unwrap();
        assert_eq!(c.list_types().await.unwrap(), None);
        paste(&mut c, "dictated again", true, true, Duration::from_millis(200)).await.unwrap();
        assert_eq!(c.pastes, vec![false, true]);
        assert_eq!(c.list_types().await.unwrap(), None);
    }
}
