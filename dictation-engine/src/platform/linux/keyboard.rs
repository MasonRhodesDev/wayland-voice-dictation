use anyhow::Result;
use tokio::process::Command;

use crate::platform::typing::{refuse_in_unit_tests, type_words};

fn wtype_args(text: &str) -> [&str; 2] {
    ["--", text]
}

async fn run_wtype(mut wtype: Command, text: &str) -> Result<()> {
    let output = wtype.args(wtype_args(text)).output().await?;
    if !output.status.success() {
        let stderr = redact(&String::from_utf8_lossy(&output.stderr), text);
        anyhow::bail!("wtype failed with {}: {}", output.status, stderr.trim());
    }
    Ok(())
}

fn redact(stderr: &str, text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        stderr.to_string()
    } else {
        stderr.replace(text, "<dictated text>")
    }
}

pub(crate) async fn type_text_with_progress(
    text: &str,
    word_delay_ms: u64,
    on_progress: impl FnMut(usize, usize),
) -> Result<()> {
    refuse_in_unit_tests()?;
    type_words(text, word_delay_ms, on_progress, |chunk| async move {
        run_wtype(Command::new("wtype"), &chunk).await
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::mpsc;

    use super::*;
    use crate::app_profile::AppStyles;
    use crate::command_mode::{deliver, CapturedWindow, CommandFailure};
    use crate::control::{CommandQueue, DaemonCommand};

    struct ActiveWindow;

    impl CapturedWindow for ActiveWindow {
        fn class(&self) -> &str {
            "foot"
        }

        async fn refocus(&self) -> Result<()> {
            Ok(())
        }

        async fn is_active(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn cancelling_lets_the_current_piece_finish_and_starts_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let fake_wtype = dir.path().join("fake-wtype");
        let script =
            format!("echo start >> '{0}'\nsleep 1\necho \"end $2\" >> '{0}'\n", log.display());
        std::fs::write(&fake_wtype, script).unwrap();

        let first_piece = "a".repeat(32);
        let reply = format!("{first_piece}{}", "b".repeat(64));

        for command in
            [DaemonCommand::StopRecording, DaemonCommand::Shutdown, DaemonCommand::Restart]
        {
            std::fs::write(&log, "").unwrap();
            let (sender, receiver) = mpsc::channel(1);
            let mut commands = CommandQueue::new(receiver);
            let typing = commands.run_with_stop(|stop| {
                let (reply, script) = (&reply, &fake_wtype);
                async move {
                    let type_text = |piece: String| async move {
                        let mut wtype = Command::new("sh");
                        wtype.arg(script);
                        run_wtype(wtype, &piece).await
                    };
                    deliver(
                        reply,
                        &ActiveWindow,
                        &AppStyles::default(),
                        &stop,
                        type_text,
                        |_, _| {},
                    )
                    .await
                }
            });
            let cancel = async {
                while std::fs::read_to_string(&log).unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                sender.send(command.clone()).await.unwrap();
            };
            let both = async { tokio::join!(typing, cancel) };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(20), both)
                .await
                .expect("the typing did not end");

            assert_eq!(
                std::fs::read_to_string(&log).unwrap(),
                format!("start\nend {first_piece}\n"),
                "{command:?}"
            );
            assert!(
                matches!(
                    result,
                    Err(CommandFailure::Cancelled { typed_chars: 32, total_chars: 96 })
                ),
                "{command:?}: {result:?}"
            );
            drop(sender);
            let kept = commands.recv().await;
            if command == DaemonCommand::StopRecording {
                assert_eq!(kept, None);
            } else {
                assert_eq!(kept, Some(command));
            }
        }
    }

    #[test]
    fn text_is_passed_after_the_option_separator() {
        assert_eq!(wtype_args("- first item"), ["--", "- first item"]);
        assert_eq!(wtype_args("--version"), ["--", "--version"]);
        assert_eq!(wtype_args("plain"), ["--", "plain"]);
    }

    #[test]
    fn stderr_keeps_the_reason_but_not_the_dictated_text() {
        let out = redact("Missing argument to secret words\n", "secret words");
        assert_eq!(out, "Missing argument to <dictated text>\n");
        assert_eq!(
            redact("Compositor does not support the virtual keyboard protocol", "hi"),
            "Compositor does not support the virtual keyboard protocol"
        );
    }
}
