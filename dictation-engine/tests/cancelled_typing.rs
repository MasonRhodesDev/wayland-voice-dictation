#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use dictation_engine::command_mode::{deliver, CommandFailure};
use dictation_engine::control::{CommandQueue, DaemonCommand};
use dictation_engine::platform::{type_text_with_progress, FocusTarget};
use tokio::sync::mpsc;

fn write_program(path: &Path, script: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test]
async fn cancelling_lets_the_current_piece_finish_and_starts_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    write_program(
        &dir.path().join("hyprctl"),
        r#"echo '{"address": "0x1", "class": "foot", "pid": 1}'"#,
    );
    write_program(
        &dir.path().join("wtype"),
        &format!("echo start >> '{0}'\nsleep 1\necho \"end $2\" >> '{0}'", log.display()),
    );
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", dir.path().display()));

    let window = FocusTarget::capture().await.unwrap();
    let first_piece = "a".repeat(32);
    let reply = format!("{first_piece}{}", "b".repeat(64));

    for command in [DaemonCommand::StopRecording, DaemonCommand::Shutdown, DaemonCommand::Restart] {
        std::fs::write(&log, "").unwrap();
        let (sender, receiver) = mpsc::channel(1);
        let mut commands = CommandQueue::new(receiver);
        let typing = commands.run_with_stop(|stop| {
            let (reply, window) = (&reply, &window);
            async move {
                let type_text = |piece: String| async move {
                    type_text_with_progress(&piece, 0, |_, _| {}).await
                };
                deliver(reply, window, &stop, type_text, |_, _| {}).await
            }
        });
        let cancel = async {
            while std::fs::read_to_string(&log).unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            sender.send(command.clone()).await.unwrap();
        };
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(20), async { tokio::join!(typing, cancel) })
                .await
                .expect("the typing did not end");

        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!("start\nend {first_piece}\n"),
            "{command:?}"
        );
        assert!(
            matches!(result, Err(CommandFailure::Cancelled { typed_chars: 32, total_chars: 96 })),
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
